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
pub const EVENT_KINDS: [&str; 8] =
    ["start", "end", "heartbeat", "claim", "accept", "abandon", "artifact", "observe"];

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
#[derive(Debug, Clone, Serialize, PartialEq)]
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
    events: Vec<Event>,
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
    window: i64,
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

/// Minimal SHA-256 (no external dependency; only used for opaque run ids).
fn sha256_hex(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bitlen = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for &wi in &w {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[wi as usize % 64])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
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
            window: heartbeat_window_seconds as i64,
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
                events: Vec::new(),
            });
        for alias in aliases {
            let key = format!("{source}:{alias}");
            if !self.aliases.contains_key(&key) {
                self.aliases.entry(key).or_insert_with(|| task_id.to_string());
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
        let mut counts = IngestCounts { added: 0, duplicated: 0, rejected: 0 };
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
        ordered.sort_by(|a, b| {
            (a.ts, a.seq, &a.event_id).cmp(&(b.ts, b.seq, &b.event_id))
        });

        let mut unbound: Vec<UnboundActivity> = Vec::new();
        let mut records: BTreeMap<String, TaskRecord> = self.tasks.clone();

        for event in &ordered {
            let Some(task_id) = self.resolve_task(&event.task_ref.clone().unwrap_or_default(), event.source)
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
                    if !unbound.contains(&marker) {
                        unbound.push(marker);
                    }
                }
                continue;
            };
            let record = records.get_mut(&task_id).expect("registered task");
            record.events.push(Event::clone(event));            match event.kind.as_str() {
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
                        event.outcome.as_deref().map(str::to_ascii_lowercase).as_deref(),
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
            let newest = record.events.iter().map(|e| e.ts).max().unwrap_or(0);
            let freshness = if record.events.is_empty() {
                "source-unavailable"
            } else if newest == 0 || self.now - newest > self.window {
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
                    sources: {
                        let mut sources: Vec<String> = record
                            .events
                            .iter()
                            .map(|e| e.source.to_string())
                            .collect();
                        sources.sort();
                        sources.dedup();
                        sources
                    },
                    authority: OBSERVER_AUTHORITY.to_string(),
                },
                runs,
            });
        }
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        TasksView { tasks, unbound_activities: unbound }
    }
}

fn run_state(run: &RunRecord, now: i64, window: i64) -> &'static str {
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
    if now - reference > window {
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
