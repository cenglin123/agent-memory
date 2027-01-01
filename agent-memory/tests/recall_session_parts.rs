//! OpenCode SQLite V2 side-table regressions, using only synthetic data.
//!
//! The fixture mirrors the shipped schema: `session_part` has no `id` column
//! and identifies a part by (message_id, session_id, ordinal, type).

#[test]
fn conflict_scan_cannot_republish_stale_or_revoked_opencode_turns() {
    use agent_memory::grounding::conflicts::scan_conflicts;
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content":[]}));
    let db = Connection::open(&fixture.db).unwrap();
    db.execute_batch(
        r#"UPDATE session_message SET data='{"text":"本地默认用 qwen3.5:9b 跑嵌入"}' WHERE id='sm-user';
        INSERT INTO session_v2(id,title,time_created,time_updated) VALUES ('other','second',7000,8000);
        INSERT INTO session_message(id,session_id,seq,type,time_created,data)
        VALUES ('other-user','other',1,'user',7000,'{"text":"不要用 qwen3.5:9b 了"}');"#
    ).unwrap();
    let mut config = load_config(&fixture.config).unwrap();
    config.cache_root = Some(env.root("conflict-cache").to_string_lossy().into_owned());
    index_all(&config, Some("oc"), false).unwrap();
    let scan = || scan_conflicts(&config, None, None);
    let fresh = scan();
    assert_eq!(fresh.pairs.len(), 1, "{fresh:?}");
    let original = std::fs::read(&fixture.config).unwrap();
    std::fs::remove_file(&fixture.config).unwrap();
    assert!(scan().pairs.is_empty());
    std::fs::write(&fixture.config, original).unwrap();
    assert_eq!(scan().pairs.len(), 1);
    db.execute(
        "UPDATE session_message SET data='{}' WHERE id='sm-user'",
        [],
    )
    .unwrap();
    let changed = scan();
    assert!(changed.pairs.is_empty(), "{changed:?}");
    assert_eq!(changed.sources[0].status, "partial");
}

mod support;

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use support::{configured, TestEnv};

const QUESTION: &str = "Synthetic question";
const FIRST: &str = "partfirstneedle ";
const SECOND: &str = "partsecondneedle";

struct Fixture {
    db: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn new(env: &TestEnv, assistant: Value) -> Self {
        let root = env.root("opencode-session-parts");
        let db = root.join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(support::V2_SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_part (
                 message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT,
                 PRIMARY KEY (message_id, session_id, ordinal, type)
             );
             CREATE INDEX session_part_by_message ON session_part(message_id, ordinal);
             INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
                 VALUES ('ses_parts', 'Synthetic session', 'C:/work', 1000, 3000);",
        )
        .unwrap();
        for (id, seq, role, data) in [
            ("sm-user", 1, "user", json!({"text": QUESTION})),
            ("sm-assistant", 2, "assistant", assistant),
        ] {
            conn.execute(
                "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
                 VALUES (?1, 'ses_parts', ?2, ?3, 1000 + ?2, ?4)",
                params![id, seq, role, data.to_string()],
            )
            .unwrap();
        }
        // Insert backwards, with ordinals that also sort backwards. Include a
        // non-text control and a mismatched session to catch broad joins.
        for (session, ordinal, kind, text) in [
            ("ses_parts", 1, "text", SECOND),
            ("ses_parts", 0, "text", FIRST),
            ("ses_parts", 0, "reasoning", "hiddenneedle"),
            ("other-session", 0, "text", "foreignneedle"),
        ] {
            let body = if kind == "reasoning" {
                json!({"type": "reasoning", "text": text})
            } else {
                json!({"type": "text", "text": text})
            };
            conn.execute(
                "INSERT INTO session_part
                     (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
                 VALUES ('sm-assistant', ?1, ?2, ?3, NULL, 2000, 2000, ?4)",
                params![session, ordinal, kind, body.to_string()],
            )
            .unwrap();
        }
        drop(conn);
        let config = configured(env, "session-parts", &root).config;
        Self { db, config }
    }

    fn tail(&self) -> Vec<Value> {
        let reply = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
            .args(["memory_recent", "--config"])
            .arg(&self.config)
            .args([
                "--request",
                r#"{"session_id":"ses_parts","tail_turns":2,"sources":["oc"]}"#,
            ])
            .output()
            .unwrap();
        assert!(reply.status.success(), "{:?}", reply);
        let envelope: Value = serde_json::from_slice(&reply.stdout).unwrap();
        assert_eq!(envelope["contract_version"], 4);
        envelope["sessions"][0]["tail"].as_array().unwrap().clone()
    }
}

#[test]
fn recent_restores_an_assistant_turn_in_ordinal_order() {
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content": []}));
    let tail = fixture.tail();
    assert_eq!(tail.len(), 2, "{tail:#?}");
    assert_eq!(tail[0]["role"], "user");
    assert_eq!(tail[0]["text"], QUESTION);
    assert_eq!(tail[1]["role"], "assistant");
    assert_eq!(tail[1]["text"], format!("{FIRST}\n\n{SECOND}"));

    let source = format!("sqlite:{}:ses_parts", fixture.db.display());
    let messages = agent_memory::providers::opencode::load_messages_sqlite(&source).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, format!("{FIRST}\n\n{SECOND}"));
}

