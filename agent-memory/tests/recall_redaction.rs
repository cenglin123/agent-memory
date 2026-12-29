//! Index-time redaction: a credential pasted into a session is masked before it
//! reaches the full-text cache, while the source (and `memory_read`) keeps the
//! original text. Every fixture is synthetic and lives under a temporary root.

mod support;

use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::fulltext::digest::source_digest;
use agent_memory::recall::fulltext::freshness::health_report_with_path;
use agent_memory::recall::fulltext::{configured_cache_root, index_path};
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const OPENCODE_SCHEMA: &str = "
CREATE TABLE session_v2 (
    id TEXT PRIMARY KEY,
    title TEXT,
    directory TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    parent_id TEXT
);
CREATE TABLE session_message (
    id TEXT PRIMARY KEY,
    session_id TEXT,
    seq INTEGER,
    type TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    data TEXT
);
";

const SK: &str = "sk-abcdefghijklmnopqrstuvwx";
const GHP: &str = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
const JWT: &str =
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const AKIA: &str = "AKIAIOSFODNN7EXAMPLE";
/// The audit's short sample: 14 characters after the prefix.
const AKIA_SHORT: &str = "AKIAABCDEFGHIJKLMN";
const PRIVATE_KEY: &str =
    "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----";
/// A credential that appears only in a session title with no messages: the
/// title path writes `sessions` without going through a unit.
const TITLE_ONLY: &str = "sk-titleonlysecretvalue1234";

fn secrets() -> [&'static str; 7] {
    [SK, GHP, JWT, AKIA, AKIA_SHORT, PRIVATE_KEY, TITLE_ONLY]
}

fn build_fixture(env: &support::TestEnv) -> PathBuf {
    let root = env.root("oc");
    let db = root.join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(OPENCODE_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated, parent_id) \
         VALUES ('s-cred', 'creds AKIAIOSFODNN7EXAMPLE', 'C:/work', 1, 2, NULL)",
        [],
    )
    .unwrap();
    // No message points at this session: only the label path can write it.
    conn.execute(
        "INSERT INTO session_v2(id, title, directory, time_created, time_updated, parent_id) \
         VALUES ('s-empty', ?1, 'C:/work', 3, 4, NULL)",
        rusqlite::params![format!("empty {TITLE_ONLY}")],
    )
    .unwrap();
    let messages = [
        (
            "m1",
            1i64,
            "user",
            json!({"text": format!("{SK} and needlealpha")}),
        ),
        (
            "m2",
            2i64,
            "assistant",
            json!({"content": [
                {"type": "text", "text": "ordinary needleadjacent text"},
                {"type": "tool", "tool": "bash", "state": {
                    "input": {"command": format!("export TOKEN={GHP}")},
                    "output": format!("{JWT} and needleout")
                }},
                {"type": "reasoning", "text": "a normal reasoning line"}
            ]}),
        ),
        (
            "m3",
            3i64,
            "user",
            json!({"text": format!("{PRIVATE_KEY}\n{AKIA_SHORT} needlekey")}),
        ),
    ];
    for (id, seq, kind, data) in messages {
        conn.execute(
            "INSERT INTO session_message(id, session_id, seq, type, time_created, time_updated, data) \
             VALUES (?1, 's-cred', ?2, ?3, ?2, ?2, ?4)",
            rusqlite::params![id, seq, kind, serde_json::to_string(&data).unwrap()],
        )
        .unwrap();
    }
    drop(conn);
    root
}

fn insert_text_message(root: &Path, id: &str, seq: i64, text: &str) {
    let db = root.join("opencode.db");
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO session_message(id, session_id, seq, type, time_created, time_updated, data) \
         VALUES (?1, 's-cred', ?2, 'user', ?2, ?2, ?3)",
        rusqlite::params![
            id,
            seq,
            serde_json::to_string(&json!({"text": text})).unwrap()
        ],
    )
    .unwrap();
}

