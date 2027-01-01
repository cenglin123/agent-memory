//! Stage-2 S5 archive fallback: sessions that are gone from a live source stay
//! searchable and readable from the committed evidence ("live first, archive
//! fills the gaps").
//!
//! Every fixture is synthetic and lives under a per-test temporary root: the
//! sources are written by the test, captured through the same `capture-all`
//! engine production uses, and indexed through `index_all`. No test points at
//! a real Claude, Codex or OpenCode session directory, database or Archive.

use agent_memory::archive::Archive;
use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

mod support;

use support::TestEnv;

const CLAUDE_TEXT_B: &str = "archived claude session 唯一句 needleclaudearchive";
const CODEX_TEXT_A: &str = "deleted codex rollout needlecodexarchive";
const CODEX_TEXT_B_ZST: &str = "compressed codex rollout needlecodexzst";
const OPENCODE_TEXT_B: &str = "opencode V2 已删除会话 needleopencodearchive";

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn claude_line(session: &str, uuid: &str, text: &str) -> String {
    json!({
        "type": "user",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        "timestamp": "2026-10-25T13:25:00Z",
        "sessionId": session,
        "uuid": uuid,
        "isSidechain": false
    })
    .to_string()
}

fn codex_meta(id: &str) -> String {
    json!({
        "timestamp": "2026-10-25T10:00:00Z",
        "type": "session_meta",
        "payload": {"id": id, "source": "cli"}
    })
    .to_string()
}

fn codex_message(i: usize, text: &str) -> String {
    json!({
        "timestamp": "2026-10-25T10:00:00Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        },
        "seq": i
    })
    .to_string()
}

fn write_lines(path: &Path, lines: &[String]) {
    let mut body = lines.join("\n");
    body.push('\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("fixture parent dir");
    }
    fs::write(path, body).expect("write fixture file");
}

fn write_zst(path: &Path, text: &str) {
    let encoded = zstd::stream::encode_all(text.as_bytes(), 3).expect("zstd encode");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("fixture parent dir");
    }
    fs::write(path, encoded).expect("write zst fixture");
}

/// One synthetic three-source world plus its archive and cache roots.
struct World {
    env: TestEnv,
    archive_root: PathBuf,
    cache_root: PathBuf,
    claude_root: PathBuf,
    claude_b: PathBuf,
    codex_root: PathBuf,
    codex_a: PathBuf,
    opencode_root: PathBuf,
    opencode_db: PathBuf,
}

fn build_world(name: &str) -> World {
    let env = TestEnv::new();
    let archive_root = env.root(name);
    Archive::init(&archive_root).expect("init runtime root");
    let cache_root = env.root("cache");

    // Claude Code: two transcripts, each its own session.
    let claude_root = env.root("claude-projects");
    let project = claude_root.join("proj");
    let claude_a = project.join("aaaaaaaa-1111-4111-8111-111111111111.jsonl");
    let claude_b = project.join("bbbbbbbb-2222-4222-8222-222222222222.jsonl");
    write_lines(
        &claude_a,
        &[claude_line(
            "cla-ses-a",
            "u-a1",
            "live claude session 只在活源 needleclaudelive",
        )],
    );
    write_lines(
        &claude_b,
        &[claude_line("cla-ses-b", "u-b1", CLAUDE_TEXT_B)],
    );

    // Codex: one plain rollout, one compressed-only rollout.
    let codex_root = env.root("codex-home");
    let codex_a = codex_root
        .join("sessions")
        .join("2026")
        .join("10")
        .join("25")
        .join("rollout-a.jsonl");
    write_lines(
        &codex_a,
        &[codex_meta("codex-ses-a"), codex_message(1, CODEX_TEXT_A)],
    );
    write_zst(
        &codex_root
            .join("sessions")
            .join("2026")
            .join("10")
            .join("24")
            .join("rollout-b.jsonl.zst"),
        &format!(
            "{}\n{}\n",
            codex_meta("codex-ses-b"),
            codex_message(1, CODEX_TEXT_B_ZST)
        ),
    );

    // OpenCode: a V2 database that also carries V1 tables (both generations
    // coexist in the real database; V2 wins the probe).
    let opencode_root = env.root("opencode-home");
    let opencode_db = opencode_root.join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&opencode_db).expect("opencode db");
        conn.execute_batch(support::V1_SCHEMA).expect("v1 tables");
        conn.execute_batch(support::V2_SCHEMA).expect("v2 tables");
        for (session, message, text) in [
            (
                "oc-ses-a",
                "sm-a1",
                "opencode V2 活源会话 needleopencodelive",
            ),
            ("oc-ses-b", "sm-b1", OPENCODE_TEXT_B),
        ] {
            conn.execute(
                "INSERT INTO session_v2 (id, title, directory, time_created, time_updated, parent_id) \
                 VALUES (?1, ?2, 'C:/tmp', 1, 2, NULL)",
                rusqlite::params![session, session],
            )
            .expect("insert session");
            conn.execute(
                "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
                 VALUES (?1, ?2, 1, 'user', 3, ?3)",
                rusqlite::params![message, session, json!({"text": text}).to_string()],
            )
            .expect("insert message");
        }
        // ses-both: the V2 side of a migrated session (live; the live index
        // covers it).
        conn.execute(
            "INSERT INTO session_v2 (id, title, directory, time_created, time_updated, parent_id)              VALUES ('ses-both', 'both', 'C:/tmp', 1, 2, NULL)",
            [],
        )
        .expect("insert both session");
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data)              VALUES ('sm-both', 'ses-both', 1, 'user', 3, ?1)",
            rusqlite::params![json!({"text": "both gen 会话 needleopencodebothv2"}).to_string()],
        )
        .expect("insert both message");

        // V1 rows: one V1-only session (never migrated, invisible to the live
        // V2 index) with text and tool parts, plus the V1 copy of a session
        // that ALSO exists in V2 (migrated; V2 must win).
        for (sql, params) in [
            (
                "INSERT INTO session (id, parent_id, title, time_created, time_updated) \
                 VALUES (?1, NULL, ?2, 10, 20)",
                rusqlite::params!["v1-solo", "v1 only session"],
            ),
            (
                "INSERT INTO message (id, session_id, time_created, time_updated, data) \
                 VALUES (?1, 'v1-solo', 30, 40, ?2)",
                rusqlite::params!["vm-1", json!({"role": "user", "id": "vm-1"}).to_string()],
            ),
            (
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) \
                 VALUES (?1, 'vm-1', 'v1-solo', 30, 40, ?2)",
                rusqlite::params![
                    "vp-1",
                    json!({"type": "text", "text": "V1-only 会话 needleopencodevone"}).to_string()
                ],
            ),
            (
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) \
                 VALUES (?1, 'vm-1', 'v1-solo', 31, 41, ?2)",
                rusqlite::params![
                    "vp-2",
                    json!({"type": "tool", "tool": "bash",
                           "state": {"input": {"cmd": "ls"},
                                     "output": "v1 tool 输出 needleopencodevtwo"}})
                    .to_string()
                ],
            ),
            (
                "INSERT INTO session (id, parent_id, title, time_created, time_updated) \
                 VALUES ('ses-both', NULL, 'both', 10, 20)",
                &[],
            ),
            (
                "INSERT INTO message (id, session_id, time_created, time_updated, data) \
                 VALUES ('vm-both', 'ses-both', 30, 40, ?1)",
                rusqlite::params![json!({"role": "user"}).to_string()],
            ),
            (
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) \
                 VALUES ('vp-both', 'vm-both', 'ses-both', 30, 40, ?1)",
                rusqlite::params![
                    json!({"type": "text", "text": "V1 副本 needleopencodebothv1"}).to_string()
                ],
            ),
        ] {
            conn.execute(sql, params).expect("insert v1 fixture row");
        }
    }

    World {
        env,
        archive_root,
        cache_root,
        claude_root,
        claude_b,
        codex_root,
        codex_a,
        opencode_root,
        opencode_db,
    }
}

impl World {
    fn config_value(
        &self,
        archive_enabled: bool,
        with_archive: bool,
        embedding: Option<Value>,
    ) -> Value {
        let mut sources = vec![
            json!({"source_id": "claude_code", "kind": "claude_code", "root": self.claude_root.to_string_lossy(), "enabled": true}),
            json!({"source_id": "codex", "kind": "codex", "root": self.codex_root.to_string_lossy(), "enabled": true}),
            json!({"source_id": "opencode", "kind": "opencode", "root": self.opencode_root.to_string_lossy(), "enabled": true}),
        ];
        let mut order = vec!["claude_code", "codex", "opencode"];
        if with_archive {
            sources.push(json!({
                "source_id": "archive",
                "kind": "archive",
                "root": self.archive_root.to_string_lossy(),
                "enabled": archive_enabled
            }));
            // v2 validation: source_order covers the *enabled* source ids only;
            // an archive source kept for capture (enabled:false) stays outside.
            if archive_enabled {
                order.push("archive");
            }
        }
        let mut value = json!({
            "version": 2,
            "sources": sources,
            "source_order": order,
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": self.cache_root.to_string_lossy()
        });
        if let Some(spec) = embedding {
            value["interpreter"]["embedding"] = spec;
        }
        value
    }

    fn write_config(&self, value: &Value) -> PathBuf {
        self.env.write_json("recall.json", value)
    }

    fn capture_all(&self, config: &Path) {
        self.capture_all_with_root(config, None)
    }

    fn capture_all_with_root(&self, config: &Path, root: Option<&Path>) {
        let parsed = load_config(config).expect("config loads");
        let options = agent_memory::capture_all::CaptureAllOptions {
            root: root.map(|path| path.to_string_lossy().to_string()),
            domain: "default".to_string(),
            only_source: None,
            session_since: None,
            plan: false,
            skip_if_locked: false,
        };
        let (report, code) =
            agent_memory::capture_all::capture_all(&parsed, &options).expect("capture-all runs");
        assert_eq!(
            code,
            0,
            "capture-all failed: {}",
            serde_json::to_string(&report).unwrap()
        );
        assert_eq!(report.ok, true, "capture-all not ok");
    }

    fn index(&self, config: &Path) -> Vec<Value> {
        let parsed = load_config(config).expect("config loads");
        let reports = index_all(&parsed, None, false).expect("index runs");
        reports
            .iter()
            .map(|report| serde_json::to_value(report).expect("report json"))
            .collect()
    }

