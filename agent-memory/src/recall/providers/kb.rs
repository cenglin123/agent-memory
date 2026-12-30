//! KB provider. Standalone installations use the configured interpreter and
//! `<kb.root>/.meta/scripts/ask.py --json`. A managed Windows installation
//! binds the configured interpreter to the installed reader manifest. There
//! the project script path identifies the vault and the installed reader
//! performs the query. Both transports preserve the provider's native order.
//!
//! S5.1: an explicit `mode:"exact"` request on a KB source appends `--bm25`
//! to the child call and filters the returned rows here — a row survives only
//! when its `chunk_text` contains every query term (same `tokenize` terms,
//! same ASCII-only `fold_ascii` matching as the lexical scan). The child stays
//! the retrieval authority; no BM25 logic is duplicated.
//!
//! `ask.py` only returns `path/score/chunk_index/chunk_text?`; the whole-byte
//! unique match that produces `text_range` happens here (never in Python).

use crate::recall::budget::Budget;
use crate::recall::config::{KbInterpreter, SourceConfig};
use crate::recall::contract::{
    codes, kb_hard_timeout_ms_with, rank_basis_for_mode, score_kind_for_mode, status,
    status_for_code, WarningEntry, KB_CONTRACT_VERSION, WARN_GRAPH_FALLBACK, WARN_RERANK_TIMEOUT,
    WARN_RERANK_UNAVAILABLE,
};
use crate::recall::hash::{root_sha256, sha256_hex, TextRange};
use crate::recall::providers::{SourceHit, SourceOutcome};
use crate::recall::refs::{Fingerprint, HitRef, Locator};
use crate::recall::snapshot::Window;
use crate::recall::text::truncate_utf8;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod managed;
mod notes;

use notes::note_bytes;
pub(crate) use notes::{authorized_note, single_note_handle};

pub(crate) fn refuse_strict_snapshot() -> bool {
    managed::installed()
}

/// Per-file ceiling for the chunk-match readback (bounded, never a full dump).
const MAX_KB_NOTE_BYTES: u64 = 64 * 1024 * 1024;
const POLL_INTERVAL_MS: u64 = 10;

