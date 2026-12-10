//! Embedding execution for Archive hybrid recall (P3).
//!
//! A Rust process never loads a model: the configured Python helper
//! (`assets/scripts/recall_embedding.py --embed`) is the only place a model
//! exists. The plan below carries the frozen model identity plus the interpreter
//! and helper location, and turns a batch of texts into one vector per text.
//!
//! The test-only `fake` backend is implemented locally (deterministic character
//! n-gram hashing). It has no model, no network and no subprocess, so the hybrid
//! pipeline can be exercised offline; it is only reachable when the configuration
//! explicitly says `backend=fake`.
//!
//! Every failure is a degradation: it becomes an explicit reason string and the
//! lexical path continues.

use crate::recall::config::RecallConfig;
use crate::recall::semantic::model::{EmbeddingBackend, EmbeddingModelSpec, Normalization};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Helper script, resolved relative to the running binary (never from a home
/// directory or a default data root).
pub const EMBEDDING_SCRIPT: &str = "recall_embedding.py";
pub const HELPER_SCHEMA_VERSION: u64 = 1;
/// Upper bound on one batch handed to the helper.
pub const MAX_BATCH: usize = 64;

#[derive(Debug, Clone)]
pub struct EmbeddingPlan {
    pub spec: EmbeddingModelSpec,
    /// Interpreter that runs the helper (the explicit KB interpreter).
    pub interpreter: String,
    pub interpreter_args: Vec<String>,
    pub interpreter_env: BTreeMap<String, String>,
    /// Resolved helper script; `None` is an explicit degradation, never a guess.
    pub script: Option<PathBuf>,
    /// Loopback-only Ollama endpoint; never inferred from a non-loopback host.
    pub ollama_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedError {
    /// Machine-readable degradation reason.
    pub reason: String,
    pub detail: Option<String>,
}

impl EmbedError {
    fn new(reason: &str) -> Self {
        EmbedError {
            reason: reason.to_string(),
            detail: None,
        }
    }

    fn with(reason: &str, detail: String) -> Self {
        EmbedError {
            reason: reason.to_string(),
            detail: Some(detail),
        }
    }
}

impl EmbeddingPlan {
    /// Build a plan from the v2 configuration. `None` means the semantic path is
    /// not configured (lexical only).
    pub fn from_config(config: &RecallConfig) -> Option<Self> {
        let mut spec = config.interpreter.embedding.as_ref()?.clone();
        let ollama_url = spec
            .endpoint
            .take()
            .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
        Some(EmbeddingPlan {
            spec,
            interpreter: config.interpreter.kb.command.clone(),
            interpreter_args: config.interpreter.kb.args.clone(),
            interpreter_env: config.interpreter.kb.env.clone(),
            script: resolve_script(),
            ollama_url,
        })
    }

    /// Explicit plan for tests and non-CLI callers.
    pub fn for_spec(spec: EmbeddingModelSpec) -> Self {
        EmbeddingPlan {
            spec,
            interpreter: "python".to_string(),
            interpreter_args: Vec::new(),
            interpreter_env: BTreeMap::new(),
            script: resolve_script(),
            ollama_url: "http://127.0.0.1:11434".to_string(),
        }
    }

    pub fn generation_key(&self) -> String {
        self.spec.generation_key()
    }

    pub fn backend(&self) -> &'static str {
        self.spec.backend.as_str()
    }

    /// `true` when the helper can be invoked (or when the fake backend runs
    /// locally). A missing script for the fake backend is harmless.
    pub fn helper_ready(&self) -> bool {
        matches!(
            self.spec.backend,
            EmbeddingBackend::Fake | EmbeddingBackend::Ollama
        ) || self.script.is_some()
    }

    /// One batch of vectors. Every returned vector has exactly
    /// `spec.dimension` floats.
    pub fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if self.spec.backend == EmbeddingBackend::Fake {
            return Ok(texts
                .iter()
                .map(|text| {
                    fake_vector(text, self.spec.dimension as usize, self.spec.normalization)
                })
                .collect());
        }
        // The Ollama backend talks HTTP directly (no Python cold start). A
        // non-loopback endpoint is refused before any socket is opened.
        if self.spec.backend == EmbeddingBackend::Ollama {
            return self.embed_http(texts);
        }
        let Some(script) = self.script.as_ref() else {
            return Err(EmbedError::new("script_unavailable"));
        };
        let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for batch in texts.chunks(MAX_BATCH) {
            out.extend(self.embed_remote(script, batch)?);
        }
        Ok(out)
    }

    pub fn embed_one(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let mut vectors = self.embed_batch(&[text.to_string()])?;
        vectors
            .pop()
            .ok_or_else(|| EmbedError::new("empty_embedding_response"))
    }

    // ---- native loopback HTTP (Ollama) ------------------------------------
    //
    // The Python helper remains the `python` backend. For `ollama` this module
    // speaks HTTP/1.1 directly to a loopback daemon: no interpreter spawn on the
    // query path, keep-alive reuse across queries, explicit timeouts, and the
    // same L2 normalization the helper applies.

    fn embed_http(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.embed_http_timeout(texts, HTTP_IO_TIMEOUT)
    }

    fn embed_http_timeout(
        &self,
        texts: &[String],
        io_timeout: Duration,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let endpoint = HttpEndpoint::parse(&self.ollama_url)?;
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(MAX_BATCH) {
            let body = serde_json::to_vec(&json!({
                "model": self.spec.model_id,
                "input": batch,
            }))
            .map_err(|error| EmbedError::with("embedding_failed", error.to_string()))?;
            let (status, payload) = http_post(&endpoint, &body, io_timeout)?;
            if !(200..300).contains(&status) {
                return Err(EmbedError::with(
                    "embedding_failed",
                    format!("ollama endpoint returned HTTP {status}"),
                ));
            }
            let vectors = decode_ollama_embeddings(
                &payload,
                batch.len(),
                self.spec.dimension as usize,
                self.spec.normalization,
            )?;
            out.extend(vectors);
        }
        Ok(out)
    }

    fn embed_remote(&self, script: &Path, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let request = json!({
            "schema_version": HELPER_SCHEMA_VERSION,
            "texts": texts,
            "ollama_url": self.ollama_url,
            "model": {
                "model_id": self.spec.model_id,
                "dimension": self.spec.dimension,
                "normalization": self.spec.normalization.as_str(),
                "backend": self.spec.backend.as_str(),
                "model_path": self.spec.model_path,
            }
        });
        let mut command = Command::new(&self.interpreter);
        command.args(&self.interpreter_args);
        command.arg(script);
        command.arg("--embed");
        command.env("HF_HUB_OFFLINE", "1");
        command.env("TRANSFORMERS_OFFLINE", "1");
        for (key, value) in &self.interpreter_env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| EmbedError::with("python_unavailable", error.to_string()))?;
        {
            use std::io::Write;
            let stdin = child
                .stdin
                .as_mut()
                .ok_or_else(|| EmbedError::new("python_unavailable"))?;
            stdin
                .write_all(request.to_string().as_bytes())
                .map_err(|error| EmbedError::with("embedding_failed", error.to_string()))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| EmbedError::with("embedding_failed", error.to_string()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            EmbedError::with(
                "embedding_failed",
                format!("helper output is not JSON: {error}"),
            )
        })?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = value
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("embedding_failed");
            let detail = value
                .get("detail")
                .map(|detail| detail.to_string())
                .or_else(|| value.get("error").map(|error| error.to_string()));
            return Err(EmbedError {
                reason: reason.to_string(),
                detail,
            });
        }
        let backend = value
            .get("backend")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if backend != self.spec.backend.as_str() {
            return Err(EmbedError::with(
                "backend_mismatch",
                format!(
                    "helper reported backend {backend:?}, configuration says {:?}",
                    self.spec.backend.as_str()
                ),
            ));
        }
        let vectors = value
            .get("vectors")
            .and_then(Value::as_array)
            .ok_or_else(|| EmbedError::new("empty_embedding_response"))?;
        if vectors.len() != texts.len() {
            return Err(EmbedError::with(
                "embedding_failed",
                format!(
                    "helper returned {} vectors for {} texts",
                    vectors.len(),
                    texts.len()
                ),
            ));
        }
        let dimension = self.spec.dimension as usize;
        let mut out = Vec::with_capacity(vectors.len());
        for vector in vectors {
            let values: Option<Vec<f32>> = vector.as_array().map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_f64().map(|value| value as f32))
                    .collect()
            });
            let values = values.ok_or_else(|| EmbedError::new("dimension_mismatch"))?;
            if values.len() != dimension {
                return Err(EmbedError::with(
                    "dimension_mismatch",
                    format!(
                        "helper returned dimension {}, configuration says {dimension}",
                        values.len()
                    ),
                ));
            }
            out.push(values);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP/1.1 client (`V-10` native embed)
