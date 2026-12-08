//! `sources[].reason`: an optional, validated annotation that makes a
//! deliberate source decision (for example `index:false` because the source
//! carries credentials) visible on the query side.
//!
//! Every fixture is synthetic and lives under a temporary root.

mod support;

use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::fulltext::freshness::health_report_with_path;
use agent_memory::recall::fulltext::{configured_cache_root, index_path};
use agent_memory::recall::search::{memory_search, SearchRequest, SearchResponse};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn docs_source(root: &Path, enabled: bool, reason: Option<&str>) -> Value {
    let mut source = json!({
        "source_id": "docs",
        "kind": "docs",
        "root": root.to_string_lossy(),
        "enabled": enabled,
        "index": false,
    });
    if let Some(reason) = reason {
        source["reason"] = json!(reason);
    }
    source
}

fn config_value(cache: &Path, source: Value) -> Value {
    json!({
        "version": 2,
        "sources": [source],
        "source_order": ["docs"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache.to_string_lossy(),
    })
}

fn write_docs(env: &support::TestEnv) -> PathBuf {
    let root = env.root("docs");
    env.write("docs/manual.md", b"# Manual\nbody needlereason\n");
    root
}

fn search(config_path: &Path, request: Value) -> SearchResponse {
    let config = load_config(config_path).unwrap();
    let parsed = SearchRequest::parse(&request).unwrap();
    memory_search(&config, &parsed)
}

#[test]
fn reason_reaches_memory_search_source_status() {
    let env = support::TestEnv::new();
    let root = write_docs(&env);
    let cache = env.root("cache");
    let config_path = env.write_json(
        "recall.json",
        &config_value(&cache, docs_source(&root, true, Some("credential-bearing"))),
    );

    let response = search(&config_path, json!({"query": "needlereason"}));
    assert_eq!(response.source_status.len(), 1);
    assert_eq!(
        response.source_status[0].reason.as_deref(),
        Some("credential-bearing")
    );
    // A runtime cause keeps its own field: the configured reason never
    // overwrites `detail.reason`.
    assert_eq!(
        response.source_status[0].detail.as_ref().unwrap()["reason"],
        json!("INDEX_REQUIRED")
    );
    let serialized = serde_json::to_value(&response).unwrap();
    assert_eq!(
        serialized["source_status"][0]["reason"],
        json!("credential-bearing")
    );
}

#[test]
fn the_motivating_kb_and_codex_entries_accept_reason() {
    let env = support::TestEnv::new();
    let kb_root = env.root("kb");
    let codex_root = env.root("codex");
    let cache = env.root("cache");
    let value = json!({
        "version": 2,
        "sources": [
            {
                "source_id": "kb",
                "kind": "kb",
                "root": kb_root.to_string_lossy(),
                "enabled": true,
                "reason": "credential-bearing",
            },
            {
                "source_id": "codex",
                "kind": "codex",
                "root": codex_root.to_string_lossy(),
                "enabled": true,
                "index": false,
                "reason": "manual-opt-out",
            }
        ],
        "source_order": ["kb", "codex"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache.to_string_lossy(),
    });

    let config = RecallConfig::from_value(&value).expect("kb and codex accept reason");
    assert_eq!(
        config.sources[0].reason.as_deref(),
        Some("credential-bearing")
    );
    assert_eq!(config.sources[1].reason.as_deref(), Some("manual-opt-out"));
    assert!(!config.sources[1].index);
}

#[test]
fn a_disabled_source_explicitly_requested_keeps_its_reason() {
    let env = support::TestEnv::new();
    let root = write_docs(&env);
    let other = env.root("other");
    let cache = env.root("cache");
    let mut value = config_value(&cache, docs_source(&root, false, Some("manual-opt-out")));
    value["sources"].as_array_mut().unwrap().push(json!({
        "source_id": "other",
        "kind": "device",
        "root": other.to_string_lossy(),
        "enabled": true,
    }));
    value["source_order"] = json!(["other"]);
    let config_path = env.write_json("recall.json", &value);

    let response = search(
        &config_path,
        json!({"query": "needlereason", "sources": ["docs"]}),
    );
    assert_eq!(response.source_status.len(), 1);
    assert_eq!(response.source_status[0].status, "unconfigured");
    assert_eq!(
        response.source_status[0].reason.as_deref(),
        Some("manual-opt-out")
    );
}

#[test]
fn index_health_json_carries_the_configured_reason() {
    let env = support::TestEnv::new();
    let root = env.root("opencode");
    let cache = env.root("cache");
    let value = json!({
        "version": 2,
        "sources": [{
            "source_id": "oc",
            "kind": "opencode",
            "root": root.to_string_lossy(),
            "enabled": true,
            "index": false,
            "reason": "credential-bearing",
        }],
        "source_order": ["oc"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": cache.to_string_lossy(),
    });
    let config_path = env.write_json("recall.json", &value);
    let config = load_config(&config_path).unwrap();
    let cache_root = configured_cache_root(&config).unwrap();
    let path = index_path(&cache_root, "oc");

    let (status, code, output) = health_report_with_path(&config, &config.sources[0], &path, None);
    assert_eq!(status, "missing_index");
    assert_eq!(code, 3);
    assert_eq!(output["reason"], json!("credential-bearing"));
}

#[test]
fn output_is_unchanged_when_reason_is_absent() {
    let env = support::TestEnv::new();
    let root = write_docs(&env);
    let cache = env.root("cache");
    let config_path = env.write_json(
        "recall.json",
        &config_value(&cache, docs_source(&root, true, None)),
    );
    let config = load_config(&config_path).unwrap();
    let cache_root = configured_cache_root(&config).unwrap();
    let path = index_path(&cache_root, "docs");

    let (_, _, health) = health_report_with_path(&config, &config.sources[0], &path, None);
    assert!(health.get("reason").is_none());

    let response = search(&config_path, json!({"query": "needlereason"}));
    assert!(response.source_status[0].reason.is_none());
    let serialized = serde_json::to_value(&response).unwrap();
    assert!(serialized["source_status"][0].get("reason").is_none());
}

#[test]
fn reason_validation_keeps_unknown_keys_rejected() {
    let env = support::TestEnv::new();
    let root = write_docs(&env);
    let cache = env.root("cache");

    let mut accepted = config_value(&cache, docs_source(&root, true, Some("archived")));
    accepted["sources"][0]["note"] = json!("not a known key");
    let error = RecallConfig::from_value(&accepted).unwrap_err();
    assert_eq!(
        error.detail.as_ref().unwrap()["path"],
        json!("sources[0].note")
    );
    assert_eq!(
        error.detail.as_ref().unwrap()["reason"],
        json!("unknown_key")
    );

    for (value, reason) in [
        (json!(""), "empty_value"),
        (json!("   "), "empty_value"),
        (json!(42), "invalid_type"),
        (json!("界".repeat(201)), "too_long"),
    ] {
        let mut config = config_value(&cache, docs_source(&root, true, None));
        config["sources"][0]["reason"] = value;
        let error = RecallConfig::from_value(&config).unwrap_err();
        assert_eq!(
            error.detail.as_ref().unwrap()["path"],
            json!("sources[0].reason")
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["reason"],
            json!(reason),
            "reason value {reason}"
        );
    }

    // 200 characters are accepted, including multibyte characters.
    let mut boundary = config_value(&cache, docs_source(&root, true, None));
    boundary["sources"][0]["reason"] = json!("界".repeat(200));
    let config = RecallConfig::from_value(&boundary).expect("200 characters");
    assert_eq!(
        config.sources[0].reason.as_ref().unwrap().chars().count(),
        200
    );
}
