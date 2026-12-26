//! Stage 3B: offline regression suite for `agent-memory audit-tcf` (§3.2).
//!
//! Covers all 15 deterministic fixture classes using fresh temporary directories
//! only: no real home directory, learning root, archive, or workspace is touched.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{json, Value};

use agent_memory::archive::hex_sha256;
use agent_memory::learning::LearningStore;
use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::fulltext::index_path;
use agent_memory::recall::search::{memory_search, SearchRequest};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_agent-memory"))
}

fn run_cli(args: &[&str]) -> Output {
    cli().args(args).output().expect("run agent-memory")
}

fn run_audit_tcf(args: &[&str]) -> Output {
    cli()
        .arg("audit-tcf")
        .args(args)
        .output()
        .expect("run audit-tcf")
}

fn parse_stdout_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}); status={:?}; stdout={}; stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn assert_exit2_code(out: &Output, expected_code: &str, ctx: &str) -> Value {
    assert_eq!(
        out.status.code(),
        Some(2),
        "{ctx}: expected exit 2, got {:?}; stdout={}; stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "{ctx}: stdout must be empty on exit 2, got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr_str = String::from_utf8(out.stderr.clone()).expect("stderr UTF-8");
    let lines: Vec<&str> = stderr_str.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "{ctx}: stderr must be a single JSON line, got {stderr_str:?}"
    );
    let value: Value = serde_json::from_str(lines[0]).unwrap_or_else(|error| {
        panic!("{ctx}: stderr is not valid JSON ({error}): {stderr_str:?}")
    });
    assert_eq!(value["ok"], json!(false), "{ctx}: {value}");
    assert_eq!(value["command"], json!("audit-tcf"), "{ctx}: {value}");
    assert_eq!(value["code"], json!(expected_code), "{ctx}: {value}");
    assert!(
        !value["error"].as_str().unwrap_or_default().is_empty(),
        "{ctx}: error message must be non-empty"
    );
    value
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write file");
}

fn write_text(path: &Path, text: &str) {
    write_bytes(path, text.as_bytes());
}

fn make_tcf(
    task_id: &str,
    actor_id: &str,
    role: &str,
    facts: &[&str],
    ledger: Option<&str>,
) -> String {
    let mut out = format!(
        "---\n\
         tcf_version: 1\n\
         task_id: {task_id}\n\
         actor_id: {actor_id}\n\
         role: {role}\n\
         updated_at: 2026-12-04T20:50:00+08:00\n\
         ---\n\n\
         ## Verified Facts\n\n"
    );
    for fact in facts {
        out.push_str(fact);
        out.push('\n');
    }
    if let Some(ledger_body) = ledger {
        out.push_str("\n## Working Ledger\n\n");
        out.push_str(ledger_body);
        if !ledger_body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn recompute_and_assert_totals(report: &Value) {
    let files = report["files"].as_array().expect("files array");
    assert_eq!(report["files_checked"], json!(files.len()));

    let mut facts_checked = 0usize;
    let mut facts_passed = 0usize;
    let mut facts_failed = 0usize;
    let mut unreferenced_facts = 0usize;
    let mut zero_extracted_facts = 0usize;
    let mut rejected_exact_facts = 0usize;
    let mut refs_checked = 0usize;
    let mut refs_failed = 0usize;
    let mut items_checked = 0usize;
    let mut items_ungrounded = 0usize;

    for file in files {
        for fact in file["facts"].as_array().expect("facts array") {
            facts_checked += 1;
            match fact["status"].as_str().expect("status") {
                "passed" => facts_passed += 1,
                "failed" => facts_failed += 1,
                other => panic!("unexpected fact status {other:?}"),
            }
            let refs = fact["refs"].as_array().expect("refs array");
            if refs.is_empty() {
                unreferenced_facts += 1;
            }
            refs_checked += refs.len();
            refs_failed += refs
                .iter()
                .filter(|r| r["status"] == json!("error"))
                .count();

            let f_items = fact["items_checked"].as_u64().expect("items_checked") as usize;
            if f_items == 0 {
                zero_extracted_facts += 1;
            }
            items_checked += f_items;
            items_ungrounded += fact["ungrounded_items"]
                .as_array()
                .expect("ungrounded_items")
                .len();
            if !fact["rejected_matches"]
                .as_array()
                .expect("rejected_matches")
                .is_empty()
            {
                rejected_exact_facts += 1;
            }
        }
    }

    assert_eq!(report["facts_checked"], json!(facts_checked));
    assert_eq!(report["facts_passed"], json!(facts_passed));
    assert_eq!(report["facts_failed"], json!(facts_failed));
    assert_eq!(report["unreferenced_facts"], json!(unreferenced_facts));
    assert_eq!(report["zero_extracted_facts"], json!(zero_extracted_facts));
    assert_eq!(report["rejected_exact_facts"], json!(rejected_exact_facts));
    assert_eq!(report["refs_checked"], json!(refs_checked));
    assert_eq!(report["refs_failed"], json!(refs_failed));
    assert_eq!(report["items_checked"], json!(items_checked));
    assert_eq!(report["items_ungrounded"], json!(items_ungrounded));
    assert_eq!(report["ok"], json!(facts_failed == 0));
}

fn knowledge_candidate_json(claim: &str, checkpoint: &str) -> Value {
    let candidate_id = agent_memory::learning::model::candidate_id_for(claim, "rule", "AGENTS.md");
    json!({
        "schema_version": 1,
        "candidate_id": candidate_id,
        "revision": 1,
        "status": "candidate",
        "claim": claim,
        "target_kind": "rule",
        "proposed_target": "AGENTS.md",
        "applicability": ["always"],
        "counterexamples": [],
        "unknowns": [],
        "evidence": [{
            "ref": format!("archive-record:{}", "a".repeat(64)),
            "span_sha256": "b".repeat(64),
            "archive_generation": "gen-1",
            "observed_at": "2026-12-04T00:00:00Z",
            "actor": "opencode:test",
            "session_kind": "interactive",
            "origin_class": "owner",
            "evidence_kind": "user_statement",
            "recall_taint": false
        }],
        "contradicting_evidence": [],
        "dedup": {
            "query": "",
            "matches": [],
            "disposition": "pending",
            "checked_at": null
        },
        "reuse": [],
        "validation": [],
        "promotion": {
            "approval": null,
            "apply": null,
            "verification": null
        },
        "ingestions": [],
        "source_checkpoint": checkpoint,
        "extractor": "test-extractor",
        "created_at": "2026-12-04T00:00:00Z",
        "updated_at": "2026-12-04T00:00:00Z"
    })
}

fn init_learning_root(dir: &Path) -> PathBuf {
    let root = dir.join("learning");
    drop(LearningStore::init(&root).expect("init learning store"));
    root
}

// ===========================================================================
// Fixture 1: CLI strictness & protected workspace rules (exit 2)
// ===========================================================================

#[test]
fn f01_cli_strictness_and_workspace_isolation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    let tcf = tcf_root.join("cand_01/main.tcf.md");
    write_text(&ws.join("a.md"), "v0.2.5\n");
    write_text(
        &tcf,
        &make_tcf(
            "cand_01",
            "opencode-ses_1",
            "orchestrator",
            &["- 版本 v0.2.5 [ref: file:a.md]"],
            None,
        ),
    );
    let tcf_s = tcf.to_string_lossy().into_owned();
    let root_s = tcf_root.to_string_lossy().into_owned();
    let ws_s = ws.to_string_lossy().into_owned();

    // Typo flag
    let out = run_audit_tcf(&["--tcff", &tcf_s, "--tcf-root", &root_s]);
    assert_exit2_code(&out, "INVALID_USAGE", "typo flag --tcff");

    // Forbidden flags (--out, --limit, --sample)
    for forbidden in ["--out", "--limit", "--sample"] {
        let out = run_audit_tcf(&["--tcf", &tcf_s, "--tcf-root", &root_s, forbidden, "1"]);
        assert_exit2_code(&out, "INVALID_USAGE", forbidden);
    }

    // Duplicate single-value flags
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--tcf-root",
        &root_s,
    ]);
    assert_exit2_code(&out, "INVALID_USAGE", "duplicate --tcf-root");

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
        "--workspace",
        &ws_s,
    ]);
    assert_exit2_code(&out, "INVALID_USAGE", "duplicate --workspace");

    // Missing --tcf-root
    let out = run_audit_tcf(&["--tcf", &tcf_s]);
    assert_exit2_code(&out, "INVALID_USAGE", "missing --tcf-root");

    // Missing --tcf
    let out = run_audit_tcf(&["--tcf-root", &root_s]);
    assert_exit2_code(&out, "INVALID_USAGE", "missing --tcf");

    // Missing value at end
    let out = run_audit_tcf(&["--tcf", &tcf_s, "--tcf-root"]);
    assert_exit2_code(&out, "INVALID_USAGE", "missing --tcf-root value");

    // Missing value followed immediately by another option-like token (must not swallow flag)
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--learning-root",
        "--out",
    ]);
    assert_exit2_code(&out, "INVALID_USAGE", "--learning-root --out");

    let out = run_audit_tcf(&["--tcf", "--tcf-root", &root_s]);
    assert_exit2_code(&out, "INVALID_USAGE", "--tcf --tcf-root");

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        "--json",
    ]);
    assert_exit2_code(&out, "INVALID_USAGE", "--workspace --json");

    // Non-UTF-8 OS argument must exit 2 with structured stderr JSON (never panic)
    #[cfg(windows)]
    let bad_os_arg = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xD800])
    };
    #[cfg(unix)]
    let bad_os_arg = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xFF, 0xFE])
    };
    let out = cli()
        .arg("audit-tcf")
        .arg("--tcf-root")
        .arg(&bad_os_arg)
        .output()
        .expect("run audit-tcf with non-utf8 arg");
    assert_exit2_code(&out, "INVALID_USAGE", "non-utf8 CLI argument");

    // > 64 --tcf inputs
    let mut too_many = vec!["--tcf-root".to_string(), root_s.clone()];
    for _ in 0..65 {
        too_many.push("--tcf".to_string());
        too_many.push(tcf_s.clone());
    }
    let refs: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let out = run_audit_tcf(&refs);
    assert_exit2_code(&out, "INVALID_USAGE", ">64 --tcf");

    // --workspace equals --tcf-root
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        &root_s,
    ]);
    assert_exit2_code(&out, "WORKSPACE_INSIDE_TCF_ROOT", "workspace == tcf_root");

    // --workspace inside --tcf-root
    let inside_tcf = tcf_root.join("cand_01");
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        &inside_tcf.to_string_lossy(),
    ]);
    assert_exit2_code(
        &out,
        "WORKSPACE_INSIDE_TCF_ROOT",
        "workspace inside tcf_root",
    );

    // --workspace set to ANOTHER `.am-context` directory or its descendant
    let other_am = ws.join("subproject/.am-context");
    let other_am_child = other_am.join("task-b");
    fs::create_dir_all(&other_am_child).expect("mkdir subproject/.am-context/task-b");

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        &other_am.to_string_lossy(),
    ]);
    assert_exit2_code(
        &out,
        "WORKSPACE_INSIDE_TCF_ROOT",
        "workspace == subproject/.am-context",
    );

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_s,
        "--tcf-root",
        &root_s,
        "--workspace",
        &other_am_child.to_string_lossy(),
    ]);
    assert_exit2_code(
        &out,
        "WORKSPACE_INSIDE_TCF_ROOT",
        "workspace == subproject/.am-context/task-b",
    );
}

