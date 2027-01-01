//! Live-source full-text index (L2) and exact retrieval (L3).
//!
//! The index is a **deletable local cache**: one SQLite file per source at
//! `<cache_root>/live/<source_id>/fts.sqlite`. It is derived only from that
//! source's own data, carries no evidence identity (`hit_id` and `ref` still
//! point at the original source), and is rebuilt from scratch when deleted.
//!
//! Index root is never discovered. `cache_root` is an explicit configuration
//! key; `agent-memory index` refuses to run without it, and
//! `memory_search`/`memory_read` only ever open an existing file read-only.
//!
//! Layout (`schema_version = 6`):
//!
//! ```text
//! meta(key, value)                     schema/source identity + watermark
//! doc_keys(doc_key, rowid, …, ts)      incremental delete index + narrow `ts`
//! sessions(session_id, title, kind)    one row per source session
//! session_titles(...)                  FTS5 label index, one row per session
//! archive_sessions(session_id)         sessions currently backed by archive rows
//! units(...)                           FTS5 trigram table, one row per unit
//! conversation_units(rowid, doc_key, …, title) the user/assistant text subset
//! ```
//!
//! `units` is an FTS5 table: every row is one record, so reading any column of a
//! row reads its text as well. The narrow tables therefore carry the few columns
//! a *refresh* needs — `doc_keys.ts` (with an index) for the newest unit time,
//! `conversation_units.title` for the vector metadata — so a steady-state round
//! never scans the FTS5 body (see `migrate_narrow_columns`).
//!
//! One *unit* is one searchable projection: a user/assistant text block, one
//! tool input (`name` + arguments) or one tool output. `text`, `tool_input`
//! and `tool_output` are the three indexed body channels; every row fills
//! exactly one of them and names it in `kind`.
//!
//! `session_titles` is a second FTS5 table holding one row per session: the
//! label. A query reaches a session by its title through that table alone —
//! never through the unit row — so a label can neither pollute a body snippet
//! nor change a body's bm25 score. See [`TITLE_TABLE`] for why the label is not
//! a column of `units`.

pub mod build;
pub mod coverage;
pub mod digest;
pub mod fallback;
pub mod freshness;
pub mod hybrid;
pub(crate) mod live_opencode;
pub mod query;
pub mod redact;
pub(crate) mod row;
pub mod stamp;
pub mod vectors;
pub use crate::recall::contract::{ORIGIN_ARCHIVE, ORIGIN_LIVE};

use crate::recall::config::{RecallConfig, SourceConfig, SourceKind};
use crate::recall::contract::{status, RecallError};
use crate::recall::hash::{root_sha256, sha256_hex};
use crate::recall::refs::Locator;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Version of the index layout. A different value is a stale index, never a
/// silent re-interpretation. Version 2 added the `conversation_units` ownership
/// table that the hybrid semantic branch scans. Version 3 (stage-2 S5) added
/// the `origin` column (`live` / `archive`) to `units` and `doc_keys` plus the
/// `archive_sessions` registry, so an index can hold archive-fallback units
/// that are replaced wholesale when the session reappears in the live source.
/// Version 4 indexes the session label: `session_titles` is a second FTS5
/// table, one row per session, next to the `title UNINDEXED` display copy in
/// `units`. FTS5 tables cannot gain a column in place, so an index built by
/// version 3 is dropped and rebuilt like any other layout change. Version 5
/// masks credentials at index time ([`redact`]); the layout is unchanged but
/// every pre-5 index may hold plaintext copied from a source, so it is staged
/// out and rebuilt rather than reused. Version 6 pins the bundled SQLite
/// 3.54.1 FTS5 integrity floor (`>= 3.53.2`) and adds the additive
/// narrow-table covering/lookup indexes ([`ensure_narrow_indexes`]); the table
/// layout is unchanged, but a pre-6 file is rebuilt so the planner always sees
/// the same index set.
pub const INDEX_SCHEMA_VERSION: u32 = 6;

/// Version of the **archive fallback rules** that add evidence-backed units for
/// sessions missing from the live source. A different value means archive rows
/// in an existing index were built by other rules: the index is rebuilt.
pub const FALLBACK_RULE_VERSION: &str = "fallback-2";

/// Version of the **projection rules** that turn source records into index
/// units, independent of the storage layout. Bump it whenever a projection fix
/// changes which text an existing index would contain, so an index built by the
/// old rules is rebuilt instead of staying silently incomplete.
///
/// The version is per **source kind**: a fix that only changes one source's
/// projection must not invalidate the others (re-indexing a 260 k-row OpenCode
/// source to fix a Claude Code channel is pure cost). [`projector_version`] is
/// the single lookup; `PROJECTOR_VERSION` is the generation shared by every
/// source whose rules still match `projector-2`.
///
/// `projector-2` covers the OpenCode V2 tool-part projection (`name` +
/// `state.content`, commit 543dbcf) and the contextual conversation embedding
/// input (title + preceding user turn, `ctx-v2`).
pub const PROJECTOR_VERSION: &str = "projector-2";

/// Codex: the session label now comes from `session_index.jsonl` / the state
/// database instead of being the session id.
pub const CODEX_PROJECTOR_VERSION: &str = "projector-3-codex-titles";

/// Claude Code: mid-turn prompts (`queued_command` attachments) are user text.
/// A Claude Code index built by `projector-2` is missing those units. The
/// `ai-title` record is the session label, not a body line.
pub const CLAUDE_PROJECTOR_VERSION: &str = "projector-4-claude-titles";

/// WorkBuddy: the first projection generation (messages, reasoning, tool
/// input and tool output). The AI session title is now the unit label.
pub const WORKBUDDY_PROJECTOR_VERSION: &str = "projector-2-workbuddy-titles";

/// OpenCode V2: old live indexes did not include assistant side-table text.
pub const OPENCODE_PROJECTOR_VERSION: &str = "projector-4-opencode-parts";

/// Device notes: the indexed projection now carries the frontmatter summary as
/// the row title and indexes tags. A device index built by `projector-2` has
/// the filename title and no tag channel, so it is rebuilt on the next round.
pub const DEVICE_PROJECTOR_VERSION: &str = "projector-3-device-frontmatter";

/// Embedding-input generation stored in the vector-cache header.
///
/// It is deliberately **not** the per-source projection version: the cache is
/// validated row by row against the embedding-input hash (title + preceding
/// user turn + body), so a projection fix that only adds units reuses every
/// unchanged row instead of forcing a whole-source re-embed. Only a change to
/// the embedding **input** rules bumps this value. The stored string stays
/// `projector-2` so caches written before the split remain valid.
pub const EMBEDDING_PROJECTOR_VERSION: &str = "projector-2";

/// Projection-rule generation of one source kind. An index whose stored
/// `projector_version` differs is stale for that source only.
pub fn projector_version(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::ClaudeCode => CLAUDE_PROJECTOR_VERSION,
        SourceKind::Workbuddy => WORKBUDDY_PROJECTOR_VERSION,
        SourceKind::Opencode => OPENCODE_PROJECTOR_VERSION,
        SourceKind::Codex => CODEX_PROJECTOR_VERSION,
        SourceKind::Device => DEVICE_PROJECTOR_VERSION,
        _ => PROJECTOR_VERSION,
    }
}

/// `<cache_root>/live/`
pub const LIVE_DIR: &str = "live";
pub const INDEX_FILENAME: &str = "fts.sqlite";
/// Conversation vector cache beside the index: `<…>/vectors.bin`.
pub const VECTORS_FILENAME: &str = "vectors.bin";
/// Sidecar digest binding `vectors.bin` to the exact indexed input generation
/// and payload SHA-256 (`W1-F5`).
pub const VECTORS_STAMP_FILENAME: &str = "vectors.stamp.json";

/// Tool output is indexed up to this many characters; the rest is dropped and
/// the row is flagged `truncated`.
pub const TOOL_OUTPUT_MAX_CHARS: usize = 20_000;

/// Trigram tokenizer minimum. Terms shorter than this cannot use `MATCH`.
pub const TRIGRAM_MIN_CHARS: usize = 3;

/// Candidate window for one source query. Short-term verification and
/// `group_by_session` run on this window; it bounds query latency instead of
/// scanning an unbounded match set.
pub const CANDIDATE_WINDOW: usize = 4_000;
pub const CANDIDATE_WINDOW_MAX: usize = 20_000;

// ---------------------------------------------------------------------------
// Searchable columns
// ---------------------------------------------------------------------------

/// The three body channels, in the order the `MATCH` column filter names them.
pub const BODY_CHANNELS: [&str; 3] = ["text", "tool_input", "tool_output"];

/// The session-label index. One row per session, so a label repeats nowhere.
///
/// It is a **separate FTS5 table** and not a column of `units` on purpose:
/// FTS5 `bm25()` normalizes a match by the row's total token count across every
/// column, so a label stored in the unit row would dilute that unit's body
/// score by the label's length — measured on a two-row fixture, adding the
/// label flipped the body ranking (`…e-06` vs `…e-07`) even with the label
/// column weighted `0.0`. Keeping labels out of `units` leaves body scoring
/// byte-identical to the pre-label index and makes "a body match outranks a
/// label match" structural instead of numeric.
pub const TITLE_TABLE: &str = "session_titles";

/// The `bm25()` call of the label table: `title_text` is its only searchable
/// column; `session_id` / `title` are `UNINDEXED` metadata.
pub const TITLE_TABLE_BM25: &str = "bm25(session_titles, 1.0, 0.0, 0.0)";

/// Restrict an FTS5 query to a set of columns: `{a b} : (expr)`.
///
/// The expression is already tokenized/quoted by the caller; the column filter
/// only decides which columns may satisfy it. The body channel names its three
/// columns explicitly so a future column can never silently join the match.
pub fn column_expression(columns: &[&str], expression: &str) -> String {
    format!("{{{}}} : ({expression})", columns.join(" "))
}

/// Label-channel candidates kept per query (one representative per session).
// The label index has one row per session. A query scans every matching row
// (the table is bounded by the source's session count); the result page is cut
// only after both channels are filtered and merged.

// ---------------------------------------------------------------------------
// session_kind rules (named so they can be adjusted in one place)
// ---------------------------------------------------------------------------

/// OpenCode: a session title starting with this prefix is an OCSR worker.
pub const OPENCODE_WORKER_TITLE_PREFIX: &str = "ocsr-";
/// OpenCode: a title containing this marker is a dispatched subagent session.
pub const OPENCODE_WORKER_TITLE_MARKER: &str = "subagent)";
/// Claude Code: transcripts under this directory are subagent transcripts.
pub const CLAUDE_WORKER_DIR: &str = "subagents";
/// Codex: `session_meta.payload.source` values that mark a worker.
pub const CODEX_WORKER_SOURCE_MARKERS: [&str; 2] = ["exec", "subagent"];
/// Codex: `session_meta.payload.source` values that mark an interactive run.
pub const CODEX_INTERACTIVE_SOURCE_MARKERS: [&str; 3] = ["cli", "vscode", "app"];
/// Claude Code: the record flag that marks a sidechain (subagent) record.
pub const CLAUDE_SIDECHAIN_FIELD: &str = "isSidechain";
/// Claude Code: the transcript record field that names the client entry point.
/// Interactive CLI sessions write `cli`; SDK / print-mode runs (`claude -p`,
/// SDK hosts) write an `sdk*` value or `print`/`headless`.
pub const CLAUDE_ENTRYPOINT_FIELD: &str = "entrypoint";
/// Entry-point values that reliably mean "no human at the keyboard".
pub const CLAUDE_HEADLESS_ENTRYPOINTS: [&str; 5] = ["sdk", "print", "headless", "exec", "mcp"];
/// Entry-point values that reliably mean an interactive CLI session.
pub const CLAUDE_INTERACTIVE_ENTRYPOINTS: [&str; 2] = ["cli", "interactive"];

/// DSH: a session directory whose name is a bare UUID belongs to a subagent.
/// Top-level sessions use the `session-…` prefix (minted ids included).
pub const DSH_WORKER_DIR_PREFIX: &str = "session-";

/// OpenCode `session_kind`: a non-empty `parent_id`, an `ocsr-` title or a
/// `subagent)` title marker is a worker; anything else is interactive.
pub fn opencode_session_kind(parent_id: Option<&str>, title: Option<&str>) -> &'static str {
    if parent_id.map(|value| !value.is_empty()).unwrap_or(false) {
        return crate::recall::contract::SESSION_KIND_WORKER;
    }
    if let Some(title) = title {
        if title.starts_with(OPENCODE_WORKER_TITLE_PREFIX)
            || title.contains(OPENCODE_WORKER_TITLE_MARKER)
        {
            return crate::recall::contract::SESSION_KIND_WORKER;
        }
    }
    crate::recall::contract::SESSION_KIND_INTERACTIVE
}

/// Claude Code `session_kind`: a transcript under `<session>/subagents/` or a
/// record with `isSidechain: true` is a worker.
pub fn claude_session_kind(rel_path: &str, is_sidechain: bool) -> &'static str {
    if is_sidechain || rel_path_has_component(rel_path, CLAUDE_WORKER_DIR) {
        return crate::recall::contract::SESSION_KIND_WORKER;
    }
    crate::recall::contract::SESSION_KIND_INTERACTIVE
}

/// WorkBuddy `session_kind`: a transcript under `<session>/subagents/` is a
/// worker; a top-level session transcript is interactive.
pub fn workbuddy_session_kind(rel_path: &str) -> &'static str {
    if crate::recall::providers::workbuddy::is_subagent_path(rel_path) {
        return crate::recall::contract::SESSION_KIND_WORKER;
    }
    crate::recall::contract::SESSION_KIND_INTERACTIVE
}

/// Entry-point classification of one Claude Code transcript, or `None` when
/// the marker is absent or not one of the named values (then the caller keeps
/// the pre-existing rule unchanged instead of guessing).
///
/// Only `memory_recent` consults this: the live index keeps the original
/// sidechain/path rule, so an index built before this marker existed still
/// answers exactly as before.
pub fn claude_entrypoint_kind(entrypoint: Option<&str>) -> Option<&'static str> {
    let value = entrypoint?.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    if CLAUDE_INTERACTIVE_ENTRYPOINTS.contains(&value.as_str()) {
        return Some(crate::recall::contract::SESSION_KIND_INTERACTIVE);
    }
    let headless = CLAUDE_HEADLESS_ENTRYPOINTS
        .iter()
        .any(|marker| value == *marker || value.starts_with(&format!("{marker}-")));
    if headless {
        return Some(crate::recall::contract::SESSION_KIND_WORKER);
    }
    None
}

/// Claude Code `session_kind` with the optional headless entry-point marker:
/// a sidechain/path worker stays a worker; an interactive transcript whose
/// records carry a reliable headless entry point is a worker too.
pub fn claude_session_kind_with_entrypoint(
    rel_path: &str,
    is_sidechain: bool,
    entrypoint: Option<&str>,
) -> &'static str {
    let base = claude_session_kind(rel_path, is_sidechain);
    if base == crate::recall::contract::SESSION_KIND_WORKER {
        return base;
    }
    claude_entrypoint_kind(entrypoint).unwrap_or(base)
}

fn rel_path_has_component(rel_path: &str, component: &str) -> bool {
    rel_path
        .split(['/', '\\'])
        .any(|part| part.eq_ignore_ascii_case(component))
}

/// DSH `session_kind`: a header `origin = "subagent"`, a `parentSession`, or a
/// bare-UUID session directory is a worker; otherwise interactive.
pub fn dsh_session_kind(
    origin: Option<&str>,
    parent_session: Option<&str>,
    dir_name: &str,
) -> &'static str {
    if origin == Some("subagent")
        || parent_session
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        || is_bare_uuid(dir_name)
    {
        return crate::recall::contract::SESSION_KIND_WORKER;
    }
    crate::recall::contract::SESSION_KIND_INTERACTIVE
}

/// A canonical 8-4-4-4-12 hexadecimal UUID (the DSH subagent directory name).
pub fn is_bare_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    if groups.len() != 5 {
        return false;
    }
    let expected = [8usize, 4, 4, 4, 12];
    groups.iter().zip(expected).all(|(group, length)| {
        group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// Codex `session_kind`: derived only from `session_meta.payload.source`.
pub fn codex_session_kind(source: Option<&str>) -> &'static str {
    let Some(source) = source else {
        return crate::recall::contract::SESSION_KIND_UNKNOWN;
    };
    let lowered = source.to_ascii_lowercase();
    if CODEX_WORKER_SOURCE_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return crate::recall::contract::SESSION_KIND_WORKER;
    }
    if CODEX_INTERACTIVE_SOURCE_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return crate::recall::contract::SESSION_KIND_INTERACTIVE;
    }
    crate::recall::contract::SESSION_KIND_UNKNOWN
}

// ---------------------------------------------------------------------------
// One index unit
// ---------------------------------------------------------------------------