#[test]
fn recent_drops_an_injected_parent_before_projecting_its_children() {
    let env = TestEnv::new();
    let fixture = Fixture::new(
        &env,
        json!({"origin":"system","content":[{"type":"text","text":"internal-example"}]}),
    );
    let tail = fixture.tail();
    assert_eq!(tail.len(), 1, "{tail:#?}");
    assert_eq!(tail[0]["text"], QUESTION);
    let source = format!("sqlite:{}:ses_parts", fixture.db.display());
    let messages = agent_memory::providers::opencode::load_messages_sqlite(&source).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, QUESTION);
}

#[test]
fn recent_drops_conflicting_text_coordinates_and_keeps_the_next_ref() {
    use agent_memory::recall::read::{memory_read, ReadRequest};
    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content": []}));
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute_batch(
        "ALTER TABLE session_part RENAME TO prior;
         CREATE TABLE session_part AS SELECT * FROM prior;
         INSERT INTO session_part SELECT * FROM prior
         WHERE session_id='ses_parts' AND ordinal=0 AND type='text';",
    )
    .unwrap();
    drop(conn);
    let tail = fixture.tail();
    assert_eq!(tail.len(), 2, "{tail:#?}");
    assert_eq!(tail[1]["text"], SECOND);
    assert_eq!(tail[1]["ref"]["locator"]["part_id"], "1");
    let config = agent_memory::recall::config::load_config(&fixture.config).unwrap();
    let request = ReadRequest::parse(&json!({"ref":tail[1]["ref"]})).unwrap();
    let reply = memory_read(&config, &request);
    assert_eq!(reply.text.as_deref(), Some(SECOND));
    let source = format!("sqlite:{}:ses_parts", fixture.db.display());
    let messages = agent_memory::providers::opencode::load_messages_sqlite(&source).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, SECOND);
}

#[test]
fn inline_content_takes_precedence_over_side_table_text() {
    let env = TestEnv::new();
    let fixture = Fixture::new(
        &env,
        json!({"content": [{"type": "text", "text": "inline answer"}]}),
    );
    let tail = fixture.tail();
    assert_eq!(tail.len(), 2, "{tail:#?}");
    assert_eq!(tail[0]["text"], QUESTION);
    assert_eq!(tail[1]["text"], "inline answer");
    assert_eq!(tail[1]["ref"]["locator"]["pointer"], "/content/0");
    assert!(tail[1]["ref"]["locator"].get("part_id").is_none());
    assert!(tail[1].get("additional_refs").is_none());

    let source = format!("sqlite:{}:ses_parts", fixture.db.display());
    let messages = agent_memory::providers::opencode::load_messages_sqlite(&source).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, "inline answer");
    let config = agent_memory::recall::config::load_config(&fixture.config).unwrap();
    let reference = agent_memory::recall::read::ReadRequest::parse(&json!({
        "ref": tail[1]["ref"],
    }))
    .unwrap();
    let reply = agent_memory::recall::read::memory_read(&config, &reference);
    assert_eq!(reply.text.as_deref(), Some("inline answer"), "{reply:?}");
}

