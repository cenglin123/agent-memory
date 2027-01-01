//! Kill only the test's own CLI after a committed private batch. The host
//! remains open in WAL mode so a later correction need not touch the main DB.
mod support;

use agent_memory::recall::{
    config::load_config,
    fulltext::{build::index_all, digest::source_digest, source_dir},
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const MESSAGES: u64 = 12288;

fn interrupt(config: &Path, marker: &Path) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .arg("index")
        .arg("--config")
        .arg(config)
        .args(["--source", "oc"])
        .spawn()
        .expect("start isolated indexer");
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("indexer exited before checkpoint: {status}");
        }
        let saved = fs::read(marker)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
        let ready = saved.is_some_and(|v| {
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

#[test]
fn resume_time_ties_and_reject_a_changed_wal() {
    let env = support::TestEnv::new();
    let root = env.root("synthetic-oc");
    let db = Connection::open(root.join("opencode.db")).unwrap();
    db.execute_batch(support::V2_SCHEMA).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         INSERT INTO session_v2 VALUES ('test', 'Example', 'D:/test', 0, 1, NULL);
         ALTER TABLE session_message ADD COLUMN time_updated INTEGER;
         CREATE INDEX time_id_idx ON session_message(time_updated, id);",
    )
    .unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO session_message
         SELECT printf('m%07d', i), 'test', i, 'user', i,
           CASE i WHEN 1 THEN NULL WHEN 2 THEN 'bad'
           ELSE json_object('text', 'synthetic text ' || i) END, 42
         FROM n",
        [MESSAGES as i64],
    )
    .unwrap();

    for mutate in [false, true] {
        let cache = env.root(if mutate { "changed" } else { "stable" });
        let path = env.write_config(&json!({
            "version": 2, "source_order": ["oc"], "domain":"default",
            "sources": [env.opencode_source("oc", &root)],
            "interpreter": {"kb": {"command":"C:/unused/python.exe"}},
            "telemetry": {"enabled":false}, "cache_root":cache,
        }));
        let cfg = load_config(&path).unwrap();
        let progress = source_dir(&cache, "oc").join("migration-progress.json");
        interrupt(&path, &progress);
        if mutate {
            db.execute_batch(
                "DELETE FROM session_message WHERE id='m0000003';
                     UPDATE session_message SET data='{}' WHERE id='m0000004';
                     UPDATE session_v2 SET title='Corrected';",
            )
            .unwrap();
        }
        let report = &index_all(&cfg, None, false).unwrap()[0];
        assert_eq!(report.status, "built", "{report:?}");
        let counters = &report.cost.counters;
        let restored = counters
            .get("index.opencode_resumed_rows")
            .copied()
            .unwrap_or(0);
        let read = counters["index.opencode_host_rows_read"];
        assert_eq!(restored + read, MESSAGES - u64::from(mutate));
        if mutate {
            assert_eq!(restored, 0);
        } else {
            assert!(restored >= 4096 && read > 0, "{counters:?}");
        }
        let resumed = source_digest(&cfg, &cfg.sources[0]);
        assert_eq!(resumed.status, "ready");
        assert_eq!(
            resumed.doc_keys.as_ref().unwrap().count,
            MESSAGES - 2 - 2 * u64::from(mutate)
        );
        let rebuilt = &index_all(&cfg, None, true).unwrap()[0];
        assert_eq!(rebuilt.status, "built", "{rebuilt:?}");
        assert_eq!(source_digest(&cfg, &cfg.sources[0]), resumed);
    }
}

