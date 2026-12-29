//! Semantic retrieval index: vector artifact layout, validation and scoring.
//!
//! The index lives in the same derived generation as the lexical skeleton
//! (`derived/generations/g<N>/retrieval/`) and is addressed by the frozen
//! generation key. It is validated as a whole before one vector is used:
//! schema, unit parser, replay identity, embedding identity, access labels and
//! the vectors file hash. Any mismatch is an explicit status, never a silent
//! parse of another generation's vectors.
//!
//! Vectors are stored as int4 scalar quantization (two signed 4-bit values per
//! byte, `-7..=7`, plus one f32 scale per unit) so the index stays inside the P0
//! size budget at a larger dimension: one unit costs `4 + ceil(dim / 2)` bytes
//! (260 B at dimension 512, the same as int8 at dimension 256). The actual
//! dimension still enters the generation key and the quantization is frozen in
//! the generation metadata, so a storage change forces a new generation.

use crate::recall::hash::sha256_hex;
use crate::recall::semantic::embed::EmbeddingPlan;
use crate::recall::semantic::units::UNIT_PARSER;
use crate::replay::ReplayIdentity;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const RETRIEVAL_INDEX_SCHEMA: &str = "agent-memory/retrieval-index@3";
pub const RETRIEVAL_UNIT_PARSER: &str = UNIT_PARSER;
pub const VECTORS_QUANTIZATION: &str = "int4";
pub const VECTOR_SCALE_BYTES: usize = 4;
/// Signed 4-bit range stored in one nibble.
pub const VECTOR_INT4_MIN: i8 = -7;
pub const VECTOR_INT4_MAX: i8 = 7;
pub const RRF_K: f64 = 60.0;

pub fn retrieval_index_rel(generation: u64) -> String {
    retrieval_index_rel_in(&format!("g{generation}"))
}

/// Retrieval index path inside an explicit storage directory (`g1`,
/// `g1-r2`, ...). Rebuilds of an existing logical generation live in a fresh
/// immutable revision directory, so the path can no longer be derived from the
/// generation number alone.
pub fn retrieval_index_rel_in(storage_dir: &str) -> String {
    format!("derived/generations/{storage_dir}/retrieval/index.json")
}

pub fn vectors_rel(generation: u64) -> String {
    vectors_rel_in(&format!("g{generation}"))
}

pub fn vectors_rel_in(storage_dir: &str) -> String {
    format!("derived/generations/{storage_dir}/retrieval/vectors.bin")
}

pub fn units_rel(generation: u64) -> String {
    units_rel_in(&format!("g{generation}"))
}

pub fn units_rel_in(storage_dir: &str) -> String {
    format!("derived/generations/{storage_dir}/retrieval/units.bin")
}

/// Binary unit table. The table replaces the per-unit JSON array: fixed-width
/// hashes and small integer ids keep short-session indexes inside the size
/// budget without moving anything outside `retrieval/`.
pub const UNITS_MAGIC: &[u8; 4] = b"AMU1";
pub const UNITS_VERSION: u16 = 1;
pub const UNITS_SCHEMA: &str = "agent-memory/retrieval-units@1";
const NO_LINE: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitRow {
    pub unit_sha256: String,
    pub unit_type: String,
    pub source_key: String,
    pub record_sha256: String,
    pub line: Option<u64>,
    pub text_bytes: u64,
    pub turn: u32,
    pub access: Vec<String>,
}

fn decode_hex(hex: &str, size: usize) -> Result<Vec<u8>, String> {
    if hex.len() != size * 2
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(format!("hash must be {} lowercase hex digits", size * 2));
    }
    let mut out = Vec::with_capacity(size);
    for chunk in hex.as_bytes().chunks(2) {
        let high = (chunk[0] as char).to_digit(16).ok_or("bad hex")?;
        let low = (chunk[1] as char).to_digit(16).ok_or("bad hex")?;
        out.push(((high << 4) | low) as u8);
    }
    Ok(out)
}

fn hex_from_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn push_table(out: &mut Vec<u8>, values: &[String]) -> Result<(), String> {
    if values.len() > u16::MAX as usize {
        return Err("table has too many entries".to_string());
    }
    out.extend_from_slice(&(values.len() as u16).to_le_bytes());
    for value in values {
        if value.len() > u16::MAX as usize {
            return Err("table entry is too long".to_string());
        }
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    Ok(())
}

fn read_u16(bytes: &[u8], cursor: &mut usize) -> Result<u16, String> {
    if *cursor + 2 > bytes.len() {
        return Err("truncated u16".to_string());
    }
    let value = u16::from_le_bytes([bytes[*cursor], bytes[*cursor + 1]]);
    *cursor += 2;
    Ok(value)
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    if *cursor + 4 > bytes.len() {
        return Err("truncated u32".to_string());
    }
    let value = u32::from_le_bytes([
        bytes[*cursor],
        bytes[*cursor + 1],
        bytes[*cursor + 2],
        bytes[*cursor + 3],
    ]);
    *cursor += 4;
    Ok(value)
}

fn read_table(bytes: &[u8], cursor: &mut usize) -> Result<Vec<String>, String> {
    let count = read_u16(bytes, cursor)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let length = read_u16(bytes, cursor)? as usize;
        if *cursor + length > bytes.len() {
            return Err("truncated table entry".to_string());
        }
        let text = std::str::from_utf8(&bytes[*cursor..*cursor + length])
            .map_err(|_| "table entry is not UTF-8".to_string())?;
        out.push(text.to_string());
        *cursor += length;
    }
    Ok(out)
}

pub fn encode_unit_table(rows: &[UnitRow]) -> Result<Vec<u8>, String> {
    let mut labels: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let index_of = |table: &mut Vec<String>, value: &str| -> Result<u16, String> {
        if let Some(index) = table.iter().position(|item| item == value) {
            return Ok(index as u16);
        }
        if table.len() >= u16::MAX as usize {
            return Err("string table overflow".to_string());
        }
        table.push(value.to_string());
        Ok((table.len() - 1) as u16)
    };
    let mut encoded_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let type_index = index_of(&mut types, &row.unit_type)?;
        if row.access.len() > u8::MAX as usize {
            return Err("too many access labels on one unit".to_string());
        }
        let mut access_indexes = Vec::with_capacity(row.access.len());
        for label in &row.access {
            let index = index_of(&mut labels, label)?;
            if index > u8::MAX as u16 {
                return Err("too many access labels".to_string());
            }
            access_indexes.push(index as u8);
        }
        let mut encoded = Vec::with_capacity(96 + access_indexes.len());
        encoded.extend_from_slice(&decode_hex(&row.unit_sha256, 32)?);
        encoded.extend_from_slice(&decode_hex(&row.record_sha256, 32)?);
        encoded.extend_from_slice(&decode_hex(&row.source_key, 16)?);
        encoded.extend_from_slice(
            &u32::try_from(row.line.unwrap_or(NO_LINE as u64))
                .map_err(|_| "line out of range".to_string())?
                .to_le_bytes(),
        );
        encoded.extend_from_slice(
            &u32::try_from(row.text_bytes)
                .map_err(|_| "text_bytes out of range".to_string())?
                .to_le_bytes(),
        );
        encoded.extend_from_slice(&row.turn.to_le_bytes());
        encoded.extend_from_slice(&type_index.to_le_bytes());
        encoded.push(access_indexes.len() as u8);
        encoded.extend_from_slice(&access_indexes);
        encoded_rows.push(encoded);
    }

    if rows.len() > u32::MAX as usize {
        return Err("too many units".to_string());
    }
    let mut out = Vec::new();
    out.extend_from_slice(UNITS_MAGIC);
    out.extend_from_slice(&UNITS_VERSION.to_le_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    push_table(&mut out, &labels)?;
    push_table(&mut out, &types)?;
    for row in encoded_rows {
        out.extend_from_slice(&row);
    }
    Ok(out)
}

