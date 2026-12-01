//! Deterministic test seams (design §8.0).
//!
//! Every seam is compiled only under `--features test-hooks`; the release
//! build has no hooks and never reads an environment variable. Hooks only
//! change *when* something is injected or recorded — never the control flow
//! being measured (the sole exception is `progress_cancel`, which exists to
//! prove the cancel→budget mapping).
//!
//! Tests arm and reset these through the public functions below. Each test
//! must call [`reset_all`] before and after its body so a shared test process
//! cannot leak state between cases.

use rusqlite::ErrorCode;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub type HookFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityInjection {
    /// `GetFileInformationByHandleEx`/capability failure.
    Unsupported(&'static str),
    /// The probe opened the file but the identity query was refused.
    AccessDenied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalPathInjection {
    AccessDenied,
    NotFound,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub statement_id: u64,
    pub statement: &'static str,
    pub seq: u64,
    pub source: &'static str,
    pub elapsed_ms: u64,
    pub returned: bool,
}

#[derive(Default)]
struct State {
    identity_injection: Option<IdentityInjection>,
    root_probe_fail: bool,
    progress_cancel: bool,
    tx_release_fail: bool,
    tx_commit_fail: bool,
    rows_cap: Option<u64>,
    hooks: HashMap<&'static str, HookFn>,
    captures: HashMap<&'static str, Vec<Value>>,
    counters: HashMap<&'static str, u64>,
    checkpoints: Vec<Checkpoint>,
    statement_names: HashMap<u64, &'static str>,
    statement_errors: HashMap<&'static str, ErrorCode>,
    statement_errors_once: HashMap<&'static str, ErrorCode>,
    next_statement_id: u64,
    row_capture: bool,
    disable_progress: bool,
    aux_access_denied_once: bool,
    fail_open_once: bool,
    o3_access_denied_once: bool,
    final_path_inject: Option<(u32, FinalPathInjection)>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(&mut state().lock().unwrap_or_else(|poison| poison.into_inner()))
}

pub fn reset_all() {
    with_state(|state| *state = State::default());
    NEXT_SEQ.store(0, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Hook call sites
// ---------------------------------------------------------------------------

pub fn set_hook(name: &'static str, hook: Option<HookFn>) {
    with_state(|state| match hook {
        Some(hook) => {
            state.hooks.insert(name, hook);
        }
        None => {
            state.hooks.remove(name);
        }
    });
}

/// Run a hook if armed. A panicking hook must fail its own test; it is called
/// on the thread that owns the request, so the panic propagates naturally.
pub fn run_hook(name: &'static str) {
    let hook = with_state(|state| state.hooks.get(name).cloned());
    if let Some(hook) = hook {
        hook();
    }
}

// ---------------------------------------------------------------------------
// Identity / root injection
// ---------------------------------------------------------------------------

pub fn set_identity_injection(injection: Option<IdentityInjection>) {
    with_state(|state| state.identity_injection = injection);
}

pub fn identity_injection() -> Option<IdentityInjection> {
    with_state(|state| state.identity_injection)
}

pub fn set_root_probe_fail(fail: bool) {
    with_state(|state| state.root_probe_fail = fail);
}

pub fn root_probe_fail() -> bool {
    with_state(|state| state.root_probe_fail)
}

// ---------------------------------------------------------------------------
// Budget / cancellation / transaction release
// ---------------------------------------------------------------------------

pub fn set_rows_cap(cap: Option<u64>) {
    with_state(|state| state.rows_cap = cap);
}

pub fn rows_cap() -> Option<u64> {
    with_state(|state| state.rows_cap)
}

pub fn set_progress_cancel(cancel: bool) {
    with_state(|state| state.progress_cancel = cancel);
}

pub fn progress_cancel() -> bool {
    with_state(|state| state.progress_cancel)
}

pub fn set_tx_release_fail(fail: bool) {
    with_state(|state| state.tx_release_fail = fail);
}

pub fn tx_release_fail() -> bool {
    with_state(|state| state.tx_release_fail)
}

/// Force `COMMIT` to return `SQLITE_LOCKED` once (the following `ROLLBACK`
/// still succeeds), so the readback can prove that ref freshness is decided
/// only after the transaction boundary.
pub fn set_tx_commit_fail(fail: bool) {
    with_state(|state| state.tx_commit_fail = fail);
}

pub fn tx_commit_fail() -> bool {
    with_state(|state| state.tx_commit_fail)
}

// ---------------------------------------------------------------------------
// Checkpoint log (statement-scoped progress/pre_next sequence)
// ---------------------------------------------------------------------------

static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn next_statement_id(statement: &'static str) -> u64 {
    with_state(|state| {
        state.next_statement_id += 1;
        let id = state.next_statement_id;
        state.statement_names.insert(id, statement);
        id
    })
}

pub fn record_checkpoint(statement_id: u64, source: &'static str, elapsed_ms: u64, returned: bool) {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    with_state(|state| {
        let statement = state
            .statement_names
            .get(&statement_id)
            .copied()
            .unwrap_or("unknown");
        state.checkpoints.push(Checkpoint {
            statement_id,
            statement,
            seq,
            source,
            elapsed_ms,
            returned,
        })
    });
}

pub fn checkpoints() -> Vec<Checkpoint> {
    with_state(|state| state.checkpoints.clone())
}

pub fn clear_checkpoints() {
    with_state(|state| state.checkpoints.clear());
}

// ---------------------------------------------------------------------------
// Named captures (business row, O3 probe)
// ---------------------------------------------------------------------------

pub fn capture(name: &'static str, value: Value) {
    with_state(|state| state.captures.entry(name).or_default().push(value));
}

pub fn captures(name: &'static str) -> Vec<Value> {
    with_state(|state| state.captures.get(name).cloned().unwrap_or_default())
}

/// Business-row capture (A4/A4b/A15b): rows the *business* statement actually
/// returned, recorded before the identity verdict. Off unless a test arms it.
pub fn set_row_capture(enabled: bool) {
    with_state(|state| state.row_capture = enabled);
}

pub fn row_capture() -> bool {
    with_state(|state| state.row_capture)
}

/// Disable the progress handler so only the independent watchdog can interrupt
/// the statement (A14c-2 fallback path).
pub fn set_disable_progress(disabled: bool) {
    with_state(|state| state.disable_progress = disabled);
}

pub fn disable_progress() -> bool {
    with_state(|state| state.disable_progress)
}

pub fn set_aux_access_denied_once(enabled: bool) {
    with_state(|state| state.aux_access_denied_once = enabled);
}

/// Consume the one-shot aux access-denied injection.
pub fn take_aux_access_denied() -> bool {
    with_state(|state| {
        let armed = state.aux_access_denied_once;
        state.aux_access_denied_once = false;
        armed
    })
}

pub fn set_fail_open_once(enabled: bool) {
    with_state(|state| state.fail_open_once = enabled);
}

pub fn take_fail_open() -> bool {
    with_state(|state| {
        let armed = state.fail_open_once;
        state.fail_open_once = false;
        armed
    })
}

pub fn set_o3_access_denied_once(enabled: bool) {
    with_state(|state| state.o3_access_denied_once = enabled);
}

pub fn take_o3_access_denied() -> bool {
    with_state(|state| {
        let armed = state.o3_access_denied_once;
        state.o3_access_denied_once = false;
        armed
    })
}

/// Inject a `GetFinalPathNameByHandleW` failure after `skip` successful path
/// queries, so the real probe path (O1/O2/O3) sees the mapping.
pub fn set_final_path_injection(skip: u32, kind: FinalPathInjection) {
    with_state(|state| state.final_path_inject = Some((skip, kind)));
}

pub fn take_final_path_injection() -> Option<FinalPathInjection> {
    with_state(|state| {
        let (skip, kind) = state.final_path_inject?;
        if skip > 0 {
            state.final_path_inject = Some((skip - 1, kind));
            None
        } else {
            state.final_path_inject = None;
            Some(kind)
        }
    })
}

// ---------------------------------------------------------------------------
// Counters ("zero calls" assertions read these, never log text)
// ---------------------------------------------------------------------------

pub fn increment(name: &'static str) {
    with_state(|state| *state.counters.entry(name).or_insert(0) += 1);
}

pub fn counter(name: &'static str) -> u64 {
    with_state(|state| *state.counters.get(name).unwrap_or(&0))
}

// ---------------------------------------------------------------------------
// Statement error injection (recent tail corruption)
// ---------------------------------------------------------------------------

pub fn set_statement_error(statement: &'static str, code: Option<ErrorCode>) {
    with_state(|state| match code {
        Some(code) => {
            state.statement_errors.insert(statement, code);
        }
        None => {
            state.statement_errors.remove(statement);
        }
    });
}

pub fn injected_statement_error(statement: &'static str) -> Option<ErrorCode> {
    with_state(|state| {
        if let Some(code) = state.statement_errors_once.remove(statement) {
            return Some(code);
        }
        state.statement_errors.get(statement).copied()
    })
}

/// Arm a one-shot statement failure: only the next `statement` execution fails,
/// so a per-session corruption fixture can leave other sessions readable.
pub fn set_statement_error_once(statement: &'static str, code: Option<ErrorCode>) {
    with_state(|state| match code {
        Some(code) => {
            state.statement_errors_once.insert(statement, code);
        }
        None => {
            state.statement_errors_once.remove(statement);
        }
    });
}
