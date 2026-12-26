//! Guard for the suite skill `assets/skills/agent-memory/` (agent-memory skill entry).
//!
//! The skill under `../assets/skills/agent-memory` is the single source of the
//! `agent-memory` skill. This test keeps the documentation honest against the
//! binary it documents:
//!
//! * frontmatter parses and `name` equals the directory name;
//! * linked references exist inside the skill; request fields come from the
//!   running binary (see call_surface.rs for the CLI/MCP schema comparison);
//! * every ```` ```json am-example:<op> ```` request really runs with
//!   `--request @file` on a synthetic recall.json fixture (exit 0, JSON stdout,
//!   empty `errors[]`), and every `am-example:learning` argv runs against a
//!   temporary learning root;
//! * no write/maintenance command appears as an executable example;
//! * files are UTF-8 without BOM, LF, and carry no real user path.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

mod support;

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_SESSION: &str = "22222222-2222-4222-8222-222222222222";
/// Learning subcommands the skill is allowed to run (read + task lifecycle +
/// qualification).
const LEARNING_EXPECTED: [&str; 8] = [
    "workspace",
    "inject",
    "create",
    "claim",
    "show",
    "abandon",
    "qualify",
    "qualified",
];
/// Write/maintenance commands that must never appear as an executable example.
const FORBIDDEN_EXAMPLES: [&str; 15] = [
    "capture",
    "capture-all",
    "index",
    "compact",
    "scrub",
    "replay",
    "ingest",
    "dedup",
    "validate",
    "gate",
    "reuse",
    "migrate",
    "init",
    "audit-grounding",
    "eval-recall",
];

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_agent-memory")
}

fn skill_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/skills/agent-memory")
}

fn skill_files() -> Vec<PathBuf> {
    let dir = skill_dir();
    assert!(
        dir.is_dir(),
        "skill source directory is missing: {}",
        dir.display()
    );
    let mut files = vec![dir.join("SKILL.md")];
    let mut references: Vec<PathBuf> = std::fs::read_dir(dir.join("references"))
        .expect("references directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().map(|ext| ext == "md").unwrap_or(false))
        .collect();
    references.sort();
    files.extend(references);
    files
}

fn read_skill_file(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("read skill file");
    assert!(
        !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "{} starts with a UTF-8 BOM",
        path.display()
    );
    assert!(
        !bytes.contains(&b'\r'),
        "{} contains CR (LF-only required)",
        path.display()
    );
    let text = String::from_utf8(bytes).expect("skill files are UTF-8");
    for needle in [
        "C:\\Users\\",
        "C:/Users/",
        "/home/",
        "/Users/",
        "<user-name>",
    ] {
        assert!(
            !text.contains(needle),
            "{} contains a real path fragment: {needle}",
            path.display()
        );
    }
    text
}

// ---------------------------------------------------------------------------
// Frontmatter
// ---------------------------------------------------------------------------

fn frontmatter(text: &str) -> Vec<(String, String)> {
    let mut lines = text.lines();
    assert_eq!(
        lines.next().map(str::trim),
        Some("---"),
        "frontmatter must open on line 1"
    );
    let mut fields = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return fields;
        }
        if let Some((key, value)) = line.split_once(':') {
            fields.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    panic!("frontmatter is not closed");
}

#[test]
fn frontmatter_name_is_the_directory_name() {
    let text = read_skill_file(&skill_dir().join("SKILL.md"));
    let fields = frontmatter(&text);
    let name = fields
        .iter()
        .find(|(key, _)| key == "name")
        .map(|(_, value)| value.clone())
        .expect("frontmatter name");
    assert_eq!(name, "agent-memory");
    assert_eq!(
        skill_dir().file_name().unwrap().to_string_lossy(),
        name,
        "frontmatter name must equal the skill directory name"
    );
    let description = fields
        .iter()
        .find(|(key, _)| key == "description")
        .map(|(_, value)| value.clone())
        .expect("frontmatter description");
    assert!(!description.is_empty(), "description must not be empty");
    assert!(
        description.trim().chars().count() <= 125,
        "keep the discovery text short; usage details belong in references"
    );
    assert!(
        text.chars().count() <= 1200,
        "keep the loaded skill short and link to runnable examples"
    );
    assert!(
        text.lines().count() <= 150,
        "SKILL.md must stay within 150 lines, got {}",
        text.lines().count()
    );
}

// ---------------------------------------------------------------------------
// All details outside the entry must remain reachable without a repository.
#[test]
fn references_are_local_and_reachable() {
    let dir = skill_dir();
    let entry = dir.join("SKILL.md");
    let files = skill_files();
    let mut reachable = std::collections::BTreeSet::new();
    let mut pending = vec![entry];
    while let Some(path) = pending.pop() {
        if !reachable.insert(path.clone()) {
            continue;
        }
        let text = read_skill_file(&path);
        for link in text.split("](").skip(1) {
            let (target, _) = link.split_once(')').expect("closed Markdown link");
            let relative = Path::new(target.split('#').next().unwrap());
            assert!(relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))));
            let linked = path.parent().unwrap().join(relative);
            assert!(files.contains(&linked), "missing skill reference: {target}");
            pending.push(linked);
        }
    }
    assert_eq!(reachable.len(), files.len(), "unlinked reference");
}

