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