    fn search(&self, config: &Path, request: Value) -> Value {
        let parsed = load_config(config).expect("config loads");
        let request = SearchRequest::parse(&request).expect("request parses");
        let response = memory_search(&parsed, &request);
        assert_eq!(response.exit_code, 0, "search failed");
        serde_json::to_value(&response).expect("response json")
    }

    fn read(&self, config: &Path, reference: &Value) -> Value {
        let parsed = load_config(config).expect("config loads");
        let request = ReadRequest::parse(&json!({"ref": reference, "max_bytes": 65536}))
            .expect("read parses");
        let response = memory_read(&parsed, &request);
        assert_eq!(response.exit_code, 0, "read failed");
        serde_json::to_value(&response).expect("response json")
    }

    /// Same, with a context window — the archive-fallback readback must place
    /// the hit inside its session's part list exactly like a live ref (the
    /// coordinate comparison ignores the `archive_fallback` marker).
    fn read_with_context(
        &self,
        config: &Path,
        reference: &Value,
        before: i64,
        after: i64,
    ) -> Value {
        let parsed = load_config(config).expect("config loads");
        let request = ReadRequest::parse(&json!({
            "ref": reference,
            "max_bytes": 65536,
            "context_before": before,
            "context_after": after,
        }))
        .expect("read parses");
        let response = memory_read(&parsed, &request);
        assert_eq!(response.exit_code, 0, "context read failed");
        serde_json::to_value(&response).expect("response json")
    }

    fn index_report<'a>(&'a self, reports: &'a [Value], source_id: &str) -> &'a Value {
        reports
            .iter()
            .find(|report| report["source_id"] == json!(source_id))
            .unwrap_or_else(|| panic!("source {source_id} missing from index report"))
    }

    /// Deterministic hash over every file under `root` (path + bytes).
    fn tree_hash(root: &Path) -> u64 {
        let mut paths: Vec<PathBuf> = Vec::new();
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).expect("read_dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        walk(root, &mut paths);
        paths.sort();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for path in paths {
            let rel = path.strip_prefix(root).expect("relative").to_string_lossy();
            for byte in rel.as_bytes() {
                hash = (hash ^ *byte as u64).wrapping_mul(0x1000_0000_01b3);
            }
            let bytes = fs::read(&path).expect("read for hash");
            for byte in bytes {
                hash = (hash ^ byte as u64).wrapping_mul(0x1000_0000_01b3);
            }
        }
        hash
    }
}

fn hits_of(response: &Value) -> Vec<&Value> {
    response["results"]
        .as_array()
        .expect("results")
        .iter()
        .collect()
}

fn hit_by_needle<'a>(response: &'a Value, needle: &str) -> &'a Value {
    hits_of(response)
        .into_iter()
        .find(|hit| {
            hit["snippet"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
        })
        .unwrap_or_else(|| panic!("no hit mentions {needle}: {response}"))
}

fn first_ref(hit: &Value) -> &Value {
    &hit["ref"]
}

fn embedding() -> Value {
    json!({
        "model_id": "fake-hash-v1",
        "dimension": 32,
        "normalization": "l2",
        "backend": "fake"
    })
}

// ---------------------------------------------------------------------------
// 1. Claude: deleted transcript answered from the archive (exact + hybrid +
//    byte-exact readback); the live session stays origin=live.
// ---------------------------------------------------------------------------

#[test]
fn claude_deleted_session_is_indexed_from_archive_and_reads_back() {
    let world = build_world("s5-claude");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);

    // The session disappears from the live source (Claude cleanup).
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    let reports = world.index(&config);
    let claude = world.index_report(&reports, "claude_code");
    assert_eq!(claude["detail"]["archive"]["status"], "ok");
    assert_eq!(claude["detail"]["archive"]["archive_only_sessions"], 1);

    // Exact: the deleted session is hit, marked origin=archive.
    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleclaudearchive");
    assert_eq!(hit["origin"], "archive");
    assert_eq!(hit["ref"]["locator"]["session_id"], "cla-ses-b");

    // The live session is marked origin=live.
    let response = world.search(
        &config,
        json!({"query": "needleclaudelive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleclaudelive");
    assert_eq!(hit["origin"], "live");

    // Default mode (auto → hybrid with the fake embedding) finds it too.
    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleclaudearchive");
    assert_eq!(hit["origin"], "archive");

    // Readback is byte-exact against the original record projection, and the
    // range fingerprint check passes (memory_read verifies it fail-closed).
    let read = world.read(&config, first_ref(hit));
    assert_eq!(read["text"], json!(CLAUDE_TEXT_B));
    assert_eq!(
        read["range_sha256"],
        hit["ref"]["fingerprint"]["range_sha256"]
    );

    // Context window across the splice boundary works for an archive ref
    // (rework 3: the position check ignores the archive_fallback marker).
    let context_read = world.read_with_context(&config, first_ref(hit), 1, 1);
    let context_text: String = context_read["segments"]
        .as_array()
        .expect("segments")
        .iter()
        .map(|segment| segment["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("");
    assert!(
        context_text.contains(CLAUDE_TEXT_B),
        "context read must contain the referenced text"
    );

    // Coverage carries the fallback facts.
    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let detail = &response["source_status"][0]["detail"];
    assert_eq!(detail["coverage"]["archive_only_sessions"], 1);
    assert_eq!(
        detail["coverage"]["archive_root"],
        json!(world.archive_root.to_string_lossy())
    );
}

// ---------------------------------------------------------------------------
// 2. Codex: a deleted plain rollout and a compressed-only rollout both come
//    back from the archive, exact and readable.
// ---------------------------------------------------------------------------

#[test]
fn streamed_large_codex_replays_tail_across_frames_and_preserves_old_refs() {
    let world = build_world("streamed-codex-tail");
    let config = world.write_config(&world.config_value(false, true, None));
    // Legal JSONL, modest records, very compressible storage. Put the hit
    // beyond the memory ceiling, then append a second capture generation tail.
    let path = world
        .codex_root
        .join("sessions/2026/10/24/rollout-b.jsonl.zst");
    let padding = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(1024 * 1024)).repeat(65);
    let body = format!(
        "{}\n{padding}{}\n",
        codex_meta("codex-ses-large"),
        codex_message(66, "latehitcodexlarge")
    );
    fs::write(&world.codex_a, &body).unwrap();
    write_zst(
        &path,
        &body
            .replace("codex-ses-large", "codex-ses-zip")
            .replace("latehitcodexlarge", "latehitcodexzip"),
    );
    world.capture_all(&config);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&world.codex_a)
        .unwrap();
    writeln!(file, "{}", codex_message(67, "latehitcodexappend")).unwrap();
    drop(file);
    world.capture_all(&config);
    fs::remove_file(&world.codex_a).unwrap();
    fs::remove_file(&path).unwrap();
    let reports = world.index(&config);
    let report = world.index_report(&reports, "codex");
    assert_eq!(report["detail"]["archive"]["status"], "ok", "{report}");
    assert_eq!(report["detail"]["archive"]["archive_only_sessions"], 2);
    for term in ["latehitcodexlarge", "latehitcodexzip", "latehitcodexappend"] {
        let query = json!({"query":term,"sources":["codex"],"mode":"exact"});
        let result = world.search(&config, query);
        let hit = hit_by_needle(&result, term);
        assert_eq!(hit["origin"], "archive");
        let reference = first_ref(hit);
        assert!(world.read(&config, reference)["text"]
            .as_str()
            .unwrap()
            .contains(term));
    }
    // The explicitly enabled archive provider has its own lexical object
    // cache and readback path. Neither may treat a large carrier as corrupt
    // or return a valid early span after its tail has been changed.
    let direct = world.write_config(&world.config_value(true, true, None));
    let reply = world.search(
        &direct,
        json!({
            "query":"latehitcodexlarge","sources":["archive"],"mode":"exact",
            "budget":{"max_bytes_per_source": 268435456, "max_elapsed_ms_per_source": 120000}
        }),
    );
    let reference = first_ref(hit_by_needle(&reply, "latehitcodexlarge"));
    assert!(world.read(&direct, reference)["text"]
        .as_str()
        .unwrap()
        .contains("latehitcodexlarge"));
    let archive = Archive::open(&world.archive_root).unwrap();
    let manifests = archive.manifests().unwrap();
    let object = manifests
        .iter()
        .filter(|m| m.source.path.contains("rollout-a.jsonl"))
        .flat_map(|m| &m.objects)
        .find(|o| o.bytes > 64 * 1024 * 1024)
        .unwrap();
    let sha = &object.sha256;
    assert!(archive.reader("default").read_object(sha).is_err());
    let plain = world
        .archive_root
        .join("archive/objects")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(sha);
    let path = if plain.exists() {
        plain
    } else {
        plain.with_extension("zst")
    };
    let held = world.archive_root.join("original-intact");
    fs::rename(&path, &held).unwrap();
    let mut forged = body.into_bytes();
    forged[211] ^= 1;
    if path.extension().is_some_and(|e| e == "zst") {
        fs::write(&path, zstd::stream::encode_all(&forged[..], 1).unwrap()).unwrap();
    } else {
        fs::write(&path, &forged).unwrap();
    }
    let parsed = load_config(&direct).unwrap();
    let request = ReadRequest::parse(&json!({"ref":reference})).unwrap();
    assert!(memory_read(&parsed, &request).segments.is_empty());
    fs::remove_file(&path).unwrap();
    fs::rename(held, &path).unwrap();
    assert!(world.read(&direct, reference)["text"]
        .as_str()
        .unwrap()
        .contains("latehitcodexlarge"));
}

#[test]
fn codex_deleted_session_comes_from_archive_and_compressed_stays_live() {
    let world = build_world("s5-codex");
    let config = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config);

    fs::remove_file(&world.codex_a).expect("delete live rollout");
    let reports = world.index(&config);
    let codex = world.index_report(&reports, "codex");
    // codex-ses-a is gone from the live source; codex-ses-b still exists as a
    // `.jsonl.zst` carrier and is indexed live (a compression is not a deletion).
    assert_eq!(codex["detail"]["archive"]["archive_only_sessions"], 1);

    let deleted = world.search(
        &config,
        json!({"query": "needlecodexarchive", "mode": "exact", "sources": ["codex"], "limit": 10}),
    );
    let deleted_hit = hit_by_needle(&deleted, "needlecodexarchive");
    assert_eq!(deleted_hit["origin"], "archive");
    let read = world.read(&config, first_ref(deleted_hit));
    let text = read["text"].as_str().expect("readback text");
    assert!(
        text.contains("needlecodexarchive"),
        "readback must contain the needle: {text}"
    );

    // The compressed session is answered by the live source, not the archive.
    let compressed = world.search(
        &config,
        json!({"query": "needlecodexzst", "mode": "exact", "sources": ["codex"], "limit": 10}),
    );
    let compressed_hit = hit_by_needle(&compressed, "needlecodexzst");
    assert_eq!(compressed_hit["origin"], "live");
    let read = world.read(&config, first_ref(compressed_hit));
    let text = read["text"].as_str().expect("readback text");
    assert!(
        text.contains("needlecodexzst"),
        "readback must contain the needle: {text}"
    );
}