/// One searchable projection of one source record.
#[derive(Debug, Clone, Default)]
pub struct Unit {
    pub session_id: String,
    pub session_kind: &'static str,
    pub title: String,
    pub rel_path: String,
    pub locator: Locator,
    /// Milliseconds since the Unix epoch; `0` when the source has no time.
    pub timestamp_ms: i64,
    pub role: &'static str,
    pub kind: &'static str,
    /// Indexed text (the channel body).
    pub text: String,
    /// Length of the readable projection the ref points at. `text_range` is
    /// always `0..range_len` inside that projection.
    pub range_len: u64,
    /// `line_end` of `TextRange::from_span(projection, 0, range_len)`, stored so
    /// a truncated tool output still yields a ref that readback accepts.
    pub range_lines: u64,
    pub range_sha256: String,
    pub row_sha256: Option<String>,
    pub truncated: bool,
    /// Stage-2 S5: `live` (default) or `archive` (built from committed
    /// evidence because the session is gone from the live source).
    pub origin: &'static str,
    /// Message type the unit came from (`user`/`assistant`/`system`/...).
    pub message_type: String,
    /// Part type inside the message (`message_text`/`text`/`tool`/`reasoning`).
    /// Together with `part_ordinal` it is the part identity; empty for
    /// providers that have no parts.
    pub part_type: &'static str,
    /// Part ordinal inside the message; `0` for message-level text, `-1` when
    /// the provider has no part concept.
    pub part_ordinal: i64,
    /// `session_message.seq`; `0` when the schema has no `seq` column.
    pub message_seq: i64,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub call_id: Option<String>,
}

impl Unit {
    /// Content digest of one unit. An incremental update re-reads the rows at
    /// the watermark edge; an unchanged digest lets it skip the delete+insert,
    /// so a repeated build is genuinely a no-op.
    pub fn doc_digest(&self, source_id: &str) -> String {
        self.doc_digest_with(source_id, &self.text, &self.title)
    }

    /// The digest over an explicit (already masked) body and label. The writer
    /// uses this so masking never has to clone the whole unit.
    pub fn doc_digest_with(&self, source_id: &str, text: &str, title: &str) -> String {
        self.doc_digest_with_locator(source_id, text, title, &self.locator.compact_json())
    }

    /// [`Unit::doc_digest_with`] with the locator JSON already rendered. The
    /// writer needs the same locator string for the key, the digest and the
    /// stored row, so one render serves all three.
    pub fn doc_digest_with_locator(
        &self,
        source_id: &str,
        text: &str,
        title: &str,
        locator_json: &str,
    ) -> String {
        // Streamed straight into the hasher: same field order and separators as
        // the former `fields.join("\u{1f}")` composition, byte for byte.
        let mut hasher = Sha256::new();
        let mut feed = |field: &str| {
            hasher.update(field.as_bytes());
            hasher.update(&[0x1f]);
        };
        feed(source_id);
        feed(&self.rel_path);
        feed(locator_json);
        feed(self.kind);
        feed(self.role);
        feed(&self.timestamp_ms.to_string());
        feed(self.session_kind);
        feed(title);
        feed(&self.range_len.to_string());
        feed(&self.range_lines.to_string());
        feed(&self.range_sha256);
        feed(self.row_sha256.as_deref().unwrap_or_default());
        feed(if self.truncated { "1" } else { "0" });
        hasher.update(text.as_bytes());
        crate::recall::hash::hex_lookup(&hasher.finalize())
    }

    /// The message/row id of the locator, whichever field the generation uses
    /// (`session_message_id` for `sqlite-v2`, `message_id` for JSONL).
    pub fn locator_message_id(&self) -> Option<&str> {
        self.locator
            .session_message_id
            .as_deref()
            .or(self.locator.message_id.as_deref())
    }

    /// Stable identity of one index unit. Two builds of the same source produce
    /// the same key, so an update replaces instead of duplicating.
    pub fn doc_key(&self, source_id: &str) -> String {
        self.doc_key_with(source_id, &self.locator.compact_json())
    }

    /// [`Unit::doc_key`] with the locator JSON already rendered.
    pub fn doc_key_with(&self, source_id: &str, locator_json: &str) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            source_id, self.rel_path, locator_json, self.kind
        )
    }
}

// ---------------------------------------------------------------------------
// Index location
// ---------------------------------------------------------------------------

/// The configured cache root, or an explicit error. Never a home default.
pub fn configured_cache_root(config: &RecallConfig) -> Result<PathBuf, RecallError> {
    match config.cache_root.as_deref() {
        Some(value) if !value.trim().is_empty() => Ok(PathBuf::from(value)),
        _ => Err(RecallError::invalid(
            "cache_root",
            "missing_key",
            "cache_root is required to build or query live-source full-text indexes; \
             add an explicit drive-absolute cache_root to the configuration",
        )),
    }
}

/// `<cache_root>/live/<source_id>/fts.sqlite`
pub fn index_path(cache_root: &Path, source_id: &str) -> PathBuf {
    source_dir(cache_root, source_id).join(INDEX_FILENAME)
}

/// `<cache_root>/live/<source_id>/vectors.bin`
pub fn vectors_path(cache_root: &Path, source_id: &str) -> PathBuf {
    source_dir(cache_root, source_id).join(VECTORS_FILENAME)
}

/// `<cache_root>/live/<source_id>/vectors.stamp.json`
pub fn vectors_stamp_path(cache_root: &Path, source_id: &str) -> PathBuf {
    source_dir(cache_root, source_id).join(VECTORS_STAMP_FILENAME)
}

/// `<cache_root>/live/<source_id>/`
pub fn source_dir(cache_root: &Path, source_id: &str) -> PathBuf {
    cache_root
        .join(LIVE_DIR)
        .join(sanitize_source_id(source_id))
}

// ---------------------------------------------------------------------------
// Generation pointer (`V-10`)
// ---------------------------------------------------------------------------
//
// A rebuild can run while a reader still holds the previous database open. On
// Windows a rename over an open file fails, so a rebuild publishes an immutable
// `fts-g<N>.sqlite` and points `current.json` at it. Every reader resolves the
// active file through [`active_index_path`]; the legacy `fts.sqlite` path stays
// the answer whenever no pointer exists, so an index built by an older version
// (or by a fresh, uncontended build) is still found by every existing caller.

/// Single-segment pointer file naming the active index generation.
pub const INDEX_POINTER_FILENAME: &str = "current.json";
const INDEX_POINTER_SCHEMA: u64 = 1;

/// A validated `current.json` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPointer {
    pub generation: u64,
    pub file: String,
}

/// `true` for the legacy file name or a single-segment `fts-g<digits>.sqlite`.
/// The name must not escape the source directory.
pub fn is_valid_index_file_name(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    if name == INDEX_FILENAME {
        return true;
    }
    let Some(rest) = name.strip_prefix("fts-g") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".sqlite") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// `<cache_root>/live/<source_id>/fts-g<generation>.sqlite`
pub fn generation_index_path(cache_root: &Path, source_id: &str, generation: u64) -> PathBuf {
    source_dir(cache_root, source_id).join(format!("fts-g{generation}.sqlite"))
}

/// Why an active-index path could not be resolved (`FIN-F03`).
///
/// The distinction decides recovery: a
/// [`IndexResolveError::PointerCorrupt`] or
/// [`IndexResolveError::MissingTarget`] pointer is repaired by rebuilding
/// (the rebuild stages a fresh generation and republishes the pointer),
/// while an [`IndexResolveError::OwnershipViolation`] — a symlink or
/// Windows reparse point on the cache root, `live`, the source directory,
/// the pointer or the target database — is NEVER repaired by writing: a
/// rebuild staged into an aliased directory would follow the link onto a
/// host file. [`IndexResolveError::Unreadable`] is a probe failure that
/// must fail closed like every other unknown state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexResolveError {
    /// The pointer exists but is not a usable record.
    PointerCorrupt(&'static str),
    /// A cache path component is a symlink/reparse point: fail closed.
    OwnershipViolation(&'static str),
    /// No index file exists behind the pointer (or the legacy layout has
    /// none).
    MissingTarget(&'static str),
    /// The path exists but cannot be probed right now.
    Unreadable(&'static str),
}

impl IndexResolveError {
    /// The `&'static str` reason every existing caller reports.
    pub fn reason(&self) -> &'static str {
        match self {
            IndexResolveError::PointerCorrupt(reason)
            | IndexResolveError::OwnershipViolation(reason)
            | IndexResolveError::MissingTarget(reason)
            | IndexResolveError::Unreadable(reason) => reason,
        }
    }
}

/// Walk `root/<components…>` rejecting a symlink or reparse point on ANY
/// component from `root` down, including the root itself (`FIN-F03` — the
/// leaf-only check missed an aliased `cache_root` or `live`). Containment
/// resolution lives in `crate::cache_store` so `src/recall` never calls
/// `canonicalize` directly.
fn verify_contained_dir(cache_root: &Path, components: &[&str]) -> Result<(), IndexResolveError> {
    use crate::cache_store::CacheContainmentError;
    crate::cache_store::verify_contained_dir(cache_root, components).map_err(|err| match err {
        CacheContainmentError::NotFound => IndexResolveError::MissingTarget("index_dir_missing"),
        CacheContainmentError::OwnershipViolation(reason) => {
            IndexResolveError::OwnershipViolation(reason)
        }
        CacheContainmentError::Unreadable(reason) => IndexResolveError::Unreadable(reason),
    })
}

/// Read and validate the pointer. `Ok(None)` means no pointer exists (legacy
/// `fts.sqlite` layout); `Err` is a present but corrupt/unreadable pointer.
fn current_index_pointer_typed(
    cache_root: &Path,
    source_id: &str,
) -> Result<Option<IndexPointer>, IndexResolveError> {
    let component = sanitize_source_id(source_id);
    verify_contained_dir(cache_root, &[LIVE_DIR, component.as_str()])?;
    let dir = source_dir(cache_root, source_id);
    let path = dir.join(INDEX_POINTER_FILENAME);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_file() {
                return Err(IndexResolveError::OwnershipViolation(
                    "index_pointer_symlink_refused",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IndexResolveError::Unreadable("index_pointer_unreadable")),
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IndexResolveError::Unreadable("index_pointer_unreadable")),
    };
    let corrupt = || IndexResolveError::PointerCorrupt("index_pointer_corrupt");
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| corrupt())?;
    if value.get("schema").and_then(Value::as_u64) != Some(INDEX_POINTER_SCHEMA) {
        return Err(corrupt());
    }
    let (Some(file), Some(generation)) = (
        value.get("file").and_then(Value::as_str),
        value.get("generation").and_then(Value::as_u64),
    ) else {
        return Err(corrupt());
    };
    if !is_valid_index_file_name(file) || generation == 0 {
        return Err(corrupt());
    }
    // Enforce exact consistency between `generation` and `file` so
    // `{"generation":2,"file":"fts-g99.sqlite"}` or leading zeros fail closed.
    let expected_name = if generation == 1 {
        INDEX_FILENAME.to_string()
    } else {
        format!("fts-g{generation}.sqlite")
    };
    if file != expected_name {
        return Err(corrupt());
    }
    Ok(Some(IndexPointer {
        generation,
        file: file.to_string(),
    }))
}

/// Read and validate the pointer. `Ok(None)` means no pointer exists (legacy
/// `fts.sqlite` layout); `Err` is a present but corrupt/unreadable pointer.
pub fn current_index_pointer(
    cache_root: &Path,
    source_id: &str,
) -> Result<Option<IndexPointer>, &'static str> {
    current_index_pointer_typed(cache_root, source_id).map_err(|err| err.reason())
}

/// Resolve the active database. A present but invalid pointer or symlinked
/// target fails closed: the caller reports `Corrupt` and a rebuild repairs it,
/// instead of silently answering from a different file. Ownership faults
/// (symlinks/reparse points anywhere from the cache root down) are typed —
/// [`resolve_active_index_typed`] — so a rebuild can refuse to "repair" them.
pub fn resolve_active_index(cache_root: &Path, source_id: &str) -> Result<PathBuf, &'static str> {
    resolve_active_index_typed(cache_root, source_id).map_err(|err| err.reason())
}

/// [`resolve_active_index`] with typed errors: an
/// [`IndexResolveError::OwnershipViolation`] must never enter the rebuild
/// path (`FIN-F03`), while `PointerCorrupt`/`MissingTarget` are the
/// recoverable faults a staged rebuild repairs.
fn resolve_active_index_typed(
    cache_root: &Path,
    source_id: &str,
) -> Result<PathBuf, IndexResolveError> {
    let dir = source_dir(cache_root, source_id);
    match current_index_pointer_typed(cache_root, source_id)? {
        Some(pointer) => {
            let path = dir.join(&pointer.file);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_file() {
                        return Err(IndexResolveError::OwnershipViolation(
                            "index_symlink_refused",
                        ));
                    }
                    Ok(path)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(
                    IndexResolveError::MissingTarget("index_pointer_missing_target"),
                ),
                Err(_) => Err(IndexResolveError::Unreadable("index_unreadable")),
            }
        }
        None => {
            let path = dir.join(INDEX_FILENAME);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_file() {
                        return Err(IndexResolveError::OwnershipViolation(
                            "index_symlink_refused",
                        ));
                    }
                    Ok(path)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path),
                Err(_) => Err(IndexResolveError::Unreadable("index_unreadable")),
            }
        }
    }
}

/// `Ok(())` when `path` is still a real (never a link/reparse point) regular
/// file resolving strictly inside the canonical `cache_root` (`FIN-F03`).
/// The TOCTOU window between path resolution, `Connection::open` and
/// `PRAGMA mmap_size` closes here: only a file that is still the approved
/// target inside the cache gets memory-mapped.
fn verify_opened_index_target(path: &Path, cache_root: &Path) -> Result<(), IndexState> {
    use crate::cache_store::CacheContainmentError;
    crate::cache_store::verify_contained_file(path, cache_root).map_err(|err| match err {
        CacheContainmentError::NotFound => IndexState::Missing,
        CacheContainmentError::OwnershipViolation(reason)
        | CacheContainmentError::Unreadable(reason) => IndexState::Corrupt(reason),
    })
}

/// The database a reader should open. A corrupt pointer degrades to the legacy
/// path here; [`open_for_query_handle`] validates the pointer separately and
/// fails closed instead.
pub fn active_index_path(cache_root: &Path, source_id: &str) -> PathBuf {
    resolve_active_index(cache_root, source_id)
        .unwrap_or_else(|_| index_path(cache_root, source_id))
}

