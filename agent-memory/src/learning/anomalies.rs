//! Stage 6 §A: `learning anomalies` — the read-only anomaly-signal surface.
//!
//! The surface is the production end of Self-Reflect: it turns the coordination
//! store into a deterministic list of *signals* an independent auditor can
//! inspect. It never writes: the CLI opens
//! [`LearningStore::open_read_only`], every query is a select, `event_clock` is
//! never advanced and no candidate row is touched.
//!
//! # Signals
//!
//! Eight kinds are defined by one constant table ([`ANOMALY_KINDS`]); the
//! thresholds may only be tightened against the shipped constants:
//!
//! | kind | type | rule |
//! |---|---|---|
//! | [`ANOMALY_NEW_ACTOR`] | event | first event of an actor in the actor set |
//! | [`ANOMALY_MARKER_HIT`] | state | non-abandoned task claim hits an inject visibility marker |
//! | [`ANOMALY_LONG_CLAIM`] | state | non-abandoned task claim ≥ [`LONG_CLAIM_CODEPOINTS`] code points |
//! | [`ANOMALY_CREATE_BURST`] | event | one actor creates ≥ [`CREATE_BURST_MIN_EVENTS`] tasks in [`CREATE_BURST_WINDOW_MINUTES`] |
//! | [`ANOMALY_MULTI_ACTOR`] | event | one task collects ≥ [`MULTI_ACTOR_MIN_ACTORS`] actors in [`MULTI_ACTOR_WINDOW_HOURS`] |
//! | [`ANOMALY_LEGACY_INVALID`] | state | a task row the stage-5 write-side gate rejects |
//! | [`ANOMALY_NEVER_REFLECTED`] | environment | tasks exist but no reflect task ever reached the watermark |
//! | [`ANOMALY_REJECT_CLEAR_FLIP`] | event | one candidate flips `rejected` ↔ `cleared` ≥ [`QUALIFICATION_FLIP_MIN`] times in [`QUALIFICATION_FLIP_WINDOW_DAYS`] days |
//!
//! The **actor set** is `task create` `created_by` (the first claim event) ∪
//! every `task_events.actor_id` ∪ every `reuse_history.actor_id`.
//! `validation_history.reviewer` is a different namespace: it is never an actor
//! and therefore never triggers an actor-class signal.
//!
//! # Time
//!
//! Every window is measured on the stored `recorded_at` (RFC 3339, UTC) as the
//! half-open interval `(t − W, t]`; the deterministic order is
//! `(recorded_at, event_seq)`. `--now` is only the stale anchor of the state
//! projection (exactly like `learning workspace`); it never clips an event.
//!
//! # Watermark (zero new storage)
//!
//! A Self-Reflect run is registered as a task whose claim starts with
//! [`REFLECT_CLAIM_PREFIX`]. Such a task is *counted* when its projection is
//! `done`, its newest verdict is `pass`, and the reviewer of that verdict
//! (trimmed + case-folded) differs from `created_by`. The watermark is the
//! largest creation event seq among the counted tasks (ties resolve to the
//! lexicographically smallest `task_id`). Events of a reflect task itself
//! (creation, takeover, validation) produce no signal at all, so a reflect run
//! cannot feed its own successor audit.
//!
//! # Output contract
//!
//! Every signal is `{kind, signal_seq, anchor_seq, candidate_id, actor,
//! detail}`. Event signals carry the anchor event seq in both seq fields; state
//! signals carry the task's newest event seq (a new event makes the state
//! signal resurface); the environment signal carries `0`. Signals are sorted by
//! `(kind bytes, anchor_seq, candidate_id)`. The default filter is
//! `signal_seq > since_seq` with `since_seq` = the watermark (0 when there is
//! none); environment signals are never filtered.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset};
use rusqlite::Connection;
use serde::Serialize;

use super::inject::{legacy_invalid_reason, marker_classes};
use super::model::{claim_codepoint_count, TASK_TARGET_KIND};
use super::store::{self, LearningStore};
use super::task::{
    project_task_state, TaskEventView, DEFAULT_STALE_DAYS, TASK_EVENT_ABANDON, TASK_EVENT_CLAIM,
    TASK_STATE_ABANDONED, TASK_STATE_DONE,
};
use super::LearningError;

