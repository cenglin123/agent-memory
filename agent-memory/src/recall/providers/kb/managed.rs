//! The Windows installer puts the reader and manifest beside the managed bin directory.
//! The configured project is data. It does not supply arguments, libraries or programs.
use super::*;
use crate::recall::hash::file_sha256_streaming;
use serde::Deserialize;
use std::io::Write;
use std::path::PathBuf;

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    reader_sha256: String,
    python_sha256: String,
    core_sha256: String,
    python: PathBuf,
}

// Check, compile and execute the very same byte buffer. -I -B -S excludes the
// project, the user's Python environment, site hooks and bytecode writes.
const BOOTSTRAP: &str = r#"import sys, hashlib
python_hash, expected, path = sys.argv[1:4]
with open(path, 'rb') as f:
    code = f.read(2097153)
if len(code) > 2097152 or hashlib.sha256(code).hexdigest() != expected:
    raise SystemExit(12)
sys.argv = sys.argv[3:]
exec(compile(code, path, 'exec'), {'__name__': '__main__', '__file__': path})
"#;

fn named(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(name))
}

fn managed_home(exe: &Path) -> Option<&Path> {
    let bin = exe.parent()?;
    let home = bin.parent()?;
    if !cfg!(windows) || !named(bin, "bin") || !named(home, ".agent-memory") {
        return None;
    }
    // Installation layout is authoritative even during repair. Missing
    // artifacts must not switch a newly started client to a vault script.
    Some(home)
}

pub(super) fn installed() -> bool {
    cfg!(windows) && std::env::current_exe().map_or(true, |exe| managed_home(&exe).is_some())
}

fn plain_file(path: &Path, limit: u64) -> Result<PathBuf, &'static str> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("kb_reader_path_invalid");
    }
    for ancestor in path.ancestors() {
        let meta = std::fs::symlink_metadata(ancestor).map_err(|_| "kb_reader_file_unavailable")?;
        if crate::recall::port::reader::is_link_or_reparse(&meta) {
            return Err("kb_reader_link_refused");
        }
        if ancestor == path && (!meta.is_file() || meta.len() == 0 || meta.len() > limit) {
            return Err("kb_reader_file_invalid");
        }
    }
    crate::path_spelling::existing_object(path).map_err(|_| "kb_reader_path_invalid")
}

fn compatible_args(args: &[String]) -> bool {
    let mut tokens = args.iter().map(String::as_str);
    while let Some(arg) = tokens.next() {
        match arg {
            "-I" | "-B" | "-S" | "-Xutf8" => {}
            "-X" if tokens.next() == Some("utf8") => {}
            _ => return false,
        }
    }
    true
}

pub(super) fn prepare(
    source: &SourceConfig,
    configured: &KbInterpreter,
) -> Result<Option<KbInterpreter>, &'static str> {
    let exe = std::env::current_exe().map_err(|_| "kb_reader_core_unavailable")?;
    let Some(home) = managed_home(&exe) else {
        return Ok(None);
    };
    if !compatible_args(&configured.args)
        || !configured.env.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                "PYTHONDONTWRITEBYTECODE" | "PYTHONUTF8" | "HF_HUB_OFFLINE"
            ) && value == "1"
        })
    {
        return Err("kb_reader_interpreter_options_unsupported");
    }
    let directory = home.join("kb-reader");
    let manifest_path = plain_file(&directory.join("manifest.json"), 64 * 1024)?;
    let manifest_file =
        std::fs::File::open(&manifest_path).map_err(|_| "kb_reader_manifest_unavailable")?;
    if !super::notes::singly_linked_file(&manifest_file) {
        return Err("kb_reader_manifest_link_refused");
    }
    let mut bytes = Vec::new();
    manifest_file
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "kb_reader_manifest_unavailable")?;
    if bytes.len() > 65536 {
        return Err("kb_reader_manifest_invalid");
    }
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|_| "kb_reader_manifest_invalid")?;
    if manifest.schema != 1 {
        return Err("kb_reader_manifest_invalid");
    }
    let reader = plain_file(&directory.join("reader.py"), 2 * 1024 * 1024)?;
    let core = plain_file(&exe, 256 * 1024 * 1024)?;
    let python = plain_file(&manifest.python, 256 * 1024 * 1024)?;
    let vault = crate::path_spelling::existing_object(Path::new(&source.root))
        .map_err(|_| "kb_reader_root_unavailable")?;
    for path in [&manifest_path, &reader, &core, &python] {
        if path.starts_with(&vault) {
            return Err("kb_reader_inside_project");
        }
    }
    if plain_file(Path::new(&configured.command), 256 * 1024 * 1024)? != python {
        return Err("kb_reader_interpreter_mismatch");
    }
    for (path, expected) in [
        (&core, &manifest.core_sha256),
        (&python, &manifest.python_sha256),
        (&reader, &manifest.reader_sha256),
    ] {
        if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("kb_reader_hash_mismatch");
        }
        #[cfg(windows)]
        if path == &core && crate::mcp_runtime::McpRuntime::get().is_some() {
            crate::mcp_runtime::kb_core::verify(&core, expected)?;
            continue;
        }
        let digest = file_sha256_streaming(path).map_err(|_| "kb_reader_hash_unavailable")?;
        if !digest.eq_ignore_ascii_case(expected) {
            return Err("kb_reader_hash_mismatch");
        }
    }
    let mut args: Vec<String> = ["-I", "-B", "-S", "-X", "utf8", "-c", BOOTSTRAP]
        .map(str::to_owned)
        .into();
    args.extend([
        // The worker key includes the interpreter digest. A manifest that
        // accepts a new interpreter at the same path cannot reuse its predecessor.
        manifest.python_sha256.to_ascii_lowercase(),
        manifest.reader_sha256.to_ascii_lowercase(),
        reader.to_string_lossy().into_owned(),
        source.source_id.clone(),
    ]);
    Ok(Some(KbInterpreter {
        command: python.to_string_lossy().into_owned(),
        args,
        env: Default::default(),
        timeout_ms: configured.timeout_ms,
    }))
}

