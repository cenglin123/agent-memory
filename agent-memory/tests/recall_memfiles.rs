//! Host memory files (`memfiles`): an explicit allow-list of individual host
//! memory files, indexed as markdown chunks and read back by chunk pointer.
//!
//! Every fixture is synthetic and lives under a temporary root. Paths are
//! injected through the configuration exactly like every other recall source;
//! nothing here reads a real host directory.

use agent_memory::recall::config::load_config;
use agent_memory::recall::contract::{SCHEMA_MEMFILES_MD_V1, SOURCE_KIND_MEMFILES};
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::memfiles::MAX_FILE_BYTES;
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

fn memfiles_source(files: Vec<String>, root: Option<&Path>, index: bool) -> Value {
    let mut source = json!({
        "source_id": "host_mem",
        "kind": "memfiles",
        "files": files,
        "enabled": true,
        "index": index,
    });
    if let Some(root) = root {
        source["root"] = json!(p(root));
    }
    source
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

#[test]
fn one_host_memory_file_is_indexed_and_read_back() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    write_text(
        &memory,
        "# OpenCode memories\nopencode needle-opencode\n## Deployment\ndeploy needle-deploy\n",
    );
    // No `root`: the source derives the deepest directory shared by its
    // patterns, so refs stay relative and no absolute path is embedded.
    let config_path = config(&env, memfiles_source(vec![p(&memory)], None, true), &cache);
    let reports = build(&config_path);
    assert_eq!(reports[0].source_kind, "memfiles");
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert!(reports[0].rows >= 2, "{:?}", reports[0]);
    assert_eq!(reports[0].detail.as_ref().unwrap()["files"], json!(1));

    let response = search(
        &config_path,
        json!({"query": "needle-deploy", "mode": "exact", "sources": ["host_mem"], "limit": 10}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    let hit = &response.results[0];
    assert_eq!(hit.source_kind, SOURCE_KIND_MEMFILES);
    assert_eq!(hit.reference.schema_gen, SCHEMA_MEMFILES_MD_V1);
    assert_eq!(hit.reference.rel_path, "memories.md");
    assert!(hit.title.contains("Deployment"), "{}", hit.title);

    let read_back = read(&config_path, serde_json::to_value(&hit.reference).unwrap());
    assert_eq!(read_back.segments.len(), 1, "{read_back:?}");
    assert!(read_back.segments[0].text.contains("needle-deploy"));
    assert!(!read_back.segments[0].text.contains("needle-opencode"));
}

#[test]
fn doubled_separators_are_normalized_and_stay_readable() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    write_text(&memory, "# Normalized\nneedle-normalized\n");
    let doubled = p(&memory).replace("/opencode/", "//opencode//");
    let config_path = config(&env, memfiles_source(vec![doubled], None, true), &cache);
    build(&config_path);
    let response = search(
        &config_path,
        json!({"query": "needle-normalized", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    assert_eq!(response.results[0].reference.rel_path, "memories.md");
    let read_back = read(
        &config_path,
        serde_json::to_value(&response.results[0].reference).unwrap(),
    );
    assert!(
        read_back.segments[0].text.contains("needle-normalized"),
        "{read_back:?}"
    );
}

#[test]
fn a_glob_indexes_every_host_memory_file() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    write_text(
        &host.join(".config/opencode/memories.md"),
        "# OpenCode\nneedle-opencode\n",
    );
    write_text(
        &host.join(".config/codex/memories.md"),
        "# Codex\nneedle-codex\n",
    );
    write_text(&host.join(".config/dsh/memories.md"), "# DSH\nneedle-dsh\n");
    let pattern = format!("{}/*/memories.md", p(&host.join(".config")));
    let config_path = config(&env, memfiles_source(vec![pattern], None, true), &cache);
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert_eq!(reports[0].detail.as_ref().unwrap()["files"], json!(3));

    for (query, rel) in [
        ("needle-opencode", "opencode/memories.md"),
        ("needle-codex", "codex/memories.md"),
        ("needle-dsh", "dsh/memories.md"),
    ] {
        let response = search(
            &config_path,
            json!({"query": query, "mode": "exact", "sources": ["host_mem"], "limit": 10}),
        );
        assert_eq!(response.results.len(), 1, "{query}: {response:?}");
        assert_eq!(response.results[0].reference.rel_path, rel);
    }
}

#[test]
fn a_missing_pattern_is_recorded_and_the_other_file_still_indexes() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let present = host.join(".config/opencode/memories.md");
    write_text(&present, "# Present\nneedle-present\n");
    let missing = host.join(".config/codex/memories.md");
    let config_path = config(
        &env,
        memfiles_source(vec![p(&missing), p(&present)], None, true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["files"], json!(1), "{detail}");
    assert_eq!(detail["missing_patterns"], json!(1), "{detail}");

    let response = search(
        &config_path,
        json!({"query": "needle-present", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
}

#[test]
fn a_source_with_no_readable_file_is_unavailable_but_does_not_break_others() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let missing = host.join(".config/opencode/memories.md");
    let docs_root = env.root("docs");
    write_text(&docs_root.join("manual.md"), "# Manual\nneedle-manual\n");
    let value = json!({
        "version": 2,
        "sources": [
            memfiles_source(vec![p(&missing)], None, true),
            {"source_id": "docs", "kind": "docs", "root": p(&docs_root),
             "enabled": true, "include": [], "exclude": []}
        ],
        "source_order": ["host_mem", "docs"],
        "interpreter": {"kb": {"command": "C:/python/python.exe"}},
        "domain": "default",
        "telemetry": {"enabled": false},
        "cache_root": p(&cache),
    });
    let config_path = env.write_json("recall.json", &value);
    let reports = build(&config_path);
    let by_id = |id: &str| {
        reports
            .iter()
            .find(|report| report.source_id == id)
            .unwrap()
    };
    // The build records the empty allow-list (and leaves an empty index rather
    // than stale rows); the search response is what reports the source as
    // unavailable.
    let host_report = by_id("host_mem");
    assert_eq!(
        host_report.detail.as_ref().unwrap()["files"],
        json!(0),
        "{host_report:?}"
    );
    assert_eq!(
        host_report.detail.as_ref().unwrap()["missing_patterns"],
        json!(1),
        "{host_report:?}"
    );
    assert_eq!(by_id("docs").status, "built");

    let response = search(
        &config_path,
        json!({"query": "needle-manual", "mode": "exact", "sources": ["docs", "host_mem"]}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    let host_status = response
        .source_status
        .iter()
        .find(|status| status.source_id == "host_mem")
        .unwrap();
    assert_eq!(host_status.status, "unavailable", "{host_status:?}");
}

#[test]
fn deleting_or_binarizing_a_file_drops_its_rows() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    write_text(&memory, "# Alpha\nneedle-alpha\n");
    let config_path = config(&env, memfiles_source(vec![p(&memory)], None, true), &cache);
    build(&config_path);
    let first = search(
        &config_path,
        json!({"query": "needle-alpha", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(first.results.len(), 1, "{first:?}");

    // Text -> binary: the old chunk must disappear from the index, not be
    // served with a ref that readback has to reject.
    write(&memory, b"\xff\xfe\x00needle-alpha\x00");
    let binary_build = build(&config_path);
    assert_eq!(
        binary_build[0].detail.as_ref().unwrap()["skipped_binary"],
        json!(1),
        "{:?}",
        binary_build[0]
    );
    let binary_hit = search(
        &config_path,
        json!({"query": "needle-alpha", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(binary_hit.results.len(), 0, "{binary_hit:?}");

    // Delete: the empty allow-list clears rows instead of leaving a stale hit.
    std::fs::remove_file(&memory).unwrap();
    let deleted_build = build(&config_path);
    assert_eq!(
        deleted_build[0].detail.as_ref().unwrap()["files"],
        json!(0),
        "{:?}",
        deleted_build[0]
    );
    let deleted_hit = search(
        &config_path,
        json!({"query": "needle-alpha", "sources": ["host_mem"]}),
    );
    assert_eq!(deleted_hit.results.len(), 0, "{deleted_hit:?}");
    let status = deleted_hit
        .source_status
        .iter()
        .find(|status| status.source_id == "host_mem")
        .unwrap();
    assert_eq!(status.status, "unavailable", "{status:?}");
}

#[cfg(windows)]
#[test]
fn an_unreadable_file_is_skipped_without_failing_the_source() {
    use std::os::windows::fs::OpenOptionsExt;

    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let readable = host.join(".config/opencode/memories.md");
    let denied = host.join(".config/codex/memories.md");
    write_text(&readable, "# Readable\nneedle-readable\n");
    write_text(&denied, "# Denied\nneedle-denied\n");
    // A sharing-mode-0 handle makes the second open fail with access/sharing
    // denied, the same failure class as a permission-denied file.
    let _lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&denied)
        .unwrap();
    let config_path = config(
        &env,
        memfiles_source(vec![p(&readable), p(&denied)], None, true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["skipped_unreadable"], json!(1), "{detail}");

    let readable_hit = search(
        &config_path,
        json!({"query": "needle-readable", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(readable_hit.results.len(), 1, "{readable_hit:?}");
    let denied_hit = search(
        &config_path,
        json!({"query": "needle-denied", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(denied_hit.results.len(), 0, "{denied_hit:?}");
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_is_skipped_without_failing_the_source() {
    use std::os::unix::fs::PermissionsExt;

    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let readable = host.join(".config/opencode/memories.md");
    let denied = host.join(".config/codex/memories.md");
    write_text(&readable, "# Readable\nneedle-readable\n");
    write_text(&denied, "# Denied\nneedle-denied\n");
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
    let config_path = config(
        &env,
        memfiles_source(vec![p(&readable), p(&denied)], None, true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["skipped_unreadable"], json!(1), "{detail}");
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn an_oversized_file_is_indexed_up_to_the_prefix_only() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    let mut body = String::from("# Big\nneedle-early\n");
    while body.len() <= MAX_FILE_BYTES + 16 * 1024 {
        body.push_str(&"x".repeat(1023));
        body.push('\n');
    }
    body.push_str("needle-late\n");
    write_text(&memory, &body);
    let config_path = config(&env, memfiles_source(vec![p(&memory)], None, true), &cache);
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    assert_eq!(
        reports[0].detail.as_ref().unwrap()["truncated_files"],
        json!(1),
        "{:?}",
        reports[0]
    );

    let early = search(
        &config_path,
        json!({"query": "needle-early", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(early.results.len(), 1, "{early:?}");
    let late = search(
        &config_path,
        json!({"query": "needle-late", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(late.results.len(), 0, "{late:?}");
}

#[test]
fn a_binary_file_is_skipped_and_the_text_file_still_indexes() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let text = host.join(".config/opencode/memories.md");
    let binary = host.join(".config/opencode/state.bin");
    write_text(&text, "# Text\nneedle-text\n");
    write(&binary, b"\xff\xfe\x00needle-binary\x00\x01\x02");
    let config_path = config(
        &env,
        memfiles_source(vec![p(&text), p(&binary)], None, true),
        &cache,
    );
    let reports = build(&config_path);
    assert_eq!(reports[0].status, "built", "{:?}", reports[0]);
    let detail = reports[0].detail.as_ref().unwrap();
    assert_eq!(detail["skipped_binary"], json!(1), "{detail}");
    assert_eq!(detail["skipped_unreadable"], Value::Null, "{detail}");

    let text_hit = search(
        &config_path,
        json!({"query": "needle-text", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(text_hit.results.len(), 1, "{text_hit:?}");
    let binary_hit = search(
        &config_path,
        json!({"query": "needle-binary", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(binary_hit.results.len(), 0, "{binary_hit:?}");
}

#[test]
fn index_false_keeps_the_source_readable_through_the_scan() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    write_text(&memory, "# Unindexed\nneedle-unindexed\n");
    let config_path = config(&env, memfiles_source(vec![p(&memory)], None, false), &cache);
    let reports = build(&config_path);
    assert_eq!(
        reports[0].status, "skipped_index_opt_out",
        "{:?}",
        reports[0]
    );
    assert!(!cache.join("live").join("host_mem").exists());

    let response = search(
        &config_path,
        json!({"query": "needle-unindexed", "sources": ["host_mem"], "limit": 10}),
    );
    assert_eq!(response.results.len(), 1, "{response:?}");
    let hit = &response.results[0];
    assert_eq!(hit.reference.schema_gen, SCHEMA_MEMFILES_MD_V1);
    let read_back = read(&config_path, serde_json::to_value(&hit.reference).unwrap());
    assert_eq!(read_back.segments.len(), 1, "{read_back:?}");
    assert!(read_back.segments[0].text.contains("needle-unindexed"));
}

#[test]
fn a_forged_ref_outside_the_allow_list_is_rejected() {
    let env = support::TestEnv::new();
    let cache = env.root("cache");
    let host = env.root("host");
    let memory = host.join(".config/opencode/memories.md");
    let other = host.join(".config/opencode/secrets.md");
    write_text(&memory, "# Memory\nneedle-memory\n");
    write_text(&other, "# Other\nneedle-other\n");
    let config_path = config(&env, memfiles_source(vec![p(&memory)], None, true), &cache);
    build(&config_path);
    let response = search(
        &config_path,
        json!({"query": "needle-memory", "mode": "exact", "sources": ["host_mem"]}),
    );
    assert_eq!(response.results.len(), 1);
    let mut reference = serde_json::to_value(&response.results[0].reference).unwrap();
    reference["rel_path"] = json!("secrets.md");
    // Re-hash the range is not needed: membership is checked before bytes.
    let refused = read(&config_path, reference);
    assert!(refused.segments.is_empty(), "{refused:?}");
    assert_eq!(refused.exit_code, 5, "{refused:?}");
}

#[test]
fn narrowing_selection_rejects_cached_hits_and_refs_before_refresh() {
    let env = support::TestEnv::new();
    let root = env.root("narrow");
    let cache = env.root("cache");
    let a = root.join("one.md");
    let b = root.join("two.md");
    write_text(&a, "keepmarker");
    write_text(&b, "restrictedmarker");
    let path = config(
        &env,
        memfiles_source(vec![p(&a), p(&b)], Some(&root), true),
        &cache,
    );
    let _ = build(&path);
    let query = |mode: &str| json!({"query":"restrictedmarker","mode":mode});
    let hits = search(&path, query("exact"));
    assert_eq!(hits.results.len(), 1, "{hits:?}");
    let reference = serde_json::to_value(&hits.results[0].reference).unwrap();
    let path = config(
        &env,
        memfiles_source(vec![p(&a)], Some(&root), true),
        &cache,
    );
    for refreshed in [false, true] {
        if refreshed {
            let _ = build(&path);
        }
        for mode in ["auto", "exact", "hybrid"] {
            let response = search(&path, query(mode));
            assert!(
                response.results.is_empty(),
                "{mode} {refreshed} {response:?}"
            );
        }
        assert!(read(&path, reference.clone()).segments.is_empty());
    }
    let ok = search(&path, json!({"query":"keepmarker","mode":"exact"}));
    assert_eq!(ok.results.len(), 1, "{ok:?}");
}