pub fn decode_unit_table(bytes: &[u8]) -> Result<Vec<UnitRow>, String> {
    if bytes.len() < 10 || &bytes[..4] != UNITS_MAGIC {
        return Err("unit table magic mismatch".to_string());
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != UNITS_VERSION {
        return Err("unit table version mismatch".to_string());
    }
    let mut cursor = 6;
    let count = read_u32(bytes, &mut cursor)? as usize;
    let labels = read_table(bytes, &mut cursor)?;
    let types = read_table(bytes, &mut cursor)?;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 32 + 32 + 16 + 4 + 4 + 4 + 2 + 1 > bytes.len() {
            return Err("truncated unit row".to_string());
        }
        let unit_sha256 = hex_from_bytes(&bytes[cursor..cursor + 32]);
        cursor += 32;
        let record_sha256 = hex_from_bytes(&bytes[cursor..cursor + 32]);
        cursor += 32;
        let source_key = hex_from_bytes(&bytes[cursor..cursor + 16]);
        cursor += 16;
        let line_raw = read_u32(bytes, &mut cursor)?;
        let text_bytes = read_u32(bytes, &mut cursor)? as u64;
        let turn = read_u32(bytes, &mut cursor)?;
        let type_index = read_u16(bytes, &mut cursor)? as usize;
        if type_index >= types.len() {
            return Err("unit type index out of range".to_string());
        }
        let access_count = bytes[cursor] as usize;
        cursor += 1;
        if cursor + access_count > bytes.len() {
            return Err("truncated access labels".to_string());
        }
        let mut access = Vec::with_capacity(access_count);
        for _ in 0..access_count {
            let index = bytes[cursor] as usize;
            cursor += 1;
            let label = labels
                .get(index)
                .ok_or_else(|| "access label index out of range".to_string())?;
            access.push(label.clone());
        }
        rows.push(UnitRow {
            unit_sha256,
            unit_type: types[type_index].clone(),
            source_key,
            record_sha256,
            line: if line_raw == NO_LINE {
                None
            } else {
                Some(line_raw as u64)
            },
            text_bytes,
            turn,
            access,
        });
    }
    if cursor != bytes.len() {
        return Err("trailing bytes in unit table".to_string());
    }
    Ok(rows)
}

/// Bytes one quantized unit vector occupies: `f32` scale plus two 4-bit values
/// per byte (`ceil(dimension / 2)` bytes).
pub fn quantized_row_bytes(dimension: usize) -> usize {
    VECTOR_SCALE_BYTES + dimension.div_ceil(2)
}

fn quantize_nibble(value: f32, scale: f32) -> u8 {
    let scaled = (value / scale)
        .round()
        .clamp(VECTOR_INT4_MIN as f32, VECTOR_INT4_MAX as f32) as i8;
    (scaled as u8) & 0x0f
}

fn decode_nibble(byte: u8, high: bool) -> i8 {
    let raw = if high { byte >> 4 } else { byte & 0x0f };
    // Sign-extend the 4-bit two's-complement value (`9` -> `-7`).
    ((raw as i8) << 4) >> 4
}

/// One int4-quantized unit vector: `scale` (f32 LE) followed by
/// `ceil(dimension / 2)` bytes. The value for even dimensions sits in the low
/// nibble, the odd one in the high nibble; the unused high nibble of an odd
/// dimension is zero.
pub fn quantize_vector(vector: &[f32]) -> Vec<u8> {
    let max = vector
        .iter()
        .fold(0.0f32, |acc, value| acc.max(value.abs()));
    let scale = if max == 0.0 {
        1.0
    } else {
        max / VECTOR_INT4_MAX as f32
    };
    let mut out = Vec::with_capacity(quantized_row_bytes(vector.len()));
    out.extend_from_slice(&scale.to_le_bytes());
    for pair in vector.chunks(2) {
        let low = quantize_nibble(pair[0], scale);
        let high = pair
            .get(1)
            .map(|value| quantize_nibble(*value, scale))
            .unwrap_or(0);
        out.push(low | (high << 4));
    }
    out
}

#[derive(Debug, Clone)]
pub struct VectorRow {
    scale: f32,
    values: Vec<i8>,
    norm: f32,
}

/// A decoded row can borrow a slice of a bounded, contiguous allocation.
/// Keep the same arithmetic and the same odd-dimension padding as VectorRow.
pub(in crate::recall) struct VectorScale {
    scale: f32,
    norm: f32,
}

impl VectorScale {
    pub(in crate::recall) fn checked_scale(bytes: &[u8], dimension: usize) -> Option<f32> {
        if dimension == 0 || bytes.len() != quantized_row_bytes(dimension) {
            return None;
        }
        let scale = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        (scale.is_finite() && scale > 0.0).then_some(scale)
    }

    pub(in crate::recall) fn decode_into(bytes: &[u8], values: &mut [i8]) -> Option<Self> {
        let scale = Self::checked_scale(bytes, values.len())?;
        let packed = &bytes[VECTOR_SCALE_BYTES..];
        let (pairs, tail) = values.as_chunks_mut::<2>();
        for (&byte, pair) in packed.iter().zip(pairs) {
            pair[0] = decode_nibble(byte, false);
            pair[1] = decode_nibble(byte, true);
        }
        if let [last] = tail {
            *last = decode_nibble(*packed.last()?, false);
        }
        let norm = norm_i8_scaled(values, scale);
        Some(Self { scale, norm })
    }

    pub(in crate::recall) fn similarity(
        &self,
        values: &[i8],
        query: &[f32],
        query_norm: f32,
    ) -> f64 {
        if self.norm == 0.0 || query_norm == 0.0 || query.len() != values.len() {
            return 0.0;
        }
        let dot: f32 = dot_i8_f32_scaled(values, self.scale, query);
        (dot as f64) / (self.norm as f64 * query_norm as f64)
    }
}

impl VectorRow {
    /// Decode one int4 row. Shared with the live-source vector cache (L5b),
    /// which stores rows in exactly this layout.
    pub fn from_bytes(bytes: &[u8], dimension: usize) -> Option<Self> {
        if dimension == 0 || bytes.len() != quantized_row_bytes(dimension) {
            return None;
        }
        let mut values = vec![0; dimension];
        let VectorScale { scale, norm } = VectorScale::decode_into(bytes, &mut values)?;
        Some(VectorRow {
            scale,
            values,
            norm,
        })
    }

    /// Cosine similarity. Zero vectors score 0 instead of NaN.
    pub fn similarity(&self, query: &[f32], query_norm: f32) -> f64 {
        VectorScale {
            scale: self.scale,
            norm: self.norm,
        }
        .similarity(&self.values, query, query_norm)
    }
}

// Tier-2 vector math (authorized v6 scoring precision): runtime-dispatched
// AVX2 on x86_64 with a portable reference that is **bit-identical** on all
// finite inputs (IEEE-754 NaN payload bits are architecture-dependent; callers
// normalize finite embedding vectors). Both sides of each function evaluate
// the same operation tree: the int8 dot rounds `value * scale` once in `f32`
// (the int4 semantics) and widens it exactly to `f64`, the f32 norms widen
// first and square in `f64`, and every term accumulates into eight lane
// accumulators in index order and reduces pairwise as
// `((l0 + l4) + (l2 + l6)) + ((l1 + l5) + (l3 + l7))`, then the sub-8 tail is
// added left-to-right. No FMA contraction happens on either side. Widening
// accumulation from v5 sequential `f32` to 8-lane `f64` eliminates f32
// cancellation drift while keeping AVX2 and non-AVX2 CPUs bit-identical on
// every finite input.

/// `Σ (values[i] as f32 * scale) * query[i]` over int4 nibble values.
/// `query.len()` must equal `values.len()` (`VectorRow::similarity` checks).
fn dot_i8_f32_scaled(values: &[i8], scale: f32, query: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // The feature probe above is the safety gate for the intrinsics. The
        // production decision is recorded so the parity test can assert it
        // (`FIN-F19` audit round 3) — a helper that re-probes the feature
        // independently cannot detect a dispatch that silently calls the
        // scalar kernel.
        record_dot_backend(DOT_BACKEND_AVX2);
        return unsafe { dot_i8_f32_scaled_avx2(values, scale, query) } as f32;
    }
    record_dot_backend(DOT_BACKEND_REFERENCE);
    dot_i8_f32_scaled_reference(values, scale, query) as f32
}

const DOT_BACKEND_UNKNOWN: u8 = 0;
const DOT_BACKEND_AVX2: u8 = 1;
const DOT_BACKEND_REFERENCE: u8 = 2;

/// The backend the production dispatch actually took on its last call: set
/// inside `dot_i8_f32_scaled`'s branches, never re-probed independently
/// (`FIN-F19` audit round 3). `UNKNOWN` means no dispatch ran yet.
static DOT_BACKEND_SELECTED: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(DOT_BACKEND_UNKNOWN);

// The diagnostic still records the actual dispatch branch. Rewriting
// the same global byte on every row forces all source workers to contend
// for one cache line, even though the selected branch has not changed.
fn record_dot_backend(backend: u8) {
    use std::sync::atomic::Ordering;
    if DOT_BACKEND_SELECTED.load(Ordering::SeqCst) != backend {
        DOT_BACKEND_SELECTED.store(backend, Ordering::SeqCst);
    }
}

