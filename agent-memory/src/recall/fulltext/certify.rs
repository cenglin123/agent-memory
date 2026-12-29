//! Verify what a pre-selector index actually covers before migrating metadata.
//! No observed mismatch is ever turned into a match by this path.
use super::*;
use crate::recall::fulltext as ft;

pub(super) fn checked_titles(meta: &IndexMeta) -> bool {
    meta.watermark["codex_titles_checked"].as_u64() == Some(1)
}

/// Only legacy live carriers can need this repair. Retired sessions are
/// resolved through the separately authorized archive inventory.
pub(super) fn stale_labels(db: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut changed = BTreeSet::new();
    for sql in [
        "SELECT DISTINCT u.session_id FROM units u LEFT JOIN sessions s ON s.session_id=u.session_id
          WHERE u.title IS NOT coalesce(nullif(s.title,''),u.session_id)
          AND EXISTS(SELECT 1 FROM doc_keys d WHERE d.rowid=u.rowid AND d.origin='live')",
        "SELECT DISTINCT u.session_id FROM conversation_units u LEFT JOIN sessions s ON s.session_id=u.session_id
          WHERE u.title IS NOT coalesce(nullif(s.title,''),u.session_id)
          AND EXISTS(SELECT 1 FROM doc_keys d WHERE d.doc_key=u.doc_key AND d.origin='live')",
    ] {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            changed.insert(row?);
        }
    }
    Ok(changed)
}

fn codex_matches(
    db: &Connection,
    meta: &IndexMeta,
    src: &SourceConfig,
    redact: &Redactor,
) -> Option<()> {
    let root = Path::new(&src.root);
    let linked = crate::recall::host_instr::has_link_on_path;
    if linked(root)
        || linked(&root.join("sessions"))
        || linked(&root.join("session_index.jsonl"))
        || linked(&root.join("state_5.sqlite"))
    {
        return None;
    }
    let old: ft::watermark::JsonlWatermark = serde_json::from_value(meta.watermark.clone()).ok()?;
    let current = codex_files(src).ok()?;
    if old.files.len() != current.len() || !session_titles_in_sync(db) {
        return None;
    }
    // A stale label from a different title DB would itself leak information.
    let titles = codex::load_titles(root, src);
    for (id, title) in load_session_titles(db).ok()? {
        if title != id {
            let truncated = crate::providers::utils::truncate_summary(
                titles.get(&id)?,
                crate::providers::utils::TITLE_MAX_CHARS,
            );
            if redact.redact(&truncated).0.trim() != title {
                return None;
            }
        }
    }
    // Older incremental label changes could update sessions but leave the
    // text or conversation projection carrying another title. Check BOTH
    // projections before reusing any output from the legacy label source.
    if !stale_labels(db).ok()?.is_empty() {
        return None;
    }
    // An old watermark cannot confer access to an omitted carrier.
    let mut stmt = db.prepare("SELECT DISTINCT rel_path FROM doc_keys").ok()?;
    let paths = stmt.query_map([], |r| r.get::<_, String>(0)).ok()?;
    for rel in paths {
        if !old.files.contains_key(&rel.ok()?) {
            return None;
        }
    }
    for (rel, path) in current {
        let entry = old.files.get(&rel)?;
        let info = ft::stamp::file_stamp_full(&path)?;
        if linked(&path)
            || entry.file_identity.is_empty()
            || entry.change_time_ns == 0
            || info.identity.as_deref() != Some(entry.file_identity.as_str())
            || info.size != entry.size
            || info.mtime_ns != entry.mtime_ns
            || info.change_time_ns != entry.change_time_ns
            || entry.offset > entry.size
            || entry.full_sha256.len() != 64
            || full_file_sha256(&path)?.as_str() != entry.full_sha256
        {
            return None;
        }
    }
    Some(())
}

