//! Real directory-list denial, strictly under each synthetic config root.
mod support;

use agent_memory::recall::{
    config::load_config,
    fulltext::{build::index_all, digest::source_digest},
};
use serde_json::json;
use std::{fs, path::Path};

#[cfg(windows)]
fn deny_listing(path: &Path) -> Option<impl Drop + '_> {
    struct Restore<'a>(&'a Path);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls")
                .arg(self.0)
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
    }
    let ok = std::process::Command::new("icacls")
        .arg(path)
        .args(["/deny", "*S-1-1-0:(RD)"])
        .output()
        .ok()?
        .status
        .success();
    let guard = Restore(path);
    (ok && fs::read_dir(path).is_err()).then_some(guard)
}

#[cfg(unix)]
fn deny_listing(path: &Path) -> Option<impl Drop + '_> {
    use std::os::unix::fs::PermissionsExt;
    struct Restore<'a>(&'a Path, fs::Permissions);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, self.1.clone());
        }
    }
    let guard = Restore(path, fs::metadata(path).ok()?.permissions());
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).ok()?;
    fs::read_dir(path).is_err().then_some(guard)
}

const ID: &str = "11111111-1111-4111-8111-111111111111";
const CLOCK: &str = "2026-10-31T10:00:30Z";

#[test]
fn partial_walk_cannot_publish_deletions_and_a_retry_recovers() {
    let env = support::TestEnv::new();
    for kind in ["claude_code", "workbuddy", "codex"] {
        let root = env.root(kind);
        let cache = env.root(&format!("{kind}-cache"));
        let (project, nested, carrier, rows) = match kind {
            "codex" => {
                let project = root.join("sessions/2026");
                let nested = project.join("03/06");
                let file = nested.join(format!("rollout-2026-03-06T21-50-12-{ID}.jsonl"));
                (
                    project,
                    nested,
                    file,
                    vec![support::codex_meta(ID), support::codex_user("synthetic")],
                )
            }
            _ => {
                let project = root.join("fixture");
                let nested = project.join(ID).join("subagents");
                let path = nested.join("agent-fixture.jsonl");
                let record = if kind == "workbuddy" {
                    json!({"id":"x","timestamp":1792311111000_i64,"type":"message",
                        "role":"user","content":[{"type":"text","text":"synthetic"}],"sessionId":ID})
                } else {
                    json!({"type":"user","message":{"role":"user","content":"synthetic"},
                        "sessionId":ID,"timestamp":CLOCK,"uuid":"one"})
                };
                (project, nested, path, vec![record.to_string()])
            }
        };
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            &carrier,
            rows.into_iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let config = env.write_config(&json!({
            "version":2, "source_order":["fixture"], "domain":"default",
            "sources":[{"source_id":"fixture","kind":kind,"root":root,"enabled":true}],
            "interpreter":{"kb":{"command":"C:/unused/python.exe"}},
            "telemetry":{"enabled":false},"cache_root":cache,
        }));
        let cfg = load_config(&config).unwrap();
        let report = &index_all(&cfg, None, false).unwrap()[0];
        assert_eq!(report.rows, 1, "{kind}: {report:?}");
        let before = source_digest(&cfg, &cfg.sources[0]);
        for dir in [&project, &nested] {
            let Some(guard) = deny_listing(dir) else {
                eprintln!("directory-list denial unavailable on this host");
                continue;
            };
            for rebuild in [false, true] {
                let failed = &index_all(&cfg, None, rebuild).unwrap()[0];
                assert_eq!(failed.status, "unavailable", "{kind}: {failed:?}");
                assert!(failed
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("cannot be enumerated")));
                assert_eq!(
                    source_digest(&cfg, &cfg.sources[0]).doc_keys,
                    before.doc_keys
                );
            }
            drop(guard);
            let recovered = &index_all(&cfg, None, false).unwrap()[0];
            assert_eq!(recovered.rows, 1, "{kind}: {recovered:?}");
            assert_eq!(
                source_digest(&cfg, &cfg.sources[0]).doc_keys,
                before.doc_keys
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
            unsafe extern "system" {
                fn SetFileAttributesW(name: *const u16, attr: u32) -> i32;
            }
            let wide: Vec<u16> = carrier.as_os_str().encode_wide().chain([0]).collect();
            let original = fs::symlink_metadata(&carrier).unwrap().file_attributes();
            assert_ne!(
                unsafe { SetFileAttributesW(wide.as_ptr(), original | 0x1000) },
                0
            );
            let failed = index_all(&cfg, None, false).unwrap();
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), original) }, 0);
            assert_eq!(failed[0].status, "unavailable", "{kind}: {failed:?}");
            assert!(failed[0]
                .error
                .as_deref()
                .unwrap()
                .contains("offline transcript"));
            assert_eq!(
                source_digest(&cfg, &cfg.sources[0]).doc_keys,
                before.doc_keys
            );
            assert_eq!(index_all(&cfg, None, false).unwrap()[0].rows, 1);
        }
        fs::remove_file(&carrier).unwrap();
        let deleted = &index_all(&cfg, None, false).unwrap()[0];
        assert_eq!(deleted.rows, 0, "{kind}: {deleted:?}");
        assert_eq!(deleted.removed, 1, "{kind}: {deleted:?}");
    }
}
