//! Synthetic fixtures only. The fake model does not run a process or contact
//! an embedding service. Simulate interruption without adding a release hook.
use agent_memory::recall::config::{load_config, RecallConfig};
use agent_memory::recall::fulltext::{
    build::index_all,
    vectors::{build, VectorReport},
    vectors_path,
};
use agent_memory::recall::semantic::embed::EmbeddingPlan;
use agent_memory::recall::semantic::model::EmbeddingBackend;
use serde_json::{json, Value};
use std::{fs, io::Write, path::PathBuf};

mod support;
#[test]
fn query_cannot_join_an_old_access_check_to_new_rows() {
    use agent_memory::recall::fulltext::{hybrid, open_for_query_handle, query};
    use agent_memory::recall::semantic::embed::SemanticQuery;
    let fixture = Fixture::new();
    fixture.index_text();
    let source = fixture.cfg.source("cx").unwrap();
    let opened = open_for_query_handle(&fixture.cfg, source);
    let index = opened.as_ref().unwrap();
    let map: i64 = index
        .conn
        .query_row("PRAGMA main.mmap_size", [], |r| r.get(0))
        .unwrap();
    let limit = if cfg!(target_pointer_width = "64") {
        1 << 30
    } else {
        1 << 28
    };
    assert!((0..=limit).contains(&map));
    #[cfg(all(windows, target_pointer_width = "64"))]
    assert_eq!(
        map, limit,
        "bundled Windows reader should accept the requested cap"
    );
    let writer = rusqlite::Connection::open(&index.path).unwrap();
    let exact = |q: &str| {
        query::search(
            source,
            &opened,
            None,
            q,
            &query::ExactFilters::default(),
            10,
            0,
            256,
        )
    };
    let semantic = SemanticQuery::new(None, "Synthetic input");
    let mixed = || {
        hybrid::search(
            source,
            &opened,
            "Synthetic input",
            &hybrid::HybridFilters::default(),
            10,
            0,
            256,
            &semantic,
        )
    };
    assert!(matches!(
        exact("Synthetic input"),
        query::ExactSearch::Hits(_)
    ));
    assert!(matches!(mixed(), hybrid::HybridSearch::Hits(_)));
    writer
        .execute_batch("BEGIN; UPDATE conversation_units SET title='not published'; ROLLBACK;")
        .unwrap();
    assert!(matches!(
        exact("Synthetic input"),
        query::ExactSearch::Hits(_)
    ));
    writer
        .execute("UPDATE conversation_units SET title='published'", [])
        .unwrap();
    assert!(
        matches!(mixed(),hybrid::HybridSearch::Fallback(r) if r.detail.as_deref()==Some("source_changed"))
    );
    for q in ["Synthetic input", "ab"] {
        assert!(
            matches!(exact(q),query::ExactSearch::Fallback(r) if r.detail.as_deref()==Some("source_changed") && r.title_hits.is_empty())
        );
    }
}
#[test]
fn hot_projection_is_exact_and_invalidates_on_a_non_header_sql_edit() {
    use agent_memory::recall::fulltext::active_index_path;
    use agent_memory::recall::search::{memory_search, SearchRequest};
    let fixture = Fixture::new();
    fixture.append(COUNT..550);
    fixture.index_text();
    assert_eq!(fixture.run().units, 550);
    let search = |question: &str, filter: Option<&str>| {
        let mut args = json!({"mode":"hybrid","query":question,"sources":["cx"]});
        if let Some(id) = filter {
            args["session_id"] = json!(id);
        }
        let parsed = SearchRequest::parse(&args).unwrap();
        let response = serde_json::to_value(memory_search(&fixture.cfg, &parsed)).unwrap();
        let hybrid = response["source_status"][0]["detail"]["hybrid"].clone();
        (response["results"].clone(), hybrid)
    };
    let first = search("Synthetic input", None);
    let second = search("private input #26", None);
    let scoped = search("Synthetic input", Some(SESSION));
    assert_eq!(first.1["semantic"], "available", "{first:?}");
    assert!(!first.0.as_array().unwrap().is_empty());
    let _runtime = agent_memory::mcp_runtime::McpRuntime::install();
    assert_eq!(first, search("Synthetic input", None));
    assert_eq!(second, search("private input #26", None));
    assert_eq!(scoped, search("Synthetic input", Some(SESSION)));
    let dbpath = active_index_path(
        std::path::Path::new(fixture.cfg.cache_root.as_deref().unwrap()),
        "cx",
    );
    let db = rusqlite::Connection::open(dbpath).unwrap();
    db.execute(
        "UPDATE conversation_units SET text_sha256=lower(hex(zeroblob(32)))",
        [],
    )
    .unwrap();
    drop(db);
    let after = search("Synthetic input", None);
    assert_eq!(after.1["semantic"], "degraded", "{after:?}");
    assert_eq!(after.1["stale_vectors"], 550, "{after:?}");
    assert_eq!(after.1["reason"], "vectors_missing");
}
#[test]
fn same_model_artifact_is_reused_but_replacement_invalidates_it() {
    let mut fixture = Fixture::new();
    let model = fixture._env.path().join("synthetic-model.bin");
    fs::write(&model, b"first").unwrap();
    fixture
        .cfg
        .interpreter
        .embedding
        .as_mut()
        .unwrap()
        .model_path = Some(model.to_string_lossy().into_owned());
    assert_eq!(fixture.run().embedded, COUNT);
    assert_eq!(fixture.run().embedded, 0);
    fs::write(&model, b"different").unwrap();
    let regenerated = fixture.run();
    assert_eq!(regenerated.embedded, COUNT, "{regenerated:?}");
    assert_eq!(fixture.run().embedded, 0);
}

