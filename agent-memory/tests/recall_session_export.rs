//! P1 session export / restore and source-confirmed freshness, on synthetic
//! OpenCode V2 fixtures only.

#[test]
fn stale_live_index_cannot_republish_deleted_or_revoked_data() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let out = env.root("out-stale").join("session.json");
    let export = || export_session(&config, source, "ses_x", &options(&out, false));
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute("UPDATE session_message SET data='{}' WHERE id='sm-u'", [])
        .unwrap();
    assert!(export().is_err());
    assert!(!out.exists());
    conn.execute(
        "UPDATE session_message SET data=?1 WHERE id='sm-u'",
        [json!({"text":"questionneedle"}).to_string()],
    )
    .unwrap();
    assert!(export().is_ok());
    std::fs::remove_file(&out).unwrap();
    let original = std::fs::read(&fixture.config).unwrap();
    let mut policy: Value = serde_json::from_slice(&original).unwrap();
    policy["sources"][0]["enabled"] = json!(false);
    std::fs::write(&fixture.config, policy.to_string()).unwrap();
    assert!(export().is_err());
    assert!(!out.exists());
    std::fs::write(&fixture.config, original).unwrap();
    conn.execute("DELETE FROM session_message WHERE id='sm-u'", [])
        .unwrap();
    assert!(export().is_err());
    assert!(!out.exists());
}

mod support;

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::freshness;
use agent_memory::recall::fulltext::index_path;
#[allow(unused_imports)]
use agent_memory::recall::fulltext::IndexMeta;
use agent_memory::session_export::{
    export_session, resolve_source, restore_session, ExportFormat, ExportMode, ExportOptions,
    RestoreOptions,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use support::TestEnv;

struct Fixture {
    db: PathBuf,
    config: PathBuf,
    cache: PathBuf,
}

impl Fixture {
    fn new(env: &TestEnv, with_tool: bool) -> Self {
        let root = env.root(if with_tool {
            "session-export-tool"
        } else {
            "session-export-chat"
        });
        let db = root.join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(support::V2_SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_part (
                 message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT,
                 PRIMARY KEY (message_id, session_id, ordinal, type)
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES ('ses_x', 'Export session', 'C:/work', 1000, 5000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-u', 'ses_x', 1, 'user', 1100, ?1)",
            params![json!({"text": "questionneedle"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-a', 'ses_x', 2, 'assistant', 1200, ?1)",
            params![json!({"content": []}).to_string()],
        )
        .unwrap();
        for (ordinal, kind, call_id, created, data) in [
            (
                0,
                "text",
                None::<&str>,
                1300,
                json!({"type":"text","text":"answerneedle"}),
            ),
            (
                1,
                "reasoning",
                None::<&str>,
                1400,
                json!({"type":"reasoning","text":"thinkneedle"}),
            ),
        ] {
            conn.execute(
                "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
                 VALUES ('sm-a', 'ses_x', ?1, ?2, ?3, ?4, ?4, ?5)",
                params![ordinal, kind, call_id, created, data.to_string()],
            )
            .unwrap();
        }
        let base = chrono::Utc::now().timestamp_millis() - 5_000;
        conn.execute(
            "UPDATE session_v2 SET time_created=time_created+?1, time_updated=time_updated+?1",
            [base],
        )
        .unwrap();
        conn.execute(
            "UPDATE session_message SET time_created=time_created+?1",
            [base],
        )
        .unwrap();
        conn.execute(
            "UPDATE session_part SET time_created=time_created+?1, time_updated=time_updated+?1",
            [base],
        )
        .unwrap();
        if with_tool {
            conn.execute(
                "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
                 VALUES ('sm-a', 'ses_x', 2, 'tool', 'call_1', 1500, 1500, ?1)",
                params![json!({
                    "type":"tool","id":"call_1","name":"shell",
                    "state":{"status":"completed","input":{"command":"echo toolneedle"},
                             "output":"tooloutputneedle"}
                })
                .to_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE session_part SET time_created=time_created+?1, time_updated=time_updated+?1 \
                 WHERE message_id='sm-a' AND ordinal=2 AND type='tool'",
                [base],
            )
            .unwrap();
        }
        drop(conn);
        let cache = env.root(if with_tool {
            "session-export-cache-tool"
        } else {
            "session-export-cache-chat"
        });
        let config = env.write_json(
            if with_tool {
                "session-export-tool.json"
            } else {
                "session-export-chat.json"
            },
            &json!({
                "version": 2,
                "sources": [env.opencode_source("oc", &root)],
                "source_order": ["oc"],
                "interpreter": {"kb": {"command": "C:/python/python.exe"}},
                "domain": "default",
                "cache_root": cache.to_string_lossy(),
                "telemetry": {"enabled": false},
                "freshness": {"min_kind_rows": 1, "established_days": 0},
            }),
        );
        Fixture { db, config, cache }
    }
}

fn options(out: &Path, live: bool) -> ExportOptions {
    ExportOptions {
        mode: if live {
            ExportMode::Live
        } else {
            ExportMode::Index
        },
        format: ExportFormat::Am,
        out: Some(out.to_path_buf()),
        stream: false,
        raw_parts: true,
        max_part_bytes: 64 * 1024 * 1024,
        include_blobs: false,
        allow_lossy_import: false,
    }
}

#[test]
fn live_export_merges_sidecar_parts_and_hashes_every_row() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-live").join("session.json");
    let report = export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    assert_eq!(report.mode, "live");
    assert_eq!(report.messages, 2);
    assert_eq!(report.parts, 3, "{report:?}");

    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["schema"], "agent-memory/session-export@1");
    assert_eq!(value["completeness"]["mode"], "live");
    assert_eq!(value["completeness"]["byte_exact"], true);
    assert_eq!(value["integrity"]["complete"], true);
    assert_eq!(value["counts"]["messages"], 2);
    assert_eq!(value["counts"]["parts"], 3);
    let messages = value["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["id"] == "sm-a")
        .unwrap();
    let parts = assistant["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    let tool = parts.iter().find(|part| part["type"] == "tool").unwrap();
    assert_eq!(tool["data"]["state"]["output"], "tooloutputneedle");
    assert!(tool["data_raw"].is_string());
    // The sidecar row hash is over the original bytes.
    let conn = Connection::open(&fixture.db).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT data FROM session_part WHERE message_id='sm-a' AND ordinal=2 AND type='tool'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        tool["data_sha256"],
        agent_memory::recall::hash::sha256_hex(raw.as_bytes())
    );
}

#[test]
fn index_export_is_lossy_and_keeps_all_three_channels() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let report =
        agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    assert_eq!(report[0].status, "built", "{report:?}");
    let out = env.root("out-index").join("session.json");
    let report = export_session(&config, source, "ses_x", &options(&out, false)).unwrap();
    assert_eq!(report.mode, "index");
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["completeness"]["mode"], "index");
    assert_eq!(value["completeness"]["level"], "lossy");
    let kinds: Vec<&str> = value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter_map(|part| part["type"].as_str())
        .collect();
    assert!(kinds.contains(&"text"));
    assert!(kinds.contains(&"tool"));
    assert!(kinds.contains(&"reasoning"));
    // The two tool units merge into one exported part.
    let tool_parts: Vec<&Value> = value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter(|part| part["type"] == "tool")
        .collect();
    assert_eq!(tool_parts.len(), 1);
}

#[test]
fn restore_to_a_copy_is_byte_exact_and_refuses_the_live_source() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-restore").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();

    let target = env.root("restore-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out.clone(),
        target: target.clone(),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.byte_exact, "{report:?}");
    assert_eq!(report.parts, 3);
    let conn = Connection::open(&target).unwrap();
    let parts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_part WHERE message_id='sm-a' AND session_id='ses_x'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parts, 3);
    let text: String = conn
        .query_row(
            "SELECT data FROM session_part WHERE message_id='sm-a' AND ordinal=0 AND type='text'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(text.contains("answerneedle"));

    // A configured live source (and its canonical path) is always refused.
    let blocked = RestoreOptions {
        target: fixture.db.clone(),
        ..restore.clone()
    };
    let error = restore_session(&config, source, &blocked).unwrap_err();
    assert_eq!(error.code, "TARGET_IS_CONFIGURED_SOURCE", "{error}");
}

/// F1 end to end: a restore whose target is spelled through a junction opens
/// SQLite on the junction's resolved PHYSICAL file — the approved spelling,
/// never the caller's raw one — and the restored session is readable at the
/// physical location afterwards.
#[test]
fn restore_through_a_junction_spelling_writes_the_physical_target() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-junction").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();

    let real = env.root("junction-real");
    let alias = env.root("junction-alias");
    let link = alias.join("link");
    #[cfg(windows)]
    let created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &real.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J")
        .success();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&real, &link).is_ok();
    if !created {
        // The platform refused the link; the invariant is untestable here.
        return;
    }
    // The restore target is spelled THROUGH the junction.
    let target = link.join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out.clone(),
        target: target.clone(),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.byte_exact, "{report:?}");
    assert_eq!(report.parts, 3);

    // The rows live at the junction's physical target.
    let physical = real.join("copy.db");
    assert!(
        physical.is_file(),
        "the target resolves to the real directory"
    );
    let conn = Connection::open(&physical).unwrap();
    let parts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_part WHERE message_id='sm-a' AND session_id='ses_x'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parts, 3);
}