/// Which kernel the dot dispatch selects on this machine: `"avx2"` on an
/// AVX2-capable x86_64, otherwise the portable reference. The parity test
/// asserts the selection itself — comparing kernel output with dispatch
/// output cannot distinguish the backends because the two kernels are
/// bit-identical, so the recorded production decision is the only proof that
/// production actually runs the AVX2 kernel.
pub fn dot_dispatch_backend() -> &'static str {
    match DOT_BACKEND_SELECTED.load(std::sync::atomic::Ordering::SeqCst) {
        DOT_BACKEND_AVX2 => "avx2",
        DOT_BACKEND_REFERENCE => "reference",
        _ => "unknown",
    }
}

fn dot_i8_f32_scaled_reference(values: &[i8], scale: f32, query: &[f32]) -> f64 {
    debug_assert_eq!(values.len(), query.len());
    let mut lanes = [0.0f64; 8];
    for (chunk, query_chunk) in values
        .as_chunks::<8>()
        .0
        .iter()
        .zip(query.as_chunks::<8>().0)
    {
        for lane in 0..8 {
            lanes[lane] += ((chunk[lane] as f32 * scale) as f64) * (query_chunk[lane] as f64);
        }
    }
    let mut total = ((lanes[0] + lanes[4]) + (lanes[2] + lanes[6]))
        + ((lanes[1] + lanes[5]) + (lanes[3] + lanes[7]));
    for index in values.len() - values.len() % 8..values.len() {
        total += ((values[index] as f32 * scale) as f64) * (query[index] as f64);
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_i8_f32_scaled_avx2(values: &[i8], scale: f32, query: &[f32]) -> f64 {
    use std::arch::x86_64::*;
    assert_eq!(values.len(), query.len());
    let scale_wide = _mm256_set1_ps(scale);
    let mut acc_low = _mm256_setzero_pd();
    let mut acc_high = _mm256_setzero_pd();
    let full = values.len() - values.len() % 8;
    let mut offset = 0;
    while offset < full {
        // Eight signed nibbles sign-extend to i32 and convert to f32 exactly;
        // one f32 rounding per term (`value * scale`), then exact widening.
        let raw = _mm_loadl_epi64(values.as_ptr().add(offset).cast::<__m128i>());
        let scaled = _mm256_mul_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(raw)), scale_wide);
        let query_wide = _mm256_loadu_ps(query.as_ptr().add(offset));
        acc_low = _mm256_add_pd(
            acc_low,
            _mm256_mul_pd(
                _mm256_cvtps_pd(_mm256_castps256_ps128(scaled)),
                _mm256_cvtps_pd(_mm256_castps256_ps128(query_wide)),
            ),
        );
        acc_high = _mm256_add_pd(
            acc_high,
            _mm256_mul_pd(
                _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(scaled)),
                _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(query_wide)),
            ),
        );
        offset += 8;
    }
    let folded = _mm256_add_pd(acc_low, acc_high);
    let pairs = _mm_add_pd(
        _mm256_castpd256_pd128(folded),
        _mm256_extractf128_pd::<1>(folded),
    );
    let mut total = _mm_cvtsd_f64(_mm_hadd_pd(pairs, pairs));
    while offset < values.len() {
        total += ((values[offset] as f32 * scale) as f64) * (query[offset] as f64);
        offset += 1;
    }
    total
}

/// Norm of one int4 row: `sqrt(Σ (v[i] as f32 * scale)²)`. The sum of squares
/// is exact integer arithmetic over the decoded nibble domain `-8..=7` (every
/// square fits a lane accumulator, and each row feeds at most `4096`
/// nibbles), so both dispatch paths return the same bits; `norm == 0.0` holds
/// iff every value is `0`.
fn norm_i8_scaled(values: &[i8], scale: f32) -> f32 {
    let sum_squares = norm_i8_sum_squares(values);
    ((sum_squares as f64).sqrt() * (scale as f64)) as f32
}

fn norm_i8_sum_squares(values: &[i8]) -> i64 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // The feature probe above is the safety gate for the intrinsics.
        return unsafe { norm_i8_sum_squares_avx2(values) };
    }
    values
        .iter()
        .map(|&value| (value as i32 * value as i32) as i64)
        .sum()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn norm_i8_sum_squares_avx2(values: &[i8]) -> i64 {
    use std::arch::x86_64::*;
    // Every `i8` value has `v*v <= 128*128 = 16384`, so each pairwise sum from
    // `_mm256_madd_epi16` is at most `32768`; flushing the `i32` lanes into
    // `i64` every `32768` iterations (`32768 * 16` elements) prevents signed
    // `i32` overflow even on arbitrary multi-million-element slices.
    const CHUNK_ELEMENTS: usize = 32_768 * 16;
    let full = values.len() - values.len() % 16;
    let mut total = 0i64;
    let mut offset = 0;
    while offset < full {
        let chunk_end = (offset + CHUNK_ELEMENTS).min(full);
        let mut acc = _mm256_setzero_si256();
        while offset < chunk_end {
            let wide = _mm256_cvtepi8_epi16(_mm_loadu_si128(
                values.as_ptr().add(offset).cast::<__m128i>(),
            ));
            acc = _mm256_add_epi32(acc, _mm256_madd_epi16(wide, wide));
            offset += 16;
        }
        let lanes = _mm256_add_epi64(
            _mm256_cvtepi32_epi64(_mm256_castsi256_si128(acc)),
            _mm256_cvtepi32_epi64(_mm256_extracti128_si256::<1>(acc)),
        );
        let pairs = _mm_add_epi64(
            _mm256_castsi256_si128(lanes),
            _mm256_extracti128_si256::<1>(lanes),
        );
        total += _mm_cvtsi128_si64(pairs) + _mm_extract_epi64::<1>(pairs);
    }
    while offset < values.len() {
        total += (values[offset] as i32 * values[offset] as i32) as i64;
        offset += 1;
    }
    total
}

pub fn vector_norm(vector: &[f32]) -> f32 {
    vector_sum_of_squares(vector).sqrt() as f32
}

fn vector_sum_of_squares(vector: &[f32]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // The feature probe above is the safety gate for the intrinsics.
        return unsafe { vector_sum_of_squares_avx2(vector) };
    }
    vector_sum_of_squares_reference(vector)
}

fn vector_sum_of_squares_reference(vector: &[f32]) -> f64 {
    let (chunks, tail) = vector.as_chunks::<8>();
    let mut lanes = [0.0f64; 8];
    for chunk in chunks {
        for (lane, value) in chunk.iter().enumerate() {
            let widened = *value as f64;
            lanes[lane] += widened * widened;
        }
    }
    let mut total = ((lanes[0] + lanes[4]) + (lanes[2] + lanes[6]))
        + ((lanes[1] + lanes[5]) + (lanes[3] + lanes[7]));
    for value in tail {
        let widened = *value as f64;
        total += widened * widened;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn vector_sum_of_squares_avx2(vector: &[f32]) -> f64 {
    use std::arch::x86_64::*;
    let mut acc_low = _mm256_setzero_pd();
    let mut acc_high = _mm256_setzero_pd();
    let full = vector.len() - vector.len() % 8;
    let mut offset = 0;
    while offset < full {
        // Per-term squares are computed in f64 after an exact widening, so
        // subnormal squares an f32 product would flush to zero are kept and
        // huge squares an f32 product would overflow stay finite.
        let block = _mm256_loadu_ps(vector.as_ptr().add(offset));
        let wide_low = _mm256_cvtps_pd(_mm256_castps256_ps128(block));
        let wide_high = _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(block));
        acc_low = _mm256_add_pd(acc_low, _mm256_mul_pd(wide_low, wide_low));
        acc_high = _mm256_add_pd(acc_high, _mm256_mul_pd(wide_high, wide_high));
        offset += 8;
    }
    let folded = _mm256_add_pd(acc_low, acc_high);
    let pairs = _mm_add_pd(
        _mm256_castpd256_pd128(folded),
        _mm256_extractf128_pd::<1>(folded),
    );
    let mut total = _mm_cvtsd_f64(_mm_hadd_pd(pairs, pairs));
    for value in &vector[full..] {
        let widened = *value as f64;
        total += widened * widened;
    }
    total
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticIndexStatus {
    Available,
    Degraded,
}

#[derive(Debug, Clone)]
pub struct SemanticIndex {
    pub status: SemanticIndexStatus,
    pub reason: Option<String>,
    pub generation: Option<u64>,
    pub generation_key: Option<String>,
    pub dimension: usize,
    pub units: usize,
    pub access: Vec<String>,
    rows: Vec<VectorRow>,
    lookup: BTreeMap<String, usize>,
}

impl SemanticIndex {
    fn degraded(reason: &str) -> Self {
        SemanticIndex {
            status: SemanticIndexStatus::Degraded,
            reason: Some(reason.to_string()),
            generation: None,
            generation_key: None,
            dimension: 0,
            units: 0,
            access: Vec::new(),
            rows: Vec::new(),
            lookup: BTreeMap::new(),
        }
    }

    pub fn available(&self) -> bool {
        self.status == SemanticIndexStatus::Available
    }

    pub fn status_str(&self) -> &'static str {
        match self.status {
            SemanticIndexStatus::Available => "available",
            SemanticIndexStatus::Degraded => "degraded",
        }
    }

    /// Row for one unit identity, if this generation indexed it.
    pub fn row(&self, unit_sha256: &str) -> Option<&VectorRow> {
        self.lookup
            .get(unit_sha256)
            .and_then(|index| self.rows.get(*index))
    }
}

/// Return the validated storage directory component (`g<N>` or `g<N>-r<rev>`)
/// and path segments for a state-recorded derived retrieval path (`W1-F14`).
pub(crate) fn parse_derived_retrieval_segments<'a>(
    relative: &'a str,
    generation: u64,
    expected_tail: &str,
) -> Result<(&'a str, Vec<&'a str>), &'static str> {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return Err("index_unreadable");
    }
    let Some(rest) = relative.strip_prefix("derived/generations/") else {
        return Err("index_unreadable");
    };
    let Some((dir, tail)) = rest.split_once('/') else {
        return Err("index_unreadable");
    };
    let base = format!("g{generation}");
    let dir_valid = if dir == base {
        true
    } else if let Some(rev) = dir.strip_prefix(&format!("{base}-r")) {
        !rev.is_empty()
            && rev.bytes().all(|b| b.is_ascii_digit())
            && rev.parse::<u64>().ok().is_some_and(|n| n >= 2)
    } else {
        false
    };
    if !dir_valid || tail != expected_tail {
        return Err("index_unreadable");
    }
    let mut segments = vec!["derived", "generations", dir];
    for seg in tail.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err("index_unreadable");
        }
        segments.push(seg);
    }
    Ok((dir, segments))
}