#[test]
fn corrected_quarantined_input_never_uses_the_old_work_item() {
    let mut fixture = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (initial, _) = simulated_at(&mut fixture, &listener, |batch| {
        if batch.iter().any(|text| text.ends_with("#0")) {
            422
        } else {
            200
        }
    });
    assert_eq!(json!(initial)["quarantined"], 1);
    let data = fs::read_to_string(&fixture.log)
        .unwrap()
        .replace("private input #0", "new input #0 fixed");
    fs::write(&fixture.log, data).unwrap();
    fixture.index_text();
    let (retry, observed) = simulated_at(&mut fixture, &listener, |_| 200);
    assert_eq!(retry.embedded, 1, "{retry:?}");
    assert_eq!(observed.len(), 1);
    assert!(observed[0][0].ends_with("#0 fixed"));
    assert_eq!(retry.reused, COUNT - 1);
}
#[test]
fn model_change_after_first_batch_preserves_only_matching_work() {
    let mut fixture = Fixture::new();
    let config = fixture._env.path().join("config.json");
    let prior = fs::read(&config).unwrap();
    let mut round = 0;
    let (report, calls) = simulated(&mut fixture, |_| {
        round += 1;
        if round == 2 {
            let mut changed: Value = serde_json::from_slice(&prior).unwrap();
            changed["interpreter"]["embedding"]["model_id"] = json!("changed-at-source");
            fs::write(&config, changed.to_string()).unwrap();
        }
        200
    });
    assert_eq!(
        report.reason.as_deref(),
        Some("current_source_unavailable"),
        "{report:?}"
    );
    assert_eq!(calls.len(), 2);
    assert_eq!(report.units, 64);
    assert!(!fixture.active.exists());
    let disabled = fixture.run();
    assert_eq!(disabled.status, "degraded");
    fs::write(&config, prior).unwrap();
    fixture.cfg.interpreter.embedding.as_mut().unwrap().backend = EmbeddingBackend::Fake;
    fixture.cfg.interpreter.embedding.as_mut().unwrap().endpoint = None;
    assert_eq!(fixture.run().embedded, COUNT);
}

