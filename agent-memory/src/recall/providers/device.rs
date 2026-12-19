//! Device provider: the explicitly configured device-notes root (§3.4 Device).
//!
//! Readable set = direct children matching `^\d{4}-\d{2}-\d{2}_.+\.md$`, no
//! recursion, hidden entries excluded. A filename + body document is matched
//! with the same lexical rule as OpenCode; `text_range` is the first body hit's
//! line, or the body's first block when only the filename matched.

use crate::recall::budget::Budget;
use crate::recall::config::SourceConfig;
use crate::recall::contract::{
    codes, status, DEVICE_FILENAME_BLOCK_MAX_BYTES, DEVICE_FILE_PATTERN, RANK_BASIS_LEXICAL_WINDOW,
    ROLE_USER, SCHEMA_MD_V1, SCORE_KIND_NONE, SESSION_KIND_UNKNOWN, SOURCE_KIND_DEVICE,
    UNIT_KIND_TEXT,
};
use crate::recall::device_meta;
use crate::recall::graph::RelatedItem;
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::providers::{rank_hits, ScanMeta, SourceHit, SourceOutcome};
use crate::recall::refs::{hit_id, Fingerprint, HitRef, Locator};
use crate::recall::snapshot::Window;
use crate::recall::text::{fold_ascii, snippet, utf8_floor};
use chrono::NaiveDate;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

pub struct DeviceRequest<'a> {
    pub source: &'a SourceConfig,
    pub terms: &'a [String],
    pub budget: &'a Budget,
    pub snippet_bytes: usize,
    pub read_root: &'a Path,
    pub observe_root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Bytes,
    Time,
}

pub fn search(request: &DeviceRequest<'_>) -> SourceOutcome {
    let window = if request.observe_root {
        Some(Window::open(request.read_root))
    } else {
        None
    };
    let mut outcome = scan(request);
    if let Some(window) = window {
        let (side_effects, violations) = window.close();
        outcome.side_effects = side_effects;
        if !violations.is_empty() {
            outcome.violations = violations;
            outcome.status = status::ERROR;
            outcome.error_message =
                Some("observed root changed outside the C-level runtime artifacts".to_string());
        }
    }
    outcome
}

fn pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(DEVICE_FILE_PATTERN).expect("device pattern compiles"))
}

/// Older direct text refs need not carry a date, but no device ref may
/// descend into a subdirectory or select an alternate stream.
pub(in crate::recall) fn direct_file_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', ':'])
}

fn direct_note_name(name: &str) -> bool {
    direct_file_name(name) && pattern().is_match(name)
}

fn note_date(name: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(name.get(..10)?, "%Y-%m-%d").ok()
}

/// One direct, dated event name. Both separators are reserved even on Unix:
/// text ref readback treats either spelling as a directory boundary.
pub(in crate::recall) fn admitted_note_date(name: &str) -> Option<NaiveDate> {
    if !direct_note_name(name) {
        return None;
    }
    note_date(name)
}