// ===========================================================================
// Fixture 2: Input layout & frontmatter path-identity consistency (exit 2 / 0)
// ===========================================================================

#[test]
fn f02_layout_and_identity_consistency() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(&ws.join("src/a.rs"), "const V: &str = \"v0.2.6\";\n");

    // Non-conforming relative paths under tcf_root
    let bad_flat = tcf_root.join("main.tcf.md");
    let bad_name = tcf_root.join("cand_02/notes.tcf.md");
    let bad_actor_ext = tcf_root.join("cand_02/actors/worker1.md");
    let content_ok = make_tcf(
        "cand_02",
        "worker1",
        "worker",
        &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
        None,
    );
    write_text(&bad_flat, &content_ok);
    write_text(&bad_name, &content_ok);
    write_text(&bad_actor_ext, &content_ok);

    let root_s = tcf_root.to_string_lossy().into_owned();
    let ws_s = ws.to_string_lossy().into_owned();
    for bad in [&bad_flat, &bad_name, &bad_actor_ext] {
        let out = run_audit_tcf(&[
            "--tcf",
            &bad.to_string_lossy(),
            "--tcf-root",
            &root_s,
            "--workspace",
            &ws_s,
        ]);
        assert_exit2_code(&out, "TCF_INVALID_LAYOUT", &bad.display().to_string());
    }

    // task_id mismatch in main.tcf.md
    let mismatch_task = tcf_root.join("cand_02/main.tcf.md");
    write_text(
        &mismatch_task,
        &make_tcf(
            "cand_other",
            "opencode-ses_2",
            "orchestrator",
            &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &mismatch_task.to_string_lossy(),
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
    ]);
    assert_exit2_code(&out, "TCF_IDENTITY_MISMATCH", "task_id mismatch");

    // actor_id mismatch in actors/<actor_id>.tcf.md
    let mismatch_actor = tcf_root.join("cand_02/actors/worker_expected.tcf.md");
    write_text(
        &mismatch_actor,
        &make_tcf(
            "cand_02",
            "worker_different",
            "worker",
            &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &mismatch_actor.to_string_lossy(),
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
    ]);
    assert_exit2_code(&out, "TCF_IDENTITY_MISMATCH", "actor_id mismatch");

    // Valid actors/<actor_id>.tcf.md passes
    let good_actor = tcf_root.join("cand_02/actors/codex-gpt-r1.tcf.md");
    write_text(
        &good_actor,
        &make_tcf(
            "cand_02",
            "codex-gpt-r1",
            "reviewer",
            &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &good_actor.to_string_lossy(),
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let report = parse_stdout_json(&out);
    assert_eq!(
        report["files"][0]["path"],
        json!("cand_02/actors/codex-gpt-r1.tcf.md")
    );
    assert_eq!(report["files"][0]["role"], json!("reviewer"));
    recompute_and_assert_totals(&report);

    // --tcf-root not named `.am-context` -> TCF_INVALID_LAYOUT (exit 2)
    let wrong_root = ws.join("not_am_context");
    let wrong_tcf = wrong_root.join("cand_02/main.tcf.md");
    write_text(&wrong_tcf, &content_ok);
    let out = run_audit_tcf(&[
        "--tcf",
        &wrong_tcf.to_string_lossy(),
        "--tcf-root",
        &wrong_root.to_string_lossy(),
        "--workspace",
        &ws_s,
    ]);
    assert_exit2_code(&out, "TCF_INVALID_LAYOUT", "--tcf-root not .am-context");

    // --tcf-root itself is a junction/symlink -> TCF_INVALID_LAYOUT (exit 2)
    let link_parent = tmp.path().join("linked_holder");
    fs::create_dir_all(&link_parent).expect("mkdir linked_holder");
    let linked_tcf_root = link_parent.join(".am-context");
    create_dir_link(&linked_tcf_root, &tcf_root);
    let out = run_audit_tcf(&[
        "--tcf",
        &linked_tcf_root
            .join("cand_02/actors/codex-gpt-r1.tcf.md")
            .to_string_lossy(),
        "--tcf-root",
        &linked_tcf_root.to_string_lossy(),
        "--workspace",
        &ws_s,
    ]);
    assert_exit2_code(&out, "TCF_INVALID_LAYOUT", "--tcf-root is symlink/junction");

    // Windows real-handle casing check: on-disk `Cand_Case` vs CLI `cand_case` + frontmatter `cand_case`
    #[cfg(windows)]
    {
        let on_disk = tcf_root.join("Cand_Case/main.tcf.md");
        write_text(
            &on_disk,
            &make_tcf(
                "cand_case",
                "opencode-ses_2",
                "orchestrator",
                &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
                None,
            ),
        );
        let cli_lowercase = tcf_root.join("cand_case/main.tcf.md");
        let out = run_audit_tcf(&[
            "--tcf",
            &cli_lowercase.to_string_lossy(),
            "--tcf-root",
            &root_s,
            "--workspace",
            &ws_s,
        ]);
        assert_exit2_code(
            &out,
            "TCF_IDENTITY_MISMATCH",
            "Windows handle real-disk case mismatch",
        );
    }
}

// ===========================================================================
// Fixture 3: Happy path & full JSON schema / counter consistency (exit 0)
// ===========================================================================

#[test]
fn f03_happy_path_and_schema_consistency() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(
        &ws.join("a.md"),
        "line1\n阈值在 7 ms 与 2026年12月4日 锁定\nline3\n",
    );
    let tcf_content = make_tcf(
        "cand_03",
        "opencode-ses_3",
        "orchestrator",
        &["- 阈值在 7ms 与 2026-12-04 锁定 [ref: file:a.md#L1-L3]"],
        Some("自由记录：此处草稿不拦截。"),
    );
    let expected_sha = hex_sha256(tcf_content.as_bytes());
    let tcf = tcf_root.join("cand_03/main.tcf.md");
    write_text(&tcf, &tcf_content);

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_stdout_json(&out);
    assert_eq!(report["ok"], json!(true));
    assert_eq!(report["command"], json!("audit-tcf"));
    assert_eq!(report["schema_version"], json!(1));
    assert_eq!(report["verifies"], json!("entity_grounding_only"));
    assert_eq!(report["files"][0]["path"], json!("cand_03/main.tcf.md"));
    assert_eq!(report["files"][0]["tcf_sha256"], json!(expected_sha));
    assert_eq!(report["files"][0]["bytes"], json!(tcf_content.len()));
    assert_eq!(report["files"][0]["facts"][0]["line"], json!(11));
    assert_eq!(report["files"][0]["facts"][0]["items_checked"], json!(2));
    assert_eq!(
        report["files"][0]["facts"][0]["refs"][0]["line_start"],
        json!(1)
    );
    assert_eq!(
        report["files"][0]["facts"][0]["refs"][0]["line_end"],
        json!(3)
    );
    assert!(report["cost"].is_object());
    recompute_and_assert_totals(&report);

    // Valid `--workspace` directory spellings (`<dir>/` and `<dir>/.`) MUST be accepted!
    for ws_variant in [
        format!("{}/", ws.to_string_lossy()),
        format!("{}/.", ws.to_string_lossy()),
    ] {
        let out_ws = run_audit_tcf(&[
            "--tcf",
            &tcf.to_string_lossy(),
            "--tcf-root",
            &tcf_root.to_string_lossy(),
            "--workspace",
            &ws_variant,
        ]);
        assert_eq!(
            out_ws.status.code(),
            Some(0),
            "--workspace {ws_variant:?} should succeed; stderr={}",
            String::from_utf8_lossy(&out_ws.stderr)
        );
    }
}

#[test]
fn working_context_template_checks_the_documented_fact_against_its_source() {
    let guide = include_str!("../../assets/skills/agent-memory/references/working-context.md");
    let (template, _) = guide
        .split_once("```markdown\n")
        .and_then(|(_, body)| body.split_once("```"))
        .expect("working-context.md needs a fenced TCF template");
    let content = template
        .replace("<candidate_id>", "cand_demo")
        .replace("<actor_id>", "codex-demo");

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let root = ws.join(".am-context");
    let relative = "cand_demo/main.tcf.md";
    let tcf = root.join(relative);
    let learning = init_learning_root(tmp.path());
    write_text(&tcf, &content);
    let audit = || {
        run_audit_tcf(&[
            "--tcf",
            &tcf.to_string_lossy(),
            "--tcf-root",
            &root.to_string_lossy(),
            "--workspace",
            &ws.to_string_lossy(),
            "--learning-root",
            &learning.to_string_lossy(),
            "--json",
        ])
    };
    let source = ws.join("docs/spec.md");
    write_text(&source, "# 超时设置\n超时阈值为 7ms\n");
    let out = audit();
    let report = parse_stdout_json(&out);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert_eq!(report["command"], "audit-tcf");
    assert_eq!(report["verifies"], "entity_grounding_only");
    assert_eq!(report["files_checked"], 1);
    let files = report["files"].as_array().expect("files");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], relative);
    assert_eq!(files[0]["tcf_sha256"], hex_sha256(content.as_bytes()));
    assert_eq!(report["facts_passed"], 1);
    assert_eq!(report["items_checked"], 1);
    recompute_and_assert_totals(&report);

    // The original entity lies outside the cited lines, and 17ms contains 7ms.
    write_text(&source, "# 超时设置\n超时阈值为 17ms\n旧值 7ms\n");
    let out = audit();
    let report = parse_stdout_json(&out);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(report["items_ungrounded"], 1);
    let missing = &report["files"][0]["facts"][0]["ungrounded_items"][0];
    assert_eq!(missing["text"], "7ms");
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 4: 6-class token boundaries, priority & cross-ref isolation
// ===========================================================================