pub(super) fn authorize(
    interpreter: &KbInterpreter,
    root: &Path,
    rel_path: &str,
) -> Result<String, &'static str> {
    // A single bounded line fits inside an empty anonymous pipe. Close stdin to
    // finish the request before starting the normal deadline-aware drain.
    let line = serde_json::to_string(&serde_json::json!({"rel_path": rel_path}))
        .map_err(|_| "kb_reference_invalid")?;
    if line.len() > 2048 {
        return Err("kb_reference_path_too_long");
    }
    let deadline = Instant::now() + Duration::from_millis(interpreter.timeout_ms.min(18_000));
    let script = root.join(".meta/scripts/ask.py");
    if crate::mcp_runtime::kb_worker_enabled_for(true) {
        let payload = serde_json::json!({
            "op": "authorize_reference",
            "scope": "notes",
            "rel_path": rel_path,
        });
        use crate::mcp_runtime::{kb_worker_round_trip, KbWarmError};
        match kb_worker_round_trip(
            &script,
            &interpreter.command,
            &interpreter.args,
            &interpreter.env,
            payload,
            deadline.saturating_duration_since(Instant::now()),
        ) {
            Some(Ok(reply)) => return authorized_hash(reply.exit_code, &reply.envelope),
            Some(Err(KbWarmError::Timeout)) => return Err("kb_reference_authorization_timeout"),
            Some(Err(KbWarmError::Fallback)) | None => {}
        }
    }
    if Instant::now() >= deadline {
        return Err("kb_reference_authorization_timeout");
    }
    let slots = try_reserve_reader_slots_until(deadline).ok_or("kb_reference_reader_busy")?;
    let mut cmd = Command::new(&interpreter.command);
    cmd.args(&interpreter.args)
        .arg(&script)
        .arg("--authorize-reference")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, mut job) =
        ProcessTreeJob::spawn_in_job(&mut cmd).map_err(|_| "kb_reference_reader_unavailable")?;
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut pipe| writeln!(pipe, "{line}").is_ok());
    if !wrote {
        job.kill_tree();
        let _ = child.kill();
        let _ = child.wait();
        return Err("kb_reference_write_failed");
    }
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(1) as u64;
    let run = run_with_job_reserved(child, remaining, job, Some(slots));
    if run.timed_out {
        return Err("kb_reference_authorization_timeout");
    }
    let reply =
        parse_envelope(&run.stdout).map_err(|_| "kb_reference_authorization_unavailable")?;
    authorized_hash(run.status.unwrap_or(-1), &reply)
}

fn authorized_hash(exit_code: i32, reply: &Value) -> Result<String, &'static str> {
    if exit_code != 0 || reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("kb_reference_not_authorized");
    }
    reply
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or("kb_reference_authorization_invalid")
}
