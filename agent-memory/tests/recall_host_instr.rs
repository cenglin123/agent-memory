//! Host instruction files (`host_instr`): the files an OpenCode configuration
//! names under `instructions`, resolved and indexed like `memfiles`.
//!
//! Every fixture is synthetic and lives under a temporary root. The host
//! configuration file is written by the test, so no real host directory is
//! read.

use agent_memory::recall::config::load_config;
use agent_memory::recall::contract::{SCHEMA_HOST_INSTR_MD_V1, SOURCE_KIND_HOST_INSTR};
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest, ReadResponse};
use agent_memory::recall::search::{memory_search, SearchRequest, SearchResponse};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

mod support;

fn p(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn write_text(path: &Path, text: &str) {
    write(path, text.as_bytes());
}

fn config(env: &support::TestEnv, source: Value, cache: &Path) -> PathBuf {
    let id = source["source_id"].as_str().unwrap().to_string();
    let value = json!({
        "version": 2,
        "sources": [source],
        "source_order": [id],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": p(cache),
    });
    env.write_json("recall.json", &value)
}

fn host_instr_source(config_path: &Path, extra: Value, index: bool) -> Value {
    json!({
        "source_id": "opencode_instr",
        "kind": "host_instr",
        "host": "opencode",
        "config_path": p(config_path),
        "key": "instructions",
        "extra_files": extra,
        "enabled": true,
        "index": index,
    })
}

fn build(config_path: &Path) -> Vec<agent_memory::recall::fulltext::build::BuildReport> {
    let loaded = load_config(config_path).unwrap();
    index_all(&loaded, None, false).unwrap()
}

fn search(config_path: &Path, request: Value) -> SearchResponse {
    let config = load_config(config_path).unwrap();
    let parsed = SearchRequest::parse(&request).unwrap();
    memory_search(&config, &parsed)
}

fn read(config_path: &Path, reference: Value) -> ReadResponse {
    let config = load_config(config_path).unwrap();
    let request = ReadRequest::parse(&json!({
        "ref": reference,
        "context_before": 0,
        "context_after": 0,
        "max_bytes": 8192,
    }))
    .unwrap();
    memory_read(&config, &request)
}

fn status<'a>(
    response: &'a SearchResponse,
    source_id: &str,
) -> &'a agent_memory::recall::contract::SourceStatus {
    response
        .source_status
        .iter()
        .find(|status| status.source_id == source_id)
        .unwrap()
}