#[test]
fn part_ref_reads_one_row_and_detects_raw_data_changes() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::contract::codes;
    use agent_memory::recall::hash::sha256_hex;
    use agent_memory::recall::read::{memory_read, ReadRequest};

    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({}));
    let tail = fixture.tail();
    let first = &tail[1]["ref"];
    let second = &tail[1]["additional_refs"][0];
    assert_eq!(tail[1]["additional_refs"].as_array().unwrap().len(), 1);
    let conn = Connection::open(&fixture.db).unwrap();
    let config = load_config(&fixture.config).unwrap();
    for (reference, ordinal, expected) in [(first, "0", FIRST), (second, "1", SECOND)] {
        assert_eq!(reference["schema_gen"], "sqlite-v2");
        assert_eq!(
            reference["locator"],
            json!({"session_id":"ses_parts", "session_message_id":"sm-assistant",
                   "part_id":ordinal, "part_type":"text", "pointer":"/text"})
        );
        let data: String = conn
            .query_row(
                "SELECT data FROM session_part WHERE message_id = 'sm-assistant' AND ordinal = ?1 AND type = 'text'",
                [ordinal.parse::<i64>().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            reference["fingerprint"]["row_sha256"],
            sha256_hex(data.as_bytes())
        );
        let request = ReadRequest::parse(&json!({"ref": reference})).unwrap();
        let reply = memory_read(&config, &request);
        assert_eq!(reply.text.as_deref(), Some(expected), "{reply:?}");
    }

    let context =
        ReadRequest::parse(&json!({"ref": first, "context_before": 1, "context_after": 1}))
            .unwrap();
    let reply = memory_read(&config, &context);
    let texts: Vec<&str> = reply
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect();
    assert_eq!(texts, [QUESTION, FIRST, SECOND]);

    let mut wrong_parent = first.clone();
    wrong_parent["locator"]["session_message_id"] = json!("sm-user");
    let wrong_parent = ReadRequest::parse(&json!({"ref": wrong_parent})).unwrap();
    assert_eq!(
        memory_read(&config, &wrong_parent).code,
        Some(codes::REF_LOCATOR_MISSING)
    );
    let mut unknown_key = first.clone();
    unknown_key["locator"]["extra"] = json!("unexpected");
    let error = ReadRequest::parse(&json!({"ref": unknown_key})).unwrap_err();
    assert_eq!(error.code, codes::INVALID_REQUEST);
    let mut wrong_pointer = first.clone();
    wrong_pointer["locator"]["pointer"] = json!("/content/0");
    let error = ReadRequest::parse(&json!({"ref": wrong_pointer})).unwrap_err();
    assert_eq!(error.code, codes::INVALID_REQUEST);
    let mut missing_hash = first.clone();
    missing_hash["fingerprint"]
        .as_object_mut()
        .unwrap()
        .remove("row_sha256");
    let error = ReadRequest::parse(&json!({"ref": missing_hash})).unwrap_err();
    assert_eq!(error.code, codes::INVALID_REQUEST);

    let request = ReadRequest::parse(&json!({"ref": first})).unwrap();
    for changed in [
        json!({"type":"text", "text": FIRST, "metadata":"changed"}).to_string(),
        json!({"type":"text", "text":"shorter"}).to_string(),
        "invalid JSON".to_string(),
    ] {
        conn.execute(
            "UPDATE session_part SET data = ?1
               WHERE message_id = 'sm-assistant' AND ordinal = 0 AND type = 'text'",
            [&changed],
        )
        .unwrap();
        assert_eq!(memory_read(&config, &request).code, Some(codes::REF_STALE));
    }
    let unaffected = ReadRequest::parse(&json!({"ref": second})).unwrap();
    assert_eq!(
        memory_read(&config, &unaffected).text.as_deref(),
        Some(SECOND)
    );
}

