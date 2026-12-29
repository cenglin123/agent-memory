//! A device supersession is a local, one-hop evidence link.

mod support;

use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::contract::codes;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest, SearchResult};
use serde_json::json;
use support::TestEnv;

const OLD: &str = "notes/2024-01-01_old.md";
const NEW: &str = "notes/2024-02-29_new.md";
const MODES: [&str; 4] = ["legacy", "exact", "auto", "hybrid"];

fn config(env: &TestEnv) -> RecallConfig {
    let source = env.md_source("device", "device", &env.root("notes"));
    let mut value = env.config_value(vec![source], vec!["device"]);
    value["version"] = json!(2);
    value["cache_root"] = json!(env.root("cache"));
    value["telemetry"] = json!({"enabled": false});
    value["domain"] = json!("default");
    load_config(&env.write_config(&value)).unwrap()
}

fn query(config: &RecallConfig, mode: &str, query: &str) -> Vec<SearchResult> {
    let request = SearchRequest::parse(&json!({"query": query, "mode": mode})).unwrap();
    memory_search(config, &request).results
}

#[test]
fn indented_example_is_not_a_lifecycle_declaration() {
    for (fields, expected) in [
        ("status: superseded\nevidence: |\n  superseded_by: 2024-02-29_new", "[已替代] Old"),
        ("evidence: |\n  status: superseded\n  superseded_by: 2024-02-29_new\n  review_after: 2000-01-01\n  verified_at: null", "Old"),
        ("status: deprecated\nexample:\n  status: active", "[已弃用] Old"),
    ] {
        let env = TestEnv::new();
        let config = config(&env);
        env.write(OLD, format!("---\nsummary: Old\n{fields}\n---\noldonlytoken\n").as_bytes());
        env.write(NEW, b"newonlytoken\n");
        index_all(&config, Some("device"), false).unwrap();
        for mode in MODES {
            let hits = query(&config, mode, "oldonlytoken");
            assert_eq!(hits[0].title, expected, "{mode}");
            assert!(hits[0].related.is_empty(), "{mode}");
        }
    }
}

#[test]
fn empty_successor_cannot_supply_an_evidence_range() {
    let env = TestEnv::new();
    let config = config(&env);
    env.write(OLD, b"---\nstatus: superseded\nsuperseded_by: 2024-02-29_new\nlinks: [2024-02-29_new]\n---\noldonlytoken\n");
    env.write(NEW, b"");
    index_all(&config, Some("device"), false).unwrap();
    for mode in MODES {
        let hits = query(&config, mode, "oldonlytoken");
        assert!(hits[0].related.is_empty(), "{mode}");
    }
}

#[test]
fn successor_is_a_local_readable_reference_and_refreshes_without_reindexing() {
    let env = TestEnv::new();
    let config = config(&env);
    env.write(OLD, b"---\nsummary: Old decision\nstatus: superseded\nsuperseded_by: '2024-02-29_new'\n---\noldonlytoken\n");
    let original =
        "---\r\nsummary: New decision\r\nstatus: deprecated\r\n---\r\nnewonlytoken 本机\r\n";
    env.write(NEW, original.as_bytes());
    index_all(&config, Some("device"), false).unwrap();
    for mode in MODES {
        let hits = query(&config, mode, "oldonlytoken");
        assert_eq!(hits.len(), 1, "{mode}");
        assert_eq!(hits[0].title, "[已替代] Old decision");
        assert_eq!(hits[0].related.len(), 1, "{mode}");
        let next = &hits[0].related[0];
        assert_eq!(next.title, "[替代指向] [已弃用] New decision");
        assert_eq!((next.edge, next.direction, next.hops), ("link", "out", 1));
        assert_eq!(next.reference.rel_path, "2024-02-29_new.md");
        let read = ReadRequest::parse(&json!({"ref": next.reference})).unwrap();
        assert_eq!(memory_read(&config, &read).text.as_deref(), Some(original));
        assert_eq!(
            query(&config, mode, "newonlytoken")[0].title,
            "[已弃用] New decision"
        );
        assert!(query(&config, mode, "替代指向").is_empty());
    }
    let before = query(&config, "exact", "oldonlytoken");
    let old_ref = ReadRequest::parse(&json!({"ref": before[0].related[0].reference})).unwrap();
    // Identical names and bytes on another device still do not match this ref.
    env.write(&format!("peer/{NEW}"), original.as_bytes());
    let peer = env.md_source("device", "device", &env.root("peer/notes"));
    let peer_config = load_config(&env.write_json(
        "peer-config.json",
        &env.config_value(vec![peer], vec!["device"]),
    ))
    .unwrap();
    let foreign = memory_read(&peer_config, &old_ref);
    assert_eq!(foreign.code, Some(codes::REF_ROOT_MISMATCH));
    assert!(foreign.text.is_none());
    let updated = original.replace("deprecated", "active    ");
    assert_eq!(updated.len(), original.len());
    env.write(NEW, updated.as_bytes());
    assert_eq!(memory_read(&config, &old_ref).code, Some(codes::REF_STALE));
    for mode in MODES {
        let hits = query(&config, mode, "oldonlytoken");
        assert_eq!(hits[0].related[0].title, "[替代指向] New decision");
    }
}