// ---------------------------------------------------------------------------

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_MAX_HEADER_BYTES: usize = 64 * 1024;
const HTTP_MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;
const HTTP_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const HTTP_POOL_LIMIT: usize = 8;
const MAX_RAW_VECTOR_DIM: usize = 16_384;

/// Streaming bounded JSON decoder for Ollama `/api/embed` and `/api/embeddings`
/// responses (`FIN-F13`). Keeps at most `expected_dimension` `f64` values per
/// vector during deserialization (no intermediate `serde_json::Value` tree)
/// while still validating every element up to `MAX_RAW_VECTOR_DIM`.
fn decode_ollama_embeddings(
    payload: &[u8],
    expected_batch_len: usize,
    expected_dimension: usize,
    normalization: Normalization,
) -> Result<Vec<Vec<f32>>, EmbedError> {
    if expected_dimension > MAX_RAW_VECTOR_DIM {
        return Err(EmbedError::with(
            "dimension_mismatch",
            format!("configured dimension {expected_dimension} exceeds cap {MAX_RAW_VECTOR_DIM}"),
        ));
    }
    let error_slot: RefCell<Option<EmbedError>> = RefCell::new(None);
    let mut de = serde_json::Deserializer::from_slice(payload);
    let seed = OllamaResponseSeed {
        expected_batch_len,
        expected_dimension,
        normalization,
        error_slot: &error_slot,
    };
    let parsed = match seed.deserialize(&mut de) {
        Ok(parsed) => match de.end() {
            Ok(()) => parsed,
            Err(error) => {
                return Err(EmbedError::with(
                    "embedding_failed",
                    format!("ollama response is not JSON: {error}"),
                ))
            }
        },
        Err(error) => {
            if let Some(typed) = error_slot.into_inner() {
                return Err(typed);
            }
            return Err(EmbedError::with(
                "embedding_failed",
                format!("ollama response is not JSON: {error}"),
            ));
        }
    };
    let vectors = match (parsed.embeddings, parsed.embedding) {
        (Some(items), _) => items,
        (None, Some(flat)) => vec![flat],
        (None, None) => return Err(EmbedError::new("empty_embedding_response")),
    };
    if vectors.len() != expected_batch_len {
        return Err(EmbedError::with(
            "embedding_failed",
            format!(
                "ollama returned {} vectors for {} texts",
                vectors.len(),
                expected_batch_len
            ),
        ));
    }
    Ok(vectors)
}