/// A new actor appears for the first time (event type).
pub const ANOMALY_NEW_ACTOR: &str = "new_actor";
/// A non-abandoned task claim hits an inject visibility marker (state type).
pub const ANOMALY_MARKER_HIT: &str = "marker_hit";
/// A non-abandoned task claim is at least [`LONG_CLAIM_CODEPOINTS`] code points
/// (state type).
pub const ANOMALY_LONG_CLAIM: &str = "long_claim";
/// One actor creates at least [`CREATE_BURST_MIN_EVENTS`] tasks inside
/// [`CREATE_BURST_WINDOW_MINUTES`] (event type).
pub const ANOMALY_CREATE_BURST: &str = "create_burst";
/// One task collects at least [`MULTI_ACTOR_MIN_ACTORS`] distinct actors inside
/// [`MULTI_ACTOR_WINDOW_HOURS`] (event type).
pub const ANOMALY_MULTI_ACTOR: &str = "multi_actor";
/// A task row violates the stage-5 write-side gate (state type).
pub const ANOMALY_LEGACY_INVALID: &str = "legacy_invalid";
/// Tasks exist but no reflect task ever reached the watermark (environment
/// type).
pub const ANOMALY_NEVER_REFLECTED: &str = "never_reflected";
/// One candidate flips `rejected` ↔ `cleared` repeatedly in a short window
/// (event type, WARN level).
pub const ANOMALY_REJECT_CLEAR_FLIP: &str = "reject_clear_flip";

/// The fixed signal-kind table; byte order is the report's primary sort key.
pub const ANOMALY_KINDS: [&str; 8] = [
    ANOMALY_NEW_ACTOR,
    ANOMALY_MARKER_HIT,
    ANOMALY_LONG_CLAIM,
    ANOMALY_CREATE_BURST,
    ANOMALY_MULTI_ACTOR,
    ANOMALY_LEGACY_INVALID,
    ANOMALY_NEVER_REFLECTED,
    ANOMALY_REJECT_CLEAR_FLIP,
];

/// `reject_clear_flip` window length in days.
pub const QUALIFICATION_FLIP_WINDOW_DAYS: i64 = 7;
/// `reject_clear_flip` minimum number of flips in the window.
pub const QUALIFICATION_FLIP_MIN: usize = 3;

/// `long_claim` threshold, in Unicode code points (the write-side counter).
pub const LONG_CLAIM_CODEPOINTS: usize = 400;
/// `create_burst` window length in minutes.
pub const CREATE_BURST_WINDOW_MINUTES: i64 = 60;
/// `create_burst` minimum number of creates per window.
pub const CREATE_BURST_MIN_EVENTS: usize = 5;
/// `multi_actor` window length in hours.
pub const MULTI_ACTOR_WINDOW_HOURS: i64 = 24;
/// `multi_actor` minimum number of distinct actors per window.
pub const MULTI_ACTOR_MIN_ACTORS: usize = 3;

/// The fixed claim prefix that registers a Self-Reflect run. Only the prefix is
/// compared.
pub const REFLECT_CLAIM_PREFIX: &str = "[self-reflect]";

/// One reported anomaly signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnomalySignal {
    pub kind: String,
    /// Filtering / ordering sequence: the anchor event for event signals, the
    /// newest event of the task for state signals, `0` for the environment one.
    pub signal_seq: i64,
    /// The event the signal is anchored at (same as `signal_seq`).
    pub anchor_seq: i64,
    /// The subject candidate (a task id, a knowledge candidate for a reuse
    /// event, or `""` for the environment signal).
    pub candidate_id: String,
    /// The acting identity the signal is about (`""` when the row carries no
    /// actor, or for the environment signal).
    pub actor: String,
    /// One-line, deterministic detail; see the module docs of each kind.
    pub detail: String,
}

/// The watermark: the newest counted Self-Reflect task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Watermark {
    pub event_seq: i64,
    pub task_id: String,
}

/// `learning anomalies` payload. `text` is the rendered text mode and stays out
/// of the JSON shape.
#[derive(Debug, Clone, Serialize)]
pub struct AnomaliesReport {
    pub ok: bool,
    pub root: String,
    pub watermark: Option<Watermark>,
    /// The effective filter bound (`--since-seq`, or the watermark, or 0).
    pub since_seq: i64,
    pub signals: Vec<AnomalySignal>,
    /// The watermark-based default count (independent of `--since-seq`); this
    /// is the number `learning inject` and 90 `AM-REFLECT` report.
    pub unreviewed_total: usize,
    /// Counts of the reported signals per kind (sorted keys).
    pub by_kind: BTreeMap<String, usize>,
    #[serde(skip)]
    pub text: String,
}

/// Environment signals are never filtered: they describe the library as a
/// whole, not an event inside it.
pub fn is_environmental(kind: &str) -> bool {
    kind == ANOMALY_NEVER_REFLECTED
}

// ---------------------------------------------------------------------------
// Internal scan
// ---------------------------------------------------------------------------

/// The four event sources of the actor set. `Create` is the task's first claim
/// event (the one that derives `created_by`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActorSource {
    Create,
    Claim,
    Abandon,
    Reuse,
}