fn scan(request: &DeviceRequest<'_>) -> SourceOutcome {
    let source = request.source;
    let started = Instant::now();
    let entries = match std::fs::read_dir(request.read_root) {
        Ok(entries) => entries,
        Err(err) => {
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNAVAILABLE,
                code: Some(codes::SOURCE_ROOT_INVALID),
                detail: Some(serde_json::json!({"reason": "root_unreadable"})),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(format!("device root cannot be read: {err}")),
                side_effects: Vec::new(),
                violations: Vec::new(),
            }
        }
    };

    let root_sha = root_sha256(&source.root);
    let today = device_meta::today();
    let mut hits: Vec<SourceHit> = Vec::new();
    let mut skipped = 0u64;
    let mut unresolved = 0u64;
    let mut invalid_date = false;
    let mut unreadable = false;
    let mut reader = NoteReader::new(request.budget, started);
    let mut docs = Vec::new();
    let mut limited = false;
    let mut stop: Option<StopReason> = None;

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            skipped += 1;
            continue;
        };
        if file_type.is_dir() {
            // No recursion: sub-directories are simply not part of the set.
            continue;
        }
        if file_type.is_symlink() {
            // Never follow a junction/symlink to the outside of the root.
            skipped += 1;
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            skipped += 1;
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if !direct_note_name(&name) {
            continue;
        }
        let date = match note_date(&name) {
            Some(date) => date,
            None => {
                skipped += 1;
                invalid_date = true;
                continue;
            }
        };
        let body = match reader.read(request.read_root, &name) {
            Ok(body) => body,
            Err(Some(reason)) => {
                stop = Some(reason);
                break;
            }
            Err(None) => {
                skipped += 1;
                unreadable = true;
                continue;
            }
        };
        let consumed = request.budget.max_bytes_per_source - reader.remaining;
        let (meta, facts, note_body) = device_meta::split_detailed(&body);
        let title = device_meta::display_title_at(&meta, &facts, note_body, &name, today);
        let tags = device_meta::tags(&meta, note_body);
        // Retain a bounded graph from this pass. Even a scan hit outside
        // the graph has a title calculated from its own original bytes.
        if docs.len() < ENRICH_MAX_FILES && consumed <= ENRICH_MAX_BYTES {
            docs.push(NoteDoc {
                name: name.clone(),
                body: body.clone(),
                title: title.clone(),
                tags: tags.clone(),
                links: device_meta::links(&meta, note_body),
                superseded_by: facts.superseded_by,
            });
        } else {
            limited = true;
        }
        // Search the body without the YAML block (its keys are present in every
        // event and would match queries like `status`). The summary and tags
        // remain searchable as metadata; a metadata-only hit projects the first
        // body block, never the `---` delimiter.
        let prefix_len = body.len() - note_body.len();
        let prefix_lines = body[..prefix_len]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count() as u64;
        let meta_terms = distinct_terms(
            &format!(
                "{name}\n{}\n{}",
                meta.summary.as_deref().unwrap_or(""),
                tags.join(" ")
            ),
            request.terms,
        );
        let body_found = match_document(&name, note_body, request.terms);
        let Some(mut found) = body_found.or_else(|| {
            (meta_terms > 0).then_some(DocumentMatch {
                distinct_terms: meta_terms,
                document_offset: 0,
                body_hit: None,
            })
        }) else {
            continue;
        };
        if meta_terms > found.distinct_terms {
            found.distinct_terms = meta_terms;
        }
        let (mut range, snippet_text, snippet_truncated) =
            project(note_body.as_bytes(), found, request.snippet_bytes);
        range.byte_start += prefix_len as u64;
        range.byte_end += prefix_len as u64;
        range.line_start += prefix_lines;
        range.line_end += prefix_lines;
        if range.byte_start == range.byte_end {
            // Every emitted ref must be readable (§3.1). An empty range is not:
            // a filename-only hit on an empty body is dropped and reported as
            // CONTENT_UNRESOLVED instead of producing an unreadable hit.
            unresolved += 1;
            continue;
        }
        let sort_time = date
            .and_hms_opt(0, 0, 0)
            .map(|stamp| stamp.and_utc().timestamp())
            .unwrap_or(0);
        let hit = HitRef {
            source_id: source.source_id.clone(),
            source_kind: crate::recall::contract::SOURCE_KIND_DEVICE.to_string(),
            root_sha256: root_sha.clone(),
            rel_path: name.clone(),
            schema_gen: crate::recall::contract::SCHEMA_MD_V1.to_string(),
            locator: Locator::empty(),
            fingerprint: Fingerprint {
                range_sha256: sha256_hex(
                    &body.as_bytes()[range.byte_start as usize..range.byte_end as usize],
                ),
                file_sha256: Some(sha256_hex(body.as_bytes())),
                row_sha256: None,
            },
            text_range: range,
        };
        hits.push(SourceHit {
            hit,
            title,
            snippet: snippet_text,
            snippet_truncated,
            score: None,
            score_kind: SCORE_KIND_NONE,
            rank_basis: RANK_BASIS_LEXICAL_WINDOW,
            distinct_terms: found.distinct_terms,
            first_byte: found.document_offset,
            sort_time,
            sort_id: name,
            related: Vec::new(),
            exact: None,
            scan_meta: Some(ScanMeta {
                role: ROLE_USER,
                kind: UNIT_KIND_TEXT,
                session_kind: SESSION_KIND_UNKNOWN,
            }),
        });
    }

    rank_hits(&mut hits);
    let consumed = request.budget.max_bytes_per_source - reader.remaining;

    let mut detail = Map::new();
    if skipped > 0 {
        if invalid_date {
            detail.insert("reason".into(), Value::String("invalid_date".to_string()));
        } else if unreadable {
            detail.insert("reason".into(), Value::String("unreadable".to_string()));
        }
    }
    if unresolved > 0 {
        detail.insert("CONTENT_UNRESOLVED".into(), Value::from(unresolved));
    }
    if let Some(reason) = stop {
        let mut budget = Map::new();
        match reason {
            StopReason::Bytes => {
                budget.insert(
                    "reason".into(),
                    Value::String(codes::BUDGET_BYTES.to_string()),
                );
                budget.insert("consumed_bytes".into(), Value::from(consumed));
            }
            StopReason::Time => {
                budget.insert(
                    "reason".into(),
                    Value::String(codes::BUDGET_TIME.to_string()),
                );
                budget.insert(
                    "elapsed_ms".into(),
                    Value::from(started.elapsed().as_millis() as u64),
                );
            }
        }
        detail.insert("budget".into(), Value::Object(budget));
    }

    let (status_value, code, message) = if skipped > 0 || unresolved > 0 {
        (
            status::PARTIAL,
            Some(if skipped > 0 {
                codes::RECORD_SKIPPED
            } else {
                codes::CONTENT_UNRESOLVED
            }),
            Some(format!(
                "{skipped} device record(s) skipped, {unresolved} hit(s) without a readable range"
            )),
        )
    } else if let Some(reason) = stop {
        (
            status::TRUNCATED,
            Some(match reason {
                StopReason::Bytes => codes::BUDGET_BYTES,
                StopReason::Time => codes::BUDGET_TIME,
            }),
            Some("device source budget exhausted".to_string()),
        )
    } else if hits.is_empty() {
        (status::EMPTY, None, None)
    } else {
        (status::OK, None, None)
    };

    let mut outcome = SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code,
        detail: if detail.is_empty() {
            None
        } else {
            Some(Value::Object(detail))
        },
        hits,
        warnings: Vec::new(),
        error_message: message,
        side_effects: Vec::new(),
        violations: Vec::new(),
    };
    if !outcome.hits.is_empty() {
        reader.remaining = reader.remaining.min(ENRICH_MAX_BYTES);
        let reuse = load_reuse(request.read_root, &mut reader);
        attach_related(
            source,
            &mut outcome,
            &docs,
            limited || stop.is_some(),
            0..ENRICH_MAX_HITS,
        );
        apply_reuse(&mut outcome, &reuse);
    }
    outcome
}

#[derive(Debug, Clone, Copy)]
struct DocumentMatch {
    distinct_terms: usize,
    /// Earliest hit in document order (filename, then body).
    document_offset: usize,
    /// Earliest body hit and the byte length of that term (for the snippet).
    body_hit: Option<(usize, usize)>,
}

fn distinct_terms(text: &str, terms: &[String]) -> usize {
    let folded = fold_ascii(text);
    terms
        .iter()
        .filter(|term| folded.contains(fold_ascii(term).as_str()))
        .count()
}

fn match_document(name: &str, body: &str, terms: &[String]) -> Option<DocumentMatch> {
    if terms.is_empty() {
        return None;
    }
    let folded_name = fold_ascii(name);
    let folded_body = fold_ascii(body);
    let body_base = name.len() + 1;
    let mut distinct = 0usize;
    let mut document_offset: Option<usize> = None;
    let mut body_hit: Option<(usize, usize)> = None;
    for term in terms {
        let in_name = folded_name.find(term.as_str());
        let in_body = folded_body.find(term.as_str());
        if in_name.is_none() && in_body.is_none() {
            continue;
        }
        distinct += 1;
        let offset = match (in_name, in_body) {
            (Some(offset), _) => offset,
            (None, Some(offset)) => body_base + offset,
            (None, None) => continue,
        };
        document_offset = Some(document_offset.map_or(offset, |current| current.min(offset)));
        if let Some(offset) = in_body {
            body_hit = Some(match body_hit {
                Some((current, len)) if current <= offset => (current, len),
                _ => (offset, term.len()),
            });
        }
    }
    document_offset.map(|document_offset| DocumentMatch {
        distinct_terms: distinct,
        document_offset,
        body_hit,
    })
}

fn project(body: &[u8], found: DocumentMatch, snippet_bytes: usize) -> (TextRange, String, bool) {
    if let Some((offset, term_len)) = found.body_hit {
        let start = crate::recall::text::line_start_of(body, offset);
        let mut end = body[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| start + index)
            .unwrap_or(body.len());
        // A CRLF terminator is one line ending: keep neither `\r` nor `\n`.
        if end > start && body[end - 1] == b'\r' {
            end -= 1;
        }
        let range = TextRange::from_span(body, start, end.max(start));
        let text = std::str::from_utf8(&body[start..end.max(start)]).unwrap_or_default();
        let (display, truncated) = snippet(text, offset - start, term_len, snippet_bytes);
        return (range, display, truncated);
    }

    // Filename-only hit: the body's first block.
    let empty = body.is_empty();
    let text = std::str::from_utf8(body).unwrap_or_default();
    let end = if empty {
        0
    } else {
        let line_end = body
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(body.len());
        let cap = line_end.min(DEVICE_FILENAME_BLOCK_MAX_BYTES);
        utf8_floor(text, cap)
    };
    let range = TextRange::from_span(body, 0, end);
    let (display, truncated) = snippet(text, 0, 0, snippet_bytes);
    (range, display, truncated)
}