/// F1 end to end: a restore target spelled `junction\..\copy.db`, where the
/// lexical `..` fold points at a DIFFERENT directory than the filesystem's
/// own resolution, is probed (existence, link count, sidecars, pre-open
/// identity) and written at the PHYSICAL copy. The lexically-folded spelling
/// never receives bytes; a hardlinked physical copy and a physical copy
/// inside a configured source root are refused through the same spelling.
#[test]
fn restore_through_a_junction_parent_hop_probes_the_physical_copy() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-hop").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();

    let real = env.root("junction-real");
    let alias = env.root("junction-alias");
    let link = alias.join("link");
    #[cfg(windows)]
    let created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &real.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J")
        .success();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&real, &link).is_ok();
    if !created {
        return;
    }

    // The filesystem resolves `link/..` to the junction TARGET's parent
    // (the env base), so the PHYSICAL copy exists there; the lexically-folded
    // spelling (junction-alias\copy.db) never does.
    let physical_dir = real
        .parent()
        .expect("the junction target has a parent")
        .to_path_buf();
    let target = link.join("..").join("copy.db");
    std::fs::copy(&fixture.db, physical_dir.join("copy.db")).unwrap();
    assert!(
        !alias.join("copy.db").exists(),
        "the fold spelling is empty"
    );
    let restore = RestoreOptions {
        from: out.clone(),
        target: target.clone(),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.byte_exact, "{report:?}");
    // The rows live at the PHYSICAL copy, and the folded spelling still has
    // no file at all.
    let conn = Connection::open(physical_dir.join("copy.db")).unwrap();
    let parts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_part WHERE message_id='sm-a' AND session_id='ses_x'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parts, 3);
    assert!(
        !alias.join("copy.db").exists(),
        "the lexically-folded spelling must never receive the restore"
    );

    // A hardlinked physical copy is refused through the very same spelling:
    // the link-count probe runs on the resolved physical file.
    let hard = physical_dir.join("hard.db");
    std::fs::copy(&fixture.db, &hard).unwrap();
    match std::fs::hard_link(&hard, physical_dir.join("hard-second.db")) {
        Ok(()) => {
            let hard_restore = RestoreOptions {
                target: link.join("..").join("hard.db"),
                ..restore.clone()
            };
            let error = restore_session(&config, source, &hard_restore).unwrap_err();
            assert_eq!(error.code, "TARGET_HARDLINKED", "{error}");
            let _ = fs::remove_file(physical_dir.join("hard-second.db"));
        }
        Err(_) => {}
    }

    // A physical copy INSIDE the configured source root is refused: the
    // guard judges the junction's resolved physical location.
    let into_source = alias.join("into-source");
    #[cfg(windows)]
    let made = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &into_source.to_string_lossy(),
            &fixture.db.parent().unwrap().to_string_lossy(),
        ])
        .status()
        .expect("mklink /J")
        .success();
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(fixture.db.parent().unwrap(), &into_source).is_ok();
    if made {
        let source_copy = into_source.join("alias-copy.db");
        std::fs::copy(&fixture.db, source_copy).unwrap();
        let source_restore = RestoreOptions {
            target: into_source.join("alias-copy.db"),
            ..restore.clone()
        };
        let error = restore_session(&config, source, &source_restore).unwrap_err();
        assert_eq!(error.code, "TARGET_IS_CONFIGURED_SOURCE", "{error}");
    }
}