/// True when `storage_dir` is a revised generation (`g<N>-r<rev>`, `rev >= 2`)
/// that MUST carry a non-empty `retrieval.sha256` binding (`F3`).
pub(crate) fn is_revised_storage_dir(storage_dir: &str, generation: u64) -> bool {
    storage_dir.starts_with(&format!("g{generation}-r"))
}

/// Validate that a state-recorded derived retrieval path strictly matches
/// `derived/generations/<gN | gN-rRev>/<expected_tail>` with normal path
/// components only — preventing any tampered `state.json` from escaping the
/// configured archive root (`W1-F14`).
pub fn resolve_derived_retrieval_path(
    read_root: &Path,
    relative: &str,
    generation: u64,
    expected_tail: &str,
) -> Result<PathBuf, &'static str> {
    let (_dir, segments) = parse_derived_retrieval_segments(relative, generation, expected_tail)?;
    let mut abs = read_root.to_path_buf();
    for seg in segments {
        abs.push(seg);
    }
    Ok(abs)
}

/// Read one generation's retrieval index document.
pub fn read_index_at(read_root: &Path, generation: u64) -> Result<Value, &'static str> {
    read_index_at_relative_checked(
        read_root,
        &retrieval_index_rel(generation),
        generation,
        None,
    )
}

/// Read a retrieval index by its exact runtime-root-relative path, enforcing
/// verified no-follow containment inside `read_root/derived/generations/g<N>[-r<rev>]/retrieval/index.json`
/// and returning `(index, storage_dir, sha_matches_state)` so schema/identity/quantization/access
/// mismatches surface their specific diagnostics while any accepted index MUST
/// match `state.json`'s `retrieval.sha256` (fail-closed; revised generations
/// require a non-empty digest, `F3` + `W1-F14`).
fn read_index_with_sha_status(
    read_root: &Path,
    relative: &str,
    generation: u64,
    expected_sha: Option<&str>,
) -> Result<(Value, String, bool), &'static str> {
    let (storage_dir, segments) =
        parse_derived_retrieval_segments(relative, generation, "retrieval/index.json")?;
    let raw = match crate::replay::read_contained_regular_file(read_root, &segments) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err("index_absent"),
        Err(_) => return Err("index_unreadable"),
    };
    let index: Value = serde_json::from_slice(&raw).map_err(|_| "index_unreadable")?;
    if index.get("schema").and_then(Value::as_str) != Some(RETRIEVAL_INDEX_SCHEMA) {
        return Err("index_schema_mismatch");
    }
    if index.get("unitParser").and_then(Value::as_str) != Some(RETRIEVAL_UNIT_PARSER) {
        return Err("index_unit_parser_mismatch");
    }
    let identity = index
        .get("identity")
        .and_then(|identity| serde_json::from_value::<ReplayIdentity>(identity.clone()).ok());
    if identity.as_ref() != Some(&ReplayIdentity::current()) {
        return Err("index_identity_mismatch");
    }
    let revised = is_revised_storage_dir(storage_dir, generation);
    let sha_ok = match expected_sha {
        Some(expected) if !expected.is_empty() => sha256_hex(&raw) == expected,
        // Revised generations (`g<N>-r<rev>`) and explicit empty digests MUST
        // never bypass SHA verification (`F3`).
        Some(_) => false,
        None => !revised,
    };
    Ok((index, storage_dir.to_string(), sha_ok))
}

pub fn read_index_at_relative_checked(
    read_root: &Path,
    relative: &str,
    generation: u64,
    expected_sha: Option<&str>,
) -> Result<Value, &'static str> {
    let (index, _storage_dir, sha_ok) =
        read_index_with_sha_status(read_root, relative, generation, expected_sha)?;
    if !sha_ok {
        return Err("index_corrupt");
    }
    Ok(index)
}

pub fn generation_index_sha(generation: &Value) -> Option<&str> {
    generation
        .get("retrieval")
        .and_then(|retrieval| retrieval.get("sha256"))
        .and_then(Value::as_str)
}

/// The retrieval index path for one generation as recorded in
/// `derived/state.json`, falling back to the canonical fresh-build layout only
/// when the field is absent (an older state).
pub fn generation_index_path(generation: &Value, number: u64) -> String {
    generation
        .get("retrieval")
        .and_then(|retrieval| retrieval.get("path"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| retrieval_index_rel(number))
}

/// The current derived generation number and its retrieval index document.
///
/// Shared by the session mapping (which must also honour `index.access`) and the
/// semantic loader. `None` means there is no readable derived generation.
pub fn read_current_index(read_root: &Path) -> Result<Option<(u64, Value)>, &'static str> {
    for attempt in 0..2 {
        match read_current_index_once(read_root) {
            Err("index_absent" | "index_corrupt") if attempt == 0 => continue,
            other => return other,
        }
    }
    unreachable!()
}

fn read_current_index_once(read_root: &Path) -> Result<Option<(u64, Value)>, &'static str> {
    let raw =
        match crate::replay::read_contained_regular_file(read_root, &["derived", "state.json"]) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("index_unreadable"),
        };
    let state: Value = serde_json::from_slice(&raw).map_err(|_| "index_unreadable")?;
    let Some(generations) = state.get("generations").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(generation) = generations.iter().max_by_key(|generation| {
        generation
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }) else {
        return Ok(None);
    };
    let number = generation.get("generation").and_then(Value::as_u64);
    let Some(number) = number else {
        return Ok(None);
    };
    if generation.get("status").and_then(Value::as_str) == Some("rebuilding") {
        return Err("index_rebuilding");
    }
    let identity_ok = generation
        .get("identity")
        .and_then(|identity| serde_json::from_value::<ReplayIdentity>(identity.clone()).ok())
        .map(|identity| identity == ReplayIdentity::current())
        .unwrap_or(false);
    if !identity_ok {
        return Err("index_identity_mismatch");
    }
    let index = read_index_at_relative_checked(
        read_root,
        &generation_index_path(generation, number),
        number,
        generation_index_sha(generation),
    )?;
    Ok(Some((number, index)))
}

/// Load and validate the semantic generation for one query.
///
/// Generations are scanned newest-first and the first one whose generator key
/// matches the configured model is used. A model switch therefore allocates a new
/// generation while an older model's generation stays readable. `domain` is the
/// effective access domain: an index whose frozen access labels do not contain it
/// is not used (fail-closed), independent of the record-level predicate.
pub fn load(read_root: &Path, domain: &str, plan: &EmbeddingPlan) -> SemanticIndex {
    // If a concurrent replay committed and reaped an older revision between
    // reading `state.json` and opening its artifacts, retry once on fresh state.
    for attempt in 0..2 {
        let loaded = load_once(read_root, domain, plan);
        let vanished = loaded.status == SemanticIndexStatus::Degraded
            && matches!(
                loaded.reason.as_deref(),
                Some(
                    "index_absent"
                        | "index_corrupt"
                        | "semantic_units_missing"
                        | "semantic_vectors_missing"
                )
            );
        if vanished && attempt == 0 {
            continue;
        }
        return loaded;
    }
    unreachable!()
}