/// Publish a pointer through the validated cache writer (never a raw write in
/// `src/recall`, which the boundary tripwire forbids).
pub fn write_index_pointer(
    cache_root: &Path,
    source_id: &str,
    generation: u64,
    file: &str,
) -> Result<PathBuf, String> {
    if !is_valid_index_file_name(file) {
        return Err(format!("unsafe index file name: {file}"));
    }
    let payload = serde_json::json!({
        "schema": INDEX_POINTER_SCHEMA,
        "file": file,
        "generation": generation,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
    let component = sanitize_source_id(source_id);
    crate::cache_store::write_atomic(
        cache_root,
        &[LIVE_DIR, component.as_str(), INDEX_POINTER_FILENAME],
        &bytes,
    )
    .map_err(|error| error.to_string())
}

/// Next generation number: one above every file/pointer generation on disk,
/// never below 2 (generation 1 is the legacy `fts.sqlite` it supersedes).
pub fn next_index_generation(cache_root: &Path, source_id: &str) -> u64 {
    let mut highest = current_index_pointer(cache_root, source_id)
        .ok()
        .flatten()
        .map(|pointer| pointer.generation)
        .unwrap_or(0);
    if let Ok(entries) = std::fs::read_dir(source_dir(cache_root, source_id)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(rest) = name.strip_prefix("fts-g") else {
                continue;
            };
            let Some(digits) = rest.strip_suffix(".sqlite") else {
                continue;
            };
            if let Ok(value) = digits.parse::<u64>() {
                if value < u64::MAX {
                    highest = highest.max(value);
                }
            }
        }
    }
    highest.saturating_add(1).max(2)
}

/// Marker file naming a superseded (possibly still-plaintext) index
/// generation that a reader held open when it should have been purged
/// (`FIN-F01`). `current.json` has already moved to the new generation when
/// this is written, so the next build cannot re-derive the debt from
/// `redaction_changed` — the marker is the memory, and only a complete
/// sweep clears it.
pub(crate) const PENDING_REDACTION_PURGE_FILENAME: &str = "pending-redaction-purge.json";
const PENDING_REDACTION_PURGE_SCHEMA: u64 = 1;

/// `<cache_root>/live/<source_id>/pending-redaction-purge.json`
fn pending_redaction_purge_path(cache_root: &Path, source_id: &str) -> PathBuf {
    source_dir(cache_root, source_id).join(PENDING_REDACTION_PURGE_FILENAME)
}

/// `Ok(true)` when a pending redaction purge is recorded, `Ok(false)` when
/// none is. An unreadable marker is treated as pending by the caller (fail
/// closed): the debt is never forgotten because a probe failed.
pub(crate) fn has_pending_redaction_purge(
    cache_root: &Path,
    source_id: &str,
) -> Result<bool, String> {
    let path = pending_redaction_purge_path(cache_root, source_id);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if crate::recall::port::reader::is_link_or_reparse(&meta) || !meta.is_file() {
                Err("pending purge marker is a symlink/reparse point".to_string())
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

/// Persist the pending-purge debt through the validated cache writer. Written
/// BEFORE the new generation is published, so a crash between publish and
/// sweep leaves the marker and the next build finishes the purge.
pub(crate) fn write_pending_redaction_purge(
    cache_root: &Path,
    source_id: &str,
) -> Result<(), String> {
    let component = sanitize_source_id(source_id);
    let payload = json!({
        "schema": PENDING_REDACTION_PURGE_SCHEMA,
        "source_id": source_id,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
    crate::cache_store::write_atomic(
        cache_root,
        &[
            LIVE_DIR,
            component.as_str(),
            PENDING_REDACTION_PURGE_FILENAME,
        ],
        &bytes,
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Remove the marker after a complete sweep succeeded. Any removal failure
/// other than a missing file fails closed: the caller keeps reporting the
/// un-purged plaintext instead of silently forgetting the debt.
pub(crate) fn clear_pending_redaction_purge(
    cache_root: &Path,
    source_id: &str,
) -> Result<(), String> {
    let path = pending_redaction_purge_path(cache_root, source_id);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if crate::recall::port::reader::is_link_or_reparse(&meta) {
            return Err("pending purge marker is a symlink/reparse point".to_string());
        }
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Remove superseded index artifacts (generation files, their WAL/SHM/rollback
/// journal sidecars, and abandoned `*.tmp.<pid>.<seq>` staging files) that no
/// reader holds open. Returns `true` when every superseded artifact was
/// removed, or `false` if at least one remained locked/undeletable — the
/// caller fails closed while a redaction purge is owed (`INV-C7`).
///
/// Fail-closed rules (`FIN-F01`): the source directory must be contained
/// before anything is unlinked, a `read_dir` error other than a missing
/// directory reports `false` (never a silent skip), and an entry that cannot
/// be iterated counts as unswept instead of being flattened away.
pub fn sweep_superseded_generations(cache_root: &Path, source_id: &str, keep: &Path) -> bool {
    sweep_except_recovery(cache_root, source_id, keep, None)
}

fn sweep_except_recovery(
    cache_root: &Path,
    source_id: &str,
    keep: &Path,
    recovery: Option<&Path>,
) -> bool {
    let component = sanitize_source_id(source_id);
    if verify_contained_dir(cache_root, &[LIVE_DIR, component.as_str()]).is_err() {
        return false;
    }
    let keep_name = keep
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let entries = match std::fs::read_dir(source_dir(cache_root, source_id)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    let mut all_removed = true;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                all_removed = false;
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_superseded_index_artifact(&name, &keep_name) {
            continue;
        }
        if recovery == Some(entry.path().as_path()) {
            continue;
        }
        let candidate = entry.path();
        if let Err(error) = std::fs::remove_file(&candidate) {
            if error.kind() != std::io::ErrorKind::NotFound {
                all_removed = false;
            }
        }
    }
    all_removed
}

/// `true` when `name` is a superseded index artifact the sweep may unlink:
/// an `fts.sqlite` / `fts-g<N>.sqlite` generation (or its `-wal` / `-shm` /
/// `-journal` sidecar), or an abandoned `fts*.sqlite.tmp.<pid>.<seq>` staging
/// file (or its sidecars) left by a crashed build — anything except the
/// active generation itself and its own sidecars.
fn is_superseded_index_artifact(name: &str, keep_name: &str) -> bool {
    for suffix in ["-wal", "-shm", "-journal"] {
        if let Some(base) = name.strip_suffix(suffix) {
            return is_superseded_index_artifact(base, keep_name);
        }
    }
    if name == keep_name || keep_name.is_empty() {
        return false;
    }
    if is_valid_index_file_name(name) {
        return true;
    }
    // Quarantined corrupt index artifacts (`fts.sqlite.corrupt-*`,
    // `fts-g<N>.sqlite.corrupt-*`) may also carry pre-redaction plaintext and
    // must be swept on a redaction purge (`FIN-F01`).
    if let Some((base, tail)) = name.split_once(".corrupt-") {
        if !tail.is_empty() && is_valid_index_file_name(base) {
            return true;
        }
    }
    // Abandoned staging file: `<valid index name>.tmp.<pid>.<seq>`. An active
    // staging file cannot exist during a sweep — every caller sweeps only
    // after its own rename completed, so any remaining staging file is
    // another process's crash leftover.
    match name.rfind(".tmp.") {
        Some(position) => {
            let base = &name[..position];
            let tail = &name[position + ".tmp.".len()..];
            let numeric =
                |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
            let mut parts = tail.split('.');
            let (Some(pid), Some(seq), None) = (parts.next(), parts.next(), parts.next()) else {
                return false;
            };
            numeric(pid) && numeric(seq) && is_valid_index_file_name(base)
        }
        None => false,
    }
}

/// Keep the configured `source_id` as the directory name when it is already a
/// safe single path component; otherwise replace unsafe characters and append a
/// short hash so two ids can never collide.
pub fn sanitize_source_id(source_id: &str) -> String {
    let safe = !source_id.is_empty()
        && source_id.len() <= 64
        && source_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        && source_id != "."
        && source_id != "..";
    if safe {
        return source_id.to_string();
    }
    let cleaned: String = source_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    format!("{}-{}", cleaned, &sha256_hex(source_id.as_bytes())[..8])
}

// ---------------------------------------------------------------------------
// Meta
// ---------------------------------------------------------------------------

/// Live index identity of the archive fallback, stored in `meta` when the
/// configuration has an archive source. `rule_version` is a rebuild trigger;
/// the other fields document the state the archive rows were built from and
/// feed `detail.coverage`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FallbackMeta {
    pub rule_version: String,
    /// Manifest-set fingerprint the archived-session inventory was computed
    /// from. A change is applied incrementally (new sessions added, replaced
    /// sessions dropped), never by a rebuild.
    pub inventory_fingerprint: String,
    /// Archive runtime root the fallback evidence came from.
    pub archive_root: String,
    /// Sessions currently backed by archive rows only.
    pub archive_only_sessions: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexMeta {
    pub schema_version: u32,
    pub source_id: String,
    pub source_kind: String,
    pub source_root: String,
    pub root_sha256: String,
    pub rows: u64,
    pub built_at_ms: i64,
    /// Projection-rule generation the rows were built with. A different value
    /// means the stored units are not what the current projector would produce.
    pub projector_version: String,
    /// Newest unit timestamp in the index (`0` when no unit carries a time).
    pub newest_unit_ts: i64,
    /// Rows skipped because one record exceeded the per-record ceiling. Kept in
    /// the index (not only in the build report) so a query can disclose that the
    /// index is not a superset of the lexical scan.
    pub skipped_oversize: u64,
    /// Units in the index with a masked credential field, and the number of
    /// field values masked (summed from `doc_keys`). Never the matched text.
    pub redacted_units: u64,
    pub redacted_fields: u64,
    /// Redaction identity the rows were written with. A change (toggle or
    /// pattern set) makes the stored index reuse-unsafe: it may hold plaintext.
    pub redaction_enabled: bool,
    pub redaction_patterns_sha256: String,
    /// Source-specific cursor (`sqlite-v2`, `jsonl` or `files`).
    pub watermark: Value,
    /// Stage-2 S5: archive-fallback identity. `None` when the source was
    /// indexed without an archive source (every pre-S5 index answers exactly
    /// as before).
    pub fallback: Option<FallbackMeta>,
    /// Per-kind freshness snapshot computed at build finalize. Empty on an
    /// index written before this field or by a non-OpenCode source.
    pub kind_stats: std::collections::BTreeMap<String, freshness::KindStat>,
    /// Set by `index` when a build failed; a successful build clears it by
    /// rewriting meta. Used by the shared four-state gate.
    pub last_build_failed: bool,
}

impl IndexMeta {
    /// Number of live JSONL carriers with at least one malformed complete
    /// record. Previously unobserved data is never reconstructed here.
    pub(super) fn corrupt_sessions(&self) -> u64 {
        self.watermark
            .get("corrupt_sessions")
            .and_then(Value::as_u64)
            .unwrap_or_default()
    }

    pub fn new(source: &SourceConfig, watermark: Value, redactor: &redact::Redactor) -> IndexMeta {
        IndexMeta {
            schema_version: INDEX_SCHEMA_VERSION,
            source_id: source.source_id.clone(),
            source_kind: source.kind.as_str().to_string(),
            source_root: source.root.clone(),
            root_sha256: root_sha256(&source.root),
            rows: 0,
            built_at_ms: now_ms(),
            projector_version: projector_version(source.kind).to_string(),
            newest_unit_ts: 0,
            skipped_oversize: 0,
            redacted_units: 0,
            redacted_fields: 0,
            redaction_enabled: redactor.enabled(),
            redaction_patterns_sha256: redactor.patterns_sha256().to_string(),
            watermark,
            fallback: None,
            kind_stats: std::collections::BTreeMap::new(),
            last_build_failed: false,
        }
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Milliseconds since the epoch as an RFC3339 UTC string; `None` for "unknown".
/// The same rendering `since`/`until` accept, so a caller can feed it back.
pub fn rfc3339(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|stamp| stamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn meta_key_rows(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut statement = conn.prepare("SELECT key, value FROM meta")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.collect()
}

/// v2 watermark fields per watermark variant, keyed by the watermark's
/// top-level `kind`. The frozen shape of `INDEX_SCHEMA_VERSION` 5 and below
/// is variant-specific: the JSONL/DSH file stamps already carried
/// `file_identity` at schema 5 while the generic `files` stamp did not, the
/// SQLite stamp already carried `identity`, and the SQLite watermark's
/// `db_header`/`shm_header` are schema-6 additions — so a stale-schema store
/// strips exactly the v2 additions of the variant being written, **at the
/// fields' actual structural locations** (`W1-F34`): the keys of a `files`
/// map are file paths and a path may legitimately equal a v2 key name, so
/// the strip never deletes map entries. Every current write path builds
/// schema 6 (`IndexMeta::new`); the strip is the mechanism that keeps a
/// future in-place stale-schema write from leaking v2 keys into the frozen
/// shape. Reads stay compatible in the other direction via `serde(default)`
/// on the v2 fields.
fn strip_watermark_v2_keys(value: &mut Value) {
    if let Some(root) = value.as_object_mut() {
        root.remove(fallback::MANIFEST_PROOF);
    }
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string);
    match kind.as_deref() {
        Some("files") => {
            strip_stamp_map(value, "files", &["file_identity", "change_time_ns"]);
        }
        Some("jsonl") | Some("dsh") => {
            strip_stamp_map(value, "files", &["change_time_ns", "full_sha256"]);
        }
        Some("sqlite-v2") => {
            // The SQLite watermark's header digests serialize at the ROOT of
            // the watermark object (`SqliteWatermark::db_header`/`shm_header`
            // are root fields, not stamp fields — `W1-F37` audit round 4);
            // the stamps only carry `change_time_ns` as their v2 addition.
            value.as_object_mut().map(|root| {
                for key in ["db_header", "shm_header"] {
                    root.remove(key);
                }
            });
            for stamp_field in ["db_stamp", "wal_stamp"] {
                strip_stamp_object(value, stamp_field, &["change_time_ns"]);
            }
        }
        // Unknown variant: strip every v2 key defensively, wherever it sits.
        _ => {
            strip_keys_recursive(
                value,
                &[
                    "file_identity",
                    "change_time_ns",
                    "full_sha256",
                    "db_header",
                    "shm_header",
                ],
            );
        }
    }
}

/// Strip `keys` from every stamp object under the map field `map_field`.
/// The map's keys are file paths and are never touched: a relative path that
/// happens to equal a v2 key name survives with its stamp (`W1-F34`).
fn strip_stamp_map(value: &mut Value, map_field: &str, keys: &[&str]) {
    let Some(entries) = value.get_mut(map_field).and_then(Value::as_object_mut) else {
        return;
    };
    for (_path, stamp) in entries.iter_mut() {
        if let Some(stamp_obj) = stamp.as_object_mut() {
            for key in keys {
                stamp_obj.remove(*key);
            }
        }
    }
}

/// Strip `keys` from one named stamp object (present or absent).
fn strip_stamp_object(value: &mut Value, field: &str, keys: &[&str]) {
    if let Some(stamp) = value.get_mut(field).and_then(Value::as_object_mut) {
        for key in keys {
            stamp.remove(*key);
        }
    }
}

/// Defensive full-tree key removal, used only for unknown watermark kinds.
fn strip_keys_recursive(value: &mut Value, keys: &[&str]) {
    match value {
        Value::Object(map) => {
            for key in keys {
                map.remove(*key);
            }
            for child in map.values_mut() {
                strip_keys_recursive(child, keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_keys_recursive(item, keys);
            }
        }
        _ => {}
    }
}

impl IndexMeta {
    pub fn load(conn: &Connection) -> rusqlite::Result<Option<IndexMeta>> {
        let entries = meta_key_rows(conn)?;
        let get = |key: &str| {
            entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        let Some(version) = get("schema_version") else {
            return Ok(None);
        };
        let Ok(schema_version) = version.parse::<u32>() else {
            return Ok(None);
        };
        let watermark = get("watermark")
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        Ok(Some(IndexMeta {
            schema_version,
            source_id: get("source_id").unwrap_or_default(),
            source_kind: get("source_kind").unwrap_or_default(),
            source_root: get("source_root").unwrap_or_default(),
            root_sha256: get("root_sha256").unwrap_or_default(),
            rows: get("rows")
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0),
            built_at_ms: get("built_at_ms")
                .and_then(|raw| raw.parse::<i64>().ok())
                .unwrap_or(0),
            projector_version: get("projector_version").unwrap_or_default(),
            newest_unit_ts: get("newest_unit_ts")
                .and_then(|raw| raw.parse::<i64>().ok())
                .unwrap_or(0),
            skipped_oversize: get("skipped_oversize")
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0),
            redacted_units: get("redacted_units")
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0),
            redacted_fields: get("redacted_fields")
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0),
            redaction_enabled: get("redaction_enabled").as_deref() != Some("0"),
            redaction_patterns_sha256: get("redaction_patterns_sha256").unwrap_or_default(),
            watermark,
            fallback: get("fallback").and_then(|raw| serde_json::from_str(&raw).ok()),
            kind_stats: get("kind_stats")
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default(),
            last_build_failed: get("last_build_failed").as_deref() == Some("1"),
        }))
    }

    fn store_for_source(
        &mut self,
        source: &SourceConfig,
        conn: &Connection,
    ) -> rusqlite::Result<()> {
        if let Some(digest) = selection_digest(source) {
            self.watermark["selection_sha256"] = Value::String(digest);
        }
        self.store(conn)
    }

    pub fn store(&self, conn: &Connection) -> rusqlite::Result<()> {
        conn.execute("DELETE FROM meta", [])?;
        // `W1-F28`: the frozen watermark shape belongs to schema 5 and below;
        // strip the v2 keys when this meta would be stored under a stale
        // schema version (see `strip_watermark_v2_keys`).
        let mut watermark = self.watermark.clone();
        if self.schema_version < INDEX_SCHEMA_VERSION {
            strip_watermark_v2_keys(&mut watermark);
        }
        let mut entries = vec![
            ("schema_version", self.schema_version.to_string()),
            ("source_id", self.source_id.clone()),
            ("source_kind", self.source_kind.clone()),
            ("source_root", self.source_root.clone()),
            ("root_sha256", self.root_sha256.clone()),
            ("rows", self.rows.to_string()),
            ("built_at_ms", self.built_at_ms.to_string()),
            ("projector_version", self.projector_version.clone()),
            ("newest_unit_ts", self.newest_unit_ts.to_string()),
            ("skipped_oversize", self.skipped_oversize.to_string()),
            ("redacted_units", self.redacted_units.to_string()),
            ("redacted_fields", self.redacted_fields.to_string()),
            (
                "redaction_enabled",
                if self.redaction_enabled { "1" } else { "0" }.to_string(),
            ),
            (
                "redaction_patterns_sha256",
                self.redaction_patterns_sha256.clone(),
            ),
            (
                "watermark",
                serde_json::to_string(&watermark).unwrap_or_else(|_| "null".into()),
            ),
        ];
        if let Some(fallback) = &self.fallback {
            entries.push((
                "fallback",
                serde_json::to_string(fallback).unwrap_or_else(|_| "null".into()),
            ));
        }
        if !self.kind_stats.is_empty() {
            entries.push((
                "kind_stats",
                serde_json::to_string(&self.kind_stats).unwrap_or_else(|_| "{}".into()),
            ));
        }
        if self.last_build_failed {
            entries.push(("last_build_failed", "1".to_string()));
        }
        let mut statement = conn.prepare("INSERT INTO meta(key, value) VALUES (?1, ?2)")?;
        for (key, value) in entries {
            statement.execute(rusqlite::params![key, value])?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS doc_keys (
    doc_key TEXT PRIMARY KEY,
    rowid INTEGER NOT NULL,
    session_id TEXT,
    message_id TEXT,
    rel_path TEXT,
    digest TEXT,
    origin TEXT NOT NULL DEFAULT 'live',
    ts INTEGER NOT NULL DEFAULT 0,
    kind TEXT NOT NULL DEFAULT '',
    message_type TEXT NOT NULL DEFAULT '',
    part_type TEXT NOT NULL DEFAULT '',
    part_ordinal INTEGER NOT NULL DEFAULT -1,
    message_seq INTEGER NOT NULL DEFAULT 0,
    agent TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    tool_name TEXT NOT NULL DEFAULT '',
    call_id TEXT NOT NULL DEFAULT '',
    index_sha256 TEXT NOT NULL DEFAULT '',
    redacted_fields INTEGER NOT NULL DEFAULT 0,
    truncated INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS doc_keys_message ON doc_keys(session_id, message_id);
CREATE INDEX IF NOT EXISTS doc_keys_rel_path ON doc_keys(rel_path);
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    title TEXT,
    session_kind TEXT
);
CREATE TABLE IF NOT EXISTS archive_sessions (
    session_id TEXT PRIMARY KEY,
    rule_version TEXT,
    projected_units INTEGER,
    carrier_fingerprint TEXT,
    unretrievable_reason TEXT
);
CREATE TABLE IF NOT EXISTS conversation_units (
    rowid INTEGER PRIMARY KEY,
    doc_key TEXT NOT NULL,
    text_sha256 TEXT NOT NULL,
    session_id TEXT NOT NULL,
    message_id TEXT,
    ts INTEGER NOT NULL,
    role TEXT NOT NULL,
    session_kind TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS conversation_units_session
    ON conversation_units(session_id, ts);
CREATE INDEX IF NOT EXISTS conversation_units_doc_key
    ON conversation_units(doc_key);
CREATE VIRTUAL TABLE IF NOT EXISTS units USING fts5(
    text,
    tool_input,
    tool_output,
    source_id UNINDEXED,
    session_id UNINDEXED,
    message_id UNINDEXED,
    record_index UNINDEXED,
    pointer UNINDEXED,
    locator UNINDEXED,
    rel_path UNINDEXED,
    ts UNINDEXED,
    role UNINDEXED,
    kind UNINDEXED,
    session_kind UNINDEXED,
    title UNINDEXED,
    range_len UNINDEXED,
    range_lines UNINDEXED,
    range_sha256 UNINDEXED,
    row_sha256 UNINDEXED,
    origin UNINDEXED,
    tokenize = 'trigram'
);
-- One row per session: the label index. Kept out of `units` so a label can
-- never dilute a body's bm25 through FTS5's row-level length normalization.
CREATE VIRTUAL TABLE IF NOT EXISTS session_titles USING fts5(
    title_text,
    session_id UNINDEXED,
    title UNINDEXED,
    tokenize = 'trigram'
);
";

pub fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    migrate_archive_sessions(conn)?;
    migrate_narrow_columns(conn)?;
    ensure_narrow_indexes(conn)?;
    repair_narrow_columns(conn)
}

/// `meta` key holding the **fingerprint of the narrow tables** (`rows:max_rowid`
/// of `doc_keys`), written at the end of every build and checked at open.
///
/// It exists to notice a writer that does not know the narrow columns. An older
/// binary of this crate starts `IndexMeta::store` with `DELETE FROM meta` and
/// re-inserts a fixed key list, so this row disappears on its next build while
/// the rows it inserted keep the column defaults (`ts = 0`, `title = ''`). Both
/// the missing row and a shape mismatch mean "someone else wrote this index", and
/// [`repair_narrow_columns`] then fixes exactly the affected rows.
pub const NARROW_FINGERPRINT_KEY: &str = "narrow_fingerprint";

/// Layout generation of the **narrow** bookkeeping columns, stored in the
/// database's `user_version` (not in `meta`, which every build rewrites):
/// `0` = an index written before them, `1` = timestamp/title only, `2` =
/// part identity metadata (`kind`/`part_type`/`part_ordinal`/`message_*`/
/// `agent`/`model`/`tool_name`/`call_id`/`index_sha256`). The version is
/// written in the same transaction as the backfill, so a crash rolls both back
/// and the next open migrates again instead of trusting half-filled columns.
const NARROW_LAYOUT_VERSION: i64 = 4;

/// Widen the two **narrow** tables (`doc_keys`, `conversation_units`) with the
/// columns a refresh needs without reading the FTS5 body, and backfill them once.
///
/// `units` stores every row as one record: reading `ts` or `title` out of it
/// reads the row's text too, so a per-round `COUNT(*)` / `MAX(ts)` / metadata
/// select over it costs the whole index in I/O. The narrow twins answer the same
/// questions from their own pages (the `doc_keys.ts` index makes the newest-time
/// query O(log n)). They are not a second index of the corpus: they are the
/// columns of the existing bookkeeping tables.
///
/// A file written before this layout is widened and backfilled exactly once, with
/// one sequential scan of `units` — the only FTS5 scan the migration is allowed
/// to do — plus one pass of each narrow table; the read volume is therefore
/// proportional to the file, never to its rows times its size. Every later round
/// maintains the columns through `Writer`.
fn migrate_narrow_columns(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= NARROW_LAYOUT_VERSION {
        return Ok(());
    }
    let _phase = crate::cost::phase("index_migration");
    let reads_before = pages_read(conn);
    let tx = conn.unchecked_transaction()?;
    if version < 1 {
        let add_ts = !table_columns(&tx, "doc_keys")
            .iter()
            .any(|name| name == "ts");
        let add_title = !table_columns(&tx, "conversation_units")
            .iter()
            .any(|name| name == "title");
        if add_ts {
            add_column(&tx, "doc_keys", "ts INTEGER NOT NULL DEFAULT 0")?;
        }
        if add_title {
            add_column(&tx, "conversation_units", "title TEXT NOT NULL DEFAULT ''")?;
        }
        // Both columns, even when only one was missing: the file is being
        // migrated anyway, and a partial layout says nothing about the column
        // it already had. No relabel detection: a column that did not exist a
        // moment ago is all defaults.
        let outcome = backfill_narrow_columns(&tx, true, true, false)?;
        crate::cost::counter("index.narrow_backfill_rows", outcome.rows);
    }
    // v1 -> v2: part identity metadata. The columns are added to every older
    // file; `kind`/`part_ordinal`/`part_type` are derived from the existing
    // `doc_key`/`locator`, never from `units` (no FTS5 scan here).
    for declaration in PART_METADATA_COLUMNS {
        let name = declaration
            .split_whitespace()
            .next()
            .expect("column declaration");
        if !table_columns(&tx, "doc_keys")
            .iter()
            .any(|existing| existing == name)
        {
            add_column(&tx, "doc_keys", declaration)?;
        }
    }
    if version < 2 && needs_part_metadata_backfill(&tx)? {
        let rows = backfill_part_metadata(&tx)?;
        crate::cost::counter("index.part_metadata_backfill_rows", rows);
    }
    // The file is consistent now, so record it: the repair after this function
    // would otherwise restage the same rows a second time.
    record_narrow_fingerprint(&tx)?;
    tx.execute_batch(&format!("PRAGMA user_version = {NARROW_LAYOUT_VERSION}"))?;
    tx.commit()?;
    crate::cost::counter(
        "index.narrow_backfill_pages_read",
        pages_read(conn).saturating_sub(reads_before),
    );
    Ok(())
}

/// The v2 narrow columns, in declaration order. `ts`/`title` are v1 and handled
/// above; these are additive only.
const PART_METADATA_COLUMNS: [&str; 12] = [
    "kind TEXT NOT NULL DEFAULT ''",
    "message_type TEXT NOT NULL DEFAULT ''",
    "part_type TEXT NOT NULL DEFAULT ''",
    "part_ordinal INTEGER NOT NULL DEFAULT -1",
    "message_seq INTEGER NOT NULL DEFAULT 0",
    "agent TEXT NOT NULL DEFAULT ''",
    "model TEXT NOT NULL DEFAULT ''",
    "tool_name TEXT NOT NULL DEFAULT ''",
    "call_id TEXT NOT NULL DEFAULT ''",
    "index_sha256 TEXT NOT NULL DEFAULT ''",
    "redacted_fields INTEGER NOT NULL DEFAULT 0",
    "truncated INTEGER NOT NULL DEFAULT 0",
];

/// Derive `kind`/`part_ordinal`/`part_type` from each row's own key and locator.
///
/// This is a narrow-table-only pass (one PK lookup per row); it never touches
/// the FTS5 body. `index_sha256` is left empty for old rows: only the projector
/// that owns the channel body can compute it, and the next rebuild writes it.
/// True when at least one row still carries the default `kind`. An index
/// migrated from v1 has the column added all-defaults; a fixture that only
/// dropped `ts` already has the derived columns and needs no second pass.
fn needs_part_metadata_backfill(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM doc_keys WHERE kind = '' LIMIT 1)",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
}

fn backfill_part_metadata(conn: &Connection) -> rusqlite::Result<u64> {
    // Stage the derived values (one narrow scan) and apply them with one
    // set-based UPDATE. A per-row `UPDATE ... WHERE doc_key = ?` touches the
    // primary key, the new metadata indexes and the narrow pages once per row;
    // at 300k rows that is a multiple of the file in page reads for a value
    // that is derivable in one pass.
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.part_metadata_fill;
         CREATE TEMP TABLE part_metadata_fill (
             doc_key TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             part_ordinal INTEGER NOT NULL,
             part_type TEXT NOT NULL
         );",
    )?;
    let mut select = conn.prepare("SELECT doc_key FROM doc_keys")?;
    let mut insert = conn.prepare(
        "INSERT INTO part_metadata_fill(doc_key, kind, part_ordinal, part_type) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let rows = select.query_map([], |row| row.get::<_, String>(0))?;
    let mut count = 0u64;
    for row in rows {
        let doc_key = row?;
        let (kind, ordinal, part_type) = part_metadata(&doc_key);
        insert.execute(params![doc_key, kind, ordinal, part_type])?;
        count += 1;
    }
    conn.execute_batch(
        "UPDATE doc_keys SET
             kind = fill.kind,
             part_ordinal = fill.part_ordinal,
             part_type = fill.part_type
           FROM part_metadata_fill AS fill
          WHERE fill.doc_key = doc_keys.doc_key;
         DROP TABLE part_metadata_fill;",
    )?;
    Ok(count)
}

/// `(kind, part_ordinal, part_type)` a pre-v2 row can recover on its own.
fn part_metadata(doc_key: &str) -> (String, i64, String) {
    let mut segments = doc_key.split('\u{1f}');
    let _source = segments.next();
    let _rel_path = segments.next();
    let locator = segments.next().unwrap_or_default();
    let kind = segments.next().unwrap_or_default().to_string();
    let locator: serde_json::Value =
        serde_json::from_str(locator).unwrap_or(serde_json::Value::Null);
    let pointer = locator
        .get("pointer")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let part_type = locator
        .get("part_type")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match kind.as_str() {
            "text" => "text".to_string(),
            "tool_input" | "tool_output" => "tool".to_string(),
            "reasoning" => "reasoning".to_string(),
            _ => String::new(),
        });
    let ordinal = locator
        .get("part_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .or_else(|| {
            pointer
                .strip_prefix("/content/")
                .and_then(|index| index.parse::<i64>().ok())
        })
        .unwrap_or(if pointer == "/text" { 0 } else { -1 });
    (kind, ordinal, part_type)
}

/// The index the narrow columns need. It is created here (not in `SCHEMA_SQL`)
/// because `doc_keys_ts` names a column an older file only gains in
/// [`migrate_narrow_columns`]; this runs after it and is idempotent.
///
/// An index file repaired by an earlier build may still carry the partial
/// `doc_keys_unset` / `conversation_units_unset` indexes the per-row repair used;
/// the full restage needs no candidate lookup, and the leftovers are harmless
/// (they only hold rows that still carry a default value).
fn ensure_narrow_indexes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS doc_keys_ts ON doc_keys(ts);
         CREATE INDEX IF NOT EXISTS doc_keys_kind_ts ON doc_keys(kind, ts);
         CREATE INDEX IF NOT EXISTS doc_keys_session_kind ON doc_keys(session_id, kind);
         CREATE INDEX IF NOT EXISTS doc_keys_export
             ON doc_keys(session_id, message_seq, part_ordinal);
         -- Version 6: the narrow-table lookup/covering indexes. `doc_keys.rowid`
         -- is the table's own bookkeeping column (not SQLite's implicit rowid),
         -- so counting and tail probes stop scanning the narrow body.
         CREATE INDEX IF NOT EXISTS doc_keys_rowid ON doc_keys(rowid);
         CREATE INDEX IF NOT EXISTS doc_keys_origin_session ON doc_keys(origin, session_id);
         CREATE INDEX IF NOT EXISTS doc_keys_part_identity
             ON doc_keys(session_id, message_id, part_type, part_ordinal);
         CREATE INDEX IF NOT EXISTS conversation_units_filter_order
             ON conversation_units(role, session_kind, ts DESC, rowid DESC);",
    )
}

/// `(row count, max rowid)` of the narrow key table.
///
/// This is **one pass over `doc_keys`**, not an index lookup: the table declares
/// a column named `rowid` (`rowid INTEGER NOT NULL`, next to the `doc_key`
/// primary key), so `MAX(rowid)` reads that unindexed column and the plan is
/// `SCAN doc_keys`. The cost is a narrow table (megabytes), checked once per open
/// — it is what makes the detection affordable without touching the FTS5 body.
fn narrow_shape(conn: &Connection) -> rusqlite::Result<(u64, i64)> {
    conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM doc_keys",
        [],
        |row| Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get::<_, i64>(1)?)),
    )
}

fn narrow_fingerprint(rows: u64, max_rowid: i64) -> String {
    format!("{rows}:{max_rowid}")
}

fn stored_narrow_fingerprint(conn: &Connection) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        [NARROW_FINGERPRINT_KEY],
        |row| row.get::<_, String>(0),
    )
    .optional()
}

/// True when a narrow repair would run if the index were opened writable: the
/// stored shape fingerprint does not match the narrow tables. Read-only, for
/// the unchanged probes — they must not answer from a file the next writable
/// open would rewrite.
pub(crate) fn narrow_repair_pending(conn: &Connection) -> bool {
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |row| row.get(0)) {
        Ok(version) => version,
        Err(_) => return true,
    };
    if version < NARROW_LAYOUT_VERSION {
        return true;
    }
    let Ok((rows, max_rowid)) = narrow_shape(conn) else {
        return true;
    };
    let expected = narrow_fingerprint(rows, max_rowid);
    stored_narrow_fingerprint(conn).ok().flatten().as_deref() != Some(expected.as_str())
}