fn config_value(root: &Path, cache: &Path) -> Value {
    json!({
        "version": 2,
        "sources": [{
            "source_id": "oc",
            "kind": "opencode",
            "root": root.to_string_lossy(),
            "enabled": true,
        }],
        "source_order": ["oc"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache.to_string_lossy(),
    })
}

fn write_config(env: &support::TestEnv, root: &Path, cache: &Path, extra: Value) -> PathBuf {
    let mut value = config_value(root, cache);
    if let Value::Object(map) = extra {
        for (key, entry) in map {
            value[&key] = entry;
        }
    }
    env.write_json("recall.json", &value)
}

fn write_claude_config(env: &support::TestEnv, root: &Path, cache: &Path) -> PathBuf {
    let value = json!({
        "version": 2,
        "sources": [{
            "source_id": "cc",
            "kind": "claude_code",
            "root": root.to_string_lossy(),
            "enabled": true,
        }],
        "source_order": ["cc"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache.to_string_lossy(),
    });
    env.write_json("claude-recall.json", &value)
}

/// True when any table (including FTS5 shadow tables) holds `needle` in any
/// text column. This is the strongest form of "the index never copied it".
fn index_contains(index: &Path, needle: &str) -> bool {
    let conn = Connection::open(index).unwrap();
    let tables: Vec<String> = {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap();
        rows.flatten().collect()
    };
    for table in tables {
        let columns: Vec<String> = {
            let mut statement = conn
                .prepare(&format!("PRAGMA table_info(\"{table}\")"))
                .unwrap();
            let rows = statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap();
            rows.flatten().collect()
        };
        for column in columns {
            let sql = format!(
                "SELECT COUNT(*) FROM \"{table}\" WHERE instr(CAST(\"{column}\" AS TEXT), ?1) > 0"
            );
            let Ok(mut statement) = conn.prepare(&sql) else {
                continue;
            };
            let count: i64 = statement.query_row([needle], |row| row.get(0)).unwrap_or(0);
            if count > 0 {
                eprintln!("found {needle:?} in {table}.{column}");
                return true;
            }
        }
    }
    false
}

fn search(config: &Path, request: Value) -> Value {
    let loaded = load_config(config).unwrap();
    let parsed = SearchRequest::parse(&request).unwrap();
    serde_json::to_value(memory_search(&loaded, &parsed)).unwrap()
}

#[test]
fn credentials_never_reach_the_index_but_neighbours_still_match() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    let loaded = load_config(&config).unwrap();
    let reports = index_all(&loaded, None, false).unwrap();
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert!(reports[0].redacted_units > 0, "{:?}", reports[0]);
    assert!(reports[0].redacted_fields >= 2, "{:?}", reports[0]);

    let index = index_path(&cache, "oc");
    for secret in secrets() {
        assert!(
            !index_contains(&index, secret),
            "the index must not hold {secret:?}"
        );
    }
    // The mask itself is present, so the row was indexed rather than dropped.
    assert!(
        index_contains(&index, "sk-****"),
        "masked text must be indexed"
    );
    assert!(index_contains(&index, "private-key-****"));

    for query in ["needlealpha", "needleadjacent", "needleout", "needlekey"] {
        let response = search(
            &config,
            json!({"query": query, "mode": "exact", "sources": ["oc"], "limit": 10}),
        );
        assert_eq!(
            response["results"].as_array().map(Vec::len),
            Some(1),
            "normal word {query:?} must survive masking: {response}"
        );
    }

    // A label-only session has no unit; the title channel must not match the
    // credential either.
    let title_only = search(
        &config,
        json!({"query": TITLE_ONLY, "mode": "exact", "sources": ["oc"], "limit": 10}),
    );
    assert_eq!(
        title_only["results"].as_array().map(Vec::len),
        Some(0),
        "the masked label must not answer the credential: {title_only}"
    );
}

#[test]
fn memory_read_returns_the_source_verbatim() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    let loaded = load_config(&config).unwrap();
    index_all(&loaded, None, false).unwrap();

    let response = memory_search(
        &loaded,
        &SearchRequest::parse(&json!({
            "query": "needlealpha", "mode": "exact", "sources": ["oc"], "limit": 1
        }))
        .unwrap(),
    );
    let reference = serde_json::to_value(&response.results[0].reference).unwrap();
    let request = ReadRequest::parse(&json!({
        "ref": reference,
        "context_before": 0,
        "context_after": 0,
        "max_bytes": 8192,
    }))
    .unwrap();
    let read = memory_read(&loaded, &request);
    let text = read
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<String>();
    assert!(
        text.contains(SK),
        "read goes to the source, which still holds the credential: {text}"
    );
}

#[test]
fn repeated_indexing_is_idempotent() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    let loaded = load_config(&config).unwrap();
    let first = index_all(&loaded, None, false).unwrap();
    assert_eq!(first[0].status, "built");
    let before = source_digest(&loaded, &loaded.sources[0]);

    let second = index_all(&loaded, None, false).unwrap();
    assert_eq!(second[0].status, "unchanged", "{:?}", second[0]);
    let after = source_digest(&loaded, &loaded.sources[0]);
    assert_eq!(before, after, "a repeated build must be a no-op");
}

#[test]
fn redact_false_restores_the_plaintext_index_control() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({"redact": false}));
    let loaded = load_config(&config).unwrap();
    assert!(!loaded.redact);
    let reports = index_all(&loaded, None, false).unwrap();
    assert_eq!(reports[0].redacted_units, 0, "{:?}", reports[0]);

    let index = index_path(&cache, "oc");
    assert!(
        index_contains(&index, SK),
        "the control configuration proves the assertion above is meaningful"
    );
}