#[test]
fn live_page_and_existing_refs_do_not_wait_for_refresh() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::read::{memory_read, ReadRequest};
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content":[]}));
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE session_v2 SET title = '甲乙 Synthetic session'", [])
            .unwrap();
    }
    let policy = env.write_json(
        "live.json",
        &json!({
            "version": 2, "sources":[env.opencode_source("oc", fixture.db.parent().unwrap())],
            "source_order":["oc"], "cache_root": env.root("live-index"),
            "interpreter":{"kb":{"command":"C:/python/python.exe"}},
            "domain":"default", "telemetry":{"enabled":false}
        }),
    );
    let config = load_config(&policy).unwrap();
    assert_eq!(index_all(&config, None, false).unwrap()[0].status, "built");
    let search = |query: &str, mode: &str| {
        let request =
            SearchRequest::parse(&json!({"query":query, "mode":mode, "sources":["oc"]})).unwrap();
        memory_search(&config, &request)
    };
    let first = search("partfirstneedle", "exact");
    let previous = search(QUESTION, "exact");
    let inline = ReadRequest::parse(&json!({"ref":previous.results[0].reference})).unwrap();
    let old = ReadRequest::parse(&json!({"ref":first.results[0].reference})).unwrap();
    let unaffected = search(SECOND, "hybrid");
    let other = ReadRequest::parse(&json!({"ref":unaffected.results[0].reference})).unwrap();
    assert!(!search("甲乙", "exact").results.is_empty());
    // A caller that holds a parsed config (including a warm MCP process)
    // must not use it as authorization after the policy is revoked.
    let original = std::fs::read(&policy).unwrap();
    let mut disabled: Value = serde_json::from_slice(&original).unwrap();
    disabled["sources"][0]["enabled"] = json!(false);
    std::fs::write(&policy, disabled.to_string()).unwrap();
    assert!(search(SECOND, "exact").results.is_empty());
    assert!(!memory_read(&config, &other).ok);
    std::fs::write(&policy, original).unwrap();
    assert!(memory_read(&config, &other).ok);
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute_batch(
        r#"UPDATE session_message SET data = '{"content":[{"type":"text","text":"replacement"}]}'
           WHERE id = 'sm-assistant';"#,
    )
    .unwrap();
    // The old side row still exists with byte-identical data, but belongs
    // to a channel superseded by a new inline projection.
    for mode in ["exact", "hybrid"] {
        let result = search("partfirstneedle", mode);
        assert!(result.results.is_empty(), "{result:?}");
        assert_eq!(result.source_status[0].status, "partial");
        assert_eq!(search(SECOND, mode).results.len(), 1);
    }
    assert!(!memory_read(&config, &old).ok);
    assert!(memory_read(&config, &other).ok);
    // A change to a neighboring message must not return uncleared parent
    // text via session context or a short-term fallback.
    for flag in [
        json!({"synthetic":true}),
        json!({"origin":"system"}),
        json!({"type":"injected"}),
    ] {
        let mut parent = flag;
        parent["text"] = json!("queryprivate");
        conn.execute(
            "UPDATE session_message SET data=?1 WHERE id='sm-user'",
            [parent.to_string()],
        )
        .unwrap();
        for mode in ["exact", "legacy"] {
            assert!(search("qu", mode).results.is_empty());
        }
        let request =
            ReadRequest::parse(&json!({"ref":unaffected.results[0].reference,"context_before":4}))
                .unwrap();
        let result = memory_read(&config, &request);
        assert!(result.ok, "{result:?}");
        assert_eq!(
            result
                .segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            ["replacement", SECOND]
        );
    }
    for (query, mode) in [(SECOND, "exact"), (SECOND, "hybrid")] {
        let valid = search(query, mode);
        for (before, after, expected) in [(1, 0, vec!["replacement", SECOND]), (0, 1, vec![SECOND])]
        {
            let request = ReadRequest::parse(&json!({"ref":valid.results[0].reference,
                "context_before":before,"context_after":after}))
            .unwrap();
            let result = memory_read(&config, &request);
            assert!(result.ok, "{result:?}");
            assert_eq!(
                result
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
    conn.execute("UPDATE session_part SET data='{}' WHERE ordinal=1", [])
        .unwrap();
    assert!(search(SECOND, "hybrid").results.is_empty());
    assert!(!memory_read(&config, &other).ok);
    conn.execute(
        "UPDATE session_part SET data=?1 WHERE ordinal=1",
        [json!({"type":"text","text":SECOND}).to_string()],
    )
    .unwrap();
    assert_eq!(search(SECOND, "exact").results.len(), 1);
    conn.execute("UPDATE session_v2 SET title='changed'", [])
        .unwrap();
    assert!(search(SECOND, "exact").results.is_empty());
    for mode in ["exact", "hybrid"] {
        assert!(search("Synthetic session", mode).results.is_empty());
        assert!(search("甲乙", mode).results.is_empty());
    }
    conn.execute("DELETE FROM session_v2", []).unwrap();
    assert!(!memory_read(&config, &other).ok);
    drop(conn);
    let old_db = fixture.db.with_extension("previous");
    std::fs::rename(&fixture.db, &old_db).unwrap();
    assert!(search(SECOND, "exact").results.is_empty());
    assert!(!memory_read(&config, &other).ok);
    let replacement = Connection::open(&fixture.db).unwrap();
    replacement.execute_batch(support::V2_SCHEMA).unwrap();
    replacement
        .execute_batch(
            r#"INSERT INTO session_v2(id, title) VALUES ('ses_parts', '甲乙 Synthetic session');
           INSERT INTO session_message(id, session_id, seq, type, time_created, data)
             VALUES ('sm-assistant','ses_parts',2,'assistant',1002,'{"content":[]}');"#,
        )
        .unwrap();
    assert!(search(SECOND, "hybrid").results.is_empty());
    assert!(!memory_read(&config, &other).ok);
    replacement
        .execute(
            "INSERT INTO session_message(id,session_id,seq,type,time_created,data)
        VALUES('sm-user','ses_parts',1,'user',1001,?1)",
            [json!({"text":"Unrelated replacement"}).to_string()],
        )
        .unwrap();
    assert!(search(QUESTION, "exact").results.is_empty());
    assert!(!memory_read(&config, &inline).ok);
}

#[test]
fn session_part_units_survive_full_and_part_only_incremental_indexing() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::read::{memory_read, ReadRequest};
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content": []}));
    let config = load_config(&env.write_json(
        "part-index.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", fixture.db.parent().unwrap())],
            "source_order": ["oc"],
            "cache_root": env.root("part-index-cache"),
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false}
        }),
    ))
    .unwrap();
    let search = |query: &str, mode: &str| {
        let request = SearchRequest::parse(&json!({
            "query": query, "mode": mode, "sources": ["oc"], "limit": 10,
        }))
        .unwrap();
        memory_search(&config, &request).results
    };
    let check_hit = |query: &str, mode: &str, ordinal: &str, expected: &str| {
        let hits = search(query, mode);
        assert_eq!(hits.len(), 1, "{mode} {query}: {hits:?}");
        let reference = &hits[0].reference;
        assert_eq!(reference.locator.part_id.as_deref(), Some(ordinal));
        let request = ReadRequest::parse(&json!({"ref": reference})).unwrap();
        let read = memory_read(&config, &request);
        assert_eq!(read.text.as_deref(), Some(expected), "{read:?}");
        reference.clone()
    };

    let report = index_all(&config, None, false).unwrap();
    assert_eq!(report[0].status, "built", "{report:?}");
    assert_eq!(report[0].rows, 4);
    for mode in ["exact", "legacy"] {
        let first = check_hit("partfirstneedle", mode, "0", FIRST);
        let second = check_hit(SECOND, mode, "1", SECOND);
        let tail = fixture.tail();
        assert_eq!(serde_json::to_value(first).unwrap(), tail[1]["ref"]);
        assert_eq!(
            serde_json::to_value(second).unwrap(),
            tail[1]["additional_refs"][0]
        );
    }
    assert!(search("hiddenneedle", "exact").is_empty());
    assert!(search("foreignneedle", "exact").is_empty());
    // Explicitly requesting reasoning is the only way to see it.
    let request = SearchRequest::parse(&json!({
        "query": "hiddenneedle", "mode": "exact", "sources": ["oc"], "limit": 10,
        "kinds": ["reasoning"],
    }))
    .unwrap();
    let hidden = memory_search(&config, &request).results;
    assert_eq!(hidden.len(), 1, "{hidden:?}");
    let read = ReadRequest::parse(&json!({"ref": hidden[0].reference})).unwrap();
    assert_eq!(
        memory_read(&config, &read).text.as_deref(),
        Some("hiddenneedle")
    );

    // Only session_part changes; the parent rows and their timestamps do not.
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute_batch(
        r#"UPDATE session_part SET data = '{"type":"text","text":"parteditedneedle"}'
               WHERE message_id = 'sm-assistant' AND ordinal = 1 AND type = 'text';
           DELETE FROM session_part
               WHERE message_id = 'sm-assistant' AND ordinal = 0 AND type = 'text';
           INSERT INTO session_part
               (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
               VALUES ('sm-assistant', 'ses_parts', 2, 'text', NULL, 2000, 2000,
                       '{"type":"text","text":"partaddedneedle"}');"#,
    )
    .unwrap();
    drop(conn);
    let report = index_all(&config, None, false).unwrap();
    assert_eq!(report[0].status, "updated", "{report:?}");
    assert!(!report[0].rebuilt);
    assert_eq!(
        report[0].detail.as_ref().unwrap()["opencode"]["mode"],
        "incremental"
    );
    assert_eq!(report[0].rows, 4);
    assert!(search("partfirstneedle", "exact").is_empty());
    assert!(search(SECOND, "exact").is_empty());
    check_hit("parteditedneedle", "exact", "1", "parteditedneedle");
    check_hit("partaddedneedle", "exact", "2", "partaddedneedle");

    // When an inline projection appears, the still-present side rows must
    // disappear from the index without retaining duplicate text units.
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        r#"UPDATE session_message SET data = '{"content":[{"type":"text","text":"inlineindexedneedle"}]}'
           WHERE id = 'sm-assistant'"#,
        [],
    )
    .unwrap();
    drop(conn);
    let report = index_all(&config, None, false).unwrap();
    assert_eq!(report[0].status, "updated", "{report:?}");
    // user text + inline assistant text + reasoning + the two sidecar text
    // parts the inline array does not contain (per-identity merge, §0.7.5).
    assert_eq!(report[0].rows, 5);
    // Sidecar-only text identities survive the inline merge.
    assert_eq!(search("parteditedneedle", "exact").len(), 1);
    assert_eq!(search("partaddedneedle", "exact").len(), 1);
    let hits = search("inlineindexedneedle", "exact");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].reference.locator.part_id.is_none());
}

