//! Strict device search keeps the configured index identity and never
//! augments its coverage with timestamps from the original notes.

mod support;

use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::search::{
    memory_search_with, SearchOptions, SearchRequest, SearchResponse,
};
use serde_json::json;
use support::TestEnv;

fn changed_device(env: &TestEnv) -> RecallConfig {
    let source = env.md_source("dev", "device", &env.root("notes"));
    let mut value = env.config_value(vec![source], vec!["dev"]);
    value["version"] = json!(2);
    value["cache_root"] = json!(env.root("cache"));
    value["telemetry"] = json!({"enabled": false});
    value["domain"] = json!("default");
    let config = load_config(&env.write_config(&value)).unwrap();
    let path = "notes/2026-01-01_a.md";
    env.write(path, b"---\nsummary: Prior\n---\ncoverageprobe ab\n");
    index_all(&config, Some("dev"), false).unwrap();
    // A size change is deterministic even on filesystems with coarse mtimes.
    env.write(
        path,
        b"---\nsummary: Later\nstatus: superseded\n---\ncoverageprobe ab more\n",
    );
    config
}

fn search(config: &RecallConfig, mode: &str, query: &str, strict: bool) -> SearchResponse {
    let request = SearchRequest::parse(&json!({"mode":mode, "query":query})).unwrap();
    memory_search_with(
        config,
        &request,
        &SearchOptions {
            strict_snapshot: strict,
            ..SearchOptions::default()
        },
    )
}

fn compare_coverage(normal: &SearchResponse, strict: &SearchResponse, mode: &str) {
    let mut expected = normal.source_status[0].detail.as_ref().unwrap()["coverage"].clone();
    assert_eq!(expected["rows"], 1);
    assert_eq!(expected["sessions"], 1);
    assert!(
        expected
            .as_object_mut()
            .unwrap()
            .remove("stale_since")
            .is_some(),
        "{mode}"
    );
    assert_eq!(
        strict.source_status[0].detail.as_ref().unwrap()["coverage"],
        expected,
        "{mode}"
    );
}

#[test]
fn strict_device_index_coverage_omits_live_metadata_even_on_zero_hits() {
    let env = TestEnv::new();
    let config = changed_device(&env);
    for mode in ["exact", "auto", "hybrid"] {
        for query in ["coverageprobe", "absentprobe"] {
            let normal = search(&config, mode, query, false);
            let strict = search(&config, mode, query, true);
            compare_coverage(&normal, &strict, mode);
            if query == "coverageprobe" {
                assert_eq!(normal.results[0].hit_id, strict.results[0].hit_id);
                assert_eq!(strict.results[0].title, "[状态未知] Prior");
            } else {
                assert!(strict.results.is_empty());
            }
        }
    }
}

#[test]
fn strict_device_scan_fallback_does_not_probe_original_for_coverage() {
    let env = TestEnv::new();
    let config = changed_device(&env);
    let normal = search(&config, "exact", "ab", false);
    let strict = search(&config, "exact", "ab", true);
    assert_eq!(strict.results[0].title, "[已替代] Later");
    compare_coverage(&normal, &strict, "short-term scan");
}

#[test]
fn stale_device_index_keeps_cached_counts_on_all_strict_fallback_paths() {
    let env = TestEnv::new();
    let config = changed_device(&env);
    let index = agent_memory::recall::fulltext::active_index_path(&env.root("cache"), "dev");
    let conn = rusqlite::Connection::open(index).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE meta SET value = 'projector-1' WHERE key = 'projector_version'",
            []
        )
        .unwrap(),
        1
    );
    drop(conn);
    for mode in ["exact", "hybrid", "auto"] {
        // A filter requires an index in auto mode, exercising INDEX_REQUIRED.
        let request = SearchRequest::parse(&json!({
            "mode":mode, "query":"coverageprobe", "roles":["user"]
        }))
        .unwrap();
        let run = |strict_snapshot| {
            memory_search_with(
                &config,
                &request,
                &SearchOptions {
                    strict_snapshot,
                    ..SearchOptions::default()
                },
            )
        };
        let normal = run(false);
        let strict = run(true);
        assert_eq!(strict.results[0].title, "[已替代] Later");
        assert_eq!(
            strict.source_status[0].detail.as_ref().unwrap()["reason"],
            if mode == "auto" {
                "INDEX_REQUIRED"
            } else {
                "INDEX_STALE"
            }
        );
        compare_coverage(&normal, &strict, mode);
    }
}