#[test]
fn restore_refuses_a_target_with_a_live_sidecar_including_a_journal() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-sidecar").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();

    // `-journal` is part of the same refusal set as WAL/SHM: a hot rollback
    // journal means the target has an unfinished transaction or an attached
    // writer, and restoring over it would discard the journal's frames.
    let mut restore = RestoreOptions {
        from: out.clone(),
        target: env.root("restore-journal").join("copy.db"),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    std::fs::copy(&fixture.db, &restore.target).unwrap();
    std::fs::write(
        env.root("restore-journal").join("copy.db-journal"),
        b"hot journal bytes",
    )
    .unwrap();
    let error = restore_session(&config, source, &restore).unwrap_err();
    assert_eq!(error.code, "TARGET_BUSY", "{error}");
    assert!(
        restore.target.is_file(),
        "a refused restore never deletes the target"
    );

    // Any `-shm` means another connection is attached, even when the WAL is
    // empty.
    restore.target = env.root("restore-shm").join("copy.db");
    std::fs::copy(&fixture.db, &restore.target).unwrap();
    std::fs::write(env.root("restore-shm").join("copy.db-shm"), b"shm").unwrap();
    let error = restore_session(&config, source, &restore).unwrap_err();
    assert_eq!(error.code, "TARGET_BUSY", "{error}");

    // A non-empty WAL refuses even under --allow-live: the flag accepts
    // live-write semantics, not an attached writer.
    restore.target = env.root("restore-wal-live").join("copy.db");
    std::fs::copy(&fixture.db, &restore.target).unwrap();
    std::fs::write(
        env.root("restore-wal-live").join("copy.db-wal"),
        b"wal frames",
    )
    .unwrap();
    let live = RestoreOptions {
        allow_live: true,
        understand_live: true,
        ..restore.clone()
    };
    let error = restore_session(&config, source, &live).unwrap_err();
    assert_eq!(error.code, "TARGET_BUSY", "{error}");

    // A cleanly closed database (no sidecars, or an empty WAL only) still
    // restores — the refusal is about live state, not about residue bytes.
    restore.target = env.root("restore-clean-wal").join("copy.db");
    std::fs::copy(&fixture.db, &restore.target).unwrap();
    std::fs::write(env.root("restore-clean-wal").join("copy.db-wal"), b"").unwrap();
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.ok, "{report:?}");
}

