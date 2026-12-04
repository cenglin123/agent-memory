//! Optional SQLite V2 part-sidecar storage shared by the provider and recall.
//!
//! A row is identified by `(message_id, session_id, ordinal, type)`. The
//! `type` column is part of the identity, so a text and a reasoning part may
//! share an ordinal; the reader never picks a row by ordinal alone.

use rusqlite::{params, Connection, Row};
use serde_json::Value;

pub(crate) const TABLE: &str = "session_part";
pub(crate) const MAX_DATA_BYTES: u64 = 64 * 1024 * 1024;

/// Which optional columns the host schema carries. The five identity/body
/// columns are required; `call_id` and the two time columns are not, and their
/// absence must not make the whole sidecar unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Columns {
    pub call_id: bool,
    pub times: bool,
}

/// Which part types a read asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// Conversation text only: readback context, `memory_recent`, and the
    /// legacy message projection never see tool/reasoning bodies.
    TextOnly,
    /// `text` + `tool` + `reasoning`: the index projector classifies each row.
    All,
}

pub(crate) fn available(conn: &Connection) -> rusqlite::Result<bool> {
    // The live OpenCode schema has no `id` column: a part is identified by
    // (message_id, ordinal, type). Only the columns we actually read are
    // required, so both the shipped schema and any variant that adds an id
    // column are accepted.
    conn.query_row(
        "SELECT COUNT(*) = 5 FROM pragma_table_info('session_part')
         WHERE name IN ('message_id', 'session_id', 'ordinal', 'type', 'data')",
        [],
        |row| row.get(0),
    )
}

pub(crate) fn columns(conn: &Connection) -> rusqlite::Result<Columns> {
    let mut found = Columns::default();
    let mut statement = conn.prepare("SELECT name FROM pragma_table_info('session_part')")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        match row?.as_str() {
            "call_id" => found.call_id = true,
            "time_created" | "time_updated" => found.times = true,
            _ => {}
        }
    }
    Ok(found)
}

/// A nonempty content array wins even when none of its items are usable text.
/// With no content key, preserve the existing inline text representation too.
pub(crate) fn is_fallback(message_type: &str, message: &Value) -> bool {
    message_type == "assistant"
        && message.is_object()
        && !crate::recall::port::project::is_injected(message)
        && match message.get("content") {
            Some(Value::Array(items)) => items.is_empty(),
            None | Some(Value::Null) => !message
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty()),
            _ => false,
        }
}

pub(crate) struct PartRow {
    pub ordinal: i64,
    pub part_type: String,
    pub call_id: Option<String>,
    #[allow(dead_code)]
    pub time_created: i64,
    #[allow(dead_code)]
    pub time_updated: i64,
    pub bytes: Vec<u8>,
}

impl PartRow {
    /// Identity used by legacy four-key refs: the ordinal as text.
    pub(crate) fn id(&self) -> String {
        self.ordinal.to_string()
    }

    /// The parsed row body. Any JSON object is returned; classification decides
    /// whether it projects. `None` means the body is not a JSON object.
    pub(crate) fn value(&self) -> Option<Value> {
        serde_json::from_slice::<Value>(&self.bytes)
            .ok()
            .filter(Value::is_object)
    }

    /// The pre-0.3 text filter, kept for readers that must stay text-only
    /// (`parts_for_session`, `memory_recent`, the legacy message projection):
    /// a `text` row with non-empty text that is neither injected nor ignored.
    pub(crate) fn has_usable_text(&self) -> bool {
        if self.part_type != "text" {
            return false;
        }
        let Some(value) = self.value() else {
            return false;
        };
        !crate::recall::port::project::is_injected(&value)
            && value.get("ignored").and_then(Value::as_bool) != Some(true)
            && value
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            ordinal: row.get(0)?,
            part_type: row.get(1)?,
            call_id: row.get::<_, Option<String>>(2)?,
            time_created: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            time_updated: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            bytes: row.get::<_, Option<Vec<u8>>>(5)?.unwrap_or_default(),
        })
    }
}