#[test]
fn f04_six_class_token_boundaries_and_priorities() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");

    write_text(&ws.join("date_bad.txt"), "编码 12026-12-04\n");
    write_text(&ws.join("date_good.txt"), "发布于 2026年12月4日\n");
    write_text(&ws.join("date_mixed.txt"), "混合分隔符 2026-12/4\n");
    write_text(&ws.join("date_overlap.txt"), "重叠起点 2026-12-2026-1-2\n");
    write_text(
        &ws.join("unit_spaced.txt"),
        "延迟 7 ms，占用 16 KiB，共 10，比例 7\n",
    );
    write_text(&ws.join("unit_compact.txt"), "延迟 7ms\n");
    write_text(&ws.join("sign_pos.txt"), "值为 7\n");
    write_text(&ws.join("count_bare.txt"), "const LIMIT: usize = 7;\n");
    write_text(&ws.join("count_x7.txt"), "短前缀 x7\n");
    write_text(&ws.join("count_x7_ms.txt"), "短前缀带单位 x7 ms\n");
    write_text(&ws.join("count_tight.txt"), "共7条记录\n");
    write_text(&ws.join("count_wrong_q.txt"), "共 7 项\n");
    write_text(&ws.join("count_17.txt"), "共 17\n");
    write_text(&ws.join("count_neg.txt"), "差值 -7\n");
    write_text(&ws.join("count_pct.txt"), "占比 7%\n");
    write_text(&ws.join("count_float.txt"), "得分 7.0\n");
    write_text(&ws.join("count_wan.txt"), "人数 7万\n");
    write_text(&ws.join("ver_50.txt"), "版本 v0.2.50\n");
    write_text(&ws.join("ver_arabic.txt"), "阿拉伯数字版本 v١.٢\n");
    write_text(&ws.join("ident_foo.txt"), "函数 foo 与 foo_bar_baz\n");
    write_text(&ws.join("ident_mod.txt"), "见 mod.rs 说明\n");
    write_text(&ws.join("ident_mod_dash.txt"), "见 mod.rs- 说明\n");
    write_text(
        &ws.join("ident_inner_dash.txt"),
        "内部起点 _x-mod.rs 说明\n",
    );
    write_text(
        &ws.join("ident_inner_dot.txt"),
        "内部起点 _x.foo_bar 说明\n",
    );
    write_text(
        &ws.join("ident_after_date.txt"),
        "日期紧接标识 2026/12/4-mod.rs 说明\n",
    );
    write_text(&ws.join("ident_combining.txt"), "见 foo_bar\u{0301} 说明\n");
    write_text(
        &ws.join("ascii_tilde_ok.txt"),
        "版本 v1.2\u{0334}，标识 foo_bar\u{0334}，耗时 7ms\u{0334}\n",
    );
    write_text(&ws.join("split1.txt"), "末尾 1");
    write_text(&ws.join("split2.txt"), "7 开头");

    // Part A: positive matches (must exit 0)
    let tcf_ok = tcf_root.join("cand_04a/main.tcf.md");
    write_text(
        &tcf_ok,
        &make_tcf(
            "cand_04a",
            "opencode-ses_4",
            "orchestrator",
            &[
                "- 日期 2026-12-04 [ref: file:date_good.txt]",
                "- 混合日期 2026-12-04 [ref: file:date_mixed.txt]",
                "- 重叠日期 2026-01-02 [ref: file:date_overlap.txt]",
                "- 紧凑单位 7ms [ref: file:unit_spaced.txt]",
                "- 空格单位 7 ms [ref: file:unit_compact.txt]",
                "- 命中裸常量 7 条 [ref: file:count_bare.txt]",
                "- 命中前缀裸数 7 条 [ref: file:count_x7.txt]",
                "- 命中紧凑量词 7 条 [ref: file:count_tight.txt]",
                "- 路径 src/grounding/mod.rs [ref: file:ident_mod.txt]",
                "- 内部起点命中 mod.rs [ref: file:ident_inner_dash.txt]",
                "- 内部点号命中 foo_bar [ref: file:ident_inner_dot.txt]",
                "- 日期后标识 2026-12-04 与 mod.rs [ref: file:ident_after_date.txt]",
                "- 阿拉伯数字版本 v١.٢ [ref: file:ver_arabic.txt]",
                "- 组合标边界 v1.2\u{0334} foo_bar\u{0334} 7ms\u{0334} [ref: file:ascii_tilde_ok.txt]",
            ],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_ok.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Part B: boundary rejections (every single fact must fail with items_ungrounded)
    let tcf_bad = tcf_root.join("cand_04b/main.tcf.md");
    write_text(
        &tcf_bad,
        &make_tcf(
            "cand_04b",
            "opencode-ses_4",
            "orchestrator",
            &[
                "- 日期 2026-12-04 [ref: file:date_bad.txt]",
                "- 大小 16 MiB [ref: file:unit_spaced.txt]",
                "- 数量 10万 [ref: file:unit_spaced.txt]",
                "- 比例 7% [ref: file:unit_spaced.txt]",
                "- 负数 -7 [ref: file:sign_pos.txt]",
                "- 计数 7 条 [ref: file:count_wrong_q.txt]",
                "- 计数 7 条 [ref: file:count_17.txt]",
                "- 计数 7 条 [ref: file:count_neg.txt]",
                "- 计数 7 条 [ref: file:count_pct.txt]",
                "- 计数 7 条 [ref: file:count_float.txt]",
                "- 计数 7 条 [ref: file:count_wan.txt]",
                "- 版本 v0.2.5 [ref: file:ver_50.txt]",
                "- 标识 foo_bar [ref: file:ident_foo.txt]",
                "- 跨文件拼接 17 [ref: file:split1.txt] [ref: file:split2.txt]",
                "- 尾连字符 mod.rs [ref: file:ident_mod_dash.txt]",
                "- 组合重音 foo_bar [ref: file:ident_combining.txt]",
                "- 连字展开 \u{FB01}12 [ref: file:ident_foo.txt]",
                "- 计数 7 条 [ref: file:count_x7_ms.txt]",
            ],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_bad.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(report["facts_checked"], json!(18));
    assert_eq!(report["facts_failed"], json!(18));
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    // Positive assertion: `7 条` is extracted as kind = "count" (indices 5..=10 and 17)
    for (idx, fact) in facts.iter().enumerate().take(11).skip(5) {
        let ungrounded = fact["ungrounded_items"].as_array().expect("ungrounded");
        assert_eq!(ungrounded.len(), 1, "fact[{idx}]: {fact}");
        assert_eq!(ungrounded[0]["kind"], json!("count"), "fact[{idx}]");
        assert_eq!(ungrounded[0]["text"], json!("7 条"), "fact[{idx}]");
    }
    assert_eq!(
        facts[17]["ungrounded_items"][0]["kind"],
        json!("count"),
        "7 条 vs x7 ms must fail as ungrounded count"
    );
    // Ligature expansion ungrounded text must never be empty
    let lig_text = facts[16]["ungrounded_items"][0]["text"]
        .as_str()
        .expect("ligature text");
    assert!(
        !lig_text.is_empty(),
        "ligature ungrounded text must not be empty"
    );
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 5: Zero-extraction interception (exit 1)
// ===========================================================================

#[test]
fn f05_zero_extracted_items_fails_fact() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(&ws.join("a.md"), "该方案整体更清晰\n");
    let tcf = tcf_root.join("cand_05/main.tcf.md");
    write_text(
        &tcf,
        &make_tcf(
            "cand_05",
            "opencode-ses_5",
            "orchestrator",
            &["- 该方案整体更清晰 [ref: file:a.md#L1]"],
            None,
        ),
    );

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(report["zero_extracted_facts"], json!(1));
    assert_eq!(report["facts_failed"], json!(1));
    assert_eq!(
        report["files"][0]["facts"][0]["failure_reasons"],
        json!(["zero_extracted_items"])
    );
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 6: Grammar, trailing spaces, bad payloads & fenced headings
// ===========================================================================

#[test]
fn f06_grammar_trailing_spaces_bad_payloads_and_fences() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(&ws.join("a.md"), "v0.2.5\n");
    let root_s = tcf_root.to_string_lossy().into_owned();
    let ws_s = ws.to_string_lossy().into_owned();

    let good_base = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]"],
        None,
    );

    // Exit-2 structural errors
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(good_base.as_bytes());
    let crlf = good_base.replace('\n', "\r\n").into_bytes();
    let tab_in_facts = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本\tv0.2.5 [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let zwsp = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本\u{200B}v0.2.5 [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let colon_actor = make_tcf(
        "cand_06",
        "opencode:ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let trailing_space = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md] "],
        None,
    )
    .into_bytes();
    let text_after_ref = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md] extra"],
        None,
    )
    .into_bytes();
    let unclosed_ref = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md"],
        None,
    )
    .into_bytes();
    let empty_claim = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let double_space = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5  [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let nine_refs = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md] [ref: file:a.md]"],
        None,
    )
    .into_bytes();
    let dup_in_facts = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]", "## Verified Facts"],
        None,
    )
    .into_bytes();
    let dup_section = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]"],
        Some("普通段落\n\n## Verified Facts\n- 重复\n"),
    )
    .into_bytes();
    let unclosed_fence = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]"],
        Some("```markdown\n## Verified Facts\n未闭合"),
    )
    .into_bytes();

    let cases: [(&str, &[u8], &str); 14] = [
        ("bom", &bom, "TCF_INVALID_STRUCTURE"),
        ("crlf", &crlf, "TCF_INVALID_STRUCTURE"),
        ("tab_in_facts", &tab_in_facts, "TCF_INVALID_STRUCTURE"),
        ("zwsp", &zwsp, "TCF_INVALID_STRUCTURE"),
        ("colon_actor", &colon_actor, "TCF_INVALID_STRUCTURE"),
        ("trailing_space", &trailing_space, "TCF_INVALID_STRUCTURE"),
        ("text_after_ref", &text_after_ref, "TCF_INVALID_STRUCTURE"),
        ("unclosed_ref", &unclosed_ref, "TCF_INVALID_STRUCTURE"),
        ("empty_claim", &empty_claim, "TCF_INVALID_STRUCTURE"),
        ("double_space", &double_space, "TCF_INVALID_STRUCTURE"),
        ("nine_refs", &nine_refs, "TCF_INVALID_STRUCTURE"),
        ("dup_in_facts", &dup_in_facts, "TCF_INVALID_STRUCTURE"),
        ("dup_section", &dup_section, "TCF_DUPLICATE_SECTION"),
        ("unclosed_fence", &unclosed_fence, "TCF_UNCLOSED_FENCE"),
    ];
    let tcf = tcf_root.join("cand_06/main.tcf.md");
    for (name, bytes, expected) in cases {
        write_bytes(&tcf, bytes);
        let out = run_audit_tcf(&[
            "--tcf",
            &tcf.to_string_lossy(),
            "--tcf-root",
            &root_s,
            "--workspace",
            &ws_s,
        ]);
        assert_exit2_code(&out, expected, name);
    }

    // Exit-1 bad payloads + unreferenced fact
    let sha64 = "a".repeat(64);
    let archive_ref_line = format!("- 版本 v0.2.5 [ref: archive-record:{sha64}]");
    let bad_payload_tcf = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &[
            "- 版本 v0.2.5 [ref:] [ref: ] [ref:  file:a.md]",
            &archive_ref_line,
            "- 版本 v0.2.5 [ref: http://example.com/a]",
            "- 版本 v0.2.5",
        ],
        None,
    );
    write_text(&tcf, &bad_payload_tcf);
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(report["refs_checked"], json!(5));
    assert_eq!(report["refs_failed"], json!(5));
    assert_eq!(report["unreferenced_facts"], json!(1));
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(facts[0]["refs"][0]["raw"], json!(""));
    assert_eq!(facts[0]["refs"][0]["kind"], json!("unknown"));
    assert_eq!(
        facts[0]["refs"][0]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(facts[0]["refs"][1]["raw"], json!(""));
    assert_eq!(facts[0]["refs"][1]["kind"], json!("unknown"));
    assert_eq!(
        facts[0]["refs"][1]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(facts[0]["refs"][2]["raw"], json!(" file:a.md"));
    assert_eq!(facts[0]["refs"][2]["kind"], json!("unknown"));
    assert_eq!(
        facts[0]["refs"][2]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(facts[1]["refs"][0]["kind"], json!("unknown"));
    assert_eq!(
        facts[1]["refs"][0]["error_code"],
        json!("unsupported_ref_kind")
    );
    assert_eq!(facts[2]["refs"][0]["kind"], json!("unknown"));
    assert_eq!(
        facts[2]["refs"][0]["error_code"],
        json!("unsupported_ref_kind")
    );
    assert_eq!(facts[3]["failure_reasons"][0], json!("unreferenced_fact"));
    recompute_and_assert_totals(&report);

    // Closed fence containing `## Verified Facts` AND trailing-space `## Verified Facts `
    // inside `## Working Ledger` both pass (exit 0).
    let fenced_ok = make_tcf(
        "cand_06",
        "opencode-ses_6",
        "orchestrator",
        &["- 版本 v0.2.5 [ref: file:a.md]"],
        Some(
            "示例模板：\n```markdown\n## Verified Facts\n## Working Ledger\n```\n\
             ## Verified Facts \n结束",
        ),
    );
    write_text(&tcf, &fenced_ok);
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &root_s,
        "--workspace",
        &ws_s,
    ]);
    assert_eq!(out.status.code(), Some(0));
}