// ---------------------------------------------------------------------------
// 3. OpenCode: a session deleted from the V2 database (rows removed, V1 tables
//    untouched) is answered from the evidence; the SQLite delta record `read`
//    fix (N5) works on the same archive.
// ---------------------------------------------------------------------------

#[test]
fn opencode_invalid_payloads_are_retried_and_never_registered_empty() {
    let world = build_world("incomplete-opencode");
    let config = world.write_config(&world.config_value(false, true, None));
    {
        let db = rusqlite::Connection::open(&world.opencode_db).unwrap();
        db.execute(
            "UPDATE session_message SET data='not-json' WHERE session_id='oc-ses-b'",
            [],
        )
        .unwrap();
    }
    world.capture_all(&config);
    {
        let db = rusqlite::Connection::open(&world.opencode_db).unwrap();
        db.execute_batch(
            "DELETE FROM session_message WHERE session_id='oc-ses-b';
            DELETE FROM session_v2 WHERE id='oc-ses-b';",
        )
        .unwrap();
    }
    for _ in 0..2 {
        let reports = world.index(&config);
        let report = world.index_report(&reports, "opencode");
        let archive = &report["detail"]["archive"];
        assert_eq!(archive["status"], "failed", "{report}");
        assert!(archive["invalid_rows"].as_u64().unwrap() > 0);
        assert_eq!(archive["unretrievable"].get("empty_carrier"), None);
    }
}

#[test]
fn opencode_deleted_session_and_sqlite_record_read() {
    let world = build_world("s5-opencode");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    // First capture: the baseline of the whole database.
    world.capture_all(&config);

    // A second capture records a delta batch (new rows for session A) — the
    // evidence shape behind the `read --sha256 <record>` defect.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
             VALUES ('sm-a2', 'oc-ses-a', 2, 'user', 9, ?1)",
            rusqlite::params![json!({"text": "opencode V2 增量 needleopencodelive"}).to_string()],
        )
        .expect("insert delta message");
    }
    world.capture_all(&config);

    // The session then disappears from the live source (row deletion, like the
    // real OpenCode cleanup) and the deletion itself is captured: the delete
    // delta carries the full `before` rows, so the mirror keeps the
    // pre-deletion state and the session stays recoverable.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "DELETE FROM session_message WHERE session_id = 'oc-ses-b'",
            [],
        )
        .expect("delete messages");
        conn.execute("DELETE FROM session_v2 WHERE id = 'oc-ses-b'", [])
            .expect("delete session");
    }
    world.capture_all(&config);

    let reports = world.index(&config);
    let opencode = world.index_report(&reports, "opencode");
    assert_eq!(opencode["detail"]["archive"]["status"], "ok");
    // oc-ses-b (deleted, kept) + v1-solo (V1-only). ses-both and oc-ses-a are
    // live, so they are not counted.
    assert_eq!(opencode["detail"]["archive"]["archive_only_sessions"], 2);

    // Rework 1: the deletion was captured (a delete delta is committed), yet
    // the session stays recoverable: the fallback serves its pre-deletion
    // state with origin=archive and the deletion timestamp.
    for mode in ["exact", "hybrid"] {
        let response = world.search(
            &config,
            json!({"query": "needleopencodearchive", "mode": mode, "sources": ["opencode"], "limit": 10}),
        );
        let hit = hit_by_needle(&response, "needleopencodearchive");
        assert_eq!(hit["origin"], "archive", "mode {mode}");
        assert_eq!(hit["ref"]["locator"]["session_id"], "oc-ses-b");
        assert!(
            hit.get("deleted_at").is_some_and(|value| value.is_string()),
            "deleted session hit must carry deleted_at: {hit}"
        );
        let read = world.read(&config, first_ref(hit));
        assert_eq!(read["text"], json!(OPENCODE_TEXT_B));
    }

    // deleted_at equals the deleting delta's observation time (ISO, second
    // precision, UTC).
    let archive = Archive::open(&world.archive_root).expect("open archive");
    let delete_observed_at_ms = archive
        .manifests()
        .expect("manifests")
        .iter()
        .filter_map(|manifest| manifest.source.sqlite.as_ref())
        .filter(|sqlite| sqlite.capture_seq >= 3)
        .map(|sqlite| sqlite.observed_at_ms)
        .min()
        .expect("delete delta batch exists");
    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodearchive");
    let expected = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(delete_observed_at_ms)
        .expect("valid stamp")
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert_eq!(hit["deleted_at"], json!(expected));

    // The session re-created in the live source under the same id wins.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "INSERT INTO session_v2 (id, title, directory, time_created, time_updated, parent_id) \
             VALUES ('oc-ses-b', 'recreated', 'C:/tmp', 50, 60, NULL)",
            [],
        )
        .expect("recreate session");
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
             VALUES ('sm-b2', 'oc-ses-b', 1, 'user', 61, ?1)",
            rusqlite::params![json!({"text": OPENCODE_TEXT_B}).to_string()],
        )
        .expect("recreate message");
    }
    world.index(&config);
    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 20}),
    );
    let hits = hits_of(&response);
    assert_eq!(hits.len(), 1, "one session, one hit after recreation");
    assert_eq!(hits[0]["origin"], "live");
    assert!(
        hits[0].get("deleted_at").is_none(),
        "live hit has no deleted_at"
    );

    // The live session is untouched.
    let response = world.search(
        &config,
        json!({"query": "needleopencodelive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodelive");
    assert_eq!(hit["origin"], "live");

    // N5: `agent-memory read --sha256 <record>` resolves an OpenCode SQLite
    // delta record (the offset addresses the decompressed batch payload).
    let archive = Archive::open(&world.archive_root).expect("open archive");
    let manifests = archive.manifests().expect("manifests");
    let mut delta_record = None;
    for manifest in manifests.iter() {
        if manifest.source.kind == "sqlite" && !manifest.records.is_empty() {
            delta_record = Some(manifest.records[0].clone());
        }
    }
    let record = delta_record.expect("sqlite delta records exist after the deletion capture");
    let out_dir = world.env.root("read-out");
    let out_file = out_dir.join("record.json");
    let cli = std::process::Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args([
            "read",
            "--root",
            &world.archive_root.to_string_lossy(),
            "--domain",
            "default",
            "--sha256",
            &record.sha256,
            "--out",
            &out_file.to_string_lossy(),
        ])
        .output()
        .expect("run agent-memory read");
    assert!(
        cli.status.success(),
        "read --sha256 failed: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let bytes = fs::read(&out_file).expect("record bytes");
    assert_eq!(
        agent_memory::archive::hex_sha256(&bytes),
        record.sha256,
        "record readback is hash-verified"
    );
    let line: Value = serde_json::from_slice(&bytes).expect("delta line is JSON");
    assert_eq!(line["table"], json!("session_message"));
}

// ---------------------------------------------------------------------------
// 3b. V1-only sessions (never migrated to V2, invisible to the live index)
//     are covered by the fallback; a V1/V2 same-id session is served from V2
//     only.
// ---------------------------------------------------------------------------

#[test]
fn missing_sqlite_evidence_is_not_a_missing_session_and_retries() {
    #[cfg(feature = "test-hooks")]
    if let Some(config) = std::env::var_os("AM_TEST_SYNTHETIC_REF_CONFIG") {
        use std::io::Write;
        let config = load_config(Path::new(&config)).unwrap();
        let value =
            serde_json::from_str::<Value>(&std::env::var("AM_TEST_SYNTHETIC_REF_QUERY").unwrap())
                .unwrap();
        let req = ReadRequest::parse(&value).unwrap();
        agent_memory::recall::test_hooks::set_hook(
            "archive_private_session_ready",
            Some(std::sync::Arc::new(|| {
                println!("SYNTHETIC_SESSION_READY");
                std::io::stdout().flush().unwrap();
                std::thread::sleep(std::time::Duration::from_secs(30));
            })),
        );
        let _ = memory_read(&config, &req);
        panic!("child survived interruption");
    }
    let world = build_world("opencode-committed-evidence-retry");
    let config = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config);
    world.index(&config);
    let reply = world.search(
        &config,
        json!({"query":"needleopencodevone","mode":"exact","sources":["opencode"]}),
    );
    let reference = first_ref(hit_by_needle(&reply, "needleopencodevone"));
    let parsed = load_config(&config).unwrap();
    let req = ReadRequest::parse(&json!({"ref":reference,"max_bytes":65536})).unwrap();
    let archive = Archive::open(&world.archive_root).unwrap();
    let manifests = archive.manifests().unwrap();
    let sha = &manifests
        .iter()
        .filter_map(|m| m.source.sqlite.as_ref())
        .flat_map(|m| &m.baseline_chunks)
        .find(|c| c.table == "session")
        .unwrap()
        .sha256;
    let path = world
        .archive_root
        .join("archive/objects")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(sha);
    let actual = if path.exists() {
        path
    } else {
        path.with_extension("zst")
    };
    let held = world.archive_root.join("intact-session-chunk");
    fs::remove_dir_all(world.cache_root.join("archive-inventory/rows")).unwrap();
    fs::rename(&actual, &held).unwrap();
    let failed = memory_read(&parsed, &req);
    assert_eq!(failed.code, Some("REF_READ_FAILED"), "{failed:?}");
    assert!(failed.segments.is_empty());
    fs::rename(held, actual).unwrap();
    #[cfg(feature = "test-hooks")]
    {
        use std::io::BufRead;
        // Kill this executable after real evidence replay and before reader
        // handoff. No destructor or janitor may be needed for the database.
        let isolated = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "missing_sqlite_evidence_is_not_a_missing_session_and_retries",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("AM_TEST_SYNTHETIC_REF_CONFIG", &config)
            .env(
                "AM_TEST_SYNTHETIC_REF_QUERY",
                json!({"ref":reference,"max_bytes":65536}).to_string(),
            )
            .env("TMPDIR", isolated.path())
            .env("TMP", isolated.path())
            .env("TEMP", isolated.path())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        let ready = output
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains("SYNTHETIC_SESSION_READY"));
        let alive = child.try_wait().unwrap().is_none();
        let during = std::fs::read_dir(isolated.path()).unwrap().count();
        if alive {
            child.kill().unwrap();
        }
        let result = child.wait().unwrap();
        assert!(
            ready && alive && !result.success(),
            "child did not reach the evidence readback"
        );
        assert_eq!(during, 0);
        assert_eq!(std::fs::read_dir(isolated.path()).unwrap().count(), 0);
        assert!(!world.cache_root.join("archive-inventory/rows").exists());
    }
    let restored = memory_read(&parsed, &req);
    assert_eq!(restored.exit_code, 0, "{restored:?}");
    assert!(!restored.segments.is_empty());
}