#[test]
fn freshness_confirms_source_rows_missing_from_the_index() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let cache_root = fixture.cache.clone();
    let path = index_path(&cache_root, "oc");
    // Simulate the carrier-switch bug: text is indexed, tool rows are gone.
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "DELETE FROM doc_keys WHERE kind IN ('tool_input','tool_output')",
        [],
    )
    .unwrap();
    drop(conn);
    let (status, code, value) = freshness::health_report(&config, source, &path);
    assert_eq!(status, "stale", "{value}");
    assert_eq!(code, 8);
    assert!(value["stale_kinds"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "tool_input"));
    assert!(
        value["kinds"]["tool_input"]["affected_sessions"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{value}"
    );
    assert_eq!(value["kinds"]["tool_input"]["confirmed"], true);
    assert_eq!(
        value["kinds"]["tool_input"].get("source_lag_seconds"),
        Some(&Value::Null)
    );

    // A pure-chat corpus has no source tool rows and must not be confirmed.
    let chat = Fixture::new(&env, false);
    let config = load_config(&chat.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let path = index_path(&chat.cache, "oc");
    let (status, code, value) = freshness::health_report(&config, source, &path);
    assert_eq!(status, "ok", "{value}");
    assert_eq!(code, 0);
    assert_eq!(
        value["kinds"]["tool_input"].get("source_lag_seconds"),
        Some(&Value::Null)
    );
    assert!(
        value["stale_kinds"].as_array().unwrap().is_empty(),
        "{value}"
    );
}

#[test]
fn source_lag_distinguishes_live_clocks_from_index_and_search_snapshot() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let base = chrono::Utc::now().timestamp_millis() - 15 * 86_400_000;
    let db = Connection::open(&fixture.db).unwrap();
    db.execute("UPDATE session_message SET time_created=?1", [base])
        .unwrap();
    db.execute("UPDATE session_part SET time_created=?1", [base])
        .unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let path = index_path(&fixture.cache, "oc");
    let before = fs::read(&path).unwrap();
    // The added message also grows the file on filesystems with coarse mtimes.
    db.execute(
        "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
         VALUES ('new', 'ses_x', 3, 'user', ?1, ?2)",
        params![base + 707_999, json!({"text":"x".repeat(8192)}).to_string()],
    )
    .unwrap();
    let (status, code, value) = freshness::health_report(&config, source, &path);
    assert_eq!((status.as_str(), code), ("ok", 0), "{value}");
    let text = &value["kinds"]["text"];
    assert_eq!(text["evidence"], "file_stamp");
    assert_eq!(text["confirmed"], false);
    assert_eq!(text["lag_seconds"], 0);
    assert_eq!(text["source_lag_seconds"], 707);
    assert_eq!(value["stale_kinds"], json!([]));
    let coverage =
        agent_memory::recall::fulltext::coverage::source_coverage(&config, source).unwrap();
    assert_eq!(coverage["kinds"]["text"]["evidence"], "file_stamp");
    assert_eq!(coverage["kinds"]["text"]["source_lag_seconds"], 0);

    db.execute(
        "UPDATE session_message SET time_created=?1 WHERE id='new'",
        [base + 346 * 3_600_000],
    )
    .unwrap();
    drop(db);
    let (status, code, value) = freshness::health_report(&config, source, &path);
    assert_eq!((status.as_str(), code), ("stale", 8), "{value}");
    let text = &value["kinds"]["text"];
    assert_eq!(text["reason"], "source_lag");
    assert_eq!(text["lag_seconds"], 0);
    assert_eq!(text["source_lag_seconds"], 346 * 3600);
    assert_eq!(value["stale_kinds"], json!(["text"]));
    assert!(fs::read(&path).unwrap() == before);

    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let (status, code, value) = freshness::health_report(&config, source, &path);
    assert_eq!((status.as_str(), code), ("ok", 0), "{value}");
    assert_eq!(value["kinds"]["text"]["source_lag_seconds"], 0);
    assert_eq!(value["kinds"]["reasoning"]["lag_seconds"], 346 * 3600);
    assert_eq!(value["kinds"]["reasoning"]["source_lag_seconds"], 0);
}

#[test]
fn source_lag_is_null_when_the_configured_probe_budget_is_exhausted() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    Connection::open(&fixture.db)
        .unwrap()
        .execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, time_created, data)
             SELECT message_id, session_id, 3, type, time_created + 694000, data
             FROM session_part WHERE type='reasoning'",
            [],
        )
        .unwrap();
    let mut settings: Value = serde_json::from_slice(&fs::read(&fixture.config).unwrap()).unwrap();
    for rows in [1, 2] {
        settings["freshness"]["probe_max_rows"] = json!(rows);
        settings["freshness"]["probe_max_ms"] = json!(5000);
        let path = env.write_json("budget.json", &settings);
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-memory"))
            .args(["index-health", "--config"])
            .arg(path)
            .args(["--source", "oc", "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(8), "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["thresholds"]["probe_max_rows"], rows);
        assert_eq!(value["thresholds"]["probe_max_ms"], 5000);
        let reasoning = &value["kinds"]["reasoning"];
        if rows == 1 {
            assert_eq!(value["status"], "probe_budget_exceeded", "{value}");
            assert_eq!(value["stale_kinds"], json!([]));
            assert_eq!(reasoning["reason"], "probe_budget_exceeded");
            assert_eq!(reasoning.get("source_lag_seconds"), Some(&Value::Null));
        } else {
            assert_eq!(value["status"], "stale", "{value}");
            assert_eq!(value["stale_kinds"], json!(["reasoning"]));
            assert_eq!(reasoning["reason"], "source_sessions_missing_kind");
            assert_eq!(reasoning["source_lag_seconds"], 694);
        }
    }
}

#[test]
fn ndjson_export_has_header_footer_and_is_complete() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-stream").join("session.ndjson");
    let mut opts = options(&out, true);
    opts.stream = true;
    export_session(&config, source, "ses_x", &opts).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 3, "{text}");
    let header: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(header["record"], "header");
    let footer: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(footer["record"], "footer");
    assert_eq!(footer["complete"], true);
    assert_eq!(footer["integrity"]["complete"], true);
}

#[test]
fn index_health_cli_reports_confirmed_stale_with_exit_8() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "DELETE FROM doc_keys WHERE kind IN ('tool_input','tool_output')",
        [],
    )
    .unwrap();
    drop(conn);
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["index-health", "--config"])
        .arg(&fixture.config)
        .args(["--source", "oc", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "stale", "{value}");
    assert_eq!(value["projector"]["matches"], true);
}