#[test]
fn successor_wins_link_ties_and_never_recurses() {
    let env = TestEnv::new();
    let config = config(&env);
    env.write(OLD, b"---\nstatus: superseded\nsuperseded_by: 2024-02-29_new.md\nlinks: [2024-01-03_b, 2024-01-04_c, 2024-01-02_a, 2024-02-29_new]\ntags: [dup]\n---\noldonlytoken\n");
    env.write(NEW, b"---\nsummary: Intermediate\nstatus: superseded\nsuperseded_by: 2024-01-01_old\ntags: [dup]\n---\nother\n");
    for name in ["2024-01-02_a", "2024-01-03_b", "2024-01-04_c"] {
        env.write(&format!("notes/{name}.md"), b"ordinary link");
    }
    index_all(&config, Some("device"), false).unwrap();
    for mode in MODES {
        let hits = query(&config, mode, "oldonlytoken");
        let related = &hits[0].related;
        assert_eq!(related.len(), 3);
        assert_eq!(related[0].title, "[替代指向] [已替代] Intermediate");
        assert_eq!(related[1].reference.rel_path, "2024-01-02_a.md");
        assert_eq!(related[2].reference.rel_path, "2024-01-03_b.md");
    }
}

#[test]
fn invalid_or_ambiguous_targets_are_never_followed() {
    let env = TestEnv::new();
    let config = config(&env);
    for name in [
        "2024-02-29_new",
        "2023-02-29_invalid",
        "2024-03-01_dual",
        "2024-03-01_dual.md",
    ] {
        env.write(&format!("notes/{name}.md"), b"other");
    }
    for fields in [
        "status: active\nsuperseded_by: 2024-02-29_new",
        "status: active\nstatus: superseded\nsuperseded_by: 2024-02-29_new",
        "status: superseded\nsuperseded_by: null\nsuperseded_by: 2024-02-29_new",
        "status: superseded\nsuperseded_by: 2024-02-29_new\nsuperseded_by: 2024-02-29_new",
        "status: superseded\nsuperseded_by: 2024-01-01_old",
        "status: superseded\nsuperseded_by: 2023-02-29_invalid",
        "status: superseded\nsuperseded_by: 2024-03-01_dual.md",
        "status: superseded\nsuperseded_by: 2024-02-29_missing",
        "status: superseded\nsuperseded_by: ../notes/2024-02-29_new.md",
        "status: superseded\nsuperseded_by: ..\\notes\\2024-02-29_new",
        "status: superseded\nsuperseded_by: [2024-02-29_new]",
        "status: superseded\nsuperseded_by: 2024-02-29_new, 2024-03-01_dual",
    ] {
        env.write(
            OLD,
            format!("---\n{fields}\n---\noldonlytoken\n").as_bytes(),
        );
        let hits = query(&config, "legacy", "oldonlytoken");
        assert!(hits[0].related.is_empty(), "{fields}");
    }
}