#[test]
fn opencode_v1_only_sessions_are_covered() {
    let world = build_world("s5-opencode-v1");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    let reports = world.index(&config);
    let opencode = world.index_report(&reports, "opencode");
    assert_eq!(opencode["detail"]["archive"]["status"], "ok");
    // v1-solo is the only never-migrated session without a live V2 row;
    // ses-both and oc-ses-a are live.
    assert_eq!(opencode["detail"]["archive"]["archive_only_sessions"], 1);

    // V1-only text: hit from the evidence, origin=archive, V1 locator.
    let response = world.search(
        &config,
        json!({"query": "needleopencodevone", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodevone");
    assert_eq!(hit["origin"], "archive");
    assert_eq!(hit["ref"]["schema_gen"], "sqlite-v1");
    assert_eq!(hit["ref"]["locator"]["session_id"], "v1-solo");
    assert_eq!(hit["ref"]["locator"]["message_id"], "vm-1");
    assert_eq!(hit["ref"]["locator"]["part_id"], "vp-1");
    let read = world.read(&config, first_ref(hit));
    assert_eq!(read["text"], json!("V1-only 会话 needleopencodevone"));

    // V1-only tool output: separate channel, same unit shape as V2, readable.
    let response = world.search(
        &config,
        json!({"query": "needleopencodevtwo", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodevtwo");
    assert_eq!(hit["origin"], "archive");
    assert_eq!(hit["kind"], "tool_output");
    assert_eq!(hit["ref"]["locator"]["part_id"], "vp-2");
    let read = world.read(&config, first_ref(hit));
    assert!(
        read["text"]
            .as_str()
            .is_some_and(|text| text.contains("needleopencodevtwo")),
        "tool output readback: {read}"
    );

    // The V1 copy of a migrated session never surfaces: the session answers
    // from its V2 (live) rows only.
    let response = world.search(
        &config,
        json!({"query": "needleopencodebothv2", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodebothv2");
    assert_eq!(hit["origin"], "live");
    let response = world.search(
        &config,
        json!({"query": "needleopencodebothv1", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    assert!(
        hits_of(&response).is_empty(),
        "the V1 copy of a migrated session must not be indexed: {response}"
    );

    // Hybrid covers the V1-only session too.
    let response = world.search(
        &config,
        json!({"query": "needleopencodevone", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodevone");
    assert_eq!(hit["origin"], "archive");
}

// ---------------------------------------------------------------------------
// 3c. Deleting only some child rows of a live session never mixes the
//     deletion back in: the session stays live-first (no archive rows, no
//     deleted_at).
// ---------------------------------------------------------------------------

#[test]
fn opencode_partial_child_deletion_keeps_live_priority() {
    let world = build_world("s5-opencode-partial");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);

    // Delete one child row of a session that stays in the live source, then
    // capture: the delete delta is committed, but the session itself is still
    // live, so the fallback must not touch it at all.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute("DELETE FROM session_message WHERE id = 'sm-a1'", [])
            .expect("delete one message");
    }
    world.capture_all(&config);
    world.index(&config);

    let reports = world.index(&config);
    let opencode = world.index_report(&reports, "opencode");
    assert_eq!(opencode["detail"]["archive"]["status"], "ok");
    // Only the never-migrated V1 session is archive-only; oc-ses-a stays live
    // (its session_v2 row exists even though its only message was deleted).
    assert_eq!(opencode["detail"]["archive"]["archive_only_sessions"], 1);

    let response = world.search(
        &config,
        json!({"query": "needleopencodelive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    for hit in hits_of(&response) {
        assert_eq!(hit["origin"], "live", "live session stays live: {hit}");
        assert!(
            hit.get("deleted_at").is_none(),
            "a live session carries no deleted_at: {hit}"
        );
    }
}

// ---------------------------------------------------------------------------
// 3d. Rework 2 / B1: an incremental run must notice deletions even when the
//     total row count does not drop (other sessions grow).
// ---------------------------------------------------------------------------

#[test]
fn opencode_incremental_session_deletion_with_growth() {
    let world = build_world("s5-r2-del-session");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    world.index(&config);
    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    assert_eq!(
        hit_by_needle(&response, "needleopencodearchive")["origin"],
        "live"
    );

    // Delete oc-ses-b while oc-ses-a grows: the total row count rises, so the
    // old full-rebuild trigger never fires.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "DELETE FROM session_message WHERE session_id = 'oc-ses-b'",
            [],
        )
        .expect("delete messages");
        conn.execute("DELETE FROM session_v2 WHERE id = 'oc-ses-b'", [])
            .expect("delete session");
        for (id, seq) in [("sm-a2", 2), ("sm-a3", 3)] {
            conn.execute(
                "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
                 VALUES (?1, 'oc-ses-a', ?2, 'user', 9, ?3)",
                rusqlite::params![
                    id,
                    seq,
                    json!({"text": format!("opencode V2 growth {id}")}).to_string()
                ],
            )
            .expect("insert growth message");
        }
    }
    world.capture_all(&config);
    let reports = world.index(&config);
    let opencode = world.index_report(&reports, "opencode");
    assert_eq!(opencode["status"], "updated");
    // oc-ses-b (deleted, kept) + v1-solo (V1-only).
    assert_eq!(opencode["detail"]["archive"]["archive_only_sessions"], 2);

    // The deleted session is served from the archive, not as a dead live hit.
    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleopencodearchive");
    assert_eq!(hit["origin"], "archive");
    assert!(hit.get("deleted_at").is_some());
    let read = world.read(&config, first_ref(hit));
    assert_eq!(read["text"], json!(OPENCODE_TEXT_B));

    // The growing session stays live, its new rows are indexed.
    let response = world.search(
        &config,
        json!({"query": "growth sm-a3", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "sm-a3");
    assert_eq!(hit["origin"], "live");
}

#[test]
fn opencode_incremental_child_row_deletion() {
    let world = build_world("s5-r2-del-child");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    world.index(&config);

    // Delete one child row of a live session while another session grows: the
    // total row count stays constant.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute("DELETE FROM session_message WHERE id = 'sm-a1'", [])
            .expect("delete one message");
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
             VALUES ('sm-b2', 'oc-ses-b', 2, 'user', 9, ?1)",
            rusqlite::params![json!({"text": "oc-ses-b growth row"}).to_string()],
        )
        .expect("insert growth message");
    }
    world.capture_all(&config);
    let reports = world.index(&config);
    let opencode = world.index_report(&reports, "opencode");
    assert_eq!(opencode["status"], "updated");
    // The live session stays live; only the never-migrated V1 session is
    // archive-only.
    assert_eq!(opencode["detail"]["archive"]["archive_only_sessions"], 1);

    // The deleted row is gone from the index entirely: no dead live hit.
    let response = world.search(
        &config,
        json!({"query": "needleopencodelive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    assert!(
        hits_of(&response).is_empty(),
        "the deleted row must not be returned at all: {response}"
    );
    // Coverage counts the live sessions only (N4, strict pin: the archive
    // session is reported separately, so 3 live ≠ 4 archived − live union).
    let detail = &response["source_status"][0]["detail"];
    let sessions = detail["coverage"]["sessions"]
        .as_u64()
        .expect("sessions count");
    assert_eq!(
        sessions, 3,
        "live sessions counted, archive excluded: {detail}"
    );
}

// ---------------------------------------------------------------------------
// 3e. Rework 2 / B2: a session that returns to the live source with its
//     original (pre-watermark) timestamps switches back to origin=live.
// ---------------------------------------------------------------------------

#[test]
fn opencode_return_to_live_with_old_timestamps() {
    let world = build_world("s5-r2-return");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    world.index(&config);

    // Delete + capture + index: the session goes archive-only.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "DELETE FROM session_message WHERE session_id = 'oc-ses-b'",
            [],
        )
        .expect("delete messages");
        conn.execute("DELETE FROM session_v2 WHERE id = 'oc-ses-b'", [])
            .expect("delete session");
    }
    world.capture_all(&config);
    world.index(&config);
    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 10}),
    );
    assert_eq!(
        hit_by_needle(&response, "needleopencodearchive")["origin"],
        "archive"
    );

    let old_ref = first_ref(hit_by_needle(&response, "needleopencodearchive")).clone();
    // Restore the same identity but change the live body. Before another
    // capture/index cycle fallback must no longer answer for that session.
    {
        let conn = rusqlite::Connection::open(&world.opencode_db).expect("reopen db");
        conn.execute(
            "INSERT INTO session_v2 (id, title, directory, time_created, time_updated, parent_id) \
             VALUES ('oc-ses-b', 'restored', 'C:/tmp', 1, 2, NULL)",
            [],
        )
        .expect("restore session");
        conn.execute(
            "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
             VALUES ('sm-b1', 'oc-ses-b', 1, 'user', 3, ?1)",
            rusqlite::params![json!({"text": "restoredlivebody"}).to_string()],
        )
        .expect("restore message");
    }
    let parsed = load_config(&config).unwrap();
    for mode in ["exact", "hybrid"] {
        let request = SearchRequest::parse(
            &json!({"query":"needleopencodearchive","mode":mode,"sources":["opencode"],"limit":10}),
        )
        .unwrap();
        let reply = memory_search(&parsed, &request);
        assert!(reply.results.is_empty(), "{reply:?}");
        assert_eq!(reply.exit_code, 4, "{reply:?}");
        assert_eq!(
            serde_json::to_value(&reply).unwrap()["source_status"][0]["status"],
            "partial"
        );
    }
    assert_eq!(
        world.read(&config, &old_ref)["text"],
        json!(OPENCODE_TEXT_B)
    );
    rusqlite::Connection::open(&world.opencode_db)
        .unwrap()
        .execute(
            "UPDATE session_message SET data=?1 WHERE id='sm-b1'",
            [json!({"text":OPENCODE_TEXT_B}).to_string()],
        )
        .unwrap();
    world.capture_all(&config);
    world.index(&config);

    let response = world.search(
        &config,
        json!({"query": "needleopencodearchive", "mode": "exact", "sources": ["opencode"], "limit": 20}),
    );
    let hits = hits_of(&response);
    assert_eq!(
        hits.len(),
        1,
        "exactly one hit after the return: {response}"
    );
    assert_eq!(hits[0]["origin"], "live");
    assert!(hits[0].get("deleted_at").is_none());
}

// ---------------------------------------------------------------------------
// 3f. Rework 2 / B3: a carrier holding two session ids, only one of which
//     disappears - the surviving session must never gain archive rows.
// ---------------------------------------------------------------------------

#[test]
fn multi_session_carrier_only_missing_session_archived() {
    let world = build_world("s5-r2-multi");
    let config = world.write_config(&world.config_value(false, true, None));
    let project = world.claude_root.join("proj");
    write_lines(
        &project.join("shared.jsonl"),
        &[
            claude_line("sha-ses-a", "u-sha1", "shared a needle multi-shared-a"),
            claude_line("sha-ses-b", "u-shb1", "shared b needle multi-shared-b"),
        ],
    );
    write_lines(
        &project.join("solo.jsonl"),
        &[claude_line(
            "sha-ses-a",
            "u-solo1",
            "solo a needle multi-solo-a",
        )],
    );
    world.capture_all(&config);
    world.index(&config);

    // The shared carrier disappears; sha-ses-a stays live via solo.jsonl.
    fs::remove_file(project.join("shared.jsonl")).expect("delete shared carrier");
    world.capture_all(&config);
    world.index(&config);

    // The missing session is archived.
    let response = world.search(
        &config,
        json!({"query": "multi-shared-b", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "multi-shared-b");
    assert_eq!(hit["origin"], "archive");

    // The surviving session: its carrier copy is gone, its live copy remains -
    // exactly one hit, origin=live, and no archive row at all (B3 invariant).
    let response = world.search(
        &config,
        json!({"query": "multi-shared-a", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    assert!(
        hits_of(&response).is_empty(),
        "the deleted carrier copy of a live session must not come back: {response}"
    );
    let response = world.search(
        &config,
        json!({"query": "multi-solo-a", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "multi-solo-a");
    assert_eq!(hit["origin"], "live");

    // Direct index check: sha-ses-a must have no archive rows.
    let conn = rusqlite::Connection::open(
        world
            .cache_root
            .join("live")
            .join("claude_code")
            .join("fts.sqlite"),
    )
    .expect("open index");
    let mixed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM doc_keys WHERE session_id = 'sha-ses-a' AND origin = 'archive'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(mixed, 0, "no archive rows for the surviving session");
}

// ---------------------------------------------------------------------------
// 3g. Rework 2 / B4: mirror build and mirror-missing readback stay in the
//     seconds range on a 50k-row corpus.
// ---------------------------------------------------------------------------

#[test]
fn opencode_row_mirror_scale_is_seconds() {
    let env = TestEnv::new();
    let archive_root = env.root("scale-archive");
    Archive::init(&archive_root).expect("init runtime root");
    let cache_root = env.root("cache");
    let opencode_root = env.root("opencode-scale");
    let opencode_db = opencode_root.join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&opencode_db).expect("scale db");
        conn.execute_batch(support::V2_SCHEMA).expect("v2 tables");
        // 50 sessions x 1000 messages = 50 000 rows.
        conn.execute_batch("BEGIN").expect("begin");
        for session_index in 0..50u32 {
            let session = format!("ses-scale-{session_index:02}");
            conn.execute(
                "INSERT INTO session_v2 (id, title, directory, time_created, time_updated, parent_id) \
                 VALUES (?1, ?2, 'C:/tmp', 1, 2, NULL)",
                rusqlite::params![session, session],
            )
            .expect("insert session");
            for row_index in 0..1000u32 {
                conn.execute(
                    "INSERT INTO session_message (id, session_id, seq, type, time_created, data) \
                     VALUES (?1, ?2, ?3, 'user', 3, ?4)",
                    rusqlite::params![
                        format!("sm-{session_index:02}-{row_index:04}"),
                        session,
                        row_index,
                        json!({"text": format!("scale row {session_index} {row_index}")})
                            .to_string()
                    ],
                )
                .expect("insert message");
            }
        }
        conn.execute_batch("COMMIT").expect("commit");
    }
    let value = json!({
        "version": 2,
        "sources": [
            {"source_id": "opencode", "kind": "opencode", "root": opencode_root.to_string_lossy(), "enabled": true},
            {"source_id": "archive", "kind": "archive", "root": archive_root.to_string_lossy(), "enabled": false}
        ],
        "source_order": ["opencode"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache_root.to_string_lossy()
    });
    let config = env.write_json("recall.json", &value);
    let parsed = load_config(&config).expect("config loads");
    let options = agent_memory::capture_all::CaptureAllOptions {
        root: None,
        domain: "default".to_string(),
        only_source: None,
        session_since: None,
        plan: false,
        skip_if_locked: false,
    };
    let (report, code) =
        agent_memory::capture_all::capture_all(&parsed, &options).expect("baseline capture");
    assert_eq!(code, 0);
    assert_eq!(report.ok, true);

    // Delete one session (its rows leave the live source) and capture the
    // delete delta; the other sessions keep the row count up.
    {
        let conn = rusqlite::Connection::open(&opencode_db).expect("reopen db");
        conn.execute(
            "DELETE FROM session_message WHERE session_id = 'ses-scale-00'",
            [],
        )
        .expect("delete messages");
        conn.execute("DELETE FROM session_v2 WHERE id = 'ses-scale-00'", [])
            .expect("delete session");
    }
    let (report, code) =
        agent_memory::capture_all::capture_all(&parsed, &options).expect("delta capture");
    assert_eq!(code, 0);
    assert_eq!(report.ok, true);

    // First index: builds the row mirror (50k rows).
    let started = std::time::Instant::now();
    let reports = index_all(&parsed, None, false).expect("index runs");
    let index_ms = started.elapsed().as_millis() as u64;
    let opencode = reports
        .iter()
        .find(|report| report.source_id == "opencode")
        .expect("opencode report");
    assert_eq!(opencode.status, "built");
    eprintln!("B4 scale: first index (mirror build) = {index_ms} ms");

    let response = {
        let request = SearchRequest::parse(&json!(
            {"query": "\"scale row 0 500\"", "mode": "exact", "sources": ["opencode"], "limit": 10}
        ))
        .expect("request parses");
        let response = memory_search(&parsed, &request);
        assert_eq!(response.exit_code, 0);
        serde_json::to_value(&response).unwrap()
    };
    let hit = hit_by_needle(&response, "scale row 0 500");
    assert_eq!(hit["origin"], "archive");
    assert!(hit.get("deleted_at").is_some());
    let reference = first_ref(hit).clone();

    // Mirror-missing readback: materializes the delete-keeping state into a
    // temporary database.
    fs::remove_dir_all(cache_root.join("archive-inventory").join("rows")).expect("remove mirror");
    let read_started = std::time::Instant::now();
    let request =
        ReadRequest::parse(&json!({"ref": reference, "max_bytes": 65536})).expect("read parses");
    let outcome = memory_read(&parsed, &request);
    let read_ms = read_started.elapsed().as_millis() as u64;
    assert_eq!(outcome.exit_code, 0, "readback failed");
    eprintln!("B4 scale: mirror-missing readback = {read_ms} ms");

    // Seconds, not minutes (verifier measured 363 s / 41.7 s before).
    assert!(index_ms < 60_000, "first index took {index_ms} ms");
    assert!(
        read_ms < 60_000,
        "mirror-missing readback took {read_ms} ms"
    );
}

// ---------------------------------------------------------------------------
// 4. Identity: a session on both sides appears once (origin=live), and a
//    session returning to the live source replaces its archive rows.
// ---------------------------------------------------------------------------

#[test]
fn session_on_both_sides_appears_once_and_replacement_replaces() {
    let world = build_world("s5-dedupe");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);

    // Archive-only first.
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    world.index(&config);
    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 20}),
    );
    let hits = hits_of(&response);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["origin"], "archive");

    // The session returns to the live source (same content).
    write_lines(
        &world.claude_b,
        &[claude_line("cla-ses-b", "u-b1", CLAUDE_TEXT_B)],
    );
    world.index(&config);
    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 20}),
    );
    let hits = hits_of(&response);
    assert_eq!(hits.len(), 1, "one session, one hit: {response}");
    assert_eq!(hits[0]["origin"], "live");

    // The archive-only count follows the replacement.
    let reports = world.index(&config);
    let claude = world.index_report(&reports, "claude_code");
    assert_eq!(claude["detail"]["archive"]["archive_only_sessions"], 0);
}

// ---------------------------------------------------------------------------
// 5. An appended (append_range) Claude session reads back completely, with
//    context spanning the append boundary.
// ---------------------------------------------------------------------------

#[test]
fn appended_session_reads_back_across_the_append_boundary() {
    let world = build_world("s5-append");
    let config = world.write_config(&world.config_value(false, true, None));
    let claude_c = world
        .claude_root
        .join("proj")
        .join("cccccccc-3333-4333-8333-333333333333.jsonl");
    write_lines(
        &claude_c,
        &[claude_line(
            "cla-ses-c",
            "u-c1",
            "first part needleappendone",
        )],
    );
    world.capture_all(&config);
    // The session grows; the second capture archives an append_range.
    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&claude_c)
            .expect("append to transcript");
        writeln!(
            file,
            "{}",
            claude_line("cla-ses-c", "u-c2", "second part needleappendtwo")
        )
        .expect("append line");
    }
    world.capture_all(&config);

    fs::remove_file(&claude_c).expect("delete live transcript");
    world.index(&config);
    let parsed = load_config(&config).expect("config loads");
    for (needle, key, count) in [
        ("needleappendone", "context_after", 5),
        ("needleappendtwo", "context_before", 5),
    ] {
        let response = world.search(
            &config,
            json!({"query": needle, "mode": "exact", "sources": ["claude_code"], "limit": 10}),
        );
        let hit = hit_by_needle(&response, needle);
        assert_eq!(hit["origin"], "archive");
        let request = ReadRequest::parse(&json!({
            "ref": first_ref(hit),
            key: count,
            "max_bytes": 65536
        }))
        .expect("read request");
        let outcome = memory_read(&parsed, &request);
        assert_eq!(outcome.exit_code, 0, "context read failed");
        let value = serde_json::to_value(&outcome).unwrap();
        let text: String = value["segments"]
            .as_array()
            .map(|segments| {
                segments
                    .iter()
                    .filter_map(|segment| segment["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        assert!(
            text.contains("needleappendone") && text.contains("needleappendtwo"),
            "context must span the append boundary: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Without an archive source the build and answers are unchanged: no origin
//    key, no coverage archive keys, no detail.archive.
// ---------------------------------------------------------------------------

#[test]
fn without_archive_source_behavior_is_unchanged() {
    let world = build_world("s5-noarchive");
    let config = world.write_config(&world.config_value(false, false, None));
    // Without an archive source the driver needs an explicit --root.
    world.capture_all_with_root(&config, Some(&world.archive_root));
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    let reports = world.index(&config);
    let claude = world.index_report(&reports, "claude_code");
    assert!(
        claude["detail"].get("archive").is_none(),
        "no detail.archive without an archive source: {claude}"
    );
    let response = world.search(
        &config,
        json!({"query": "needleclaudelive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    for hit in hits_of(&response) {
        assert!(hit.get("origin").is_none(), "no origin key: {hit}");
    }
    let detail = &response["source_status"][0]["detail"];
    assert!(
        detail["coverage"].get("archive_only_sessions").is_none(),
        "no archive coverage without an archive source: {detail}"
    );
}

// ---------------------------------------------------------------------------
// 7. The archive source's enabled flag does not matter: fallback applies the
//    same way for enabled:false (capture-only) and enabled:true.
// ---------------------------------------------------------------------------

#[test]
fn archive_source_enabled_flag_does_not_change_fallback() {
    let world = build_world("s5-enabled");
    let config_disabled = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config_disabled);
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    let reports = world.index(&config_disabled);
    let disabled = world.index_report(&reports, "claude_code")["detail"]["archive"].clone();
    assert_eq!(disabled["status"], "ok");
    assert_eq!(disabled["archive_only_sessions"], 1);

    let config_enabled = world.write_config(&world.config_value(true, true, None));
    let reports = world.index(&config_enabled);
    let enabled = world.index_report(&reports, "claude_code")["detail"]["archive"].clone();
    assert_eq!(enabled["status"], "ok");
    assert_eq!(enabled["archive_only_sessions"], 1);
    assert_eq!(
        disabled["archive_only_sessions"],
        enabled["archive_only_sessions"]
    );
}

// ---------------------------------------------------------------------------
// 8. Deleting the cache and rebuilding produces the same hits (fake embedding,
//    deterministic bytes) and the same inventory fingerprint.
// ---------------------------------------------------------------------------

#[test]
fn cache_rebuild_is_byte_identical_under_the_fake_backend() {
    let world = build_world("s5-rebuild");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    let first = world.index(&config);
    let first_fingerprint = world.index_report(&first, "claude_code")["detail"]["archive"]
        ["inventory_fingerprint"]
        .clone();
    let first_hits = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );

    // Delete the whole cache root; the rebuild must converge to the same rows.
    fs::remove_dir_all(&world.cache_root).expect("delete cache root");
    let second = world.index(&config);
    assert_eq!(
        world.index_report(&second, "claude_code")["detail"]["archive"]["inventory_fingerprint"],
        first_fingerprint,
        "the manifest-set fingerprint is stable"
    );
    let second_hits = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    assert_eq!(first_hits["results"], second_hits["results"]);
}

// ---------------------------------------------------------------------------
// 9. A new capture changes the manifest-set fingerprint (the inventory cache
//    invalidation condition).
// ---------------------------------------------------------------------------

#[test]
fn new_capture_changes_the_inventory_fingerprint() {
    let world = build_world("s5-fingerprint");
    let config = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config);
    let reports = world.index(&config);
    let before = world.index_report(&reports, "claude_code")["detail"]["archive"]
        ["inventory_fingerprint"]
        .clone();

    // A brand-new capture (a new file) commits new manifests.
    write_lines(
        &world
            .claude_root
            .join("proj")
            .join("dddddddd-4444-4444-8444-444444444444.jsonl"),
        &[claude_line(
            "cla-ses-d",
            "u-d1",
            "another session needlenewcapture",
        )],
    );
    world.capture_all(&config);
    let reports = world.index(&config);
    let after = world.index_report(&reports, "claude_code")["detail"]["archive"]
        ["inventory_fingerprint"]
        .clone();
    assert_ne!(before, after, "a new capture must change the fingerprint");
}

// ---------------------------------------------------------------------------
// 10. MCP read-only: memory_search and memory_read leave the cache root
//     byte-identical.
// ---------------------------------------------------------------------------

#[test]
fn mcp_calls_never_write_the_cache_root() {
    let world = build_world("s5-readonly");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    world.index(&config);

    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleclaudearchive");
    let before = World::tree_hash(&world.cache_root);
    let _ = world.read(&config, first_ref(hit));
    let _ = world.search(
        &config,
        json!({"query": "needleclaudearchive", "sources": ["claude_code"], "limit": 10}),
    );
    let after = World::tree_hash(&world.cache_root);
    assert_eq!(before, after, "search/read must not write the cache root");
}

// ---------------------------------------------------------------------------
// 11. Fail-closed: a hand-written fallback ref whose carrier does not hold the
//     record is rejected, and the live root is never consulted.
// ---------------------------------------------------------------------------

#[test]
fn forged_fallback_ref_fails_closed() {
    let world = build_world("s5-forged");
    let config = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    world.index(&config);

    let response = world.search(
        &config,
        json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 10}),
    );
    let hit = hit_by_needle(&response, "needleclaudearchive");
    let mut forged = first_ref(hit).clone();
    // A record address the named carrier never committed.
    forged["locator"]["archive_fallback"]["record_sha256"] =
        json!("0000000000000000000000000000000000000000000000000000000000000000");
    let parsed = load_config(&config).expect("config loads");
    let request = ReadRequest::parse(&json!({"ref": forged, "max_bytes": 1024})).expect("parses");
    let outcome = memory_read(&parsed, &request);
    assert_ne!(outcome.exit_code, 0, "a forged record address must fail");
    let value = serde_json::to_value(&outcome).unwrap();
    assert_eq!(value["code"], json!("REF_LOCATOR_MISSING"));
}

// ---------------------------------------------------------------------------
// 12. Origin coverage of every answering path: exact, hybrid and the archive
//     registry stay consistent over several index runs (no duplicates).
// ---------------------------------------------------------------------------

#[test]
fn repeated_index_runs_stay_deduplicated() {
    let world = build_world("s5-reruns");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).expect("delete live transcript");
    for _ in 0..3 {
        world.index(&config);
        let response = world.search(
            &config,
            json!({"query": "needleclaudearchive", "mode": "exact", "sources": ["claude_code"], "limit": 20}),
        );
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for hit in hits_of(&response) {
            let key = hit["hit_id"].as_str().expect("hit_id").to_string();
            *seen.entry(key).or_insert(0) += 1;
        }
        assert!(
            seen.values().all(|count| *count == 1),
            "no duplicated hit ids across runs: {seen:?}"
        );
        assert_eq!(seen.len(), 1, "exactly one hit for the archived session");
    }
}

/// Install the process-wide MCP runtime in a child so the rest of this
/// integration binary exercises the CLI paths exactly as before.
#[test]
fn resident_archive_rechecks_bytes_membership_and_domain() {
    const CHILD: &str = "AM_TEST_RESIDENT_FALLBACK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "resident_archive_rechecks_bytes_membership_and_domain",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let world = build_world("resident-revoke");
    for i in 0..130 {
        let log = world
            .claude_root
            .join("proj")
            .join(format!("aaaaaaaa-1111-4111-8111-{i:012}.jsonl"));
        write_lines(
            &log,
            &[claude_line(
                &format!("extra-{i}"),
                &format!("msg-{i}"),
                "synthetic collateral",
            )],
        );
    }
    let config = world.write_config(&world.config_value(false, true, None));
    world.capture_all(&config);
    fs::remove_file(&world.codex_a).unwrap();
    world.index(&config);
    let archive = Archive::open(&world.archive_root).unwrap();
    let entries = archive.manifest_entries().unwrap();
    assert!(entries.len() > 128);
    {
        let path = agent_memory::recall::fulltext::resolve_active_index(&world.cache_root, "codex")
            .unwrap();
        let db =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let watermark: String = db
            .query_row("SELECT value FROM meta WHERE key='watermark'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let mut value: Value = serde_json::from_str(&watermark).unwrap();
        let proof = value
            .as_object_mut()
            .unwrap()
            .remove("archive_manifest_set_sha256")
            .unwrap();
        assert_eq!(proof.as_str().unwrap().len(), 64);
        // A compatible pre-proof projection has all rows and its original
        // digest. A read must not write the new key. The next normal
        // refresh must add it without rebuilding or changing documents.
        drop(db);
        let path = agent_memory::recall::fulltext::resolve_active_index(&world.cache_root, "codex")
            .unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "UPDATE meta SET value=?1 WHERE key='watermark'",
            [value.to_string()],
        )
        .unwrap();
        drop(db);
        let prior = World::tree_hash(&world.cache_root);
        let response = world.search(
            &config,
            json!({"query":"needlecodexarchive","mode":"exact","sources":["codex"]}),
        );
        assert_eq!(
            hit_by_needle(&response, "needlecodexarchive")["origin"],
            "archive"
        );
        assert_eq!(World::tree_hash(&world.cache_root), prior);
        let updates = world.index(&config);
        let stats = world.index_report(&updates, "codex");
        assert_eq!(stats["added"], 0);
        assert_eq!(stats["removed"], 0);
        assert_eq!(stats["rebuilt"], false);
        let db = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let current: String = db
            .query_row("SELECT value FROM meta WHERE key='watermark'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let parsed: Value = serde_json::from_str(&current).unwrap();
        assert_eq!(parsed["archive_manifest_set_sha256"], proof);
    }
    agent_memory::mcp_runtime::McpRuntime::install();
    let before = World::tree_hash(&world.cache_root);
    let q = json!({"query":"needlecodexarchive","mode":"exact","sources":["codex"]});
    let hit = world.search(&config, q.clone());
    let reference = first_ref(hit_by_needle(&hit, "needlecodexarchive")).clone();
    let digest = reference["locator"]["archive_fallback"]["record_sha256"]
        .as_str()
        .unwrap();
    let path = entries
        .iter()
        .map(|(_, p)| p)
        .find(|p| fs::read_to_string(p).unwrap().contains(digest))
        .unwrap();
    let original = fs::read_to_string(path).unwrap();
    let denied = original.replace("\"default\"", "\"another\"");
    assert_ne!(denied, original);
    assert_eq!(denied.len(), original.len());
    let time = fs::metadata(path).unwrap().modified().unwrap();
    let rewrite = |text: &str| {
        fs::write(path, text).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), time);
    };
    let cfg = load_config(&config).unwrap();
    let check = |allow: bool, foreign: bool| {
        let mut query = q.clone();
        let mut read = json!({"ref":reference, "max_bytes":65536});
        if foreign {
            query["domain"] = json!("another");
            read["domain"] = json!("another");
        }
        let found = memory_search(&cfg, &SearchRequest::parse(&query).unwrap());
        let result = memory_read(&cfg, &ReadRequest::parse(&read).unwrap());
        assert_eq!(
            found
                .results
                .iter()
                .any(|h| h.snippet.contains("needlecodexarchive")),
            allow
        );
        assert_eq!(result.exit_code == 0, allow);
        if allow {
            assert_eq!(result.text.as_deref(), Some(CODEX_TEXT_A));
        }
    };
    check(true, false);
    let builds = agent_memory::archive::snapshot_stats().builds;
    check(true, false);
    assert_eq!(agent_memory::archive::snapshot_stats().builds, builds);
    check(false, true);
    check(true, false);
    rewrite(&denied);
    check(false, false);
    rewrite(&original);
    check(true, false);
    let extra = path.with_file_name("zz-denied.json");
    assert!(!extra.exists());
    fs::write(&extra, denied.as_bytes()).unwrap();
    check(false, false);
    fs::remove_file(&extra).unwrap();
    check(true, false);
    rewrite("{");
    check(false, false);
    rewrite(&original);
    check(true, false);
    fs::remove_file(path).unwrap();
    check(false, false);
    assert_eq!(World::tree_hash(&world.cache_root), before);
}

#[test]
fn changing_access_blocks_cached_archive_hits_mirrors_and_refs_without_refresh() {
    let world = build_world("access-change");
    let settings = world.config_value(false, true, Some(embedding()));
    let config = world.write_config(&settings);
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).unwrap();
    fs::remove_file(&world.codex_a).unwrap();
    {
        let db = rusqlite::Connection::open(&world.opencode_db).unwrap();
        db.execute_batch(
            "DELETE FROM session_message WHERE session_id='oc-ses-b';
            DELETE FROM session_v2 WHERE id='oc-ses-b';",
        )
        .unwrap();
    }
    world.index(&config);
    let mut cases = Vec::new();
    for (source, needle) in [
        ("claude_code", "needleclaudearchive"),
        ("opencode", "needleopencodearchive"),
        ("codex", "needlecodexarchive"),
    ] {
        let query = json!({"query": needle,"mode":"exact","sources":[source]});
        let response = world.search(&config, query.clone());
        let hit = hit_by_needle(&response, needle);
        assert_eq!(hit["origin"], "archive");
        world.read(&config, first_ref(hit));
        cases.push((query, first_ref(hit).clone()));
    }
    let denied = |domain: Option<&str>| {
        let loaded = load_config(&config).unwrap();
        for (q, r) in &cases {
            let mut request = json!({"ref": r, "max_bytes":65536});
            if let Some(d) = domain {
                request["domain"] = json!(d);
            }
            let result = memory_read(&loaded, &ReadRequest::parse(&request).unwrap());
            assert!(result.segments.is_empty(), "unexpected read: {result:?}");
            for mode in ["exact", "hybrid", "auto"] {
                let mut q = q.clone();
                q["mode"] = json!(mode);
                if let Some(d) = domain {
                    q["domain"] = json!(d);
                }
                let result = memory_search(&loaded, &SearchRequest::parse(&q).unwrap());
                assert!(
                    result.results.iter().all(|hit| hit
                        .reference
                        .locator
                        .archive_fallback
                        .is_none()
                        && !hit.snippet.contains(q["query"].as_str().unwrap())),
                    "unauthorized hit for {q}: {result:?}"
                );
            }
        }
    };
    denied(Some("another"));
    world.write_config(&world.config_value(false, false, Some(embedding())));
    denied(None);
    world.write_config(&settings);
    let archive = agent_memory::archive::Archive::open(&world.archive_root).unwrap();
    let mut count = 0;
    for (_, path) in archive.manifest_entries().unwrap() {
        let mut m: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        // Restrict just the record for a JSONL carrier, the object for SQLite.
        let key = if m["source"]["kind"] == "sqlite" {
            "objects"
        } else {
            "records"
        };
        for r in m[key].as_array_mut().unwrap() {
            r["access"] = json!(["another"]);
            count += 1;
        }
        fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
    }
    assert!(count > 0);
    denied(None);
    world.index(&config);
    denied(None);
    let live = world.search(
        &config,
        json!({"query":"needleclaudelive","mode":"exact","sources":["claude_code"]}),
    );
    assert_eq!(hit_by_needle(&live, "needleclaudelive")["origin"], "live");
}

#[test]
fn same_root_switch_of_storage_and_db_rejects_prior_carriers() {
    let world = build_world("switch-db");
    let mut settings = world.config_value(false, true, None);
    let config = world.write_config(&settings);
    world.capture_all(&config);
    world.index(&config);
    let mut hits = Vec::new();
    for (source, needle) in [
        ("codex", "needlecodexarchive"),
        ("opencode", "needleopencodearchive"),
    ] {
        let q = json!({"query":needle,"sources":[source],"mode":"exact"});
        let reply = world.search(&config, q.clone());
        let hit = hit_by_needle(&reply, needle);
        hits.push((q, first_ref(hit).clone()));
    }
    let new_dir = world.codex_root.join("selected");
    write_lines(
        &new_dir.join("rollout-new.jsonl"),
        &[
            codex_meta("codex-ses-new"),
            codex_message(1, "freshselection"),
        ],
    );
    let new_db = world.opencode_root.join("next.db");
    fs::copy(&world.opencode_db, &new_db).unwrap();
    rusqlite::Connection::open(&new_db).unwrap().execute_batch(
        "DELETE FROM session_message WHERE session_id='oc-ses-b'; DELETE FROM session_v2 WHERE id='oc-ses-b';"
    ).unwrap();
    settings["sources"][1]["storage"] = json!(new_dir);
    settings["sources"][2]["db"] = json!(new_db);
    world.write_config(&settings);
    for refresh in [false, true] {
        if refresh {
            world.index(&config);
        }
        let loaded = load_config(&config).unwrap();
        for (q, r) in &hits {
            let req = ReadRequest::parse(&json!({"ref":r})).unwrap();
            assert!(memory_read(&loaded, &req).segments.is_empty(), "{q}");
            let result = memory_search(&loaded, &SearchRequest::parse(q).unwrap());
            assert!(
                result.results.is_empty(),
                "refresh={refresh} {q} {result:?}"
            );
        }
    }
    let found = world.search(
        &config,
        json!({"query":"freshselection","sources":["codex"],"mode":"exact"}),
    );
    hit_by_needle(&found, "freshselection");
}

#[test]
fn incomplete_registry_cannot_return_or_readopt_archived_rows() {
    let world = build_world("checkpoint-incomplete-registry");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).unwrap();
    world.index(&config);
    let query = || {
        world.search(
            &config,
            json!({"query":"needleclaudearchive","mode":"exact","sources":["claude_code"]}),
        )
    };
    assert_eq!(
        hit_by_needle(&query(), "needleclaudearchive")["origin"],
        "archive"
    );
    let active =
        agent_memory::recall::fulltext::resolve_active_index(&world.cache_root, "claude_code")
            .unwrap();
    let db = rusqlite::Connection::open(&active).unwrap();
    assert_eq!(db.execute("DELETE FROM archive_sessions", []).unwrap(), 1);
    drop(db);
    let response = memory_search(
        &load_config(&config).unwrap(),
        &SearchRequest::parse(
            &json!({"query":"needleclaudearchive","mode":"exact","sources":["claude_code"]}),
        )
        .unwrap(),
    );
    assert!(response.results.is_empty());
    let archive = Archive::open(&world.archive_root).unwrap();
    for (_, file) in archive.manifest_entries().unwrap() {
        let mut m: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        if m["provider"] == "claude" {
            for r in m["records"].as_array_mut().unwrap() {
                r["access"] = json!(["unrelated"]);
            }
            fs::write(&file, serde_json::to_vec(&m).unwrap()).unwrap();
        }
    }
    world.index(&config);
    let active =
        agent_memory::recall::fulltext::resolve_active_index(&world.cache_root, "claude_code")
            .unwrap();
    let db = rusqlite::Connection::open(&active).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM doc_keys WHERE origin='archive'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let response = memory_search(
        &load_config(&config).unwrap(),
        &SearchRequest::parse(
            &json!({"query":"needleclaudearchive","mode":"exact","sources":["claude_code"]}),
        )
        .unwrap(),
    );
    assert!(response.results.is_empty());
    let good = world.search(
        &config,
        json!({"query":"needleclaudelive","mode":"exact","sources":["claude_code"]}),
    );
    assert_eq!(hit_by_needle(&good, "needleclaudelive")["origin"], "live");
}

#[test]
fn unreadable_object_does_not_poison_the_inventory_after_recovery() {
    let world = build_world("checkpoint-object-recovery");
    let config = world.write_config(&world.config_value(false, true, Some(embedding())));
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).unwrap();
    let archive = Archive::open(&world.archive_root).unwrap();
    let manifests = archive.manifests().unwrap();
    let carrier = manifests
        .iter()
        .find(|m| m.source.path.contains("bbbbbbbb-2222"))
        .unwrap();
    let sha = &carrier.objects[0].sha256;
    let plain = world
        .archive_root
        .join("archive/objects")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(sha);
    let path = if plain.exists() {
        plain
    } else {
        plain.with_extension("zst")
    };
    let held = world.archive_root.join("temporarily-unavailable");
    fs::rename(&path, &held).unwrap();
    let reports = world.index(&config);
    assert_eq!(
        world.index_report(&reports, "claude_code")["detail"]["archive"]["status"],
        "failed"
    );
    // A missing Claude object must not hide the other providers' evidence.
    for provider in ["codex", "opencode"] {
        assert_eq!(
            world.index_report(&reports, provider)["detail"]["archive"]["status"],
            "ok"
        );
    }
    fs::rename(&held, &path).unwrap();
    let reports = world.index(&config);
    assert_eq!(
        world.index_report(&reports, "claude_code")["detail"]["archive"]["status"],
        "ok"
    );
    let result = world.search(
        &config,
        json!({"query":"needleclaudearchive","mode":"exact","sources":["claude_code"]}),
    );
    assert_eq!(
        hit_by_needle(&result, "needleclaudearchive")["origin"],
        "archive"
    );
}

#[cfg(any(windows, unix))]
#[test]
fn scope_repair_does_not_relabel_a_retired_codex_carrier_through_a_link() {
    let world = build_world("redirected-carrier");
    let mut settings = world.config_value(false, true, None);
    let config = world.write_config(&settings);
    world.capture_all(&config);
    fs::remove_file(&world.codex_a).unwrap();
    world.index(&config);
    let q = json!({"query":"needlecodexarchive","sources":["codex"],"mode":"exact"});
    let reply = world.search(&config, q.clone());
    let reference = first_ref(hit_by_needle(&reply, "needlecodexarchive"));
    let old = world.codex_a.parent().unwrap();
    let new = world.codex_root.join("sessions").join("selected");
    fs::create_dir(&new).unwrap();
    fs::remove_dir(old).unwrap();
    make_redirect(old, &new);
    settings["sources"][1]["storage"] = json!(new);
    world.write_config(&settings);
    let loaded = load_config(&config).unwrap();
    let req = ReadRequest::parse(&json!({"ref":reference})).unwrap();
    let before = memory_read(&loaded, &req).segments.is_empty();
    world.index(&config);
    let after = memory_read(&loaded, &req).segments.is_empty();
    let no_hit = memory_search(&loaded, &SearchRequest::parse(&q).unwrap())
        .results
        .is_empty();
    #[cfg(windows)]
    fs::remove_dir(old).unwrap();
    #[cfg(unix)]
    fs::remove_file(old).unwrap();
    assert_eq!((before, after, no_hit), (true, true, true));
}

#[test]
fn scope_repair_reappearing_live_session_cannot_inherit_a_revoked_archive_label() {
    let world = build_world("archive-title");
    let config = world.write_config(&world.config_value(false, true, None));
    write_lines(
        &world.claude_b,
        &[
            json!({"type":"ai-title","aiTitle":"oldsecretmarker","sessionId":"cla-ses-b"})
                .to_string(),
            claude_line("cla-ses-b", "u-b1", CLAUDE_TEXT_B),
        ],
    );
    world.capture_all(&config);
    fs::remove_file(&world.claude_b).unwrap();
    world.index(&config);
    let q = json!({"query":"oldsecretmarker","sources":["claude_code"],"mode":"exact"});
    let prior = world.search(&config, q.clone());
    assert_eq!(prior["results"][0]["origin"], "archive", "{prior}");
    let archive = Archive::open(&world.archive_root).unwrap();
    for (_, path) in archive.manifest_entries().unwrap() {
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if let Some(records) = manifest["records"].as_array_mut() {
            for record in records {
                record["access"] = json!(["another"]);
            }
            fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        }
    }
    write_lines(
        &world.claude_b,
        &[claude_line("cla-ses-b", "u-b2", "replacementvisible")],
    );
    world.index(&config);
    let active = world.search(
        &config,
        json!({"query":"replacementvisible","sources":["claude_code"],"mode":"exact"}),
    );
    assert_eq!(active["results"][0]["origin"], "live", "{active}");
    let stale = world.search(&config, q);
    assert_eq!(stale["results"], json!([]), "{stale}");
    assert!(!active.to_string().contains("oldsecretmarker"));
}

#[cfg(any(windows, unix))]
fn make_redirect(old: &Path, new: &Path) {
    #[cfg(windows)]
    assert!(std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:AM_TEST_LINK -Target $env:AM_TEST_TARGET | Out-Null"])
        .env("AM_TEST_LINK",old).env("AM_TEST_TARGET",new).status().unwrap().success());
    #[cfg(unix)]
    std::os::unix::fs::symlink(new, old).unwrap();
}

#[cfg(any(windows, unix))]
#[test]
fn health_respects_disabled_and_redirected_opencode_sources() {
    use agent_memory::recall::fulltext::{active_index_path, freshness::health_report};
    let world = build_world("restricted-health");
    let path = world.write_config(&world.config_value(false, false, None));
    world.index(&path);
    let mut config = load_config(&path).unwrap();
    let index = active_index_path(&world.cache_root, "opencode");
    let report = |cfg: &agent_memory::recall::config::RecallConfig| {
        health_report(cfg, &cfg.sources[2], &index)
    };
    let initial = report(&config);
    assert!(initial.2.get("kinds").is_some(), "{initial:?}");
    config.sources[2].enabled = false;
    let disabled = report(&config);
    config.sources[2].enabled = true;
    let other = world.opencode_root.with_file_name("unapproved");
    fs::rename(&world.opencode_root, &other).unwrap();
    make_redirect(&world.opencode_root, &other);
    let redirected = report(&config);
    let q = json!({"query":"needleopencodearchive","mode":"exact","sources":["opencode"]});
    let no_hit = memory_search(&config, &SearchRequest::parse(&q).unwrap())
        .results
        .is_empty();
    #[cfg(windows)]
    fs::remove_dir(&world.opencode_root).unwrap();
    #[cfg(unix)]
    fs::remove_file(&world.opencode_root).unwrap();
    assert_eq!((disabled.1, redirected.1, no_hit), (3, 3, true));
    for item in [disabled, redirected] {
        assert!(item.2.get("kinds").is_none(), "{item:?}");
        assert!(!item.2.to_string().contains("sample_sessions"));
    }
}

/// An otherwise unrelated manifest can become a new restrictive reference
/// after initial checks. Restore mtime and length so directory stamps alone
/// cannot distinguish the change. Cover both the mirror and file paths.
#[cfg(all(windows, feature = "test-hooks"))]
#[test]
fn changed_unrelated_manifest_vetoes_delivery_of_jsonl_and_sqlite() {
    use agent_memory::recall::test_hooks::set_hook;
    let world = build_world("late-ref");
    let config = world.write_config(&world.config_value(false, true, None));
    for i in 0..130 {
        let log = world
            .claude_root
            .join("proj")
            .join(format!("aaaaaaaa-1111-4111-8111-{i:012}.jsonl"));
        write_lines(
            &log,
            &[claude_line(
                &format!("case-{i}"),
                &format!("msg-{i}"),
                "synthetic collateral",
            )],
        );
    }
    world.capture_all(&config);
    fs::remove_file(&world.codex_a).unwrap();
    rusqlite::Connection::open(&world.opencode_db).unwrap().execute_batch(
        "DELETE FROM session_message WHERE session_id='oc-ses-b'; DELETE FROM session_v2 WHERE id='oc-ses-b';"
    ).unwrap();
    world.index(&config);
    let cfg = load_config(&config).unwrap();
    let archive = Archive::open(&world.archive_root).unwrap();
    let manifests = archive.manifests().unwrap();
    assert!(manifests.len() > 128);
    for (provider, needle) in [
        ("codex", "needlecodexarchive"),
        ("opencode", "needleopencodearchive"),
    ] {
        let response = world.search(
            &config,
            json!({"query":needle,"sources":[provider],"mode":"exact"}),
        );
        let hit = hit_by_needle(&response, needle);
        assert_eq!(hit["origin"], "archive");
        let req = ReadRequest::parse(&json!({"ref":hit["ref"],"max_bytes":65536})).unwrap();
        let target = manifests
            .iter()
            .find(|m| {
                m.provider == provider
                    && !m.objects.is_empty()
                    && (provider == "opencode"
                        || m.records.iter().any(|r| {
                            Some(r.sha256.as_str())
                                == hit["ref"]["locator"]["archive_fallback"]["record_sha256"]
                                    .as_str()
                        }))
            })
            .unwrap();
        let mut foreign = target.clone();
        foreign.source.path = "unrelated synthetic".to_string();
        foreign.capture_id = "guard-test".to_owned();
        for o in &mut foreign.objects {
            o.access = vec!["foreign".to_owned()];
        }
        let deny = serde_json::to_vec(&foreign).unwrap();
        for o in &mut foreign.objects {
            o.access = vec!["default".to_owned()];
            o.sha256 = "b".repeat(64);
        }
        let allow = serde_json::to_vec(&foreign).unwrap();
        assert_eq!(allow.len(), deny.len());
        let changed = world.archive_root.join("archive/manifests/zz-race.json");
        fs::write(&changed, &allow).unwrap();
        let time = fs::metadata(&changed).unwrap().modified().unwrap();
        assert_eq!(memory_read(&cfg, &req).exit_code, 0);
        let path = changed.clone();
        set_hook(
            "archive_fallback_before_delivery",
            Some(std::sync::Arc::new(move || {
                fs::write(&path, &deny).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
            })),
        );
        let result = memory_read(&cfg, &req);
        set_hook("archive_fallback_before_delivery", None);
        assert_eq!(time, fs::metadata(&changed).unwrap().modified().unwrap());
        assert_ne!(fs::read(&changed).unwrap(), allow);
        assert_ne!(result.exit_code, 0);
        assert!(result.text.is_none());
        assert_ne!(memory_read(&cfg, &req).exit_code, 0);
        fs::remove_file(changed).unwrap();
        assert_eq!(memory_read(&cfg, &req).exit_code, 0);
    }
}