#[test]
fn concurrent_sql_update_invalidates_in_flight_rows() {
    let mut fixture = Fixture::new();
    let index = agent_memory::recall::fulltext::active_index_path(
        fixture
            .active
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
        "cx",
    );
    let (report, calls) = simulated(&mut fixture, |_| {
        let db = rusqlite::Connection::open(&index).unwrap();
        db.execute("DELETE FROM conversation_units", []).unwrap();
        200
    });
    assert_eq!(calls.len(), 1);
    assert_eq!(
        report.reason.as_deref(),
        Some("current_source_unavailable"),
        "{report:?}"
    );
    assert!(!fixture.active.exists());
}

#[test]
fn interrupted_service_resumes_during_revisions_and_both_ends_advance() {
    let mut fixture = Fixture::new();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut count = 0;
    let (first, requests) = simulated_at(&mut fixture, &socket, |_| {
        count += 1;
        if count > 1 {
            503
        } else {
            200
        }
    });
    assert_eq!(first.status, "degraded");
    assert_eq!(requests.len(), 2);
    assert_eq!(first.embedded, 64);
    fixture.append(COUNT..COUNT + 12);
    fixture.index_text();
    let (success, retry) = simulated_at(&mut fixture, &socket, |_| 200);
    assert_eq!(success.reused, 64, "{success:?}");
    assert_eq!(success.embedded, COUNT + 12 - 64);
    assert!(retry[0][0].ends_with("#152"));
    assert!(retry[0][1].ends_with("#32"));
    assert_eq!(retry.iter().flatten().count() as u64, COUNT + 12 - 64);
}

#[test]
fn a_healthy_retry_on_the_only_pending_input_needs_no_control() {
    let mut fixture = Fixture::new();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (full, _) = simulated_at(&mut fixture, &socket, |_| 200);
    assert_eq!(full.embedded, COUNT);
    fixture.append(COUNT..COUNT + 1);
    fixture.index_text();
    let mut first = true;
    let (success, calls) = simulated_at(&mut fixture, &socket, |_| {
        if first {
            first = false;
            422
        } else {
            200
        }
    });
    assert_eq!(success.embedded, 1, "{success:?}");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
}
// A synthetic HTTP peer bound to one ephemeral loopback port. Neither a real
// model nor an existing local service participates in the failure scenarios.
fn simulated(
    fixture: &mut Fixture,
    respond: impl FnMut(&[String]) -> u16 + Send,
) -> (VectorReport, Vec<Vec<String>>) {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    simulated_at(fixture, &socket, respond)
}

fn simulated_at(
    fixture: &mut Fixture,
    listener: &std::net::TcpListener,
    mut respond: impl FnMut(&[String]) -> u16 + Send,
) -> (VectorReport, Vec<Vec<String>>) {
    use std::io::{BufRead, BufReader, Read};
    listener.set_nonblocking(true).unwrap();
    let spec = fixture.cfg.interpreter.embedding.as_mut().unwrap();
    spec.backend = EmbeddingBackend::Ollama;
    spec.endpoint = Some(format!("http://{}", listener.local_addr().unwrap()));
    let finished = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let peer = scope.spawn(||{
            let mut observed = Vec::new();
            while !finished.load(std::sync::atomic::Ordering::Acquire) {
                let mut socket = match listener.accept() {
                    Ok((socket,_))=> socket,
                    Err(e) if e.kind()==std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(error)=>panic!("{error}")
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
                let mut input=BufReader::new(&socket);
                let mut length=0;
                loop {
                    let mut line=String::new();
                    assert!(input.read_line(&mut line).unwrap()>0);
                    if line.trim().is_empty(){break}
                    if let Some(size)=line.strip_prefix("Content-Length: ") {
                        length=size.trim().parse().unwrap();
                    }
                }
                assert!((1..=1_000_000).contains(&length));
                let mut body=vec![0;length];
                input.read_exact(&mut body).unwrap();
                let request:Value=serde_json::from_slice(&body).unwrap();
                assert_eq!(request["model"], "fake-hash-v1");
                let texts:Vec<String>=serde_json::from_value(request["input"].clone()).unwrap();
                let status=respond(&texts);
                let payload=match status {
                    200 => json!({"embeddings":vec![vec![1.0;32];texts.len()]}).to_string(),
                    201 => "{}".to_string(),
                    _ => "failure".into()
                };
                observed.push(texts);
                write!(socket,"HTTP/1.1 {status} Synthetic\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len()).unwrap();
            }
            observed
        });
        let report = fixture.run();
        finished.store(true, std::sync::atomic::Ordering::Release);
        (report, peer.join().unwrap())
    })
}