// ---------------------------------------------------------------------------
// Enrichment: frontmatter titles, related notes, and reuse ordering
// ---------------------------------------------------------------------------

struct NoteDoc {
    name: String,
    body: String,
    title: String,
    tags: Vec<String>,
    links: Vec<String>,
    superseded_by: Option<String>,
}

/// Enrichment is best-effort: the graph pass is bounded so a large or
/// OneDrive-backed memory root cannot turn every search into a full read.
const ENRICH_MAX_FILES: usize = 512;
const ENRICH_MAX_BYTES: u64 = 8 * 1024 * 1024;
const ENRICH_MAX_HITS: usize = 20;

/// One per-source allowance, including failed/invalid reads. Reserve the
/// observed length before reading and never let a growing file exceed it.
struct NoteReader {
    remaining: u64,
    started: Instant,
    elapsed_limit_ms: u64,
}

impl NoteReader {
    fn new(budget: &Budget, started: Instant) -> Self {
        Self {
            remaining: budget.max_bytes_per_source,
            started,
            elapsed_limit_ms: budget.max_elapsed_ms_per_source,
        }
    }

    fn expired(&self) -> bool {
        self.started.elapsed().as_millis() >= u128::from(self.elapsed_limit_ms)
    }

    fn read(&mut self, root: &Path, name: &str) -> Result<String, Option<StopReason>> {
        if self.expired() {
            return Err(Some(StopReason::Time));
        }
        if self.remaining == 0 {
            return Err(Some(StopReason::Bytes));
        }
        let (mut file, size) = crate::recall::read::open_regular_text(root, name).ok_or(None)?;
        self.remaining = self
            .remaining
            .checked_sub(size)
            .ok_or(Some(StopReason::Bytes))?;
        let mut bytes = Vec::new();
        let mut chunk = [0; 16 * 1024];
        while (bytes.len() as u64) < size {
            if self.expired() {
                return Err(Some(StopReason::Time));
            }
            let len = chunk.len().min((size - bytes.len() as u64) as usize);
            file.read_exact(&mut chunk[..len]).map_err(|_| None)?;
            bytes.extend_from_slice(&chunk[..len]);
        }
        if file.metadata().map_err(|_| None)?.len() != size {
            return Err(None);
        }
        String::from_utf8(bytes).map_err(|_| None)
    }
}

/// Page hits have priority over graph-only notes. Attempts (including
/// invalid files) share a single count cap and duplicate names never retry.
fn load_notes_at(
    root: &Path,
    today: NaiveDate,
    reader: &mut NoteReader,
    priority: &[&str],
    graph: bool,
) -> (Vec<NoteDoc>, bool) {
    let mut docs = Vec::new();
    let mut seen = HashSet::new();
    let mut limited = false;
    let mut load = |name: &str| {
        if reader.expired() {
            limited = true;
            return false;
        }
        if admitted_note_date(name).is_none() || seen.contains(name) {
            return true;
        }
        if seen.len() == ENRICH_MAX_FILES || reader.remaining == 0 {
            limited = true;
            return false;
        }
        seen.insert(name.to_string());
        let Ok(body) = reader.read(root, name) else {
            limited = true;
            return true;
        };
        let (meta, facts, note_body) = device_meta::split_detailed(&body);
        docs.push(NoteDoc {
            title: device_meta::display_title_at(&meta, &facts, note_body, name, today),
            tags: device_meta::tags(&meta, note_body),
            links: device_meta::links(&meta, note_body),
            superseded_by: facts.superseded_by,
            name: name.to_string(),
            body,
        });
        true
    };
    if priority.iter().all(|name| load(name)) && graph {
        let Ok(entries) = std::fs::read_dir(root) else {
            return (docs, true);
        };
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                if !load(&name) {
                    break;
                }
            }
        }
    }
    (docs, limited)
}

fn resolve_link(link: &str, by_name: &HashMap<String, usize>) -> Option<usize> {
    if let Some(index) = by_name.get(link) {
        return Some(*index);
    }
    by_name.get(&format!("{link}.md")).copied()
}

fn resolve_successor(target: &str, by_name: &HashMap<String, usize>) -> Option<usize> {
    let with_extension = by_name.get(&format!("{target}.md")).copied();
    if target.ends_with(".md") {
        // Never reinterpret an explicit filename as a stem. If both spellings
        // exist, the intended successor is ambiguous.
        if with_extension.is_some() {
            return None;
        }
        return by_name.get(target).copied();
    }
    with_extension
}

fn reference_for(source: &SourceConfig, doc: &NoteDoc) -> HitRef {
    HitRef {
        source_id: source.source_id.clone(),
        source_kind: SOURCE_KIND_DEVICE.to_string(),
        root_sha256: root_sha256(&source.root),
        rel_path: doc.name.clone(),
        schema_gen: SCHEMA_MD_V1.to_string(),
        locator: Locator::empty(),
        fingerprint: Fingerprint {
            range_sha256: sha256_hex(doc.body.as_bytes()),
            // The full-file hash is optional for a device ref; skipping it
            // avoids re-streaming every related note on each search.
            file_sha256: None,
            row_sha256: None,
        },
        text_range: TextRange::from_span(doc.body.as_bytes(), 0, doc.body.len()),
    }
}

fn related_for(
    source: &SourceConfig,
    docs: &[NoteDoc],
    by_name: &HashMap<String, usize>,
    tag_index: &HashMap<String, Vec<usize>>,
    index: usize,
) -> Vec<RelatedItem> {
    let Some(doc) = docs.get(index) else {
        return Vec::new();
    };
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Relation {
        Successor,
        Link,
        Tag,
    }
    // Insert the strongest relation first and never follow another hop.
    let mut relations = HashMap::new();
    if let Some(other) = doc
        .superseded_by
        .as_deref()
        .and_then(|target| resolve_successor(target, by_name))
    {
        relations.insert(other, Relation::Successor);
    }
    for link in &doc.links {
        if let Some(other) = resolve_link(link, by_name) {
            relations.entry(other).or_insert(Relation::Link);
        }
    }
    for tag in &doc.tags {
        if let Some(others) = tag_index.get(tag) {
            for other in others {
                relations.entry(*other).or_insert(Relation::Tag);
            }
        }
    }
    relations.remove(&index);
    // A zero-length range is not readable. Filter before taking the top
    // three, even if a second link also points to this empty file.
    relations.retain(|&other, _| !docs[other].body.is_empty());
    let mut ranked: Vec<_> = relations.into_iter().collect();
    ranked.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| docs[a.0].name.cmp(&docs[b.0].name))
    });
    ranked
        .into_iter()
        .take(3)
        .map(|(other, relation)| {
            let reference = reference_for(source, &docs[other]);
            RelatedItem {
                hit_id: hit_id(&reference),
                title: if relation == Relation::Successor {
                    format!("[替代指向] {}", docs[other].title)
                } else {
                    docs[other].title.clone()
                },
                reference,
                edge: if relation == Relation::Tag {
                    "tag"
                } else {
                    "link"
                },
                direction: "out",
                hops: 1,
                turn: 0,
            }
        })
        .collect()
}