#[test]
fn session_cli_exports_and_refuses_the_live_target() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let out = env.root("cli-export").join("session.json");
    let export = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["session", "export", "--config"])
        .arg(&fixture.config)
        .args([
            "--source",
            "oc",
            "--session",
            "ses_x",
            "--raw-parts",
            "--out",
        ])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(export.status.code(), Some(0), "{export:?}");
    assert!(out.is_file());
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["completeness"]["byte_exact"], true);

    let target = env.root("cli-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["session", "restore", "--config"])
        .arg(&fixture.config)
        .args(["--source", "oc", "--from"])
        .arg(&out)
        .arg("--target")
        .arg(&target)
        .args(["--replace", "--verify"])
        .output()
        .unwrap();
    assert_eq!(restore.status.code(), Some(0), "{restore:?}");
    let value: Value = serde_json::from_slice(&restore.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["verified"], true);

    let blocked = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["session", "restore", "--config"])
        .arg(&fixture.config)
        .args(["--source", "oc", "--from"])
        .arg(&out)
        .arg("--target")
        .arg(&fixture.db)
        .args(["--replace"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(5), "{blocked:?}");
    let value: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(value["code"], "TARGET_IS_CONFIGURED_SOURCE");
}

#[test]
fn rebuild_on_a_frozen_fixture_is_idempotent() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let digest = || {
        serde_json::to_value(
            agent_memory::recall::fulltext::digest::digest_sources(&config, Some("oc"))
                .into_iter()
                .next()
                .unwrap(),
        )
        .unwrap()
    };
    let first =
        agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), true).unwrap();
    let d1 = digest();
    let second =
        agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), true).unwrap();
    let d2 = digest();
    assert_eq!(first[0].rows, second[0].rows);
    assert_eq!(d1, d2, "frozen fixture rebuild must be deterministic");
    assert_eq!(d1["status"], "ready");
}

#[test]
fn opencode_json_export_carries_agent_model_time_and_content() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("out-opencode").join("session.json");
    let mut opts = options(&out, true);
    opts.format = ExportFormat::OpencodeJson;
    opts.allow_lossy_import = true;
    export_session(&config, source, "ses_x", &opts).unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["info"]["id"], "ses_x");
    assert!(value["info"]["agent"].is_string());
    assert!(value["info"]["model"]["providerID"].is_string());
    let messages = value["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["type"] == "assistant").unwrap();
    assert!(assistant["agent"].is_string());
    assert!(assistant["model"]["id"].is_string());
    for key in ["created", "firstToken", "streamed", "completed"] {
        assert!(assistant["time"].get(key).is_some(), "missing {key}");
    }
    assert_eq!(assistant["content"].as_array().unwrap().len(), 3);
}

#[test]
fn export_refuses_the_live_source_and_hardlink_aliases() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let conn = Connection::open(&fixture.db).unwrap();
    let before: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_message", [], |row| row.get(0))
        .unwrap();
    drop(conn);

    let mut opts = options(&fixture.db, true);
    let error = export_session(&config, source, "ses_x", &opts).unwrap_err();
    assert_eq!(error.code, "EXPORT_PATH_IN_SOURCE", "{error}");

    let alias = env.root("alias").join("opencode-alias.db");
    std::fs::hard_link(&fixture.db, &alias).unwrap();
    opts.out = Some(alias.clone());
    let error = export_session(&config, source, "ses_x", &opts).unwrap_err();
    assert_eq!(error.code, "EXPORT_PATH_IN_SOURCE", "{error}");
    assert!(fixture.db.is_file());
    let conn = Connection::open(&fixture.db).unwrap();
    let after: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_message", [], |row| row.get(0))
        .unwrap();
    assert_eq!(before, after);

    // A relative path is resolved before comparison; an existing file there is
    // rejected by identity, not by a string prefix.
    let out = env.root("out-relative").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    let alias_target = env.root("restore-alias").join("copy.db");
    std::fs::copy(&fixture.db, &alias_target).unwrap();
    let hard = env.root("restore-alias").join("hard.db");
    std::fs::hard_link(&fixture.db, &hard).unwrap();
    let restore = RestoreOptions {
        from: out,
        target: hard,
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: false,
        repair_parts: false,
    };
    let error = restore_session(&config, source, &restore).unwrap_err();
    assert_eq!(error.code, "TARGET_IS_CONFIGURED_SOURCE", "{error}");
}

#[test]
fn restore_rejects_tampered_payloads_before_writing() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("tamper-export").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    let original: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let target = env.root("tamper-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let conn = Connection::open(&target).unwrap();
    let before: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_message", [], |row| row.get(0))
        .unwrap();
    drop(conn);

    for mutate in [
        |value: &mut Value| {
            value.as_object_mut().unwrap().remove("messages");
        },
        |value: &mut Value| {
            value["integrity"]["messages_sha256"] = json!("0");
        },
        |value: &mut Value| {
            value["counts"]["messages"] = json!(0);
        },
    ] {
        let mut tampered = original.clone();
        mutate(&mut tampered);
        let path = env.root("tamper-export").join("tampered.json");
        std::fs::write(&path, tampered.to_string()).unwrap();
        let restore = RestoreOptions {
            from: path,
            target: target.clone(),
            session_id: Some("ses_x".into()),
            project_id: None,
            replace: true,
            allow_live: false,
            understand_live: false,
            verify: true,
            repair_parts: false,
        };
        let error = restore_session(&config, source, &restore).unwrap_err();
        assert!(
            matches!(error.code, "INVALID_EXPORT" | "INCOMPLETE_EXPORT"),
            "{error}"
        );
        let conn = Connection::open(&target).unwrap();
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_message", [], |row| row.get(0))
            .unwrap();
        assert_eq!(before, after, "tampered restore must not commit");
    }
}

