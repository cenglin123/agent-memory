//! Each successful sub-batch is durable before another request is sent. Only
//! a reproducible input failure with a healthy control is skipped this round.
use super::{checkpoint::Stage, quantize_vector, EmbeddingPlan, PreviousCache, MAX_BATCH};
use crate::recall::semantic::embed::EmbedError;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// New edits get the first slot but at least half the batch drains old work.
/// Recompute from current outstanding inputs on every restart.
pub(super) fn order<'a>(keys: impl Iterator<Item = (i64, &'a str)>) -> VecDeque<&'a str> {
    let mut ordered: Vec<_> = keys.collect();
    // Preserve metadata order (including rowid) on timestamp ties.
    ordered.sort_by_key(|(ts, _)| *ts);
    ordered.into_iter().map(|(_, key)| key).collect()
}

pub(super) struct Work<'a, 'r> {
    pub plan: &'a EmbeddingPlan,
    pub previous: &'a mut PreviousCache,
    pub stage: &'a mut Stage<'r>,
    pub embedded: &'a mut BTreeSet<String>,
    pub isolated: &'a mut BTreeSet<String>,
    pub current: &'a dyn Fn() -> bool,
}

impl Work<'_, '_> {
    pub(super) fn run(
        &mut self,
        mut queue: VecDeque<&str>,
        mut pending: BTreeMap<String, (String, bool)>,
    ) -> Result<(), String> {
        while !queue.is_empty() {
            let mut hashes = Vec::new();
            let mut roles = Vec::new();
            let mut texts = Vec::new();
            for n in 0..MAX_BATCH {
                let next = if n % 2 == 0 {
                    queue.pop_back()
                } else {
                    queue.pop_front()
                };
                let Some(key) = next else { break };
                if let Some((text, role)) = pending.remove(key) {
                    hashes.push(key.to_string());
                    texts.push(text);
                    roles.push(role);
                }
            }
            if !hashes.is_empty() {
                // One bad input needs at most 1 + 2*log2(MAX_BATCH) +
                // one singleton retry and one known-good control. Bound
                // diagnostics even if the backend fails on every long text.
                let mut budget = 2 * MAX_BATCH.ilog2() + 8;
                self.process(&hashes, &roles, &texts, &mut budget)?;
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        if !(self.current)() {
            return Err("current_source_unavailable".into());
        }
        Ok(())
    }

    fn request(
        &self,
        texts: &[String],
        budget: &mut u32,
    ) -> Result<Result<Vec<Vec<f32>>, EmbedError>, String> {
        self.check()?;
        if *budget == 0 {
            return Err("vectors_diagnostic_limit".into());
        }
        *budget -= 1;
        crate::cost::counter("vectors.model_requests", 1);
        let result = self.plan.embed_batch(texts);
        self.check()?;
        if let Ok(rows) = &result {
            if rows.len() != texts.len()
                || rows.iter().any(|row| {
                    row.len() != self.plan.spec.dimension as usize
                        || row.iter().any(|v| !v.is_finite())
                })
            {
                return Err("vectors_invalid_response".into());
            }
        }
        Ok(result)
    }

    fn process(
        &mut self,
        hashes: &[String],
        roles: &[bool],
        texts: &[String],
        budget: &mut u32,
    ) -> Result<(), String> {
        let vectors = match self.request(texts, budget)? {
            Ok(vectors) => vectors,
            Err(e) if !input_related(&e) => return Err(e.reason),
            Err(_) if texts.len() > 1 => {
                let mid = texts.len() / 2;
                crate::cost::counter("vectors.batch_splits", 1);
                self.process(&hashes[..mid], &roles[..mid], &texts[..mid], budget)?;
                return self.process(&hashes[mid..], &roles[mid..], &texts[mid..], budget);
            }
            Err(first) => {
                crate::cost::counter("vectors.singleton_retries", 1);
                match self.request(texts, budget)? {
                    Ok(vectors) => vectors,
                    Err(second) if second == first => {
                        crate::cost::counter("vectors.control_probes", 1);
                        self.request(&["memory".to_string()], budget)?
                            .map_err(|error| error.reason)?;
                        self.isolated.insert(hashes[0].clone());
                        self.stage.quarantine()?;
                        return Ok(());
                    }
                    Err(error) => return Err(error.reason),
                }
            }
        };
        for (key, vector) in hashes.iter().zip(vectors) {
            self.previous
                .by_input
                .insert(key.clone(), quantize_vector(&vector));
            self.embedded.insert(key.clone());
        }
        self.check()?;
        self.stage.save(hashes, roles, self.previous)
    }
}

// Never split transport failures, timeouts, overload, invalid shapes or
// protocol errors. The native endpoint reports status separately from decode.
fn input_related(error: &EmbedError) -> bool {
    match error.reason.as_str() {
        "input_too_long" | "invalid_input" | "context_length_exceeded" => true,
        "embedding_failed" => matches!(
            error.detail.as_deref(),
            Some(
                "ollama endpoint returned HTTP 400"
                    | "ollama endpoint returned HTTP 413"
                    | "ollama endpoint returned HTTP 422"
                    | "ollama endpoint returned HTTP 500"
            )
        ),
        _ => false,
    }
}