#[test]
fn enabling_redaction_rebuilds_and_purges_the_plaintext() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({"redact": false}));
    let loaded = load_config(&config).unwrap();
    index_all(&loaded, None, false).unwrap();
    let index = index_path(&cache, "oc");
    assert!(index_contains(&index, SK));

    // Diagnostic run over, redaction switched back on.
    let config = write_config(&env, &root, &cache, json!({"redact": true}));
    let loaded = load_config(&config).unwrap();

    // Before the rebuild runs, the read side must refuse the old plaintext
    // index instead of serving it.
    let cache_root = configured_cache_root(&loaded).unwrap();
    let path = index_path(&cache_root, "oc");
    let (status, code, health) =
        health_report_with_path(&loaded, &loaded.sources[0], &path, Some(&config));
    assert_eq!(status, "redaction_changed", "{health}");
    assert_eq!(code, 8, "{health}");
    let stale = source_digest(&loaded, &loaded.sources[0]);
    assert_eq!(stale.status, "stale", "{stale:?}");
    assert_eq!(
        stale.reason.as_deref(),
        Some("redaction_changed"),
        "{stale:?}"
    );

    let reports = index_all(&loaded, None, false).unwrap();
    assert!(reports[0].rebuilt, "{:?}", reports[0]);
    assert_eq!(
        reports[0].reason.as_deref(),
        Some("redaction_changed"),
        "{:?}",
        reports[0]
    );
    assert!(
        !index_contains(&index, SK),
        "the rebuild must purge the plaintext"
    );

    let response = search(
        &config,
        json!({"query": SK, "mode": "exact", "sources": ["oc"], "limit": 10}),
    );
    assert_eq!(
        response["results"].as_array().map(Vec::len),
        Some(0),
        "{response}"
    );
    assert!(
        !serde_json::to_string(&response).unwrap().contains(SK),
        "no snippet may carry the purged credential"
    );
}

#[test]
fn a_jsonl_session_title_with_a_secret_is_masked() {
    const CLAUDE_TITLE: &str = "ghp_ZYXWVUTSRQPONMLKJIHGFEDCBA987654";
    let env = support::TestEnv::new();
    let root = env.root("claude");
    let cache = env.root("cc-cache");
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let session = "33333333-3333-4333-8333-333333333333";
    let lines = [
        json!({"type": "ai-title", "aiTitle": format!("creds {CLAUDE_TITLE}"), "sessionId": session}),
        json!({
            "type": "user", "sessionId": session, "uuid": "u1",
            "timestamp": "2026-10-25T13:25:00Z",
            "message": {"role": "user", "content": "needleclaude body"}
        }),
    ];
    std::fs::write(
        dir.join(format!("{session}.jsonl")),
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let config = write_claude_config(&env, &root, &cache);
    let loaded = load_config(&config).unwrap();
    index_all(&loaded, None, false).unwrap();

    let index = index_path(&cache, "cc");
    assert!(
        !index_contains(&index, CLAUDE_TITLE),
        "the ai-title label path must be masked too"
    );
    assert!(index_contains(&index, "ghp_****"));
    let response = search(
        &config,
        json!({"query": "needleclaude", "mode": "exact", "sources": ["cc"], "limit": 10}),
    );
    assert_eq!(
        response["results"].as_array().map(Vec::len),
        Some(1),
        "{response}"
    );
}

#[test]
fn legacy_snippet_windows_never_leak_an_unbounded_private_key_body() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let before = format!("beforeword{}", "x".repeat(200));
    let key = format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{}midword{}\n-----END RSA PRIVATE KEY-----",
        "A".repeat(100),
        "B".repeat(100)
    );
    let after = format!("{}afterword", "y".repeat(200));
    let text = format!("{before} {key}tailword{after}");
    insert_text_message(&root, "m-key", 20, &text);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    index_all(&load_config(&config).unwrap(), None, false).unwrap();

    for (query, visible) in [
        ("beforeword", true),
        ("midword", false),
        ("afterword", true),
        ("tailword", false),
    ] {
        let response = search(
            &config,
            json!({
                "query": query, "mode": "legacy", "sources": ["oc"],
                "limit": 10, "snippet_bytes": 80
            }),
        );
        let results = response["results"].as_array().expect("results");
        assert!(!results.is_empty(), "{query}: {response}");
        let snippet = results[0]["snippet"].as_str().unwrap_or_default();
        assert!(
            !snippet.contains("BEGIN") && !snippet.contains("END RSA") && !snippet.contains("AAAA"),
            "{query}: key body leaked: {snippet}"
        );
        if visible {
            assert!(snippet.contains(query), "{query}: {snippet}");
        } else {
            assert_eq!(snippet, "private-key-****", "{query}: {snippet}");
        }
    }
}