#[test]
fn ndjson_multi_message_round_trip_uses_one_line_per_message() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("ndjson-round").join("session.ndjson");
    let mut opts = options(&out, true);
    opts.stream = true;
    export_session(&config, source, "ses_x", &opts).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let message_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("\"record\":\"message\""))
        .collect();
    assert_eq!(message_lines.len(), 2);
    for line in &message_lines {
        let _: Value = serde_json::from_str(line).unwrap();
    }

    let target = env.root("ndjson-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out,
        target,
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.verified, "{report:?}");
    assert_eq!(report.messages, 2);
}

#[test]
fn index_export_preserves_type_text_and_truncation_marker() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "UPDATE doc_keys SET truncated = 1 WHERE kind = 'tool_output'",
        [],
    )
    .unwrap();
    drop(conn);
    let out = env.root("index-trunc").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, false)).unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["completeness"]["level"], "truncated");
    let messages = value["messages"].as_array().unwrap();
    let user = messages
        .iter()
        .find(|message| message["type"] == "user")
        .unwrap();
    assert_eq!(user["text"], "questionneedle");
    let tool = messages
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["truncated"], true);
    assert!(tool["data"].is_null());
}

#[test]
fn a_tool_with_only_input_does_not_confirm_output_stale() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, false);
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
         VALUES ('sm-a', 'ses_x', 2, 'tool', 'call_1', ?1, ?1, ?2)",
        rusqlite::params![
            chrono::Utc::now().timestamp_millis() - 1_000,
            json!({"type":"tool","id":"call_1","name":"read",
                   "state":{"status":"completed","input":{"path":"a.md"}}})
            .to_string()
        ],
    )
    .unwrap();
    drop(conn);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let path = index_path(&fixture.cache, "oc");
    let conn = Connection::open(&path).unwrap();
    conn.execute("DELETE FROM doc_keys WHERE kind='tool_input'", [])
        .unwrap();
    drop(conn);
    let (status, _, value) = freshness::health_report(&config, source, &path);
    assert_eq!(status, "stale", "{value}");
    assert_eq!(value["kinds"]["tool_input"]["confirmed"], true);
    assert_ne!(value["kinds"]["tool_output"]["source_rows"], 1, "{value}");
    assert_ne!(value["kinds"]["tool_output"]["confirmed"], true, "{value}");
}

#[test]
fn index_health_refuses_a_projector_mismatch() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "UPDATE meta SET value='projector-old' WHERE key='projector_version'",
        [],
    )
    .unwrap();
    drop(conn);
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["index-health", "--config"])
        .arg(&fixture.config)
        .args(["--source", "oc", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "migrated_only");
}

#[test]
fn the_library_index_entry_is_locked_against_a_second_writer() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    std::fs::create_dir_all(&fixture.cache).unwrap();
    let lock = fixture.cache.join("index.lock");
    std::fs::write(&lock, b"other").unwrap();
    let reports =
        agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    assert_eq!(reports[0].status, "failed", "{reports:?}");
    assert_eq!(reports[0].reason.as_deref(), Some("INDEX_WRITER_BUSY"));
    std::fs::remove_file(&lock).unwrap();
}

#[test]
fn raw_export_hashes_the_source_bytes_and_merges_mixed_carriers() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let conn = Connection::open(&fixture.db).unwrap();
    // Non-canonical JSON: whitespace and reverse key order. The raw bytes are
    // what `data_sha256` must cover and what a raw restore must reproduce.
    let raw = "{ \"state\": {\"output\": \"rawoutputneedle\", \"input\": {\"command\": \"echo toolneedle\"}, \"status\": \"completed\"}, \"name\": \"shell\", \"type\": \"tool\", \"id\": \"call_1\" }";
    conn.execute(
        "UPDATE session_part SET data = ?1 WHERE message_id='sm-a' AND ordinal=2 AND type='tool'",
        [raw],
    )
    .unwrap();
    // Mixed carrier: inline has one text, sidecar has a different ordinal.
    conn.execute(
        "DELETE FROM session_part WHERE message_id='sm-a' AND ordinal=0 AND type='text'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_message SET data = '{\"content\":[{\"type\":\"text\",\"text\":\"inlineonlyneedle\"}]}' WHERE id='sm-a'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
         VALUES ('sm-a', 'ses_x', 5, 'text', NULL, ?1, ?1, ?2)",
        rusqlite::params![
            chrono::Utc::now().timestamp_millis() - 1_000,
            json!({"type":"text","text":"sideonlyneedle"}).to_string()
        ],
    )
    .unwrap();
    drop(conn);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("raw-mixed").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let assistant = value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["id"] == "sm-a")
        .unwrap();
    let texts: Vec<&str> = assistant["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|part| part["data"]["text"].as_str())
        .collect();
    assert!(texts.contains(&"inlineonlyneedle"), "{assistant}");
    assert!(texts.contains(&"sideonlyneedle"), "{assistant}");
    let tool = assistant["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["data_raw"], raw);
    assert_eq!(
        tool["data_sha256"],
        agent_memory::recall::hash::sha256_hex(raw.as_bytes())
    );

    let target = env.root("raw-mixed-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out,
        target,
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.verified);
    // The inline part is re-encoded, so the export is not byte-exact overall;
    // the raw carrier rows themselves still round-trip byte for byte.
    assert_eq!(value["completeness"]["byte_exact"], false);
    assert!(report.byte_exact);
}

#[test]
fn duplicate_part_identity_aborts_the_export() {
    let env = TestEnv::new();
    let root = env.root("export-duplicate");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_part (
             message_id TEXT NOT NULL, session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
             time_created INTEGER, time_updated INTEGER, data TEXT
         );
         INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES ('ses_dup', 'Dup', 'C:/work', 1000, 3000);
         INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-a', 'ses_dup', 1, 'assistant', 1100, '{\"content\":[]}');",
    )
    .unwrap();
    for text in ["dupone", "duptwo"] {
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
             VALUES ('sm-a', 'ses_dup', 0, 'text', NULL, 1200, 1200, ?1)",
            rusqlite::params![json!({"type":"text","text":text}).to_string()],
        )
        .unwrap();
    }
    drop(conn);
    let cache = env.root("export-duplicate-cache");
    let config_path = env.write_json(
        "export-duplicate.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": cache.to_string_lossy(),
            "telemetry": {"enabled": false},
        }),
    );
    let config = load_config(&config_path).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("export-duplicate-out").join("session.json");
    let error = export_session(&config, source, "ses_dup", &options(&out, true)).unwrap_err();
    assert_eq!(error.code, "DUPLICATE_PART_IDENTITY", "{error}");
    assert!(!out.exists());
}