#[test]
fn persistent_item_is_retried_alone_and_only_that_input_is_retried_next_time() {
    let mut fixture = Fixture::new();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (report, calls) = simulated_at(&mut fixture, &socket, |batch| {
        if batch.iter().any(|text| text.ends_with("#0")) {
            422
        } else {
            200
        }
    });
    let detail = json!(report);
    assert_eq!(detail["status"], "degraded", "{detail}");
    assert_eq!(detail["code"], "isolated_items");
    assert_eq!(detail["quarantined"], 1);
    assert_eq!(detail["pending"], 1);
    assert_eq!(detail["processed"], COUNT - 1);
    assert_eq!(detail["total"], COUNT);
    assert!(!fixture.active.exists());
    assert!(calls.len() <= 17, "{}", calls.len());
    assert!(calls.iter().any(|c| c == &["memory"]));
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.len() == 1 && c[0].ends_with("#0"))
            .count(),
        2
    );
    let (success, retry) = simulated_at(&mut fixture, &socket, |_| 200);
    assert_eq!(success.status, "built", "{success:?}");
    assert_eq!(success.reused, COUNT - 1);
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].len(), 1);
    assert!(retry[0][0].ends_with("#0"));
    assert!(!fixture.stage.exists() && !fixture.progress.exists());
}

#[test]
fn transient_item_is_not_isolated_and_both_ends_make_progress() {
    let mut fixture = Fixture::new();
    let mut first = true;
    let (report, calls) = simulated(&mut fixture, |batch| {
        if first && batch.iter().any(|text| text.ends_with("#0")) {
            first = false;
            500
        } else {
            200
        }
    });
    assert_eq!(report.embedded, COUNT, "{report:?}");
    assert_eq!(calls.len(), 5);
    assert!(calls[0][0].ends_with("#140"));
    assert!(calls[0][1].ends_with("#0"));
    assert!(!calls.iter().any(|c| c == &["memory"]));
}

#[test]
fn outages_and_invalid_replies_never_quarantine_a_batch() {
    let mut fixture = Fixture::new();
    for code in [500, 503, 201] {
        let (report, calls) = simulated(&mut fixture, |_| code);
        let status = json!(report);
        assert_eq!(status["status"], "degraded", "{status:?}");
        assert_eq!(status["quarantined"], 0);
        assert_eq!(status["processed"], 0);
        assert!(calls.len() <= 9, "{code} {}", calls.len());
        if code != 500 {
            assert_eq!(calls.len(), 1);
        }
    }
}

#[test]
fn changed_carrier_during_inference_prevents_publication() {
    let mut fixture = Fixture::new();
    let log = fixture.log.clone();
    let mut first = true;
    let (report, _) = simulated(&mut fixture, |_| {
        if first {
            first = false;
            fs::write(&log, b"").unwrap();
        }
        200
    });
    assert_eq!(
        report.reason.as_deref(),
        Some("current_source_unavailable"),
        "{report:?}"
    );
    assert!(!fixture.active.exists());
    fixture.index_text();
    let (next, calls) = simulated(&mut fixture, |_| 200);
    assert_eq!(next.units, 0);
    assert!(calls.is_empty());
}

const COUNT: u64 = 141;
const SESSION: &str = "44444444-4444-4444-8444-444444444444";