fn load_reuse(root: &Path, reader: &mut NoteReader) -> HashMap<String, u32> {
    // The derived state is written by `Update-Index.ps1` (memory_runtime.py
    // stats); reading it is constant-size and avoids parsing the touch log on
    // every search.
    let Ok(text) = reader.read(root, ".recall/state.json") else {
        return HashMap::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let Some(files) = data.get("files").and_then(Value::as_object) else {
        return HashMap::new();
    };
    let mut result = HashMap::new();
    for (name, entry) in files {
        let days = entry.get("days").and_then(Value::as_u64).unwrap_or(0);
        let sessions = entry.get("sessions").and_then(Value::as_u64).unwrap_or(0);
        result.insert(name.clone(), days.max(sessions) as u32);
    }
    result
}

/// Reuse affects rank and runs before the merge. The remainder is spent
/// on the visible page only. Strict index hits have no snapshot to inspect.
pub(crate) struct IndexedPage {
    reader: NoteReader,
    strict: bool,
}

impl IndexedPage {
    pub(crate) fn prepare(
        source: &SourceConfig,
        outcome: &mut SourceOutcome,
        budget: &Budget,
        started: Instant,
        strict: bool,
    ) -> Self {
        let mut reader = NoteReader::new(budget, started);
        reader.remaining = reader.remaining.min(ENRICH_MAX_BYTES);
        if !strict {
            let reuse = load_reuse(Path::new(&source.root), &mut reader);
            apply_reuse(outcome, &reuse);
        }
        Self { reader, strict }
    }

    pub(crate) fn finish(
        mut self,
        source: &SourceConfig,
        outcome: &mut SourceOutcome,
        ranks: &[usize],
    ) {
        if ranks.is_empty() {
            return;
        }
        let today = device_meta::today();
        let (docs, limited) = if self.strict {
            (Vec::new(), true)
        } else {
            let priority: Vec<_> = ranks
                .iter()
                .map(|&i| outcome.hits[i].hit.rel_path.as_str())
                .collect();
            load_notes_at(
                Path::new(&source.root),
                today,
                &mut self.reader,
                &priority,
                ranks.iter().any(|&i| i < ENRICH_MAX_HITS),
            )
        };
        let mut related = Vec::new();
        for &rank in ranks {
            let hit = &mut outcome.hits[rank];
            let Some(doc) = docs.iter().find(|doc| doc.name == hit.hit.rel_path) else {
                hit.title = format!("[状态未知] {}", hit.title);
                continue;
            };
            // A device index row fingerprints the entire file. Never pair a
            // newer summary or graph with the cached snippet and old ref.
            if sha256_hex(doc.body.as_bytes()) != hit.hit.fingerprint.range_sha256 {
                let (meta, facts, _) = device_meta::split_detailed(&doc.body);
                hit.title =
                    device_meta::annotated_title(&meta, &facts, &hit.title, today, "[索引已过期]");
            } else {
                hit.title.clone_from(&doc.title);
                if rank < ENRICH_MAX_HITS {
                    related.push(rank);
                }
            }
        }
        attach_related(source, outcome, &docs, limited, related);
    }
}

/// Enrich a standalone indexed outcome under the default allowance. Device
/// scans already include their graph, annotations and reuse ordering.
pub fn enrich(source: &SourceConfig, outcome: &mut SourceOutcome) {
    if outcome
        .hits
        .first()
        .is_some_and(|hit| hit.scan_meta.is_none())
    {
        let ranks: Vec<_> = (0..outcome.hits.len()).collect();
        IndexedPage::prepare(source, outcome, &Budget::default(), Instant::now(), false)
            .finish(source, outcome, &ranks);
    }
}

fn attach_related(
    source: &SourceConfig,
    outcome: &mut SourceOutcome,
    docs: &[NoteDoc],
    limited: bool,
    ranks: impl IntoIterator<Item = usize>,
) {
    let by_name: HashMap<String, usize> = docs
        .iter()
        .enumerate()
        .map(|(index, doc)| (doc.name.clone(), index))
        .collect();
    if limited {
        let mut detail = outcome
            .detail
            .take()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        detail.insert("related_limited".into(), Value::Bool(true));
        outcome.detail = Some(Value::Object(detail));
    }
    let mut tag_index: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, doc) in docs.iter().enumerate() {
        for tag in &doc.tags {
            tag_index.entry(tag.clone()).or_default().push(index);
        }
    }
    for rank in ranks {
        let Some(hit) = outcome.hits.get_mut(rank) else {
            break;
        };
        if let Some(index) = by_name.get(&hit.hit.rel_path).copied() {
            hit.related = related_for(source, docs, &by_name, &tag_index, index);
        }
    }
}