struct ParsedOllamaResponse {
    embeddings: Option<Vec<Vec<f32>>>,
    embedding: Option<Vec<f32>>,
}

struct OllamaResponseSeed<'a> {
    expected_batch_len: usize,
    expected_dimension: usize,
    normalization: Normalization,
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for OllamaResponseSeed<'a> {
    type Value = ParsedOllamaResponse;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de, 'a> Visitor<'de> for OllamaResponseSeed<'a> {
    type Value = ParsedOllamaResponse;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Ollama embedding JSON object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut embeddings: Option<Vec<Vec<f32>>> = None;
        let mut embedding: Option<Vec<f32>> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "embeddings" => {
                    embeddings = map.next_value_seed(OptEmbeddingsSeqSeed {
                        expected_batch_len: self.expected_batch_len,
                        expected_dimension: self.expected_dimension,
                        normalization: self.normalization,
                        error_slot: self.error_slot,
                    })?;
                }
                "embedding" => {
                    embedding = map.next_value_seed(OptVectorSeed {
                        expected_dimension: self.expected_dimension,
                        normalization: self.normalization,
                        error_slot: self.error_slot,
                    })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(ParsedOllamaResponse {
            embeddings,
            embedding,
        })
    }
}

struct OptEmbeddingsSeqSeed<'a> {
    expected_batch_len: usize,
    expected_dimension: usize,
    normalization: Normalization,
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for OptEmbeddingsSeqSeed<'a> {
    type Value = Option<Vec<Vec<f32>>>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_option(self)
    }
}

impl<'de, 'a> Visitor<'de> for OptEmbeddingsSeqSeed<'a> {
    type Value = Option<Vec<Vec<f32>>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("optional embeddings array")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let items = EmbeddingsSeqSeed {
            expected_batch_len: self.expected_batch_len,
            expected_dimension: self.expected_dimension,
            normalization: self.normalization,
            error_slot: self.error_slot,
        }
        .deserialize(deserializer)?;
        Ok(Some(items))
    }
}

struct EmbeddingsSeqSeed<'a> {
    expected_batch_len: usize,
    expected_dimension: usize,
    normalization: Normalization,
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for EmbeddingsSeqSeed<'a> {
    type Value = Vec<Vec<f32>>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, 'a> Visitor<'de> for EmbeddingsSeqSeed<'a> {
    type Value = Vec<Vec<f32>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("array of embedding vectors")
    }

    fn visit_seq<S>(self, mut seq: S) -> Result<Self::Value, S::Error>
    where
        S: SeqAccess<'de>,
    {
        let mut out = Vec::with_capacity(self.expected_batch_len.min(MAX_BATCH));
        while let Some(vec) = seq.next_element_seed(VectorSeed {
            expected_dimension: self.expected_dimension,
            normalization: self.normalization,
            error_slot: self.error_slot,
        })? {
            if out.len() >= self.expected_batch_len {
                *self.error_slot.borrow_mut() = Some(EmbedError::with(
                    "embedding_failed",
                    format!(
                        "ollama returned more than {} vectors",
                        self.expected_batch_len
                    ),
                ));
                return Err(de::Error::custom("too many embedding vectors"));
            }
            out.push(vec);
        }
        Ok(out)
    }
}

struct OptVectorSeed<'a> {
    expected_dimension: usize,
    normalization: Normalization,
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for OptVectorSeed<'a> {
    type Value = Option<Vec<f32>>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_option(self)
    }
}

impl<'de, 'a> Visitor<'de> for OptVectorSeed<'a> {
    type Value = Option<Vec<f32>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("optional embedding vector")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        VectorSeed {
            expected_dimension: self.expected_dimension,
            normalization: self.normalization,
            error_slot: self.error_slot,
        }
        .deserialize(deserializer)
        .map(Some)
    }
}

struct VectorSeed<'a> {
    expected_dimension: usize,
    normalization: Normalization,
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for VectorSeed<'a> {
    type Value = Vec<f32>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let err_slot = self.error_slot;
        deserializer.deserialize_seq(self).map_err(|err| {
            if err_slot.borrow().is_none() {
                *err_slot.borrow_mut() = Some(EmbedError::new("dimension_mismatch"));
            }
            err
        })
    }
}