struct Fixture {
    _env: support::TestEnv,
    cfg: RecallConfig,
    log: PathBuf,
    active: PathBuf,
    stage: PathBuf,
    progress: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let env = support::TestEnv::new();
        let root = env.root("synthetic-codex");
        let cache = env.root("private-cache");
        let log = root.join(format!(
            "sessions/2026/03/06/rollout-2026-03-06T21-50-12-{SESSION}.jsonl"
        ));
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let mut out = fs::File::create(&log).unwrap();
        writeln!(
            out,
            "{}",
            json!({"timestamp":"2026-03-06T21:50:12Z", "type":"session_meta",
            "payload":{"id":SESSION, "cwd":"C:/work", "source":"cli"}})
        )
        .unwrap();
        drop(out);
        let config = env.write_json("config.json", &json!({
            "version":2, "source_order":["cx"], "domain":"default",
            "sources":[{"source_id":"cx", "kind":"codex", "root":root, "enabled":true}],
            "interpreter":{"kb":{"command":"C:/unused/python.exe"},
                "embedding":{"model_id":"fake-hash-v1","dimension":32,"normalization":"l2","backend":"fake"}},
            "telemetry":{"enabled":false}, "cache_root":cache,
        }));
        let active = vectors_path(&cache, "cx");
        let fixture = Self {
            cfg: load_config(&config).unwrap(),
            log,
            stage: active.with_file_name("vectors.pending"),
            progress: active.with_file_name("vectors-progress.json"),
            active,
            _env: env,
        };
        fixture.append(0..COUNT);
        fixture.index_text();
        fixture
    }

    fn append(&self, range: std::ops::Range<u64>) {
        let mut out = fs::OpenOptions::new().append(true).open(&self.log).unwrap();
        for i in range {
            writeln!(out,"{}", json!({"timestamp":"2026-03-06T21:50:13Z","type":"response_item",
                "payload":{"type":"message","role":"user",
                    "content":[{"type":"input_text","text":format!("Synthetic private input #{i}")}]}})).unwrap();
        }
    }

    fn index_text(&self) {
        let mut text = self.cfg.clone();
        text.interpreter.embedding = None;
        let report = &index_all(&text, None, false).unwrap()[0];
        assert_ne!(report.status, "failed", "{report:?}");
    }

    fn run(&self) -> VectorReport {
        let plan = EmbeddingPlan::from_config(&self.cfg).unwrap();
        build(&self.cfg, &self.cfg.sources[0], &plan, false)
    }

    fn checkpoint(&self) {
        // Fail the final rename after generating all rows. Nothing is readable
        // as a vector cache. A subsequent retry has to use the private journal.
        fs::create_dir(&self.active).unwrap();
        let failed = self.run();
        assert_eq!(failed.status, "degraded", "{failed:?}");
        assert!(failed.reason.unwrap().contains("vectors_write_failed"));
        fs::remove_dir(&self.active).unwrap();
        let stage = fs::read(&self.stage).unwrap();
        for needle in ["Synthetic private input", SESSION, "synthetic-codex"] {
            assert!(!stage.windows(needle.len()).any(|w| w == needle.as_bytes()));
        }
        let status: Value = serde_json::from_slice(&fs::read(&self.progress).unwrap()).unwrap();
        assert_eq!(status["processed"], COUNT);
        assert!(!self.active.exists());
    }
}

#[test]
fn torn_and_corrupt_tail_resume_only_intact_inputs_and_publish_identical_bytes() {
    let fixture = Fixture::new();
    fixture.checkpoint();
    let mut bytes = fs::read(&fixture.stage).unwrap();
    bytes.pop();
    fs::write(&fixture.stage, &bytes).unwrap();
    let retry = fixture.run();
    assert_eq!(retry.reused, 128, "{retry:?}");
    assert_eq!(retry.embedded, COUNT - 128);
    let output = fs::read(&fixture.active).unwrap();
    assert!(!fixture.stage.exists() && !fixture.progress.exists());
    fs::remove_file(&fixture.active).unwrap();
    bytes[40] ^= 1;
    fs::write(&fixture.stage, bytes).unwrap();
    let clean = fixture.run();
    assert_eq!(clean.embedded, COUNT);
    assert_eq!(fs::read(&fixture.active).unwrap(), output);
    fixture.append(COUNT..COUNT + 1);
    fixture.index_text();
    let added = fixture.run();
    assert_eq!((added.reused, added.embedded), (COUNT, 1), "{added:?}");
}