// A WAL reset, a new message with an old clock and unrelated host bookkeeping
// may invalidate a physical stamp. They cannot invalidate an identical,
// independently re-read input prefix. A new part on a sealed row must do so.
#[test]
fn resumed_prefix_survives_an_append_but_checks_its_own_parts() {
    let env = support::TestEnv::new();
    let root = env.root("live");
    let db = Connection::open(root.join("opencode.db")).unwrap();
    db.execute_batch(support::V2_SCHEMA).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE session_part(session_id TEXT, message_id TEXT, ordinal INTEGER, type TEXT, data TEXT, PRIMARY KEY(session_id,message_id,ordinal,type));
         INSERT INTO session_v2 VALUES ('s','Title','D:/test',0,42,NULL);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<6144)
         INSERT INTO session_message
         SELECT printf('m%05d',i),'s',i,'user',i%7,json_object('text','record ' || i) FROM n;",
    ).unwrap();
    for part_changed in [false, true] {
        let cache = env.root(if part_changed { "edit" } else { "append" });
        let path = env.write_config(&json!({
            "version":2,"source_order":["oc"],"domain":"default",
            "sources":[env.opencode_source("oc",&root)],
            "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
            "telemetry":{"enabled":false},"cache_root":cache,
        }));
        let cfg = load_config(&path).unwrap();
        interrupt(
            &path,
            &source_dir(&cache, "oc").join("migration-progress.json"),
        );
        db.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); UPDATE session_v2 SET time_updated=123;",
        )
        .unwrap();
        if part_changed {
            db.execute_batch("INSERT INTO session_part VALUES ('s','m00001',2,'text',json_object('type','text','text','newer evidence'));").unwrap();
        } else {
            db.execute_batch("INSERT INTO session_message VALUES ('late','s',6145,'assistant',1,json_object('text','added'));").unwrap();
        }
        let report = &index_all(&cfg, None, false).unwrap()[0];
        assert_eq!(report.status, "built", "{report:?}");
        let c = &report.cost.counters;
        assert!(c["index.opencode_prefix_rows_verified"] >= 4096);
        if part_changed {
            assert!(!c.contains_key("index.opencode_resumed_rows"));
            assert_eq!(c["index.opencode_prefix_changed"], 1);
        } else {
            assert!(c["index.opencode_resumed_rows"] >= 4096);
            assert_eq!(
                c["index.opencode_host_rows_read"] + c["index.opencode_resumed_rows"],
                6145
            );
        }
        assert_eq!(report.rows, 6145 + u64::from(part_changed));
        let before = source_digest(&cfg, &cfg.sources[0]);
        assert_eq!(before.status, "ready");
        assert_eq!(index_all(&cfg, None, true).unwrap()[0].status, "built");
        assert_eq!(before, source_digest(&cfg, &cfg.sources[0]));
    }
}

// A heartbeat is a real committed transaction. A metadata-only heartbeat
// must neither re-project all messages nor invalidate a finished image.
#[test]
fn live_wal_cutover_replays_only_the_changed_owners() {
    let env = support::TestEnv::new();
    let root = env.root("wal-source");
    let db = Connection::open(root.join("opencode.db")).unwrap();
    db.execute_batch(support::V2_SCHEMA).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE session_part(session_id TEXT, message_id TEXT, ordinal INTEGER, type TEXT, data TEXT, PRIMARY KEY(session_id,message_id,ordinal,type));
         INSERT INTO session_v2 VALUES ('s','Original','D:/test',1,42,NULL);
         INSERT INTO session_v2 VALUES ('t','Note','D:/test',1,42,NULL);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12288)
         INSERT INTO session_message
         SELECT printf('m%05d',i),'s',i,'user',42,json_object('text','record ' || i) FROM n;
         INSERT INTO session_part VALUES ('s','m00001',2,'text',json_object('type','text','text','seed'));
         INSERT INTO session_part VALUES ('s','m00005',2,'text',json_object('type','text','text','old'));
         INSERT INTO session_message VALUES ('x','t',1,'user',1,json_object('text','title change'));",
    ).unwrap();
    let cache = env.root("cache");
    let path = env.write_config(&json!({
        "version":2,"source_order":["oc"],"domain":"default",
        "sources":[env.opencode_source("oc",&root)],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache,
    }));
    let cfg = load_config(&path).unwrap();
    let marker = source_dir(&cache, "oc").join("migration-progress.json");
    let changed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = changed.clone();
    let writer = std::thread::spawn(move || {
        let start = Instant::now();
        let mut writes = 0;
        let mut fired = false;
        while !flag.load(std::sync::atomic::Ordering::Acquire)
            && start.elapsed() < Duration::from_secs(120)
        {
            let progress = fs::read(&marker)
                .ok()
                .and_then(|r| serde_json::from_slice::<Value>(&r).ok());
            if !fired
                && progress.is_some_and(|p| {
                    p["phase"] == "projecting" && p["processed"].as_u64().unwrap_or(0) >= 4096
                })
            {
                db.execute_batch(
                    "BEGIN;
                     UPDATE session_v2 SET title='Revised' WHERE id='t';
                     UPDATE session_message SET data=json_object('text','revision') WHERE id='m00002';
                     DELETE FROM session_message WHERE id='m00003';
                     UPDATE session_part SET data=json_object('type','text','text','corrected') WHERE message_id='m00001';
                     DELETE FROM session_part WHERE message_id='m00005';
                     INSERT INTO session_part VALUES ('s','m00006',2,'text',json_object('type','text','text','added'));
                     INSERT INTO session_message VALUES ('tail','s',12289,'assistant',0,json_object('text','tail'));
                     COMMIT; PRAGMA wal_checkpoint(PASSIVE);"
                ).unwrap();
                fired = true;
            }
            db.execute(
                "UPDATE session_v2 SET time_updated=time_updated+1 WHERE id='s'",
                [],
            )
            .unwrap();
            writes += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        (db, writes, fired)
    });
    let output = index_all(&cfg, None, false);
    changed.store(true, std::sync::atomic::Ordering::Release);
    let (_host, writes, fired) = writer.join().unwrap();
    assert!(fired && writes > 2, "did not overlap live projection");
    let report = &output.unwrap()[0];
    assert_eq!(report.status, "built", "{report:?}");
    assert_eq!(report.cost.counters["index.catchup_passes"], 1);
    assert_eq!(report.cost.counters["index.opencode_delta_owners"], 7);
    assert!(report.cost.counters["index.opencode_host_rows_read"] < 12300);
    assert_eq!(
        report.detail.as_ref().unwrap()["opencode"]["snapshot_published"],
        true
    );
    let before = source_digest(&cfg, &cfg.sources[0]);
    assert_eq!(before.status, "ready");
    let after = &index_all(&cfg, None, true).unwrap()[0];
    assert_eq!(after.status, "built");
    assert_eq!(
        before,
        source_digest(&cfg, &cfg.sources[0]),
        "live generation must equal a clean rebuild"
    );
}