#[test]
fn sidecar_tool_yields_input_and_output_refs_that_read_the_whole_part() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::read::{memory_read, ReadRequest};
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let root = env.root("opencode-tool-part");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_part (
             message_id TEXT NOT NULL, session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
             time_created INTEGER, time_updated INTEGER, data TEXT,
             PRIMARY KEY (message_id, session_id, ordinal, type)
         );
         INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES ('ses_tool', 'Tool session', 'C:/work', 1000, 3000);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
         VALUES ('sm-a', 'ses_tool', 1, 'assistant', 1100, '{\"content\":[]}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
         VALUES ('sm-a', 'ses_tool', 0, 'tool', 'call_9', 1200, 1300, ?1)",
        params![json!({
            "type":"tool","id":"call_9","name":"shell",
            "state":{"status":"completed","input":{"command":"echo toolneedle"},
                     "output":"toolresultneedle"}
        })
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let config_path = env.write_json(
        "tool-part.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": env.root("tool-part-cache").to_string_lossy(),
            "telemetry": {"enabled": false},
        }),
    );
    let config = load_config(&config_path).unwrap();
    let report = index_all(&config, Some("oc"), false).unwrap();
    assert_eq!(report[0].status, "built", "{report:?}");

    let search = |query: &str| {
        let request = SearchRequest::parse(&json!({
            "query": query, "mode": "exact", "sources": ["oc"], "limit": 10,
        }))
        .unwrap();
        memory_search(&config, &request).results
    };
    let input_hits = search("toolneedle");
    assert_eq!(input_hits.len(), 1, "{input_hits:?}");
    let output_hits = search("toolresultneedle");
    assert_eq!(output_hits.len(), 1, "{output_hits:?}");
    let input_ref = &input_hits[0].reference;
    let output_ref = &output_hits[0].reference;
    assert_eq!(input_ref.locator.part_type.as_deref(), Some("tool"));
    assert_eq!(input_ref.locator.pointer.as_deref(), Some("/state/input"));
    assert_eq!(output_ref.locator.pointer.as_deref(), Some("/state/output"));
    assert_eq!(input_ref.locator.part_id, output_ref.locator.part_id);

    for (reference, expected) in [
        (
            input_ref,
            "shell\n{\"command\":\"echo toolneedle\"}\ntoolresultneedle",
        ),
        (
            output_ref,
            "shell\n{\"command\":\"echo toolneedle\"}\ntoolresultneedle",
        ),
    ] {
        let request = ReadRequest::parse(&json!({"ref": reference})).unwrap();
        let reply = memory_read(&config, &request);
        assert_eq!(reply.text.as_deref(), Some(expected), "{reply:?}");
    }
    Connection::open(&db).unwrap().execute(
        "UPDATE session_message SET data=?1 WHERE id='sm-a'",
        [json!({"content":[{"type":"tool","id":"call_9","name":"shell","state":{"input":{"command":"replacement"}}}]}).to_string()]
    ).unwrap();
    for reference in [input_ref, output_ref] {
        let request = ReadRequest::parse(&json!({"ref":reference})).unwrap();
        assert!(!memory_read(&config, &request).ok);
    }
    assert!(search("toolresultneedle").is_empty());
    index_all(&config, Some("oc"), false).unwrap();
    assert!(search("toolresultneedle").is_empty());
    assert_eq!(search("replacement").len(), 1);
}