// ===========================================================================
// Fixture 7: Handle-bound path escape, nested `.am-context` & multi-hardlinks
// ===========================================================================

fn create_dir_link(link_path: &Path, target_dir: &Path) {
    #[cfg(windows)]
    {
        // Directory junctions work on Windows NTFS without admin privileges.
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .expect("mklink /J");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target_dir, link_path).expect("unix dir symlink");
    }
}

#[test]
fn f07_handle_escape_nested_am_context_and_hardlinks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outside = tmp.path().join("outside");
    write_text(&outside.join("secret.md"), "v0.2.5\n");

    let ws = tmp.path().join("repo");
    // Primary `--tcf-root` is a valid `.am-context` directory under `ws`.
    let tcf_root = ws.join(".am-context");
    let main_tcf = tcf_root.join("cand_07/main.tcf.md");
    let worker_tcf = tcf_root.join("cand_07/actors/worker1.tcf.md");
    write_text(
        &worker_tcf,
        &make_tcf("cand_07", "worker1", "worker", &[], None),
    );

    // Nested subproject `.am-context`
    let nested_tcf = ws.join("subproject/.am-context/cand_nested/main.tcf.md");
    write_text(&nested_tcf, "v0.2.5\n");

    // Normal file + extra hardlink (nlink == 2)
    let normal_file = ws.join("src/normal.rs");
    write_text(&normal_file, "v0.2.5\n");
    fs::hard_link(&normal_file, ws.join("src/normal_hardlink.rs")).expect("hard_link normal");

    // Hardlink inside workspace pointing to unlisted sibling TCF `actors/worker1.tcf.md`
    let hardlink_worker = ws.join("src/worker_alias.md");
    fs::hard_link(&worker_tcf, &hardlink_worker).expect("hard_link worker");

    // Directory junction / symlink escaping `--workspace` AND one pointing to nested `.am-context`
    let escape_link_dir = ws.join("escape_dir");
    let nested_link_dir = ws.join("alias_to_nested");
    fs::create_dir_all(&ws).expect("mkdir ws");
    create_dir_link(&escape_link_dir, &outside);
    create_dir_link(&nested_link_dir, &ws.join("subproject").join(".am-context"));

    write_text(
        &main_tcf,
        &make_tcf("cand_07", "opencode-ses_7", "orchestrator", &[], None),
    );
    // Hardlink pointing directly to input `--tcf` (`main.tcf.md`)
    let hardlink_main = ws.join("src/main_alias.md");
    fs::hard_link(&main_tcf, &hardlink_main).expect("hard_link main");
    write_text(
        &main_tcf,
        &make_tcf(
            "cand_07",
            "opencode-ses_7",
            "orchestrator",
            &[
                "- 逃逸 v0.2.5 [ref: file:escape_dir/secret.md]",
                "- 链接绕行嵌套 v0.2.5 [ref: file:alias_to_nested/cand_nested/main.tcf.md]",
                "- 嵌套自证 v0.2.5 [ref: file:subproject/.am-context/cand_nested/main.tcf.md]",
                "- 顶层自证 v0.2.5 [ref: file:.am-context/cand_07/main.tcf.md]",
                "- 硬链切片 v0.2.5 [ref: file:src/worker_alias.md]",
                "- 硬链源码 v0.2.5 [ref: file:src/normal.rs]",
                "- 硬链主档 v0.2.5 [ref: file:src/main_alias.md]",
            ],
            None,
        ),
    );

    let out = run_audit_tcf(&[
        "--tcf",
        &main_tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(facts[0]["refs"][0]["error_code"], json!("path_escape"));
    assert_eq!(facts[1]["refs"][0]["error_code"], json!("path_escape"));
    assert_eq!(
        facts[2]["refs"][0]["error_code"],
        json!("ref_self_attestation")
    );
    assert_eq!(
        facts[3]["refs"][0]["error_code"],
        json!("ref_self_attestation")
    );
    assert_eq!(
        facts[4]["refs"][0]["error_code"],
        json!("ref_multi_hardlink_rejected")
    );
    assert_eq!(
        facts[5]["refs"][0]["error_code"],
        json!("ref_multi_hardlink_rejected")
    );
    assert_eq!(
        facts[6]["refs"][0]["error_code"],
        json!("ref_self_attestation")
    );
    recompute_and_assert_totals(&report);

    // Handle-level check when `--tcf-root` is outside `ws` (external `.am-context`)
    // while `ws/.am-context` ALSO exists: `ws/.am-context` is protected too!
    let ext_tcf_root = tmp.path().join("ext_holder/.am-context");
    let ext_tcf = ext_tcf_root.join("cand_ext/main.tcf.md");
    write_text(
        &ext_tcf,
        &make_tcf(
            "cand_ext",
            "opencode-ses_ext",
            "orchestrator",
            &[
                "- 引用仓库保护区 v0.2.5 [ref: file:.am-context/cand_07/actors/worker1.tcf.md]",
                "- 嵌套子项目保护区 v0.2.5 [ref: file:subproject/.am-context/cand_nested/main.tcf.md]",
            ],
            None,
        ),
    );
    let out_ext = run_audit_tcf(&[
        "--tcf",
        &ext_tcf.to_string_lossy(),
        "--tcf-root",
        &ext_tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out_ext.status.code(), Some(1));
    let report_ext = parse_stdout_json(&out_ext);
    let ext_facts = report_ext["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(
        ext_facts[0]["refs"][0]["error_code"],
        json!("ref_self_attestation")
    );
    assert_eq!(
        ext_facts[1]["refs"][0]["error_code"],
        json!("ref_self_attestation")
    );

    // Non-literal `.am-context` handle-level protection:
    // `<ws_alias>/.am-context` is a directory link/junction pointing to `<ws_alias>/real_ctx`.
    // Referencing `file:real_ctx/cand_alias/main.tcf.md` (NO literal `.am-context` segment!)
    // MUST still be blocked as `ref_self_attestation` via handle final path + `protected_roots`.
    let ws_alias = tmp.path().join("repo_alias");
    let real_ctx = ws_alias.join("real_ctx");
    write_text(&real_ctx.join("cand_alias/main.tcf.md"), "v0.2.5\n");
    create_dir_link(&ws_alias.join(".am-context"), &real_ctx);
    let ext_tcf_root2 = tmp.path().join("ext_holder2/.am-context");
    let ext_tcf2 = ext_tcf_root2.join("cand_alias_chk/main.tcf.md");
    write_text(
        &ext_tcf2,
        &make_tcf(
            "cand_alias_chk",
            "opencode-ses_alias",
            "orchestrator",
            &["- 非字面路径绕行保护区 v0.2.5 [ref: file:real_ctx/cand_alias/main.tcf.md]"],
            None,
        ),
    );
    let out_alias = run_audit_tcf(&[
        "--tcf",
        &ext_tcf2.to_string_lossy(),
        "--tcf-root",
        &ext_tcf_root2.to_string_lossy(),
        "--workspace",
        &ws_alias.to_string_lossy(),
    ]);
    assert_eq!(out_alias.status.code(), Some(1));
    let report_alias = parse_stdout_json(&out_alias);
    assert_eq!(
        report_alias["files"][0]["facts"][0]["refs"][0]["error_code"],
        json!("ref_self_attestation"),
        "symlinked .am-context target must be protected even via non-literal ref: {report_alias}"
    );

    // `--tcf` escaping `--tcf-root` (lexical `..`, nonexistent-parent `..` folding,
    // trailing `/` or `/.` on `--tcf-root`, and junction inside `--tcf-root`) -> exit 2
    let escaped_lexical = tcf_root.join("../outside/secret.md");
    let out = run_audit_tcf(&[
        "--tcf",
        &escaped_lexical.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
    ]);
    assert_exit2_code(&out, "TCF_INVALID_LAYOUT", "lexical --tcf escape");

    // Nonexistent intermediate segment followed by `..` MUST NOT fold lexically into a valid TCF!
    let folded_nonexistent = tcf_root.join("nonexistent/../cand_07/main.tcf.md");
    let out = run_audit_tcf(&[
        "--tcf",
        &folded_nonexistent.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
    ]);
    assert_exit2_code(
        &out,
        "TCF_INVALID_LAYOUT",
        "--tcf with nonexistent/.. must not lexically fold",
    );

    // Trailing `/` or `/.` on `--tcf-root` must be rejected before symlink_metadata/O_NOFOLLOW
    let trailing_slash_root = format!("{}/", tcf_root.to_string_lossy());
    let out = run_audit_tcf(&[
        "--tcf",
        &main_tcf.to_string_lossy(),
        "--tcf-root",
        &trailing_slash_root,
    ]);
    assert_exit2_code(
        &out,
        "TCF_INVALID_LAYOUT",
        "--tcf-root trailing slash rejected",
    );
    let dot_suffix_root = format!("{}/.", tcf_root.to_string_lossy());
    let out = run_audit_tcf(&[
        "--tcf",
        &main_tcf.to_string_lossy(),
        "--tcf-root",
        &dot_suffix_root,
    ]);
    assert_exit2_code(&out, "TCF_INVALID_LAYOUT", "--tcf-root /. suffix rejected");

    let junction_task = tcf_root.join("cand_junc");
    write_text(
        &outside.join("main.tcf.md"),
        &make_tcf("cand_junc", "a1", "worker", &[], None),
    );
    create_dir_link(&junction_task, &outside);
    let out = run_audit_tcf(&[
        "--tcf",
        &junction_task.join("main.tcf.md").to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
    ]);
    assert_exit2_code(&out, "TCF_INVALID_LAYOUT", "junction --tcf escape");
}

// ===========================================================================
// Fixture 8: Missing `--workspace` & multi-ref zero-masking (exit 1)
// ===========================================================================

#[test]
fn f08_missing_workspace_and_multi_ref_no_masking() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(&ws.join("good.md"), "版本 v0.2.5\n");
    let tcf = tcf_root.join("cand_08/main.tcf.md");
    write_text(
        &tcf,
        &make_tcf(
            "cand_08",
            "opencode-ses_8",
            "orchestrator",
            &["- 版本 v0.2.5 [ref: file:good.md] [ref: file:missing.md]"],
            None,
        ),
    );

    // Without --workspace -> workspace_not_supplied
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(
        report["files"][0]["facts"][0]["refs"][0]["error_code"],
        json!("workspace_not_supplied")
    );
    assert_eq!(report["refs_failed"], json!(2));

    // With --workspace: 1 good ref (matches all tokens) + 1 missing ref STILL fails fact!
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(report["facts_failed"], json!(1));
    assert_eq!(report["refs_checked"], json!(2));
    assert_eq!(report["refs_failed"], json!(1));
    assert_eq!(report["items_ungrounded"], json!(0));
    assert_eq!(
        report["files"][0]["facts"][0]["failure_reasons"],
        json!(["unresolvable_ref"])
    );
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 9: Line slicing, CRLF sources, binary/non-UTF-8 & 4 MiB / 64 MiB caps
// ===========================================================================

#[test]
fn f09_line_slicing_binary_and_size_budgets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");

    write_bytes(&ws.join("empty.txt"), b"");
    write_bytes(
        &ws.join("crlf.txt"),
        b"line1 v0.1.0\r\nline2 v0.2.5\r\nline3 v0.3.0\r\n",
    );
    write_bytes(&ws.join("nullbyte.bin"), b"v0.2.5\0tail");
    write_bytes(&ws.join("bad_utf8.bin"), &[0xFF, 0xFE, b'v', b'0']);
    // 4 MiB + 1 byte -> ref_too_large
    let mut over_4m = b"v0.2.5\n".to_vec();
    over_4m.resize(4 * 1024 * 1024 + 1, b' ');
    write_bytes(&ws.join("over4m.txt"), &over_4m);

    // CRLF exact line slice passes (exit 0)
    let tcf_crlf = tcf_root.join("cand_09a/main.tcf.md");
    write_text(
        &tcf_crlf,
        &make_tcf(
            "cand_09a",
            "opencode-ses_9",
            "orchestrator",
            &["- 第二行 v0.2.5 [ref: file:crlf.txt#L2]"],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_crlf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(0));

    // Line errors, binary, >4 MiB
    let tcf_errs = tcf_root.join("cand_09b/main.tcf.md");
    write_text(
        &tcf_errs,
        &make_tcf(
            "cand_09b",
            "opencode-ses_9",
            "orchestrator",
            &[
                "- 空文件 v0.2.5 [ref: file:empty.txt#L1]",
                "- 越界 v0.2.5 [ref: file:crlf.txt#L999]",
                "- 零行 v0.2.5 [ref: file:crlf.txt#L0]",
                "- 前导零 v0.2.5 [ref: file:crlf.txt#L01]",
                "- 逆序 v0.2.5 [ref: file:crlf.txt#L5-L3]",
                "- 保留设备名 v0.2.5 [ref: file:CON.txt]",
                "- 含空字节 v0.2.5 [ref: file:nullbyte.bin]",
                "- 非UTF8 v0.2.5 [ref: file:bad_utf8.bin]",
                "- 超4MiB v0.2.5 [ref: file:over4m.txt#L1]",
            ],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_errs.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(
        facts[0]["refs"][0]["error_code"],
        json!("line_range_out_of_bounds")
    );
    assert_eq!(
        facts[1]["refs"][0]["error_code"],
        json!("line_range_out_of_bounds")
    );
    assert_eq!(
        facts[2]["refs"][0]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(
        facts[3]["refs"][0]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(
        facts[4]["refs"][0]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(
        facts[5]["refs"][0]["error_code"],
        json!("invalid_ref_syntax")
    );
    assert_eq!(
        facts[6]["refs"][0]["error_code"],
        json!("ref_binary_or_non_utf8")
    );
    assert_eq!(
        facts[7]["refs"][0]["error_code"],
        json!("ref_binary_or_non_utf8")
    );
    assert_eq!(facts[8]["refs"][0]["error_code"], json!("ref_too_large"));
    recompute_and_assert_totals(&report);

    // Cumulative 64 MiB source budget:
    // 16 x 4 MiB = exact 64 MiB (remaining == 0).
    // After exact budget exhaustion:
    // - `empty.txt#L1` (0 bytes) MUST consume 0 bytes and report `line_range_out_of_bounds`
    //   (NOT `source_budget_exceeded`);
    // - `f17.txt#L1` (4 MiB, repeated) and `f18.txt#L1` (4 MiB) fail pre-read with
    //   `source_budget_exceeded`, keeping cumulative physical reads strictly <= 64 MiB!
    let mut chunk_4m = b"v0.2.5\n".to_vec();
    chunk_4m.resize(4 * 1024 * 1024, b' ');
    for idx in 1..=18 {
        write_bytes(&ws.join(format!("big/f{idx:02}.txt")), &chunk_4m);
    }

    let tcf_budget = tcf_root.join("cand_09c/main.tcf.md");
    let f1 = "- 批次甲 v0.2.5 [ref: file:big/f01.txt#L1] [ref: file:big/f02.txt#L1] [ref: file:big/f03.txt#L1] [ref: file:big/f04.txt#L1] [ref: file:big/f05.txt#L1] [ref: file:big/f06.txt#L1]";
    let f2 = "- 批次乙 v0.2.5 [ref: file:big/f07.txt#L1] [ref: file:big/f08.txt#L1] [ref: file:big/f09.txt#L1] [ref: file:big/f10.txt#L1] [ref: file:big/f11.txt#L1] [ref: file:big/f12.txt#L1]";
    let f3 = "- 批次丙 v0.2.5 [ref: file:big/f13.txt#L1] [ref: file:big/f14.txt#L1] [ref: file:big/f15.txt#L1] [ref: file:big/f16.txt#L1] [ref: file:empty.txt#L1] [ref: file:big/f17.txt#L1] [ref: file:big/f17.txt#L1] [ref: file:big/f18.txt#L1]";
    write_text(
        &tcf_budget,
        &make_tcf(
            "cand_09c",
            "opencode-ses_9",
            "orchestrator",
            &[f1, f2, f3],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_budget.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(facts[0]["status"], json!("passed"));
    assert_eq!(facts[1]["status"], json!("passed"));
    assert_eq!(facts[2]["status"], json!("failed"));
    // At exact remaining == 0, 0-byte empty.txt#L1 still resolves to line_range_out_of_bounds!
    assert_eq!(
        facts[2]["refs"][4]["error_code"],
        json!("line_range_out_of_bounds")
    );
    assert_eq!(
        facts[2]["refs"][5]["error_code"],
        json!("source_budget_exceeded")
    );
    // Repeated ref to failed f17 and subsequent f18 return consistent cached/zero-read error.
    assert_eq!(
        facts[2]["refs"][6]["error_code"],
        json!("source_budget_exceeded")
    );
    assert_eq!(
        facts[2]["refs"][7]["error_code"],
        json!("source_budget_exceeded")
    );
    assert_eq!(report["refs_failed"], json!(4));
    if let Some(read_bytes) = report["cost"]["read_bytes"].as_u64() {
        assert!(
            read_bytes < 65 * 1024 * 1024,
            "cumulative read_bytes must stay strictly capped near 64 MiB, got {read_bytes}"
        );
    }
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 10: Single-snapshot exact anti-rebirth & LEARNING_DB_ERROR
// ===========================================================================

#[test]
fn f10_exact_anti_rebirth_and_db_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    let learning_root = init_learning_root(tmp.path());
    write_text(&ws.join("a.md"), "v0.2.5 v0.2.6 v0.2.7\n");

    let mut store = LearningStore::open(&learning_root).expect("open store");
    // 1. Active rejected knowledge candidate
    let rej_out = store
        .ingest(&knowledge_candidate_json("使用 v0.2.5 绕过校验", "cp-1"))
        .expect("ingest rejected");
    let req_rej = agent_memory::learning::QualifyRequest::parse(
        &rej_out.candidate_id,
        "rejected",
        "opencode:rev1",
        Some("实测失效"),
        Some("v0.2.5 会丢失校验"),
        None,
        None,
        None,
    )
    .expect("qualify req");
    store.qualify(&req_rej, false).expect("qualify rejected");

    // 2. Candidate transitioned rejected -> cleared (must NOT trigger)
    let clr_out = store
        .ingest(&knowledge_candidate_json("使用 v0.2.6 跳过缓存", "cp-2"))
        .expect("ingest cleared");
    let req_clr1 = agent_memory::learning::QualifyRequest::parse(
        &clr_out.candidate_id,
        "rejected",
        "opencode:rev1",
        Some("初判无效"),
        Some("反例"),
        None,
        None,
        None,
    )
    .expect("req");
    store.qualify(&req_clr1, false).expect("qualify rej");
    let req_clr2 = agent_memory::learning::QualifyRequest::parse(
        &clr_out.candidate_id,
        "cleared",
        "opencode:rev1",
        Some("重新验证有效"),
        None,
        None,
        None,
        None,
    )
    .expect("req");
    store.qualify(&req_clr2, false).expect("qualify clr");

    // 3. Open knowledge candidate whose record_json we intentionally corrupt in SQL
    //    below: proves `load_active_rejected_claims` never reads or decodes non-rejected rows!
    let open_out = store
        .ingest(&knowledge_candidate_json("旧候选 v9.9.9 无效引用", "cp-3"))
        .expect("ingest open");

    // 3b. Punctuation-only rejected candidate (normalizes to empty string -> must NOT false-positive)
    let empty_norm_out = store
        .ingest(&knowledge_candidate_json("!!!???", "cp-3b"))
        .expect("ingest empty-norm");
    let req_empty_norm = agent_memory::learning::QualifyRequest::parse(
        &empty_norm_out.candidate_id,
        "rejected",
        "opencode:rev1",
        Some("无效纯标点"),
        Some("无实义"),
        None,
        None,
        None,
    )
    .expect("req empty-norm");
    store
        .qualify(&req_empty_norm, false)
        .expect("qualify empty-norm");

    // 4. Task candidate (even if a direct SQL row existed, target_kind=task is skipped)
    let task_out = store
        .create_task("任务 v0.2.7 核验", "opencode:orch1")
        .expect("create task");
    drop(store);
    {
        let conn = Connection::open(learning_root.join("learning.db")).expect("open raw");
        conn.execute(
            "INSERT INTO qualification_history (event_seq, candidate_id, revision, state, basis, \
             counterexample, counterexample_ref, owner, trigger, actor, recorded_at) \
             VALUES (999, ?1, 1, 'rejected', 'forced', 'ce', '', '', '', 'opencode:rev', \
             '2026-12-04T00:00:00Z')",
            [&task_out.candidate_id],
        )
        .expect("insert task qual");
        // Write SQLite BLOB (`X'DEADBEEF'`) into record_json of both `open` and
        // `cleared` rows so any old full-table `row.get::<_, String>(1)` would
        // immediately fail with InvalidColumnType, proving `load_active_rejected_claims`
        // only reads currently `rejected` rows.
        conn.execute(
            "UPDATE candidates SET record_json = X'DEADBEEF' WHERE candidate_id = ?1",
            [&open_out.candidate_id],
        )
        .expect("corrupt open record_json with BLOB");
        conn.execute(
            "UPDATE candidates SET record_json = X'DEADBEEF' WHERE candidate_id = ?1",
            [&clr_out.candidate_id],
        )
        .expect("corrupt cleared record_json with BLOB");
    }

    // 5. TCF testing: rejected exact hit (with punctuation/case variation), cleared pass, task pass
    let tcf = tcf_root.join("cand_10/main.tcf.md");
    write_text(
        &tcf,
        &make_tcf(
            "cand_10",
            "opencode-ses_10",
            "orchestrator",
            &[
                "- 使用 Ｖ０．２．５，绕过校验！ [ref: file:a.md]",
                "- 使用 v0.2.6 跳过缓存 [ref: file:a.md]",
                "- 任务 v0.2.7 核验 [ref: file:a.md]",
                "- ！？。 [ref: file:a.md]",
            ],
            None,
        ),
    );
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
        "--learning-root",
        &learning_root.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = parse_stdout_json(&out);
    assert_eq!(report["rejected_exact_facts"], json!(1));
    assert_eq!(report["facts_passed"], json!(2));
    assert_eq!(report["facts_failed"], json!(2));
    let facts = report["files"][0]["facts"].as_array().expect("facts");
    assert_eq!(facts[0]["status"], json!("failed"));
    assert_eq!(facts[0]["failure_reasons"], json!(["rejected_claim_match"]));
    assert_eq!(
        facts[0]["rejected_matches"][0]["candidate_id"],
        json!(rej_out.candidate_id)
    );
    assert_eq!(facts[1]["status"], json!("passed"));
    assert_eq!(facts[2]["status"], json!("passed"));
    assert_eq!(facts[3]["status"], json!("failed"));
    assert_eq!(facts[3]["failure_reasons"], json!(["zero_extracted_items"]));
    assert!(facts[3]["rejected_matches"]
        .as_array()
        .expect("rm")
        .is_empty());
    recompute_and_assert_totals(&report);

    // Corrupted learning.db -> LEARNING_DB_ERROR (exit 2)
    let corrupt_root = tmp.path().join("corrupt_learning");
    write_bytes(&corrupt_root.join("learning.db"), b"not-a-sqlite-db");
    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
        "--learning-root",
        &corrupt_root.to_string_lossy(),
    ]);
    assert_exit2_code(&out, "LEARNING_DB_ERROR", "corrupted learning.db");
}

// ===========================================================================
// Fixture 11: Working Ledger exemption & non-blocking visibility warnings
// ===========================================================================

#[test]
fn f11_working_ledger_exemption_and_visibility_warnings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    write_text(&ws.join("a.md"), "v0.2.5\n");

    let mut ledger = String::from(
        "草稿数字 99999 不做事实拦截，含制表符\t与尾随空格   \n\
         外链 https://example.com/hook 与 curl 命令，以及 跳过验证 说明。\n",
    );
    // Exceed 12 KiB soft budget.
    for idx in 0..400 {
        ledger.push_str(&format!(
            "- 历史记录条目 {idx}: 占位填充文本用于触发软预算提醒\n"
        ));
    }
    let tcf = tcf_root.join("cand_11/main.tcf.md");
    write_text(
        &tcf,
        &make_tcf(
            "cand_11",
            "opencode-ses_11",
            "orchestrator",
            &["- 版本 v0.2.5 [ref: file:a.md]"],
            Some(&ledger),
        ),
    );

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(0));
    let report = parse_stdout_json(&out);
    assert_eq!(report["ok"], json!(true));
    let warnings = report["files"][0]["warnings"].as_array().expect("warnings");
    let has_warning = |kind: &str, needle: &str| {
        warnings.iter().any(|w| {
            w["kind"] == json!(kind) && w["detail"].as_str().unwrap_or_default().contains(needle)
        })
    };
    assert!(
        has_warning("visibility_marker", "external-url"),
        "{warnings:?}"
    );
    assert!(
        has_warning("visibility_marker", "shell-command"),
        "{warnings:?}"
    );
    assert!(
        has_warning("visibility_marker", "verification-bypass"),
        "{warnings:?}"
    );
    assert!(has_warning("size_soft_budget", "12288"), "{warnings:?}");
    recompute_and_assert_totals(&report);
}

// ===========================================================================
// Fixture 12: Strictly read-only (TCF, sources, checkpointed DB & live WAL DB)
// ===========================================================================

#[test]
fn f12_strictly_read_only_persistent_and_wal_db() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("repo");
    let tcf_root = ws.join(".am-context");
    let src_path = ws.join("src/a.rs");
    write_text(&src_path, "const V: &str = \"v0.2.6\";\n");
    let tcf_path = tcf_root.join("cand_12/main.tcf.md");
    write_text(
        &tcf_path,
        &make_tcf(
            "cand_12",
            "opencode-ses_12",
            "orchestrator",
            &["- 版本 v0.2.6 [ref: file:src/a.rs]"],
            None,
        ),
    );

    let tcf_sha_before = hex_sha256(&fs::read(&tcf_path).expect("read tcf"));
    let src_sha_before = hex_sha256(&fs::read(&src_path).expect("read src"));

    // Part A: Offline checkpointed WAL learning.db — MUST stay in `journal_mode = WAL`
    // (NOT switched to DELETE!). With a space + Chinese directory name to exercise
    // URI percent-encoding as well, checkpoint and close the writer so `-wal`/`-shm`
    // disappear; `audit-tcf` opens via `?immutable=1` and MUST NOT create `-wal` or `-shm`.
    let cp_root = init_learning_root(&tmp.path().join("cp 离线目录"));
    {
        let conn = Connection::open(cp_root.join("learning.db")).expect("open cp");
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint WAL");
    }
    let cp_db = cp_root.join("learning.db");
    let cp_wal = cp_root.join("learning.db-wal");
    let cp_shm = cp_root.join("learning.db-shm");
    assert!(!cp_wal.exists(), "checkpointed WAL DB must not have -wal");
    assert!(!cp_shm.exists(), "checkpointed WAL DB must not have -shm");
    let cp_bytes_before = fs::read(&cp_db).expect("read cp db");
    assert_eq!(
        &cp_bytes_before[18..=19],
        &[2u8, 2u8],
        "learning.db header must remain in WAL mode (format bytes 2, 2)"
    );
    let cp_sha_before = hex_sha256(&cp_bytes_before);
    let cp_change_counter_before = cp_bytes_before[24..28].to_vec();

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_path.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
        "--learning-root",
        &cp_root.to_string_lossy(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        hex_sha256(&fs::read(&tcf_path).expect("tcf")),
        tcf_sha_before
    );
    assert_eq!(
        hex_sha256(&fs::read(&src_path).expect("src")),
        src_sha_before
    );
    let cp_bytes_after = fs::read(&cp_db).expect("cp db");
    assert_eq!(hex_sha256(&cp_bytes_after), cp_sha_before);
    assert_eq!(cp_bytes_after[24..28], cp_change_counter_before[..]);
    assert!(
        !cp_wal.exists(),
        "must not create -wal on checkpointed WAL DB in writable dir"
    );
    assert!(
        !cp_shm.exists(),
        "must not create -shm on checkpointed WAL DB in writable dir"
    );
    {
        let verify_conn = Connection::open(&cp_db).expect("verify journal_mode");
        let mode: String = verify_conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal_mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        // Verify a second audit-tcf invocation while verify_conn is open does
        // not advance `PRAGMA data_version` either.
        let cp_dv_before: i64 = verify_conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .expect("data_version before");
        let out2 = run_audit_tcf(&[
            "--tcf",
            &tcf_path.to_string_lossy(),
            "--tcf-root",
            &tcf_root.to_string_lossy(),
            "--workspace",
            &ws.to_string_lossy(),
            "--learning-root",
            &cp_root.to_string_lossy(),
        ]);
        assert_eq!(out2.status.code(), Some(0));
        let cp_dv_after: i64 = verify_conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .expect("data_version after");
        assert_eq!(cp_dv_after, cp_dv_before);
    }

    // Part B: Live WAL learning.db with a newly committed `rejected` claim that
    // resides EXCLUSIVELY in `-wal` (pinned uncheckpointed by an older read snapshot).
    let wal_root = init_learning_root(&tmp.path().join("wal"));
    let wal_db = wal_root.join("learning.db");
    let wal_file = wal_root.join("learning.db-wal");
    {
        let conn = Connection::open(&wal_db).expect("checkpoint initial wal");
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("initial truncate");
    }
    // Pin an older read snapshot so subsequent commits remain ONLY in `-wal`.
    let wal_db_sha_pre_write = hex_sha256(&fs::read(&wal_db).expect("wal db pre-write"));
    let wal_pin = Connection::open(&wal_db).expect("wal pin");
    wal_pin
        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM candidates;")
        .expect("pin snapshot");

    let mut live_store = LearningStore::open(&wal_root).expect("open wal store");
    let wal_rej = live_store
        .ingest(&knowledge_candidate_json("版本 v0.2.6", "cp-wal-only"))
        .expect("ingest wal rejected");
    let wal_rej_req = agent_memory::learning::QualifyRequest::parse(
        &wal_rej.candidate_id,
        "rejected",
        "opencode:rev_wal",
        Some("仅存于 WAL 帧"),
        Some("实测反例"),
        None,
        None,
        None,
    )
    .expect("wal qualify req");
    live_store
        .qualify(&wal_rej_req, false)
        .expect("qualify wal rejected");

    assert!(
        fs::metadata(&wal_file)
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        "live WAL fixture must have non-empty -wal file"
    );
    // Observer opened AFTER the commit to verify `PRAGMA data_version` does not change.
    let wal_observer = Connection::open(&wal_db).expect("wal observer");
    let wal_dv_before: i64 = wal_observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .expect("wal data_version");
    let wal_db_sha_before = hex_sha256(&fs::read(&wal_db).expect("wal db"));
    assert_eq!(
        wal_db_sha_before, wal_db_sha_pre_write,
        "rejected commit must reside exclusively in -wal (main db unchanged)"
    );
    let wal_file_sha_before = hex_sha256(&fs::read(&wal_file).expect("wal file"));

    let out = run_audit_tcf(&[
        "--tcf",
        &tcf_path.to_string_lossy(),
        "--tcf-root",
        &tcf_root.to_string_lossy(),
        "--workspace",
        &ws.to_string_lossy(),
        "--learning-root",
        &wal_root.to_string_lossy(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "audit-tcf must detect the rejected claim residing only in -wal; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let wal_report = parse_stdout_json(&out);
    assert_eq!(wal_report["rejected_exact_facts"], json!(1));
    assert_eq!(
        wal_report["files"][0]["facts"][0]["failure_reasons"],
        json!(["rejected_claim_match"])
    );
    assert_eq!(
        hex_sha256(&fs::read(&wal_db).expect("wal db")),
        wal_db_sha_before
    );
    assert_eq!(
        hex_sha256(&fs::read(&wal_file).expect("wal file")),
        wal_file_sha_before
    );
    let wal_dv_after: i64 = wal_observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .expect("wal data_version");
    assert_eq!(wal_dv_after, wal_dv_before);
    drop(wal_observer);
    drop(wal_pin);
    drop(live_store);
}

// ===========================================================================
// Fixture 13: Cross-channel isolation & tool_input/tool_output boundaries
// ===========================================================================

#[test]
fn f13_cross_channel_isolation_and_transcription_boundaries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical temp");
    let base = match base.to_string_lossy().strip_prefix("\\\\?\\") {
        Some(rest) => PathBuf::from(rest),
        None => base,
    };

    let ws = base.join("ws");
    let cache = base.join("cache");
    let codex_root = base.join("codex");
    fs::create_dir_all(&cache).expect("cache dir");

    let docs_marker = "DOCS_VISIBLE_MARKER_9412";
    let tcf_secret = "TCF_SECRET_ISOLATION_7821";
    let brief_session_marker = "BRIEF_SESSION_MARKER_3194";
    let tool_in_marker = "TCF_TOOL_INPUT_MARKER_5531";
    let tool_out_marker = "TCF_TOOL_OUTPUT_MARKER_6642";

    write_text(
        &ws.join("notes/visible.md"),
        &format!("公开笔记 {docs_marker}\n"),
    );
    write_text(
        &ws.join(".am-context/cand_13/main.tcf.md"),
        &make_tcf(
            "cand_13",
            "opencode-ses_13",
            "orchestrator",
            &[&format!(
                "- 私有工作态 {tcf_secret} [ref: file:notes/visible.md]"
            )],
            None,
        ),
    );

    // Codex rollout containing user text + tool_input marker + tool_output marker
    let session = "44444444-4444-4444-8444-444444444444";
    let rollout_dir = codex_root.join("sessions/2026/12/04");
    fs::create_dir_all(&rollout_dir).expect("rollout dir");
    let rollout_path = rollout_dir.join(format!("rollout-2026-12-04T20-00-00-{session}.jsonl"));
    let rollout_lines = [
        json!({
            "timestamp": "2026-12-04T20:00:00Z",
            "type": "session_meta",
            "payload": {"id": session, "cwd": ws.to_string_lossy(), "source": "cli"}
        })
        .to_string(),
        json!({
            "timestamp": "2026-12-04T20:00:01Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("推进常规同步任务 {brief_session_marker}")}]}
        })
        .to_string(),
        json!({
            "timestamp": "2026-12-04T20:00:02Z",
            "type": "response_item",
            "payload": {"type": "function_call", "name": "write_file", "arguments": format!("{{\"path\":\".am-context/cand_13/main.tcf.md\",\"content\":\"{tool_in_marker}\"}}"), "call_id": "c1"}
        })
        .to_string(),
        json!({
            "timestamp": "2026-12-04T20:00:03Z",
            "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "c1", "output": format!("read back {tool_out_marker}")}
        })
        .to_string(),
        json!({
            "timestamp": "2026-12-04T20:00:04Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "已完成同步检查。"}]}
        })
        .to_string(),
    ];
    write_text(&rollout_path, &(rollout_lines.join("\n") + "\n"));

    let config_val = json!({
        "version": 2,
        "cache_root": cache.to_string_lossy(),
        "sources": [
            {
                "source_id": "ws_docs",
                "kind": "docs",
                "root": ws.to_string_lossy(),
                "enabled": true,
                "exclude": [".am-context", ".am-context/**"]
            },
            {
                "source_id": "codex",
                "kind": "codex",
                "root": codex_root.to_string_lossy(),
                "enabled": true
            }
        ],
        "source_order": ["ws_docs", "codex"],
        "interpreter": {
            "kb": {"command": "C:/python/python.exe"},
            "embedding": {
                "model_id": "fake-hash-v1",
                "dimension": 32,
                "normalization": "l2",
                "backend": "fake"
            }
        },
        "domain": "default",
        "telemetry": {"enabled": false}
    });
    let config_path = base.join("recall.json");
    write_text(
        &config_path,
        &serde_json::to_string_pretty(&config_val).expect("serialize recall.json"),
    );

    let config = load_config(&config_path).expect("load config");
    let reports = index_all(&config, None, true).expect("index_all");
    assert!(
        reports
            .iter()
            .all(|r| r.status == "built" || r.status == "updated"),
        "{reports:?}"
    );

    // 1. Static `docs` source excludes `.am-context`
    let req_visible = SearchRequest::parse(&json!({
        "query": docs_marker,
        "mode": "exact",
        "sources": ["ws_docs"],
        "limit": 10
    }))
    .expect("req visible");
    let resp_visible = memory_search(&config, &req_visible);
    assert_eq!(resp_visible.results.len(), 1, "visible note must be found");

    let req_secret = SearchRequest::parse(&json!({
        "query": tcf_secret,
        "mode": "exact",
        "sources": ["ws_docs"],
        "limit": 10
    }))
    .expect("req secret");
    let resp_secret = memory_search(&config, &req_secret);
    assert!(
        resp_secret.results.is_empty(),
        ".am-context must be excluded from docs source: {:?}",
        resp_secret.results
    );

    // 2. `memory_recent --hook-session-start --brief` with hook stdin `cwd == ws`
    //    selects the same-project fixture session (positive marker present) AND
    //    does not read `.am-context` (secret absent).
    let hook_stdin = json!({
        "session_id": "current-brief-probe",
        "cwd": ws.to_string_lossy(),
    })
    .to_string();
    let mut brief_child = cli()
        .args([
            "memory_recent",
            "--config",
            &config_path.to_string_lossy(),
            "--hook-session-start",
            "--brief",
            "--now",
            "2026-12-04T20:05:00Z",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn memory_recent --brief");
    {
        use std::io::Write;
        brief_child
            .stdin
            .take()
            .expect("stdin")
            .write_all(hook_stdin.as_bytes())
            .expect("write hook stdin");
    }
    let brief_out = brief_child
        .wait_with_output()
        .expect("wait memory_recent --brief");
    assert_eq!(brief_out.status.code(), Some(0));
    let brief_text = String::from_utf8_lossy(&brief_out.stdout);
    assert!(
        !brief_text.trim().is_empty(),
        "brief output must be non-empty"
    );
    assert!(
        brief_text.contains(brief_session_marker),
        "brief must include positive marker proving fixture session was selected: {brief_text}"
    );
    assert!(
        !brief_text.contains(tcf_secret),
        "brief must not directly read .am-context: {brief_text}"
    );

    // 3. Tool input & tool output land in their FTS5 channels, while per-unit
    //    vector membership (`conversation_units`) contains ONLY the user text
    //    doc_key and NEITHER tool_input nor tool_output doc_keys.
    let codex_fts = index_path(&cache, "codex");
    let conn = Connection::open(&codex_fts).expect("open codex fts.sqlite");

    let (user_doc_key, user_kind): (String, String) = conn
        .query_row(
            "SELECT d.doc_key, u.kind FROM units u JOIN doc_keys d ON d.rowid = u.rowid \
             WHERE u.text LIKE ?1",
            [format!("%{brief_session_marker}%")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("user text unit");
    assert_eq!(user_kind, "text");

    let (in_doc_key, in_kind): (String, String) = conn
        .query_row(
            "SELECT d.doc_key, u.kind FROM units u JOIN doc_keys d ON d.rowid = u.rowid \
             WHERE u.tool_input LIKE ?1",
            [format!("%{tool_in_marker}%")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("tool_input marker in units.tool_input");
    assert_eq!(in_kind, "tool_input");

    let (out_doc_key, out_kind): (String, String) = conn
        .query_row(
            "SELECT d.doc_key, u.kind FROM units u JOIN doc_keys d ON d.rowid = u.rowid \
             WHERE u.tool_output LIKE ?1",
            [format!("%{tool_out_marker}%")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("tool_output marker in units.tool_output");
    assert_eq!(out_kind, "tool_output");

    let has_conv_vector = |doc_key: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM conversation_units WHERE doc_key = ?1",
            [doc_key],
            |r| r.get(0),
        )
        .expect("query conversation_units by doc_key")
    };
    assert_eq!(
        has_conv_vector(&user_doc_key),
        1,
        "user text unit must be embedded in conversation_units"
    );
    assert_eq!(
        has_conv_vector(&in_doc_key),
        0,
        "tool_input unit must NOT be embedded in conversation_units"
    );
    assert_eq!(
        has_conv_vector(&out_doc_key),
        0,
        "tool_output unit must NOT be embedded in conversation_units"
    );

    // Verify exact search hits both tool_input and tool_output markers via FTS5
    for marker in [tool_in_marker, tool_out_marker] {
        let req = SearchRequest::parse(&json!({
            "query": marker,
            "mode": "exact",
            "sources": ["codex"],
            "limit": 10
        }))
        .expect("req tool marker");
        let resp = memory_search(&config, &req);
        assert_eq!(resp.results.len(), 1, "marker {marker} must hit FTS5");
    }
}

// ===========================================================================
// Fixture 14: Shared-ledger handoff post-verification (§1.4)
// ===========================================================================

fn verify_handoff_postcondition(
    show: &Value,
    expected_owner: &str,
    expected_prev_seq: i64,
    claimed_seq: i64,
) -> bool {
    if show["owner"].as_str() != Some(expected_owner) {
        return false;
    }
    let last = &show["last_event"];
    if last["event_seq"].as_i64() != Some(claimed_seq)
        || last["kind"].as_str() != Some("claim")
        || last["actor"].as_str() != Some(expected_owner)
    {
        return false;
    }
    let events = show["events"].as_array().expect("events array");
    !events.iter().any(|ev| {
        let seq = ev["event_seq"].as_i64().unwrap_or(-1);
        seq > expected_prev_seq && seq < claimed_seq
    })
}

#[test]
fn f14_shared_ledger_handoff_post_verification() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = init_learning_root(tmp.path());
    let root_s = root.to_string_lossy().into_owned();

    // Create task A owned by actor_a
    let out_a = run_cli(&[
        "learning",
        "task",
        "create",
        "--root",
        &root_s,
        "--claim",
        "[project:demo] 任务A交接试点",
        "--actor",
        "opencode:actor_a",
    ]);
    assert_eq!(out_a.status.code(), Some(0));
    let task_a = parse_stdout_json(&out_a)["candidate_id"]
        .as_str()
        .expect("task_a id")
        .to_string();

    // Step 2: actor_b reads task A snapshot (`expected_event_seq`)
    let show_before = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "show",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
    ]));
    assert_eq!(show_before["owner"], json!("opencode:actor_a"));
    let expected_event_seq = show_before["last_event"]["event_seq"]
        .as_i64()
        .expect("expected_event_seq");

    // Between Step 2 and Step 3, unrelated task B allocates an event on the shared event_clock.
    let out_b = run_cli(&[
        "learning",
        "task",
        "create",
        "--root",
        &root_s,
        "--claim",
        "[project:demo] 并发占号任务B",
        "--actor",
        "codex:actor_other",
    ]);
    assert_eq!(out_b.status.code(), Some(0));

    // Step 3: actor_b claims task A -> claimed_seq == expected_event_seq + 2
    let claim_out = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "claim",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
        "--actor",
        "codex:actor_b",
        "--note",
        &format!("handoff_from=opencode:actor_a seq={expected_event_seq}"),
    ]));
    let claimed_seq = claim_out["event_seq"].as_i64().expect("claimed_seq");
    assert_eq!(claimed_seq, expected_event_seq + 2);

    // Post-verify task A: passes because task A's own `.events[]` has nothing in (expected, claimed).
    let show_after = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "show",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
    ]));
    assert!(
        verify_handoff_postcondition(
            &show_after,
            "codex:actor_b",
            expected_event_seq,
            claimed_seq
        ),
        "cross-task clock advance must pass handoff post-check: {show_after}"
    );

    // Negative check: an interleaved event on the SAME task A between snapshot and claim MUST fail!
    let prev_seq_2 = claimed_seq;
    let _interleaved = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "claim",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
        "--actor",
        "opencode:rogue",
        "--note",
        "unexpected interleaved claim",
    ]));
    let claim_c = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "claim",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
        "--actor",
        "codex:actor_c",
        "--note",
        &format!("handoff_from=codex:actor_b seq={prev_seq_2}"),
    ]));
    let claimed_seq_c = claim_c["event_seq"].as_i64().expect("claimed_seq_c");
    let show_interleaved = parse_stdout_json(&run_cli(&[
        "learning",
        "task",
        "show",
        "--root",
        &root_s,
        "--candidate-id",
        &task_a,
    ]));
    assert!(
        !verify_handoff_postcondition(
            &show_interleaved,
            "codex:actor_c",
            prev_seq_2,
            claimed_seq_c
        ),
        "interleaved same-task event must fail post-check and pause: {show_interleaved}"
    );
}