#[test]
fn same_path_database_replacement_is_not_an_incremental_tail() {
    let env = support::TestEnv::new();
    let root = env.root("moved-source");
    let path = root.join("opencode.db");
    let cache = env.root("moved-cache");
    let cfg = load_config(&env.write_config(&json!({
        "version":2,"source_order":["oc"],"domain":"default",
        "sources":[env.opencode_source("oc",&root)],
        "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache,
    })))
    .unwrap();
    for (seq, body) in ["former", "current"].iter().enumerate() {
        if seq > 0 {
            fs::rename(&path, root.join("original.db")).unwrap();
        }
        let db = Connection::open(&path).unwrap();
        db.execute_batch(support::V2_SCHEMA).unwrap();
        db.execute_batch("INSERT INTO session_v2 VALUES ('s','case','D:/test',1,42,NULL);")
            .unwrap();
        db.execute(
            "INSERT INTO session_message VALUES ('m','s',1,'user',42,json_object('text',?1))",
            [body],
        )
        .unwrap();
        drop(db);
        let r = &index_all(&cfg, None, false).unwrap()[0];
        assert_eq!(r.status, "built", "{r:?}");
        if seq > 0 {
            assert_eq!(
                r.reason.as_deref(),
                Some("source_carrier_replaced"),
                "{r:?}"
            );
            let digest = source_digest(&cfg, &cfg.sources[0]);
            assert_eq!(index_all(&cfg, None, true).unwrap()[0].rows, 1);
            assert_eq!(source_digest(&cfg, &cfg.sources[0]), digest);
        }
    }
}

#[test]
fn changing_only_invocation_metadata_and_adding_a_blob_is_visible() {
    let env = support::TestEnv::new();
    let root = env.root("invocation");
    let cache = env.root("cache");
    let db = Connection::open(root.join("opencode.db")).unwrap();
    db.execute_batch(support::V2_SCHEMA).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE session_part(session_id TEXT, message_id TEXT, ordinal INTEGER, type TEXT, data BLOB,call_id TEXT,PRIMARY KEY(session_id,message_id,ordinal,type));
        INSERT INTO session_v2 VALUES ('s','case','D:/test',1,42,NULL);
        INSERT INTO session_message VALUES ('m','s',1,'assistant',42,json_object('agent','plan','model','small','content',json_array()));
        INSERT INTO session_part VALUES ('s','m',1,'tool',json_object('type','tool','tool','color',
        'state',json_object('status','completed','input',json_object('q','orange'),'output','receipt')),'first');").unwrap();
    let cfg=load_config(&env.write_config(&json!({
        "version":2,"source_order":["oc"],"domain":"default",
        "sources":[env.opencode_source("oc",&root)],"interpreter":{"kb":{"command":"C:/unused/python.exe"}},
        "telemetry":{"enabled":false},"cache_root":cache,
    }))).unwrap();
    assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 2);
    db.execute_batch("UPDATE session_part SET call_id='revised';
       UPDATE session_message SET seq=9, data=json_object('agent','edited','model','large','content',json_array());").unwrap();
    let r = &index_all(&cfg, None, false).unwrap()[0];
    assert_eq!(r.rows, 2, "{r:?}");
    let path = Path::new(r.path.as_ref().unwrap());
    let fresh =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let n:i64=fresh.query_row("SELECT COUNT(*) FROM doc_keys WHERE message_seq=9 AND call_id='revised' AND agent='edited' AND model='large'",[],|r|r.get(0)).unwrap();
    assert_eq!(n, 2);
    drop(fresh);
    db.execute_batch("INSERT INTO session_part SELECT session_id,message_id,2,type,CAST(data AS BLOB),'next' FROM session_part WHERE ordinal=1").unwrap();
    let (health, _, report) =
        agent_memory::recall::fulltext::freshness::health_report(&cfg, &cfg.sources[0], path);
    assert_eq!(health, "stale", "{report}");
    assert_eq!(report["kinds"]["tool_input"]["source_rows"], 2);
    assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 4);
}