impl<'de, 'a> Visitor<'de> for VectorSeed<'a> {
    type Value = Vec<f32>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("array of finite numbers")
    }

    fn visit_seq<S>(self, mut seq: S) -> Result<Self::Value, S::Error>
    where
        S: SeqAccess<'de>,
    {
        let mut prefix = Vec::with_capacity(self.expected_dimension);
        let mut count: usize = 0;
        while let Some(value) = seq.next_element_seed(FiniteF64Seed {
            error_slot: self.error_slot,
        })? {
            count += 1;
            if count > MAX_RAW_VECTOR_DIM {
                *self.error_slot.borrow_mut() = Some(EmbedError::with(
                    "embedding_failed",
                    format!("ollama vector dimension exceeds cap {MAX_RAW_VECTOR_DIM}"),
                ));
                return Err(de::Error::custom("vector dimension exceeds cap"));
            }
            if prefix.len() < self.expected_dimension {
                prefix.push(value);
            }
        }
        if count < self.expected_dimension {
            *self.error_slot.borrow_mut() = Some(EmbedError::with(
                "dimension_mismatch",
                format!(
                    "ollama returned dimension {count}, configuration says {}",
                    self.expected_dimension
                ),
            ));
            return Err(de::Error::custom("vector dimension mismatch"));
        }
        if self.normalization == Normalization::L2 {
            let sum_sq: f64 = prefix.iter().map(|value| value * value).sum();
            if !sum_sq.is_finite() {
                *self.error_slot.borrow_mut() = Some(EmbedError::new("embedding_failed"));
                return Err(de::Error::custom("non-finite norm"));
            }
            let norm = sum_sq.sqrt();
            if norm > 0.0 {
                for value in &mut prefix {
                    *value /= norm;
                }
            }
        }
        let mut values = Vec::with_capacity(self.expected_dimension);
        for value in prefix {
            let f = value as f32;
            if !f.is_finite() {
                *self.error_slot.borrow_mut() = Some(EmbedError::new("embedding_failed"));
                return Err(de::Error::custom("non-finite f32"));
            }
            values.push(f);
        }
        Ok(values)
    }
}

struct FiniteF64Seed<'a> {
    error_slot: &'a RefCell<Option<EmbedError>>,
}

impl<'de, 'a> DeserializeSeed<'de> for FiniteF64Seed<'a> {
    type Value = f64;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let err_slot = self.error_slot;
        deserializer.deserialize_f64(self).map_err(|err| {
            if err_slot.borrow().is_none() {
                *err_slot.borrow_mut() = Some(EmbedError::new("embedding_failed"));
            }
            err
        })
    }
}

impl<'de, 'a> Visitor<'de> for FiniteF64Seed<'a> {
    type Value = f64;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("finite JSON number")
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(v as f64)
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(v as f64)
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if v.is_finite() {
            Ok(v)
        } else {
            Err(de::Error::custom("non-finite float"))
        }
    }
}

struct HttpEndpoint {
    key: String,
    authority: String,
    addr: std::net::SocketAddr,
    path: String,
}

impl HttpEndpoint {
    fn parse(url: &str) -> Result<HttpEndpoint, EmbedError> {
        let rest = url.trim().strip_prefix("http://").ok_or_else(|| {
            EmbedError::with(
                "non_loopback_endpoint",
                format!("embedding endpoint must be plain http on loopback, got {url:?}"),
            )
        })?;
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/api/embed"),
        };
        if authority.is_empty() {
            return Err(EmbedError::new("non_loopback_endpoint"));
        }
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let Some((host, tail)) = inner.split_once(']') else {
                return Err(EmbedError::new("non_loopback_endpoint"));
            };
            let port = match tail.strip_prefix(':') {
                Some(value) => value
                    .parse::<u16>()
                    .map_err(|_| EmbedError::new("non_loopback_endpoint"))?,
                None if tail.is_empty() => 80,
                None => return Err(EmbedError::new("non_loopback_endpoint")),
            };
            (host.to_string(), port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            if port.bytes().all(|byte| byte.is_ascii_digit()) {
                (
                    host.to_string(),
                    port.parse::<u16>()
                        .map_err(|_| EmbedError::new("non_loopback_endpoint"))?,
                )
            } else {
                return Err(EmbedError::new("non_loopback_endpoint"));
            }
        } else {
            (authority.to_string(), 80)
        };
        let lowered = host.to_ascii_lowercase();
        let ip: std::net::IpAddr = match lowered.as_str() {
            "127.0.0.1" | "localhost" => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "::1" => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            _ => {
                return Err(EmbedError::with(
                    "non_loopback_endpoint",
                    format!("refusing non-loopback embedding host {host:?}"),
                ));
            }
        };
        if path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(EmbedError::with(
                "non_loopback_endpoint",
                "embedding endpoint path contains invalid control/whitespace characters"
                    .to_string(),
            ));
        }
        let path = if path.is_empty() || path == "/" {
            "/api/embed"
        } else {
            path
        };
        let key = format!("http://{authority}{path}");
        Ok(HttpEndpoint {
            key,
            authority: authority.to_string(),
            addr: std::net::SocketAddr::new(ip, port),
            path: path.to_string(),
        })
    }
}

fn http_pool() -> &'static Mutex<HashMap<String, TcpStream>> {
    static POOL: OnceLock<Mutex<HashMap<String, TcpStream>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn take_pooled(key: &str) -> Option<TcpStream> {
    http_pool().lock().ok()?.remove(key)
}

fn put_pooled(key: &str, stream: TcpStream) {
    if let Ok(mut pool) = http_pool().lock() {
        if pool.len() >= HTTP_POOL_LIMIT {
            pool.clear();
        }
        pool.insert(key.to_string(), stream);
    }
}

fn connect_endpoint(endpoint: &HttpEndpoint, timeout: Duration) -> Result<TcpStream, EmbedError> {
    let connect_timeout = timeout
        .min(HTTP_CONNECT_TIMEOUT)
        .max(Duration::from_millis(1));
    TcpStream::connect_timeout(&endpoint.addr, connect_timeout)
        .map_err(|error| EmbedError::with("embedding_failed", error.to_string()))
}