#[test]
fn current_metadata_and_model_gate_resumption() {
    let mut fixture = Fixture::new();
    fixture.checkpoint();
    let journal = fs::read(&fixture.stage).unwrap();
    fixture.cfg.sources[0].enabled = false;
    assert_eq!(fixture.run().status, "skipped");
    assert_eq!(fs::read(&fixture.stage).unwrap(), journal);
    assert!(!fixture.active.exists());
    fixture.cfg.sources[0].enabled = true;
    let original = fixture.cfg.sources[0].storage.clone();
    fixture.cfg.sources[0].storage =
        Some(fixture._env.root("empty").to_string_lossy().into_owned());
    let refused = fixture.run();
    assert_eq!(refused.status, "degraded");
    assert!(!fixture.active.exists());
    fixture.cfg.sources[0].storage = original;
    // Narrow the configured source to the one date containing the synthetic
    // records. The rows still match byte for byte but the authorization changed.
    fixture.cfg.sources[0].storage =
        Some(fixture.log.parent().unwrap().to_string_lossy().into_owned());
    fixture.index_text();
    assert_eq!(fixture.run().embedded, COUNT);
    fs::remove_file(&fixture.active).unwrap();
    fs::write(&fixture.stage, &journal).unwrap();
    fixture.cfg.sources[0].storage = None;
    fixture.index_text();
    fixture.cfg.interpreter.embedding.as_mut().unwrap().model_id = "fake-hash-v2".into();
    assert_eq!(fixture.run().embedded, COUNT);
    fs::remove_file(&fixture.active).unwrap();
    fs::write(&fixture.stage, &journal).unwrap();
    fixture.cfg.interpreter.embedding.as_mut().unwrap().model_id = "fake-hash-v1".into();
    fixture.cfg.domain = "other".into();
    assert_eq!(fixture.run().embedded, COUNT);
    fixture.cfg.domain = "default".into();
    fs::remove_file(&fixture.active).unwrap();
    fs::write(&fixture.stage, journal).unwrap();
    fixture.cfg.redact = !fixture.cfg.redact;
    fixture.index_text();
    assert_eq!(fixture.run().embedded, COUNT);
}

#[test]
fn resumption_keeps_a_verified_prefix_when_inputs_are_added() {
    let fixture = Fixture::new();
    fixture.checkpoint();
    fixture.append(COUNT..COUNT + 3);
    fixture.index_text();
    let retried = fixture.run();
    assert_eq!(
        (retried.reused, retried.embedded),
        (COUNT, 3),
        "{retried:?}"
    );
}

#[test]
fn linked_checkpoint_is_refused_without_writing_or_discarding_the_sibling() {
    let fixture = Fixture::new();
    let target = fixture._env.path().join("untouched");
    fs::write(&target, b"synthetic sentinel").unwrap();
    fs::hard_link(&target, &fixture.stage).unwrap();
    let report = fixture.run();
    assert_eq!(report.status, "degraded", "{report:?}");
    assert!(report
        .reason
        .unwrap()
        .contains("vectors_checkpoint_refused"));
    assert!(!fixture.active.exists());
    assert_eq!(fs::read(&target).unwrap(), b"synthetic sentinel");
    assert!(fixture.stage.is_file());
}