#[test]
fn legacy_four_key_sidecar_ref_still_reads() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::read::{memory_read, ReadRequest};

    let env = TestEnv::new();
    let fixture = Fixture::new(&env, json!({"content": []}));
    let tail = fixture.tail();
    let mut legacy = tail[1]["ref"].clone();
    legacy["locator"]
        .as_object_mut()
        .unwrap()
        .remove("part_type");
    let request = ReadRequest::parse(&json!({"ref": legacy})).unwrap();
    let config = load_config(&fixture.config).unwrap();
    let reply = memory_read(&config, &request);
    assert_eq!(reply.text.as_deref(), Some(FIRST), "{reply:?}");
}

#[test]
fn duplicate_part_identity_fails_closed() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let root = env.root("opencode-duplicate-part");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    // Deliberately no primary key: the same identity can appear twice.
    conn.execute_batch(
        "CREATE TABLE session_part (
             message_id TEXT NOT NULL, session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT,
             time_created INTEGER, time_updated INTEGER, data TEXT
         );
         INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES ('ses_dup', 'Dup session', 'C:/work', 1000, 3000);
         INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-a', 'ses_dup', 1, 'assistant', 1100, '{\"content\":[]}');",
    )
    .unwrap();
    for text in ["dupealpha", "dupebeta"] {
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
             VALUES ('sm-a', 'ses_dup', 0, 'text', NULL, 1200, 1200, ?1)",
            params![json!({"type":"text","text":text}).to_string()],
        )
        .unwrap();
    }
    drop(conn);
    let config_path = env.write_json(
        "duplicate-part.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": env.root("duplicate-part-cache").to_string_lossy(),
            "telemetry": {"enabled": false},
        }),
    );
    let config = load_config(&config_path).unwrap();
    index_all(&config, Some("oc"), false).unwrap();
    let search = |query: &str| {
        let request = SearchRequest::parse(&json!({
            "query": query, "mode": "exact", "sources": ["oc"], "limit": 10,
        }))
        .unwrap();
        memory_search(&config, &request).results
    };
    assert!(search("dupealpha").is_empty());
    assert!(search("dupebeta").is_empty());
    let conn = Connection::open(&db).unwrap();
    for (ordinal, kind, text) in [(1, "text", "validneighbor"), (2, "tool", "wrongside")] {
        conn.execute("INSERT INTO session_part(message_id,session_id,ordinal,type,data) VALUES('sm-a','ses_dup',?1,?2,?3)",
            params![ordinal,kind,json!({"type":"text","text":text}).to_string()]).unwrap();
    }
    drop(conn);
    index_all(&config, Some("oc"), false).unwrap();
    use agent_memory::recall::read::{memory_read, ReadRequest};
    let hit = search("validneighbor");
    let request =
        ReadRequest::parse(&json!({"ref":hit[0].reference,"context_before":4,"context_after":4}))
            .unwrap();
    let reply = memory_read(&config, &request);
    assert!(reply.ok, "{reply:?}");
    assert_eq!(
        reply
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>(),
        ["validneighbor"]
    );
}