// ---------------------------------------------------------------------------
// Example runner
// ---------------------------------------------------------------------------

struct Example {
    file: String,
    op: String,
    body: String,
}

fn examples_in(path: &Path, text: &str) -> Vec<Example> {
    let mut examples = Vec::new();
    let mut in_fence = false;
    let mut current: Option<(String, String)> = None;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                if let Some(op) = rest.strip_prefix("json am-example:") {
                    current = Some((op.trim().to_string(), String::new()));
                }
            } else {
                in_fence = false;
                if let Some((op, body)) = current.take() {
                    examples.push(Example {
                        file: path.display().to_string(),
                        op,
                        body,
                    });
                }
            }
            continue;
        }
        if in_fence {
            if let Some((_, body)) = current.as_mut() {
                body.push_str(line);
                body.push('\n');
            }
        }
    }
    assert!(
        current.is_none(),
        "unterminated example fence in {}",
        path.display()
    );
    examples
}

struct Fixture {
    config: PathBuf,
}

fn claude_line(session: &str, uuid: &str, time: &str, kind: &str, content: Value) -> String {
    json!({
        "type": kind,
        "message": {"role": kind, "content": content},
        "timestamp": time,
        "sessionId": session,
        "uuid": uuid,
        "isSidechain": false
    })
    .to_string()
}

fn build_fixture(env: &support::TestEnv) -> Fixture {
    let root = env.root("claude");
    let project = root.join("proj-alpha");
    std::fs::create_dir_all(&project).unwrap();
    let lines = [
        claude_line(
            SESSION,
            "u1",
            "2026-10-20T10:00:00Z",
            "user",
            json!("deployment needle alpha"),
        ),
        claude_line(
            SESSION,
            "a1",
            "2026-10-20T10:01:00Z",
            "assistant",
            json!([{"type": "text", "text": "answer needle beta"}]),
        ),
        claude_line(
            SESSION,
            "u2",
            "2026-10-20T10:02:00Z",
            "user",
            json!("needle again gamma"),
        ),
    ];
    env.write(
        &format!("claude/proj-alpha/{SESSION}.jsonl"),
        (lines.join("\n") + "\n").as_bytes(),
    );
    let other = [claude_line(
        OTHER_SESSION,
        "o1",
        "2026-10-19T09:00:00Z",
        "user",
        json!("needle also appears in an unrelated session"),
    )];
    env.write(
        &format!("claude/proj-beta/{OTHER_SESSION}.jsonl"),
        (other.join("\n") + "\n").as_bytes(),
    );
    let cache = env.path().join("cache");
    let config = env.write_json(
        "skill-recall.json",
        &json!({
            "version": 2,
            "sources": [{
                "source_id": "cc",
                "kind": "claude_code",
                "root": root.to_string_lossy(),
                "enabled": true
            }],
            "source_order": ["cc"],
            "interpreter": {"kb": {"command": "C:/python/python.exe"}},
            "domain": "default",
            "telemetry": {"enabled": false},
            "cache_root": cache.to_string_lossy()
        }),
    );
    let output = Command::new(bin())
        .arg("index")
        .arg("--config")
        .arg(&config)
        .output()
        .expect("run index");
    assert!(
        output.status.success(),
        "index build failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    Fixture { config }
}

fn run_request(config: &Path, op: &str, request: &str, tag: &str) -> Value {
    let output = Command::new(bin())
        .arg(op)
        .arg("--config")
        .arg(config)
        .arg("--request")
        .arg(format!("@{request}"))
        .output()
        .unwrap_or_else(|error| panic!("run {op} ({tag}): {error}"));
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{op} example {tag} exited non-zero\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("{op} example {tag} stdout is not JSON ({error}): {stdout}")
    });
    let errors = value["errors"].as_array();
    if let Some(errors) = errors {
        assert!(
            errors.is_empty(),
            "{op} example {tag} returned errors: {errors:?}"
        );
    }
    value
}

