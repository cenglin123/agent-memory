//! Core data model: events, the idempotent store, and the three-column
//! projection (acceptance / run_state / freshness).

use serde::Serialize;
use std::collections::BTreeMap;

pub const OBSERVER_AUTHORITY: &str = "self-reported";
pub const DEFAULT_HEARTBEAT_WINDOW_SECONDS: u64 = 600;

pub const ACCEPTANCE_STATES: [&str; 5] =
    ["unclaimed", "claimed", "accepted", "abandoned", "unknown"];
pub const RUN_STATES: [&str; 5] = ["waiting", "running", "stopped", "failed", "unknown"];
pub const FRESHNESS: [&str; 3] = ["fresh", "stale", "source-unavailable"];

/// Kinds the store understands; anything else is rejected at ingest.
pub const EVENT_KINDS: [&str; 8] = [
    "start",
    "end",
    "heartbeat",
    "claim",
    "accept",
    "abandon",
    "artifact",
    "observe",
];

/// One identity-bearing observation. `(source, event_id)` makes replay
/// idempotent: the same observation delivered twice is ingested once.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub event_id: String,
    pub source: &'static str,
    pub kind: String,
    /// Epoch seconds; `0` when the source cannot prove time.
    pub ts: i64,
    pub seq: i64,
    pub task_ref: Option<String>,
    pub execution_id: Option<String>,
    pub host: Option<String>,
    pub profile: Option<String>,
    pub session_id: Option<String>,
    pub outcome: Option<String>,
    pub artifact: Option<ArtifactRef>,
    pub meta: BTreeMap<String, serde_json::Value>,
}

impl Event {
    pub fn new(event_id: impl Into<String>, source: &'static str, kind: &str, ts: i64) -> Self {
        Self {
            event_id: event_id.into(),
            source,
            kind: kind.to_string(),
            ts,
            seq: 0,
            task_ref: None,
            execution_id: None,
            host: None,
            profile: None,
            session_id: None,
            outcome: None,
            artifact: None,
            meta: BTreeMap::new(),
        }
    }

    pub fn with_task(mut self, task_ref: impl Into<String>) -> Self {
        self.task_ref = Some(task_ref.into());
        self
    }

    pub fn with_execution(mut self, execution_id: impl Into<String>) -> Self {
        self.execution_id = Some(execution_id.into());
        self
    }

    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_outcome(mut self, outcome: impl Into<String>) -> Self {
        self.outcome = Some(outcome.into());
        self
    }

    pub fn with_seq(mut self, seq: i64) -> Self {
        self.seq = seq;
        self
    }

    pub fn with_meta(mut self, key: &str, value: serde_json::Value) -> Self {
        self.meta.insert(key.to_string(), value);
        self
    }

    fn ingest_key(&self) -> (String, String) {
        (self.source.to_string(), self.event_id.clone())
    }
}

/// Artifact reference: ref/type/sha256/status only — never a body or a
/// directly reachable attachment.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArtifactRef {
    pub reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub status: String,
}

/// A source's registration of a stable task identity.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Registration {
    pub task_id: String,
    pub aliases: Vec<String>,
    pub title_hint: Option<String>,
    pub owner: Option<String>,
    pub parent_task_id: Option<String>,
}

impl Registration {
    pub fn new(task_id: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            aliases: Vec::new(),
            title_hint: None,
            owner: None,
            parent_task_id: None,
        }
    }

    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    pub fn with_title(mut self, title_hint: &str) -> Self {
        self.title_hint = Some(redact_line(title_hint));
        self
    }

    pub fn with_owner(mut self, owner: Option<&str>) -> Self {
        self.owner = owner.map(str::to_string);
        self
    }

    pub fn with_parent(mut self, parent_task_id: Option<&str>) -> Self {
        self.parent_task_id = parent_task_id.map(str::to_string);
        self
    }
}

