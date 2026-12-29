//! Test-only filesystem helpers for unit tests.
//!
//! Unit tests under `src/recall/**` create fixture files, but
//! `tests/recall_boundary.rs` scans that tree for filesystem write entry points.
//! The write lives here instead: `cfg(test)` keeps it out of production builds,
//! and being outside `src/recall` keeps the tripwire strict — a write added to
//! production recall code is still caught.

/// Write a fixture file (test code only).
pub(crate) fn write_file(
    path: impl AsRef<std::path::Path>,
    body: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    std::fs::write(path, body)
}

/// Create a fixture directory (test code only).
pub(crate) fn create_dir_all(path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(all(windows, test))]
#[test]
fn live_only_search_keeps_live_hits_in_a_mixed_v3_index() {
    use crate::recall::config::RecallConfig;
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("claude");
    let legacy = temp.path().join("archive");
    crate::archive::Archive::init(&legacy).unwrap();
    let live_id = "11111111-1111-4111-8111-111111111111";
    let archived_id = "22222222-1111-4111-8111-111111111111";
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    for (id, text) in [
        (live_id, "uniquecheckpointlive"),
        (archived_id, "uniquecheckpointarchived"),
    ] {
        let line = json!({"type":"user","entrypoint":"cli","sessionId":id,"cwd":"C:/work",
            "uuid":"x","timestamp":"2026-10-31T10:00:00Z","message":{"role":"user","content":text}});
        write_file(dir.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }
    let config = RecallConfig::from_value(&json!({
        "version":3, "domain":"default", "source_order":["a"], "cache_root":temp.path().join("cache"),
        "sources":[{"source_id":"a","kind":"claude_code","root":root,"enabled":true},
            {"source_id":"archive","kind":"archive","root":legacy,"enabled":false}],
        "interpreter":{"kb":{"command":"C:/python.exe"},"embedding":{"model_id":"fake-hash-v1","dimension":32,"normalization":"l2","backend":"fake"}},
        "automatic_recall":{"sources":[{"source_id":"a","kind":"claude_code","root":root,"scope":"local"}]}
    })).unwrap();
    let opts = crate::capture_all::CaptureAllOptions {
        root: None,
        domain: "default".into(),
        only_source: None,
        session_since: None,
        plan: false,
        skip_if_locked: false,
    };
    assert_eq!(
        crate::capture_all::capture_all(&config, &opts).unwrap().1,
        0
    );
    std::fs::remove_file(dir.join(format!("{archived_id}.jsonl"))).unwrap();
    crate::recall::fulltext::build::index_all(&config, None, false).unwrap();
    let request = |word: &str, mode: &str| {
        crate::recall::search::SearchRequest::parse(
            &json!({"query":word,"mode":mode,"sources":["a"]}),
        )
        .unwrap()
    };
    assert!(crate::recall::search::memory_search(
        &config,
        &request("uniquecheckpointarchived", "exact")
    )
    .results
    .iter()
    .any(|h| h.snippet.contains("uniquecheckpointarchived")));
    let view = config.automatic_config(None).unwrap();
    let automatic = |word: &str| {
        crate::recall::search::automatic_pointer_search(&view, &request(word, "hybrid"))
    };
    let result = automatic("uniquecheckpointlive");
    assert!(
        result
            .results
            .iter()
            .any(|h| h.snippet.contains("uniquecheckpointlive")),
        "{result:?}"
    );
    assert!(!automatic("uniquecheckpointarchived")
        .results
        .iter()
        .any(|h| h.snippet.contains("uniquecheckpointarchived")
            || h.reference.locator.archive_fallback.is_some()));
}