#[test]
fn offline_model_leaves_the_previous_publication_intact_until_retry() {
    let mut fixture = Fixture::new();
    assert_eq!(fixture.run().embedded, COUNT);
    let before = fs::read(&fixture.active).unwrap();
    fixture.append(COUNT..COUNT + 2);
    fixture.index_text();
    let original = fixture.cfg.interpreter.embedding.clone();
    let (failed, _) = simulated(&mut fixture, |_| 503);
    fixture.cfg.interpreter.embedding = original;
    assert_eq!(failed.status, "degraded", "{failed:?}");
    assert_eq!(failed.reason.as_deref(), Some("embedding_failed"));
    assert_eq!(fs::read(&fixture.active).unwrap(), before);
    let progress: Value = serde_json::from_slice(&fs::read(&fixture.progress).unwrap()).unwrap();
    assert_eq!(progress["phase"], "degraded");
    assert_eq!(progress["processed"], 0);
    let next = fixture.run();
    assert_eq!((next.reused, next.embedded), (COUNT, 2), "{next:?}");
    assert!(!fixture.stage.exists() && !fixture.progress.exists());
}

#[test]
fn a_linked_directory_never_receives_a_checkpoint() {
    let fixture = Fixture::new();
    let target = fixture._env.root("outside");
    let parent = fixture.stage.parent().unwrap();
    let private = fixture._env.path().join("saved");
    fs::rename(parent, &private).unwrap();
    #[cfg(windows)]
    {
        let result = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(parent)
            .arg(&target)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, parent).unwrap();
    assert_eq!(fixture.run().status, "degraded");
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn live_codex_append_keeps_the_verified_vectors_but_not_an_edited_prefix() {
    for edit in [false, true] {
        let mut fixture = Fixture::new();
        let log = fixture.log.clone();
        let mut once = false;
        let (report, _) = simulated(&mut fixture, |_| {
            if !once {
                once = true;
                if edit {
                    let body = fs::read_to_string(&log).unwrap();
                    fs::write(&log, body.replace("input #61", "input #71")).unwrap();
                }
                let mut out = fs::OpenOptions::new().append(true).open(&log).unwrap();
                writeln!(out,"{}",json!({"timestamp":"2026-03-06T21:51:00Z","type":"response_item",
                    "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next decision"}]}})).unwrap();
            }
            200
        });
        assert!(once);
        assert_eq!(fixture.active.is_file(), !edit, "{report:?}");
        if edit {
            assert_eq!(report.reason.as_deref(), Some("current_source_unavailable"));
        } else {
            assert_eq!(report.units, COUNT);
            fixture.index_text();
            let (next, _) = simulated(&mut fixture, |_| 200);
            assert_eq!(next.units, COUNT + 1, "{next:?}");
        }
    }
}

#[test]
fn moving_wal_is_not_a_vector_revision_unless_an_input_changed() {
    for edit in [false, true] {
        let mut fixture = Fixture::new();
        let root = fixture._env.root("opencode");
        let db = rusqlite::Connection::open(root.join("opencode.db")).unwrap();
        db.execute_batch(support::V2_SCHEMA).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
          INSERT INTO session_v2 VALUES ('s','Head','D:/test',1,42,NULL);
          INSERT INTO session_message VALUES ('m','s',1,'user',42,json_object('text','first'));",
        )
        .unwrap();
        let conf=fixture._env.write_json("alternate.json",&json!({
          "version":2,"source_order":["oc"],"domain":"default",
          "sources":[fixture._env.opencode_source("oc",&root)],
          "interpreter":{"kb":{"command":"C:/unused/python.exe"},"embedding":{"model_id":"fake-hash-v1","dimension":32,"normalization":"l2","backend":"fake"}},
          "telemetry":{"enabled":false},"cache_root":fixture._env.root("oc-cache"),
        }));
        fixture.cfg = load_config(&conf).unwrap();
        fixture.index_text();
        let mut once = false;
        let (report, _) = simulated(&mut fixture, move |_| {
            if !once {
                once = true;
                db.execute_batch("INSERT INTO session_message VALUES ('m2','s',2,'user',43,json_object('text','second'));").unwrap();
                if edit {
                    db.execute_batch("DELETE FROM session_message WHERE id='m';")
                        .unwrap();
                }
            }
            200
        });
        if edit {
            assert_eq!(
                report.reason.as_deref(),
                Some("current_source_unavailable"),
                "{report:?}"
            );
        } else {
            assert_eq!(report.status, "built", "{report:?}");
            assert_eq!(report.units, 1);
        }
    }
}