fn apply_remaining_timeouts(
    stream: &TcpStream,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ollama request exceeded deadline",
            )
        })?;
    stream.set_write_timeout(Some(remaining))?;
    stream.set_read_timeout(Some(remaining))?;
    Ok(())
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut data: &[u8],
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    while !data.is_empty() {
        apply_remaining_timeouts(stream, deadline)?;
        match stream.write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole request",
                ))
            }
            Ok(n) => data = &data[n..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn http_post(
    endpoint: &HttpEndpoint,
    body: &[u8],
    io_timeout: Duration,
) -> Result<(u16, Vec<u8>), EmbedError> {
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Accept: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        endpoint.path,
        endpoint.authority,
        body.len()
    );
    let deadline = std::time::Instant::now() + io_timeout;
    let mut last_error = None;
    for attempt in 0..2 {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(EmbedError::with(
                "embedding_failed",
                "ollama request exceeded deadline".to_string(),
            ));
        }
        let (mut stream, reused_pooled) = match take_pooled(&endpoint.key) {
            Some(stream) => (stream, true),
            None => (connect_endpoint(endpoint, remaining)?, false),
        };
        let result = (|| -> std::io::Result<HttpResponse> {
            apply_remaining_timeouts(&stream, deadline)?;
            write_all_with_deadline(&mut stream, request.as_bytes(), deadline)?;
            write_all_with_deadline(&mut stream, body, deadline)?;
            apply_remaining_timeouts(&stream, deadline)?;
            stream.flush()?;
            read_http_response(&mut stream, deadline)
        })();
        match result {
            Ok(response) => {
                if response.keep_alive {
                    put_pooled(&endpoint.key, stream);
                }
                return Ok((response.status, response.body));
            }
            Err(error) if attempt == 0 && reused_pooled => {
                // A pooled socket may have been closed by the server between
                // queries; reconnect exactly once (never retry a fresh-socket
                // timeout).
                last_error = Some(error);
            }
            Err(error) => return Err(EmbedError::with("embedding_failed", error.to_string())),
        }
    }
    Err(EmbedError::with(
        "embedding_failed",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "ollama request failed".to_string()),
    ))
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
    keep_alive: bool,
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn fill_more(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 4096];
    let read = loop {
        apply_remaining_timeouts(stream, deadline)?;
        match stream.read(&mut chunk) {
            Ok(n) => break n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    };
    if read == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "connection closed before the response completed",
        ));
    }
    buffer.extend_from_slice(&chunk[..read]);
    Ok(())
}

fn read_http_response(
    stream: &mut TcpStream,
    deadline: std::time::Instant,
) -> std::io::Result<HttpResponse> {
    let mut buffer = Vec::new();
    // Skip any RFC 9110 §15.2 informational `1xx` header blocks (e.g. `100
    // Continue`, `103 Early Hints`) before parsing the final response so a
    // bodyless `1xx` never falls into the read-until-EOF branch (`FIN-F12`).
    const MAX_INFO_RESPONSES: usize = 8;
    let mut info_count = 0usize;
    let (header_end, status, version, header_text) = loop {
        let header_end = loop {
            if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
                if position > HTTP_MAX_HEADER_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "response headers exceed the transport limit",
                    ));
                }
                break position;
            }
            if buffer.len() >= HTTP_MAX_HEADER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response headers exceed the transport limit",
                ));
            }
            fill_more(stream, &mut buffer, deadline)?;
        };
        let header_text = std::str::from_utf8(&buffer[..header_end])
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response headers are not valid UTF-8",
                )
            })?
            .to_string();
        let status_line = header_text.split("\r\n").next().unwrap_or_default();
        let version = status_line
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
        if version != "HTTP/1.1" && version != "HTTP/1.0" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported HTTP version",
            ));
        }
        let status = status_line
            .split_whitespace()
            .nth(1)
            .filter(|v| v.len() == 3 && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|code| (100..=599).contains(code))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed status line")
            })?;
        if (100..200).contains(&status) {
            info_count += 1;
            if info_count > MAX_INFO_RESPONSES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "too many informational 1xx responses",
                ));
            }
            buffer.drain(..header_end + 4);
            continue;
        }
        break (header_end, status, version, header_text);
    };
    let mut lines = header_text.split("\r\n");
    let _status_line = lines.next();
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    let mut te_tokens: Vec<String> = Vec::new();
    let mut keep_alive = version == "HTTP/1.1";
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed HTTP header line",
            ));
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed Content-Length header",
                    ));
                }
                let parsed = value.parse::<usize>().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed Content-Length header",
                    )
                })?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "conflicting Content-Length headers",
                        ));
                    }
                }
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                has_transfer_encoding = true;
                for part in value.split(',') {
                    let token = part.trim().to_ascii_lowercase();
                    if token.is_empty() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "empty Transfer-Encoding token",
                        ));
                    }
                    te_tokens.push(token);
                }
            }
            "connection" => {
                for part in value.split(',') {
                    let token = part.trim().to_ascii_lowercase();
                    if token == "close" {
                        keep_alive = false;
                    } else if token == "keep-alive" && version == "HTTP/1.1" {
                        keep_alive = true;
                    }
                }
            }
            _ => {}
        }
    }
    if content_length.is_some() && has_transfer_encoding {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "response carries both Content-Length and Transfer-Encoding",
        ));
    }
    let chunked = if has_transfer_encoding {
        // Strict RFC 9112 framing: accept ONLY exact single `"chunked"` token
        // (rejects `"xchunked"`, `"chunked, chunked"`, or unknown codings).
        if te_tokens.len() != 1 || te_tokens[0] != "chunked" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported or invalid Transfer-Encoding",
            ));
        }
        true
    } else {
        false
    };
    let mut body = buffer[(header_end + 4)..].to_vec();
    if chunked {
        let (decoded, has_trailing) = read_chunked_body(stream, body, deadline)?;
        body = decoded;
        if has_trailing {
            keep_alive = false;
        }
    } else if let Some(length) = content_length {
        if length > HTTP_MAX_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "response body exceeds the transport limit",
            ));
        }
        if body.len() > length {
            keep_alive = false;
            body.truncate(length);
        }
        while body.len() < length {
            let need = (length - body.len()).min(4096);
            let mut chunk = [0u8; 4096];
            let read = loop {
                apply_remaining_timeouts(stream, deadline)?;
                match stream.read(&mut chunk[..need]) {
                    Ok(n) => break n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            };
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed before Content-Length completed",
                ));
            }
            body.extend_from_slice(&chunk[..read]);
        }
    } else {
        // No length: the server closes the connection to delimit the body.
        if body.len() > HTTP_MAX_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "response body exceeds the transport limit",
            ));
        }
        loop {
            let mut chunk = [0u8; 4096];
            let read = loop {
                apply_remaining_timeouts(stream, deadline)?;
                match stream.read(&mut chunk) {
                    Ok(n) => break n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            };
            if read == 0 {
                break;
            }
            if body.len().saturating_add(read) > HTTP_MAX_BODY_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response body exceeds the transport limit",
                ));
            }
            body.extend_from_slice(&chunk[..read]);
        }
        keep_alive = false;
    }
    Ok(HttpResponse {
        status,
        body,
        keep_alive,
    })
}