#[test]
fn every_search_path_masks_the_returned_snippet_and_title() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    let loaded = load_config(&config).unwrap();
    index_all(&loaded, None, false).unwrap();

    let contains =
        |response: &Value, needle: &str| serde_json::to_string(response).unwrap().contains(needle);
    // Index path.
    for mode in ["exact", "auto"] {
        let response = search(
            &config,
            json!({"query": "needlealpha", "mode": mode, "sources": ["oc"], "limit": 10}),
        );
        assert!(
            response["results"]
                .as_array()
                .is_some_and(|r| !r.is_empty()),
            "mode {mode} must find the body: {response}"
        );
        for secret in [SK, TITLE_ONLY] {
            assert!(!contains(&response, secret), "mode {mode}: {response}");
        }
    }
    // Source scan (`legacy`) reads the file verbatim; the snippet must still be
    // masked before it leaves the process.
    let legacy = search(
        &config,
        json!({"query": "needlealpha", "mode": "legacy", "sources": ["oc"], "limit": 10}),
    );
    assert!(
        legacy["results"].as_array().is_some_and(|r| !r.is_empty()),
        "{legacy}"
    );
    assert!(!contains(&legacy, SK), "{legacy}");

    // A redaction identity change makes the index stale; the exact path then
    // reports it and falls back to the source scan. That path must mask too.
    let stale_config = write_config(
        &env,
        &root,
        &cache,
        json!({"redact_patterns": ["INTERNAL-[0-9]{4}"]}),
    );
    let fallback = search(
        &stale_config,
        json!({"query": "needlealpha", "mode": "exact", "sources": ["oc"], "limit": 10}),
    );
    assert!(
        fallback["results"]
            .as_array()
            .is_some_and(|results| !results.is_empty()),
        "the stale index must fall back to the source scan: {fallback}"
    );
    assert!(!contains(&fallback, SK), "{fallback}");
    assert!(!contains(&fallback, AKIA_SHORT), "{fallback}");
    assert!(!contains(&fallback, TITLE_ONLY), "{fallback}");

    // The raw read is an explicit ref access, not a search surface.
    let typed = memory_search(
        &load_config(&config).unwrap(),
        &SearchRequest::parse(&json!({
            "query": "needlealpha", "mode": "exact", "sources": ["oc"], "limit": 1
        }))
        .unwrap(),
    );
    let reference = serde_json::to_value(&typed.results[0].reference).unwrap();
    let request = ReadRequest::parse(&json!({
        "ref": reference, "context_before": 0, "context_after": 0, "max_bytes": 8192
    }))
    .unwrap();
    // write_config replaced the file. Reject the superseded authorization,
    // then check the raw read under the same current policy as search.
    assert!(!memory_read(&loaded, &request).ok);
    let read = memory_read(&load_config(&stale_config).unwrap(), &request);
    assert!(read.ok);
    let text = read
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<String>();
    assert!(
        text.contains(SK),
        "memory_read keeps the source text: {text}"
    );
}

#[test]
fn index_health_reports_the_redaction_counts() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let config = write_config(&env, &root, &cache, json!({}));
    let loaded = load_config(&config).unwrap();
    let reports = index_all(&loaded, None, false).unwrap();
    let built_units = reports[0].redacted_units;
    let built_fields = reports[0].redacted_fields;

    let cache_root = configured_cache_root(&loaded).unwrap();
    let path = index_path(&cache_root, "oc");
    let (_, _, health) = health_report_with_path(&loaded, &loaded.sources[0], &path, Some(&config));
    assert_eq!(health["redacted_units"], json!(built_units), "{health}");
    assert_eq!(health["redacted_fields"], json!(built_fields), "{health}");
}

#[test]
fn custom_patterns_are_additive_and_validated() {
    let env = support::TestEnv::new();
    let root = build_fixture(&env);
    let cache = env.root("cache");
    let extra = json!({"redact_patterns": ["INTERNAL-[0-9]{4}"]});
    let mut value = config_value(&root, &cache);
    value["redact_patterns"] = extra["redact_patterns"].clone();
    let config = env.write_json("recall.json", &value);
    let loaded = load_config(&config).unwrap();
    assert_eq!(
        loaded.redact_patterns,
        vec!["INTERNAL-[0-9]{4}".to_string()]
    );

    // A bad regex and an empty-matching pattern are configuration errors, never
    // a silently disabled default.
    for (patterns, reason) in [
        (json!(["(unclosed"]), "invalid_pattern"),
        (json!(["a*"]), "empty_match_pattern"),
        (json!([""]), "empty_value"),
    ] {
        let mut bad = config_value(&root, &cache);
        bad["redact_patterns"] = patterns;
        let error = RecallConfig::from_value(&bad).unwrap_err();
        assert_eq!(
            error.detail.as_ref().unwrap()["reason"],
            json!(reason),
            "{error:?}"
        );
    }
}