#[test]
fn legacy_system_message_content_array_still_resolves_in_an_existing_session() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::read::{memory_read, ReadRequest};
    use agent_memory::recall::search::{memory_search, SearchRequest};
    let env = TestEnv::new();
    let fixture = Fixture::new(
        &env,
        json!({"content":[{"type":"text","text":"systemcontentneedle"}]}),
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE session_message SET type='system' WHERE id='sm-assistant'",
        [],
    )
    .unwrap();
    let config = load_config(&fixture.config).unwrap();
    let reply = memory_search(
        &config,
        &SearchRequest::parse(&json!({"query":"systemcontentneedle","mode":"legacy"})).unwrap(),
    );
    let request = ReadRequest::parse(&json!({"ref":reply.results[0].reference})).unwrap();
    assert_eq!(
        memory_read(&config, &request).text.as_deref(),
        Some("systemcontentneedle")
    );
    conn.execute("DELETE FROM session_v2", []).unwrap();
    assert!(!memory_read(&config, &request).ok);
}

#[test]
fn system_and_synthetic_text_keep_their_role() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let root = env.root("opencode-system-role");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(support::V2_SCHEMA).unwrap();
    conn.execute_batch(
        "INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES ('ses_role', 'Role session', 'C:/work', 1000, 3000);
         INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-sys', 'ses_role', 1, 'system', 1100, '{\"text\":\"systemneedle\"}');
         INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES ('sm-syn', 'ses_role', 2, 'synthetic', 1200, '{\"text\":\"syntheticneedle\"}');",
    )
    .unwrap();
    drop(conn);
    let config_path = env.write_json(
        "system-role.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": env.root("system-role-cache").to_string_lossy(),
            "telemetry": {"enabled": false},
        }),
    );
    let config = load_config(&config_path).unwrap();
    index_all(&config, Some("oc"), false).unwrap();
    for (query, role) in [("systemneedle", "system"), ("syntheticneedle", "synthetic")] {
        let request = SearchRequest::parse(&json!({
            "query": query, "mode": "exact", "sources": ["oc"], "limit": 10,
            "roles": [role],
        }))
        .unwrap();
        let hits = memory_search(&config, &request).results;
        assert_eq!(hits.len(), 1, "{query}: {hits:?}");
        assert_eq!(hits[0].role.as_deref(), Some(role));
    }
}