fn read_chunked_body(
    stream: &mut TcpStream,
    mut pending: Vec<u8>,
    deadline: std::time::Instant,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut trailer_bytes = 0usize;
    loop {
        // Chunk-size line (capped strictly at `HTTP_MAX_CHUNK_LINE_BYTES` even
        // if `\r\n` arrives in the final read).
        let line_end = loop {
            if let Some(position) = find_bytes(&pending, b"\r\n") {
                if position > HTTP_MAX_CHUNK_LINE_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "chunk header exceeds the transport limit",
                    ));
                }
                break position;
            }
            if pending.len() >= HTTP_MAX_CHUNK_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunk header exceeds the transport limit",
                ));
            }
            fill_more(stream, &mut pending, deadline)?;
        };
        let line = std::str::from_utf8(&pending[..line_end]).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed chunk header")
        })?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed chunk size",
            ));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed chunk size")
        })?;
        pending.drain(..line_end + 2);
        if size == 0 {
            // Consume optional trailers up to the terminating blank line,
            // capped at `HTTP_MAX_HEADER_BYTES`.
            loop {
                let end = loop {
                    if let Some(position) = find_bytes(&pending, b"\r\n") {
                        if trailer_bytes.saturating_add(position + 2) > HTTP_MAX_HEADER_BYTES {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "chunked trailers exceed the transport limit",
                            ));
                        }
                        break position;
                    }
                    if trailer_bytes.saturating_add(pending.len()) >= HTTP_MAX_HEADER_BYTES {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "chunked trailers exceed the transport limit",
                        ));
                    }
                    fill_more(stream, &mut pending, deadline)?;
                };
                trailer_bytes = trailer_bytes.saturating_add(end + 2);
                pending.drain(..end + 2);
                if end == 0 {
                    break;
                }
            }
            break;
        }
        // Guard against both `size + 2` integer overflow and unbounded body
        // accumulation (`W2-1-P1-10`).
        let needed = size.checked_add(2).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk size overflow")
        })?;
        let next_total = out.len().checked_add(size).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "chunked body overflow")
        })?;
        if next_total > HTTP_MAX_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "chunked response body exceeds the transport limit",
            ));
        }
        while pending.len() < needed {
            fill_more(stream, &mut pending, deadline)?;
        }
        out.extend_from_slice(&pending[..size]);
        if &pending[size..needed] != b"\r\n" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed chunk terminator",
            ));
        }
        pending.drain(..needed);
    }
    Ok((out, !pending.is_empty()))
}

/// Outcome of embedding one query.
#[derive(Debug, Clone)]
pub enum SemanticState {
    /// No embedding model is configured in this environment.
    NotConfigured,
    /// The model exists but produced no vector; every source degrades with this
    /// same reason.
    Unavailable(String),
    /// The query vector and its norm.
    Ready { vector: Vec<f32>, norm: f32 },
}

/// The query vector of one search request, embedded at most once no matter how
/// many sources ask for it.
///
/// A source's semantic branch depends on the query vector alone, never on the
/// source, so every indexed source shares one embedding. Without this each of
/// them would spawn its own helper process for the identical query.
pub struct SemanticQuery {
    plan: Option<EmbeddingPlan>,
    query: String,
    state: OnceLock<SemanticState>,
}

impl SemanticQuery {
    pub fn new(plan: Option<EmbeddingPlan>, query: &str) -> Self {
        SemanticQuery {
            plan,
            query: query.to_string(),
            state: OnceLock::new(),
        }
    }

    /// The configured model identity, when there is one. Callers use it to
    /// validate a source's vector cache; it never triggers an embedding.
    pub fn plan(&self) -> Option<&EmbeddingPlan> {
        self.plan.as_ref()
    }

    /// Embed on first use; every later caller sees the same outcome.
    pub fn state(&self) -> &SemanticState {
        self.state.get_or_init(|| self.embed())
    }