fn load_once(read_root: &Path, domain: &str, plan: &EmbeddingPlan) -> SemanticIndex {
    let raw =
        match crate::replay::read_contained_regular_file(read_root, &["derived", "state.json"]) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return SemanticIndex::degraded("semantic_index_absent")
            }
            Err(_) => return SemanticIndex::degraded("index_unreadable"),
        };
    let state: Value = match serde_json::from_slice(&raw) {
        Ok(state) => state,
        Err(_) => return SemanticIndex::degraded("index_unreadable"),
    };
    load_from_state(read_root, domain, plan, &state)
}

/// [`load`] for a caller that already parsed `derived/state.json` (the archive
/// search reads it once for both the session map and this loader).
pub fn load_with_state(
    read_root: &Path,
    domain: &str,
    plan: &EmbeddingPlan,
    state: &Value,
) -> SemanticIndex {
    let loaded = load_from_state(read_root, domain, plan, state);
    // A concurrent replay may reap the artifacts named by an already-read
    // state; retry once from fresh state exactly like `load`.
    if loaded.status == SemanticIndexStatus::Degraded
        && matches!(
            loaded.reason.as_deref(),
            Some(
                "index_absent"
                    | "index_corrupt"
                    | "semantic_units_missing"
                    | "semantic_vectors_missing"
            )
        )
    {
        return load_once(read_root, domain, plan);
    }
    loaded
}