fn select_columns(cols: Columns) -> &'static str {
    match (cols.call_id, cols.times) {
        (true, true) => "ordinal, type, call_id, time_created, time_updated, CAST(data AS BLOB)",
        (true, false) => "ordinal, type, call_id, NULL, NULL, CAST(data AS BLOB)",
        (false, true) => "ordinal, type, NULL, time_created, time_updated, CAST(data AS BLOB)",
        (false, false) => "ordinal, type, NULL, NULL, NULL, CAST(data AS BLOB)",
    }
}

/// The same projection, qualified for the join with `session_message`
/// (`type` exists in both tables).
fn joined_columns(cols: Columns) -> &'static str {
    match (cols.call_id, cols.times) {
        (true, true) => {
            "p.ordinal, p.type, p.call_id, p.time_created, p.time_updated, CAST(p.data AS BLOB)"
        }
        (true, false) => "p.ordinal, p.type, p.call_id, NULL, NULL, CAST(p.data AS BLOB)",
        (false, true) => {
            "p.ordinal, p.type, NULL, p.time_created, p.time_updated, CAST(p.data AS BLOB)"
        }
        (false, false) => "p.ordinal, p.type, NULL, NULL, NULL, CAST(p.data AS BLOB)",
    }
}

/// Visit one parent's bounded part rows in identity order
/// (`ordinal, type`), stopping if the visitor returns false.
pub(crate) fn visit_message(
    conn: &Connection,
    cols: Columns,
    session_id: &str,
    message_id: &str,
    policy: Policy,
    mut visit: impl FnMut(PartRow) -> bool,
) -> rusqlite::Result<()> {
    let types = match policy {
        Policy::TextOnly => "type = 'text'",
        Policy::All => "type IN ('text','tool','reasoning')",
    };
    let sql = format!(
        "SELECT {} FROM session_part
         WHERE message_id = ?1 AND session_id = ?2 AND {types}
             AND length(CAST(data AS BLOB)) <= ?3
         ORDER BY ordinal, type",
        select_columns(cols)
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let rows = statement.query_map(
        params![message_id, session_id, MAX_DATA_BYTES],
        PartRow::from_row,
    )?;
    for row in rows {
        if !visit(row?) {
            break;
        }
    }
    Ok(())
}

/// All identity coordinates must match the live part and its assistant parent.
/// A NULL or oversized payload is returned without bytes, invalidating old
/// fingerprints without allocating a pathological value.
///
/// `expected_type` is `Some` for every sidecar ref: the caller resolves it from
/// the locator's `part_type`, or from the pointer for a legacy four-key ref. A
/// duplicate identity is returned as `None` (rejected, never picked).
pub(crate) fn load_part(
    conn: &Connection,
    cols: Columns,
    session_id: &str,
    message_id: &str,
    part_id: &str,
    expected_type: &str,
) -> rusqlite::Result<Option<(PartRow, i64, i64)>> {
    let Ok(ordinal) = part_id.parse::<i64>() else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {}, m.seq, m.time_created
         FROM session_part p JOIN session_message m
           ON m.id = p.message_id AND m.session_id = p.session_id
         WHERE p.ordinal = ?1 AND p.message_id = ?2 AND p.session_id = ?3
               AND p.type = ?4 AND m.type = 'assistant'
         ORDER BY p.type
         LIMIT 2",
        joined_columns(cols)
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let mut rows = statement.query(params![ordinal, message_id, session_id, expected_type])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let part = PartRow::from_row(row)?;
    let seq = row.get::<_, Option<i64>>(6)?.unwrap_or(0);
    let time_created = row.get::<_, Option<i64>>(7)?.unwrap_or(0);
    if rows.next()?.is_some() {
        // Same identity twice: refuse rather than let `row_sha256` drift with
        // whichever row the plan happened to return first.
        return Ok(None);
    }
    Ok(Some((part, seq, time_created)))
}

/// Map a legacy pointer to the part type it addresses. `None` means the
/// pointer cannot name a sidecar row by itself.
pub(crate) fn type_from_pointer(pointer: &str) -> Option<&'static str> {
    match pointer {
        "/text" => Some("text"),
        "/reasoning" => Some("reasoning"),
        "/state/input" | "/state/output" => Some("tool"),
        _ => None,
    }
}