fn first_ref(config: &Path) -> Value {
    let request = json!({"query": "needle", "limit": 1});
    let path = std::env::temp_dir().join(format!("am-skill-ref-{}.json", std::process::id()));
    std::fs::write(&path, serde_json::to_string(&request).unwrap()).unwrap();
    let value = run_request(
        config,
        "memory_search",
        &path.to_string_lossy(),
        "guard-ref",
    );
    let _ = std::fs::remove_file(&path);
    value["results"]
        .as_array()
        .and_then(|results| results.first())
        .map(|hit| hit["ref"].clone())
        .expect("the fixture must produce at least one hit for 'needle'")
}

fn substitute(body: &str, reference: &Value) -> String {
    body.replace("\"$REF\"", &serde_json::to_string(reference).unwrap())
        .replace("$SESSION_ID", SESSION)
}

/// A synthetic knowledge candidate used only by the `$KNOWLEDGE_ID` examples
/// (`learning qualify` / `learning qualified`). The skill never shows
/// `learning ingest`; the guard creates the candidate behind the scenes so the
/// documented command runs against a real stored candidate.
fn knowledge_candidate() -> Value {
    json!({
        "schema_version": 1,
        "candidate_id": "",
        "revision": 1,
        "status": "candidate",
        "claim": "skill guard: explicit roots stay explicit",
        "target_kind": "note",
        "proposed_target": "skills:agent-memory:qualify-guard",
        "applicability": ["agent-memory"],
        "counterexamples": [],
        "unknowns": [],
        "evidence": [{
            "ref": "claude:session-skill-guard:line-1",
            "span_sha256": "0000000000000000000000000000000000000000000000000000000000000003",
            "archive_generation": "g1",
            "observed_at": "2026-11-01T00:00:00Z",
            "actor": "user",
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
        "source_checkpoint": "skill-guard-knowledge",
        "extractor": "skill-guard",
        "created_at": "2026-11-01T00:00:00Z",
        "updated_at": "2026-11-01T00:00:00Z"
    })
}

fn create_knowledge_candidate(env: &support::TestEnv, root: &Path) -> String {
    let path = env.write(
        "skill-knowledge-candidate.json",
        knowledge_candidate().to_string().as_bytes(),
    );
    let output = Command::new(bin())
        .arg("learning")
        .arg("ingest")
        .arg("--root")
        .arg(root)
        .arg("--candidate")
        .arg(format!("@{}", path.display()))
        .output()
        .expect("create the guard knowledge candidate");
    assert!(
        output.status.success(),
        "guard knowledge ingest failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("guard ingest returns JSON");
    value["candidate_id"]
        .as_str()
        .expect("guard candidate id")
        .to_string()
}

// A documentation example must never select an external database or input file.
fn learning_example(args: &[String]) -> Option<&str> {
    let (op, flags) = match args {
        [task, action, rest @ ..]
            if task == "task"
                && matches!(action.as_str(), "create" | "claim" | "show" | "abandon") =>
        {
            (action.as_str(), rest)
        }
        [name, rest @ ..]
            if matches!(
                name.as_str(),
                "workspace" | "inject" | "qualified" | "qualify"
            ) =>
        {
            (name.as_str(), rest)
        }
        _ => return None,
    };
    let mut flags = flags.iter().map(String::as_str);
    let mut seen = std::collections::BTreeSet::new();
    while let Some(flag) = flags.next() {
        if !seen.insert(flag) {
            return None;
        }
        match flag {
            "--json" => (),
            "--root" if flags.next()? == "$ROOT" => (),
            "--state" | "--actor" | "--candidate-id" | "--claim" | "--reason" | "--query"
            | "--basis" | "--counterexample" | "--owner" | "--trigger" => {
                if flags.next()?.starts_with('-') {
                    return None;
                }
            }
            _ => return None,
        }
    }
    seen.contains("--root").then_some(op)
}

#[test]
fn learning_examples_cannot_select_external_data() {
    for command in [
        "task claim --root other",
        "qualified --root $ROOT --root other",
        "qualify --root $ROOT --archive other",
        "init --root $ROOT",
        "task show --candidate-id ID",
        "qualified --query --root $ROOT",
    ] {
        let args: Vec<_> = command.split_whitespace().map(String::from).collect();
        assert_eq!(learning_example(&args), None, "{command}");
    }
}

#[test]
fn every_marked_example_runs() {
    let env = support::TestEnv::new();
    let fixture = build_fixture(&env);
    let reference = first_ref(&fixture.config);

    let files = skill_files();
    let mut learning_runs: Vec<String> = Vec::new();
    let mut memory_examples = 0;
    let mut scoped_example = false;
    let mut dated_example = false;
    let mut covered = std::collections::BTreeSet::new();
    let mut learning_root: Option<PathBuf> = None;
    let mut candidate_id: Option<String> = None;
    let mut knowledge_id: Option<String> = None;
    let mut qualified_states = std::collections::BTreeSet::new();

    for path in &files {
        let text = read_skill_file(path);
        for example in examples_in(path, &text) {
            match example.op.as_str() {
                "memory_search" | "memory_read" | "memory_recent" => {
                    memory_examples += 1;
                    covered.insert(example.op.clone());
                    let request_path = env.write(
                        &format!("example-{memory_examples}.json"),
                        substitute(&example.body, &reference).as_bytes(),
                    );
                    let output = run_request(
                        &fixture.config,
                        &example.op,
                        &request_path.to_string_lossy(),
                        &example.file,
                    );
                    if example.op == "memory_search" {
                        let request: Value = serde_json::from_str(&example.body).unwrap();
                        assert_eq!(request["sources"], json!(["cc"]));
                        assert_eq!(request["session_id"], "$SESSION_ID");
                        let hits = output["results"].as_array().unwrap();
                        assert!(!hits.is_empty(), "a scoped example must find its fixture");
                        for hit in hits {
                            assert_eq!(hit["ref"]["source_id"], "cc");
                            assert_eq!(hit["ref"]["locator"]["session_id"], SESSION);
                        }
                        if request.get("since").is_some() {
                            dated_example = true;
                        } else {
                            scoped_example = true;
                        }
                    }
                }
                "learning" => {
                    let root = learning_root
                        .get_or_insert_with(|| env.path().join("learning"))
                        .clone();
                    if !root.exists() {
                        let output = Command::new(bin())
                            .arg("learning")
                            .arg("init")
                            .arg("--root")
                            .arg(&root)
                            .output()
                            .expect("init learning root");
                        assert!(
                            output.status.success(),
                            "learning init failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                    let values: Vec<String> =
                        serde_json::from_str(&example.body).unwrap_or_else(|error| {
                            panic!("{} example is not a JSON array: {error}", example.file)
                        });
                    if values.iter().any(|value| value.contains("$KNOWLEDGE_ID"))
                        && knowledge_id.is_none()
                    {
                        knowledge_id = Some(create_knowledge_candidate(&env, &root));
                    }
                    let runnable = learning_example(&values)
                        .unwrap_or_else(|| panic!("unsafe example in {}", example.file));
                    learning_runs.push(runnable.to_string());
                    let args: Vec<String> = values
                        .iter()
                        .map(|value| match value.as_str() {
                            "$ROOT" => root.to_string_lossy().into_owned(),
                            "$CANDIDATE_ID" => candidate_id.clone().unwrap_or_default(),
                            "$KNOWLEDGE_ID" => knowledge_id.clone().unwrap_or_default(),
                            "$ACTOR" => "cx:fixture".into(),
                            "$OWNER" => "fixture-reviewer".into(),
                            "$TRIGGER" => "evidence available".into(),
                            "$BASIS" => "a failed run".into(),
                            "$COUNTEREXAMPLE" => "run 42 returned 1".into(),
                            "$NEW_BASIS" => "run 42 used the wrong fixture".into(),
                            arg if arg.starts_with('$') => panic!("unresolved placeholder {arg}"),
                            _ => value.clone(),
                        })
                        .collect();
                    assert!(
                        !args.iter().any(|arg| arg.is_empty()),
                        "{} example used a placeholder before its value existed",
                        example.file
                    );
                    if runnable == "qualify" && args.iter().any(|arg| arg == "deferred") {
                        for field in ["--owner", "--trigger"] {
                            let mut incomplete = args.clone();
                            let i = incomplete.iter().position(|a| a == field).unwrap();
                            incomplete.drain(i..=i + 1);
                            let invalid = Command::new(bin())
                                .arg("learning")
                                .args(&incomplete)
                                .output()
                                .unwrap();
                            assert_eq!(invalid.status.code(), Some(2), "missing {field}");
                        }
                    }
                    let output = Command::new(bin())
                        .arg("learning")
                        .args(&args)
                        .output()
                        .expect("run learning example");
                    assert_eq!(
                        output.status.code(),
                        Some(0),
                        "learning example {runnable} ({}) exited non-zero\nstdout: {}\nstderr: {}",
                        example.file,
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let report: Value =
                        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
                            panic!("missing JSON for {runnable} in {}", example.file)
                        });
                    let option = |flag: &str| {
                        args.windows(2)
                            .find(|pair| pair[0] == flag)
                            .map(|p| p[1].as_str())
                            .unwrap()
                    };
                    match runnable {
                        "create" => {
                            assert_eq!(report["created"], true);
                            candidate_id =
                                Some(report["candidate_id"].as_str().unwrap().to_owned());
                        }
                        "claim" | "abandon" => {
                            assert_eq!(report["candidate_id"], option("--candidate-id"));
                            assert_eq!(report["event_kind"], runnable);
                            assert_eq!(report["actor"], option("--actor"));
                        }
                        "show" => {
                            assert_eq!(report["candidate_id"], option("--candidate-id"));
                            assert_eq!(report["last_event"]["kind"], "claim");
                            assert_eq!(report["owner"], report["last_event"]["actor"]);
                        }
                        "qualify" => {
                            assert_eq!(report["candidate_id"], option("--candidate-id"));
                            assert_eq!(report["state"], option("--state"));
                            assert_eq!(report["actor"], option("--actor"));
                            assert_eq!(report["ref_verified"], false);
                            if option("--state") == "deferred" {
                                assert_eq!(report["owner"], option("--owner"));
                                assert_eq!(report["trigger"], option("--trigger"));
                                assert_eq!(report["prior_state"], "rejected");
                            }
                            qualified_states.insert(option("--state").to_owned());
                        }
                        _ => {}
                    }
                }
                other => panic!("unknown example operation {other} in {}", example.file),
            }
        }
    }

    for state in ["rejected", "deferred", "cleared"] {
        assert!(qualified_states.contains(state), "missing {state} example");
    }
    assert!(scoped_example, "missing a scoped session example");
    assert!(dated_example, "missing a scoped date filter example");
    for op in ["memory_search", "memory_read", "memory_recent"] {
        assert!(covered.contains(op), "missing a runnable {op} example");
    }
    for expected in LEARNING_EXPECTED {
        assert!(
            learning_runs.iter().any(|run| run == expected),
            "missing marked learning example: {expected} (found {learning_runs:?})"
        );
    }
}

// ---------------------------------------------------------------------------
// No write/maintenance command may appear as an executable example
// ---------------------------------------------------------------------------

fn fenced_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            match current.take() {
                Some(block) => blocks.push(block),
                None => current = Some(String::new()),
            }
            continue;
        }
        if let Some(block) = current.as_mut() {
            block.push_str(line);
            block.push('\n');
        }
    }
    blocks
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
    let mut offset = 0;
    while let Some(found) = haystack[offset..].find(word) {
        let start = offset + found;
        let end = start + word.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .map(|ch| !is_word(ch))
            .unwrap_or(true);
        let after_ok = haystack[end..]
            .chars()
            .next()
            .map(|ch| !is_word(ch))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        offset = end;
    }
    false
}

#[test]
fn no_write_or_maintenance_command_is_an_executable_example() {
    for path in skill_files() {
        let text = read_skill_file(&path);
        for block in fenced_blocks(&text) {
            for forbidden in FORBIDDEN_EXAMPLES {
                assert!(
                    !contains_word(&block, forbidden),
                    "{} has an executable example using the forbidden command {forbidden}:\n{block}",
                    path.display()
                );
            }
        }
    }
}