    fn embed(&self) -> SemanticState {
        let Some(plan) = self.plan.as_ref() else {
            return SemanticState::NotConfigured;
        };
        if !plan.helper_ready() {
            return SemanticState::Unavailable("embedding_helper_unavailable".to_string());
        }
        let cache_scope = format!(
            "{}|{}|{}",
            plan.generation_key(),
            plan.ollama_url,
            plan.spec.model_path.as_deref().unwrap_or("")
        );
        if let Some((vector, norm)) =
            crate::mcp_runtime::cached_embedding(&cache_scope, &self.query)
        {
            return SemanticState::Ready { vector, norm };
        }
        match plan.embed_one(&self.query) {
            Ok(vector) => {
                let norm = crate::recall::semantic::index::vector_norm(&vector);
                crate::mcp_runtime::store_embedding(&cache_scope, &self.query, &vector, norm);
                SemanticState::Ready { vector, norm }
            }
            Err(error) => SemanticState::Unavailable(match error.detail {
                Some(detail) => format!("{}: {}", error.reason, detail),
                None => error.reason,
            }),
        }
    }
}

/// Locate the helper script beside the running binary or up its ancestors.
///
/// Candidates (first hit wins): `<ancestor>/scripts/recall_embedding.py` and
/// `<ancestor>/assets/scripts/recall_embedding.py` for the executable directory
/// and its ancestors. Distribution layout (`assets/dist/agent-memory/agent-memory.exe`)
/// and the test layout (`agent-memory/target/debug/`) both resolve.
pub fn resolve_script() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for root in roots {
        let mut cursor = Some(root.as_path());
        let mut depth = 0;
        while let Some(directory) = cursor {
            for candidate in [
                directory.join("scripts").join(EMBEDDING_SCRIPT),
                directory
                    .join("assets")
                    .join("scripts")
                    .join(EMBEDDING_SCRIPT),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            depth += 1;
            if depth > 6 {
                break;
            }
            cursor = directory.parent();
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Deterministic fake backend (test-only)
// ---------------------------------------------------------------------------

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

fn fnv1a64(data: &[u8]) -> u64 {
    let mut value = FNV_OFFSET;
    for byte in data {
        value ^= *byte as u64;
        value = value.wrapping_mul(FNV_PRIME);
    }
    value
}

/// Mirror of `fake_vector` in `assets/scripts/recall_embedding.py`.
pub fn fake_vector(text: &str, dimension: usize, normalization: Normalization) -> Vec<f32> {
    let data = text.as_bytes();
    let mut vector = vec![0.0f32; dimension];
    if data.is_empty() || dimension == 0 {
        return vector;
    }
    if data.len() <= 3 {
        add_gram(&mut vector, data);
    } else {
        for window in data.windows(3) {
            add_gram(&mut vector, window);
        }
    }
    if normalization == Normalization::L2 {
        let norm: f32 = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
        if norm > 0.0 {
            for value in &mut vector {
                *value /= norm;
            }
        }
    }
    vector
}

fn add_gram(vector: &mut [f32], gram: &[u8]) {
    let hashed = fnv1a64(gram);
    let index = (hashed % vector.len() as u64) as usize;
    let sign = if (hashed >> 63) & 1 == 1 { -1.0 } else { 1.0 };
    vector[index] += sign;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::semantic::model::Normalization;

    fn fake_spec() -> EmbeddingModelSpec {
        EmbeddingModelSpec {
            model_id: "fake-hash-v1".to_string(),
            dimension: 32,
            normalization: Normalization::L2,
            backend: EmbeddingBackend::Fake,
            model_path: None,
            endpoint: None,
        }
    }

    #[test]
    fn fake_vectors_are_deterministic_and_normalized() {
        let plan = EmbeddingPlan::for_spec(fake_spec());
        let first = plan.embed_one("缓存失效策略").unwrap();
        let second = plan.embed_one("缓存失效策略").unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 32);
        let norm: f32 = first.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "{norm}");
        let other = plan.embed_one("unrelated text").unwrap();
        assert_ne!(first, other);
    }

    #[test]
    fn fake_backend_does_not_need_a_script_or_a_model() {
        let mut plan = EmbeddingPlan::for_spec(fake_spec());
        plan.script = None;
        assert!(plan.helper_ready());
        assert!(plan.embed_one("x").is_ok());
    }

    #[test]
    fn missing_script_is_an_explicit_degradation() {
        let mut spec = fake_spec();
        spec.backend = EmbeddingBackend::Python;
        let mut plan = EmbeddingPlan::for_spec(spec);
        plan.script = None;
        let error = plan.embed_one("x").unwrap_err();
        assert_eq!(error.reason, "script_unavailable");
    }

    #[test]
    fn generation_key_round_trips_the_spec() {
        let plan = EmbeddingPlan::for_spec(fake_spec());
        assert_eq!(
            plan.generation_key(),
            "embed-v1;model=fake-hash-v1;dim=32;norm=l2;backend=fake"
        );
    }

    #[test]
    fn helper_script_is_found_from_the_test_binary() {
        // The workspace keeps the helper at `<suite>/assets/scripts/`.
        assert!(resolve_script().is_some());
    }

    // ---- native Ollama HTTP client ---------------------------------------

    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn ollama_spec() -> EmbeddingModelSpec {
        EmbeddingModelSpec {
            model_id: "test-embed".to_string(),
            dimension: 2,
            normalization: Normalization::L2,
            backend: EmbeddingBackend::Ollama,
            model_path: None,
            endpoint: None,
        }
    }

    fn read_request_body(stream: &mut TcpStream) -> Vec<u8> {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header line");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().expect("content length");
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).expect("request body");
        body
    }

    #[test]
    fn native_http_reuses_one_keep_alive_connection_and_normalizes() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            for _ in 0..2 {
                let body = read_request_body(&mut stream);
                assert!(String::from_utf8_lossy(&body).contains("\"input\""));
                let payload = r#"{"embeddings":[[3.0,4.0]]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                )
                .expect("write response");
                stream.flush().expect("flush");
            }
        });
        let mut plan = EmbeddingPlan::for_spec(ollama_spec());
        plan.ollama_url = format!("http://127.0.0.1:{port}");
        let first = plan.embed_one("alpha").expect("first embed");
        assert!((first[0] - 0.6).abs() < 1e-6, "{first:?}");
        assert!((first[1] - 0.8).abs() < 1e-6, "{first:?}");
        let second = plan.embed_one("beta").expect("second embed on same socket");
        assert_eq!(first, second);
        server.join().expect("server");
    }

    #[test]
    fn native_http_decodes_chunked_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            read_request_body(&mut stream);
            let payload = r#"{"embeddings":[[0.0,2.0]]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                payload.len(),
                payload
            )
            .expect("write chunked response");
            stream.flush().expect("flush");
        });
        let mut plan = EmbeddingPlan::for_spec(ollama_spec());
        plan.ollama_url = format!("http://127.0.0.1:{port}");
        let vector = plan.embed_one("chunked").expect("chunked embed");
        assert!((vector[0] - 0.0).abs() < 1e-6, "{vector:?}");
        assert!((vector[1] - 1.0).abs() < 1e-6, "{vector:?}");
        server.join().expect("server");
    }

    #[test]
    fn native_http_refuses_non_loopback_and_honours_its_deadline() {
        let spec = ollama_spec();
        let mut plan = EmbeddingPlan::for_spec(spec.clone());
        plan.ollama_url = "http://192.0.2.10:11434".to_string();
        let error = plan.embed_one("remote").unwrap_err();
        assert_eq!(error.reason, "non_loopback_endpoint");

        // A listener that accepts and then never answers: the read deadline must
        // turn that into a bounded error, never a hang.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            read_request_body(&mut stream);
            thread::sleep(Duration::from_millis(400));
        });
        let mut plan = EmbeddingPlan::for_spec(spec);
        plan.ollama_url = format!("http://127.0.0.1:{port}");
        let error = plan
            .embed_http_timeout(&["slow".to_string()], Duration::from_millis(120))
            .unwrap_err();
        assert_eq!(error.reason, "embedding_failed");
        server.join().expect("server");
    }

    #[test]
    fn native_http_rejects_ambiguous_framing_and_oversized_headers() {
        let cases = [
            // Both Content-Length and Transfer-Encoding
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n"
                .to_string(),
            // Substring match `xchunked`
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: xchunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n"
                .to_string(),
            // Duplicate `chunked, chunked`
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n0\r\n\r\n"
                .to_string(),
            // Header exceeding HTTP_MAX_HEADER_BYTES even with `\r\n\r\n` at the end
            format!(
                "HTTP/1.1 200 OK\r\nX-Pad: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                "a".repeat(HTTP_MAX_HEADER_BYTES + 16)
            ),
        ];
        for raw in cases {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().unwrap().port();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                read_request_body(&mut stream);
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            });
            let mut plan = EmbeddingPlan::for_spec(ollama_spec());
            plan.ollama_url = format!("http://127.0.0.1:{port}");
            let err = plan.embed_one("framing").unwrap_err();
            assert_eq!(err.reason, "embedding_failed");
            server.join().expect("server");
        }
    }

    #[test]
    fn streaming_decoder_truncates_matryoshka_and_rejects_bad_vectors() {
        // Wider Matryoshka vector truncated to dim=2 before L2 normalization: [3.0, 4.0, 99.0] -> [0.6, 0.8]
        let payload = br#"{"model":"m","embeddings":[[3.0,4.0,99.0,100.0]]}"#;
        let out = decode_ollama_embeddings(payload, 1, 2, Normalization::L2).expect("matryoshka");
        assert_eq!(out.len(), 1);
        assert!((out[0][0] - 0.6).abs() < 1e-6);
        assert!((out[0][1] - 0.8).abs() < 1e-6);

        // `/api/embeddings` flat `"embedding"` shape
        let flat = br#"{"embedding":[0.0,5.0,12.0]}"#;
        let out_flat = decode_ollama_embeddings(flat, 1, 2, Normalization::L2).expect("flat");
        assert!((out_flat[0][0] - 0.0).abs() < 1e-6);
        assert!((out_flat[0][1] - 1.0).abs() < 1e-6);

        // Non-number element beyond dim=2 must still be rejected
        let bad_tail = br#"{"embeddings":[[3.0,4.0,"nan"]]}"#;
        assert_eq!(
            decode_ollama_embeddings(bad_tail, 1, 2, Normalization::L2)
                .unwrap_err()
                .reason,
            "embedding_failed"
        );

        // Too short -> dimension_mismatch
        let short = br#"{"embeddings":[[3.0]]}"#;
        assert_eq!(
            decode_ollama_embeddings(short, 1, 2, Normalization::L2)
                .unwrap_err()
                .reason,
            "dimension_mismatch"
        );

        // Too many vectors -> embedding_failed
        let extra = br#"{"embeddings":[[1.0,0.0],[0.0,1.0]]}"#;
        assert_eq!(
            decode_ollama_embeddings(extra, 1, 2, Normalization::L2)
                .unwrap_err()
                .reason,
            "embedding_failed"
        );
    }
}