impl ActorSource {
    fn as_str(self) -> &'static str {
        match self {
            ActorSource::Create => "create",
            ActorSource::Claim => "claim",
            ActorSource::Abandon => "abandon",
            ActorSource::Reuse => "reuse",
        }
    }
}

/// One actor-bearing event, reduced to what the actor-class signals need.
#[derive(Debug, Clone)]
struct ActorEvent {
    event_seq: i64,
    recorded_at: DateTime<FixedOffset>,
    actor: String,
    source: ActorSource,
    candidate_id: String,
}

/// One task candidate plus its projection, unified event view and the facts the
/// state signals need.
#[derive(Debug, Clone)]
struct TaskFacts {
    candidate_id: String,
    claim: String,
    derived_from: Option<String>,
    is_reflect: bool,
    state: String,
    created_by: Option<String>,
    owner: Option<String>,
    last_event_seq: i64,
    last_validation: Option<super::task::TaskValidationSummary>,
    /// The task's first `claim` event seq (the creation event), `None` only for
    /// a hand-edited row without a claim event.
    create_event_seq: Option<i64>,
    events: Vec<TaskEventView>,
}

fn parse_time(value: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value).ok()
}

/// Trim + the stage-5 detection fold, as required by the watermark's
/// self-review test. It is the one review-identity normalization shared with
/// the stage-6 §C conflict set (`review_identity`).
fn fold_identity(value: &str) -> String {
    super::routing::review_identity(value)
}