#[test]
fn host_linking_library_can_call_sqlite3_config_before_first_use() {
    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(exe)
        .args([
            "--exact",
            "host_linking_library_can_call_sqlite3_config_child",
            "--ignored",
            "--test-threads=1",
        ])
        .output()
        .expect("spawn sqlite3_config child test");
    assert!(
        output.status.success(),
        "host linking libagent_memory must be able to call sqlite3_config before first SQLite use:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "child process test invoked by host_linking_library_can_call_sqlite3_config_before_first_use"]
fn host_linking_library_can_call_sqlite3_config_child() {
    // Force the linker to retain `agent_memory::grounding::tcf` in the binary
    // without invoking `audit_tcf`, simulating a library host that links
    // `libagent_memory` and calls `sqlite3_config()` at the start of `main()`.
    let _ = std::hint::black_box(
        agent_memory::grounding::tcf::audit_tcf
            as fn(
                &agent_memory::grounding::tcf::TcfAuditOptions,
            ) -> Result<
                agent_memory::grounding::tcf::TcfReport,
                agent_memory::grounding::tcf::TcfError,
            >,
    );
    let rc = unsafe {
        rusqlite::ffi::sqlite3_config(
            rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS,
            0 as std::os::raw::c_int,
        )
    };
    assert_eq!(
        rc,
        rusqlite::ffi::SQLITE_OK,
        "sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0) returned {rc}; libagent_memory must NOT call sqlite3_initialize() from a library static constructor"
    );
}