/// A collector's status line. Every collector is a self-reported observer.
#[derive(Debug, Clone, Serialize)]
pub struct SourceStatus {
    pub source: String,
    pub status: String,
    pub authority: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbound_sessions: Vec<UnboundActivity>,
}

impl SourceStatus {
    pub fn new(source: &str, status: &str) -> Self {
        Self {
            source: source.to_string(),
            status: status.to_string(),
            authority: OBSERVER_AUTHORITY.to_string(),
            detail: None,
            unbound_sessions: Vec::new(),
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// An activity observed without an explicit task binding. Listed, never
/// promoted into a task.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash)]
pub struct UnboundActivity {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<String>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunView {
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub execution_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
    pub authority: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskView {
    pub task_id: String,
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub actors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    /// unclaimed | claimed | accepted | abandoned | unknown
    pub acceptance: String,
    /// waiting | running | stopped | failed | unknown
    pub run_state: String,
    pub observation: ObservationView,
    pub runs: Vec<RunView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationView {
    pub at: i64,
    pub freshness: String,
    pub sources: Vec<String>,
    pub authority: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TasksView {
    pub tasks: Vec<TaskView>,
    pub unbound_activities: Vec<UnboundActivity>,
}

#[derive(Debug, Clone, Copy)]
pub struct IngestCounts {
    pub added: usize,
    pub duplicated: usize,
    pub rejected: usize,
}

/// Alias registration entries per stable task id.
#[derive(Clone)]
struct TaskRecord {
    aliases: Vec<String>,
    title_hint: Option<String>,
    owner: Option<String>,
    actors: Vec<String>,
    parent_task_id: Option<String>,
    acceptance: String,
    runs: BTreeMap<String, RunRecord>,
}

#[derive(Clone, Default)]
struct RunRecord {
    host: Option<String>,
    profile: Option<String>,
    session_id: Option<String>,
    execution_id: String,
    started: Option<i64>,
    ended: Option<i64>,
    failed: bool,
    outcome: Option<String>,
    last_heartbeat: Option<i64>,
    artifacts: Vec<ArtifactRef>,
}

/// Idempotent, order-insensitive aggregator for observation events.
#[derive(Clone)]
pub struct TaskStore {
    now: i64,
    window: u64,
    events: BTreeMap<(String, String), Event>,
    aliases: BTreeMap<String, String>,
    tasks: BTreeMap<String, TaskRecord>,
}

fn stable_run_id(task_id: &str, execution_id: &str) -> String {
    // sha256 over task|execution, hex-truncated: stable without external crates.
    use std::fmt::Write;
    let digest = sha256_hex(format!("{task_id}\u{1f}{execution_id}").as_bytes());
    let mut out = String::new();
    for byte in digest.iter().take(12) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Standard SHA-256 via the `sha2` crate (already a dependency; the previous
/// hand-rolled implementation mis-indexed the round constants and produced
/// non-standard digests). Only used for opaque run ids.
fn sha256_hex(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&hasher.finalize());
    digest
}

/// Line-level redaction for registration hints (defence in depth; sources
/// already avoid selecting body columns).
pub fn redact_line(text: &str) -> String {
    crate::tasks::redact::redact_path_string(&crate::tasks::redact::strip_control(text))
}

impl TaskStore {
    pub fn new(now: i64, heartbeat_window_seconds: u64) -> Self {
        Self {
            now,
            window: heartbeat_window_seconds,
            events: BTreeMap::new(),
            aliases: BTreeMap::new(),
            tasks: BTreeMap::new(),
        }
    }

    pub fn register_task(
        &mut self,
        task_id: &str,
        source: &str,
        aliases: &[String],
        title_hint: Option<&str>,
        owner: Option<&str>,
        parent_task_id: Option<&str>,
    ) {
        let task = self
            .tasks
            .entry(task_id.to_string())
            .or_insert_with(|| TaskRecord {
                aliases: Vec::new(),
                title_hint: None,
                owner: None,
                actors: Vec::new(),
                parent_task_id: None,
                acceptance: "unclaimed".to_string(),
                runs: BTreeMap::new(),
            });
        for alias in aliases {
            let key = format!("{source}:{alias}");
            if !self.aliases.contains_key(&key) {
                self.aliases
                    .entry(key)
                    .or_insert_with(|| task_id.to_string());
                if !task.aliases.iter().any(|a| a == alias) {
                    task.aliases.push(alias.clone());
                }
            }
        }
        if task.title_hint.is_none() {
            task.title_hint = title_hint.map(redact_line);
        }
        if task.owner.is_none() {
            task.owner = owner.map(str::to_string);
        }
        if task.parent_task_id.is_none() {
            task.parent_task_id = parent_task_id.map(str::to_string);
        }
    }

    pub fn resolve_task(&self, task_ref: &str, source: &str) -> Option<String> {
        if self.tasks.contains_key(task_ref) {
            return Some(task_ref.to_string());
        }
        self.aliases.get(&format!("{source}:{task_ref}")).cloned()
    }

    /// Merge events. Duplicate delivery is a no-op; unknown kinds are
    /// rejected rather than silently dropped.
    pub fn ingest(&mut self, events: &[Event]) -> IngestCounts {
        let mut counts = IngestCounts {
            added: 0,
            duplicated: 0,
            rejected: 0,
        };
        for event in events {
            if !EVENT_KINDS.contains(&event.kind.as_str()) {
                counts.rejected += 1;
                continue;
            }
            let key = event.ingest_key();
            if self.events.contains_key(&key) {
                counts.duplicated += 1;
                continue;
            }
            self.events.insert(key, event.clone());
            counts.added += 1;
        }
        counts
    }

    pub fn project(&self) -> TasksView {
        let mut ordered: Vec<&Event> = self.events.values().collect();
        ordered.sort_by(|a, b| (a.ts, a.seq, &a.event_id).cmp(&(b.ts, b.seq, &b.event_id)));

        let mut unbound: Vec<UnboundActivity> = Vec::new();
        let mut seen_unbound: std::collections::HashSet<UnboundActivity> =
            std::collections::HashSet::new();
        // Only the mutable projection state is cloned: the event bodies are
        // never copied (the previous code cloned the whole `BTreeMap` and then
        // every `Event` into `record.events`).
        let mut records: BTreeMap<String, TaskRecord> = self
            .tasks
            .iter()
            .map(|(task_id, task)| {
                (
                    task_id.clone(),
                    TaskRecord {
                        aliases: task.aliases.clone(),
                        title_hint: task.title_hint.clone(),
                        owner: task.owner.clone(),
                        actors: Vec::new(),
                        parent_task_id: task.parent_task_id.clone(),
                        acceptance: task.acceptance.clone(),
                        runs: BTreeMap::new(),
                    },
                )
            })
            .collect();
        // Per-task observation facts (what `record.events` used to provide):
        // the newest timestamp and the set of contributing sources.
        let mut newest: BTreeMap<String, i64> = BTreeMap::new();
        let mut sources: BTreeMap<String, std::collections::BTreeSet<&'static str>> =
            BTreeMap::new();

        for event in &ordered {
            let Some(task_id) =
                self.resolve_task(&event.task_ref.clone().unwrap_or_default(), event.source)
            else {
                if let Some(task_ref) = &event.task_ref {
                    let marker = UnboundActivity {
                        source: event.source.to_string(),
                        task_ref: Some(crate::tasks::redact::redact_path_string(
                            &crate::tasks::redact::strip_control(task_ref),
                        )),
                        kind: event.kind.clone(),
                        session_id: event.session_id.clone(),
                        note: "unbound activity; explicit association required".to_string(),
                    };
                    if seen_unbound.insert(marker.clone()) {
                        unbound.push(marker);
                    }
                }
                continue;
            };
            newest
                .entry(task_id.clone())
                .and_modify(|current| *current = (*current).max(event.ts))
                .or_insert(event.ts);
            sources
                .entry(task_id.clone())
                .or_default()
                .insert(event.source);
            let record = records.get_mut(&task_id).expect("registered task");
            match event.kind.as_str() {
                "claim" => {
                    record.acceptance = "claimed".to_string();
                    if let Some(actor) = event.meta.get("actor").and_then(|v| v.as_str()) {
                        if !record.actors.iter().any(|a| a == actor) {
                            record.actors.push(actor.to_string());
                        }
                    }
                }
                "accept" => record.acceptance = "accepted".to_string(),
                "abandon" => record.acceptance = "abandoned".to_string(),
                _ => {}
            }
            if matches!(event.kind.as_str(), "claim" | "accept" | "abandon") {
                // Task-level actions drive the acceptance column and never open
                // or close a run bucket.
                continue;
            }
            let execution_id = event
                .execution_id
                .clone()
                .or_else(|| event.session_id.clone())
                .unwrap_or_else(|| "adhoc".to_string());
            let run = record
                .runs
                .entry(execution_id.clone())
                .or_insert_with(|| RunRecord {
                    execution_id: execution_id.clone(),
                    host: event.host.clone(),
                    profile: event.profile.clone(),
                    session_id: event.session_id.clone(),
                    ..Default::default()
                });
            if run.host.is_none() {
                run.host = event.host.clone();
            }
            if run.profile.is_none() {
                run.profile = event.profile.clone();
            }
            if run.session_id.is_none() {
                run.session_id = event.session_id.clone();
            }
            match event.kind.as_str() {
                "start" => {
                    run.started = Some(match run.started {
                        Some(existing) => existing.min(event.ts),
                        None => event.ts,
                    });
                }
                "end" => {
                    run.ended = Some(event.ts);
                    if run.started.is_none() {
                        if let Some(started) = event.meta.get("started").and_then(|v| v.as_i64()) {
                            run.started = Some(started);
                        }
                    }
                    if let Some(beat) = event.meta.get("heartbeat").and_then(|v| v.as_i64()) {
                        run.last_heartbeat = Some(match run.last_heartbeat {
                            Some(existing) => existing.max(beat),
                            None => beat,
                        });
                    }
                    run.outcome = event.outcome.clone();
                    if matches!(
                        event
                            .outcome
                            .as_deref()
                            .map(str::to_ascii_lowercase)
                            .as_deref(),
                        Some("failed" | "error" | "timeout" | "crash" | "killed")
                    ) {
                        run.failed = true;
                    }
                }
                "heartbeat" => {
                    run.last_heartbeat = Some(match run.last_heartbeat {
                        Some(existing) => existing.max(event.ts),
                        None => event.ts,
                    });
                }
                "artifact" => {
                    let reference = event
                        .artifact
                        .as_ref()
                        .map(|a| a.reference.clone())
                        .unwrap_or_else(|| "<ref-withheld>".to_string());
                    let entry = ArtifactRef {
                        reference,
                        kind: event.artifact.as_ref().and_then(|a| a.kind.clone()),
                        sha256: event.artifact.as_ref().and_then(|a| a.sha256.clone()),
                        status: event
                            .artifact
                            .as_ref()
                            .map(|a| a.status.clone())
                            .unwrap_or_else(|| "unverified".to_string()),
                    };
                    if !run.artifacts.contains(&entry) {
                        run.artifacts.push(entry);
                    }
                }
                _ => {}
            }
        }

        let mut tasks = Vec::new();
        for (task_id, record) in &records {
            let mut runs = Vec::new();
            let mut run_states = Vec::new();
            for run in record.runs.values() {
                let status = run_state(run, self.now, self.window);
                run_states.push(status.to_string());
                runs.push(RunView {
                    run_id: stable_run_id(task_id, &run.execution_id),
                    host: run.host.clone(),
                    profile: run.profile.clone(),
                    session_id: run.session_id.clone(),
                    execution_id: run.execution_id.clone(),
                    status: status.to_string(),
                    started: run.started,
                    ended: run.ended,
                    last_heartbeat: run.last_heartbeat,
                    outcome: run.outcome.clone(),
                    artifacts: run.artifacts.clone(),
                    authority: OBSERVER_AUTHORITY.to_string(),
                });
            }
            runs.sort_by_key(|r| (r.started.unwrap_or(0), r.run_id.clone()));
            let newest_ts = newest.get(task_id).copied().unwrap_or(0);
            let freshness = if !sources.contains_key(task_id) {
                "source-unavailable"
            } else if newest_ts == 0 || outside_window(self.now, newest_ts, self.window) {
                "stale"
            } else {
                "fresh"
            };
            tasks.push(TaskView {
                task_id: task_id.clone(),
                aliases: {
                    let mut a = record.aliases.clone();
                    a.sort();
                    a
                },
                title_hint: record.title_hint.clone(),
                owner: record.owner.clone(),
                actors: {
                    let mut actors = record.actors.clone();
                    actors.sort();
                    actors
                },
                parent_task_id: record.parent_task_id.clone(),
                acceptance: if ACCEPTANCE_STATES.contains(&record.acceptance.as_str()) {
                    record.acceptance.clone()
                } else {
                    "unknown".to_string()
                },
                run_state: combine_run_states(&run_states).to_string(),
                observation: ObservationView {
                    at: self.now,
                    freshness: freshness.to_string(),
                    sources: sources
                        .get(task_id)
                        .map(|set| set.iter().map(|source| source.to_string()).collect())
                        .unwrap_or_default(),
                    authority: OBSERVER_AUTHORITY.to_string(),
                },
                runs,
            });
        }
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        TasksView {
            tasks,
            unbound_activities: unbound,
        }
    }
}

fn outside_window(now: i64, observed: i64, window: u64) -> bool {
    now > observed && now.abs_diff(observed) > window
}

fn run_state(run: &RunRecord, now: i64, window: u64) -> &'static str {
    if run.started.is_none() && run.ended.is_none() && run.last_heartbeat.is_none() {
        return "waiting";
    }
    if run.ended.is_some() {
        return if run.failed { "failed" } else { "stopped" };
    }
    let reference = run.last_heartbeat.or(run.started);
    let Some(reference) = reference else {
        return "unknown";
    };
    if outside_window(now, reference, window) {
        return "unknown"; // heartbeat lost / stale: never claim running
    }
    "running"
}

fn combine_run_states(states: &[String]) -> &'static str {
    if states.is_empty() {
        return "waiting";
    }
    for candidate in ["running", "failed", "unknown", "stopped"] {
        if states.iter().any(|s| s == candidate) {
            return candidate;
        }
    }
    "waiting"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(data: &[u8]) -> String {
        sha256_hex(data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// FIPS 180-4 one-block vector.
    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// FIPS 180-4 two-block vector (exercises the message schedule, the part
    /// the hand-rolled code corrupted via `K[wi % 64]`).
    #[test]
    fn sha256_matches_the_two_block_vector() {
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    /// A multi-block, non-multiple-of-64 input: the length padding must land
    /// in the third block, not wrap.
    #[test]
    fn sha256_matches_a_long_multiblock_vector() {
        let input = "a".repeat(1_000);
        assert_eq!(
            hex(input.as_bytes()),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn stable_run_id_is_deterministic_hex() {
        let a = stable_run_id("kanban:k1", "kanban-run-1");
        let b = stable_run_id("kanban:k1", "kanban-run-1");
        assert_eq!(a, b);
        assert_eq!(a.len(), 24);
        assert!(a
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
        assert_ne!(a, stable_run_id("kanban:k1", "kanban-run-2"));
        assert_ne!(a, stable_run_id("kanban:k2", "kanban-run-1"));
    }
}