#[test]
fn repair_parts_fills_imported_messages_and_fails_on_missing_messages() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("repair-export").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    let target = env.root("repair-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let conn = Connection::open(&target).unwrap();
    conn.execute("DELETE FROM session_part", []).unwrap();
    drop(conn);
    let repair = RestoreOptions {
        from: out.clone(),
        target: target.clone(),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: false,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: true,
    };
    let report = restore_session(&config, source, &repair).unwrap();
    assert!(report.verified);
    assert_eq!(report.parts, 3);
    let conn = Connection::open(&target).unwrap();
    let parts: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_part", [], |row| row.get(0))
        .unwrap();
    assert_eq!(parts, 3);
    conn.execute("DELETE FROM session_message WHERE id='sm-a'", [])
        .unwrap();
    drop(conn);
    let error = restore_session(&config, source, &repair).unwrap_err();
    assert_eq!(error.code, "REPAIR_TARGET_MESSAGE_MISSING");
    let conn = Connection::open(&target).unwrap();
    let parts_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_part", [], |row| row.get(0))
        .unwrap();
    assert_eq!(parts_after, 3, "failed repair must roll back");
}

#[test]
fn ndjson_without_a_footer_is_rejected() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("ndjson-cut").join("session.ndjson");
    let mut opts = options(&out, true);
    opts.stream = true;
    export_session(&config, source, "ses_x", &opts).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.pop();
    std::fs::write(&out, lines.join("\n") + "\n").unwrap();
    let target = env.root("ndjson-cut-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out,
        target,
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let error = restore_session(&config, source, &restore).unwrap_err();
    assert_eq!(error.code, "INCOMPLETE_EXPORT", "{error}");
}

#[test]
fn live_export_without_raw_is_semantic_not_exact() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("live-noraw").join("session.json");
    let mut opts = options(&out, true);
    opts.raw_parts = false;
    export_session(&config, source, "ses_x", &opts).unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(value["completeness"]["level"], "semantic");
    assert_eq!(value["completeness"]["byte_exact"], false);
    assert!(value["completeness"]["missing"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item == "part_data_raw"));
}

#[test]
fn index_tool_merge_keeps_truncated_null_and_recomputes_sha() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "UPDATE doc_keys SET truncated = 1 WHERE kind = 'tool_input'",
        [],
    )
    .unwrap();
    drop(conn);
    let out = env.root("index-tool-trunc").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, false)).unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let tool = value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["truncated"], true);
    assert!(tool["data"].is_null());
    assert_eq!(
        tool["data_sha256"],
        agent_memory::recall::hash::sha256_hex(b"null")
    );
}

#[test]
fn index_truncated_restores_as_sql_null() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "UPDATE doc_keys SET truncated=1 WHERE kind='tool_output'",
        [],
    )
    .unwrap();
    drop(conn);
    let out = env.root("index-null-restore").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, false)).unwrap();
    let target = env.root("index-null-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let restore = RestoreOptions {
        from: out,
        target: target.clone(),
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: true,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: false,
    };
    let report = restore_session(&config, source, &restore).unwrap();
    assert!(report.verified, "{report:?}");
    let conn = Connection::open(&target).unwrap();
    let is_null: i64 = conn
        .query_row(
            "SELECT data IS NULL FROM session_part WHERE message_id='sm-a' AND ordinal=2 AND type='tool'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(is_null, 1, "truncated body must be SQL NULL, not 'null'");
}

#[test]
fn repair_rejects_a_target_with_a_different_message_type() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("repair-type-export").join("session.json");
    export_session(&config, source, "ses_x", &options(&out, true)).unwrap();
    let target = env.root("repair-type-copy").join("copy.db");
    std::fs::copy(&fixture.db, &target).unwrap();
    let conn = Connection::open(&target).unwrap();
    conn.execute("UPDATE session_message SET type='user' WHERE id='sm-a'", [])
        .unwrap();
    drop(conn);
    let repair = RestoreOptions {
        from: out,
        target,
        session_id: Some("ses_x".into()),
        project_id: None,
        replace: false,
        allow_live: false,
        understand_live: false,
        verify: true,
        repair_parts: true,
    };
    let error = restore_session(&config, source, &repair).unwrap_err();
    assert_eq!(error.code, "REPAIR_TARGET_MESSAGE_MISMATCH", "{error}");
}

#[test]
fn index_health_treats_old_metadata_as_unavailable() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute_batch("ALTER TABLE doc_keys DROP COLUMN truncated;")
        .unwrap();
    drop(conn);
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["index-health", "--config"])
        .arg(&fixture.config)
        .args(["--source", "oc", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "metadata_unavailable");
}