fn apply_reuse(outcome: &mut SourceOutcome, reuse: &HashMap<String, u32>) {
    // A bounded boost, not a re-rank: 10% of the best native score per
    // log2(reuse + 1), capped at 30%. A scan outcome has no native score, so
    // it keeps the lexical order and uses reuse only inside an equal
    // distinct-term tier.
    let max_score = outcome
        .hits
        .iter()
        .filter_map(|hit| hit.score)
        .fold(0.0_f64, f64::max);
    if max_score > 0.0 {
        for hit in outcome.hits.iter_mut() {
            if let Some(score) = hit.score {
                let count = reuse.get(&hit.hit.rel_path).copied().unwrap_or(0) as f64;
                let boost = (0.1 * (1.0 + count).log2()).min(0.3) * max_score;
                hit.score = Some(score + boost);
            }
        }
        outcome.hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    } else {
        outcome.hits.sort_by(|a, b| {
            b.distinct_terms.cmp(&a.distinct_terms).then_with(|| {
                reuse
                    .get(&b.hit.rel_path)
                    .copied()
                    .unwrap_or(0)
                    .cmp(&reuse.get(&a.hit.rel_path).copied().unwrap_or(0))
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::text::tokenize;

    #[test]
    fn note_names_cannot_turn_into_subpaths() {
        assert!(direct_note_name("2026-01-01_设备.md"));
        for name in [
            r"2026-01-01_a\b.md",
            "2026-01-01_a/b.md",
            "2026-01-01_a:b.md",
        ] {
            assert!(!direct_note_name(name));
        }
        assert!(note_date("２０２６-01-01_x.md").is_none());
    }

    #[test]
    fn filename_and_body_are_one_document() {
        let terms = tokenize("event");
        let found = match_document("2026-10-25_event.md", "body without it", &terms).unwrap();
        assert_eq!(found.distinct_terms, 1);
        assert_eq!(found.document_offset, "2026-10-25_".len());
        assert!(found.body_hit.is_none(), "hit is in the filename only");

        let terms = tokenize("断电");
        let found = match_document("2026-10-25_event.md", "今天断电了", &terms).unwrap();
        assert!(found.body_hit.is_some());
    }

    #[test]
    fn filename_only_hit_takes_the_first_body_block() {
        let terms = tokenize("event");
        let body = "first line\nsecond line\n";
        let found = match_document("2026-10-25_event.md", body, &terms).unwrap();
        let (range, _, _) = project(body.as_bytes(), found, 400);
        assert_eq!(
            (range.byte_start, range.byte_end),
            (0, "first line".len() as u64)
        );

        let (range, _, _) = project(b"", found, 400);
        assert_eq!((range.byte_start, range.byte_end), (0, 0));
    }

    #[test]
    fn scan_ignores_frontmatter_keys_and_reads_after_the_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2026-11-01_a.md");
        crate::test_support::write_file(
            &path,
            "---\nschema: 1\nsummary: BT 代理\nstatus: active\n---\nClash 吞掉 BT 的 UDP\n",
        )
        .unwrap();
        let source = SourceConfig {
            source_id: "device".to_string(),
            kind: crate::recall::config::SourceKind::Device,
            root: dir.path().to_string_lossy().to_string(),
            enabled: true,
            index: true,
            db: None,
            storage: None,
            include: Vec::new(),
            exclude: Vec::new(),
            files: Vec::new(),
            host: None,
            config_path: None,
            key: None,
            extra_files: Vec::new(),
            carrier: Default::default(),
            reason: None,
        };
        let budget = Budget::default();
        let status_terms = vec!["status".to_string()];
        let none = search(&DeviceRequest {
            source: &source,
            terms: &status_terms,
            budget: &budget,
            snippet_bytes: 200,
            read_root: dir.path(),
            observe_root: false,
        });
        assert!(none.hits.is_empty(), "frontmatter keys must not match");
        let bt_terms = vec!["BT".to_string()];
        let hit = search(&DeviceRequest {
            source: &source,
            terms: &bt_terms,
            budget: &budget,
            snippet_bytes: 200,
            read_root: dir.path(),
            observe_root: false,
        });
        assert_eq!(hit.hits.len(), 1);
        let range = hit.hits[0].hit.text_range;
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body[range.byte_start as usize..range.byte_end as usize].contains("BT"));
        assert!(!body[range.byte_start as usize..range.byte_end as usize].contains("schema:"));
    }

    #[test]
    fn reuse_reads_the_derived_state_instead_of_the_touch_log() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".recall")).unwrap();
        crate::test_support::write_file(
            dir.path().join(".recall/state.json"),
            r#"{"schema":1,"files":{"a.md":{"reads":9,"days":3,"sessions":2}}}"#,
        )
        .unwrap();
        let source = SourceConfig {
            source_id: "device".to_string(),
            kind: crate::recall::config::SourceKind::Device,
            root: dir.path().to_string_lossy().to_string(),
            enabled: true,
            index: true,
            db: None,
            storage: None,
            include: Vec::new(),
            exclude: Vec::new(),
            files: Vec::new(),
            host: None,
            config_path: None,
            key: None,
            extra_files: Vec::new(),
            carrier: Default::default(),
            reason: None,
        };
        let reuse = load_reuse(
            Path::new(&source.root),
            &mut NoteReader::new(&Budget::default(), Instant::now()),
        );
        assert_eq!(reuse.get("a.md"), Some(&3));
    }

    #[test]
    fn related_uses_explicit_links_before_shared_tags() {
        let dir = tempfile::tempdir().unwrap();
        crate::test_support::write_file(
            dir.path().join("2026-11-01_a.md"),
            "---\nsummary: A\ntags: [网络]\nlinks: [2026-11-02_b]\n---\nA body\n",
        )
        .unwrap();
        crate::test_support::write_file(
            dir.path().join("2026-11-02_b.md"),
            "---\nsummary: B\ntags: [网络]\n---\nB body\n",
        )
        .unwrap();
        crate::test_support::write_file(
            dir.path().join("2026-11-03_c.md"),
            "---\nsummary: C\ntags: [网络]\n---\nC body\n",
        )
        .unwrap();
        let source = SourceConfig {
            source_id: "device".to_string(),
            kind: crate::recall::config::SourceKind::Device,
            root: dir.path().to_string_lossy().to_string(),
            enabled: true,
            index: true,
            db: None,
            storage: None,
            include: Vec::new(),
            exclude: Vec::new(),
            files: Vec::new(),
            host: None,
            config_path: None,
            key: None,
            extra_files: Vec::new(),
            carrier: Default::default(),
            reason: None,
        };
        let (docs, _) = load_notes_at(
            dir.path(),
            device_meta::today(),
            &mut NoteReader::new(&Budget::default(), Instant::now()),
            &[],
            true,
        );
        let by_name: HashMap<String, usize> = docs
            .iter()
            .enumerate()
            .map(|(index, doc)| (doc.name.clone(), index))
            .collect();
        let mut tag_index: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, doc) in docs.iter().enumerate() {
            for tag in &doc.tags {
                tag_index.entry(tag.clone()).or_default().push(index);
            }
        }
        let index = by_name["2026-11-01_a.md"];
        let related = related_for(&source, &docs, &by_name, &tag_index, index);
        assert_eq!(related.len(), 2);
        assert_eq!(related[0].reference.rel_path, "2026-11-02_b.md");
        assert_eq!(related[0].edge, "link");
        assert_eq!(related[1].edge, "tag");
    }

    #[test]
    fn filename_only_block_never_splits_a_character() {
        let terms = tokenize("event");
        let body = format!("{}\nrest", "中".repeat(2000));
        let found = match_document("2026-10-25_event.md", &body, &terms).unwrap();
        let (range, _, _) = project(body.as_bytes(), found, 400);
        assert_eq!(range.byte_end as usize, DEVICE_FILENAME_BLOCK_MAX_BYTES - 1);
        assert!(body.is_char_boundary(range.byte_end as usize));
    }

    fn test_source(root: &Path) -> SourceConfig {
        SourceConfig {
            source_id: "device".to_string(),
            kind: crate::recall::config::SourceKind::Device,
            root: root.to_string_lossy().to_string(),
            enabled: true,
            index: true,
            db: None,
            storage: None,
            include: Vec::new(),
            exclude: Vec::new(),
            files: Vec::new(),
            host: None,
            config_path: None,
            key: None,
            extra_files: Vec::new(),
            carrier: Default::default(),
            reason: None,
        }
    }

    fn write_test_config(dir: &Path, root: &Path, cache: &Path) -> std::path::PathBuf {
        crate::test_support::create_dir_all(cache).unwrap();
        let path = dir.join("recall-config.json");
        let value = serde_json::json!({
            "version": 2,
            "sources": [{
                "source_id": "device",
                "kind": "device",
                "root": root.to_string_lossy(),
                "enabled": true,
                "index": true
            }],
            "source_order": ["device"],
            "cache_root": cache.to_string_lossy(),
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false}
        });
        crate::test_support::write_file(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        path
    }

    fn day_string(day: chrono::NaiveDate) -> String {
        day.format("%Y-%m-%d").to_string()
    }

    fn search_hits(
        config: &crate::recall::config::RecallConfig,
        mode: &str,
        query: &str,
    ) -> Vec<crate::recall::search::SearchResult> {
        let request = crate::recall::search::SearchRequest::parse(&serde_json::json!({
            "query": query,
            "mode": mode,
            "sources": ["device"],
            "limit": 50
        }))
        .unwrap();
        crate::recall::search::memory_search(config, &request).results
    }

    fn titles_by_path(hits: &[crate::recall::search::SearchResult]) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = hits
            .iter()
            .map(|hit| (hit.reference.rel_path.clone(), hit.title.clone()))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn legacy_and_indexed_paths_show_prefixes_without_indexing_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        let cache = dir.path().join("cache");
        crate::test_support::create_dir_all(&root).unwrap();
        let today = device_meta::today();
        let valid = day_string(today - chrono::Duration::days(30));
        let future = day_string(today + chrono::Duration::days(30));
        let due = day_string(today - chrono::Duration::days(1));
        crate::test_support::write_file(root.join("2026-11-01_old.md"), "statenote 老笔记正文\n")
            .unwrap();
        crate::test_support::write_file(
            root.join("2026-11-02_active.md"),
            format!(
                "---\nsummary: 现行结论\nstatus: active\nverified_at: {valid}\nreview_after: {future}\n---\nstatenote active body\n"
            ),
        )
        .unwrap();
        crate::test_support::write_file(
            root.join("2026-11-03_superseded.md"),
            format!(
                "---\nsummary: 已被推翻\nstatus: superseded\nverified_at: {valid}\nreview_after: null\n---\nstatenote superseded body\n"
            ),
        )
        .unwrap();
        crate::test_support::write_file(
            root.join("2026-11-04_deprecated.md"),
            format!(
                "---\nsummary: 停用做法\nstatus: deprecated\nverified_at: null\nreview_after: {due}\n---\nstatenote deprecated body\n"
            ),
        )
        .unwrap();
        let expected = vec![
            (
                "2026-11-01_old.md".to_string(),
                "2026-11-01_old.md".to_string(),
            ),
            ("2026-11-02_active.md".to_string(), "现行结论".to_string()),
            (
                "2026-11-03_superseded.md".to_string(),
                "[已替代] 已被推翻".to_string(),
            ),
            (
                "2026-11-04_deprecated.md".to_string(),
                "[已弃用][需复核][尚未核验] 停用做法".to_string(),
            ),
        ];
        let config_path = write_test_config(dir.path(), &root, &cache);
        let config = crate::recall::config::load_config(&config_path).unwrap();

        // Before any index exists: explicit legacy and auto (which resolves to
        // legacy without an index) both carry the live presentation.
        for mode in ["legacy", "auto"] {
            assert_eq!(
                titles_by_path(&search_hits(&config, mode, "statenote")),
                expected,
                "{mode} before index"
            );
        }

        let reports =
            crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();
        assert_eq!(reports[0].status, "built", "{:?}", reports[0]);

        for mode in ["legacy", "exact", "auto", "hybrid"] {
            assert_eq!(
                titles_by_path(&search_hits(&config, mode, "statenote")),
                expected,
                "{mode} after index"
            );
        }
        // The fixed prompt labels are presentation only: none of the paths may
        // turn them into a retrieval signal.
        for word in ["已替代", "已弃用", "需复核", "尚未核验", "已验证"] {
            for mode in ["legacy", "exact", "auto", "hybrid"] {
                assert!(
                    search_hits(&config, mode, word).is_empty(),
                    "{mode} matched prompt text: {word}"
                );
            }
        }
    }

    #[test]
    fn related_titles_carry_live_prefixes_across_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        let cache = dir.path().join("cache");
        crate::test_support::create_dir_all(&root).unwrap();
        let today = device_meta::today();
        let valid = day_string(today - chrono::Duration::days(5));
        crate::test_support::write_file(
            root.join("2026-11-01_a.md"),
            "---\nsummary: 主事件\nstatus: active\nverified_at: null\nlinks: [2026-11-02_b]\n---\nrelationtoken body\n",
        )
        .unwrap();
        crate::test_support::write_file(
            root.join("2026-11-02_b.md"),
            "---\nsummary: 关联结论\nstatus: deprecated\nverified_at: null\nreview_after: null\n---\nrelated body\n",
        )
        .unwrap();
        let config_path = write_test_config(dir.path(), &root, &cache);
        let config = crate::recall::config::load_config(&config_path).unwrap();
        crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();

        for mode in ["legacy", "exact", "auto", "hybrid"] {
            let hits = search_hits(&config, mode, "relationtoken");
            assert_eq!(hits.len(), 1, "{mode}");
            assert_eq!(hits[0].title, "[尚未核验] 主事件", "{mode}");
            assert_eq!(hits[0].related.len(), 1, "{mode}");
            assert_eq!(hits[0].related[0].reference.rel_path, "2026-11-02_b.md");
            assert_eq!(
                hits[0].related[0].title, "[已弃用][尚未核验] 关联结论",
                "{mode}"
            );
        }

        // Changing the related note refreshes its related title without a
        // rebuild; the fixed labels stay out of retrieval.
        crate::test_support::write_file(
            root.join("2026-11-02_b.md"),
            format!(
                "---\nsummary: 关联结论\nstatus: active\nverified_at: {valid}\nreview_after: null\n---\nrelated body\n"
            ),
        )
        .unwrap();
        for mode in ["legacy", "exact", "auto", "hybrid"] {
            let hits = search_hits(&config, mode, "relationtoken");
            assert_eq!(hits[0].related[0].title, "关联结论", "{mode}");
            assert!(search_hits(&config, mode, "已弃用").is_empty(), "{mode}");
        }
    }

    #[test]
    fn indexed_status_change_refreshes_title_and_readback_stays_raw() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        let cache = dir.path().join("cache");
        crate::test_support::create_dir_all(&root).unwrap();
        let today = device_meta::today();
        let valid = day_string(today - chrono::Duration::days(10));
        let due = day_string(today - chrono::Duration::days(1));
        let future = day_string(today + chrono::Duration::days(20));
        let note = root.join("2026-11-10_mutable.md");
        let body = "mutabletoken 原始正文保留\n";
        crate::test_support::write_file(
            &note,
            format!(
                "---\nsummary: 状态会变\nstatus: active\nverified_at: null\nreview_after: {future}\n---\n{body}"
            ),
        )
        .unwrap();
        let config_path = write_test_config(dir.path(), &root, &cache);
        let config = crate::recall::config::load_config(&config_path).unwrap();
        crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();

        let before = search_hits(&config, "exact", "mutabletoken");
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].title, "[尚未核验] 状态会变");
        let before_ref = serde_json::to_value(&before[0].reference).unwrap();
        let read_req = crate::recall::read::ReadRequest::parse(
            &serde_json::json!({"ref": before_ref.clone()}),
        )
        .unwrap();
        let read = crate::recall::read::memory_read(&config, &read_req);
        assert!(read.ok, "{:?}", read.code);
        let raw = read.text.as_deref().unwrap_or_default();
        assert!(raw.contains("mutabletoken 原始正文保留"));
        assert!(!raw.contains("[尚未核验]"));

        // Status changes on disk before the index is rebuilt.
        let updated = format!(
            "---\nsummary: 状态会变\nstatus: superseded\nverified_at: {valid}\nreview_after: {due}\n---\n{body}"
        );
        crate::test_support::write_file(&note, &updated).unwrap();
        for mode in ["legacy", "exact", "auto", "hybrid"] {
            let hits = search_hits(&config, mode, "mutabletoken");
            assert_eq!(hits.len(), 1, "{mode}");
            assert_eq!(
                hits[0].title,
                if mode == "legacy" {
                    "[已替代][需复核] 状态会变"
                } else {
                    "[索引已过期][已替代][需复核] 状态会变"
                },
                "{mode}"
            );
            if matches!(mode, "exact" | "auto" | "hybrid") {
                assert_eq!(
                    serde_json::to_value(&hits[0].reference).unwrap(),
                    before_ref,
                    "{mode} ref unchanged by presentation"
                );
            }
            assert!(
                search_hits(&config, mode, "已替代").is_empty(),
                "{mode} prompt text leaked into retrieval"
            );
        }
        // Even if the summary and body change together, an old result can
        // only be used to locate its indexed version, never as new evidence.
        let revised = updated
            .replace("状态会变", "新结论")
            .replace("原始正文保留", "新的正文已改变");
        crate::test_support::write_file(&note, &revised).unwrap();
        for mode in ["exact", "auto", "hybrid"] {
            let hits = search_hits(&config, mode, "mutabletoken");
            assert_eq!(
                hits[0].title, "[索引已过期][已替代][需复核] 状态会变",
                "{mode}"
            );
            assert!(hits[0].snippet.contains("原始正文保留"));
            assert_eq!(
                serde_json::to_value(&hits[0].reference).unwrap(),
                before_ref
            );
            let read = crate::recall::read::memory_read(&config, &read_req);
            assert_eq!(read.code, Some(codes::REF_STALE));
            assert!(read.text.is_none());
            assert!(search_hits(&config, mode, "索引已过期").is_empty());
        }
        crate::test_support::write_file(&note, &updated).unwrap();
        // The cached index row itself still has the plain title; only the
        // result presentation changed. Rebuilding picks up the new file stamp.
        crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();
        let after = search_hits(&config, "exact", "mutabletoken");
        assert_eq!(after[0].title, "[已替代][需复核] 状态会变");
        let after_ref = serde_json::to_value(&after[0].reference).unwrap();
        let read_req =
            crate::recall::read::ReadRequest::parse(&serde_json::json!({"ref": after_ref}))
                .unwrap();
        let read = crate::recall::read::memory_read(&config, &read_req);
        assert!(read.ok, "{:?}", read.code);
        let raw = read.text.as_deref().unwrap_or_default();
        assert!(raw.contains("mutabletoken 原始正文保留"));
        assert!(!raw.contains("[已替代]"));
        assert!(!raw.contains("[需复核]"));

        // Reverting to an active, in-date, verified note removes the prefixes.
        crate::test_support::write_file(
            &note,
            format!(
                "---\nsummary: 状态会变\nstatus: active\nverified_at: {valid}\nreview_after: {future}\n---\n{body}"
            ),
        )
        .unwrap();
        for mode in ["legacy", "exact", "auto", "hybrid"] {
            let hits = search_hits(&config, mode, "mutabletoken");
            assert_eq!(
                hits[0].title,
                if mode == "legacy" {
                    "状态会变"
                } else {
                    "[索引已过期] 状态会变"
                },
                "{mode}"
            );
        }
    }

    #[test]
    fn snapshot_scan_uses_only_copy_for_graph_reuse_and_body_but_original_identity() {
        use crate::test_support::{create_dir_all, write_file};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = test_source(root);
        let note = "2026-11-01_a.md";
        let neighbour = "2026-11-02_b.md";
        let original =
            "---\nsummary: 旧摘要\nstatus: active\nlinks: [2026-11-02_b]\n---\ncopytoken old\n";
        create_dir_all(root.join(".recall")).unwrap();
        write_file(root.join(note), original).unwrap();
        write_file(
            root.join(neighbour),
            "---\nsummary: 旧关联\nstatus: deprecated\n---\ncopytoken second\n",
        )
        .unwrap();
        write_file(
            root.join(".recall/state.json"),
            r#"{"files":{"2026-11-01_a.md":{"days":3}}}"#,
        )
        .unwrap();
        let snapshot = crate::recall::snapshot::StrictSnapshot::create(root).unwrap();
        write_file(
            root.join(note),
            "---\nsummary: 新摘要\nstatus: superseded\n---\ncopytoken new\n",
        )
        .unwrap();
        write_file(root.join(neighbour), "# 新关联\ncopytoken second\n").unwrap();
        write_file(
            root.join(".recall/state.json"),
            r#"{"files":{"2026-11-02_b.md":{"days":8}}}"#,
        )
        .unwrap();
        let hits = search(&DeviceRequest {
            source: &source,
            terms: &tokenize("copytoken"),
            budget: &Budget::default(),
            snippet_bytes: 100,
            read_root: snapshot.path(),
            observe_root: false,
        })
        .hits;
        assert_eq!(hits.len(), 2);
        let first = &hits[0];
        assert_eq!(first.title, "旧摘要");
        assert!(first.snippet.contains("copytoken old"));
        assert_eq!(
            first.hit.fingerprint.file_sha256,
            Some(sha256_hex(original.as_bytes()))
        );
        assert_eq!(first.hit.root_sha256, root_sha256(&source.root));
        assert_eq!(first.related[0].title, "[已弃用] 旧关联");
        assert_eq!(
            first.related[0].reference.root_sha256,
            first.hit.root_sha256
        );
    }

    #[test]
    fn indexed_page_prioritizes_visible_hits_without_reranking_or_refreshing_strict_hits() {
        use crate::recall::search::{memory_search_with, SearchOptions, SearchRequest};
        use crate::test_support::{create_dir_all, write_file};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        create_dir_all(&root).unwrap();
        let cfg = write_test_config(dir.path(), &root, &dir.path().join("cache"));
        let config = crate::recall::config::load_config(&cfg).unwrap();
        let count = ENRICH_MAX_HITS + 5;
        let write_all = |status: &str| {
            for i in 0..count {
                write_file(
                    root.join(format!("2026-01-01_{i:02}.md")),
                    format!(
                        "---\nsummary: 标题{i:02}\nstatus: {status}\n---\npagequery {}\n",
                        "z".repeat(5000)
                    ),
                )
                .unwrap();
            }
        };
        write_all("active");
        crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();
        let before = search_hits(&config, "exact", "pagequery");
        assert_eq!(before.len(), count);
        write_all("superseded");
        let after = search_hits(&config, "exact", "pagequery");
        assert_eq!(after.len(), count);
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(new.title, format!("[索引已过期][已替代] {}", old.title));
            assert_eq!(
                (new.hit_id.as_str(), new.score),
                (old.hit_id.as_str(), old.score)
            );
        }
        for mode in ["exact", "auto", "hybrid"] {
            let mut req = SearchRequest::parse(&serde_json::json!({
                "query":"pagequery", "mode":mode, "limit":1, "budget":{"max_bytes_per_source":8192}
            }))
            .unwrap();
            let mut opts = SearchOptions {
                strict_snapshot: true,
                ..SearchOptions::default()
            };
            let strict = memory_search_with(&config, &req, &opts);
            assert!(strict.results[0].title.starts_with("[状态未知] 标题"));
            assert!(strict.results[0].related.is_empty());
            opts.strict_snapshot = false;
            let normal = memory_search_with(&config, &req, &opts);
            assert_eq!(normal.results[0].hit_id, strict.results[0].hit_id);
            assert!(normal.results[0].title.starts_with("[索引已过期][已替代]"));
            assert_eq!(
                normal.source_status[0].detail.as_ref().unwrap()["related_limited"],
                true
            );
            if mode == "exact" {
                req.offset = count - 1;
                let last = memory_search_with(&config, &req, &opts);
                assert_eq!(last.results[0].hit_id, after[count - 1].hit_id);
                assert_eq!(last.results[0].title, after[count - 1].title);
            }
        }
    }

    #[test]
    fn oversized_invalid_and_expired_reads_fail_closed() {
        use crate::test_support::{create_dir_all, write_file};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        create_dir_all(&root).unwrap();
        let name = "2026-01-01_a.md";
        let note = root.join(name);
        write_file(&note, "# 摘要\nbudgettoken\n").unwrap();
        let cfg = write_test_config(dir.path(), &root, &dir.path().join("cache"));
        let config = crate::recall::config::load_config(&cfg).unwrap();
        crate::recall::fulltext::build::index_all(&config, Some("device"), false).unwrap();
        let budget = Budget {
            max_bytes_per_source: ENRICH_MAX_BYTES,
            ..Budget::default()
        };
        let mut reader = NoteReader::new(&budget, Instant::now());
        assert!(reader.read(&root, "../not-a-note").is_err());
        let mut expired = NoteReader::new(
            &Budget {
                max_elapsed_ms_per_source: 0,
                ..budget
            },
            Instant::now(),
        );
        assert_eq!(expired.read(&root, name), Err(Some(StopReason::Time)));
        write_file(&note, vec![b'x'; ENRICH_MAX_BYTES as usize + 1]).unwrap();
        assert_eq!(reader.read(&root, name), Err(Some(StopReason::Bytes)));
        assert_eq!(reader.remaining, ENRICH_MAX_BYTES);
        let scan = search(&DeviceRequest {
            source: &test_source(&root),
            terms: &tokenize("budgettoken"),
            budget: &budget,
            snippet_bytes: 100,
            read_root: &root,
            observe_root: false,
        });
        assert_eq!(scan.code, Some(codes::BUDGET_BYTES));
        assert!(scan.hits.is_empty());
        assert_eq!(
            search_hits(&config, "exact", "budgettoken")[0].title,
            "[状态未知] 摘要"
        );
        write_file(&note, [0xff, 0xff]).unwrap();
        let (docs, limited) = load_notes_at(
            &root,
            device_meta::today(),
            &mut reader,
            &[name, name],
            true,
        );
        assert!(docs.is_empty() && limited);
        assert_eq!(
            reader.remaining,
            ENRICH_MAX_BYTES - 2,
            "charged once despite invalid UTF-8"
        );
        assert_eq!(
            search_hits(&config, "exact", "budgettoken")[0].title,
            "[状态未知] 摘要"
        );
        assert!(search_hits(&config, "exact", "状态未知").is_empty());
        assert!(reader.read(&root, "2026-01-01_missing.md").is_err());
    }

    #[test]
    fn corpus_cap_still_refreshes_a_hit_outside_the_loaded_docs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        crate::test_support::create_dir_all(&root).unwrap();
        let total = ENRICH_MAX_FILES + 1;
        let mut names = Vec::with_capacity(total);
        let base = chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        for index in 0..total {
            let name = format!(
                "{}_{:04}_many.md",
                (base + chrono::Duration::days(index as i64)).format("%Y-%m-%d"),
                index
            );
            crate::test_support::write_file(
                root.join(&name),
                format!(
                    "---\nsummary: 批量{index:04}\nstatus: active\nverified_at: null\n---\nbulk body {index:04}\n"
                ),
            )
            .unwrap();
            names.push(name);
        }
        let source = test_source(&root);
        let today = device_meta::today();
        let (docs, limited) = load_notes_at(
            &root,
            today,
            &mut NoteReader::new(&Budget::default(), Instant::now()),
            &[],
            true,
        );
        assert!(limited);
        assert_eq!(docs.len(), ENRICH_MAX_FILES);
        let loaded: std::collections::HashSet<String> =
            docs.iter().map(|doc| doc.name.clone()).collect();
        let target_index = names
            .iter()
            .position(|name| !loaded.contains(name))
            .expect("one note lies beyond the enrichment file cap");
        let target = names[target_index].clone();
        let target_summary = format!("批量{target_index:04}");
        // Unique ASCII token only in the target body.
        let token = format!("captarget{target_index:04}word");
        crate::test_support::write_file(
            root.join(&target),
            format!(
                "---\nsummary: {target_summary}\nstatus: superseded\nverified_at: null\nreview_after: 2020-01-01\n---\n{token} body\n"
            ),
        )
        .unwrap();

        let terms = vec![token];
        let budget = Budget::default();
        let mut outcome = search(&DeviceRequest {
            source: &source,
            terms: &terms,
            budget: &budget,
            snippet_bytes: 200,
            read_root: &root,
            observe_root: false,
        });
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].hit.rel_path, target);
        let hit = &mut outcome.hits[0];
        hit.title = "旧缓存标题".to_string();
        hit.scan_meta = None;
        hit.hit.fingerprint.range_sha256 = hit.hit.fingerprint.file_sha256.take().unwrap();
        outcome.detail = None;
        enrich(&source, &mut outcome);
        assert_eq!(
            outcome.hits[0].title,
            format!("[已替代][需复核][尚未核验] {target_summary}")
        );
        assert_eq!(
            outcome
                .detail
                .as_ref()
                .and_then(|detail| detail.get("related_limited")),
            Some(&Value::Bool(true))
        );
    }
}