/// Record the current shape. Called at the end of every build (after `meta` is
/// rewritten) and at the end of a repair.
pub(crate) fn record_narrow_fingerprint(conn: &Connection) -> rusqlite::Result<()> {
    let (rows, max_rowid) = narrow_shape(conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![NARROW_FINGERPRINT_KEY, narrow_fingerprint(rows, max_rowid)],
    )?;
    Ok(())
}

/// Repair the narrow columns after a writer that did not know about them.
///
/// Detection is one pass over the narrow key table (`COUNT(*)` + `MAX(rowid)` of
/// `doc_keys`, see [`narrow_shape`]): the recorded fingerprint must match. A
/// mismatch — or a missing fingerprint on a non-empty index, which is what an
/// older binary leaves because its `meta` write starts with `DELETE FROM meta` —
/// means another writer touched this index.
///
/// The repair is then a **complete narrow-column backfill**, not a per-row
/// patch: an older writer's damage is not confined to the column defaults it
/// leaves behind. Its `INSERT`s write `ts = 0` / `title = ''`, but its in-place
/// rename (`UPDATE units SET title = … WHERE session_id = ?`) leaves the *old*
/// title in `conversation_units.title` — a non-default value no default-value
/// candidate could ever find. Restaging every row from `units` costs one
/// sequential FTS5 pass (the same shape as [`migrate_narrow_columns`], through
/// [`backfill_narrow_columns`]), which is proportional to the file and
/// independent of how many rows the other writer touched; a per-row patch would
/// have to prove it found every damaged shape, and this one cannot.
///
/// The digest of a relabelled session is content too (`doc_keys.digest` embeds
/// the title), and it can only be recomputed by the projector that has the
/// source. So the sessions whose narrow title disagreed with `units` are
/// recorded under [`NARROW_RELABEL_KEY`]; the builder re-projects them this same
/// round, exactly like a rename it detected itself. The backfill and the
/// fingerprint commit together.
fn repair_narrow_columns(conn: &Connection) -> rusqlite::Result<()> {
    let (rows, max_rowid) = narrow_shape(conn)?;
    let expected = narrow_fingerprint(rows, max_rowid);
    if stored_narrow_fingerprint(conn)?.as_deref() == Some(expected.as_str()) {
        return Ok(());
    }
    let _phase = crate::cost::phase("index_repair");
    let reads_before = pages_read(conn);
    let tx = conn.unchecked_transaction()?;
    let outcome = backfill_narrow_columns(&tx, true, true, true)?;
    // A writer that predates the v2 columns leaves them at their defaults.
    // They are derivable from the row's own key/locator, so restage them here
    // instead of waiting for a rebuild.
    if needs_part_metadata_backfill(&tx)? {
        backfill_part_metadata(&tx)?;
    }
    if !outcome.relabelled.is_empty() {
        record_narrow_relabel_sessions(&tx, &outcome.relabelled)?;
    }
    record_narrow_fingerprint(&tx)?;
    tx.commit()?;
    crate::cost::counter("index.narrow_repair_rows", outcome.rows);
    crate::cost::counter(
        "index.narrow_relabel_sessions",
        outcome.relabelled.len() as u64,
    );
    crate::cost::counter(
        "index.narrow_repair_pages_read",
        pages_read(conn).saturating_sub(reads_before),
    );
    Ok(())
}

