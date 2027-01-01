//! Kill only the fixture's own isolated process, then compare the recovered
//! projection (including row locators, de-duplication and titles) to a rebuild.
mod support;

use agent_memory::recall::{
    config::load_config,
    fulltext::{build::index_all, digest::source_digest, source_dir},
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufWriter, Seek, SeekFrom, Write},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const CLOCK: &str = "2026-10-31T10:00:30Z";
const COUNT: u64 = 8400;

fn interrupt(config: &Path, marker: &Path) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .arg("index")
        .arg("--config")
        .arg(config)
        .args(["--source", "fixture"])
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("indexer exited before checkpoint: {status}");
        }
        let ready = fs::read(marker)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .is_some_and(|v| {
                v["pid"] == child.id() && v["phase"] == "projecting" && v["processed"] != 0
            });
        if ready || start.elapsed() > Duration::from_secs(90) {
            child.kill().expect("stop isolated indexer");
            child.wait().unwrap();
            assert!(ready, "no durable checkpoint");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn fixture(kind: &str, mutate: bool) {
    let env = support::TestEnv::new();
    let root = env.root("synthetic-transcript");
    let cache = env.root("private-cache");
    let path = match kind {
        "codex" | "compressed" => root.join(format!(
            "sessions/2026/03/06/rollout-2026-03-06T21-50-12-{SESSION}.jsonl"
        )),
        _ => root.join(format!("proj/{SESSION}.jsonl")),
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = BufWriter::new(fs::File::create(&path).unwrap());
    if matches!(kind, "codex" | "compressed") {
        writeln!(
            out,
            "{}",
            json!({"timestamp":CLOCK,"type":"session_meta","payload":{"id":SESSION,"source":"cli"}})
        )
        .unwrap();
    }
    if kind == "codex" && !mutate {
        // Both gap types precede the interruption and must survive resume.
        writeln!(out, "{{!").unwrap();
        // A synthetic hole crossing the 64 MiB record ceiling. An interrupted
        // scanner must retain the skip count and seek after the completed line.
        out.seek(SeekFrom::Current(64 * 1024 * 1024 + 1)).unwrap();
        writeln!(out).unwrap();
    }
    if kind == "claude_code" {
        writeln!(
            out,
            "{}",
            json!({"type":"ai-title","aiTitle":"Synthetic title","sessionId":SESSION})
        )
        .unwrap();
        for prompt in ["ordinary #7300", "held unique"] {
            writeln!(
                out,
                "{}",
                json!({"type":"attachment","uuid":prompt,"sessionId":SESSION,
                "attachment":{"type":"queued_command","prompt":prompt,"timestamp":CLOCK,
                "commandMode":"prompt","origin":{"kind":"human"},"humanTurn":true}})
            )
            .unwrap();
        }
    }
    for i in 0..COUNT {
        let text = format!("ordinary #{i}");
        let line = match kind {
            "codex" | "compressed" => json!({"timestamp":CLOCK,"type":"response_item",
                "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}}),
            "workbuddy" => {
                json!({"id":i.to_string(),"timestamp":1792311111000_i64,"type":"message",
                "role":"user","content":[{"type":"text","text":text}],"sessionId":SESSION})
            }
            _ => json!({"type":"user","message":{"role":"user","content":text},
                "sessionId":SESSION,"timestamp":CLOCK,"uuid":i.to_string()}),
        };
        writeln!(out, "{line}").unwrap();
    }
    drop(out);
    let size = fs::metadata(&path).unwrap().len();
    let compressed = kind == "compressed";
    let kind = if compressed {
        let mut bytes = zstd::stream::encode_all(fs::File::open(&path).unwrap(), 1).unwrap();
        if mutate {
            // A damaged second frame after valid records, including a
            // committed batch. A good sibling still has to be published.
            bytes.extend_from_slice(b"broken zstd frame");
            let good = path.with_file_name(
                "rollout-2026-03-06T21-50-13-22222222-2222-4222-8222-222222222222.jsonl",
            );
            fs::write(good, concat!(
                "{\"timestamp\":\"2026-10-31T10:00:30Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"22222222-2222-4222-8222-222222222222\"}}\n",
                "{\"timestamp\":\"2026-10-31T10:00:30Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"healthy\"}]}}\n"
            )).unwrap();
        }
        fs::write(path.with_extension("jsonl.zst"), bytes).unwrap();
        fs::remove_file(&path).unwrap();
        "codex"
    } else {
        kind
    };
    let config = env.write_config(&json!({
        "version": 2, "source_order": ["fixture"], "domain":"default",
        "sources": [{"source_id":"fixture","kind":kind,"root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache,
    }));
    let cfg = load_config(&config).unwrap();
    interrupt(
        &config,
        &source_dir(&cache, "fixture").join("migration-progress.json"),
    );
    if mutate && !compressed {
        let mut bytes = fs::read(&path).unwrap();
        let pos = bytes.windows(11).position(|x| x == b"ordinary #1").unwrap();
        bytes[pos] = b'O';
        fs::write(&path, bytes).unwrap();
    }
    let report = &index_all(&cfg, None, false).unwrap()[0];
    assert_eq!(report.status, "built", "{report:?}");
    let counters = &report.cost.counters;
    let restored = counters
        .get("index.jsonl_resumed_bytes")
        .copied()
        .unwrap_or(0);
    if mutate && !compressed {
        assert_eq!(restored, 0);
    } else {
        assert!(restored > 0, "{counters:?}");
        if kind == "codex" && !compressed {
            assert!(restored > 64 * 1024 * 1024);
            assert_eq!(report.detail.as_ref().unwrap()["skipped_oversize"], 1);
            assert_eq!(report.detail.as_ref().unwrap()["corrupt_sessions"], 1);
            let unchanged = index_all(&cfg, None, false).unwrap();
            assert_eq!(unchanged[0].detail.as_ref().unwrap()["skipped_oversize"], 1);
            assert_eq!(unchanged[0].detail.as_ref().unwrap()["corrupt_sessions"], 1);
        }
    }
    if compressed {
        assert_eq!(counters["index.compressed_redecoded_bytes"], restored);
        if mutate {
            assert_eq!(report.detail.as_ref().unwrap()["compressed_errors"], 1);
        }
    } else {
        assert_eq!(restored + counters["index.scan_bytes"], size);
    }
    let resumed = source_digest(&cfg, &cfg.sources[0]);
    assert_eq!(resumed.status, "ready");
    let expected = if compressed && mutate {
        1
    } else {
        COUNT + u64::from(kind == "claude_code")
    };
    assert_eq!(resumed.doc_keys.as_ref().unwrap().count, expected);
    assert_eq!(index_all(&cfg, None, true).unwrap()[0].status, "built");
    assert_eq!(source_digest(&cfg, &cfg.sources[0]), resumed);
}

#[test]
fn resume_carrier_and_reject_changed_prefix() {
    fixture("codex", false);
    fixture("codex", true);
    fixture("compressed", false);
    fixture("compressed", true);
    fixture("workbuddy", false);
    fixture("claude_code", false);
}

#[cfg(windows)]
#[test]
fn unreadable_enumerated_carrier_never_prunes_the_published_rows() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = support::TestEnv::new();
    let root = env.root("isolated-claude");
    let cache = env.root("isolated-cache");
    let path = root.join(format!("proj/{SESSION}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let config = env.write_config(&json!({
        "version":2, "source_order":["fixture"], "domain":"default",
        "sources":[{"source_id":"fixture","kind":"claude_code","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache,
    }));
    let cfg = load_config(&config).unwrap();
    let append = |id| {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(
            f,
            "{}",
            json!({"type":"user","sessionId":SESSION,"uuid":id,"timestamp":CLOCK,
            "message":{"role":"user","content":format!("Synthetic #{id}")}})
        )
        .unwrap();
    };
    append("one");
    assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 1);
    let before = source_digest(&cfg, &cfg.sources[0]);
    append("two");
    let exclusive = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    for rebuild in [false, true] {
        let report = &index_all(&cfg, None, rebuild).unwrap()[0];
        assert_eq!(report.status, "failed", "{report:?}");
        assert_eq!(
            source_digest(&cfg, &cfg.sources[0]).doc_keys,
            before.doc_keys
        );
    }
    drop(exclusive);
    let recovered = &index_all(&cfg, None, true).unwrap()[0];
    assert_eq!(recovered.rows, 2, "{recovered:?}");
}

#[test]
fn reject_stale_config_handle_and_reference_after_revocation() {
    use agent_memory::recall::{
        read::{memory_read, ReadRequest},
        search::{memory_search, SearchRequest},
    };
    let env = support::TestEnv::new();
    let root = env.root("isolated-claude");
    let cache = env.root("isolated-cache");
    let path = root.join(format!("proj/{SESSION}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut settings = json!({
        "version":2,"source_order":["fixture"],"domain":"default",
        "sources":[{"source_id":"fixture","kind":"claude_code","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache
    });
    let config = env.write_config(&settings);
    let cfg = load_config(&config).unwrap();
    let message = json!({"type":"user","sessionId":SESSION,"uuid":"fixture1","timestamp":CLOCK,
                         "message":{"role":"user","content":"orchardreceipt"}});
    fs::write(&path, format!("{message}\n")).unwrap();
    assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 1);
    let query = SearchRequest::parse(&json!({"query":"orchardreceipt","mode":"exact"})).unwrap();
    use agent_memory::recall::recent::{memory_recent, RecentRequest};
    let recent =
        RecentRequest::parse(&json!({"sources":["fixture"],"session_id":SESSION})).unwrap();
    assert_eq!(memory_recent(&cfg, &recent).sessions.len(), 1);
    let found = memory_search(&cfg, &query);
    assert_eq!(found.results.len(), 1);
    let request = ReadRequest::parse(&json!({"ref":found.results[0].reference})).unwrap();
    assert!(memory_read(&cfg, &request).ok);
    settings["sources"][0]["enabled"] = json!(false);
    let other = json!({"source_id":"other","kind":"claude_code",
                                    "root":env.root("other-claude"),"enabled":true});
    settings["sources"].as_array_mut().unwrap().push(other);
    settings["source_order"] = json!(["other"]);
    fs::write(&config, serde_json::to_vec(&settings).unwrap()).unwrap();
    for handle in [&cfg, &load_config(&config).unwrap()] {
        let read = memory_read(handle, &request);
        assert!(!read.ok);
        assert!(memory_search(handle, &query).results.is_empty());
        assert!(memory_recent(handle, &recent).sessions.is_empty());
    }
    fs::remove_file(&config).unwrap();
    assert!(!memory_read(&cfg, &request).ok);
    assert!(memory_search(&cfg, &query).results.is_empty());
    assert!(memory_recent(&cfg, &recent).sessions.is_empty());
}

#[test]
fn codex_title_consistency_is_independent_of_selector_and_deletion() {
    use agent_memory::recall::fulltext::active_index_path;
    let env = support::TestEnv::new();
    let root = env.root("codex");
    let cache = env.root("index");
    let path = root.join(format!(
        "sessions/2026/10/31/rollout-2026-10-31T10-00-30-{SESSION}.jsonl"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let config = env.write_config(&json!({
        "version":2,"source_order":["fixture"],"domain":"default",
        "sources":[{"source_id":"fixture","kind":"codex","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},"cache_root":cache
    }));
    let cfg = load_config(&config).unwrap();
    let meta =
        json!({"timestamp":CLOCK,"type":"session_meta","payload":{"id":SESSION,"source":"cli"}});
    let item = json!({"timestamp":CLOCK,"type":"response_item","payload":{"role":"user","type":"message",
        "content":[{"type":"input_text","text":"verified receipt"}]}});
    fs::write(&path, format!("{meta}\n{item}\n")).unwrap();
    let title = |name: &str| {
        let event = json!({"id":SESSION,"thread_name":name,"updated_at":CLOCK});
        fs::write(root.join("session_index.jsonl"), format!("{event}\n")).unwrap();
    };
    let project = |want: Option<&str>| {
        let reports = index_all(&cfg, None, false).unwrap();
        assert_eq!(reports[0].rows, u64::from(want.is_some()), "{reports:?}");
        let db = rusqlite::Connection::open(active_index_path(&cache, "fixture")).unwrap();
        for table in ["units", "conversation_units"] {
            let mut stmt = db.prepare(&format!("SELECT title FROM {table}")).unwrap();
            let all = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(all, want.into_iter().collect::<Vec<_>>(), "{table}");
        }
    };
    title("old receipt");
    project(Some("old receipt"));
    // Simulate an old version that updated only the narrow label, even
    // though its selector digest is already present and correct.
    let db = rusqlite::Connection::open(active_index_path(&cache, "fixture")).unwrap();
    db.execute_batch(
        "UPDATE meta SET value=json_remove(value,'$.codex_titles_checked') WHERE key='watermark';
                      UPDATE units SET title='obsolete';
                      UPDATE conversation_units SET title='obsolete'",
    )
    .unwrap();
    drop(db);
    project(Some("old receipt"));
    title(SESSION);
    project(Some(SESSION));
    title("revision");
    project(Some("revision"));
    fs::remove_file(&path).unwrap();
    title("new receipt");
    project(None);
    project(None);
}

#[test]
fn damaged_jsonl_remains_visible_until_its_carrier_is_fixed_or_removed() {
    use agent_memory::recall::search::{memory_search, SearchRequest};
    let env = support::TestEnv::new();
    let root = env.root("session-home");
    let dir = root.join("sessions/2026/03/06");
    fs::create_dir_all(&dir).unwrap();
    let primary = dir.join(format!("rollout-2026-03-06T21-50-12-{SESSION}.jsonl"));
    let other = dir.join("rollout-2026-03-06T21-51-12-22222222-2222-4222-8222-222222222222.jsonl");
    let config = env.write_config(&json!({
        "version":2, "source_order":["fixture"], "domain":"default",
        "sources":[{"source_id":"fixture","kind":"codex","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"},"embedding":{
        "model_id":"fake-hash-v1","dimension":32,"normalization":"l2","backend":"fake"}},
        "telemetry":{"enabled":false},"cache_root": env.root("private-cache")
    }));
    let cfg = load_config(&config).unwrap();
    let inspect = |damaged: u64| {
        let all = index_all(&cfg, None, false).unwrap();
        let r = &all[0];
        assert_eq!(
            r.detail.as_ref().unwrap()["corrupt_sessions"]
                .as_u64()
                .unwrap_or(0),
            damaged,
            "{r:?}"
        );
        let p = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
            .arg("index-health")
            .arg("--config")
            .arg(&config)
            .args(["--source", "fixture", "--json", "--check-integrity"])
            .output()
            .unwrap();
        let health: Value = serde_json::from_slice(&p.stdout).unwrap();
        assert_eq!(
            p.status.code(),
            Some(if damaged == 0 { 0 } else { 8 }),
            "{health}"
        );
        assert_eq!(health["corrupt_sessions"].as_u64().unwrap_or(0), damaged);
        assert_eq!(
            health["status"],
            if damaged == 0 { "ok" } else { "partial" }
        );
        assert_eq!(health["integrity"], "ok");
        for (mode, word, missing) in [
            ("exact", "ordinaryblue", false),
            ("hybrid", "ordinaryblue", false),
            ("exact", "invisiblebrown", true),
        ] {
            let q = SearchRequest::parse(&json!({"sources":["fixture"],"mode":mode,"query":word}))
                .unwrap();
            let res = memory_search(&cfg, &q);
            assert_eq!(
                res.exit_code,
                if damaged == 0 {
                    0
                } else if missing {
                    4
                } else {
                    10
                },
                "{mode}: {}",
                serde_json::to_string(&res).unwrap()
            );
            let res = serde_json::to_value(res).unwrap();
            assert_eq!(res["results"].as_array().unwrap().is_empty(), missing);
            if damaged > 0 {
                assert_eq!(res["source_status"][0]["status"], "partial");
                assert_eq!(
                    res["source_status"][0]["detail"][mode]["corrupt_sessions"],
                    damaged
                );
                assert_eq!(res["errors"][0]["code"], "RECORD_SKIPPED");
                assert_eq!(res["pagination"]["sources_incomplete"], json!(["fixture"]));
            }
        }
    };
    let head =
        json!({"timestamp":CLOCK,"type":"session_meta","payload":{"id":SESSION,"source":"cli"}});
    let valid = json!({"timestamp":CLOCK,"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"ordinaryblue"}]}});
    let append = |s: &str| {
        fs::OpenOptions::new()
            .append(true)
            .open(&primary)
            .unwrap()
            .write_all(s.as_bytes())
            .unwrap()
    };
    fs::write(&primary, format!("{head}\n{valid}\n{{")).unwrap();
    inspect(0); // In-flight partial tail.
    append("}\n{!\n");
    inspect(1);
    inspect(1); // No change.
    append(&format!("{valid}\n"));
    inspect(1); // An append cannot silently repair earlier records.
    fs::write(&other, b"{!\n{!\n").unwrap();
    inspect(2); // Count carriers, not lines.
                // Damage in an indexed file must never bypass scoped live verification.
    let prior = fs::read_to_string(&primary).unwrap();
    fs::write(&primary, prior.replace("ordinaryblue", "changedorange")).unwrap();
    let scoped = |term: &str| {
        let req = SearchRequest::parse(&json!({"sources":["fixture"],"query":term,
            "session_id":SESSION,"roles":["user"],"mode":"exact"}))
        .unwrap();
        serde_json::to_value(memory_search(&cfg, &req)).unwrap()
    };
    let verified = scoped("changedorange");
    assert_eq!(
        verified["source_status"][0]["detail"]["exact"]["reason"], "INDEX_STALE",
        "{verified}"
    );
    assert!(
        !verified["results"].as_array().unwrap().is_empty(),
        "{verified}"
    );
    assert!(scoped("ordinaryblue")["results"]
        .as_array()
        .unwrap()
        .is_empty());
    fs::write(&primary, prior).unwrap();
    fs::remove_file(&other).unwrap();
    inspect(1);
    let fixed = fs::read_to_string(&primary).unwrap().replace("{!", "{}");
    fs::write(&primary, &fixed).unwrap();
    inspect(0);
    // Change only the middle of a known damaged prefix and append a
    // complete record. Neither 8 KiB stamp sees the repair.
    let padding = format!("{{\"padding\":\"{}\"}}\n", "a".repeat(12000));
    let mixed = format!("{head}\n{padding}{{!\n{padding}{valid}\n");
    fs::write(&primary, &mixed).unwrap();
    inspect(1);
    fs::write(&primary, mixed.replace("{!", "{}") + &padding).unwrap();
    inspect(0);
}

#[test]
fn workbuddy_repairs_the_committed_middle_before_appending() {
    use agent_memory::recall::read::{memory_read, ReadRequest};
    use agent_memory::recall::search::{memory_search, SearchRequest};
    let env = support::TestEnv::new();
    let root = env.root("session-home");
    let path = root.join(format!("proj/{SESSION}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = env.write_config(&json!({
        "version":2, "source_order":["fixture"],"domain":"default",
        "sources":[{"source_id":"fixture","kind":"workbuddy","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":env.root("private-cache")
    }));
    let config = load_config(&file).unwrap();
    let msg = |s: &str| {
        json!({"id":s,"timestamp":1792311111000_i64,"type":"message",
        "role":"user","content":[{"type":"text","text":s}],"sessionId":SESSION})
        .to_string()
    };
    let pad = json!({"padding":"x".repeat(12000)});
    let records = format!(
        "{}\n{pad}\n{}\n{pad}\n",
        msg("beforecorruption"),
        msg("recoveredmiddle")
    );
    let restored = format!("{records}{}\n", msg("appendedtail"));
    for damaged in [&records, &restored] {
        fs::write(
            &path,
            damaged.replace("recoveredmiddle\"", "recoveredmiddle!"),
        )
        .unwrap();
        let first = index_all(&config, None, false).unwrap();
        assert_eq!(first[0].detail.as_ref().unwrap()["corrupt_sessions"], 1);
        fs::write(&path, &restored).unwrap();
        for _ in 0..2 {
            let report = index_all(&config, None, false).unwrap();
            assert_eq!(report[0].rows, 3, "{report:?}");
            assert!(report[0]
                .detail
                .as_ref()
                .unwrap()
                .get("corrupt_sessions")
                .is_none());
            for word in ["beforecorruption", "recoveredmiddle", "appendedtail"] {
                let request = SearchRequest::parse(
                    &json!({"mode":"exact","query":word,"sources":["fixture"]}),
                )
                .unwrap();
                let res = serde_json::to_value(memory_search(&config, &request)).unwrap();
                let read = ReadRequest::parse(&json!({"ref":res["results"][0]["ref"]})).unwrap();
                let value = serde_json::to_value(memory_read(&config, &read)).unwrap();
                assert_eq!(value["ok"], true, "{value}");
                assert!(value["segments"].to_string().contains(word), "{value}");
            }
        }
    }
}

#[test]
fn codex_publishes_a_proved_cut_while_the_rollout_grows() {
    let env = support::TestEnv::new();
    let root = env.root("moving");
    let cache = env.root("local");
    let path = root.join(format!(
        "sessions/2026/01/01/rollout-2026-01-01T01-01-01-{SESSION}.jsonl"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut output = BufWriter::new(fs::File::create(&path).unwrap());
    writeln!(
        output,
        "{}",
        json!({"timestamp":CLOCK,"type":"session_meta","payload":{"id":SESSION,"source":"cli"}})
    )
    .unwrap();
    let line = |i: u64| {
        json!({"timestamp":CLOCK,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("entry {i}")}]}}).to_string()
    };
    for i in 0..COUNT {
        writeln!(output, "{}", line(i)).unwrap();
    }
    drop(output);
    let config=env.write_config(&json!({"version":2,"source_order":["cx"],"domain":"default",
        "sources":[{"source_id":"cx","kind":"codex","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},"telemetry":{"enabled":false},"cache_root":cache}));
    let cfg = load_config(&config).unwrap();
    let signal = source_dir(&cache, "cx").join("migration-progress.json");
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = done.clone();
    let writer = std::thread::spawn(move || {
        let mut count = 0;
        let started = Instant::now();
        let extra = path.with_file_name(
            "rollout-2026-01-01T01-01-02-22222222-2222-4222-8222-222222222222.jsonl",
        );
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        while !flag.load(std::sync::atomic::Ordering::Acquire)
            && started.elapsed() < Duration::from_secs(60)
        {
            if count > 0
                || fs::read(&signal)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|v| {
                        v["phase"] == "projecting"
                            && v["processed"].as_u64().unwrap_or_default() >= 4096
                    })
            {
                if count == 0 {
                    let staged = extra.with_extension("new");
                    fs::write(
                        &staged,
                        format!(
                            "{}\n{}\n",
                            json!({"timestamp":CLOCK,"type":"session_meta",
                       "payload":{"id":"22222222-2222-4222-8222-222222222222","source":"cli"}}),
                            line(54321)
                        ),
                    )
                    .unwrap();
                    fs::rename(staged, &extra).unwrap();
                }
                file.write_all(format!("{}\n", line(COUNT + count)).as_bytes())
                    .unwrap();
                count += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        count
    });
    let first = index_all(&cfg, None, false);
    done.store(true, std::sync::atomic::Ordering::Release);
    let writes = writer.join().unwrap();
    let reports = first.unwrap();
    let r = &reports[0];
    assert!(writes > 0 && r.status == "built", "{writes} {r:?}");
    assert_eq!(r.rows, COUNT);
    assert_eq!(r.detail.as_ref().unwrap()["catchup_pending"], true);
    let second = index_all(&cfg, None, false).unwrap();
    assert_eq!(second[0].rows, COUNT + writes + 1, "{:?}", second[0]);
    let before = source_digest(&cfg, &cfg.sources[0]);
    let third = index_all(&cfg, None, true).unwrap();
    assert_eq!(third[0].rows, COUNT + writes + 1);
    assert_eq!(source_digest(&cfg, &cfg.sources[0]), before);
}

#[test]
fn correct_an_ordinary_middle_and_append_in_one_poll() {
    let env = support::TestEnv::new();
    let root = env.root("rewrite");
    let path = root.join(format!(
        "sessions/2026/01/01/rollout-2026-01-01T00-00-01-{SESSION}.jsonl"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let line = |body: &str| {
        json!({"timestamp":CLOCK,"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":body}]}})
        .to_string()
    };
    let contents = format!(
        "{}\n{}\n{}\n{}\n",
        json!({"timestamp":CLOCK,"type":"session_meta","payload":{"id":SESSION,"source":"cli"}}),
        line(&"a".repeat(10000)),
        line("oldmiddle"),
        line(&"b".repeat(10000))
    );
    fs::write(&path, &contents).unwrap();
    let cfg=load_config(&env.write_config(&json!({"version":2,"source_order":["cx"],"domain":"default",
        "sources":[{"source_id":"cx","kind":"codex","root":root,"enabled":true}],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},"telemetry":{"enabled":false},"cache_root":env.root("rewrite-cache")}))).unwrap();
    assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 3);
    fs::write(
        &path,
        contents.replace("oldmiddle", "newmiddle") + &line("appended") + "\n",
    )
    .unwrap();
    for _ in 0..2 {
        assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 4);
    }
    let after = source_digest(&cfg, &cfg.sources[0]);
    assert_eq!(index_all(&cfg, None, true).unwrap()[0].rows, 4);
    assert_eq!(after, source_digest(&cfg, &cfg.sources[0]));
}