fn load_from_state(
    read_root: &Path,
    domain: &str,
    plan: &EmbeddingPlan,
    state: &Value,
) -> SemanticIndex {
    let Some(generations) = state.get("generations").and_then(Value::as_array) else {
        return SemanticIndex::degraded("semantic_index_absent");
    };
    let mut ordered: Vec<&Value> = generations.iter().collect();
    ordered.sort_by_key(|generation| {
        std::cmp::Reverse(
            generation
                .get("generation")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
    });
    let wanted = plan.generation_key();
    let mut absent_reason = "semantic_index_absent";
    for generation in ordered {
        let Some(number) = generation.get("generation").and_then(Value::as_u64) else {
            continue;
        };
        if generation.get("status").and_then(Value::as_str) == Some("rebuilding") {
            absent_reason = "index_rebuilding";
            continue;
        }
        let identity_ok = generation
            .get("identity")
            .and_then(|identity| serde_json::from_value::<ReplayIdentity>(identity.clone()).ok())
            .map(|identity| identity == ReplayIdentity::current())
            .unwrap_or(false);
        if !identity_ok {
            absent_reason = "index_identity_mismatch";
            continue;
        }
        let (document, storage_dir, sha_ok) = match read_index_with_sha_status(
            read_root,
            &generation_index_path(generation, number),
            number,
            generation_index_sha(generation),
        ) {
            Ok(triple) => triple,
            Err(reason) => {
                absent_reason = reason;
                continue;
            }
        };
        let generator = document.get("generator").unwrap_or(&Value::Null);
        let kind = generator.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "embedding" {
            absent_reason = "semantic_index_lexical_generator";
            continue;
        }
        let key = generator
            .get("generationKey")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if key != wanted {
            absent_reason = "semantic_generation_mismatch";
            continue;
        }
        // Quantization is part of the generation metadata: an int8 generation
        // built by an earlier build has no `quantization` field (or names
        // `int8`) and must not be scored with int4 decoding. Report the
        // generation as mismatched so replay rebuilds a full new generation.
        let quantization = generator.get("quantization").and_then(Value::as_str);
        if quantization != Some(VECTORS_QUANTIZATION) {
            absent_reason = "semantic_generation_mismatch";
            continue;
        }
        let loaded = load_document(
            read_root,
            number,
            &storage_dir,
            generation,
            &document,
            domain,
            plan,
        );
        if loaded.status == SemanticIndexStatus::Available && !sha_ok {
            return SemanticIndex::degraded("index_corrupt");
        }
        return loaded;
    }
    SemanticIndex::degraded(absent_reason)
}

fn load_document(
    read_root: &Path,
    generation: u64,
    expected_storage_dir: &str,
    generation_entry: &Value,
    document: &Value,
    domain: &str,
    plan: &EmbeddingPlan,
) -> SemanticIndex {
    let key = document
        .get("generator")
        .and_then(|generator| generator.get("generationKey"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let access: Vec<String> = document
        .get("access")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|value| value.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if access.is_empty() || !access.iter().any(|label| label == domain) {
        return SemanticIndex::degraded("semantic_access_restricted");
    }
    let Some(vectors) = document.get("vectors") else {
        return SemanticIndex::degraded("semantic_vectors_missing");
    };
    let dimension = vectors
        .get("dimension")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if dimension != plan.spec.dimension as usize || dimension == 0 {
        return SemanticIndex::degraded("semantic_dimension_mismatch");
    }
    if vectors.get("quantization").and_then(Value::as_str) != Some(VECTORS_QUANTIZATION) {
        return SemanticIndex::degraded("semantic_quantization_unsupported");
    }
    let Some(units_table) = document.get("unitsTable") else {
        return SemanticIndex::degraded("semantic_units_missing");
    };
    let Some(table_path) = generation_entry
        .get("retrieval")
        .and_then(|entry| entry.get("unitsTable"))
        .and_then(|table| table.get("path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .or_else(|| units_table.get("path").and_then(Value::as_str))
    else {
        return SemanticIndex::degraded("semantic_units_missing");
    };
    let Some(table_sha) = units_table.get("sha256").and_then(Value::as_str) else {
        return SemanticIndex::degraded("semantic_units_missing");
    };
    let Ok((table_dir, table_segments)) =
        parse_derived_retrieval_segments(table_path, generation, "retrieval/units.bin")
    else {
        return SemanticIndex::degraded("semantic_units_corrupt");
    };
    if table_dir != expected_storage_dir {
        return SemanticIndex::degraded("semantic_units_corrupt");
    }
    let table_bytes = match crate::replay::read_contained_regular_file(read_root, &table_segments) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SemanticIndex::degraded("semantic_units_missing")
        }
        Err(_) => return SemanticIndex::degraded("semantic_units_corrupt"),
    };
    if sha256_hex(&table_bytes) != table_sha {
        return SemanticIndex::degraded("semantic_units_corrupt");
    }
    let unit_entries = match decode_unit_table(&table_bytes) {
        Ok(rows) => rows,
        Err(_) => return SemanticIndex::degraded("semantic_units_corrupt"),
    };
    let count = vectors.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
    if count != unit_entries.len() {
        return SemanticIndex::degraded("semantic_vectors_incomplete");
    }
    let Some(path) = generation_entry
        .get("retrieval")
        .and_then(|entry| entry.get("vectors"))
        .and_then(|vec| vec.get("path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .or_else(|| vectors.get("path").and_then(Value::as_str))
    else {
        return SemanticIndex::degraded("semantic_vectors_missing");
    };
    let Some(expected_sha) = vectors.get("sha256").and_then(Value::as_str) else {
        return SemanticIndex::degraded("semantic_vectors_missing");
    };
    let Ok((vectors_dir, vectors_segments)) =
        parse_derived_retrieval_segments(path, generation, "retrieval/vectors.bin")
    else {
        return SemanticIndex::degraded("semantic_vectors_corrupt");
    };
    if vectors_dir != expected_storage_dir {
        return SemanticIndex::degraded("semantic_vectors_corrupt");
    }
    let bytes = match crate::replay::read_contained_regular_file(read_root, &vectors_segments) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SemanticIndex::degraded("semantic_vectors_missing")
        }
        Err(_) => return SemanticIndex::degraded("semantic_vectors_corrupt"),
    };
    if sha256_hex(&bytes) != expected_sha {
        return SemanticIndex::degraded("semantic_vectors_corrupt");
    }
    let row_bytes = quantized_row_bytes(dimension);
    if bytes.len() != count.saturating_mul(row_bytes) {
        return SemanticIndex::degraded("semantic_vectors_corrupt");
    }
    let mut rows = Vec::with_capacity(count);
    let mut lookup = BTreeMap::new();
    for (index, unit) in unit_entries.iter().enumerate() {
        let Some(row) = VectorRow::from_bytes(
            &bytes[index * row_bytes..(index + 1) * row_bytes],
            dimension,
        ) else {
            return SemanticIndex::degraded("semantic_vectors_corrupt");
        };
        rows.push(row);
        lookup.insert(unit.unit_sha256.clone(), index);
    }
    SemanticIndex {
        status: SemanticIndexStatus::Available,
        reason: None,
        generation: Some(generation),
        generation_key: Some(key),
        dimension,
        units: count,
        access,
        rows,
        lookup,
    }
}

/// Reciprocal-rank fusion of one lexical and one semantic candidate list.
///
/// `lexical` / `semantic` are hit ids in rank order. The fused score is
/// `1/(k + lexical_rank) + 1/(k + semantic_rank)` (a missing list contributes 0),
/// which is order-preserving, model-free and explainable.
pub fn rrf_score(lexical_rank: Option<usize>, semantic_rank: Option<usize>) -> f64 {
    let mut score = 0.0;
    if let Some(rank) = lexical_rank {
        score += 1.0 / (RRF_K + (rank + 1) as f64);
    }
    if let Some(rank) = semantic_rank {
        score += 1.0 / (RRF_K + (rank + 1) as f64);
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::semantic::embed::fake_vector;
    use crate::recall::semantic::model::Normalization;

    #[test]
    fn int4_round_trip_keeps_direction() {
        let vector = fake_vector("缓存失效策略", 64, Normalization::L2);
        let bytes = quantize_vector(&vector);
        assert_eq!(bytes.len(), quantized_row_bytes(64));
        let row = VectorRow::from_bytes(&bytes, 64).unwrap();
        let norm = vector_norm(&vector);
        let same = row.similarity(&vector, norm);
        assert!(same > 0.98, "{same}");
        let other = fake_vector("完全不同的内容", 64, Normalization::L2);
        let different = row.similarity(&other, vector_norm(&other));
        assert!(different < same, "{different} vs {same}");
    }

    #[test]
    fn int4_packing_round_trips_signed_boundaries() {
        let vector = vec![10.0, -10.0, 0.0, 5.0, -5.0, 1.0];
        let bytes = quantize_vector(&vector);
        assert_eq!(bytes.len(), quantized_row_bytes(6));
        // Low nibble = even dimension, high nibble = odd dimension; negative
        // values use two's complement (`-7` -> `0x9`, `-4` -> `0xc`).
        assert_eq!(&bytes[4..], &[0x97, 0x40, 0x1c]);
        let row = VectorRow::from_bytes(&bytes, 6).unwrap();
        assert_eq!(row.values, vec![7, -7, 0, 4, -4, 1]);
        let scale = row.scale;
        assert!((row.values[0] as f32 * scale - 10.0).abs() < 1e-4);
        assert!((row.values[1] as f32 * scale + 10.0).abs() < 1e-4);
        let zero = VectorRow::from_bytes(&quantize_vector(&[0.0, 0.0]), 2).unwrap();
        assert_eq!(zero.similarity(&[1.0, 1.0], vector_norm(&[1.0, 1.0])), 0.0);
    }

    #[test]
    fn int4_odd_dimension_pads_the_last_byte() {
        let vector = fake_vector("odd dimension", 5, Normalization::L2);
        let bytes = quantize_vector(&vector);
        assert_eq!(bytes.len(), quantized_row_bytes(5));
        assert_eq!(bytes.len(), VECTOR_SCALE_BYTES + 3);
        assert_eq!(bytes[bytes.len() - 1] & 0xf0, 0);
        let row = VectorRow::from_bytes(&bytes, 5).unwrap();
        assert_eq!(row.values.len(), 5);
        let same = row.similarity(&vector, vector_norm(&vector));
        assert!(same > 0.98, "{same}");
        // Truncated or padded rows are rejected by exact length. Dimensions 5
        // and 6 share a byte count (the odd dimension merely leaves the last
        // high nibble unused); the index dimension decides the row length.
        assert!(VectorRow::from_bytes(&bytes, 4).is_none());
        assert!(VectorRow::from_bytes(&bytes, 7).is_none());
        assert!(VectorRow::from_bytes(&bytes[..bytes.len() - 1], 5).is_none());
    }

    #[test]
    fn rrf_prefers_a_hit_found_by_both_lists() {
        let both = rrf_score(Some(2), Some(4));
        let lexical_only = rrf_score(Some(0), None);
        assert!(both > lexical_only);
        assert!(rrf_score(Some(0), None) > rrf_score(Some(1), None));
        assert_eq!(rrf_score(None, None), 0.0);
    }

    #[test]
    fn binary_unit_table_round_trips_and_rejects_bad_rows() {
        let rows = vec![
            UnitRow {
                unit_sha256: "ab".repeat(32),
                unit_type: "message:user".to_string(),
                source_key: "cd".repeat(16),
                record_sha256: "ef".repeat(32),
                line: Some(3),
                text_bytes: 42,
                turn: 2,
                access: vec!["default".to_string()],
            },
            UnitRow {
                unit_sha256: "12".repeat(32),
                unit_type: "tool_result".to_string(),
                source_key: "34".repeat(16),
                record_sha256: "56".repeat(32),
                line: None,
                text_bytes: 7,
                turn: 0,
                access: vec!["work".to_string(), "default".to_string()],
            },
        ];
        let encoded = encode_unit_table(&rows).unwrap();
        assert_eq!(decode_unit_table(&encoded).unwrap(), rows);
        assert_eq!(encoded, encode_unit_table(&rows).unwrap());

        let mut broken = rows.clone();
        broken[0].unit_sha256 = "not-a-hash".to_string();
        assert!(encode_unit_table(&broken).is_err());
        assert!(decode_unit_table(&encoded[..encoded.len() - 1]).is_err());
    }

    #[test]
    fn quantization_is_deterministic() {
        let vector = fake_vector("determinism", 32, Normalization::L2);
        assert_eq!(quantize_vector(&vector), quantize_vector(&vector));
    }

    // ---- Tier-2 AVX2 parity ----------------------------------------------

    /// Dimensions the dispatch must survive: sub-8 tails, 8/16 chunk
    /// boundaries, and the production embedding dimensions.
    const PARITY_DIMENSIONS: [usize; 17] = [
        1, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 128, 384, 512, 768, 1024, 1536,
    ];

    /// Tiny deterministic LCG: the corpus must not depend on an external RNG.
    struct Lcg(u64);

    impl Lcg {
        fn next_byte(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u8
        }

        /// Full decoded nibble domain, including the `-8` a raw `0x8` decodes
        /// to.
        fn next_nibble(&mut self) -> i8 {
            (self.next_byte() % 16) as i8 - 8
        }

        fn next_unit(&mut self) -> f32 {
            (self.next_byte() as f32 / 255.0) * 2.0 - 1.0
        }
    }

    #[test]
    fn vector_math_matches_the_portable_reference_across_dimensions() {
        let mut rng = Lcg(0x5eed);
        for &dim in &PARITY_DIMENSIONS {
            let values: Vec<i8> = (0..dim).map(|_| rng.next_nibble()).collect();
            let query: Vec<f32> = (0..dim).map(|_| rng.next_unit()).collect();
            for scale in [1e-6_f32, 1e6_f32] {
                let reference = dot_i8_f32_scaled_reference(&values, scale, &query);
                #[cfg(target_arch = "x86_64")]
                if std::is_x86_feature_detected!("avx2") {
                    let accelerated = unsafe { dot_i8_f32_scaled_avx2(&values, scale, &query) };
                    // Bit-identical by construction (same operation tree, no
                    // FMA), so exact equality is the gate, not a tolerance.
                    assert_eq!(accelerated, reference, "dot dim {dim} scale {scale}");
                }
                let dispatched = dot_i8_f32_scaled(&values, scale, &query);
                assert_eq!(dispatched, reference as f32, "dot dim {dim} scale {scale}");
                assert!(dispatched.is_finite());
            }

            let sum_squares: i64 = values
                .iter()
                .map(|&value| (value as i32 * value as i32) as i64)
                .sum();
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                let accelerated = unsafe { norm_i8_sum_squares_avx2(&values) };
                assert_eq!(accelerated, sum_squares, "norm dim {dim}");
            }
            assert_eq!(norm_i8_sum_squares(&values), sum_squares, "norm dim {dim}");

            let f32_vector: Vec<f32> = (0..dim).map(|_| rng.next_unit()).collect();
            let squares = vector_sum_of_squares_reference(&f32_vector);
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                let accelerated = unsafe { vector_sum_of_squares_avx2(&f32_vector) };
                assert_eq!(accelerated, squares, "norm32 dim {dim}");
            }
            assert_eq!(
                vector_sum_of_squares(&f32_vector),
                squares,
                "norm32 dim {dim}"
            );
        }
    }

    #[test]
    fn norm_is_zero_iff_every_value_is_zero_and_survives_edge_scales() {
        let scale = 0.25_f32;
        let zeros = vec![0_i8; 33];
        assert_eq!(norm_i8_sum_squares(&zeros), 0);
        assert_eq!(norm_i8_scaled(&zeros, scale), 0.0);
        let extremes: Vec<i8> = [vec![-8_i8; 17], vec![7; 17]].concat();
        assert!(norm_i8_scaled(&extremes, scale) > 0.0);
        assert!(norm_i8_scaled(&extremes, scale).is_finite());
        for scale in [1e-6_f32, 1e6_f32] {
            let reference: i64 = extremes
                .iter()
                .map(|&value| (value as i32 * value as i32) as i64)
                .sum();
            assert_eq!(norm_i8_sum_squares(&extremes), reference);
            let expected = ((reference as f64).sqrt() * (scale as f64)) as f32;
            assert_eq!(norm_i8_scaled(&extremes, scale), expected);
        }
    }

    #[test]
    fn vector_norm_keeps_subnormal_squares_and_stays_finite_for_huge_inputs() {
        assert_eq!(vector_norm(&[0.0_f32; 17]), 0.0);
        // 1e-30² is below the f32 subnormal floor and 1e-44 is itself a
        // subnormal: an f32 product flushes both to zero, the f64 product
        // keeps them.
        let tiny = vec![1e-30_f32; 40];
        assert!(vector_norm(&tiny) > 0.0);
        let subnormal = vec![1e-44_f32; 40];
        assert!(vector_norm(&subnormal) > 0.0);
        // 1e18² stays inside the f32 range both per term and after the sqrt.
        let huge = vec![1.0e18_f32; 16];
        assert!(vector_norm(&huge).is_finite());
    }

    #[test]
    fn similarity_ranking_is_identical_to_the_portable_reference() {
        fn ranked_order(
            rows: &[VectorRow],
            query: &[f32],
            query_norm: f32,
            accelerated: bool,
        ) -> Vec<usize> {
            let mut order: Vec<usize> = (0..rows.len()).collect();
            order.sort_by(|&a, &b| {
                let score = |row: &VectorRow| {
                    if accelerated {
                        row.similarity(query, query_norm)
                    } else {
                        let dot: f32 =
                            dot_i8_f32_scaled_reference(&row.values, row.scale, query) as f32;
                        (dot as f64) / (row.norm as f64 * query_norm as f64)
                    }
                };
                score(&rows[b]).total_cmp(&score(&rows[a])).then(a.cmp(&b))
            });
            order
        }

        let dim = 128;
        let query = fake_vector("排序稳定性: 部署回滚策略", dim, Normalization::L2);
        let query_norm = vector_norm(&query);
        let labels = ["缓存失效", "锁竞争", "索引重建", "部署回滚"];
        let rows: Vec<VectorRow> = (0..200)
            .map(|index| {
                let vector = fake_vector(
                    &format!("候选单元 {index} {}", labels[index % 4]),
                    dim,
                    Normalization::L2,
                );
                VectorRow::from_bytes(&quantize_vector(&vector), dim).unwrap()
            })
            .collect();
        let dispatched = ranked_order(&rows, &query, query_norm, true);
        let reference = ranked_order(&rows, &query, query_norm, false);
        assert_eq!(dispatched, reference);
        let again = ranked_order(&rows, &query, query_norm, true);
        assert_eq!(dispatched, again);
    }

    #[test]
    fn v6_scoring_matches_legacy_f32_ranking_and_acceptance_bounds() {
        // Direct comparison against the pre-v6 sequential `f32` formula across
        // production embedding dimensions (`FIN-F19`).
        fn legacy_f32_similarity(row: &VectorRow, query: &[f32]) -> f64 {
            let legacy_row_norm: f32 = row
                .values
                .iter()
                .map(|value| {
                    let scaled = *value as f32 * row.scale;
                    scaled * scaled
                })
                .sum::<f32>()
                .sqrt();
            let legacy_query_norm: f32 = query.iter().map(|v| v * v).sum::<f32>().sqrt();
            if legacy_row_norm == 0.0 || legacy_query_norm == 0.0 {
                return 0.0;
            }
            let dot: f32 = row
                .values
                .iter()
                .zip(query.iter())
                .map(|(v, q)| *v as f32 * row.scale * *q)
                .sum();
            (dot as f64) / (legacy_row_norm as f64 * legacy_query_norm as f64)
        }

        for dim in [4usize, 64, 128, 384, 512, 768, 1024, 1536] {
            let query = fake_vector("v6 scoring parity baseline query", dim, Normalization::L2);
            let query_norm = vector_norm(&query);
            let rows: Vec<VectorRow> = (0..64)
                .map(|index| {
                    let vector = fake_vector(
                        &format!("corpus unit {index} dim {dim}"),
                        dim,
                        Normalization::L2,
                    );
                    VectorRow::from_bytes(&quantize_vector(&vector), dim).unwrap()
                })
                .collect();
            let mut max_abs_diff = 0.0_f64;
            for row in &rows {
                let v6 = row.similarity(&query, query_norm);
                let legacy = legacy_f32_similarity(row, &query);
                max_abs_diff = max_abs_diff.max((v6 - legacy).abs());
            }
            assert!(
                max_abs_diff < 5e-6,
                "dim {dim}: max_abs_diff {max_abs_diff} exceeded tolerance vs legacy f32"
            );
            let mut order_v6: Vec<usize> = (0..rows.len()).collect();
            order_v6.sort_by(|&a, &b| {
                rows[b]
                    .similarity(&query, query_norm)
                    .total_cmp(&rows[a].similarity(&query, query_norm))
                    .then(a.cmp(&b))
            });
            let mut order_legacy: Vec<usize> = (0..rows.len()).collect();
            order_legacy.sort_by(|&a, &b| {
                legacy_f32_similarity(&rows[b], &query)
                    .total_cmp(&legacy_f32_similarity(&rows[a], &query))
                    .then(a.cmp(&b))
            });
            // Every pair separated by more than the float32 quantization noise
            // floor (`1e-5`) keeps its exact relative rank between legacy f32
            // and v6 8-lane f64 AVX2 scoring.
            for window in order_legacy.windows(2).take(15) {
                let (a, b) = (window[0], window[1]);
                let gap = legacy_f32_similarity(&rows[a], &query)
                    - legacy_f32_similarity(&rows[b], &query);
                if gap > 1e-5 {
                    let pos_a = order_v6.iter().position(|&id| id == a).unwrap();
                    let pos_b = order_v6.iter().position(|&id| id == b).unwrap();
                    assert!(
                        pos_a < pos_b,
                        "dim {dim}: distinct candidates {a} and {b} (gap={gap}) inverted"
                    );
                }
            }
        }
    }

    /// The production acceptance gates decide on comparisons against fixed
    /// thresholds (`recall/semantic/relevance.rs`), not on raw scores, so
    /// parity must hold on the *verdicts*: the dispatched (`VectorRow::similarity`)
    /// and portable reference paths must classify every candidate identically
    /// at each gate boundary, including the aggregations rule a/c consume
    /// (`FIN-F19`).
    ///
    /// The two paths claim **bit-identical** scores on all finite inputs, so
    /// the comparison asserts the bits themselves — no tolerance band, and in
    /// particular no exclusion band around a threshold that could swallow a
    /// material verdict crossing (reference 0.639995 / dispatched 0.640100
    /// flipping the 0.64 gate). The reference recomputes every input from the
    /// raw bytes — row norm, query norm and dot — instead of reusing the
    /// dispatched path's stored `row.norm`, so a norm-side divergence is caught
    /// too. On AVX2 hardware the dispatched path is additionally proven to be
    /// the AVX2 kernel by comparing against a direct kernel call.
    #[test]
    fn production_acceptance_gates_classify_identically_under_both_scoring_paths() {
        use crate::recall::semantic::relevance::{
            SEMANTIC_ACCEPT_SIMILARITY, SEMANTIC_SUPPORT_SIMILARITY, SEMANTIC_SUPPORT_UNITS,
            SEMANTIC_TURN_MAX_SIMILARITY,
        };

        let dim = 384usize;
        let query = fake_vector("production gate parity query", dim, Normalization::L2);
        // Independent portable query norm — same arithmetic tree as the
        // production `vector_norm` (`f64` sum of squares, `sqrt`, narrow to
        // `f32`), computed from the query values instead of trusting the
        // dispatched function.
        let reference_query_norm: f32 = {
            let sum: f64 = query
                .iter()
                .map(|value| (*value as f64) * (*value as f64))
                .sum();
            (sum.sqrt()) as f32
        };
        let query_norm = vector_norm(&query);
        // Blend the query with deterministic noise across the corpus so the
        // candidates straddle every gate threshold from both sides.
        let blend_row = |blend: f32, seed: usize| -> VectorRow {
            let mut vector = query.clone();
            for (position, value) in vector.iter_mut().enumerate() {
                let noise = ((seed
                    .wrapping_mul(2654435761)
                    .wrapping_add(position.wrapping_mul(97))
                    % 2000) as f32
                    / 1000.0)
                    - 1.0;
                *value = *value * (1.0 - blend) + noise * blend;
            }
            VectorRow::from_bytes(&quantize_vector(&vector), dim).unwrap()
        };
        let mut rows: Vec<VectorRow> = (0..384usize)
            .map(|index| blend_row(index as f32 / 384.0, index))
            .collect();

        // Near-threshold inputs: for every gate threshold, binary-search a
        // blend that lands within `1e-4` of the threshold so verdicts are
        // decided on both sides of the actual boundary — a fixture whose
        // scores all sit far from the gates would exercise verdict equality
        // without ever taking a boundary decision (`FIN-F19` audit round 2).
        let score_at_blend = |blend: f32, seed: usize| -> f64 {
            blend_row(blend, seed).similarity(&query, query_norm)
        };
        for threshold in [
            SEMANTIC_ACCEPT_SIMILARITY,
            SEMANTIC_TURN_MAX_SIMILARITY,
            SEMANTIC_SUPPORT_SIMILARITY,
        ] {
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            let mut blend = 0.5f32;
            let mut score = score_at_blend(blend, 7777);
            for _ in 0..48 {
                blend = (lo + hi) / 2.0;
                score = score_at_blend(blend, 7777);
                if score >= threshold {
                    lo = blend;
                } else {
                    hi = blend;
                }
            }
            assert!(
                (score - threshold).abs() < 5e-4,
                "near-boundary search failed for {threshold}: score {score} (int4 quantization \
                 puts the reachable step at ~2.4e-4 per blend level)"
            );
            rows.push(blend_row(blend, 7777));
        }
        let dispatched: Vec<f64> = rows
            .iter()
            .map(|row| row.similarity(&query, query_norm))
            .collect();
        let reference: Vec<f64> = rows
            .iter()
            .map(|row| {
                // The production cosine narrows the dot to `f32` before
                // dividing by the norms; the portable reference must follow the
                // exact same arithmetic tree or the verdict comparison is
                // meaningless.
                let dot = dot_i8_f32_scaled_reference(&row.values, row.scale, &query);
                // Independent portable row norm: exact `i64` sum of squares
                // over the nibble domain, then the production tree
                // `((sum as f64).sqrt() * (scale as f64)) as f32` — never the
                // dispatched path's stored `row.norm`.
                let sum_squares: i64 = row
                    .values
                    .iter()
                    .map(|&value| (value as i32 * value as i32) as i64)
                    .sum();
                let row_norm = ((sum_squares as f64).sqrt() * (row.scale as f64)) as f32;
                (dot as f32 as f64) / (row_norm as f64 * reference_query_norm as f64)
            })
            .collect();

        // Bit identity is the claim, so it is the assertion: no noise floor,
        // no exclusion band — a single diverging bit near any gate is a
        // material verdict risk and fails the test.
        for (index, (dispatched_score, reference_score)) in
            dispatched.iter().zip(&reference).enumerate()
        {
            assert_eq!(
                dispatched_score.to_bits(),
                reference_score.to_bits(),
                "candidate {index}: dispatched {dispatched_score:e} and reference \
                 {reference_score:e} are not bit-identical"
            );
        }

        // The fixture must really straddle every gate from both sides, or the
        // verdict assertions below are vacuous.
        for threshold in [
            SEMANTIC_ACCEPT_SIMILARITY,
            SEMANTIC_TURN_MAX_SIMILARITY,
            SEMANTIC_SUPPORT_SIMILARITY,
        ] {
            assert!(
                dispatched.iter().any(|score| *score >= threshold),
                "fixture must produce candidates at or above {threshold}"
            );
            assert!(
                dispatched.iter().any(|score| *score < threshold),
                "fixture must produce candidates below {threshold}"
            );
        }
        for (dispatched_score, reference_score) in dispatched.iter().zip(&reference) {
            for threshold in [
                SEMANTIC_ACCEPT_SIMILARITY,
                SEMANTIC_TURN_MAX_SIMILARITY,
                SEMANTIC_SUPPORT_SIMILARITY,
            ] {
                assert_eq!(
                    *dispatched_score >= threshold,
                    *reference_score >= threshold,
                    "gate verdict diverged at {threshold}: dispatched {dispatched_score} vs \
                     reference {reference_score}"
                );
            }
        }

        // Rule c consumes the count of supporting units per turn; the counts
        // derived from each path must agree (one synthetic turn per 8
        // candidates, `SEMANTIC_SUPPORT_UNITS = 2`).
        let mut any_turn_above = false;
        let mut any_turn_below = false;
        for (chunk_index, group) in dispatched.chunks(8).enumerate() {
            let reference_group = &reference[chunk_index * 8..chunk_index * 8 + group.len()];
            let dispatched_support = group
                .iter()
                .filter(|score| **score >= SEMANTIC_SUPPORT_SIMILARITY)
                .count();
            let reference_support = reference_group
                .iter()
                .filter(|score| **score >= SEMANTIC_SUPPORT_SIMILARITY)
                .count();
            assert_eq!(
                dispatched_support, reference_support,
                "support-unit count diverged: dispatched {dispatched_support} vs reference \
                 {reference_support}"
            );
            assert_eq!(
                dispatched_support >= SEMANTIC_SUPPORT_UNITS,
                reference_support >= SEMANTIC_SUPPORT_UNITS,
                "support-unit verdict diverged: dispatched {dispatched_support} vs reference \
                 {reference_support}"
            );
            // The fixture must cover the support-count transition itself:
            // turns both above and below the `SEMANTIC_SUPPORT_UNITS` rule.
            any_turn_above |= dispatched_support >= SEMANTIC_SUPPORT_UNITS;
            any_turn_below |= dispatched_support < SEMANTIC_SUPPORT_UNITS;
        }
        assert!(
            any_turn_above && any_turn_below,
            "fixture must cover the support-count transition (turns on both sides of \
             {SEMANTIC_SUPPORT_UNITS})"
        );

        // The one-to-two support transition is pinned at the boundary: the
        // last three appended rows are the near-boundary candidates (accept,
        // turn-max, support), so a turn of [near-support, clearly-above,
        // clearly-below ×6] lands exactly on the rule edge — its supporter
        // count is `SEMANTIC_SUPPORT_UNITS` or one below, never further.
        let support_near = *dispatched.last().unwrap();
        let clearly_above = dispatched.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let clearly_below = dispatched
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min)
            .min(SEMANTIC_SUPPORT_SIMILARITY - 0.1);
        let turn = [
            support_near,
            clearly_above,
            clearly_below,
            clearly_below,
            clearly_below,
            clearly_below,
            clearly_below,
            clearly_below,
        ];
        let supporters = turn
            .iter()
            .filter(|score| **score >= SEMANTIC_SUPPORT_SIMILARITY)
            .count();
        assert!(
            supporters == SEMANTIC_SUPPORT_UNITS || supporters == SEMANTIC_SUPPORT_UNITS - 1,
            "the support transition must sit at the near-boundary candidate: \
             supporters={supporters} (near score {support_near})"
        );

        // On AVX2 hardware the dispatched path must be the AVX2 kernel: a
        // dispatch regression that silently fell back to the portable
        // reference would make every comparison above pass vacuously, because
        // the two kernels are bit-identical. The observable backend selection
        // (`dot_dispatch_backend`, the same runtime probe the dispatch uses)
        // is asserted directly, plus the bit identity against the kernel.
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") {
            assert_eq!(
                dot_dispatch_backend(),
                "avx2",
                "the dispatched backend must be the AVX2 kernel on AVX2 hardware"
            );
            for (index, row) in rows.iter().enumerate() {
                let kernel =
                    unsafe { dot_i8_f32_scaled_avx2(&row.values, row.scale, &query) as f32 };
                let dispatched_dot = dot_i8_f32_scaled(&row.values, row.scale, &query);
                assert_eq!(
                    kernel.to_bits(),
                    dispatched_dot.to_bits(),
                    "candidate {index}: the dispatched dot is not the AVX2 kernel result"
                );
            }
        }
    }
}