#[test]
fn file_stamp_does_not_erase_confirmed_channel_evidence() {
    use agent_memory::recall::fulltext::freshness::{self, KindStat};
    let mut stats = std::collections::BTreeMap::new();
    stats.insert(
        "tool_input".to_string(),
        KindStat {
            rows: 1,
            newest_ts: 1,
            lag_seconds: 0,
            state: "stale".into(),
            reason: "source_sessions_missing_kind".into(),
            confirmed: true,
            evidence: "source_probe".into(),
            source_rows: Some(1),
            source_newest_ts: 1,
            affected_sessions: Some(1),
            sample_sessions: vec!["ses_x".into()],
            lag_only: false,
        },
    );
    stats.insert(
        "reasoning".to_string(),
        KindStat {
            rows: 1,
            newest_ts: 1,
            lag_seconds: 0,
            state: "unknown".into(),
            reason: "probe_budget_exceeded".into(),
            confirmed: false,
            evidence: "budget_exceeded".into(),
            source_rows: None,
            source_newest_ts: 0,
            affected_sessions: None,
            sample_sessions: Vec::new(),
            lag_only: false,
        },
    );
    freshness::apply_source_stale(&mut stats, Some(123));
    assert_eq!(stats["tool_input"].confirmed, true);
    assert_eq!(stats["tool_input"].reason, "source_sessions_missing_kind");
    assert_eq!(stats["reasoning"].reason, "probe_budget_exceeded");
}

#[test]
fn live_export_refuses_missing_message_or_part_bodies() {
    for (sql, code) in [
        (
            "UPDATE session_part SET data = NULL WHERE message_id='sm-a' AND ordinal=2 AND type='tool'",
            "PART_DATA_MISSING",
        ),
        (
            "UPDATE session_message SET data = NULL WHERE id='sm-a'",
            "MESSAGE_DATA_MISSING",
        ),
    ] {
        let env = TestEnv::new();
        let fixture = Fixture::new(&env, true);
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(sql, []).unwrap();
        drop(conn);
        let config = load_config(&fixture.config).unwrap();
        let source = resolve_source(&config, Some("oc")).unwrap();
        let out = env.root("live-missing").join("session.json");
        let error = export_session(&config, source, "ses_x", &options(&out, true)).unwrap_err();
        assert_eq!(error.code, code, "{error}");
        assert!(!out.exists());
    }
}

#[test]
fn confirmed_missing_identity_outranks_low_row_thresholds() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    // Keep a tool row in the index, but at the wrong source identity so the
    // source identity is missing. The row count stays below min_kind_rows=50
    // and established_days=3; the confirmed gap must still win.
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    conn.execute(
        "UPDATE doc_keys SET part_ordinal = 99 WHERE kind IN ('tool_input','tool_output')",
        [],
    )
    .unwrap();
    drop(conn);
    // Use the default thresholds (50 rows / 3 established days), not the
    // small test values, so the confirmed gap must outrank them.
    let mut defaults: Value =
        serde_json::from_slice(&std::fs::read(&fixture.config).unwrap()).unwrap();
    defaults.as_object_mut().unwrap().remove("freshness");
    let config_path = env.write_json("confirmed-default-config.json", &defaults);
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["index-health", "--config"])
        .arg(&config_path)
        .args(["--source", "oc", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "stale", "{value}");
    assert_eq!(value["kinds"]["tool_input"]["confirmed"], true, "{value}");
    assert!(
        value["kinds"]["tool_input"]["affected_sessions"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{value}"
    );
}

#[test]
fn sidecar_shape_probe_failure_never_exports_exact() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let conn = Connection::open(&fixture.db).unwrap();
    // The table still exists but no longer has the body column: the projected
    // export cannot treat this as "no sidecar" and claim exact.
    conn.execute("ALTER TABLE session_part DROP COLUMN data", [])
        .unwrap();
    drop(conn);
    let config = load_config(&fixture.config).unwrap();
    let source = resolve_source(&config, Some("oc")).unwrap();
    let out = env.root("probe-fail").join("session.json");
    let result = export_session(&config, source, "ses_x", &options(&out, true));
    assert!(result.is_err(), "{result:?}");
    assert!(
        !out.exists(),
        "a probe failure must not publish a complete file"
    );
}

#[test]
fn confirmed_missing_identity_outranks_a_missing_index_clock() {
    use std::process::Command;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, true);
    let config = load_config(&fixture.config).unwrap();
    agent_memory::recall::fulltext::build::index_all(&config, Some("oc"), false).unwrap();
    let conn = Connection::open(index_path(&fixture.cache, "oc")).unwrap();
    // The index keeps its rows but all timestamps are 0, and the tool rows
    // have a different identity from the source. The source-side missing
    // identity is confirmed; the missing clock must not mask it.
    conn.execute("UPDATE doc_keys SET ts = 0", []).unwrap();
    conn.execute(
        "UPDATE doc_keys SET part_ordinal = 99 WHERE kind IN ('tool_input','tool_output')",
        [],
    )
    .unwrap();
    drop(conn);
    let mut defaults: Value =
        serde_json::from_slice(&std::fs::read(&fixture.config).unwrap()).unwrap();
    defaults.as_object_mut().unwrap().remove("freshness");
    let config_path = env.write_json("missing-clock-config.json", &defaults);
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["index-health", "--config"])
        .arg(&config_path)
        .args(["--source", "oc", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "stale", "{value}");
    assert_eq!(value["kinds"]["tool_input"]["confirmed"], true, "{value}");
    assert!(
        value["kinds"]["tool_input"]["affected_sessions"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{value}"
    );
}