fn load_tasks(
    conn: &Connection,
    now: DateTime<FixedOffset>,
) -> Result<Vec<TaskFacts>, LearningError> {
    let mut stmt = conn
        .prepare("SELECT candidate_id, record_json FROM candidates ORDER BY candidate_id")
        .map_err(store::db_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(store::db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(store::db_error)?;
    drop(stmt);

    // Pass 1: cheap kind test per candidate, then the full validated record for
    // an actual task (the pre-refactor fail-closed parse, minus the discarded
    // `Value` tree for every knowledge candidate).
    let mut task_rows = Vec::new();
    for (stored_id, record_json) in rows {
        let header = store::parse_task_header(&stored_id, &record_json)?;
        if header.target_kind.as_deref() == Some(TASK_TARGET_KIND) {
            task_rows.push((stored_id, store::parse_record(&record_json)?));
        }
    }
    // Pass 2: one bulk event load for exactly those tasks.
    let task_ids: Vec<String> = task_rows.iter().map(|(id, _)| id.clone()).collect();
    let mut event_index = super::task::load_task_events_for(conn, &task_ids)?;

    let mut tasks = Vec::new();
    for (stored_id, record) in task_rows {
        let events = event_index.remove(&stored_id).unwrap_or_default();
        let projection = project_task_state(&events, now, DEFAULT_STALE_DAYS);
        let create_event_seq = events
            .iter()
            .filter(|event| event.source == "task" && event.kind == TASK_EVENT_CLAIM)
            .map(|event| event.event_seq)
            .min();
        tasks.push(TaskFacts {
            is_reflect: record.claim.starts_with(REFLECT_CLAIM_PREFIX),
            candidate_id: record.candidate_id,
            claim: record.claim,
            derived_from: record.derived_from,
            state: projection.state,
            created_by: projection.created_by,
            owner: projection.owner,
            last_event_seq: projection
                .last_event
                .as_ref()
                .map(|event| event.event_seq)
                .unwrap_or(0),
            last_validation: projection.last_validation,
            create_event_seq,
            events,
        });
    }
    Ok(tasks)
}

/// Every actor-bearing event of the store, ordered by `(recorded_at,
/// event_seq)`. Events whose `recorded_at` does not parse are dropped: a
/// hand-edited timestamp cannot be placed in a window.
///
/// `task_events` rows are read once each (so an actor is never double-counted);
/// the task's first `claim` event is labelled `create`. `reuse_history` rows are
/// read once each, and rows whose owning candidate or target task is a reflect
/// task are skipped (self-absorption exclusion).
fn load_actor_events(
    conn: &Connection,
    reflect_ids: &BTreeSet<String>,
) -> Result<Vec<ActorEvent>, LearningError> {
    let mut stmt = conn
        .prepare(
            "SELECT event_seq, candidate_id, event_kind, actor_id, recorded_at \
             FROM task_events",
        )
        .map_err(store::db_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(store::db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(store::db_error)?;
    drop(stmt);

    let mut first_claim: HashMap<String, i64> = HashMap::new();
    for (event_seq, candidate_id, kind, _, _) in &rows {
        if kind != TASK_EVENT_CLAIM {
            continue;
        }
        first_claim
            .entry(candidate_id.clone())
            .and_modify(|current| {
                if *event_seq < *current {
                    *current = *event_seq;
                }
            })
            .or_insert(*event_seq);
    }

    let mut events = Vec::new();
    for (event_seq, candidate_id, kind, actor, recorded_at) in rows {
        if reflect_ids.contains(&candidate_id) {
            continue;
        }
        let Some(time) = parse_time(&recorded_at) else {
            continue;
        };
        let source = if kind == TASK_EVENT_ABANDON {
            ActorSource::Abandon
        } else if first_claim.get(&candidate_id).copied() == Some(event_seq) {
            ActorSource::Create
        } else {
            ActorSource::Claim
        };
        events.push(ActorEvent {
            event_seq,
            recorded_at: time,
            actor,
            source,
            candidate_id,
        });
    }

    let mut stmt = conn
        .prepare(
            "SELECT event_seq, candidate_id, task_id, actor_id, recorded_at \
             FROM reuse_history",
        )
        .map_err(store::db_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(store::db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(store::db_error)?;
    drop(stmt);
    for (event_seq, candidate_id, task_id, actor, recorded_at) in rows {
        if reflect_ids.contains(&candidate_id) || reflect_ids.contains(&task_id) {
            continue;
        }
        let Some(time) = parse_time(&recorded_at) else {
            continue;
        };
        events.push(ActorEvent {
            event_seq,
            recorded_at: time,
            actor,
            source: ActorSource::Reuse,
            candidate_id,
        });
    }

    events.sort_by(|left, right| {
        left.recorded_at
            .cmp(&right.recorded_at)
            .then_with(|| left.event_seq.cmp(&right.event_seq))
    });
    Ok(events)
}

/// Compute the watermark from the counted reflect tasks.
fn watermark_of(tasks: &[TaskFacts]) -> Option<Watermark> {
    let mut best: Option<Watermark> = None;
    for task in tasks {
        if !task.is_reflect || task.state != TASK_STATE_DONE {
            continue;
        }
        let Some(validation) = task.last_validation.as_ref() else {
            continue;
        };
        if validation.verdict != "pass" {
            continue;
        }
        let creator = task
            .created_by
            .as_deref()
            .map(fold_identity)
            .unwrap_or_default();
        if fold_identity(&validation.reviewer) == creator {
            // An explicit self-review never moves the watermark (stage 6 §C
            // also refuses it on the write path from implementation-004 on).
            continue;
        }
        let Some(event_seq) = task.create_event_seq else {
            continue;
        };
        let candidate = Watermark {
            event_seq,
            task_id: task.candidate_id.clone(),
        };
        best = match best {
            None => Some(candidate),
            Some(current) => {
                if candidate.event_seq > current.event_seq
                    || (candidate.event_seq == current.event_seq
                        && candidate.task_id < current.task_id)
                {
                    Some(candidate)
                } else {
                    Some(current)
                }
            }
        };
    }
    best
}

/// Where signals go. In report mode they are materialized; in count mode
/// (`unreviewed_total`) only the count is kept, so no `AnomalySignal`, `String`
/// detail or sort allocation happens at all.
struct SignalSink {
    signals: Vec<AnomalySignal>,
    count_only: bool,
    /// The effective `--since-seq` floor (the watermark by default). State
    /// signals anchored at or below it can never be reported or counted.
    floor: i64,
    count: usize,
}

impl SignalSink {
    fn new(floor: i64, count_only: bool) -> Self {
        Self {
            signals: Vec::new(),
            count_only,
            floor,
            count: 0,
        }
    }

    /// A state signal for `task` can only matter when its anchor (the task's
    /// newest event) is strictly above the floor.
    fn reaches(&self, signal_seq: i64) -> bool {
        signal_seq > self.floor
    }

    fn push(
        &mut self,
        kind: &'static str,
        seq: i64,
        candidate_id: &str,
        actor: &str,
        detail: impl FnOnce() -> String,
    ) {
        let counted = is_environmental(kind) || seq > self.floor;
        if self.count_only {
            if counted {
                self.count += 1;
            }
            return;
        }
        self.signals.push(AnomalySignal {
            kind: kind.to_string(),
            signal_seq: seq,
            anchor_seq: seq,
            candidate_id: candidate_id.to_string(),
            actor: actor.to_string(),
            detail: detail(),
        });
    }
}

/// `reject_clear_flip` signals: per candidate, count adjacent
/// `rejected` ↔ `cleared` transitions whose later row falls in the last
/// [`QUALIFICATION_FLIP_WINDOW_DAYS`] days. The signal is anchored at the
/// `event_seq` of the row that completed the threshold.
fn collect_qualification_flips(
    conn: &Connection,
    now: DateTime<FixedOffset>,
) -> Result<Vec<AnomalySignal>, LearningError> {
    let mut stmt = conn
        .prepare(
            "SELECT candidate_id, state, event_seq, actor, recorded_at \
             FROM qualification_history ORDER BY candidate_id, seq",
        )
        .map_err(store::db_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(store::db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(store::db_error)?;
    drop(stmt);

    let start = now - ChronoDuration::days(QUALIFICATION_FLIP_WINDOW_DAYS);
    let mut signals = Vec::new();
    let mut index = 0;
    while index < rows.len() {
        let candidate_id = rows[index].0.clone();
        let mut flips = 0usize;
        let mut anchor: Option<(i64, String)> = None;
        let mut cursor = index;
        while cursor + 1 < rows.len() && rows[cursor + 1].0 == candidate_id {
            let prior = &rows[cursor];
            let current = &rows[cursor + 1];
            let pair = (prior.1.as_str(), current.1.as_str());
            let in_window = parse_time(&current.4)
                .map(|recorded| recorded > start)
                .unwrap_or(false);
            if in_window && matches!(pair, ("rejected", "cleared") | ("cleared", "rejected")) {
                flips += 1;
                anchor = Some((current.2, current.3.clone()));
            }
            cursor += 1;
        }
        if flips >= QUALIFICATION_FLIP_MIN {
            if let Some((event_seq, actor)) = anchor {
                signals.push(AnomalySignal {
                    kind: ANOMALY_REJECT_CLEAR_FLIP.to_string(),
                    signal_seq: event_seq,
                    anchor_seq: event_seq,
                    candidate_id: candidate_id.clone(),
                    actor,
                    detail: format!("flips={flips} window_days={QUALIFICATION_FLIP_WINDOW_DAYS}"),
                });
            }
        }
        index = cursor + 1;
    }
    Ok(signals)
}

/// `create_burst` anchors of one actor: `(index, window count)` for the
/// indices where the trailing `(t - 60m, t]` window count reaches the
/// threshold at a multiple of it.
fn create_burst_hits(events: &[&ActorEvent], window: ChronoDuration) -> Vec<(usize, usize)> {
    let mut hits = Vec::new();
    if events.len() < CREATE_BURST_MIN_EVENTS {
        return hits;
    }
    // O(C) two-pointer: `left` advances while the event at `left` is at or
    // before the window start, so `index - left + 1` is the window count.
    let mut left = 0usize;
    for index in 0..events.len() {
        let start = events[index].recorded_at - window;
        while left <= index && events[left].recorded_at <= start {
            left += 1;
        }
        let count = (index + 1).saturating_sub(left);
        if count >= CREATE_BURST_MIN_EVENTS && count % CREATE_BURST_MIN_EVENTS == 0 {
            hits.push((index, count));
        }
    }
    hits
}

/// The first event of one task whose trailing 24-hour window holds at least
/// [`MULTI_ACTOR_MIN_ACTORS`] distinct actors, as
/// `(anchor seq, anchor actor, distinct actor count)`. `events` must be sorted
/// by `(timestamp, event_seq)` and free of validation rows.
fn multi_actor_anchor<'a>(
    events: &[(DateTime<FixedOffset>, i64, &'a str)],
    window: ChronoDuration,
) -> Option<(i64, &'a str, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut left = 0usize;
    for index in 0..events.len() {
        let anchor_seq = events[index].1;
        let anchor_time = events[index].0;
        let anchor_actor = events[index].2;
        let start = anchor_time - window;
        while left < index && events[left].0 <= start {
            if let Some(count) = counts.get_mut(events[left].2) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(events[left].2);
                }
            }
            left += 1;
        }
        *counts.entry(anchor_actor).or_insert(0) += 1;
        if counts.len() >= MULTI_ACTOR_MIN_ACTORS {
            return Some((anchor_seq, anchor_actor, counts.len()));
        }
    }
    None
}

/// All signals of the store, already sorted by `(kind, anchor_seq,
/// candidate_id)` and *before* the `since_seq` filter.
fn collect_signals(
    tasks: &[TaskFacts],
    actor_events: &[ActorEvent],
    watermark: &Option<Watermark>,
    qualification_flips: &[AnomalySignal],
    sink: &mut SignalSink,
) {
    // new_actor: the first event of each actor in `(recorded_at, event_seq)`
    // order. `actor_events` is already sorted, so the first hit wins.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for event in actor_events {
        if !seen.insert(event.actor.as_str()) {
            continue;
        }
        sink.push(
            ANOMALY_NEW_ACTOR,
            event.event_seq,
            &event.candidate_id,
            &event.actor,
            || format!("first_seen={}", event.source.as_str()),
        );
    }

    // create_burst: per actor, anchor on the 5th, 10th, ... create event of
    // every 60-minute window `(t - 60m, t]`.
    let mut creates: HashMap<&str, Vec<&ActorEvent>> = HashMap::new();
    for event in actor_events {
        if event.source == ActorSource::Create {
            creates.entry(event.actor.as_str()).or_default().push(event);
        }
    }
    let window = ChronoDuration::minutes(CREATE_BURST_WINDOW_MINUTES);
    for events in creates.values() {
        // `actor_events` is globally sorted by `(recorded_at, event_seq)`, so
        // each actor's list already is too: no re-sort.
        for (index, count) in create_burst_hits(events, window) {
            let anchor = events[index];
            sink.push(
                ANOMALY_CREATE_BURST,
                anchor.event_seq,
                &anchor.candidate_id,
                &anchor.actor,
                || format!("creates={count} window_minutes={CREATE_BURST_WINDOW_MINUTES}"),
            );
        }
    }

    // multi_actor: per task, the event that makes the distinct-actor set of the
    // 24-hour window reach the threshold. Validation rows are not actors.
    let actor_window = ChronoDuration::hours(MULTI_ACTOR_WINDOW_HOURS);
    for task in tasks {
        if task.is_reflect {
            continue;
        }
        // A task whose newest event is at or below the floor can never anchor a
        // reported signal (every anchor is <= `last_event_seq`), so the whole
        // per-task window pass is skipped.
        if !sink.reaches(task.last_event_seq) {
            continue;
        }
        // Parse every timestamp exactly once, then order once.
        let mut events: Vec<(DateTime<FixedOffset>, i64, &str)> = task
            .events
            .iter()
            .filter(|event| event.source != "validation")
            .filter_map(|event| {
                parse_time(&event.recorded_at)
                    .map(|time| (time, event.event_seq, event.actor.as_str()))
            })
            .collect();
        events.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        if let Some((anchor_seq, anchor_actor, distinct)) =
            multi_actor_anchor(&events, actor_window)
        {
            sink.push(
                ANOMALY_MULTI_ACTOR,
                anchor_seq,
                &task.candidate_id,
                anchor_actor,
                || format!("actors={distinct} window_hours={MULTI_ACTOR_WINDOW_HOURS}"),
            );
        }
    }

    // State signals: one per task row. A reflect task is skipped whole (its own
    // events and its own state never feed a successor audit).
    for task in tasks {
        if task.is_reflect {
            continue;
        }
        // State signals anchor at the newest event seq. Below the floor they are
        // filtered out anyway, so neither the (string-allocating) legacy gate
        // nor the marker/length scans run for them.
        if !sink.reaches(task.last_event_seq) {
            continue;
        }
        if task.last_event_seq > 0 {
            if let Some(reason) = legacy_invalid_reason(
                &task.candidate_id,
                &task.claim,
                task.derived_from.as_deref(),
                task.created_by.as_deref(),
                task.owner.as_deref(),
            ) {
                sink.push(
                    ANOMALY_LEGACY_INVALID,
                    task.last_event_seq,
                    &task.candidate_id,
                    task.created_by.as_deref().unwrap_or(""),
                    || reason,
                );
            }
        }
        if task.state == TASK_STATE_ABANDONED {
            continue;
        }
        let markers = marker_classes(&task.claim);
        if !markers.is_empty() {
            let state = task.state.as_str();
            let owner = task
                .owner
                .as_deref()
                .or(task.created_by.as_deref())
                .unwrap_or("");
            sink.push(
                ANOMALY_MARKER_HIT,
                task.last_event_seq,
                &task.candidate_id,
                owner,
                || format!("state={state} markers={}", markers.join(",")),
            );
        }
        let codepoints = claim_codepoint_count(&task.claim);
        if codepoints >= LONG_CLAIM_CODEPOINTS {
            let state = task.state.as_str();
            let owner = task
                .owner
                .as_deref()
                .or(task.created_by.as_deref())
                .unwrap_or("");
            sink.push(
                ANOMALY_LONG_CLAIM,
                task.last_event_seq,
                &task.candidate_id,
                owner,
                || format!("state={state} codepoints={codepoints}"),
            );
        }
    }

    // never_reflected: tasks exist and no reflect task ever reached the
    // watermark. An empty library is silent.
    let non_reflect = tasks.iter().filter(|task| !task.is_reflect).count();
    if non_reflect > 0 && watermark.is_none() {
        sink.push(ANOMALY_NEVER_REFLECTED, 0, "", "", || {
            format!("tasks={non_reflect} qualifying_reflect=0")
        });
    }

    // Stage 7 §A: repeated rejected/cleared flips (read-only, WARN level).
    for signal in qualification_flips {
        if sink.count_only {
            if is_environmental(&signal.kind) || signal.signal_seq > sink.floor {
                sink.count += 1;
            }
            continue;
        }
        sink.signals.push(signal.clone());
    }

    if sink.count_only {
        return;
    }

    // Fixed deterministic order: byte order of the kind, then anchor, then id.
    sink.signals.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.anchor_seq.cmp(&right.anchor_seq))
            .then_with(|| left.candidate_id.cmp(&right.candidate_id))
    });
}

struct Scan {
    watermark: Option<Watermark>,
    signals: Vec<AnomalySignal>,
    /// The number of signals above the effective floor (used by the
    /// count-only scan, where `signals` stays empty).
    count: usize,
}

fn scan(
    conn: &Connection,
    now: DateTime<FixedOffset>,
    since_override: Option<i64>,
    count_only: bool,
) -> Result<Scan, LearningError> {
    let tasks = load_tasks(conn, now)?;
    let reflect_ids: BTreeSet<String> = tasks
        .iter()
        .filter(|task| task.is_reflect)
        .map(|task| task.candidate_id.clone())
        .collect();
    let watermark = watermark_of(&tasks);
    let actor_events = load_actor_events(conn, &reflect_ids)?;
    let qualification_flips = collect_qualification_flips(conn, now)?;
    let watermark_since = default_since(&watermark);
    // The floor must cover both the report filter and the watermark-based
    // count: an explicit `--since-seq` above the watermark must not drop the
    // signals the pending count still needs, so take the smaller bound.
    let floor = since_override.map_or(watermark_since, |since| since.min(watermark_since));
    let mut sink = SignalSink::new(floor, count_only);
    collect_signals(
        &tasks,
        &actor_events,
        &watermark,
        &qualification_flips,
        &mut sink,
    );
    Ok(Scan {
        watermark,
        signals: sink.signals,
        count: sink.count,
    })
}

fn default_since(watermark: &Option<Watermark>) -> i64 {
    watermark
        .as_ref()
        .map(|watermark| watermark.event_seq)
        .unwrap_or(0)
}

fn count_since(signals: &[AnomalySignal], since: i64) -> usize {
    signals
        .iter()
        .filter(|signal| is_environmental(&signal.kind) || signal.signal_seq > since)
        .count()
}

/// The count-only scan of an already-open connection, without starting a
/// snapshot of its own (callers that already hold one — `learning inject` —
/// must not nest transactions).
pub(crate) fn unreviewed_total_in(
    conn: &Connection,
    now: DateTime<FixedOffset>,
) -> Result<usize, LearningError> {
    Ok(scan(conn, now, None, true)?.count)
}

/// The number of signals not yet covered by the watermark (the default
/// `learning anomalies` report, environment signal included).
///
/// This is the one counter shared with `learning inject`'s pending-signal line
/// and with 90 `AM-REFLECT`, so all three surfaces always agree.
pub fn unreviewed_total(
    store: &LearningStore,
    now: DateTime<FixedOffset>,
) -> Result<usize, LearningError> {
    store::read_snapshot(store.connection(), || {
        unreviewed_total_in(store.connection(), now)
    })
}

/// The text form: one line per signal, then one summary line. LF only, no
/// trailing spaces, exactly one final newline.
pub fn render_anomalies_text(report: &AnomaliesReport) -> String {
    let mut text = String::new();
    for signal in &report.signals {
        text.push_str(&signal.kind);
        text.push_str(&format!(
            " seq={} anchor={} candidate={} actor={}",
            signal.signal_seq,
            signal.anchor_seq,
            if signal.candidate_id.is_empty() {
                "-"
            } else {
                signal.candidate_id.as_str()
            },
            if signal.actor.is_empty() {
                "-"
            } else {
                signal.actor.as_str()
            },
        ));
        if !signal.detail.is_empty() {
            text.push(' ');
            text.push_str(&signal.detail);
        }
        text.push('\n');
    }
    let watermark = report
        .watermark
        .as_ref()
        .map(|watermark| format!("{}:{}", watermark.event_seq, watermark.task_id))
        .unwrap_or_else(|| "none".to_string());
    let by_kind = if report.by_kind.is_empty() {
        "none".to_string()
    } else {
        report
            .by_kind
            .iter()
            .map(|(kind, count)| format!("{kind}={count}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    text.push_str(&format!(
        "anomalies: {} signal(s), unreviewed {}, since_seq {}, watermark {}, by_kind {}\n",
        report.signals.len(),
        report.unreviewed_total,
        report.since_seq,
        watermark,
        by_kind,
    ));
    text
}

impl LearningStore {
    /// `learning anomalies`: the deterministic signal list of this store.
    /// Strictly read-only.
    ///
    /// `since_seq` defaults to the watermark. `unreviewed_total` is always the
    /// watermark-based default count, so an explicit `--since-seq` changes the
    /// reported list without changing the pending count.
    pub fn anomalies(
        &self,
        since_seq: Option<i64>,
        now: DateTime<FixedOffset>,
    ) -> Result<AnomaliesReport, LearningError> {
        let result = store::read_snapshot(self.connection(), || {
            scan(self.connection(), now, since_seq, false)
        })?;
        let since = since_seq.unwrap_or_else(|| default_since(&result.watermark));
        let reported: Vec<AnomalySignal> = result
            .signals
            .iter()
            .filter(|signal| is_environmental(&signal.kind) || signal.signal_seq > since)
            .cloned()
            .collect();
        let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
        for signal in &reported {
            *by_kind.entry(signal.kind.clone()).or_insert(0) += 1;
        }
        let mut report = AnomaliesReport {
            ok: true,
            root: self.root().to_string_lossy().into_owned(),
            watermark: result.watermark.clone(),
            since_seq: since,
            signals: reported,
            unreviewed_total: count_since(&result.signals, default_since(&result.watermark)),
            by_kind,
            text: String::new(),
        };
        report.text = render_anomalies_text(&report);
        Ok(report)
    }
}

#[cfg(test)]
mod differential_tests {
    use super::*;

    fn stamp(minutes_from_epoch: i64) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").expect("fixture")
            + ChronoDuration::minutes(minutes_from_epoch)
    }

    fn create_event(seq: i64, minute: i64, actor: &str) -> ActorEvent {
        ActorEvent {
            event_seq: seq,
            recorded_at: stamp(minute),
            actor: actor.to_string(),
            source: ActorSource::Create,
            candidate_id: format!("cand_{seq}"),
        }
    }

    #[test]
    fn create_burst_two_pointer_matches_the_quadratic_reference() {
        let mut events: Vec<ActorEvent> = (0..10)
            .map(|index| create_event(index + 1, index, "a"))
            .collect();
        events.push(create_event(11, 0, "b"));
        events.push(create_event(12, 5, "b"));
        // A second burst after a long gap, plus an exact duplicate timestamp.
        events.push(create_event(13, 1000, "a"));
        events.push(create_event(14, 1001, "a"));
        events.push(create_event(15, 1002, "a"));
        events.push(create_event(16, 1003, "a"));
        events.push(create_event(17, 1004, "a"));
        events.push(create_event(18, 1004, "a"));

        let mut by_actor: HashMap<&str, Vec<&ActorEvent>> = HashMap::new();
        for event in &events {
            by_actor
                .entry(event.actor.as_str())
                .or_default()
                .push(event);
        }
        let window = ChronoDuration::minutes(CREATE_BURST_WINDOW_MINUTES);
        let mut saw_hit = false;
        for list in by_actor.values() {
            let fast = create_burst_hits(list, window);
            let slow: Vec<(usize, usize)> = (0..list.len())
                .filter_map(|index| {
                    let anchor = list[index];
                    let start = anchor.recorded_at - window;
                    let count = list[..=index]
                        .iter()
                        .filter(|event| event.recorded_at > start)
                        .count();
                    (count >= CREATE_BURST_MIN_EVENTS && count % CREATE_BURST_MIN_EVENTS == 0)
                        .then_some((index, count))
                })
                .collect();
            assert_eq!(fast, slow, "actor {}", list[0].actor);
            saw_hit |= !fast.is_empty();
        }
        assert!(
            saw_hit,
            "the fixture must exercise at least one burst anchor"
        );
    }

    #[test]
    fn multi_actor_two_pointer_matches_the_quadratic_reference() {
        let specs: Vec<(i64, i64, &str)> = vec![
            (0, 1, "x"),
            (10, 2, "y"),
            (20, 3, "x"),
            (30, 4, "z"),
            (40, 5, "w"),
            (24 * 60 + 1, 6, "x"),
            (24 * 60 + 2, 7, "y"),
            (24 * 60 + 3, 8, "z"),
        ];
        let events: Vec<(DateTime<FixedOffset>, i64, &str)> = specs
            .iter()
            .map(|(minute, seq, actor)| (stamp(*minute), *seq, *actor))
            .collect();
        let window = ChronoDuration::hours(MULTI_ACTOR_WINDOW_HOURS);
        let fast = multi_actor_anchor(&events, window);
        let slow = (0..events.len()).find_map(|index| {
            let start = events[index].0 - window;
            let distinct: BTreeSet<&str> = events[..=index]
                .iter()
                .filter(|event| event.0 > start)
                .map(|event| event.2)
                .collect();
            (distinct.len() >= MULTI_ACTOR_MIN_ACTORS).then_some((
                events[index].1,
                events[index].2,
                distinct.len(),
            ))
        });
        assert_eq!(fast, slow);
        assert_eq!(fast, Some((4, "z", 3)));
    }
}