/// `meta` key naming the sessions whose narrow title disagreed with `units` when
/// the repair ran — i.e. sessions an older writer renamed in place.
///
/// The repair cannot recompute `doc_keys.digest` (the projector owns the source),
/// so it hands the ids to the builder, which re-projects them this round. The key
/// is transient by construction: `IndexMeta::store` starts with `DELETE FROM meta`
/// at the end of the build, and the fingerprint is written after it.
pub const NARROW_RELABEL_KEY: &str = "narrow_relabel_sessions";

fn record_narrow_relabel_sessions(conn: &Connection, sessions: &[String]) -> rusqlite::Result<()> {
    let encoded = serde_json::to_string(sessions).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![NARROW_RELABEL_KEY, encoded],
    )?;
    Ok(())
}

/// The sessions [`repair_narrow_columns`] recorded for re-projection, if any.
pub(crate) fn narrow_relabel_sessions(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [NARROW_RELABEL_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default())
}

/// The `rel_path` carriers of those sessions (the DSH builder addresses a carrier
/// by its rel path, the OpenCode builder by session id).
pub(crate) fn narrow_relabel_paths(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut statement = conn.prepare(
        "SELECT DISTINCT rel_path FROM doc_keys WHERE session_id = ?1 AND rel_path IS NOT NULL",
    )?;
    for session in narrow_relabel_sessions(conn)? {
        let rows = statement.query_map(params![session], |row| row.get::<_, String>(0))?;
        for rel_path in rows {
            let rel_path = rel_path?;
            if !out.contains(&rel_path) {
                out.push(rel_path);
            }
        }
    }
    Ok(out)
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let Ok(mut statement) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn add_column(conn: &Connection, table: &str, declaration: &str) -> rusqlite::Result<()> {
    let sql = format!("ALTER TABLE {table} ADD COLUMN {declaration}");
    match conn.execute(&sql, []) {
        Ok(_) => Ok(()),
        // A concurrent first open added it first: the column exists, which is
        // all this call promises.
        Err(error) if is_duplicate_column(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// The one-time backfill: one sequential scan of `units` into a TEMP table, then
/// one set-based `UPDATE` per narrow table. Runs inside the migration's
/// transaction (the caller owns it).
///
/// **Read once, then write.** The obvious loop — step a `units` cursor and issue
/// one `UPDATE … WHERE rowid = ?` per row — is quadratic, and not because of
/// FTS5: `doc_keys` declares *a column named* `rowid` (`rowid INTEGER NOT NULL`
/// next to the `doc_key` primary key), so the implicit rowid is shadowed and
/// `WHERE rowid = ?` matches that unindexed column. Every row therefore ran a
/// full table scan of `doc_keys` (`EXPLAIN QUERY PLAN`: `SCAN doc_keys`), and the
/// partial index that could serve it (`doc_keys_unset`, `WHERE ts = 0`) is not
/// usable there because the statement has no `ts` predicate. On a 197 MB index
/// that turned ~20 k rows into ~240 GB of page reads.
///
/// The scan must also survive the writes it performs. Staging the three
/// columns in a TEMP table keeps the FTS5 scan at exactly one pass (the scan is
/// finished before the first narrow table is touched) and turns the writes into
/// two statements whose plans are `SCAN doc_keys` / `SEARCH narrow_fill USING
/// INTEGER PRIMARY KEY` — every narrow row visited once, one indexed lookup into
/// the staged data. Memory stays bounded by the SQLite TEMP store and the page
/// cache, not by the number of rows: nothing is accumulated in a `Vec`.
/// What one narrow-column backfill did.
struct BackfillOutcome {
    /// Rows staged from `units`.
    rows: u64,
    /// Sessions whose `conversation_units.title` disagreed with `units.title`
    /// **before** the fill — the signature of a writer that renamed a session in
    /// place. Only collected when the caller asks for it.
    relabelled: Vec<String>,
}

fn backfill_narrow_columns(
    conn: &Connection,
    fill_ts: bool,
    fill_title: bool,
    detect_relabels: bool,
) -> rusqlite::Result<BackfillOutcome> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.narrow_fill;
         CREATE TEMP TABLE narrow_fill (
             rowid INTEGER PRIMARY KEY,
             ts INTEGER NOT NULL,
             title TEXT NOT NULL
         );
         INSERT INTO narrow_fill(rowid, ts, title)
             SELECT rowid, COALESCE(ts, 0), COALESCE(title, '')
               FROM units;",
    )?;
    let rows: u64 = conn.query_row("SELECT COUNT(*) FROM narrow_fill", [], |row| {
        row.get::<_, i64>(0)
    })? as u64;
    // Before the fill overwrites the narrow title: a non-empty narrow title that
    // differs from the unit's is a rename the other writer applied to `units`
    // only. The join is a `conversation_units` scan with one indexed lookup into
    // the staged rows — no extra FTS5 pass.
    let relabelled = if detect_relabels && fill_title {
        let mut statement = conn.prepare(
            "SELECT DISTINCT narrow.session_id
               FROM conversation_units AS narrow
               JOIN narrow_fill AS fill ON fill.rowid = narrow.rowid
              WHERE narrow.title <> '' AND narrow.title <> fill.title
              ORDER BY narrow.session_id",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    } else {
        Vec::new()
    };
    if fill_ts {
        conn.execute_batch(
            "UPDATE doc_keys SET ts = fill.ts
               FROM narrow_fill AS fill
              WHERE fill.rowid = doc_keys.rowid;",
        )?;
    }
    if fill_title {
        conn.execute_batch(
            "UPDATE conversation_units SET title = fill.title
               FROM narrow_fill AS fill
              WHERE fill.rowid = conversation_units.rowid;",
        )?;
    }
    conn.execute_batch("DROP TABLE narrow_fill")?;
    Ok(BackfillOutcome { rows, relabelled })
}

/// Pages this connection has asked its pager for so far (cache hits plus cache
/// misses).
///
/// This is the platform-independent read measure. Process I/O counters miss
/// every read the OS cache serves — on a warm machine a whole synthetic index is
/// served that way, so `read_bytes` reports 0 while the pager still walks the
/// same pages — and the *miss* counter alone misses the defect for the same
/// reason at a smaller scale: a `doc_keys` table that fits in the page cache is
/// re-read from memory on every row, so nothing is loaded but the page traffic
/// still multiplies. Counting hits *and* misses gives "page references", which
/// is what the page cache serves and what the production read volume was made
/// of. Both counters reset when read, so callers diff two samples.
fn pages_read(conn: &Connection) -> u64 {
    fn status(conn: &Connection, op: i32) -> u64 {
        let mut current = 0i32;
        let mut highwater = 0i32;
        // SAFETY: `conn` owns a live `sqlite3*`; both out-pointers are valid,
        // writable `int`s, and `sqlite3_db_status` touches nothing else.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_db_status(conn.handle(), op, &mut current, &mut highwater, 0)
        };
        if rc == rusqlite::ffi::SQLITE_OK {
            current.max(0) as u64
        } else {
            0
        }
    }
    status(conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_HIT)
        .saturating_add(status(conn, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS))
}

/// Add the archive-fallback bookkeeping columns to a registry written by an
/// older layout (rows keep `NULL` there until the session is processed again).
/// `ALTER TABLE ... ADD COLUMN` is the only widening SQLite does in place, and
/// the registry is a derived cache, so an old file is upgraded in place instead
/// of rebuilding the index.
fn migrate_archive_sessions(conn: &Connection) -> rusqlite::Result<()> {
    let mut columns: Vec<String> = Vec::new();
    {
        let mut statement = conn.prepare("PRAGMA table_info(archive_sessions)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        for name in rows {
            columns.push(name?);
        }
    }
    if !columns.iter().any(|name| name == "rule_version") {
        add_archive_sessions_column(conn, "rule_version TEXT")?;
    }
    if !columns.iter().any(|name| name == "projected_units") {
        add_archive_sessions_column(conn, "projected_units INTEGER")?;
    }
    if !columns.iter().any(|name| name == "carrier_fingerprint") {
        add_archive_sessions_column(conn, "carrier_fingerprint TEXT")?;
    }
    if !columns.iter().any(|name| name == "unretrievable_reason") {
        add_archive_sessions_column(conn, "unretrievable_reason TEXT")?;
    }
    // A zero-row registration written before this column existed is an empty
    // carrier: the projection produced no rows for that carrier state. Label it
    // here, because the skip path never reprojects it (so it would otherwise
    // stay `unknown` forever). Idempotent: only unlabelled zero-row rows move.
    conn.execute(
        "UPDATE archive_sessions SET unretrievable_reason = ?1 \
         WHERE COALESCE(projected_units, 0) = 0 AND unretrievable_reason IS NULL",
        [build::UNRETRIEVABLE_EMPTY_CARRIER],
    )?;
    Ok(())
}

/// One `ALTER TABLE archive_sessions ADD COLUMN` of the in-place migration.
///
/// Two `index` runs can open the same pre-migration file at once: both read the
/// column list before either `ALTER TABLE` lands, and the loser gets
/// `duplicate column name`. The column it asked for exists by then, so the
/// error is the concurrent first open, not a failure: treat it as success.
fn add_archive_sessions_column(conn: &Connection, declaration: &str) -> rusqlite::Result<()> {
    add_column(conn, "archive_sessions", declaration)
}

/// Does this SQLite error say the column was already added? Matched on the
/// engine's message: `ALTER TABLE` has no idempotent form.
fn is_duplicate_column(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message
            .to_ascii_lowercase()
            .contains("duplicate column name"),
        _ => false,
    }
}

/// Drop every table of an index written by an older layout. The index is a
/// deletable cache: a layout change rebuilds instead of re-interpreting, and
/// FTS5 tables cannot gain columns in place.
const KNOWN_TABLES: [&str; 7] = [
    "meta",
    "doc_keys",
    "sessions",
    "archive_sessions",
    "conversation_units",
    "units",
    "session_titles",
];

/// `meta.migration_state` value written when a layout migration has replaced
/// the old tables but the rebuild that fills them has not committed yet.
pub const MIGRATION_HALF: &str = "half_migrated";

fn migrate_layout(conn: &Connection) -> rusqlite::Result<()> {
    migrate_layout_inner(conn, None)
}

/// Drop every table of an index written by an older layout and leave a marker
/// that the rebuild is still owed.
///
/// The drops and the marker are one transaction: an interruption before the
/// commit leaves the old file untouched (the next open retries), and an
/// interruption after it leaves `migration_state=half_migrated`, which both
/// queries and `index-health` report as "rebuild required" instead of losing the
/// version key. `fail_after_drops` exists only for the rollback test.
fn migrate_layout_inner(
    conn: &Connection,
    fail_after_drops: Option<usize>,
) -> rusqlite::Result<()> {
    let stale = match meta_schema_version(conn) {
        // A file without a `meta` table is fresh (or foreign): create_schema
        // below decides.
        None => false,
        Some(version) => {
            version != INDEX_SCHEMA_VERSION
                || schema_migration_state(conn).as_deref() == Some(MIGRATION_HALF)
        }
    };
    if !stale {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for (index, table) in KNOWN_TABLES.iter().enumerate() {
        tx.execute(&format!("DROP TABLE IF EXISTS {table}"), [])?;
        if fail_after_drops == Some(index + 1) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ABORT),
                Some("injected migration interruption".to_string()),
            ));
        }
    }
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         DELETE FROM meta;
         INSERT INTO meta(key, value) VALUES
             ('schema_version', '{INDEX_SCHEMA_VERSION}'),
             ('migration_state', '{MIGRATION_HALF}');"
    ))?;
    tx.commit()
}

/// Schema generation stored in an existing index, if it has one. Read before a
/// build so a layout change is still reportable after [`migrate_layout`] drops
/// the old tables.
pub fn stored_schema_version(path: &Path) -> Option<u32> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    meta_schema_version(&conn)
}

fn meta_schema_version(conn: &Connection) -> Option<u32> {
    let exists: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if exists == 0 {
        return None;
    }
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'schema_version'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()?
    .parse::<u32>()
    .ok()
}

/// The half-migration marker, if present. Public so `index-health` and query
/// state can agree on the same explanation.
pub fn schema_migration_state(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'migration_state'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// SQLite's on-disk header. A cache file with any other prefix is not a
/// database and cannot be repaired in place.
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// `true` for a missing or empty file (SQLite creates a fresh database) and for
/// a file that starts with the SQLite header. Any other bytes mean the cache
/// cannot be opened as a database.
pub fn sqlite_header_ok(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => {}
        _ => return Ok(true),
    }
    let mut header = [0u8; 16];
    let read = {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut total = 0;
        while total < header.len() {
            let count = file.read(&mut header[total..])?;
            if count == 0 {
                break;
            }
            total += count;
        }
        total
    };
    Ok(read == header.len() && &header == SQLITE_HEADER)
}

/// Move a non-SQLite cache file aside before a rebuild opens it. A corrupt
/// `fts.sqlite` is derived state: preserving the bytes under
/// `<name>.corrupt-<unix-ms>` keeps the evidence while letting the hinted
/// `agent-memory index` command recreate a working database. `-wal`/`-shm`
/// sidecars move with it.
pub fn quarantine_non_sqlite(path: &Path) -> std::io::Result<Option<PathBuf>> {
    if sqlite_header_ok(path)? {
        return Ok(None);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let mut target_name = path.as_os_str().to_os_string();
    target_name.push(format!(".corrupt-{stamp}"));
    let target = PathBuf::from(target_name);
    std::fs::rename(path, &target)?;
    for suffix in ["-wal", "-shm"] {
        let mut side_name = path.as_os_str().to_os_string();
        side_name.push(suffix);
        let side = PathBuf::from(side_name);
        if side.is_file() {
            let mut side_target_name = target.as_os_str().to_os_string();
            side_target_name.push(suffix);
            let _ = std::fs::rename(&side, PathBuf::from(side_target_name));
        }
    }
    Ok(Some(target))
}

/// A writable index handle. The caller owns the transaction. An existing file
/// from an older layout generation is cleared first (the caller rebuilds), with
/// the drop and the half-migration marker committed atomically.
pub fn open_writable(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!("cannot create {}: {err}", parent.display())),
            )
        })?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    // Keep the historical rollback-journal layout: the read-only copy verifier
    // treats any `-shm` sidecar as a torn snapshot (`V-11`), so a persistent
    // WAL mode would make every healthy index report `unverified_readonly`. The
    // generation pointer, not WAL, is what decouples a rebuild from a reader.
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "cache_size", -65536i64);
    // A rebuild drops old tables that may hold pre-redaction plaintext. With
    // `secure_delete` SQLite overwrites freed page content instead of leaving it
    // in the file's freelist, so "the rebuild purged the plaintext" also holds
    // at the storage layer.
    conn.pragma_update(None, "secure_delete", true)?;
    migrate_layout(&conn)?;
    create_schema(&conn)?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// Index state (shared by queries, export, restore and index-health)
// ---------------------------------------------------------------------------