fn opencode_matches(meta: &IndexMeta, src: &SourceConfig) -> Option<()> {
    let path = ft::freshness::opencode_db_path(src);
    if crate::recall::host_instr::has_link_on_path(&path) {
        return None;
    }
    let mark: SqliteWatermark = serde_json::from_value(meta.watermark.clone()).ok()?;
    let stamp = HostStamp::read(&path)?;
    (mark.generation == SCHEMA_SQLITE_V2
        && mark.max_rowid.is_some()
        && !stamp.db.identity.is_empty()
        && stamp.db.change_time_ns != 0
        && !stamp.db_header.is_empty()
        && stamp.matches(&mark))
    .then_some(())
}

/// An ordinary SQLite commit changes two small metadata values. Old programs
/// can still open the generation. If *any* proof is unavailable we take the
/// ordinary protected staging path. No schema upgrades happen here.
pub(super) fn certify(
    cfg: &RecallConfig,
    src: &SourceConfig,
    path: &Path,
    fallback: Option<&ft::fallback::FallbackContext>,
    redact: &Redactor,
) -> Option<IndexMeta> {
    let _phase = cost::phase("index.prove_legacy_selection");
    let mut conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
    let db = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .ok()?;
    let mut meta = IndexMeta::load(&db).ok()??;
    let identity = fallback.map(|c| c.identity());
    if !matches!(rebuild_reason(Some(&meta),src,identity.as_ref(),redact),
         Some("source_selection_changed" | "fallback_rule_changed"))
        || !cfg.still_current() || !src.enabled || cfg.source(&src.source_id) != Some(src)
        || meta.last_build_failed || meta.root_sha256 != crate::recall::hash::root_sha256(&src.root)
        || ft::narrow_repair_pending(&db) || !ft::fallback::registry_valid(&db,&meta)
        || db.query_row("SELECT EXISTS(SELECT 1 FROM archive_sessions) OR EXISTS(SELECT 1 FROM doc_keys WHERE origin = 'archive')", [], |r|r.get::<_,bool>(0)).ok()?
    {return None;}
    // Only a verified live-only generation can migrate an obsolete archive
    // rule. Existing archive registrations need current evidence and re-sync.
    if let Some(old) = meta.fallback.as_mut() {
        let now = identity.as_ref()?;
        if old.archive_only_sessions != 0
            || old.archive_root != now.archive_root
            || !fallback?.available()
            || !matches!(
                old.rule_version.as_str(),
                "fallback-1" | ft::FALLBACK_RULE_VERSION
            )
        {
            return None;
        }
        if old.inventory_fingerprint != now.inventory_fingerprint {
            if !fallback?.verified_empty() {
                return None;
            }
            old.inventory_fingerprint
                .clone_from(&now.inventory_fingerprint);
        }
        old.rule_version = now.rule_version.into();
        let bytes = serde_json::to_string(old).ok()?;
        if db
            .execute("UPDATE meta SET value=?1 WHERE key='fallback'", [bytes])
            .ok()?
            != 1
        {
            return None;
        }
    }
    let before = revision::physical(cfg, src)?;
    if !ft::selection_matches(&meta, src) {
        if meta.watermark.get("selection_sha256").is_some()
            || src.storage.is_some()
            || src.db.is_some()
        {
            return None;
        }
        match src.kind {
            SourceKind::Opencode => opencode_matches(&meta, src)?,
            SourceKind::Codex => {
                codex_matches(&db, &meta, src, redact)?;
                meta.watermark["codex_titles_checked"] = json!(1);
            }
            _ => return None,
        }
        meta.watermark["selection_sha256"] = serde_json::Value::String(ft::selection_digest(src)?);
        if db
            .execute(
                "UPDATE meta SET value=?1 WHERE key='watermark'",
                [meta.watermark.to_string()],
            )
            .ok()?
            != 1
        {
            return None;
        }
    }
    if !cfg.still_current()
        || revision::physical(cfg, src)? != before
        || rebuild_reason(Some(&meta), src, identity.as_ref(), redact).is_some()
    {
        return None;
    }
    db.commit().ok()?;
    cost::counter("index.certified_existing_rows", meta.rows);
    Some(meta)
}