#[test]
fn part_watermark_sees_appended_and_updated_parts_outside_the_slice() {
    use agent_memory::recall::config::load_config;
    use agent_memory::recall::fulltext::build::index_all;
    use agent_memory::recall::search::{memory_search, SearchRequest};

    let env = TestEnv::new();
    let root = env.root("opencode-part-watermark");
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
    // More sessions than the rolling slice: `ses_000` sorts first and is read
    // by the next slice; `ses_049` is not, so only the part watermark can see
    // a write there.
    for index in 0..50 {
        let session = format!("ses_{index:03}");
        conn.execute(
            "INSERT INTO session_v2 (id, title, directory, time_created, time_updated)
             VALUES (?1, ?1, 'C:/work', 1000, 3000)",
            [&session],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data)
             VALUES (?1, ?2, 1, 'assistant', 1100, '{\"content\":[]}')",
            params![format!("sm-{session}"), session],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
             VALUES (?1, ?2, 0, 'text', NULL, 1200, 1200, ?3)",
            params![
                format!("sm-{session}"),
                session,
                json!({"type":"text","text":format!("base{index}needle")}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);
    let config_path = env.write_json(
        "part-watermark.json",
        &json!({
            "version": 2,
            "sources": [env.opencode_source("oc", &root)],
            "source_order": ["oc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "cache_root": env.root("part-watermark-cache").to_string_lossy(),
            "telemetry": {"enabled": false},
        }),
    );
    let config = load_config(&config_path).unwrap();
    index_all(&config, Some("oc"), false).unwrap();
    let search = |query: &str| {
        let request = SearchRequest::parse(&json!({
            "query": query, "mode": "exact", "sources": ["oc"], "limit": 10,
        }))
        .unwrap();
        memory_search(&config, &request).results
    };
    assert_eq!(search("base49needle").len(), 1);

    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
         VALUES ('sm-ses_049', 'ses_049', 1, 'text', NULL, 5000, 5000, ?1)",
        params![json!({"type":"text","text":"appendedneedle"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_part SET data = ?1, time_updated = 6000
         WHERE message_id = 'sm-ses_049' AND ordinal = 0 AND type = 'text'",
        params![json!({"type":"text","text":"updatedneedle"}).to_string()],
    )
    .unwrap();
    drop(conn);
    let report = index_all(&config, Some("oc"), false).unwrap();
    assert_eq!(report[0].status, "updated", "{report:?}");
    assert_eq!(
        report[0].detail.as_ref().unwrap()["opencode"]["mode"],
        "incremental"
    );
    assert_eq!(search("appendedneedle").len(), 1, "part tail");
    assert_eq!(search("updatedneedle").len(), 1, "part time_updated");
    assert!(search("base49needle").is_empty());
}