/// The frozen switch state (plan §0.7.7). `old` = metadata columns missing;
/// `migrated_only` = columns but projector/kind_stats not current;
/// `rebuild_failed` = stored freshness says the source has projectable data but
/// the index has no rows; `ready` = all of the above hold.
pub fn index_state(conn: &Connection, expected_projector: &str) -> &'static str {
    let columns = crate::recall::port::probe::table_columns(conn, "doc_keys")
        .ok()
        .flatten()
        .unwrap_or_default();
    if ![
        "kind",
        "part_ordinal",
        "part_type",
        "index_sha256",
        "message_seq",
        "truncated",
    ]
    .iter()
    .all(|needed| columns.iter().any(|name| name.as_str() == *needed))
    {
        return "old";
    }
    let Ok(Some(meta)) = IndexMeta::load(conn) else {
        return "migrated_only";
    };
    if meta.schema_version != INDEX_SCHEMA_VERSION {
        return "schema_stale";
    }
    if schema_migration_state(conn).as_deref() == Some(MIGRATION_HALF) {
        return "schema_half_migrated";
    }
    if meta.last_build_failed {
        return "rebuild_failed";
    }
    if meta.projector_version != expected_projector || meta.kind_stats.is_empty() {
        return "migrated_only";
    }
    let source_rows: u64 = meta
        .kind_stats
        .values()
        .filter_map(|stat| stat.source_rows)
        .sum();
    if meta.rows == 0 && source_rows > 0 {
        return "rebuild_failed";
    }
    "ready"
}

// ---------------------------------------------------------------------------
// Query-time opening
// ---------------------------------------------------------------------------

/// Why exact mode could not use the index for a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexState {
    /// Index exists, matches the configured source identity, is readable.
    Ready,
    /// No index file (or no configured `cache_root`).
    Missing,
    /// Index exists but belongs to another configuration/schema generation.
    Stale(&'static str),
    /// Index exists but cannot be read as this crate's index.
    Corrupt(&'static str),
}

impl IndexState {
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            IndexState::Ready => None,
            IndexState::Missing => Some(crate::recall::contract::INDEX_REASON_MISSING),
            IndexState::Stale(_) => Some(crate::recall::contract::INDEX_REASON_STALE),
            IndexState::Corrupt(_) => Some(crate::recall::contract::INDEX_REASON_CORRUPT),
        }
    }

    pub fn detail(&self) -> Option<&'static str> {
        match self {
            IndexState::Stale(reason) | IndexState::Corrupt(reason) => Some(reason),
            _ => None,
        }
    }
}

/// One read-only index handle resolved for a query. `state` is `Ready` when
/// the index can answer; a `Stale` index still carries its `meta` so coverage
/// can describe it without a second open.
pub struct OpenedIndex {
    pub conn: Connection,
    pub path: PathBuf,
    pub cache_root: PathBuf,
    pub meta: IndexMeta,
    pub state: IndexState,
    // Guard internal readers against combining a previous access check with
    // a new set of rows. Captured before metadata, never persisted.
    generation: i64,
    opened_file: Option<stamp::PlatformFileStamp>,
}

impl OpenedIndex {
    pub(crate) fn still_current(&self, source: &SourceConfig) -> bool {
        // SQLite data_version covers commits to this database by another
        // connection, not a pointer switch or replacement of the file.
        if !resolve_active_index_typed(&self.cache_root, &source.source_id)
            .is_ok_and(|now| now == self.path)
        {
            return false;
        }
        let Some(before) = self.opened_file.as_ref() else {
            return false;
        };
        let Some(now) = stamp::platform_file_stamp_full(&self.path) else {
            return false;
        };
        let same_file = if before.meta.identity.is_some() || before.unix_identity.is_some() {
            before.meta.identity == now.meta.identity && before.unix_identity == now.unix_identity
        } else {
            before == &now
        };
        same_file && data_version(&self.conn) == Some(self.generation)
    }
}

// Compare only on one open connection. Avoid holding a read transaction
// across external embedding calls, which would stall the background writer.
fn data_version(conn: &Connection) -> Option<i64> {
    conn.query_row("PRAGMA main.data_version", [], |row| row.get(0))
        .ok()
}

/// Open the index of `source` read-only for a query.
///
/// `Err` means no usable handle at all (`Missing` / `Corrupt`); a `Stale` index
/// is returned as `Ok` with `state != Ready` so callers can report coverage
/// from the same open.
pub fn open_for_query_handle(
    config: &RecallConfig,
    source: &SourceConfig,
) -> Result<OpenedIndex, IndexState> {
    open_for_scoped_query(config, source, false)
}

pub(super) fn open_for_scoped_query(
    config: &RecallConfig,
    source: &SourceConfig,
    live_only: bool,
) -> Result<OpenedIndex, IndexState> {
    let cache_root = configured_cache_root(config).map_err(|_| IndexState::Missing)?;
    // A present but corrupt/symlinked pointer fails closed; retry up to three
    // times when a concurrent rebuild rotated `current.json` and swept the old
    // generation between resolution and open (`MissingTarget` /
    // `SQLITE_CANTOPEN`), re-resolving the active file each time.
    const OPEN_ATTEMPTS: usize = 3;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut attempt = 0usize;
    let (path, conn) = loop {
        let path = match resolve_active_index_typed(&cache_root, &source.source_id) {
            Ok(path) => path,
            Err(IndexResolveError::MissingTarget(_)) if attempt + 1 < OPEN_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25 * attempt as u64));
                continue;
            }
            Err(IndexResolveError::MissingTarget(_)) => return Err(IndexState::Missing),
            Err(error) => return Err(IndexState::Corrupt(error.reason())),
        };
        if !path.is_file() {
            // Only a pointer-present layout can lose its generation to a
            // concurrent sweep between resolve and this check; a legacy
            // layout without one is simply an index that does not exist, and
            // must not pay the retry budget on the query hot path.
            let pointer_present = current_index_pointer(&cache_root, &source.source_id)
                .map_err(IndexState::Corrupt)?
                .is_some();
            if pointer_present && attempt + 1 < OPEN_ATTEMPTS {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25 * attempt as u64));
                continue;
            }
            return Err(IndexState::Missing);
        }
        #[cfg(feature = "test-hooks")]
        crate::recall::test_hooks::increment("cache_open");
        match Connection::open_with_flags(&path, flags) {
            Ok(conn) => {
                // Verify the ACTUAL OS handle opened by SQLite before setting
                // `PRAGMA mmap_size` (`FIN-F03` / `V-12` / `INV-R2`).
                if let Err(err) = crate::cache_store::verify_sqlite_connection_contained(
                    &conn,
                    &cache_root,
                    &path,
                ) {
                    let state = match err {
                        crate::cache_store::CacheContainmentError::NotFound => IndexState::Missing,
                        crate::cache_store::CacheContainmentError::OwnershipViolation(r)
                        | crate::cache_store::CacheContainmentError::Unreadable(r) => {
                            IndexState::Corrupt(r)
                        }
                    };
                    return Err(state);
                }
                break (path, conn);
            }
            Err(err) => {
                let cantopen = matches!(
                    &err,
                    rusqlite::Error::SqliteFailure(inner, _)
                        if inner.code == rusqlite::ErrorCode::CannotOpen
                );
                if cantopen && attempt + 1 < OPEN_ATTEMPTS {
                    // A sweep can hold the destination open for a few
                    // milliseconds on Windows (`delete-pending`): re-resolve
                    // and retry instead of reporting a corrupt index.
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(25 * attempt as u64));
                    continue;
                }
                if attempt == 0 {
                    if let Ok(newer) = resolve_active_index(&cache_root, &source.source_id) {
                        if newer != path {
                            attempt += 1;
                            continue;
                        }
                    }
                }
                let state = match &err {
                    rusqlite::Error::SqliteFailure(inner, _)
                        if matches!(
                            inner.code,
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        ) =>
                    {
                        IndexState::Corrupt("index_locked")
                    }
                    _ => IndexState::Corrupt("index_unreadable"),
                };
                return Err(state);
            }
        }
    };
    // Fixed read-only query settings for the AM-owned index (never a host DB):
    // No writes. Limit the read-only mapping to 1 GiB of address space on
    // 64-bit builds; only pages actually touched are faulted into memory.
    // Keep the 256 MiB ceiling on narrower address spaces.
    // `mmap_size` is only ever set on AM's own `fts*.sqlite` under
    // `cache_root` — re-verified above, after the open (`V-12` / `INV-R2` /
    // `FIN-F03`).
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let map_limit: i64 = if cfg!(target_pointer_width = "64") {
        1 << 30
    } else {
        1 << 28
    };
    let _ = conn.pragma_update(None, "mmap_size", map_limit);
    let _ = conn.execute_batch(
        "PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32000;",
    );
    let generation = data_version(&conn).ok_or(IndexState::Corrupt("index_meta_unreadable"))?;
    let opened_file = stamp::platform_file_stamp_full(&path);
    let meta = match IndexMeta::load(&conn) {
        Ok(Some(meta)) => meta,
        Ok(None) => return Err(IndexState::Corrupt("index_meta_missing")),
        Err(_) => return Err(IndexState::Corrupt("index_meta_unreadable")),
    };
    let state = resolve_index_state(&conn, source, config, &meta, live_only);
    Ok(OpenedIndex {
        generation,
        opened_file,
        conn,
        path,
        cache_root,
        meta,
        state,
    })
}

/// Legacy tuple form used by index diagnostics (`digest`, `vectors`): it
/// always yields a connection (placeholder when unreadable) plus the path and
/// state. Query paths use [`open_for_query_handle`] and never open twice.
pub fn open_for_query(
    config: &RecallConfig,
    source: &SourceConfig,
) -> (Connection, PathBuf, IndexState) {
    match open_for_query_handle(config, source) {
        Ok(opened) => (opened.conn, opened.path, opened.state),
        Err(state) => {
            let path = configured_cache_root(config)
                .map(|root| active_index_path(&root, &source.source_id))
                .unwrap_or_default();
            (unreachable_connection(), path, state)
        }
    }
}

/// Placeholder connection handed back when the index cannot be opened. It is
/// never queried: callers branch on [`IndexState`] first.
fn unreachable_connection() -> Connection {
    Connection::open_in_memory().expect("in-memory sqlite is always available")
}

// These selectors can narrow a source without changing its ID or root.
// Keep their digest in the existing per-source watermark, never in user refs.
fn selection_digest(source: &SourceConfig) -> Option<String> {
    let selection = match source.kind {
        SourceKind::Codex => {
            let root = Path::new(&source.root);
            let linked = crate::recall::host_instr::has_link_on_path;
            json!([
                source.db,
                source.storage,
                linked(
                    &source
                        .db
                        .as_ref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| root.join("state_5.sqlite"))
                ),
                linked(
                    &source
                        .storage
                        .as_ref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| root.join("sessions"))
                ),
                linked(&root.join("session_index.jsonl"))
            ])
        }
        SourceKind::Opencode => json!([source.db, source.storage]),
        SourceKind::Docs => json!([source.include, source.exclude]),
        SourceKind::Memfiles => json!(source.files),
        _ => return None,
    };
    Some(sha256_hex(selection.to_string().as_bytes()))
}

fn selection_matches(meta: &IndexMeta, source: &SourceConfig) -> bool {
    if source.kind == SourceKind::Opencode
        && crate::recall::host_instr::has_link_on_path(&freshness::opencode_db_path(source))
    {
        return false;
    }
    selection_digest(source).is_none_or(|expected| {
        meta.watermark["selection_sha256"].as_str() == Some(expected.as_str())
    })
}

/// Validate the stored identity, schema and generation of an opened index.
pub(crate) fn resolve_index_state(
    conn: &Connection,
    source: &SourceConfig,
    config: &RecallConfig,
    meta: &IndexMeta,
    live_only: bool,
) -> IndexState {
    if meta.schema_version != INDEX_SCHEMA_VERSION {
        return IndexState::Stale("index_schema_version");
    }
    if schema_migration_state(conn).as_deref() == Some(MIGRATION_HALF) {
        // The migration committed but the rebuild that fills the new layout
        // did not: the version key is present so the cause must be the marker,
        // not `index_meta_missing`.
        return IndexState::Stale("index_schema_half_migrated");
    }
    if meta.source_id != source.source_id || meta.source_root != source.root {
        return IndexState::Stale("source_identity_mismatch");
    }
    if meta.source_kind != source.kind.as_str() {
        return IndexState::Stale("source_kind_mismatch");
    }
    if meta.root_sha256 != root_sha256(&source.root) {
        return IndexState::Stale("source_root_mismatch");
    }
    if meta.projector_version != projector_version(source.kind) {
        // The rows were projected by older rules: an index built by them is not
        // a smaller index, it is a different one (it can be missing whole
        // channels). Rebuild instead of answering from it. Checked last so an
        // identity mismatch keeps its more fundamental cause.
        return IndexState::Stale("projector_version_changed");
    }
    // A redaction change (toggle or pattern set) means the stored rows may hold
    // plaintext the current configuration forbids. Refuse to answer from them
    // until `index` rebuilds, instead of serving the old bytes.
    if meta.redaction_enabled != config.redact
        || meta.redaction_patterns_sha256 != redact::patterns_sha256(&config.redact_patterns)
    {
        return IndexState::Stale("redaction_changed");
    }
    if source.kind == SourceKind::Opencode {
        let state = index_state(conn, projector_version(source.kind));
        if state == "old" {
            return IndexState::Stale("metadata_columns_missing");
        }
        if state == "migrated_only" {
            return IndexState::Stale("kind_stats_missing");
        }
        if state == "rebuild_failed" {
            return IndexState::Stale("rebuild_failed");
        }
    }
    if !fallback::cached_access_current(conn, config, meta, live_only) {
        return IndexState::Stale("archive_access_changed");
    }
    if !selection_matches(meta, source) {
        return IndexState::Stale("source_selection_changed");
    }
    if source.kind == SourceKind::Memfiles {
        // A bounded glob walk can leave old rows in the index even when its
        // configured patterns did not change. Admit only currently enumerated files.
        let Ok(current) = crate::recall::memfiles::require_files(source) else {
            return IndexState::Stale("source_selection_unavailable");
        };
        let allowed: std::collections::HashSet<_> = current
            .files
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        if !meta.watermark["files"]
            .as_object()
            .is_some_and(|files| files.keys().all(|name| allowed.contains(name.as_str())))
        {
            return IndexState::Stale("source_selection_changed");
        }
    }
    if source.kind == SourceKind::Hermes && !hermes_index_matches_db(conn, source, meta) {
        return IndexState::Stale("source_db_mismatch");
    }
    IndexState::Ready
}

/// Hermes indexes one database per source; every key records that database
/// path. Use the stored path even for caches built before `index` existed.
fn hermes_index_matches_db(conn: &Connection, source: &SourceConfig, meta: &IndexMeta) -> bool {
    let Some(db) = &source.db else {
        return false;
    };
    let db = db.replace('\\', "/");
    if let Some(recorded) = meta.watermark["db_path_sha256"].as_str() {
        return recorded == sha256_hex(db.as_bytes());
    }
    conn.query_row("SELECT rel_path FROM doc_keys LIMIT 1", [], |row| {
        row.get::<_, String>(0)
    })
    .is_ok_and(|path| path == db)
}

/// `true` when this source has a readable index right now. `mode = "auto"`
/// uses it to choose between hybrid and the legacy scan; a source without an
/// index keeps exactly its previous behavior.
pub fn index_ready(config: &RecallConfig, source: &SourceConfig) -> bool {
    matches!(
        open_for_query_handle(config, source),
        Ok(opened) if opened.state == IndexState::Ready
    )
}

/// Whether a readable `host_instr` index still covers the current file set.
/// Non-`host_instr` sources have no configuration-derived file set and stay
/// `true`; the caller only consults this after [`index_ready`].
pub fn host_instr_index_matches(config: &RecallConfig, source: &SourceConfig) -> bool {
    if source.kind != SourceKind::HostInstr {
        return true;
    }
    let Ok(opened) = open_for_query_handle(config, source) else {
        return false;
    };
    if opened.state != IndexState::Ready {
        return false;
    }
    build::host_instr_files_match(source, &opened.meta)
}

/// `line_end` of the whole projection (the ref always spans `0..len`).
pub fn projection_line_end(text: &str) -> u64 {
    crate::recall::hash::TextRange::from_span(text.as_bytes(), 0, text.len()).line_end
}

/// Build a degraded/fallback detail block for exact mode.
pub fn exact_detail(mode: &str, reason: &str) -> Value {
    json!({ "mode": mode, "reason": reason })
}