#[test]
fn jsonc_array_relative_tilde_glob_and_extra_files_are_resolved() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-memory\n",
    );
    write_text(
        &host.join(".config/opencode/notes/a.md"),
        "# Note A\nneedle-note-a\n",
    );
    write_text(&host.join(".agents/AGENTS.md"), "# Agents\nneedle-agents\n");
    write_text(
        &host.join(".config/opencode/extra/EXTRA.md"),
        "# Extra\nneedle-extra\n",
    );
    // Comments, a trailing comma and a duplicate pattern: the resolver must
    // tolerate all three.
    write_text(
        &config_file,
        r#"{
            // OpenCode imports these files; this is not a built-in memory store.
            "instructions": [
                "MEMORY.md",
                "./notes/*.md", // relative to this file's directory
                "~/.agents/AGENTS.md",
                "MEMORY.md",
            ],
            "theme": "https://example.test//not-a-comment",
        }"#,
    );
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!(["extra/EXTRA.md"]), true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["files"], json!(4), "{detail}");
    assert_eq!(detail["duplicate_files"], json!(1), "{detail}");
    assert_eq!(detail["outside_config_dir"], json!(1), "{detail}");
    assert_eq!(detail["config_file"], json!("opencode.jsonc"), "{detail}");

    for (query, rel) in [
        ("needle-memory", "MEMORY.md"),
        ("needle-note-a", "notes/a.md"),
        ("needle-extra", "extra/EXTRA.md"),
    ] {
        let response = search(
            &config_path,
            json!({"query": query, "mode": "exact", "sources": ["opencode_instr"]}),
        );
        assert_eq!(response.results.len(), 1, "{query}: {response:?}");
        assert_eq!(response.results[0].source_kind, SOURCE_KIND_HOST_INSTR);
        assert_eq!(
            response.results[0].reference.schema_gen,
            SCHEMA_HOST_INSTR_MD_V1
        );
        assert_eq!(response.results[0].reference.rel_path, rel);
        let read_back = read(
            &config_path,
            serde_json::to_value(&response.results[0].reference).unwrap(),
        );
        assert_eq!(read_back.segments.len(), 1, "{read_back:?}");
        assert!(read_back.segments[0].text.contains(query), "{read_back:?}");
    }

    let outside = search(
        &config_path,
        json!({"query": "needle-agents", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(outside.results.len(), 1, "{outside:?}");
    let rel = &outside.results[0].reference.rel_path;
    assert!(rel.starts_with("@outside/"), "{rel}");
    let read_back = read(
        &config_path,
        serde_json::to_value(&outside.results[0].reference).unwrap(),
    );
    assert!(read_back.segments[0].text.contains("needle-agents"));

    let live = status(&outside, "opencode_instr");
    assert_eq!(live.status, "ok", "{live:?}");
    assert_eq!(live.detail.as_ref().unwrap()["files"], json!(4));
    assert_eq!(
        live.detail.as_ref().unwrap()["outside_config_dir"],
        json!(1)
    );
}

#[test]
fn status_codes_separate_missing_config_missing_key_no_files_and_parse_errors() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");

    // 1. Configuration file does not exist.
    let missing = host.join(".config/opencode/opencode.jsonc");
    let config_path = config(&env, host_instr_source(&missing, json!([]), true), &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "unavailable", "{live:?}");
    assert_eq!(live.code, Some("CONFIG_NOT_FOUND"), "{live:?}");
    assert_eq!(
        live.detail.as_ref().unwrap()["reason"],
        json!("config_not_found")
    );

    // 2. Configuration exists but the key is absent.
    write_text(&missing, r#"{"theme": "dark"}"#);
    let config_path = config(&env, host_instr_source(&missing, json!([]), true), &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "unavailable", "{live:?}");
    assert_eq!(live.code, Some("KEY_MISSING"), "{live:?}");

    // 3. The key exists but every named file is missing.
    write_text(&missing, r#"{"instructions": ["gone.md"]}"#);
    let config_path = config(&env, host_instr_source(&missing, json!([]), true), &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "unavailable", "{live:?}");
    assert_eq!(live.code, Some("NO_FILES"), "{live:?}");
    assert_eq!(
        live.detail.as_ref().unwrap()["missing_patterns"],
        json!(["gone.md"]),
        "{live:?}"
    );

    // 4. The key exists with the wrong type.
    write_text(&missing, r#"{"instructions": 42}"#);
    let config_path = config(&env, host_instr_source(&missing, json!([]), true), &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "unavailable", "{live:?}");
    assert_eq!(live.code, Some("KEY_INVALID"), "{live:?}");

    // 5. Invalid JSONC: a clear parse error, never a panic or empty result.
    write_text(&missing, r#"{"instructions": ["a.md",] "broken": }"#);
    let config_path = config(&env, host_instr_source(&missing, json!([]), true), &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "unavailable", "{live:?}");
    assert_eq!(live.code, Some("CONFIG_PARSE_ERROR"), "{live:?}");
    assert!(
        live.detail.as_ref().unwrap()["line"].is_number(),
        "{live:?}"
    );

    // 5. A host this build does not implement stays an explicit status.
    write_text(&missing, r#"{"instructions": ["a.md"]}"#);
    let mut source = host_instr_source(&missing, json!([]), true);
    source["host"] = json!("claude");
    let config_path = config(&env, source, &cache);
    let response = search(
        &config_path,
        json!({"query": "needle-x", "sources": ["opencode_instr"]}),
    );
    let live = status(&response, "opencode_instr");
    assert_eq!(live.code, Some("UNSUPPORTED_HOST"), "{live:?}");
}

#[test]
fn a_string_value_and_partial_miss_are_reported_as_ok_with_missing_patterns() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-live\n",
    );
    // A single string is accepted, not only an array.
    write_text(
        &config_file,
        r#"{"instructions": "MEMORY.md", "ignored": "missing.md"}"#,
    );
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!(["missing.md"]), true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert_eq!(
        reports[0].detail.as_ref().unwrap()["missing_patterns"],
        json!(["missing.md"]),
        "{:?}",
        reports[0]
    );

    let response = search(
        &config_path,
        json!({"query": "needle-live", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    let live = status(&response, "opencode_instr");
    assert_eq!(live.status, "ok", "{live:?}");
    assert_eq!(
        live.detail.as_ref().unwrap()["missing_patterns"],
        json!(["missing.md"]),
        "{live:?}"
    );
}

#[test]
fn extra_files_works_without_the_host_key() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-extra-only\n",
    );
    write_text(&config_file, r#"{"theme": "dark"}"#);
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!(["MEMORY.md"]), true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert_eq!(reports[0].detail.as_ref().unwrap()["files"], json!(1));
    let response = search(
        &config_path,
        json!({"query": "needle-extra-only", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
}

#[test]
fn binary_sensitive_and_directory_entries_are_skipped_explicitly() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-text\n",
    );
    write(
        &host.join(".config/opencode/state.bin"),
        b"\xff\xfe\x00needle-binary\x00",
    );
    write_text(&host.join(".config/opencode/.env"), "TOKEN=needle-secret\n");
    std::fs::create_dir_all(host.join(".config/opencode/notes")).unwrap();
    write_text(
        &config_file,
        r#"{"instructions": ["MEMORY.md", "state.bin", ".env", "notes"]}"#,
    );
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!([]), true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["files"], json!(1), "{detail}");
    assert_eq!(detail["skipped_binary"], json!(1), "{detail}");
    assert_eq!(detail["skipped_sensitive"], json!(1), "{detail}");
    assert_eq!(detail["skipped_directories"], json!(1), "{detail}");
    assert_eq!(detail["missing_patterns"], json!(["notes"]), "{detail}");

    let text = search(
        &config_path,
        json!({"query": "needle-text", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(text.results.len(), 1, "{text:?}");
    for query in ["needle-binary", "needle-secret"] {
        let skipped = search(
            &config_path,
            json!({"query": query, "mode": "exact", "sources": ["opencode_instr"]}),
        );
        assert!(skipped.results.is_empty(), "{query}: {skipped:?}");
    }
}

#[test]
fn index_false_keeps_the_source_readable_through_the_scan() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Unindexed\nneedle-unindexed\n",
    );
    write_text(&config_file, r#"{"instructions": ["MEMORY.md"]}"#);
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!([]), false),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(
        reports[0].status, "skipped_index_opt_out",
        "{:?}",
        reports[0]
    );
    assert!(!cache.join("live").join("opencode_instr").exists());

    let response = search(
        &config_path,
        json!({"query": "needle-unindexed", "sources": ["opencode_instr"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    assert_eq!(
        response.results[0].reference.schema_gen,
        SCHEMA_HOST_INSTR_MD_V1
    );
    let read_back = read(
        &config_path,
        serde_json::to_value(&response.results[0].reference).unwrap(),
    );
    assert!(read_back.segments[0].text.contains("needle-unindexed"));
}

#[test]
fn a_forged_ref_outside_the_instruction_set_is_rejected() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-memory\n",
    );
    write_text(
        &host.join(".config/opencode/secrets.md"),
        "# Other\nneedle-other\n",
    );
    write_text(&config_file, r#"{"instructions": ["MEMORY.md"]}"#);
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!([]), true),
        &cache,
    );
    build(&config_path);
    let response = search(
        &config_path,
        json!({"query": "needle-memory", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(response.results.len(), 1);
    let mut reference = serde_json::to_value(&response.results[0].reference).unwrap();
    reference["rel_path"] = json!("secrets.md");
    let refused = read(&config_path, reference);
    assert!(refused.segments.is_empty(), "{refused:?}");
    assert_eq!(refused.exit_code, 5, "{refused:?}");
}

#[test]
fn a_configuration_change_never_returns_a_dead_indexed_hit() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    write_text(
        &host.join(".config/opencode/MEMORY.md"),
        "# Memory\nneedle-memory\n",
    );
    write_text(
        &host.join(".config/opencode/OTHER.md"),
        "# Other\nneedle-other\n",
    );
    write_text(
        &config_file,
        r#"{"instructions": ["MEMORY.md", "OTHER.md"]}"#,
    );
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!([]), true),
        &cache,
    );
    build(&config_path);
    let before = search(
        &config_path,
        json!({"query": "needle-other", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(before.results.len(), 1, "{before:?}");

    // Remove OTHER.md from the host configuration without rebuilding. Exact
    // mode must not answer from the now-stale file list: a hit there would
    // return a ref that readback rejects.
    write_text(&config_file, r#"{"instructions": ["MEMORY.md"]}"#);
    let stale = search(
        &config_path,
        json!({"query": "needle-other", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert!(
        stale
            .results
            .iter()
            .all(|result| result.reference.rel_path != "OTHER.md"),
        "{stale:?}"
    );
    let live = status(&stale, "opencode_instr");
    assert_eq!(live.code, Some("INDEX_STALE"), "{live:?}");
    assert_eq!(live.detail.as_ref().unwrap()["files"], json!(1), "{live:?}");

    let surviving = search(
        &config_path,
        json!({"query": "needle-memory", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(surviving.results.len(), 1, "{surviving:?}");
    let read_back = read(
        &config_path,
        serde_json::to_value(&surviving.results[0].reference).unwrap(),
    );
    assert!(read_back.segments[0].text.contains("needle-memory"));
}

#[test]
fn a_missing_named_file_drops_its_rows_on_the_next_build() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let config_file = host.join(".config/opencode/opencode.jsonc");
    let memory = host.join(".config/opencode/MEMORY.md");
    write_text(&memory, "# Alpha\nneedle-alpha\n");
    write_text(
        &config_file,
        r#"{"instructions": ["MEMORY.md", "OTHER.md"]}"#,
    );
    write_text(
        &host.join(".config/opencode/OTHER.md"),
        "# Other\nneedle-other\n",
    );
    let config_path = config(
        &env,
        host_instr_source(&config_file, json!([]), true),
        &cache,
    );
    build(&config_path);
    let first = search(
        &config_path,
        json!({"query": "needle-other", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(first.results.len(), 1, "{first:?}");

    std::fs::remove_file(&memory).unwrap();
    let rebuilt = build(&config_path);
    assert!(
        matches!(rebuilt[0].status.as_str(), "built" | "updated"),
        "{:?}",
        rebuilt[0]
    );
    let gone = search(
        &config_path,
        json!({"query": "needle-alpha", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert!(gone.results.is_empty(), "{gone:?}");

    // A partial miss still answers the surviving file and reports the missing
    // pattern beside an `ok` status.
    let surviving = search(
        &config_path,
        json!({"query": "needle-other", "mode": "exact", "sources": ["opencode_instr"]}),
    );
    assert_eq!(surviving.results.len(), 1, "{surviving:?}");
    let live = status(&surviving, "opencode_instr");
    assert_eq!(live.status, "ok", "{live:?}");
    assert_eq!(
        live.detail.as_ref().unwrap()["missing_patterns"],
        json!(["MEMORY.md"]),
        "{live:?}"
    );
}
