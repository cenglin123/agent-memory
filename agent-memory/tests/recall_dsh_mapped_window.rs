//! Regression coverage for the v3 mapped DSH automatic brief.

#![cfg(windows)]

use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, UNIX_EPOCH};

const NOW: &str = "2026-11-06T12:00:00Z";
const START_SECONDS: u64 = 1_793_880_000;

fn write_session(root: &Path, project: &str, id: u64, stamp: u64, message: &str) {
    let id = format!("11111111-1111-4111-8111-{id:012}");
    let directory = root.join(project).join(format!("session-{id}"));
    fs::create_dir_all(&directory).unwrap();
    let at = (START_SECONDS + stamp) * 1_000;
    let header = json!({
        "type": "session", "version": 4, "id": id, "createdAt": at,
        "cwd": format!("C:/synthetic-dsh/{project}"),
    });
    let event = json!({
        "type": "user/message", "seq": 1, "time": at,
        "data": {
            "id": "user-message", "role": "user", "source": {"kind": "user"},
            "content": [{"type": "text", "text": message}],
        },
    });
    let body = format!("{header}\n{event}\n");
    let mut file = File::create(directory.join("session.v4.jsonl.zstd")).unwrap();
    file.write_all(&zstd::stream::encode_all(body.as_bytes(), 1).unwrap())
        .unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(START_SECONDS + stamp))
        .unwrap();
}

fn brief(config: &Path, cwd: &Path) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .args(["memory_recent", "--config"])
        .arg(config)
        .args([
            "--hook-session-start",
            "--brief",
            "--host",
            "dsh",
            "--now",
            NOW,
            "--utc-offset",
            "+00:00",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"cwd": cwd, "session_id": "current"})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    child.wait_with_output().unwrap()
}

fn brief_text(config: &Path, cwd: &Path) -> String {
    let output = brief(config, cwd);
    assert!(output.status.success(), "automatic brief failed");
    assert!(
        output.stderr.is_empty(),
        "automatic brief emitted a diagnostic: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn mapped_dsh_brief_filters_projects_and_duplicate_ids_before_the_window() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("dsh");
    let local = temp.path().join("local");
    fs::create_dir_all(&local).unwrap();
    let config_path = temp.path().join("recall.json");
    let mut config = json!({
        "version": 3,
        "domain": "default",
        "interpreter": {"kb": {"command": "C:/synthetic-dsh/python.exe"}},
        "sources": [{"source_id": "dsh", "kind": "dsh", "root": root, "enabled": true}],
        "source_order": ["dsh"],
        "telemetry": {"enabled": false},
        "automatic_recall": {"sources": [{
            "source_id": "dsh", "kind": "dsh", "root": root,
            "scope": "mapped", "projects": [{
                "remote_root": "C:/synthetic-dsh/approved", "local_root": local,
            }],
        }]},
    });
    fs::write(&config_path, config.to_string()).unwrap();

    write_session(&root, "approved", 1, 1, "Approved historical marker");
    write_session(&root, "approved", 2, 980, "Approved newer twin marker");
    write_session(&root, "approved", 3, 2, "Approved older twin marker");
    for id in 100..520 {
        write_session(&root, "denied", id, id, "Denied background marker");
    }

    let initial = brief_text(&config_path, &local);
    assert!(initial.contains("Approved historical marker"));
    assert!(initial.contains("Approved newer twin marker"));
    assert!(initial.contains("Approved older twin marker"));
    assert!(!initial.contains("Denied background marker"));

    write_session(&root, "denied", 2, 3, "Denied older twin marker");
    write_session(&root, "denied", 3, 990, "Denied newer twin marker");
    let collided = brief_text(&config_path, &local);
    assert!(collided.contains("Approved historical marker"));
    assert!(!collided.contains("twin marker"));
    assert!(!collided.contains("Denied background marker"));

    config["automatic_recall"]["sources"] = json!([]);
    fs::write(&config_path, config.to_string()).unwrap();
    let revoked = brief(&config_path, &local);
    assert!(revoked.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&revoked.stderr).contains("no authorized automatic recall source")
    );
}