/// `status` for a source that answered through a scan fallback.
pub fn fallback_status(current: &'static str, short_terms: bool) -> &'static str {
    if short_terms {
        return current;
    }
    match current {
        status::OK | status::EMPTY => status::DEGRADED,
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Query terms
// ---------------------------------------------------------------------------

/// One query term after whitespace splitting; a double-quoted span is a single
/// phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    /// True when the caller wrapped the term in double quotes.
    pub phrase: bool,
}

impl Term {
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_long_enough(&self) -> bool {
        self.chars() >= TRIGRAM_MIN_CHARS
    }
}

/// Split the raw query on unquoted whitespace; a `"..."` span is one term.
///
/// An unbalanced quote simply ends at the end of the query — the caller's
/// intent (one phrase) is still the closest reading, and exact mode never
/// rejects a query the scan path would accept.
pub fn parse_terms(raw: &str) -> Vec<Term> {
    let mut terms: Vec<Term> = Vec::new();
    let mut current = String::new();
    let mut phrase = false;
    let mut quoted = false;
    for ch in raw.chars() {
        if ch == '"' {
            if quoted {
                quoted = false;
                if !current.trim().is_empty() {
                    terms.push(Term {
                        text: current.trim().to_string(),
                        phrase: true,
                    });
                }
                current.clear();
            } else {
                if !current.trim().is_empty() {
                    terms.push(Term {
                        text: current.trim().to_string(),
                        phrase,
                    });
                }
                current.clear();
                quoted = true;
                phrase = true;
            }
            continue;
        }
        if ch.is_whitespace() && !quoted {
            if !current.trim().is_empty() {
                terms.push(Term {
                    text: current.trim().to_string(),
                    phrase,
                });
            }
            current.clear();
            phrase = false;
            continue;
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        terms.push(Term {
            text: current.trim().to_string(),
            phrase: quoted || phrase,
        });
    }
    terms
}

/// Escape one phrase for an FTS5 string literal (`"` doubles inside).
pub fn fts_phrase(text: &str) -> String {
    let escaped = text.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

/// Build the `MATCH` expression: every long term is one AND-ed phrase.
pub fn match_expression(terms: &[Term]) -> Option<String> {
    let long: Vec<String> = terms
        .iter()
        .filter(|term| term.is_long_enough())
        .map(|term| fts_phrase(&term.text))
        .collect();
    if long.is_empty() {
        return None;
    }
    Some(long.join(" AND "))
}

// ---------------------------------------------------------------------------
// Ordering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Newest,
    Oldest,
    Relevance,
}

impl Order {
    pub fn parse(value: &str) -> Option<Order> {
        match value {
            crate::recall::contract::ORDER_NEWEST => Some(Order::Newest),
            crate::recall::contract::ORDER_OLDEST => Some(Order::Oldest),
            crate::recall::contract::ORDER_RELEVANCE => Some(Order::Relevance),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Order::Newest => crate::recall::contract::ORDER_NEWEST,
            Order::Oldest => crate::recall::contract::ORDER_OLDEST,
            Order::Relevance => crate::recall::contract::ORDER_RELEVANCE,
        }
    }
}

/// Source-specific watermark shapes.
///
/// # JSONL / DSH carrier watermarks: content probes and file identity
///
/// A carrier entry is `{size, mtime_ns, offset|lines, head_probe, anchor_probe,
/// file_identity}`. `head_probe` / `anchor_probe` are sha256 digests of the
/// first and of the window ending at the committed offset (`stamp::PROBE_WINDOW`
/// bytes each, see [`super::stamp`]); `file_identity` is the Windows volume
/// serial number + file id (`GetFileInformationByHandle`), empty off Windows or
/// when the call fails.
///
/// Every round classifies one carrier with the cheap signals first:
///
/// | size | mtime | identity | probes | plan | counter |
/// |---|---|---|---|---|---|
/// | unchanged | unchanged | same / unknown | not read | skip | — |
/// | unchanged | unchanged | **different** | not read | whole-file rescan | `index.full_rescan.file_identity_changed` |
/// | unchanged | changed | same / unknown | both match, `offset == size` | record the new mtime, read nothing | `index.mtime_only_refresh` |
/// | unchanged | changed | same / unknown | both match, `offset < size` | read `[offset, size)` — the uncommitted tail | `index.tail_completion` |
/// | unchanged | changed | same / unknown | differ | whole-file rescan | `index.full_rescan.probe_mismatch` |
/// | unchanged | changed | same / unknown | absent (pre-004a entry) | whole-file rescan | `index.full_rescan.same_size_mtime_changed` |
/// | grew | forward | same / unknown | both match | append from the recorded offset | — |
/// | grew | forward | same / unknown | differ | whole-file rescan | `index.full_rescan.probe_mismatch` |
/// | grew | forward | same / unknown | absent (pre-004a entry) | append (the pre-004a rule) | — |
/// | grew | **backward** | any | not read | whole-file rescan | `index.full_rescan.mtime_regression` |
/// | shrank, or offset > size | any | any | not read | whole-file rescan | `index.full_rescan.size_regression` |
/// | no entry | — | — | — | whole-file rescan | `index.full_rescan.new_file` |
/// | DSH carrier name changed | any | any | not read | whole-file rescan (generation switch) | `index.full_rescan.file_identity_changed` |
/// | DSH grew, but lost logical lines | any | any | not read | whole-file rescan (the cursor is invalid) | `index.full_rescan.dsh_line_regression` |
///
/// Three rules that are easy to get wrong, stated once:
///
/// * **Size and timestamp both unchanged is a skip, and the probes are not
///   read.** That is the cheap path every round pays for every file; the
///   probes exist to separate "touched" from "rewritten" once the timestamp
///   moved, and the file identity to catch a replacement that moved neither.
/// * **An absent probe is not a mismatch.** A watermark written before
///   implementation-004a has `size`/`mtime`/`offset` only; the round behaves
///   exactly as before for that branch and writes the new fields for the next
///   one (no rescan, no counter).
/// * **A probe that cannot be read is a mismatch.** The build never resumes on
///   a prefix it could not verify.
///
/// Blind spot, declared: **the middle of a carrier is never probed — whatever the
/// length** (probing it would cost the file size on every round). What that means
/// per case:
///
/// * equal length, new timestamp: a same-length rewrite is only cleared as
///   `index.mtime_only_refresh` when the stored whole-carrier digest matches
///   (`W1-F2`); a differing or absent digest is a rescan and the rescan
///   stores a fresh digest. An edit that keeps the size *and* the mtime and
///   change time remains invisible to every round — that remains the declared
///   blind spot;
/// * growth: seekable JSONL probes can miss a middle rewrite below
///   the committed offset. DSH verifies the full old prefix before resuming
///   within the decoded carrier;
/// * past the committed offset: no probe covers those bytes. A trailing fragment
///   that becomes a complete line *and* moves the mtime is read back
///   (`index.tail_completion`, tail bytes only); one completed without moving the
///   mtime waits for the next growth or `--rebuild`.
///
/// The recovery path stays `agent-memory index --rebuild`.
pub mod watermark {
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct JsonlGaps {
        pub oversize: u64,
        pub malformed: bool,
    }

    impl JsonlGaps {
        fn empty(&self) -> bool {
            self.oversize == 0 && !self.malformed
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct JsonlFile {
        /// Only gaps witnessed in the scanned prefix. A later append does
        /// not repair an earlier bad line. A rescan replaces this evidence.
        #[serde(default, skip_serializing_if = "JsonlGaps::empty")]
        pub gaps: JsonlGaps,
        /// Size at the last successful scan.
        pub size: u64,
        /// Modification time in nanoseconds since the epoch.
        pub mtime_ns: u128,
        /// Byte offset just past the last complete line that was indexed.
        pub offset: u64,
        /// Number of newline-terminated lines already indexed.
        pub lines: u64,
        /// sha256 of the first `stamp::PROBE_WINDOW` bytes of the indexed
        /// prefix. Empty on a watermark written before implementation-004a.
        #[serde(default)]
        pub head_probe: String,
        /// sha256 of the `stamp::PROBE_WINDOW` bytes ending at `offset`.
        #[serde(default)]
        pub anchor_probe: String,
        /// Windows volume serial number + file id; empty when unavailable.
        #[serde(default)]
        pub file_identity: String,
        /// NTFS change time in nanoseconds since epoch; 0 when unavailable.
        #[serde(default)]
        pub change_time_ns: u128,
        /// SHA-256 over the whole carrier, verified before a same-length
        /// mtime-changed file is classified `MtimeOnly` (`W1-F2`): the probes
        /// never see the middle of a file, so only this digest proves "touched,
        /// bytes identical". Empty on watermarks written before this field;
        /// the round after a mtime change stores it. Shape-v2 key: stripped on
        /// a stale-schema store (`strip_watermark_v2_keys`, `W1-F28`).
        #[serde(default)]
        pub full_sha256: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct JsonlWatermark {
        pub kind: String,
        pub files: BTreeMap<String, JsonlFile>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct FileStamp {
        pub size: u64,
        pub mtime_ns: u128,
        /// Windows volume serial number + file id; empty when unavailable.
        #[serde(default)]
        pub file_identity: String,
        /// NTFS change time in nanoseconds since epoch; 0 when unavailable.
        #[serde(default)]
        pub change_time_ns: u128,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct FilesWatermark {
        pub kind: String,
        pub files: BTreeMap<String, FileStamp>,
    }
    /// One DSH session directory. Keyed by the directory (not the carrier
    /// file) so a generation switch is visible as a different `file`. The
    /// probes and the identity follow the JSONL rules in the module doc; the
    /// anchor window ends at `size` (the committed physical length).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DshFile {
        /// Carrier file relative to the source root (`…/session.v4.jsonl.zstd`).
        pub file: String,
        /// Physical size at the last successful scan.
        pub size: u64,
        pub mtime_ns: u128,
        /// Number of complete logical lines already indexed.
        pub lines: u64,
        /// sha256 of the first `stamp::PROBE_WINDOW` bytes of the carrier.
        #[serde(default)]
        pub head_probe: String,
        /// sha256 of the `stamp::PROBE_WINDOW` bytes ending at `size`.
        #[serde(default)]
        pub anchor_probe: String,
        /// Windows volume serial number + file id; empty when unavailable.
        #[serde(default)]
        pub file_identity: String,
        /// NTFS change time in nanoseconds since epoch; 0 when unavailable.
        #[serde(default)]
        pub change_time_ns: u128,
        /// SHA-256 over the whole carrier, verified before a same-length
        /// mtime-changed carrier is classified `MtimeOnly` (`W1-F2`). Empty
        /// on watermarks written before this field; the next mtime-changed
        /// round rescans once and stores it.
        #[serde(default)]
        pub full_sha256: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DshWatermark {
        pub kind: String,
        pub files: BTreeMap<String, DshFile>,
    }

    impl DshWatermark {
        pub fn new() -> Self {
            DshWatermark {
                kind: "dsh".to_string(),
                files: BTreeMap::new(),
            }
        }
    }

    impl Default for DshWatermark {
        fn default() -> Self {
            DshWatermark::new()
        }
    }
    /// Size, modification time and (on Windows) file identity of one host
    /// database file — the same cheap signals the JSONL carriers use, applied to
    /// `opencode.db` and its `-wal`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct SqliteStamp {
        pub size: u64,
        /// Modification time in nanoseconds since the epoch.
        pub mtime_ns: u128,
        /// Windows volume serial number + file id; empty when unavailable.
        #[serde(default)]
        pub identity: String,
        /// NTFS change time in nanoseconds since epoch; 0 when unavailable.
        /// Shape-v2 key: stripped on a stale-schema store
        /// (`strip_watermark_v2_keys`, `W1-F28`).
        #[serde(default)]
        pub change_time_ns: u128,
    }

    /// One `session_message` row the last reads witnessed above the per-record
    /// ceiling ([`crate::recall::port::sqlite_v2::MAX_ROW_BYTES`]).
    ///
    /// `IndexMeta::skipped_oversize` is a **current** count, not a tally since
    /// the first build: a rotation that reaches the session replaces its entries
    /// with what it just saw, so a row that shrank or disappeared stops being
    /// counted. The pairs are kept per session because only a session read can
    /// re-establish that session's set.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
    pub struct OversizeRow {
        pub session_id: String,
        pub message_id: String,
    }

    /// The OpenCode (`sqlite-v2`) watermark.
    ///
    /// # How a round is decided (implementation-004b)
    ///
    /// | signal | meaning | round |
    /// |---|---|---|
    /// | `db_stamp` + `wal_stamp` + `wal_salt` unchanged | no host write since the last round | skip the live scan **and** the rolling reconcile, report `unchanged`, advance no cursor |
    /// | `max_rowid` present, `MAX(rowid)` grew | rows were appended | read `rowid > max_rowid` only (`index.opencode_tail_rows`) |
    /// | `MAX(rowid)` **below** `max_rowid` | VACUUM renumbered, the database was replaced, rows were removed from the tail | conservative full rebuild (`reason: watermark_rowid_regression`) |
    /// | `max_rowid` **absent** (pre-004b watermark) | no tail pointer to resume from | one legacy round (clock watermark + full key-set reconcile), then the tail |
    /// | `reconcile_cursor` | the last session the rolling slice visited | the slice continues after it, `ceil(sessions / 48)` per round |
    ///
    /// `rows` is retired: the round no longer counts the table (that `COUNT(*)`
    /// was a full pass every 30 minutes). It is kept in the shape so an index
    /// written before this batch still deserializes, and is carried over
    /// unchanged so a downgraded binary reads a consistent value.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SqliteWatermark {
        pub kind: String,
        /// Column used as the update clock (`time_updated` when present).
        pub ts_column: String,
        /// Row count at the last counting round (retired, see above).
        #[serde(default)]
        pub rows: u64,
        /// Highest observed clock value (the legacy round's scan start).
        #[serde(default)]
        pub max_ts: i64,
        /// Schema generation the watermark belongs to.
        pub generation: String,
        /// Highest `rowid` observed at the last full or tail observation.
        #[serde(default)]
        pub max_rowid: Option<i64>,
        /// Last session the rolling reconcile slice ended at.
        #[serde(default)]
        pub reconcile_cursor: Option<String>,
        /// Slices completed in the current rotation (`0..reconcile_window`).
        #[serde(default)]
        pub reconcile_round: u64,
        /// Rounds one full rotation took when it was last computed.
        #[serde(default)]
        pub reconcile_window: u64,
        /// `opencode.db` stamp at the last observation.
        #[serde(default)]
        pub db_stamp: Option<SqliteStamp>,
        /// `opencode.db-wal` stamp at the last observation (`None` when absent).
        #[serde(default)]
        pub wal_stamp: Option<SqliteStamp>,
        /// The WAL's checkpoint counter + salts (bytes 12..24 of its header),
        /// hex. A checkpoint resets the WAL without necessarily moving its
        /// size, and this value still changes.
        #[serde(default)]
        pub wal_salt: String,
        /// Main SQLite file header bytes 24..44 (change counter, page count,
        /// freelist stats, schema cookie), hex.
        #[serde(default)]
        pub db_header: String,
        /// Committed WAL-index header bytes 0..48 (`iChange`, `mxFrame`,
        /// `aFrameCksum`, `aSalt`, `aCksum`) when `-shm` matches `-wal`, or
        /// `"wal-sha256:<hex>"` when `-wal` holds frames without `-shm`.
        #[serde(default)]
        pub shm_header: String,
        /// Consecutive rounds without an observed source write. The unchanged
        /// fast path stays off until this reaches `reconcile_window`: one slice
        /// per quiet round then covers every session once after the last write,
        /// so a change only the slice can see (an in-place edit) is still found.
        #[serde(default)]
        pub quiet_rounds: u64,
        /// The rows last seen above the per-record ceiling. Maintained per
        /// session by the full scan, the tail and the rolling reconcile, so
        /// `skipped_oversize` stays a current count (see [`OversizeRow`]).
        #[serde(default)]
        pub oversize_rows: Vec<OversizeRow>,
        /// Highest `session_part.rowid` observed. A part appended to an old
        /// message does not move `session_message`'s rowid, so the message tail
        /// alone would wait for the rolling slice; this tail sees it next round.
        #[serde(default)]
        pub part_max_rowid: Option<i64>,
        /// Highest `session_part.time_updated` observed. A tool part that turns
        /// from running to completed updates in place (same rowid); this clock
        /// is the only cheap signal for it.
        #[serde(default)]
        pub part_max_updated: i64,
    }

    impl JsonlWatermark {
        pub fn new() -> Self {
            JsonlWatermark {
                kind: "jsonl".to_string(),
                files: BTreeMap::new(),
            }
        }
    }

    impl FilesWatermark {
        pub fn new() -> Self {
            FilesWatermark {
                kind: "files".to_string(),
                files: BTreeMap::new(),
            }
        }
    }
}

/// File stamp (size + mtime) used by the per-file incremental rules.
pub fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    Some((metadata.len(), mtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_store_strips_v2_keys_under_a_stale_schema() {
        use watermark::{DshWatermark, FilesWatermark, JsonlWatermark, SqliteWatermark};
        let conn = Connection::open_in_memory().expect("in-memory index");
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .expect("meta table");
        // Production-shaped watermarks, built from the typed structures and
        // serialized exactly like a build would (`W1-F34`). The SQLite
        // watermark carries its schema-6 header fields; the `files` variant
        // includes a path-key collision — an entry whose relative path equals
        // a v2 key name — which must survive the strip untouched.
        let files_wm: FilesWatermark = serde_json::from_value(serde_json::json!({
            "kind": "files",
            "files": {
                "notes.md": {
                    "size": 10,
                    "mtime_ns": 1,
                    "file_identity": "vol:fid",
                    "change_time_ns": 42
                },
                "file_identity": {
                    "size": 7,
                    "mtime_ns": 2,
                    "file_identity": "vol:fid",
                    "change_time_ns": 9
                }
            }
        }))
        .expect("files watermark");
        let jsonl_wm: JsonlWatermark = serde_json::from_value(serde_json::json!({
            "kind": "jsonl",
            "files": {
                "session.jsonl": {
                    "file": "session.jsonl",
                    "size": 10,
                    "mtime_ns": 1,
                    "offset": 10,
                    "lines": 1,
                    "head_probe": "h",
                    "anchor_probe": "a",
                    "file_identity": "vol:fid",
                    "change_time_ns": 42,
                    "full_sha256": "deadbeef"
                }
            }
        }))
        .expect("jsonl watermark");
        let dsh_wm: DshWatermark = serde_json::from_value(serde_json::json!({
            "kind": "dsh",
            "files": {
                "dir": {
                    "file": "session.v4.jsonl.zstd",
                    "size": 10,
                    "mtime_ns": 1,
                    "lines": 1,
                    "head_probe": "h",
                    "anchor_probe": "a",
                    "file_identity": "vol:fid",
                    "change_time_ns": 42,
                    "full_sha256": "deadbeef"
                }
            }
        }))
        .expect("dsh watermark");
        let sqlite_wm: SqliteWatermark = serde_json::from_value(serde_json::json!({
            "kind": "sqlite-v2",
            "ts_column": "time_updated",
            "generation": "g",
            "db_stamp": {
                "size": 1,
                "mtime_ns": 1,
                "identity": "vol:fid",
                "change_time_ns": 7
            },
            "wal_salt": "salt",
            "db_header": "deadbeef",
            "shm_header": "cafebabe"
        }))
        .expect("sqlite watermark");

        let variants: Vec<(&str, Value)> = vec![
            ("files", serde_json::to_value(&files_wm).unwrap()),
            ("jsonl", serde_json::to_value(&jsonl_wm).unwrap()),
            ("dsh", serde_json::to_value(&dsh_wm).unwrap()),
            ("sqlite-v2", serde_json::to_value(&sqlite_wm).unwrap()),
        ];
        let mut meta = IndexMeta {
            schema_version: 5,
            source_id: "src".into(),
            source_kind: "jsonl".into(),
            source_root: "root".into(),
            root_sha256: String::new(),
            rows: 0,
            built_at_ms: 0,
            projector_version: String::new(),
            newest_unit_ts: 0,
            skipped_oversize: 0,
            redacted_units: 0,
            redacted_fields: 0,
            redaction_enabled: true,
            redaction_patterns_sha256: String::new(),
            watermark: Value::Null,
            fallback: None,
            kind_stats: Default::default(),
            last_build_failed: false,
        };

        for (kind, watermark) in &variants {
            meta.watermark = watermark.clone();
            meta.store(&conn).expect("store under schema 5");
            let raw = stored_meta_value(&conn, "watermark");
            let actual: Value = serde_json::from_str(&raw).expect("stored watermark parses");
            // The exact schema-5 shape: the stored value equals the typed
            // value minus the variant's v2 keys — no more, no less.
            let mut expected = watermark.clone();
            strip_watermark_v2_keys(&mut expected);
            assert_eq!(
                actual, expected,
                "kind {kind}: the stored shape must be the frozen shape exactly"
            );
            // Explicit v2-key absence per variant, checked structurally: a
            // substring hit can be the path-key collision, not a field, and
            // the v2 key set is variant-specific (jsonl/dsh keep their frozen
            // `file_identity`; the generic `files` stamp and the SQLite
            // header fields do not have it at schema 5).
            let v2_keys: &[&str] = match *kind {
                "files" => &["file_identity", "change_time_ns"],
                "jsonl" | "dsh" => &["change_time_ns", "full_sha256"],
                "sqlite-v2" => &["change_time_ns", "db_header", "shm_header"],
                _ => &[
                    "change_time_ns",
                    "full_sha256",
                    "file_identity",
                    "db_header",
                    "shm_header",
                ],
            };
            let v2_field = |root: &Value, key: &str| -> bool {
                match root.get("kind").and_then(Value::as_str) {
                    Some("files") | Some("jsonl") | Some("dsh") => root["files"]
                        .as_object()
                        .map(|entries| entries.values().any(|stamp| stamp.get(key).is_some()))
                        .unwrap_or(false),
                    // `db_header`/`shm_header` are ROOT fields of the SQLite
                    // watermark; `change_time_ns` lives in the stamps.
                    Some("sqlite-v2") => {
                        (key == "db_header" || key == "shm_header") && root.get(key).is_some()
                            || key != "db_header"
                                && key != "shm_header"
                                && ["db_stamp", "wal_stamp"]
                                    .iter()
                                    .any(|field| root[*field].get(key).is_some())
                    }
                    _ => false,
                }
            };
            for v2_key in v2_keys {
                if v2_field(&actual, v2_key) {
                    panic!("kind {kind}: frozen shape leaked the v2 key `{v2_key}`: {raw}");
                }
            }
            // The path-key collision survives: the `files` entry whose
            // relative path equals a v2 key name keeps its stamp.
            if *kind == "files" {
                assert!(
                    actual["files"]["file_identity"].is_object(),
                    "a relative path equal to a v2 key name must survive: {actual}"
                );
                assert_eq!(actual["files"]["file_identity"]["size"], 7);
            }
        }

        // Schema 6 keeps every v2 shape and round-trips through load.
        for (kind, watermark) in &variants {
            meta.schema_version = INDEX_SCHEMA_VERSION;
            meta.watermark = watermark.clone();
            meta.store(&conn).expect("store under schema 6");
            let reloaded = IndexMeta::load(&conn).expect("load").expect("some meta");
            assert_eq!(reloaded.schema_version, INDEX_SCHEMA_VERSION);
            assert_eq!(
                reloaded.watermark, *watermark,
                "kind {kind}: the v2 shape must round-trip at schema 6"
            );
        }
    }

    fn stored_meta_value(conn: &Connection, key: &str) -> String {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .expect("meta row")
    }

    #[test]
    fn terms_split_on_whitespace_and_keep_phrases() {
        let terms = parse_terms("alpha beta");
        assert_eq!(
            terms,
            vec![
                Term {
                    text: "alpha".into(),
                    phrase: false
                },
                Term {
                    text: "beta".into(),
                    phrase: false
                }
            ]
        );
        let terms = parse_terms("\"PrependPath=1\" x");
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[0].text, "PrependPath=1");
        assert!(terms[0].phrase);
        assert_eq!(terms[1].text, "x");
        assert!(!terms[1].phrase);
        // Unbalanced quote: the remainder is one phrase.
        let terms = parse_terms("\"open phrase");
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].text, "open phrase");
        assert!(terms[0].phrase);
        assert!(parse_terms("   ").is_empty());
    }

    #[test]
    fn match_expression_quotes_and_ands_only_long_terms() {
        let terms = parse_terms("abc de 中文字");
        assert_eq!(match_expression(&terms).unwrap(), "\"abc\" AND \"中文字\"");
        // Two-character CJK terms are below the trigram minimum (short terms).
        assert_eq!(match_expression(&parse_terms("中文")), None);
        assert_eq!(match_expression(&parse_terms("ab cd")), None);
        // A quoted phrase is one term and participates in the AND.
        assert_eq!(
            match_expression(&parse_terms("say \"a b\"")),
            Some("\"say\" AND \"a b\"".to_string())
        );
        assert_eq!(fts_phrase("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn session_kind_rules_are_named_and_cover_all_sources() {
        use crate::recall::contract::{
            SESSION_KIND_INTERACTIVE, SESSION_KIND_UNKNOWN, SESSION_KIND_WORKER,
        };
        assert_eq!(
            opencode_session_kind(None, Some("chat")),
            SESSION_KIND_INTERACTIVE
        );
        assert_eq!(
            opencode_session_kind(Some("parent"), Some("chat")),
            SESSION_KIND_WORKER
        );
        assert_eq!(
            opencode_session_kind(None, Some("ocsr-dispatch")),
            SESSION_KIND_WORKER
        );
        assert_eq!(
            opencode_session_kind(None, Some("do it (subagent)")),
            SESSION_KIND_WORKER
        );
        assert_eq!(
            claude_session_kind("proj/s1/subagents/agent-x.jsonl", false),
            SESSION_KIND_WORKER
        );
        assert_eq!(
            claude_session_kind("proj/s1.jsonl", true),
            SESSION_KIND_WORKER
        );
        assert_eq!(
            claude_session_kind("proj/s1.jsonl", false),
            SESSION_KIND_INTERACTIVE
        );
        assert_eq!(codex_session_kind(Some("exec")), SESSION_KIND_WORKER);
        assert_eq!(codex_session_kind(Some("vscode")), SESSION_KIND_INTERACTIVE);
        assert_eq!(codex_session_kind(Some("cli")), SESSION_KIND_INTERACTIVE);
        assert_eq!(codex_session_kind(None), SESSION_KIND_UNKNOWN);
        assert_eq!(codex_session_kind(Some("weird")), SESSION_KIND_UNKNOWN);
    }

    /// The label index must stay a separate table. FTS5 `bm25()` normalizes by
    /// the row's total token count, so a label column in `units` would change
    /// body scores by title length (measured: it flipped a body ranking). This
    /// pin fails if the label ever moves back into the unit row.
    #[test]
    fn layout_migration_rolls_back_when_interrupted_after_a_drop() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '3');
             CREATE TABLE units (text TEXT);",
        )
        .expect("v3 fixture");
        let error = migrate_layout_inner(&conn, Some(1)).expect_err("interruption");
        assert!(
            error
                .to_string()
                .contains("injected migration interruption"),
            "{error}"
        );
        // The whole migration is one transaction: the first DROP and the version
        // row are still exactly where they were.
        assert_eq!(meta_schema_version(&conn), Some(3));
        let units: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'units'",
                [],
                |row| row.get(0),
            )
            .expect("sqlite_master");
        assert_eq!(units, 1, "the dropped table must be rolled back");
        assert_eq!(schema_migration_state(&conn), None);
    }

    #[test]
    fn bundled_sqlite_version_and_v6_indexes_answer_with_integrity() {
        // FTS-00 Part 2: the bundled amalgamation must be >= 3.53.2.
        assert!(
            rusqlite::version_number() >= 3_053_002,
            "bundled SQLite {} is below the 3.53.2 floor",
            rusqlite::version()
        );

        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
        create_schema(&conn).expect("schema");

        // Embedded NUL bytes are legal text and must survive one FTS5 round
        // without breaking the logical integrity check.
        conn.execute(
            "INSERT INTO units(
                 text, tool_input, tool_output, source_id, session_id, message_id,
                 record_index, pointer, locator, rel_path, ts, role, kind, session_kind,
                 title, range_len, range_lines, range_sha256, row_sha256, origin)
             VALUES (?1, '', '', 'src', 's1', 'm1', 0, '/text', '{}', '', 1, 'user',
                     'text', 'opencode', 't', 0, 0, '', '', 'live')",
            rusqlite::params!["alpha\0beta gamma"],
        )
        .expect("FTS5 insert with an embedded NUL");

        let quick: String = conn
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .expect("quick_check");
        assert_eq!(quick, "ok", "quick_check after an embedded NUL");
        conn.execute("INSERT INTO units(units) VALUES('integrity-check')", [])
            .expect("FTS5 integrity-check after an embedded NUL");

        let plan = |sql: &str| -> String {
            let mut statement = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("explain");
            statement
                .query_map([], |row| row.get::<_, String>(3))
                .expect("plan rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("plan")
                .join(" | ")
        };
        assert!(
            plan("SELECT rowid FROM doc_keys ORDER BY rowid DESC LIMIT 1")
                .contains("doc_keys_rowid"),
            "the planner must use the v6 doc_keys rowid index"
        );
        assert!(
            plan(
                "SELECT doc_key FROM conversation_units \
                 WHERE role = 'user' AND session_kind = 'opencode' \
                 ORDER BY ts DESC, rowid DESC LIMIT 5"
            )
            .contains("conversation_units_filter_order"),
            "the planner must use the v6 conversation_units filter index"
        );
    }

    #[test]
    fn the_label_index_is_its_own_table_and_units_carry_no_label_terms() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
        create_schema(&conn).expect("schema");
        let columns = |table: &str| -> Vec<String> {
            let mut statement = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .expect("pragma");
            let rows = statement
                .query_map([], |row| row.get::<_, String>(1))
                .expect("columns");
            rows.flatten().collect()
        };
        let units = columns("units");
        assert!(!units.iter().any(|name| name == "title_text"), "{units:?}");
        assert!(units.iter().any(|name| name == "title"), "{units:?}");
        // The display copy is metadata, not a searchable column, and the body
        // table keeps exactly the pre-label column set.
        assert_eq!(
            units,
            vec![
                "text",
                "tool_input",
                "tool_output",
                "source_id",
                "session_id",
                "message_id",
                "record_index",
                "pointer",
                "locator",
                "rel_path",
                "ts",
                "role",
                "kind",
                "session_kind",
                "title",
                "range_len",
                "range_lines",
                "range_sha256",
                "row_sha256",
                "origin",
            ]
        );
        assert_eq!(
            columns("session_titles"),
            vec!["title_text", "session_id", "title"]
        );
        // One weight per label-table column, or `bm25()` would be rejected.
        let weights = TITLE_TABLE_BM25
            .trim_start_matches("bm25(session_titles, ")
            .trim_end_matches(')')
            .split(", ")
            .count();
        assert_eq!(weights, columns("session_titles").len());
    }

    #[test]
    fn source_id_directory_is_safe_and_collision_free() {
        assert_eq!(sanitize_source_id("oc"), "oc");
        assert_eq!(sanitize_source_id("a/b"), sanitize_source_id("a/b"));
        assert_ne!(sanitize_source_id("a/b"), sanitize_source_id("a_b"));
        assert!(!sanitize_source_id("a/b").contains('/'));
        assert_eq!(sanitize_source_id(".."), sanitize_source_id(".."));
        assert!(!sanitize_source_id("..").is_empty());
    }

    /// A second migration pass over an already widened registry is a no-op,
    /// and a column another process added first is success (P3-1).
    #[test]
    fn archive_sessions_migration_tolerates_existing_columns() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
        conn.execute_batch(
            "CREATE TABLE archive_sessions (session_id TEXT PRIMARY KEY, title TEXT);
             INSERT INTO archive_sessions (session_id) VALUES ('s1');",
        )
        .expect("old layout");
        migrate_archive_sessions(&conn).expect("first migration");
        migrate_archive_sessions(&conn).expect("second migration is idempotent");
        // The concurrent-first-open case: the column exists, the ALTER is the
        // one that loses the race.
        add_archive_sessions_column(&conn, "rule_version TEXT")
            .expect("an already-added column is not an error");
        let mut statement = conn
            .prepare("PRAGMA table_info(archive_sessions)")
            .expect("table info");
        let columns: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns")
            .collect::<Result<_, _>>()
            .expect("names");
        for expected in ["rule_version", "projected_units", "carrier_fingerprint"] {
            assert!(columns.iter().any(|name| name == expected), "{columns:?}");
        }
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM archive_sessions", [], |row| {
                row.get(0)
            })
            .expect("row count");
        assert_eq!(rows, 1, "the migration keeps existing rows");
    }

    #[test]
    fn streaming_doc_digest_matches_joined_formula_byte_for_byte() {
        use crate::recall::contract::{ROLE_ASSISTANT, SESSION_KIND_INTERACTIVE, UNIT_KIND_TEXT};
        let unit = Unit {
            session_id: "sess-1".to_string(),
            session_kind: SESSION_KIND_INTERACTIVE,
            title: "中文标题 title".to_string(),
            rel_path: "dir/会话.jsonl".to_string(),
            locator: Locator::codex("sess-1", Some("m-1"), 42, "/content/0"),
            timestamp_ms: 1_700_000_000_123,
            role: ROLE_ASSISTANT,
            kind: UNIT_KIND_TEXT,
            text: "raw body".to_string(),
            range_len: 1234,
            range_lines: 17,
            range_sha256: "a".repeat(64),
            row_sha256: Some("b".repeat(64)),
            truncated: true,
            origin: ORIGIN_LIVE,
            ..Unit::default()
        };
        let masked_text = "masked body 正文";
        let masked_title = "masked 标题";
        let locator_json = unit.locator.compact_json();
        let legacy_joined = [
            "src-1",
            unit.rel_path.as_str(),
            locator_json.as_str(),
            unit.kind,
            unit.role,
            &unit.timestamp_ms.to_string(),
            unit.session_kind,
            masked_title,
            &unit.range_len.to_string(),
            &unit.range_lines.to_string(),
            unit.range_sha256.as_str(),
            unit.row_sha256.as_deref().unwrap_or_default(),
            if unit.truncated { "1" } else { "0" },
            masked_text,
        ]
        .join("\u{1f}");
        let expected = sha256_hex(legacy_joined.as_bytes());
        assert_eq!(
            unit.doc_digest_with("src-1", masked_text, masked_title),
            expected
        );
        assert_eq!(
            unit.doc_digest_with_locator("src-1", masked_text, masked_title, &locator_json),
            expected
        );
    }
}
