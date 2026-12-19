//! Device search admits dated direct children. Older text refs can name an
//! undated file, but must never descend into subdirectories.

mod support;

use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::contract::codes;
use agent_memory::recall::fulltext::{active_index_path, build::index_all};
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest, SearchResponse};
use rusqlite::Connection;
use serde_json::{json, Value};
use support::TestEnv;

const GOOD: &str = "2024-02-29_direct.md";
const NESTED: &str = r"2026-01-01_a\b.md";
const BODY: &[u8] = b"evidenceword synthetic text\n";

fn setup(env: &TestEnv) -> RecallConfig {
    let source = env.md_source("dev", "device", &env.root("notes"));
    let mut value = env.config_value(vec![source], vec!["dev"]);
    value["version"] = json!(2);
    value["cache_root"] = json!(env.root("cache"));
    value["domain"] = json!("default");
    value["telemetry"] = json!({"enabled": false});
    env.write(&format!("notes/{GOOD}"), BODY);
    load_config(&env.write_config(&value)).unwrap()
}

fn search(config: &RecallConfig, mode: &str) -> SearchResponse {
    let request = SearchRequest::parse(&json!({
        "query": "evidenceword", "mode": mode, "limit": 1
    }))
    .unwrap();
    memory_search(config, &request)
}

#[test]
fn device_ref_rejects_an_existing_subdirectory_even_for_matching_bytes() {
    let env = TestEnv::new();
    let config = setup(&env);
    let mut reference = search(&config, "legacy").results.remove(0).reference;
    env.write("notes/2026-01-01_a/b.md", BODY);
    for name in [NESTED, "2026-01-01_a/b.md", "2026-01-01_a:b.md"] {
        reference.rel_path = name.into();
        let request = ReadRequest::parse(&json!({"ref": reference})).unwrap();
        let result = memory_read(&config, &request);
        assert_eq!(result.code, Some(codes::REF_LOCATOR_MISSING), "{name}");
        assert!(result.text.is_none());
    }
    env.write("notes/note.md", BODY);
    reference.rel_path = "note.md".into();
    let direct = ReadRequest::parse(&json!({"ref": reference})).unwrap();
    assert!(memory_read(&config, &direct).ok);
}

#[test]
fn invalid_dates_are_excluded_from_build_unchanged_probe_and_coverage() {
    let env = TestEnv::new();
    let config = setup(&env);
    env.write("notes/２０２６-01-01_nonascii.md", BODY);
    env.write("notes/2023-02-29_invalid.md", BODY);
    #[cfg(unix)]
    env.write(&format!("notes/{NESTED}"), BODY);
    assert_eq!(index_all(&config, None, false).unwrap()[0].rows, 1);
    env.write("notes/2024-13-01_invalid.md", BODY);
    let hits = search(&config, "exact");
    assert_eq!(hits.results[0].reference.rel_path, GOOD);
    let detail = hits.source_status[0].detail.as_ref().unwrap();
    assert!(detail["coverage"].is_object(), "{detail}");
    assert!(detail["coverage"].get("stale_since").is_none(), "{detail}");
    let report = &index_all(&config, None, false).unwrap()[0];
    assert_eq!(report.status, "unchanged", "{report:?}");
    assert_eq!(report.rows, 1);
}

#[test]
fn legacy_cache_with_non_direct_rows_cannot_displace_a_valid_page() {
    let env = TestEnv::new();
    let config = setup(&env);
    let previous = "2026-01-01_old.md";
    let original = env.write(&format!("notes/{previous}"), BODY);
    assert_eq!(index_all(&config, None, false).unwrap()[0].rows, 2);
    // Simulate a cache from Unix, where a literal backslash is a filename byte.
    let path = active_index_path(&env.root("cache"), "dev");
    {
        let db = Connection::open(&path).unwrap();
        for table in ["units", "doc_keys"] {
            db.execute(
                &format!("UPDATE {table} SET rel_path=?1 WHERE rel_path=?2"),
                [NESTED, previous],
            )
            .unwrap();
        }
        let raw: String = db
            .query_row("SELECT value FROM meta WHERE key='watermark'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut wm: Value = serde_json::from_str(&raw).unwrap();
        let stamp = wm["files"]
            .as_object_mut()
            .unwrap()
            .remove(previous)
            .unwrap();
        wm["files"][NESTED] = stamp;
        db.execute(
            "UPDATE meta SET value=?1 WHERE key='watermark'",
            [wm.to_string()],
        )
        .unwrap();
    }
    std::fs::remove_file(original).unwrap();
    env.write("notes/2026-01-01_a/b.md", BODY);
    for mode in ["exact", "auto", "hybrid", "legacy"] {
        let page = search(&config, mode);
        assert_eq!(page.results.len(), 1, "{mode}");
        assert_eq!(page.results[0].reference.rel_path, GOOD, "{mode}");
    }
    let updated = &index_all(&config, None, false).unwrap()[0];
    assert_eq!(updated.rows, 1, "{updated:?}");
    assert_eq!(search(&config, "exact").results[0].reference.rel_path, GOOD);
}