/// Kill-on-close job (Windows) or process group (Unix) for the interpreter's
/// whole process tree.
///
/// Grandchildren inherit the child's stdout/stderr pipes; after a hard timeout
/// kills only the direct child, any surviving grandchild keeps the pipes open
/// and the reader threads below block in `join()` forever. On Windows, binding
/// the suspended child to a job object whose only handle carries
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` before resuming turns handle close into
/// an unconditional tree kill (strictly `kernel32.dll`, zero GUI/ntdll DLLs —
/// INV-B3). On Unix, placing the child in its own process group (`process_group(0)`)
/// and sending `SIGKILL` to `-pgid` kills the entire tree.
pub(crate) struct ProcessTreeJob {
    #[cfg(windows)]
    handle: usize,
    #[cfg(unix)]
    pgid: u32,
    #[cfg(not(any(windows, unix)))]
    _unused: (),
}

#[cfg(windows)]
mod win32_job {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    type Handle = isize;

    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    #[cfg(not(am_main_thread_handle))]
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    #[cfg(not(am_main_thread_handle))]
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: Handle = -1;

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_transfer: u64,
        write_transfer: u64,
        other_transfer: u64,
        read_operation: u64,
        write_operation: u64,
        other_operation: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[cfg(not(am_main_thread_handle))]
    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut std::ffi::c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: i32,
            information: *mut ExtendedLimitInformation,
            size: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        #[cfg(not(am_main_thread_handle))]
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        #[cfg(not(am_main_thread_handle))]
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        #[cfg(not(am_main_thread_handle))]
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        #[cfg(not(am_main_thread_handle))]
        fn OpenThread(desired_access: u32, inherit_handle: i32, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    fn bind_raw_process(process: Handle) -> usize {
        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if job == 0 || job == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut limits = ExtendedLimitInformation {
            basic: BasicLimitInformation {
                per_process_user_time_limit: 0,
                per_job_user_time_limit: 0,
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                minimum_working_set_size: 0,
                maximum_working_set_size: 0,
                active_process_limit: 0,
                affinity: 0,
                priority_class: 0,
                scheduling_class: 0,
            },
            io: IoCounters {
                read_transfer: 0,
                write_transfer: 0,
                other_transfer: 0,
                read_operation: 0,
                write_operation: 0,
                other_operation: 0,
            },
            process_memory_limit: 0,
            job_memory_limit: 0,
            peak_process_memory_used: 0,
            peak_job_memory_used: 0,
        };
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &mut limits,
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            )
        } != 0
            && unsafe { AssignProcessToJobObject(job, process) } != 0;
        if ok {
            job as usize
        } else {
            unsafe { CloseHandle(job) };
            0
        }
    }

    /// Arm a kill-on-close job and move `child` into it. Returns `0` when the
    /// job could not be set up (the caller then behaves as before).
    pub(super) fn bind(child: &Child) -> usize {
        bind_raw_process(child.as_raw_handle() as Handle)
    }

    #[cfg(am_main_thread_handle)]
    fn resume_main_thread(child: &Child) -> std::io::Result<()> {
        use std::os::windows::process::ChildExt;

        let main = child.main_thread_handle();
        // SAFETY: the process owns this borrowed primary-thread handle until
        // Child is dropped. The job is already bound. Do not close the handle
        // or resume any other thread, including one suspended by a debugger.
        let prior = unsafe { ResumeThread(main.as_raw_handle() as Handle) };
        match prior {
            1 => Ok(()),
            u32::MAX => Err(std::io::Error::last_os_error()),
            _ => Err(std::io::Error::other("unexpected child suspend count")),
        }
    }

    #[cfg(not(am_main_thread_handle))]
    fn resume_main_thread(child: &Child) -> std::io::Result<()> {
        let pid = child.id();
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == 0 || snap == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            ..Default::default()
        };
        let mut resumed = 0usize;
        let mut first_err: Option<std::io::Error> = None;
        let mut ok = unsafe { Thread32First(snap, &mut entry) } != 0;
        while ok {
            if entry.th32_owner_process_id == pid {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if thread == 0 || thread == INVALID_HANDLE_VALUE {
                    if first_err.is_none() {
                        first_err = Some(std::io::Error::last_os_error());
                    }
                } else {
                    let prev = unsafe { ResumeThread(thread) };
                    unsafe { CloseHandle(thread) };
                    if prev == u32::MAX {
                        if first_err.is_none() {
                            first_err = Some(std::io::Error::last_os_error());
                        }
                    } else {
                        resumed += 1;
                    }
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            ok = unsafe { Thread32Next(snap, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snap) };
        if resumed > 0 {
            Ok(())
        } else {
            Err(first_err.unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "failed to find suspended main thread for child process",
                )
            }))
        }
    }

    /// Spawn `cmd` suspended, assign to a kill-on-close Job Object BEFORE the
    /// child executes a single instruction, and then resume its main thread.
    /// Kills the suspended child immediately on any failure (`FIN-F09`).
    pub(super) fn spawn_in_job(cmd: &mut Command) -> std::io::Result<(Child, usize)> {
        spawn_with(cmd, bind, resume_main_thread)
    }

    fn spawn_with(
        cmd: &mut Command,
        bind_child: impl FnOnce(&Child) -> usize,
        resume: impl FnOnce(&Child) -> std::io::Result<()>,
    ) -> std::io::Result<(Child, usize)> {
        cmd.creation_flags(CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        let job = bind_child(&child);
        if job == 0 {
            super::stop_child(&mut child);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "failed to bind suspended child process to job object",
            ));
        }
        if let Err(err) = resume(&child) {
            kill_tree(job);
            super::stop_child(&mut child);
            return Err(err);
        }
        Ok((child, job))
    }

    /// Return as soon as the owned process signals. Child::try_wait still
    /// determines its actual status. Never perform an unbounded native wait.
    pub(super) fn wait_for_signal(child: &Child, millis: u32) -> bool {
        // SAFETY: Child keeps the process handle alive for this call.
        let status = unsafe { WaitForSingleObject(child.as_raw_handle() as Handle, millis) };
        matches!(status, 0 | 258) // WAIT_OBJECT_0 or WAIT_TIMEOUT
    }

    #[test]
    fn startup_failures_terminate_the_suspended_child() {
        use std::os::windows::io::AsHandle;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        for fail_on_bind in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let mut command = Command::new("cmd.exe");
            command
                .current_dir(root.path())
                .args(["/D", "/C", "echo ran>unexpected.txt"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut handle = None;
            let mut called = false;
            let started = Instant::now();
            let result = spawn_with(
                &mut command,
                |child| {
                    handle = Some(child.as_handle().try_clone_to_owned().unwrap());
                    if fail_on_bind {
                        0
                    } else {
                        bind(child)
                    }
                },
                |_| {
                    called = true;
                    Err(std::io::Error::other("test failure before resume"))
                },
            );
            assert!(result.is_err());
            assert_ne!(called, fail_on_bind);
            let owned = handle.expect("created process handle");
            // SAFETY: waiting on our own duplicate. It cannot refer to a re-used PID.
            let exit = unsafe { WaitForSingleObject(owned.as_raw_handle() as Handle, 1000) };
            assert_eq!(exit, 0, "failed child still running");
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(!root.path().join("unexpected.txt").exists());
        }
    }

    /// Close the job handle: with `KILL_ON_JOB_CLOSE` armed this kills every
    /// process still in the tree, unblocking the inherited stdout/stderr pipes.
    pub(super) fn kill_tree(handle: usize) {
        if handle != 0 {
            unsafe { CloseHandle(handle as Handle) };
        }
    }
}

impl ProcessTreeJob {
    pub(crate) fn bind(child: &Child) -> ProcessTreeJob {
        #[cfg(windows)]
        {
            ProcessTreeJob {
                handle: win32_job::bind(child),
            }
        }
        #[cfg(unix)]
        {
            let _ = child;
            ProcessTreeJob { pgid: 0 }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = child;
            ProcessTreeJob { _unused: () }
        }
    }

    pub(crate) fn spawn_in_job(cmd: &mut Command) -> std::io::Result<(Child, ProcessTreeJob)> {
        #[cfg(windows)]
        {
            let (child, handle) = win32_job::spawn_in_job(cmd)?;
            Ok((child, ProcessTreeJob { handle }))
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            let child = cmd.spawn()?;
            let pgid = child.id();
            Ok((child, ProcessTreeJob { pgid }))
        }
        #[cfg(not(any(windows, unix)))]
        {
            let child = cmd.spawn()?;
            Ok((child, ProcessTreeJob { _unused: () }))
        }
    }

    /// Disarm Unix PGID signalling after the group leader has been reaped so
    /// a later `kill_tree` / `Drop` can never signal a recycled numeric PGID
    /// (`FIN-F09`). Windows Jobs are kernel handles that cannot be recycled.
    pub(crate) fn disarm_reaped_unix_pgid(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = 0;
        }
    }

    pub(crate) fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            win32_job::kill_tree(self.handle);
            self.handle = 0;
        }
        #[cfg(unix)]
        {
            if self.pgid != 0 {
                extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                const SIGKILL: i32 = 9;
                unsafe {
                    kill(-(self.pgid as i32), SIGKILL);
                }
                self.pgid = 0;
            }
        }
    }
}

impl Drop for ProcessTreeJob {
    fn drop(&mut self) {
        // Also covers the success path: an interpreter that left a lingering
        // grandchild behind must not keep the pipes (and this process) alive.
        // On Windows the job close kills every process in the job; on Unix the
        // group kill only fires while the PGID is still armed — a disarmed job
        // (the wait-failure path) stays silent by design (`FIN-F09`).
        self.kill_tree();
    }
}

/// Fixed `ask.py` exit-code → recall code/status table (§3.3). Exported so the
/// documentation-binding test can assert it instead of restating literals.
pub const ASK_EXIT_TABLE: [(i32, &str, &str); 4] = [
    (
        crate::recall::contract::ASK_EXIT_LOCAL_UNAVAILABLE,
        codes::DB_UNAVAILABLE,
        status::UNAVAILABLE,
    ),
    (
        crate::recall::contract::ASK_EXIT_PROFILE_MISMATCH,
        codes::SCHEMA_UNSUPPORTED,
        status::UNSUPPORTED,
    ),
    (
        crate::recall::contract::ASK_EXIT_REMOTE_AUTH_REQUIRED,
        codes::KB_QUERY_FAILED,
        status::ERROR,
    ),
    (2, codes::KB_QUERY_FAILED, status::ERROR),
];

/// Arguments for one KB search.
pub struct KbRequest<'a> {
    pub source: &'a SourceConfig,
    pub interpreter: &'a KbInterpreter,
    pub query: &'a str,
    pub budget: &'a Budget,
    pub snippet_bytes: usize,
    /// Directory that actually contains `.meta/scripts/ask.py`: the configured
    /// root, or a strict-snapshot copy of it.
    pub read_root: &'a Path,
    /// `false` for a throwaway snapshot: originals are never opened, so there
    /// is no observed-root window to report.
    pub observe_root: bool,
    /// S5.1: `Some(terms)` only for an explicit `mode:"exact"` request. The
    /// child call gains `--bm25` and returned rows are filtered to those whose
    /// `chunk_text` carries every term. `None` keeps the dense/hybrid call.
    pub exact_terms: Option<&'a [String]>,
    /// Stage 7 §C: `Some(triple)` only on the `eval-recall` path. The child
    /// call gains `--decay <triple>`, so the knowledge base's wall-clock time
    /// decay is frozen for a reproducible comparison. Never set by
    /// `memory_search`.
    pub frozen_decay: Option<&'a str>,
}

/// `ask.py` exit code with an envelope in hand.
pub fn map_ask_exit(exit_code: i32) -> (&'static str, &'static str) {
    ASK_EXIT_TABLE
        .iter()
        .find(|(code, _, _)| *code == exit_code)
        .map(|(_, recall_code, recall_status)| (*recall_code, *recall_status))
        .unwrap_or((codes::KB_QUERY_FAILED, status::ERROR))
}

pub fn search(request: &KbRequest<'_>) -> SourceOutcome {
    let window = if request.observe_root {
        Some(Window::open(request.read_root))
    } else {
        None
    };
    let mut outcome = run(request);
    if let Some(window) = window {
        let (side_effects, violations) = window.close();
        outcome.side_effects = side_effects;
        if !violations.is_empty() {
            outcome.violations = violations;
            outcome.status = status::ERROR;
            outcome.error_message = Some(
                "observed root changed outside the C-level runtime artifacts: \
                 known A/B path touched"
                    .to_string(),
            );
        }
    }
    outcome
}

fn failure(
    source: &SourceConfig,
    code: &'static str,
    reason: &str,
    message: String,
) -> SourceOutcome {
    let mut detail = Map::new();
    detail.insert("reason".into(), Value::String(reason.to_string()));
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_for_code(code),
        code: Some(code),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(message),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

/// The frozen hard-timeout envelope, shared by the single-shot and warm paths.
fn kb_timeout_outcome(source: &SourceConfig, started: Instant, timeout_ms: u64) -> SourceOutcome {
    let mut detail = Map::new();
    detail.insert("code".into(), Value::String(codes::KB_TIMEOUT.to_string()));
    detail.insert(
        "reason".into(),
        Value::String("kb_hard_timeout".to_string()),
    );
    detail.insert(
        "budget".into(),
        serde_json::json!({
            "reason": codes::BUDGET_TIME,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timeout_ms": timeout_ms,
            "truncated": true,
            // Not a rate limit: the child is warm on the second call, so an
            // immediate retry is allowed.
            "retryable": true,
            "retry_after_ms": 0,
        }),
    );
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status::TRUNCATED,
        code: Some(codes::KB_TIMEOUT),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(format!(
            "KB subprocess exceeded its {timeout_ms} ms hard timeout and was killed; \
             retry once immediately (the child's index is warm after a cold start), \
             or raise interpreter.kb.timeout_ms / budget.max_elapsed_ms_per_source"
        )),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

fn run(request: &KbRequest<'_>) -> SourceOutcome {
    let source = request.source;
    let started = Instant::now();
    let script = request
        .read_root
        .join(".meta")
        .join("scripts")
        .join("ask.py");
    let managed = match managed::prepare(source, request.interpreter) {
        Ok(value) => value,
        Err(reason) => return failure(
            source,
            codes::DB_UNAVAILABLE,
            reason,
            "The installed KB reader could not be verified. Repair the reader in the setup wizard."
                .into(),
        ),
    };
    let interpreter = managed.as_ref().unwrap_or(request.interpreter);
    if managed.is_none() && !script.is_file() {
        return failure(
            source,
            codes::SOURCE_ROOT_INVALID,
            "ask_script_missing",
            format!(
                "ask.py is not located inside the KB root: {}",
                script.display()
            ),
        );
    }
    // Share ONE total per-source deadline across the warm worker attempt AND
    // any single-shot fallback so a warm failure can never restart the budget
    // (`FIN-F08`).
    let timeout_ms = kb_hard_timeout_ms_with(
        request.budget.max_elapsed_ms_per_source,
        request.interpreter.timeout_ms,
    );
    let total_deadline = started + Duration::from_millis(timeout_ms.max(1));

    // Only a verified managed reader can run warm without opt-in. Skip under
    // `--strict-snapshot` (`!observe_root`) and `--eval` (`frozen_decay`), and
    // every failure or non-ok envelope without an explicit exit code falls back
    // cleanly to the single-shot path (`W2-1-P1-8`, `INV-C3`/`INV-C6`).
    if request.observe_root
        && request.frozen_decay.is_none()
        && crate::mcp_runtime::kb_worker_enabled_for(managed.is_some())
    {
        let mode = if request.exact_terms.is_some() {
            "bm25"
        } else {
            "dense"
        };
        let mut payload = serde_json::json!({
            "query": request.query,
            "top": request.budget.kb_top_k,
            "mode": mode,
        });
        if managed.is_some() {
            payload["scope"] = Value::from("notes");
        }
        match crate::mcp_runtime::kb_worker_round_trip(
            &script,
            &interpreter.command,
            &interpreter.args,
            &interpreter.env,
            payload,
            total_deadline.saturating_duration_since(Instant::now()),
        ) {
            Some(Ok(crate::mcp_runtime::KbWarmResponse {
                exit_code,
                envelope,
            })) => {
                if exit_code != 0 {
                    return map_child_failure(
                        source,
                        exit_code,
                        Some(&envelope),
                        "ask.py exited non-zero".to_string(),
                    );
                }
                return finish_envelope(request, envelope, exit_code, managed.is_some());
            }
            Some(Err(crate::mcp_runtime::KbWarmError::Timeout)) => {
                return kb_timeout_outcome(source, started, timeout_ms);
            }
            Some(Err(crate::mcp_runtime::KbWarmError::Fallback)) | None => {}
        }
    }
    let remaining_for_cold = total_deadline.saturating_duration_since(Instant::now());
    if remaining_for_cold.is_zero() {
        return kb_timeout_outcome(source, started, timeout_ms);
    }
    let remaining_ms = (remaining_for_cold.as_millis() as u64).max(1);
    let wait_cap_ms = (remaining_ms / 2).clamp(1, 5_000);
    let slot_deadline = (started + Duration::from_millis(wait_cap_ms)).min(total_deadline);
    // Atomically reserve 2 reader slots (stdout + stderr) BEFORE spawning the
    // child so neither sequential calls near the ceiling nor concurrent callers
    // can ever overshoot `MAX_OUTSTANDING_ORPHAN_READERS`. Reclaims idle warm
    // workers or waits up to `slot_deadline` before failing (`FIN-F08`).
    let Some(reservation) = try_reserve_reader_slots_until(slot_deadline) else {
        return failure(
            source,
            codes::KB_TIMEOUT,
            "kb_helper_reader_limit",
            "kb helper reader limit reached: active or detached KB pipe readers are at capacity; \
             retry after they exit"
                .to_string(),
        );
    };

    let args = build_args(
        &interpreter.args,
        &script,
        request.budget.kb_top_k,
        request.query,
        request.exact_terms.is_some(),
        request.frozen_decay,
    );
    let mut cmd = Command::new(&interpreter.command);
    cmd.args(&args)
        .envs(&interpreter.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (child, job) = match ProcessTreeJob::spawn_in_job(&mut cmd) {
        Ok(pair) => pair,
        Err(err) => {
            return failure(
                source,
                codes::DB_UNAVAILABLE,
                "interpreter_spawn_failed",
                format!("KB interpreter cannot be started: {err}"),
            )
        }
    };
    let remaining_ms = total_deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(1) as u64;
    let run = run_with_job_reserved(child, remaining_ms, job, Some(reservation));

    if run.timed_out {
        return kb_timeout_outcome(source, started, timeout_ms);
    }

    let exit_code = run.status.unwrap_or(-1);
    let envelope = match parse_envelope(&run.stdout) {
        Ok(envelope) => envelope,
        Err(ParseProblem::Empty) if exit_code == 2 => {
            // `--json` is not recognised by the installed ask.py (argparse
            // rejects it and prints nothing on stdout).
            let mut detail = Map::new();
            detail.insert(
                "reason".into(),
                Value::String("ask_json_unsupported".to_string()),
            );
            return SourceOutcome {
                source_id: source.source_id.clone(),
                status: status::UNSUPPORTED,
                code: Some(codes::KB_CONTRACT_UNSUPPORTED),
                detail: Some(Value::Object(detail)),
                hits: Vec::new(),
                warnings: Vec::new(),
                error_message: Some(
                    "ask.py exited 2 without a JSON document: --json is not supported".into(),
                ),
                side_effects: Vec::new(),
                violations: Vec::new(),
            };
        }
        Err(ParseProblem::Empty) => {
            return map_child_failure(
                source,
                exit_code,
                None,
                "ask.py produced no JSON document on stdout".to_string(),
            )
        }
        Err(ParseProblem::Invalid | ParseProblem::Multiple) => {
            return map_child_failure(
                source,
                exit_code,
                None,
                "ask.py stdout is not exactly one JSON document".to_string(),
            )
        }
    };

    if exit_code != 0 {
        return map_child_failure(
            source,
            exit_code,
            Some(&envelope),
            "ask.py exited non-zero".to_string(),
        );
    }

    finish_envelope(request, envelope, exit_code, managed.is_some())
}

/// Turn one successful `ask.py` envelope into a `SourceOutcome`. Shared by the
/// single-shot child and the warm worker so both transports enforce the same
/// `KB_CONTRACT_VERSION`, vault-root identity and hit-resolution rules.
fn finish_envelope(
    request: &KbRequest<'_>,
    envelope: Value,
    exit_code: i32,
    managed: bool,
) -> SourceOutcome {
    let source = request.source;
    let observed_version = envelope.get("contract_version").and_then(Value::as_u64);
    if observed_version != Some(KB_CONTRACT_VERSION as u64) {
        // The frozen `detail` key set has no `required`/`observed` pair, so the
        // contract information is carried by `reason` plus the observed version
        // echo (§3.3 / F9 decision).
        let observed_label = observed_version
            .map(|value| value.to_string())
            .unwrap_or_else(|| "missing".to_string());
        let mut detail = Map::new();
        detail.insert(
            "kb_contract_version".into(),
            observed_version.map(Value::from).unwrap_or(Value::Null),
        );
        detail.insert(
            "reason".into(),
            Value::String(format!(
                "contract_version_required_{KB_CONTRACT_VERSION}_observed_{observed_label}"
            )),
        );
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::UNSUPPORTED,
            code: Some(codes::KB_CONTRACT_UNSUPPORTED),
            detail: Some(Value::Object(detail)),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(format!(
                "KB envelope contract_version must be {KB_CONTRACT_VERSION}, observed {observed_version:?}"
            )),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    }

    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        return map_child_failure(
            source,
            exit_code,
            Some(&envelope),
            "ask.py reported ok:false with exit code 0".to_string(),
        );
    }

    let vault_root = envelope
        .get("vault_root")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let expected_root = request.read_root.to_string_lossy().to_string();
    if normalize_root_string(vault_root) != normalize_root_string(&expected_root) {
        return failure(
            source,
            codes::KB_ROOT_MISMATCH,
            "vault_root",
            format!(
                "KB reported vault_root {vault_root:?} but the configured root is {expected_root:?}"
            ),
        );
    }

    let detail_value = envelope.get("detail").cloned().unwrap_or(Value::Null);
    let mode = detail_value
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (Some(score_kind), Some(rank_basis)) =
        (score_kind_for_mode(&mode), rank_basis_for_mode(&mode))
    else {
        let mut detail = Map::new();
        detail.insert(
            "reason".into(),
            Value::String("ask_mode_invalid".to_string()),
        );
        return SourceOutcome {
            source_id: source.source_id.clone(),
            status: status::ERROR,
            code: Some(codes::KB_QUERY_FAILED),
            detail: Some(Value::Object(detail)),
            hits: Vec::new(),
            warnings: Vec::new(),
            error_message: Some(
                "KB envelope detail.mode is missing or outside dense|hybrid|rerank|bm25".into(),
            ),
            side_effects: Vec::new(),
            violations: Vec::new(),
        };
    };

    let extended = managed
        || ["backend", "scope", "coverage", "reason", "next", "degraded"]
            .iter()
            .any(|k| detail_value.get(k).is_some());
    if extended && detail_value.get("scope").and_then(Value::as_str) != Some("notes") {
        return failure(
            source,
            codes::KB_QUERY_FAILED,
            "kb_notes_scope_unconfirmed",
            "The KB reader did not confirm notes scope.".into(),
        );
    }
    let mut warnings = Vec::new();
    // Version 1 legacy used the top-level flag specifically for rerank.
    if !extended && envelope.get("degraded").and_then(Value::as_bool) == Some(true) {
        warnings.push(WarningEntry {
            scope: "source",
            source_id: Some(source.source_id.clone()),
            hit_id: None,
            code: WARN_RERANK_UNAVAILABLE,
            detail: None,
        });
    }
    if detail_value
        .get("rerank")
        .and_then(|rerank| rerank.get("skipped"))
        .and_then(Value::as_str)
        == Some("timeout")
    {
        warnings.push(WarningEntry {
            scope: "source",
            source_id: Some(source.source_id.clone()),
            hit_id: None,
            code: WARN_RERANK_TIMEOUT,
            detail: detail_value.get("rerank").cloned(),
        });
    }
    if detail_value.get("graph_fallback").and_then(Value::as_bool) == Some(true) {
        warnings.push(WarningEntry {
            scope: "source",
            source_id: Some(source.source_id.clone()),
            hit_id: None,
            code: WARN_GRAPH_FALLBACK,
            detail: None,
        });
    }

    let root_sha = root_sha256(&source.root);
    let mut hits = Vec::new();
    let mut unresolved = 0u64;
    let mut filtered = 0;
    let Some(rows) = envelope.get("results").and_then(Value::as_array) else {
        return failure(
            source,
            codes::KB_QUERY_FAILED,
            "kb_results_invalid",
            "KB results must be an array.".into(),
        );
    };
    for row in rows {
        if let Some(terms) = request.exact_terms {
            if !row_carries_all_terms(row, terms) {
                // S5.1 whole-term gate: the child's BM25 recall may return
                // candidates that only match part of the query. Rows dropped
                // here are a filter decision, not a resolution failure.
                filtered += 1;
                continue;
            }
        }
        match build_hit(source, &root_sha, request, row, score_kind, rank_basis) {
            Some(hit) => hits.push(hit),
            None => unresolved += 1,
        }
    }

    let mut detail = Map::new();
    let mut coverage = reader_detail(&detail_value);
    let complete = coverage.get("coverage").and_then(Value::as_str) == Some("complete");
    let incomplete = extended && !complete;
    if let Some(degraded) = envelope.get("degraded").and_then(Value::as_bool) {
        if !coverage.contains_key("degraded") {
            coverage.insert("degraded".into(), degraded.into());
        }
    }
    if filtered > 0 {
        coverage.insert("exact_filtered".into(), Value::from(filtered));
    }
    if !coverage.contains_key("coverage") {
        coverage.insert("coverage".into(), Value::from("unknown"));
    }
    let reason = coverage
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    detail.insert("coverage".into(), Value::Object(coverage));
    if let Some(reason) = &reason {
        detail.insert("reason".into(), Value::from(reason.clone()));
    }
    detail.insert(
        "kb_contract_version".into(),
        Value::from(KB_CONTRACT_VERSION),
    );
    if let Some(escalated) = detail_value.get("escalated") {
        let items = escalated.as_array().cloned().unwrap_or_default();
        if !items.is_empty() {
            detail.insert("escalated".into(), Value::Array(items));
        }
    }
    if unresolved > 0 {
        detail.insert("CONTENT_UNRESOLVED".into(), Value::from(unresolved));
    }

    let (status_value, code, message) = if unresolved > 0 {
        (
            status::PARTIAL,
            Some(codes::CONTENT_UNRESOLVED),
            Some(format!(
                "{unresolved} KB hit(s) could not be resolved to a unique text range"
            )),
        )
    } else if incomplete {
        if reason.is_none() {
            detail.insert("reason".into(), Value::from("kb_coverage_incomplete"));
        }
        (
            status::PARTIAL,
            Some(codes::KB_QUERY_FAILED),
            Some("KB search coverage is incomplete.".into()),
        )
    } else if hits.is_empty() {
        detail.entry("reason").or_insert_with(|| {
            Value::from(if filtered > 0 {
                "exact_terms_filtered"
            } else {
                "no_match"
            })
        });
        (status::EMPTY, None, None)
    } else {
        (status::OK, None, None)
    };

    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code,
        detail: Some(Value::Object(detail)),
        hits,
        warnings,
        error_message: message,
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

/// Keep the existing top-level v1 detail keys. Only bounded diagnostic labels
/// and a short recovery instruction enter the provider-specific coverage object.
fn reader_detail(input: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for key in ["backend", "mode", "scope", "reason", "next"] {
        if let Some(s) = input
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 200 && !s.chars().any(char::is_control))
        {
            out.insert(key.to_owned(), Value::from(s));
        }
    }
    if let Some(s @ ("complete" | "partial")) = input.get("coverage").and_then(Value::as_str) {
        out.insert("coverage".into(), Value::from(s));
    }
    if let Some(b) = input.get("degraded").and_then(Value::as_bool) {
        out.insert("degraded".into(), Value::from(b));
    }
    out
}

fn build_hit(
    source: &SourceConfig,
    root_sha: &str,
    request: &KbRequest<'_>,
    row: &Value,
    score_kind: &'static str,
    rank_basis: &'static str,
) -> Option<SourceHit> {
    let path = row.get("path")?.as_str()?;
    let rel_path = normalize_rel_path(path)?;
    let chunk_index = row.get("chunk_index").and_then(Value::as_u64)?;
    let chunk_text = row.get("chunk_text")?.as_str()?;
    if chunk_text.is_empty() {
        return None;
    }
    let score = row.get("score").and_then(Value::as_f64);

    let bytes = note_bytes(request.read_root, &rel_path)?;
    let offset = unique_match(&bytes, chunk_text.as_bytes())?;
    let range = TextRange::from_span(&bytes, offset, offset + chunk_text.len());
    // The hash comes from the bytes already in hand; re-streaming the same file
    // would read it twice for one hit.
    let file_sha = Some(sha256_hex(&bytes));
    let (snippet, truncated) = truncate_utf8(chunk_text, request.snippet_bytes);
    let title = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path.as_str())
        .to_string();

    let hit = HitRef {
        source_id: source.source_id.clone(),
        source_kind: crate::recall::contract::SOURCE_KIND_KB.to_string(),
        root_sha256: root_sha.to_string(),
        rel_path: rel_path.clone(),
        schema_gen: crate::recall::contract::SCHEMA_MD_V1.to_string(),
        locator: Locator::empty(),
        fingerprint: Fingerprint {
            range_sha256: sha256_hex(chunk_text.as_bytes()),
            file_sha256: file_sha,
            row_sha256: None,
        },
        text_range: range,
    };

    Some(SourceHit {
        hit,
        title,
        snippet: snippet.to_string(),
        snippet_truncated: truncated,
        score,
        score_kind,
        rank_basis,
        distinct_terms: 0,
        first_byte: offset,
        sort_time: 0,
        sort_id: format!("{chunk_index}:{rel_path}"),
        related: Vec::new(),
        exact: None,
        scan_meta: None,
    })
}

fn map_child_failure(
    source: &SourceConfig,
    exit_code: i32,
    envelope: Option<&Value>,
    message: String,
) -> SourceOutcome {
    let (code, status_value) = map_ask_exit(exit_code);
    let ask_code = envelope
        .and_then(|value| value.get("error"))
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or_default()
        .to_string();
    // Frozen `detail` key set only: the ask-side code lives in `reason`, the
    // recall-side code in `code`. The child's own `error.detail.ask_code`
    // remains in its stdout for offline diagnosis.
    let mut detail = Map::new();
    if let Some(input) = envelope.and_then(|v| v.get("detail")) {
        let coverage = reader_detail(input);
        if !coverage.is_empty() {
            detail.insert("coverage".into(), Value::Object(coverage));
        }
    }
    detail.insert("reason".into(), Value::String(ask_code.clone()));
    detail.insert("code".into(), Value::String(code.to_string()));
    detail.insert("kb_contract_version".into(), Value::Null);
    if let Some(observed) = envelope.and_then(|value| value.get("contract_version")) {
        detail.insert("kb_contract_version".into(), observed.clone());
    }
    SourceOutcome {
        source_id: source.source_id.clone(),
        status: status_value,
        code: Some(code),
        detail: Some(Value::Object(detail)),
        hits: Vec::new(),
        warnings: Vec::new(),
        error_message: Some(format!(
            "{message} (exit {exit_code}, ask code {ask_code:?})"
        )),
        side_effects: Vec::new(),
        violations: Vec::new(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParseProblem {
    Empty,
    Invalid,
    Multiple,
}

fn parse_envelope(stdout: &[u8]) -> Result<Value, ParseProblem> {
    let trimmed = std::str::from_utf8(stdout)
        .map_err(|_| ParseProblem::Invalid)?
        .trim();
    if trimmed.is_empty() {
        return Err(ParseProblem::Empty);
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let first = match stream.next() {
        Some(Ok(value)) => value,
        _ => return Err(ParseProblem::Invalid),
    };
    match stream.next() {
        None => Ok(first),
        Some(_) => Err(ParseProblem::Multiple),
    }
}

fn build_args(
    configured: &[String],
    script: &Path,
    top_k: u32,
    query: &str,
    exact: bool,
    frozen_decay: Option<&str>,
) -> Vec<String> {
    let mut args = configured.to_vec();
    // The configured `args` belong to the interpreter; the script itself is the
    // single KB entry point inside the root (§3.4).
    args.push(script.to_string_lossy().to_string());
    args.push("--json".to_string());
    args.push("--no-log".to_string());
    args.push("--top-k".to_string());
    args.push(top_k.to_string());
    // S5.1: only an explicit exact request asks the child for its own lexical
    // (BM25) recall; every other mode keeps the dense/hybrid call.
    if exact {
        args.push("--bm25".to_string());
    }
    // Stage 7 §C: only the eval path freezes the child's time decay.
    if let Some(decay) = frozen_decay {
        args.push("--decay".to_string());
        args.push(decay.to_string());
    }
    // `--` ends option parsing: a legal query such as `-foo` must reach the
    // positional argument instead of being rejected by argparse (§3.3).
    args.push("--".to_string());
    args.push(query.to_string());
    args
}

/// S5.1 whole-term gate for one returned row: its `chunk_text` must contain
/// every query term under the same ASCII-only fold the lexical scan uses
/// (`tokenize` terms + `fold_ascii`; CJK terms compare as-is, no other
/// normalization). A row without `chunk_text` is not judged here — it keeps
/// the existing `CONTENT_UNRESOLVED` path instead of being silently filtered.
fn row_carries_all_terms(row: &Value, terms: &[String]) -> bool {
    match row.get("chunk_text").and_then(Value::as_str) {
        Some(text) => {
            let folded = crate::recall::text::fold_ascii(text);
            terms.iter().all(|term| folded.contains(term.as_str()))
        }
        None => true,
    }
}

#[derive(Debug)]
struct RunOutput {
    status: Option<i32>,
    timed_out: bool,
    stdout: Vec<u8>,
}

/// Grace periods for pipe recovery after the direct child is gone. A
/// grandchild that inherited the pipes keeps them open; after the short grace
/// the tree kill closes them — **on Windows the job close really terminates
/// every process in the job; on Unix a disarmed job (the wait-failure path)
/// cannot signal a group**, so the kill is a no-op there. The reader cleanup
/// on Unix sets the cancellation flag and detaches the reader thread — it
/// does not interrupt the blocking read (the cancellation function is a
/// Windows no-op off Windows) — so a descendant that keeps a pipe open
/// without writing can leave the reader blocked past the grace period, and
/// the caller proceeds with partial output while the detached reader and the
/// descendant outlive it. A second short grace covers the final drain. No
/// path below ever joins without a deadline.
const PIPE_DRAIN_GRACE_MS: u64 = 1_500;
const PIPE_KILL_GRACE_MS: u64 = 1_500;

/// Total budget for reaping the direct child after the tree kill. The job
/// close kills the tree synchronously, but the direct child's exit can still
/// lag behind; `wait()` has no deadline and is never the tool of choice.
pub(crate) const PROCESS_REAP_GRACE_MS: u64 = 1_000;

/// Use a short finite process wait on Windows so that a successful result
/// does not have to sit through the remainder of a polling interval.
fn wait_before_poll(_child: &Child, remaining: Duration) {
    let interval = remaining.min(Duration::from_millis(POLL_INTERVAL_MS));
    #[cfg(windows)]
    if interval.as_millis() > 0 && win32_job::wait_for_signal(_child, interval.as_millis() as u32) {
        return;
    }
    std::thread::sleep(interval);
}

/// The caller releases its job first. A failed spawn or pipe write must not
/// hang the caller trying to reap a child that has not finished exiting.
fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(PROCESS_REAP_GRACE_MS);
    while let Ok(None) = child.try_wait() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        wait_before_poll(child, remaining);
    }
}

/// Hard cap for one pipe's collected bytes. A reader detached from the wait
/// path (a job-binding failure with a live grandchild holding the pipe) must
/// never buffer an unbounded `read_to_end`; ask.py's envelope is far below
/// this. The +1 keeps "hit the cap" (more bytes may have followed) distinct
/// from "exactly the cap" for callers that care.
pub(crate) const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;

/// Process-wide ceiling on active + detached KB pipe readers. Every KB call
/// atomically reserves both of its reader slots BEFORE spawning the child and
/// hands one RAII [`ReaderSlotGuard`] to each reader thread (released only when
/// that thread exits). That makes overshooting the ceiling mathematically
/// impossible under both sequential calls near the cap and concurrent callers.
static OUTSTANDING_ORPHAN_READERS: AtomicUsize = AtomicUsize::new(0);
static READER_SLOT_WAIT: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
const MAX_OUTSTANDING_ORPHAN_READERS: usize = 4;

/// One reserved pipe-reader slot; decrements [`OUTSTANDING_ORPHAN_READERS`]
/// unconditionally on drop (whether the thread exits normally, is cancelled,
/// panics, or finishes after detach) and notifies waiting callers (`FIN-F08`).
pub(crate) struct ReaderSlotGuard;

impl Drop for ReaderSlotGuard {
    fn drop(&mut self) {
        OUTSTANDING_ORPHAN_READERS.fetch_sub(1, Ordering::AcqRel);
        if let Some((lock, cvar)) = READER_SLOT_WAIT.get() {
            let _guard = lock.lock();
            cvar.notify_all();
        }
    }
}

/// Pair of reserved slots for one KB helper's stdout + stderr readers.
struct ReaderSlotReservation {
    stdout: ReaderSlotGuard,
    stderr: ReaderSlotGuard,
}

#[allow(
    deprecated,
    reason = "Rust 1.89 provides only the old name for try_update"
)]
fn reserve_reader_count(count: usize) -> bool {
    OUTSTANDING_ORPHAN_READERS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current
                .checked_add(count)
                .filter(|&next| next <= MAX_OUTSTANDING_ORPHAN_READERS)
        })
        .is_ok()
}

fn try_reserve_reader_slots() -> Option<ReaderSlotReservation> {
    // Do not construct guards on failure: dropping them releases real slots.
    if !reserve_reader_count(2) {
        return None;
    }
    Some(ReaderSlotReservation {
        stdout: ReaderSlotGuard,
        stderr: ReaderSlotGuard,
    })
}

/// Reserve 2 reader slots, first reclaiming idle warm KB workers and then
/// waiting on [`READER_SLOT_WAIT`] up to `deadline` before failing (`FIN-F08`).
fn try_reserve_reader_slots_until(deadline: Instant) -> Option<ReaderSlotReservation> {
    loop {
        if let Some(res) = try_reserve_reader_slots() {
            return Some(res);
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if remaining.is_zero() {
            return None;
        }
        // Evict an idle warm worker BEFORE locking `READER_SLOT_WAIT` so
        // `ReaderSlotGuard::drop` inside `kill_worker` never deadlocks on it.
        if crate::mcp_runtime::evict_one_idle_kb_worker() {
            continue;
        }
        let (lock, cvar) = READER_SLOT_WAIT.get_or_init(|| (Mutex::new(()), Condvar::new()));
        let guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(res) = try_reserve_reader_slots() {
            return Some(res);
        }
        let wait_for = remaining.min(Duration::from_millis(50));
        let _ = cvar.wait_timeout(guard, wait_for);
    }
}

/// Reserve a single pipe-reader slot for a warm KB worker's stdout thread so
/// warm workers share the exact `F5` orphan-reader ceiling.
pub(crate) fn try_reserve_single_reader_slot() -> Option<ReaderSlotGuard> {
    if !reserve_reader_count(1) {
        return None;
    }
    Some(ReaderSlotGuard)
}

/// Spawn one pipe reader, transferring ownership of its pre-reserved slot so
/// the slot lives for the exact lifetime of the thread and its buffer. Checks
/// `cancelled` between chunks so a cancellation landing between `read` calls
/// still exits promptly.
fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    sender: std::sync::mpsc::Sender<Vec<u8>>,
    slot: Option<ReaderSlotGuard>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _slot = slot;
        let bytes = read_all(pipe, &cancelled);
        let _ = sender.send(bytes);
    })
}

/// Interrupt a reader blocked in a synchronous pipe read. `CancelSynchronousIo`
/// makes the blocked `ReadFile` return `ERROR_OPERATION_ABORTED`, so the thread
/// can exit and drop its (bounded) buffer instead of living until the pipe's
/// last writer closes.
#[cfg(windows)]
fn cancel_blocked_reader(handle: &std::thread::JoinHandle<()>) {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn CancelSynchronousIo(thread: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: `handle` is a live thread handle owned by the JoinHandle for the
    // duration of the call; cancellation only affects that thread's blocking
    // I/O.
    unsafe {
        CancelSynchronousIo(handle.as_raw_handle());
    }
}

#[cfg(not(windows))]
fn cancel_blocked_reader(_handle: &std::thread::JoinHandle<()>) {}

/// Give a reader a brief bounded chance to finish, then detach it. Its
/// pre-reserved slot stays held until the thread actually exits and drops its
/// buffer. Off Windows the cancellation flag only stops the read loop between
/// chunks — a reader blocked inside the blocking `read` is never
/// interrupted; detaching it (and its descendant pipe holder) past the grace
/// period is the accepted bounded-recovery cost.
pub(crate) fn finish_reader(
    handle: std::thread::JoinHandle<()>,
    cancelled: &std::sync::atomic::AtomicBool,
) {
    cancelled.store(true, Ordering::Release);
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    cancel_blocked_reader(&handle);
    let deadline = Instant::now() + Duration::from_millis(100);
    while !handle.is_finished() && Instant::now() < deadline {
        cancel_blocked_reader(&handle);
        std::thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    drop(handle);
}

#[cfg(test)]
fn outstanding_orphan_readers() -> usize {
    OUTSTANDING_ORPHAN_READERS.load(Ordering::Acquire)
}

#[cfg(test)]
fn set_outstanding_orphan_readers(value: usize) {
    OUTSTANDING_ORPHAN_READERS.store(value, Ordering::Release);
}

/// Wait for one reader thread's buffer with a hard deadline.
fn recv_bounded(
    receiver: &std::sync::mpsc::Receiver<Vec<u8>>,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(buffer) => Some(buffer),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
        // The reader panicked: there is nothing to collect, and blocking
        // longer cannot change that.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some(Vec::new()),
    }
}

fn wait_with_timeout_reserved(
    child: Child,
    timeout_ms: u64,
    reservation: ReaderSlotReservation,
) -> RunOutput {
    let job = ProcessTreeJob::bind(&child);
    run_with_job_reserved(child, timeout_ms, job, Some(reservation))
}

#[cfg(test)]
fn wait_with_timeout(child: Child, timeout_ms: u64) -> RunOutput {
    let job = ProcessTreeJob::bind(&child);
    run_with_job(child, timeout_ms, job)
}

/// The wait itself, with the job guard explicit: `handle == 0` is exactly what
/// a failed job setup (or a non-Windows host) produces, which is the seam the
/// degraded-binding path is tested through.
#[cfg(test)]
fn run_with_job(child: Child, timeout_ms: u64, job: ProcessTreeJob) -> RunOutput {
    run_with_job_reserved(child, timeout_ms, job, None)
}

fn run_with_job_reserved(
    mut child: Child,
    timeout_ms: u64,
    mut job: ProcessTreeJob,
    reservation: Option<ReaderSlotReservation>,
) -> RunOutput {
    // Kill switch for the whole tree (Windows): grandchildren inherit the
    // pipes below, so the direct child's death alone cannot end the readers.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Readers report through a channel instead of being joined without a
    // deadline: a process that inherited the pipes (a grandchild outliving the
    // direct child, or a job binding that failed under a restricted parent
    // job) used to block the `join()` below forever.
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    let (stdout_slot, stderr_slot) = match reservation {
        Some(res) => (Some(res.stdout), Some(res.stderr)),
        None => (None, None),
    };
    // Reader handles are kept (not dropped) so a still-blocked reader can be
    // interrupted with `CancelSynchronousIo` and joined under a brief bound
    // instead of leaking its thread and buffer.
    let stdout_cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stderr_cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stdout_handle = spawn_pipe_reader(
        stdout,
        stdout_tx,
        stdout_slot,
        std::sync::Arc::clone(&stdout_cancelled),
    );
    let stderr_handle = spawn_pipe_reader(
        stderr,
        stderr_tx,
        stderr_slot,
        std::sync::Arc::clone(&stderr_cancelled),
    );

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) => {
                // The group leader is reaped: its numeric PGID can be recycled
                // by the OS from this point on, so the PGID is disarmed FIRST
                // and no group signal is ever sent after a successful reap
                // (`FIN-F09`) — signalling a recycled group would kill
                // innocent processes, which is worse than a lingering
                // descendant. Lingering descendants are handled by the bounded
                // recovery below: their pipe ends keep the readers blocked
                // until the drain grace expires, then the tree kill terminates
                // them on Windows (job close) and the readers are cancelled
                // and joined on every platform. On Unix a disarmed job relies
                // on the descendants exiting on their own once their
                // grandparent-side pipes close.
                job.disarm_reaped_unix_pgid();
                status = exit.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Terminate the whole tree FIRST: the job close kills
                    // every grandchild (usually taking the direct child with
                    // it), and only then is the direct child killed as a
                    // belt-and-braces measure for a failed job binding. The
                    // old order killed the child first and then waited on it
                    // without a deadline — a kill that did not land parked
                    // the caller forever, and the job close came too late to
                    // help the wait.
                    job.kill_tree();
                    timed_out = true;
                    stop_child(&mut child);
                    break;
                }
                wait_before_poll(&child, deadline.saturating_duration_since(Instant::now()));
            }
            Err(_) => {
                // The wait itself failed and the child's state is unknown, so
                // the reaped-leader PGID is disarmed unconditionally: signalling
                // a recycled numeric group is worse than leaking one descendant
                // (`FIN-F09`). On Windows the job close below still terminates
                // the tree. On Unix the disarmed job cannot signal a group: the
                // bounded recovery drains the pipes for one grace and detaches
                // any reader still blocked, so the caller stays bounded — but a
                // descendant that keeps a pipe open without writing can outlive
                // this call on Unix; leaking it is the accepted cost of never
                // signalling a recycled group.
                job.disarm_reaped_unix_pgid();
                break;
            }
        }
    }
    // Bounded recovery, shared by all three exits from the wait loop (normal
    // exit, timeout, wait failure): one grace to drain, then the tree kill —
    // on Windows the job close terminates every process in the job; on Unix
    // a disarmed job (the wait-failure path above) cannot signal a group, so
    // the kill is a no-op there and the blocked readers are cancelled and
    // detached below — and one more grace for the readers the kill unblocks.
    // Whatever is still stuck afterwards is detached; the caller sees partial
    // output instead of a hang.
    let drain_deadline = Instant::now() + Duration::from_millis(PIPE_DRAIN_GRACE_MS);
    let mut stdout = recv_bounded(&stdout_rx, drain_deadline);
    let stderr = recv_bounded(&stderr_rx, drain_deadline);
    if stdout.is_none() || stderr.is_none() {
        // At least one reader is still blocked (a grandchild holding the
        // pipes, or a failed job binding): kill the tree and grant a final
        // grace for the EOFs the kill produces.
        job.kill_tree();
        let kill_deadline = Instant::now() + Duration::from_millis(PIPE_KILL_GRACE_MS);
        if stdout.is_none() {
            stdout = recv_bounded(&stdout_rx, kill_deadline);
        }
        if stderr.is_none() {
            let _ = recv_bounded(&stderr_rx, kill_deadline);
        }
    }
    // Cancel any reader still blocked after the kill grace, then join briefly
    // or detach it; its pre-reserved slot stays held until it exits.
    finish_reader(stdout_handle, &stdout_cancelled);
    finish_reader(stderr_handle, &stderr_cancelled);

    RunOutput {
        status: if timed_out { None } else { status },
        timed_out,
        stdout: stdout.unwrap_or_default(),
    }
}

fn read_all(pipe: Option<impl Read>, cancelled: &std::sync::atomic::AtomicBool) -> Vec<u8> {
    let mut buffer = Vec::new();
    if let Some(mut pipe) = pipe {
        // Hard cap: a detached reader must not buffer an unbounded stream.
        let cap = MAX_STDOUT_BYTES + 1;
        let mut scratch = [0u8; 8 * 1024];
        while buffer.len() < cap && !cancelled.load(Ordering::Acquire) {
            let want = scratch.len().min(cap - buffer.len());
            match pipe.read(&mut scratch[..want]) {
                Ok(0) => break,
                Ok(n) => buffer.extend_from_slice(&scratch[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    buffer
}

fn normalize_root_string(raw: &str) -> String {
    crate::recall::hash::normalize_root(raw)
}

/// `rel_path` is always `/`-separated, relative and inside the root (§3.2).
fn normalize_rel_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(normalized)
}

/// Exactly one occurrence, or nothing. Never "take the first".
fn unique_match(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    // Valid UTF-8 on both sides: `str::find` is the same byte substring search
    // as `.windows()` (a valid UTF-8 needle can only start on a char boundary
    // of a valid haystack) without re-scanning the bytes one window at a time.
    if let (Ok(text), Ok(pattern)) = (std::str::from_utf8(haystack), std::str::from_utf8(needle)) {
        let first = text.find(pattern)?;
        // Overlap still counts as two occurrences (`aba` in `ababa`): the
        // second probe starts one byte later, exactly like `.windows()`.
        if haystack[first + 1..]
            .windows(needle.len())
            .any(|window| window == needle)
        {
            return None;
        }
        return Some(first);
    }
    let width = needle.len();
    let first = haystack
        .windows(width)
        .position(|window| window == needle)?;
    if haystack[first + 1..]
        .windows(width)
        .any(|window| window == needle)
    {
        return None;
    }
    Some(first)
}

/// Number of hits that were dropped because they had no readable range.
pub fn unresolved_hits(outcome: &SourceOutcome) -> u64 {
    outcome
        .detail
        .as_ref()
        .and_then(|detail| detail.get("CONTENT_UNRESOLVED"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn hard_timeout_kills_the_pipe_inheriting_tree_and_join_returns() {
        // `cmd` waits on `ping`, and `ping` inherits cmd's stdout pipe. After
        // the direct child is killed, only the job-handle close can end the
        // grandchild and unblock the reader joins — without the job guard this
        // test hangs forever.
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "ping -n 60 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let _guard = READER_SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let initial = outstanding_orphan_readers();
        let slots = try_reserve_reader_slots().expect("reserve both readers");
        let (child, job) = ProcessTreeJob::spawn_in_job(&mut command).expect("bind before resume");
        let started = Instant::now();
        let run = run_with_job_reserved(child, 1_000, job, Some(slots));
        assert_eq!(outstanding_orphan_readers(), initial);
        let elapsed = started.elapsed();
        assert!(run.timed_out);
        assert!(
            elapsed < Duration::from_secs(10),
            "reader joins must return right after the tree kill, took {elapsed:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_normal_exit_with_a_lingering_grandchild_returns_within_the_deadline() {
        // The direct child exits immediately but leaves a grandchild holding
        // the inherited stdout pipe (`start /B ping`). Without the bounded
        // recovery the readers were joined without a deadline and the success
        // path hung until the grandchild died; with it, the tree kill fires
        // after the grace and the call returns promptly with exit code 0.
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "start /B ping -n 60 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, job) = ProcessTreeJob::spawn_in_job(&mut command).expect("bind before resume");
        let started = Instant::now();
        let run = run_with_job(child, 30_000, job);
        let elapsed = started.elapsed();
        assert!(!run.timed_out, "the direct child exited: {run:?}");
        assert_eq!(run.status, Some(0), "cmd exits cleanly");
        assert!(
            elapsed < Duration::from_secs(10),
            "a lingering grandchild must not extend the call, took {elapsed:?}"
        );
    }

    /// A reader detached from the wait path must never buffer an unbounded
    /// stream: `read_all` stops at `MAX_STDOUT_BYTES + 1` no matter how much
    /// the source still has.
    #[test]
    fn read_all_caps_one_pipe_at_the_hard_limit() {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let total = (MAX_STDOUT_BYTES + 1) * 2;
        let mut source = std::io::Cursor::new(vec![0xABu8; total]);
        let buffer = read_all(Some(&mut source), &cancel);
        assert_eq!(
            buffer.len(),
            MAX_STDOUT_BYTES + 1,
            "the read must stop exactly at the cap"
        );
        // Below the cap everything is collected, and a missing pipe is empty.
        let mut source = std::io::Cursor::new(vec![0xCDu8; 1024]);
        assert_eq!(read_all(Some(&mut source), &cancel).len(), 1024);
        assert_eq!(read_all(None::<&[u8]>, &cancel), Vec::<u8>::new());
    }

    /// `handle == 0` is exactly what a failed job setup produces (or what a
    /// non-Windows host always has). The timeout path must still terminate
    /// the direct child and return within bounded time — no unbounded
    /// `child.wait()`, no unbounded join.
    #[cfg(windows)]
    #[test]
    fn a_failed_job_binding_degrades_to_bounded_termination_and_read() {
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "ping -n 60 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().expect("spawn cmd");
        let started = Instant::now();
        let run = run_with_job(child, 1_000, ProcessTreeJob { handle: 0 });
        let elapsed = started.elapsed();
        assert!(run.timed_out, "{run:?}");
        assert!(
            elapsed < Duration::from_secs(10),
            "the degraded timeout path must stay bounded, took {elapsed:?}"
        );
    }

    /// The degraded binding must not lose the plain success path either: a
    /// child that exits normally still reports its status and its (capped)
    /// output.
    #[cfg(windows)]
    #[test]
    fn a_failed_job_binding_keeps_the_normal_exit_path() {
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "echo bounded-ok"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().expect("spawn cmd");
        let run = run_with_job(child, 30_000, ProcessTreeJob { handle: 0 });
        assert!(!run.timed_out, "{run:?}");
        assert_eq!(run.status, Some(0));
        assert!(
            run.stdout.windows(10).any(|window| window == b"bounded-ok"),
            "the stdout must be collected: {:?}",
            String::from_utf8_lossy(&run.stdout)
        );
    }

    /// The reap after the tree kill is bounded: a child that survives its
    /// kill must detach after the grace budget instead of parking the caller
    /// in `wait()` forever.
    #[cfg(windows)]
    #[test]
    fn the_post_kill_reap_has_a_total_deadline() {
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "ping -n 60 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().expect("spawn cmd");
        let started = Instant::now();
        let run = wait_with_timeout(child, 500);
        let elapsed = started.elapsed();
        assert!(run.timed_out);
        // timeout (500 ms) + reap grace (1 s) + two pipe graces (3 s) + slack.
        assert!(
            elapsed < Duration::from_secs(8),
            "the whole timeout path must respect its budgets, took {elapsed:?}"
        );
    }

    /// A process-wide saturated orphan-reader ceiling refuses new KB spawns
    /// cleanly (no child is started, no allocation beyond the check).
    #[test]
    fn a_saturated_orphan_reader_ceiling_refuses_new_kb_spawns() {
        let _guard = READER_SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let baseline = outstanding_orphan_readers();
        // With 3 of 4 slots occupied, reserving 2 slots MUST fail (never overshooting 4).
        set_outstanding_orphan_readers(MAX_OUTSTANDING_ORPHAN_READERS - 1);
        assert!(try_reserve_reader_slots().is_none());
        assert_eq!(
            outstanding_orphan_readers(),
            MAX_OUTSTANDING_ORPHAN_READERS - 1
        );
        // With 2 of 4 slots occupied, reserving 2 slots succeeds (exact 4) and
        // a concurrent reservation immediately fails; dropping releases back to 2.
        set_outstanding_orphan_readers(MAX_OUTSTANDING_ORPHAN_READERS - 2);
        let held = try_reserve_reader_slots().expect("2 slots fit inside cap 4");
        assert_eq!(outstanding_orphan_readers(), MAX_OUTSTANDING_ORPHAN_READERS);
        assert!(try_reserve_reader_slots().is_none());
        assert!(try_reserve_single_reader_slot().is_none());
        assert_eq!(outstanding_orphan_readers(), MAX_OUTSTANDING_ORPHAN_READERS);
        drop(held);
        assert_eq!(
            outstanding_orphan_readers(),
            MAX_OUTSTANDING_ORPHAN_READERS - 2
        );
        set_outstanding_orphan_readers(baseline);
    }

    /// A reader whose pipe stays blocked past the kill grace is interrupted
    /// with `CancelSynchronousIo` and exits; no orphan slot may remain after
    /// the call (a leaked thread would leave the counter incremented).
    #[cfg(windows)]
    #[test]
    fn a_stuck_pipe_reader_is_cancelled_and_releases_its_slot() {
        let _guard = READER_SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let baseline = outstanding_orphan_readers();
        // 1. Exercise `CancelSynchronousIo` directly against a blocked OS pipe
        //    whose write-end stays OPEN (`W1-P2-08`): without cancellation
        //    `ReadFile` blocks forever and `ReaderSlotGuard` can never drop.
        let (pipe_rx, pipe_tx) = std::io::pipe().expect("create anonymous pipe");
        let slot = try_reserve_single_reader_slot().expect("reserve reader slot");
        assert_eq!(outstanding_orphan_readers(), baseline + 1);
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = spawn_pipe_reader(
            Some(pipe_rx),
            tx,
            Some(slot),
            std::sync::Arc::clone(&cancelled),
        );
        std::thread::sleep(Duration::from_millis(30));
        finish_reader(handle, &cancelled);
        for _ in 0..100 {
            if outstanding_orphan_readers() == baseline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            outstanding_orphan_readers(),
            baseline,
            "a cancelled reader must exit and release its slot even while pipe writer stays open"
        );
        drop(pipe_tx);

        // 2. Also verify full subprocess `wait_with_timeout_reserved` releases both slots.
        let reservation = try_reserve_reader_slots().expect("reserve real reader slots");
        assert_eq!(outstanding_orphan_readers(), baseline + 2);
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "ping -n 60 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().expect("spawn cmd");
        let run = wait_with_timeout_reserved(child, 500, reservation);
        assert!(run.timed_out, "{run:?}");
        for _ in 0..100 {
            if outstanding_orphan_readers() == baseline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            outstanding_orphan_readers(),
            baseline,
            "subprocess reserved reader slots must be released after exit"
        );
    }

    static READER_SLOT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn try_reserve_reader_slots_until_wakes_when_slot_drops() {
        let _guard = READER_SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let baseline = outstanding_orphan_readers();
        // Hold 3 of 4 slots so 2-slot reservation must wait.
        let mut held = Vec::new();
        while outstanding_orphan_readers() < MAX_OUTSTANDING_ORPHAN_READERS - 1 {
            held.push(try_reserve_single_reader_slot().expect("fill slot"));
        }
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(held);
        });
        let reserved = try_reserve_reader_slots_until(Instant::now() + Duration::from_secs(2));
        releaser.join().expect("releaser");
        assert!(reserved.is_some(), "waiter must wake when slots drop");
        drop(reserved);
        assert_eq!(outstanding_orphan_readers(), baseline);
    }

    #[test]
    fn exit_table_matches_the_documented_mapping() {
        assert_eq!(
            map_ask_exit(12),
            (codes::DB_UNAVAILABLE, status::UNAVAILABLE)
        );
        assert_eq!(
            map_ask_exit(13),
            (codes::SCHEMA_UNSUPPORTED, status::UNSUPPORTED)
        );
        assert_eq!(map_ask_exit(16), (codes::KB_QUERY_FAILED, status::ERROR));
        assert_eq!(map_ask_exit(2), (codes::KB_QUERY_FAILED, status::ERROR));
        for unlisted in [1, 14, 15, 99, -1] {
            assert_eq!(
                map_ask_exit(unlisted),
                (codes::KB_QUERY_FAILED, status::ERROR)
            );
        }
    }

    #[test]
    fn hard_timeout_formula() {
        use crate::recall::contract::{kb_hard_timeout_ms, kb_hard_timeout_ms_with};

        assert_eq!(kb_hard_timeout_ms(4_000), 2_000);
        assert_eq!(kb_hard_timeout_ms(20_000), 18_000);
        assert_eq!(kb_hard_timeout_ms(600_000), 18_000);
        assert_eq!(kb_hard_timeout_ms(1_000), 1_000);
        // A configured ceiling can only be reached when the request budget
        // allows it; it never overrides the "budget - 2 s" guard.
        assert_eq!(kb_hard_timeout_ms_with(60_000, 30_000), 30_000);
        assert_eq!(kb_hard_timeout_ms_with(20_000, 30_000), 18_000);
        assert_eq!(kb_hard_timeout_ms_with(600_000, 500_000), 120_000);
        assert_eq!(kb_hard_timeout_ms_with(4_000, 30_000), 2_000);
    }

    #[test]
    fn unique_match_rejects_zero_and_two_occurrences() {
        assert_eq!(unique_match(b"x needle y", b"needle"), Some(2));
        assert_eq!(unique_match(b"x y z", b"needle"), None);
        assert_eq!(unique_match(b"needle needle", b"needle"), None);
        assert_eq!(
            unique_match(b"aaa", b"aa"),
            None,
            "overlapping counts as two"
        );
        assert_eq!(
            unique_match(b"ababa", b"aba"),
            None,
            "a two-way find must still see the overlap at +1"
        );
        assert_eq!(unique_match("éé".as_bytes(), "é".as_bytes()), None);
        assert_eq!(unique_match(b"anything", b""), None);
    }

    #[test]
    fn envelope_parsing_requires_exactly_one_document() {
        assert_eq!(parse_envelope(b"").unwrap_err(), ParseProblem::Empty);
        assert_eq!(
            parse_envelope(b"not json").unwrap_err(),
            ParseProblem::Invalid
        );
        assert_eq!(
            parse_envelope(b"{\"a\":1}\n{\"b\":2}").unwrap_err(),
            ParseProblem::Multiple
        );
        assert!(parse_envelope(b" {\"a\":1} \n").is_ok());
    }

    #[test]
    fn rel_paths_stay_inside_the_root() {
        assert_eq!(
            normalize_rel_path("notes/a.md").as_deref(),
            Some("notes/a.md")
        );
        assert_eq!(
            normalize_rel_path("notes\\a.md").as_deref(),
            Some("notes/a.md")
        );
        for bad in ["../a.md", "/a.md", "C:/a.md", "", "a//b.md", "./a.md"] {
            assert!(normalize_rel_path(bad).is_none(), "{bad} must be rejected");
        }
    }

    #[test]
    fn build_args_puts_interpreter_args_first_and_maps_kb_top_k() {
        let configured = vec!["-B".to_string()];
        let args = build_args(
            &configured,
            Path::new("C:/root/.meta/scripts/ask.py"),
            37,
            "查询 query",
            false,
            None,
        );
        assert_eq!(
            args,
            vec![
                "-B",
                "C:/root/.meta/scripts/ask.py",
                "--json",
                "--no-log",
                "--top-k",
                "37",
                "--",
                "查询 query",
            ]
        );
        assert!(args.contains(&"--json".to_string()));
        assert!(args.contains(&"--no-log".to_string()));
        assert!(!args.iter().any(|arg| arg == "--log"));
    }

    #[test]
    fn build_args_appends_bm25_only_for_exact_requests() {
        let exact = build_args(
            &[],
            Path::new("C:/root/.meta/scripts/ask.py"),
            5,
            "stub",
            true,
            None,
        );
        // The documented `--json --no-log --top-k <n>` prefix stays contiguous;
        // `--bm25` is appended before the terminator.
        assert_eq!(
            exact,
            vec![
                "C:/root/.meta/scripts/ask.py",
                "--json",
                "--no-log",
                "--top-k",
                "5",
                "--bm25",
                "--",
                "stub",
            ]
        );
        let plain = build_args(
            &[],
            Path::new("C:/root/.meta/scripts/ask.py"),
            5,
            "stub",
            false,
            None,
        );
        assert!(!plain.contains(&"--bm25".to_string()));
    }

    #[test]
    fn build_args_appends_the_frozen_decay_only_when_requested() {
        let frozen = build_args(
            &[],
            Path::new("C:/root/.meta/scripts/ask.py"),
            5,
            "stub",
            true,
            Some(crate::recall::contract::KB_EVAL_FROZEN_DECAY),
        );
        assert_eq!(
            frozen,
            vec![
                "C:/root/.meta/scripts/ask.py",
                "--json",
                "--no-log",
                "--top-k",
                "5",
                "--bm25",
                "--decay",
                "1.0,1.0,1.0",
                "--",
                "stub",
            ]
        );
        let plain = build_args(
            &[],
            Path::new("C:/root/.meta/scripts/ask.py"),
            5,
            "stub",
            false,
            None,
        );
        assert!(!plain.contains(&"--decay".to_string()));
    }

    #[test]
    fn whole_term_gate_keeps_only_rows_carrying_every_tokenized_term() {
        use crate::recall::text::tokenize;
        let terms = tokenize("AlphaBETA gamma");
        assert_eq!(terms, vec!["alphabeta", "gamma"]);
        // ASCII case folding on the row side, multi-word AND.
        assert!(row_carries_all_terms(
            &json_row("ALPHABETA gamma body"),
            &terms
        ));
        // Missing either term drops the row.
        assert!(!row_carries_all_terms(&json_row("only alpha"), &terms));
        assert!(!row_carries_all_terms(&json_row("gamma alone"), &terms));

        // CJK contiguous segment: the whole phrase plus adjacent bigrams must
        // all occur, which only the full segment satisfies.
        let cjk = tokenize("统一回忆");
        assert!(row_carries_all_terms(&json_row("前文统一回忆后文"), &cjk));
        assert!(!row_carries_all_terms(&json_row("只有统一没有回忆"), &cjk));

        // No `chunk_text`: not judged here (keeps CONTENT_UNRESOLVED).
        assert!(row_carries_all_terms(
            &serde_json::json!({"path": "a.md"}),
            &terms
        ));
    }

    fn json_row(chunk_text: &str) -> Value {
        serde_json::json!({ "path": "notes/a.md", "chunk_text": chunk_text })
    }

    #[test]
    fn build_args_terminates_options_before_a_dash_query() {
        let args = build_args(
            &[],
            Path::new("C:/root/.meta/scripts/ask.py"),
            5,
            "-foo",
            false,
            None,
        );
        let terminator = args.iter().position(|arg| arg == "--").expect("-- present");
        assert_eq!(args[terminator + 1], "-foo");
        assert_eq!(terminator, args.len() - 2, "-- directly precedes the query");
    }
}
