"""Offline P1-P3 engine for the suite-recall active-recall workflow.

This module is standard-library only.  It keeps derived scenario/candidate
views, review decisions and optional profile controls in an explicit,
independent state directory.  Candidate ingestion and rejection qualification
use the existing ``agent-memory learning`` CLI (real channel, real database);
this module never reads or writes ``learning.db`` directly.

Contracts are versioned and strict: unknown fields, duplicate JSON keys,
non-RFC3339 timestamps, relative/``~`` roots and overlapping roots are rejected
before any write.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import tempfile
import unicodedata
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

INPUT_CONTRACT = "suite-recall.input"
OUTPUT_VERSION = 1
STATE_CONTRACT = "suite-recall.state"
DECISIONS_CONTRACT = "suite-recall.decisions"
PROFILE_CONTROLS_CONTRACT = "suite-recall.profile-controls"
ERROR_CONTRACT = "suite-recall.error"
QUERY_CONTRACT = "suite-recall.query"
SYNC_CONTRACT = "suite-recall.sync"
REVIEW_CONTRACT = "suite-recall.review"
PROFILE_CONTRACT = "suite-recall.profile"
VIEW_CONTRACT = "suite-recall.view"

STATE_FILE = "state.json"
DECISIONS_FILE = "decisions.json"
PROFILE_CONTROLS_FILE = "profile_controls.json"
SYNC_SENTINEL_FILE = "sync_in_progress.json"
WORK_DIR = "work"
SYNC_SENTINEL_CONTRACT = "suite-recall.sync-in-progress"
PROVENANCE_BOUNDARY = (
    "explicit synthetic input only: evidence references must use synthetic:// and source "
    "labels are self-declared, not verified against a committed archive or Learning gate"
)

EXTRACTOR = "suite-recall.extractor/1"
TARGET_PROFILE = "user_profile"
TARGET_FEEDBACK = "feedback"

ROLE_VALUES = {"user", "assistant", "system", "tool", "synthetic"}
SESSION_KINDS = {"interactive", "cron", "heartbeat", "subagent", "other", "unknown"}
ORIGIN_CLASSES = {"owner", "agent_derived", "external", "runtime", "unknown"}
EVIDENCE_KINDS = {
    "user_statement", "correction", "approval", "execution_result",
    "test_result", "external_material", "recalled_material", "unknown",
}
ACTION_VALUES = {"approve", "reject", "defer", "clear"}
PROFILE_ACTIONS = {"enable", "disable"}

ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$")
RFC3339_RE = re.compile(
    r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,6}))?(Z|[+-]\d{2}:\d{2})$"
)

# Deterministic extraction patterns.  A message must match one of these
# explicit markers; role/source checks and speculative-language rejection run
# first.
EXTRACTION_PATTERNS: list[tuple[str, re.Pattern[str], str]] = [
    ("zh_explicit_preference", re.compile(r"^(?:我)?明确偏好\s*[:：]\s*(.+)$"), TARGET_PROFILE),
    ("zh_preference", re.compile(r"^偏好\s*[:：]\s*(.+)$"), TARGET_PROFILE),
    ("en_explicit_preference", re.compile(r"^I\s+explicitly\s+prefer\s+(.+)$", re.I), TARGET_PROFILE),
    ("en_preference", re.compile(r"^Preference\s*:\s*(.+)$", re.I), TARGET_PROFILE),
    ("zh_remember", re.compile(r"^(?:请)?记住\s*[:：]\s*(.+)$"), TARGET_FEEDBACK),
    ("zh_rule", re.compile(r"^规则\s*[:：]\s*(.+)$"), TARGET_FEEDBACK),
    ("zh_always", re.compile(r"^(?:以后)?请始终\s*[:：]?\s*(.+)$"), TARGET_FEEDBACK),
    ("zh_correction", re.compile(r"^(?:更正|纠正)\s*[:：]\s*(.+)$"), TARGET_FEEDBACK),
    ("en_remember", re.compile(r"^Remember\s*:\s*(.+)$", re.I), TARGET_FEEDBACK),
    ("en_always", re.compile(r"^Always\s+(.+)$", re.I), TARGET_FEEDBACK),
    ("en_correction", re.compile(r"^Correction\s*:\s*(.+)$", re.I), TARGET_FEEDBACK),
]
PREFERENCE_RULES = {
    "zh_explicit_preference", "zh_preference",
    "en_explicit_preference", "en_preference",
}

SPECULATION_ZH = (
    "可能", "也许", "大概", "或许", "猜测", "猜猜", "推测", "好像", "似乎",
    "不确定", "说不定", "假设", "如果", "大概吧",
)
SPECULATION_EN_RE = re.compile(
    r"\b(?:maybe|perhaps|probably|possibly|guess|guessing|might|could|not\s+sure)\b",
    re.I,
)
QUESTION_ZH_RE = re.compile(
    r"(?:是否|是不是|能不能|可不可以|要不要|行不行|会不会|有没有|好不好|对不对|"
    r"为什么|為何|为何|怎么|怎樣|怎样|如何|什么|什麼|哪些|哪个|哪個|哪种|哪種|谁|誰)"
)
QUESTION_EN_RE = re.compile(
    r"^(?:(?:is|are|am|was|were|do|does|did|can|could|should|would|will|shall|may|might|"
    r"have|has|had)\s+\S"
    r"|(?:what|which|who|whom|whose|where|when|why|how)\b)",
    re.I,
)
NON_OWNER_ACTOR_TOKENS = {
    "assistant", "tool", "system", "runtime", "external", "cron", "heartbeat",
    "subagent", "recalled", "injection", "agent", "bot", "unknown", "nonowner",
    "non-owner", "machine", "automated", "ai", "llm", "model", "helper",
}
NON_OWNER_ACTOR_SUBSTRINGS = ("助手",)


class ToolError(Exception):
    """Stable local error with a CLI exit code and UI HTTP status."""

    def __init__(
        self,
        code: str,
        message: str,
        *,
        exit_code: int = 2,
        http_status: int = 400,
        details: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code
        self.http_status = http_status
        self.details = details or {}

    def payload(self) -> dict[str, Any]:
        error: dict[str, Any] = {"code": self.code, "message": self.message}
        if self.details:
            error["details"] = self.details
        return {
            "contract": ERROR_CONTRACT,
            "version": OUTPUT_VERSION,
            "ok": False,
            "error": error,
        }


# ---------------------------------------------------------------------------
# Strict JSON, time and path helpers
# ---------------------------------------------------------------------------


def _no_duplicate_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON object key {key!r}")
        result[key] = value
    return result


def _reject_constant(value: str) -> None:
    raise ValueError(f"non-finite JSON constant {value!r} is not allowed")


def strict_json_loads(text: str) -> Any:
    return json.loads(
        text,
        object_pairs_hook=_no_duplicate_object,
        parse_constant=_reject_constant,
    )


def read_json_file(path: Path, *, code: str, label: str) -> Any:
    try:
        text = path.read_text(encoding="utf-8")
    except UnicodeDecodeError as exc:
        raise ToolError(code, f"{label} is not valid UTF-8: {exc}", exit_code=2) from exc
    except OSError as exc:
        raise ToolError(code, f"cannot read {label}: {exc}", exit_code=3, http_status=500) from exc
    try:
        return strict_json_loads(text)
    except (json.JSONDecodeError, ValueError) as exc:
        raise ToolError(code, f"{label} is not valid strict JSON: {exc}", exit_code=2) from exc


def parse_rfc3339(value: Any, where: str) -> datetime:
    if type(value) is not str:
        raise ToolError("INPUT_INVALID", f"{where} must be an RFC3339 string")
    match = RFC3339_RE.match(value)
    if not match:
        raise ToolError("INPUT_INVALID", f"{where} must be RFC3339 with timezone, got {value!r}")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError as exc:
        raise ToolError("INPUT_INVALID", f"{where} is not a valid timestamp: {exc}") from exc
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ToolError("INPUT_INVALID", f"{where} must include a UTC offset or Z")
    return parsed.astimezone(timezone.utc)


def fmt_time(value: datetime) -> str:
    return value.astimezone(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def now_utc(now: str | datetime | None = None) -> datetime:
    if now is None:
        return datetime.now(timezone.utc)
    if isinstance(now, datetime):
        if now.tzinfo is None:
            raise ToolError("INVALID_USAGE", "--now must include timezone information")
        return now.astimezone(timezone.utc)
    try:
        return parse_rfc3339(now, "--now")
    except ToolError as exc:
        raise ToolError("INVALID_USAGE", exc.message, exit_code=2) from exc


def normalize_identity(value: str) -> str:
    """Mirror Learning's identity normalization: trim, ASCII-fold, collapse spaces."""
    out: list[str] = []
    pending_space = False
    for ch in value.strip():
        if ch.isspace():
            pending_space = True
            continue
        if pending_space and out:
            out.append(" ")
        pending_space = False
        out.append(ch.lower() if "A" <= ch <= "Z" else ch)
    return "".join(out)


def normalize_rejection(value: str) -> str:
    """Close match to Learning's normalize_for_rejection (NFKC, alnum, ASCII lower)."""
    folded = unicodedata.normalize("NFKC", value)
    return "".join(
        ch.lower() if "A" <= ch <= "Z" else ch
        for ch in folded
        if ch.isalnum()
    )


def compact_json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def candidate_id_for(claim: str, target_kind: str, proposed_target: str) -> str:
    identity = compact_json([
        normalize_identity(claim), target_kind, normalize_identity(proposed_target)
    ])
    return "cand_" + hashlib.sha256(identity.encode("utf-8")).hexdigest()[:32]


def candidate_key_for(claim: str, target_kind: str, proposed_target: str) -> str:
    return "sr_" + candidate_id_for(claim, target_kind, proposed_target)[5:29]


def rejection_key_for(claim: str) -> str:
    norm = normalize_rejection(claim)
    return "rej_" + hashlib.sha256(norm.encode("utf-8")).hexdigest()[:24]


def _has_forbidden_control(text: str) -> bool:
    return any(unicodedata.category(ch) in {"Cc", "Cf", "Cs", "Zl", "Zp"} for ch in text)


def _has_directed_cycle(edges: dict[str, list[str]]) -> bool:
    """Return True when a directed graph (node -> targets) contains a cycle."""
    indegree = {node: 0 for node in edges}
    for targets in edges.values():
        for target in targets:
            if target in indegree:
                indegree[target] += 1
    queue = [node for node, degree in indegree.items() if degree == 0]
    visited = 0
    while queue:
        node = queue.pop()
        visited += 1
        for target in edges.get(node, []):
            if target not in indegree:
                continue
            indegree[target] -= 1
            if indegree[target] == 0:
                queue.append(target)
    return visited != len(indegree)


def _strip_terminal_punctuation(text: str) -> str:
    stripped = text.strip()
    trailing = "。．.!！…~～\"'”’」』）)]}"
    while stripped and stripped[-1] in trailing:
        stripped = stripped[:-1].rstrip()
    return stripped


def _is_question_like(text: str) -> bool:
    """Conservative question detector that does not depend on a question mark."""
    raw = text.strip()
    if not raw:
        return False
    if "?" in raw or "？" in raw:
        return True
    core = _strip_terminal_punctuation(raw)
    if not core:
        return False
    if core.endswith(("吗", "嗎", "麼", "么", "呢")):
        return True
    if QUESTION_ZH_RE.search(core):
        return True
    if QUESTION_EN_RE.search(core):
        return True
    return False


def _actor_contradicts_owner(actor: str) -> bool:
    folded = actor.casefold()
    tokens = [token for token in re.split(r"[^a-z0-9-]+", folded) if token]
    flattened: set[str] = set()
    for token in tokens:
        flattened.update(part for part in token.split("-") if part)
        flattened.add(token)
    if flattened & NON_OWNER_ACTOR_TOKENS:
        return True
    return any(marker in folded for marker in NON_OWNER_ACTOR_SUBSTRINGS)


def require_text(
    value: Any,
    where: str,
    max_len: int,
    *,
    allow_empty: bool = False,
    code: str = "INPUT_INVALID",
    exit_code: int = 2,
) -> str:
    if type(value) is not str:
        raise ToolError(code, f"{where} must be a string", exit_code=exit_code)
    if _has_forbidden_control(value):
        raise ToolError(
            code,
            f"{where} must not contain control, format, surrogate or line-separator characters",
            exit_code=exit_code,
        )
    trimmed = value.strip()
    if not allow_empty and not trimmed:
        raise ToolError(code, f"{where} must not be empty", exit_code=exit_code)
    if len(trimmed) > max_len:
        raise ToolError(
            code, f"{where} must be at most {max_len} characters", exit_code=exit_code
        )
    return trimmed


def validate_id(value: Any, where: str) -> str:
    text = require_text(value, where, 64)
    if not ID_RE.fullmatch(text):
        raise ToolError(
            "INPUT_INVALID",
            f"{where} must match [A-Za-z0-9][A-Za-z0-9_.-]{{0,63}}, got {text!r}",
        )
    return text


def check_keys(
    obj: Any,
    where: str,
    required: set[str],
    optional: set[str] | None = None,
    *,
    code: str = "INPUT_INVALID",
    exit_code: int = 2,
) -> dict[str, Any]:
    if type(obj) is not dict:
        raise ToolError(code, f"{where} must be a JSON object", exit_code=exit_code)
    optional = optional or set()
    keys = set(obj)
    missing = sorted(required - keys)
    unknown = sorted(keys - required - optional)
    if missing:
        raise ToolError(
            code, f"{where} is missing required field(s): {', '.join(missing)}", exit_code=exit_code
        )
    if unknown:
        raise ToolError(
            code, f"{where} has unknown field(s): {', '.join(unknown)}", exit_code=exit_code
        )
    return obj


def resolve_explicit_root(raw: str | os.PathLike[str], field: str) -> Path:
    text = str(raw) if raw is not None else ""
    if not text.strip():
        raise ToolError("ROOT_INVALID", f"{field} must be an explicit absolute path (empty)")
    if text.strip().startswith("~"):
        raise ToolError("ROOT_INVALID", f"{field} must be explicit; '~' is never expanded")
    path = Path(text)
    if not path.is_absolute():
        raise ToolError("ROOT_INVALID", f"{field} must be absolute, got {text!r}")
    try:
        resolved = path.resolve(strict=False)
    except OSError as exc:
        raise ToolError("ROOT_INVALID", f"{field} cannot be resolved: {exc}", exit_code=3) from exc
    return resolved


def _norm_path_key(path: Path) -> str:
    return os.path.normcase(str(path))


def paths_overlap(left: Path, right: Path) -> bool:
    lkey, rkey = _norm_path_key(left), _norm_path_key(right)
    if lkey == rkey:
        return True
    lparts = left.parts
    rparts = right.parts
    # Windows drive letters can differ only by case; compare normalized string prefixes.
    lprefix = lkey.rstrip("\\/") + os.sep
    rprefix = rkey.rstrip("\\/") + os.sep
    return rkey.startswith(lprefix) or lkey.startswith(rprefix)


def validate_roots(
    state_dir: str | os.PathLike[str],
    learning_root: str | os.PathLike[str],
    *,
    must_exist_state: bool = False,
) -> tuple[Path, Path]:
    state = resolve_explicit_root(state_dir, "--state-dir")
    learning = resolve_explicit_root(learning_root, "--learning-root")
    if paths_overlap(state, learning):
        raise ToolError(
            "ROOT_OVERLAP",
            "--state-dir and --learning-root must be disjoint (neither may contain the other)",
        )
    if state.exists() and not state.is_dir():
        raise ToolError("ROOT_INVALID", f"--state-dir is not a directory: {state}", exit_code=3)
    if learning.exists() and not learning.is_dir():
        raise ToolError("ROOT_INVALID", f"--learning-root is not a directory: {learning}", exit_code=3)
    if must_exist_state and not state.is_dir():
        raise ToolError(
            "STATE_MISSING",
            f"state directory does not exist: {state}; run `sync` first",
            exit_code=3,
            http_status=404,
        )
    return state, learning


def repo_learning_bin() -> Path:
    return Path(__file__).resolve().parent.parent / "assets" / "dist" / "agent-memory" / "agent-memory.exe"


def resolve_learning_bin(raw: str | None) -> Path:
    candidate = Path(raw) if raw else repo_learning_bin()
    if not candidate.is_absolute():
        candidate = candidate.resolve(strict=False)
    if not candidate.is_file():
        raise ToolError(
            "LEARNING_BIN_INVALID",
            f"agent-memory Learning binary not found: {candidate}",
            exit_code=3,
            http_status=500,
        )
    return candidate


def atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=path.name + ".tmp-", dir=str(path.parent))
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, path)
    finally:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass


def atomic_write_json(path: Path, value: Any) -> None:
    atomic_write_text(path, json.dumps(value, ensure_ascii=False, indent=2) + "\n")


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


# ---------------------------------------------------------------------------
# Versioned input contract v1
# ---------------------------------------------------------------------------


def validate_input(doc: Any) -> dict[str, Any]:
    """Validate suite-recall.input v1 strictly and return a canonical copy."""
    check_keys(
        doc, "$", {
            "contract", "version", "created_at", "updated_at",
            "projects", "scenarios", "rules", "messages",
        }
    )
    if doc["contract"] != INPUT_CONTRACT:
        raise ToolError("INPUT_INVALID", f"$.contract must be {INPUT_CONTRACT!r}")
    if type(doc["version"]) is not int or doc["version"] != OUTPUT_VERSION:
        raise ToolError("INPUT_INVALID", f"$.version must be integer {OUTPUT_VERSION}")
    created = parse_rfc3339(doc["created_at"], "$.created_at")
    updated = parse_rfc3339(doc["updated_at"], "$.updated_at")
    if created > updated:
        raise ToolError("INPUT_INVALID", "$.created_at must not be later than $.updated_at")

    for array_name in ("projects", "scenarios", "rules", "messages"):
        if type(doc[array_name]) is not list:
            raise ToolError("INPUT_INVALID", f"$.{array_name} must be an array")

    projects: list[dict[str, Any]] = []
    project_ids: set[str] = set()
    for index, raw in enumerate(doc["projects"]):
        where = f"$.projects[{index}]"
        check_keys(raw, where, {"project_id", "name"})
        project_id = validate_id(raw["project_id"], f"{where}.project_id")
        if project_id in project_ids:
            raise ToolError("INPUT_INVALID", f"duplicate project_id {project_id!r}")
        project_ids.add(project_id)
        projects.append({
            "project_id": project_id,
            "name": require_text(raw["name"], f"{where}.name", 120),
        })

    scenarios: list[dict[str, Any]] = []
    scenario_map: dict[str, dict[str, Any]] = {}
    for index, raw in enumerate(doc["scenarios"]):
        where = f"$.scenarios[{index}]"
        check_keys(raw, where, {"scenario_id", "project_id", "title", "summary"}, {"expires_at"})
        scenario_id = validate_id(raw["scenario_id"], f"{where}.scenario_id")
        if scenario_id in scenario_map:
            raise ToolError("INPUT_INVALID", f"duplicate scenario_id {scenario_id!r}")
        project_id = validate_id(raw["project_id"], f"{where}.project_id")
        if project_id not in project_ids:
            raise ToolError("INPUT_INVALID", f"{where}.project_id references unknown project {project_id!r}")
        expires_raw = raw.get("expires_at")
        expires_at = None
        if expires_raw is not None:
            expires_at = fmt_time(parse_rfc3339(expires_raw, f"{where}.expires_at"))
        scenario = {
            "scenario_id": scenario_id,
            "project_id": project_id,
            "title": require_text(raw["title"], f"{where}.title", 160),
            "summary": require_text(raw["summary"], f"{where}.summary", 1000),
            "expires_at": expires_at,
        }
        scenarios.append(scenario)
        scenario_map[scenario_id] = scenario

    rules: list[dict[str, Any]] = []
    rule_ids: set[str] = set()
    for index, raw in enumerate(doc["rules"]):
        where = f"$.rules[{index}]"
        check_keys(raw, where, {"rule_id", "project_id", "topic", "statement"}, {"scenario_id"})
        rule_id = validate_id(raw["rule_id"], f"{where}.rule_id")
        if rule_id in rule_ids:
            raise ToolError("INPUT_INVALID", f"duplicate rule_id {rule_id!r}")
        rule_ids.add(rule_id)
        project_id = validate_id(raw["project_id"], f"{where}.project_id")
        if project_id not in project_ids:
            raise ToolError("INPUT_INVALID", f"{where}.project_id references unknown project {project_id!r}")
        scenario_id = raw.get("scenario_id")
        if scenario_id is not None:
            scenario_id = validate_id(scenario_id, f"{where}.scenario_id")
            scenario = scenario_map.get(scenario_id)
            if scenario is None:
                raise ToolError("INPUT_INVALID", f"{where}.scenario_id references unknown scenario {scenario_id!r}")
            if scenario["project_id"] != project_id:
                raise ToolError("INPUT_INVALID", f"{where}.scenario_id belongs to another project")
        rules.append({
            "rule_id": rule_id,
            "project_id": project_id,
            "scenario_id": scenario_id,
            "topic": require_text(raw["topic"], f"{where}.topic", 80),
            "statement": require_text(raw["statement"], f"{where}.statement", 500),
        })

    messages: list[dict[str, Any]] = []
    message_map: dict[str, dict[str, Any]] = {}
    for index, raw in enumerate(doc["messages"]):
        where = f"$.messages[{index}]"
        check_keys(
            raw, where,
            {"message_id", "project_id", "scenario_id", "topic", "role", "source", "text"},
            {"expires_at", "supersedes"},
        )
        message_id = validate_id(raw["message_id"], f"{where}.message_id")
        if message_id in message_map:
            raise ToolError("INPUT_INVALID", f"duplicate message_id {message_id!r}")
        project_id = validate_id(raw["project_id"], f"{where}.project_id")
        if project_id not in project_ids:
            raise ToolError("INPUT_INVALID", f"{where}.project_id references unknown project {project_id!r}")
        scenario_id = validate_id(raw["scenario_id"], f"{where}.scenario_id")
        scenario = scenario_map.get(scenario_id)
        if scenario is None:
            raise ToolError("INPUT_INVALID", f"{where}.scenario_id references unknown scenario {scenario_id!r}")
        if scenario["project_id"] != project_id:
            raise ToolError("INPUT_INVALID", f"{where}.scenario_id belongs to another project")
        topic = require_text(raw["topic"], f"{where}.topic", 80)
        role = raw["role"]
        if type(role) is not str or role not in ROLE_VALUES:
            raise ToolError("INPUT_INVALID", f"{where}.role must be one of {sorted(ROLE_VALUES)}")

        source_raw = raw["source"]
        swhere = f"{where}.source"
        check_keys(
            source_raw, swhere,
            {"ref", "actor", "archive_generation", "session_kind", "origin_class",
             "evidence_kind", "observed_at", "recall_taint"},
        )
        if type(source_raw["recall_taint"]) is not bool:
            raise ToolError("INPUT_INVALID", f"{swhere}.recall_taint must be a boolean")
        session_kind = source_raw["session_kind"]
        if type(session_kind) is not str or session_kind not in SESSION_KINDS:
            raise ToolError("INPUT_INVALID", f"{swhere}.session_kind is invalid")
        origin_class = source_raw["origin_class"]
        if type(origin_class) is not str or origin_class not in ORIGIN_CLASSES:
            raise ToolError("INPUT_INVALID", f"{swhere}.origin_class is invalid")
        evidence_kind = source_raw["evidence_kind"]
        if type(evidence_kind) is not str or evidence_kind not in EVIDENCE_KINDS:
            raise ToolError("INPUT_INVALID", f"{swhere}.evidence_kind is invalid")
        observed = parse_rfc3339(source_raw["observed_at"], f"{swhere}.observed_at")
        if observed < created or observed > updated:
            raise ToolError(
                "INPUT_INVALID",
                f"{swhere}.observed_at must be within [input.created_at, input.updated_at]",
            )
        ref_text = require_text(source_raw["ref"], f"{swhere}.ref", 500)
        if not ref_text.startswith("synthetic://") or not ref_text[len("synthetic://"):].strip():
            raise ToolError(
                "INPUT_INVALID",
                f"{swhere}.ref must use the explicit synthetic:// namespace; archive-record, "
                "unverified and other references are not accepted",
            )
        source = {
            "ref": ref_text,
            "actor": require_text(source_raw["actor"], f"{swhere}.actor", 120),
            "archive_generation": require_text(
                source_raw["archive_generation"], f"{swhere}.archive_generation", 80
            ),
            "session_kind": session_kind,
            "origin_class": origin_class,
            "evidence_kind": evidence_kind,
            "observed_at": fmt_time(observed),
            "recall_taint": source_raw["recall_taint"],
        }
        expires_raw = raw.get("expires_at")
        expires_at = None
        if expires_raw is not None:
            expires_dt = parse_rfc3339(expires_raw, f"{where}.expires_at")
            if expires_dt <= observed:
                raise ToolError("INPUT_INVALID", f"{where}.expires_at must be later than observed_at")
            expires_at = fmt_time(expires_dt)
        supersedes_raw = raw.get("supersedes", [])
        if type(supersedes_raw) is not list:
            raise ToolError("INPUT_INVALID", f"{where}.supersedes must be an array")
        supersedes: list[str] = []
        seen_supersedes: set[str] = set()
        for target_index, target in enumerate(supersedes_raw):
            target_id = validate_id(target, f"{where}.supersedes[{target_index}]")
            if target_id in seen_supersedes:
                raise ToolError("INPUT_INVALID", f"{where}.supersedes repeats {target_id!r}")
            seen_supersedes.add(target_id)
            supersedes.append(target_id)
        message = {
            "message_id": message_id,
            "project_id": project_id,
            "scenario_id": scenario_id,
            "topic": topic,
            "role": role,
            "source": source,
            "text": require_text(raw["text"], f"{where}.text", 2000),
            "expires_at": expires_at,
            "supersedes": supersedes,
        }
        messages.append(message)
        message_map[message_id] = message

    for message in messages:
        for target_id in message["supersedes"]:
            if target_id == message["message_id"]:
                raise ToolError("INPUT_INVALID", f"{message['message_id']!r} cannot supersede itself")
            target = message_map.get(target_id)
            if target is None:
                raise ToolError(
                    "INPUT_INVALID",
                    f"{message['message_id']!r} supersedes unknown message {target_id!r}",
                )
            if (
                target["project_id"] != message["project_id"]
                or target["scenario_id"] != message["scenario_id"]
            ):
                raise ToolError(
                    "INPUT_INVALID",
                    f"{message['message_id']!r} cannot supersede a message in another project or scenario",
                )
            if parse_rfc3339(target["source"]["observed_at"], "observed_at") > parse_rfc3339(
                message["source"]["observed_at"], "observed_at"
            ):
                raise ToolError(
                    "INPUT_INVALID",
                    f"{message['message_id']!r} cannot supersede later observation {target_id!r}",
                )

    edges = {
        message["message_id"]: [target for target in message["supersedes"]]
        for message in messages
    }
    if _has_directed_cycle(edges):
        raise ToolError(
            "INPUT_INVALID",
            "supersedes references form a directed cycle; explicit replacement must be acyclic",
        )

    return {
        "contract": INPUT_CONTRACT,
        "version": OUTPUT_VERSION,
        "created_at": fmt_time(created),
        "updated_at": fmt_time(updated),
        "projects": projects,
        "scenarios": scenarios,
        "rules": rules,
        "messages": messages,
    }


# ---------------------------------------------------------------------------
# Extraction
# ---------------------------------------------------------------------------


def _speculative(text: str) -> bool:
    if any(marker in text for marker in SPECULATION_ZH):
        return True
    return bool(SPECULATION_EN_RE.search(text))


def extract_candidates(doc: dict[str, Any]) -> dict[str, Any]:
    """Extract evidence-backed candidates and explicit skips from a validated input."""
    scenario_map = {item["scenario_id"]: item for item in doc["scenarios"]}
    skipped: list[dict[str, Any]] = []
    grouped: dict[str, dict[str, Any]] = {}
    message_to_candidate: dict[str, str] = {}
    ordered_messages = sorted(doc["messages"], key=lambda m: (m["source"]["observed_at"], m["message_id"]))

    for message in ordered_messages:
        source = message["source"]
        reason: str | None = None
        matched_rule: str | None = None
        matched_kind: str | None = None
        claim: str | None = None

        if message["role"] == "synthetic":
            reason = "synthetic_source"
        elif message["role"] != "user":
            reason = "non_user_role"
        elif source["recall_taint"]:
            reason = "tainted_source"
        elif source["origin_class"] != "owner":
            reason = "untrusted_source"
        elif source["session_kind"] != "interactive":
            reason = "non_interactive_source"
        elif source["evidence_kind"] not in {"user_statement", "correction", "approval"}:
            reason = "non_testimony_evidence_kind"
        elif _actor_contradicts_owner(source["actor"]):
            reason = "contradictory_source_labels"
        elif _speculative(message["text"]):
            reason = "speculative"
        elif _is_question_like(message["text"]):
            reason = "question_not_explicit_statement"
        else:
            for rule_name, pattern, target_kind in EXTRACTION_PATTERNS:
                match = pattern.match(message["text"])
                if match:
                    candidate_claim = match.group(1).strip()
                    if len(candidate_claim) > 500:
                        reason = "claim_too_long"
                    elif _has_forbidden_control(candidate_claim):
                        reason = "claim_invalid_text"
                    elif not normalize_rejection(candidate_claim):
                        reason = "claim_empty_after_normalization"
                    elif _speculative(candidate_claim):
                        reason = "speculative"
                    elif _is_question_like(candidate_claim):
                        reason = "question_not_explicit_statement"
                    else:
                        matched_rule = rule_name
                        matched_kind = target_kind
                        claim = candidate_claim
                    break
            if matched_rule is None and reason is None:
                reason = "no_explicit_marker"

        if reason is not None or claim is None or matched_kind is None or matched_rule is None:
            skipped.append({
                "message_id": message["message_id"],
                "project_id": message["project_id"],
                "scenario_id": message["scenario_id"],
                "topic": message["topic"],
                "role": message["role"],
                "reason": reason or "no_explicit_marker",
            })
            continue

        proposed_target = f"suite-recall/{message['project_id']}/{message['scenario_id']}/{message['topic']}"
        candidate_key = candidate_key_for(claim, matched_kind, proposed_target)
        learning_id = candidate_id_for(claim, matched_kind, proposed_target)
        evidence = {
            "ref": source["ref"],
            "span_sha256": sha256_text(message["text"]),
            "archive_generation": source["archive_generation"],
            "observed_at": source["observed_at"],
            "actor": source["actor"],
            "session_kind": source["session_kind"],
            "origin_class": source["origin_class"],
            "evidence_kind": source["evidence_kind"],
            "recall_taint": source["recall_taint"],
        }
        source_record = {
            "message_id": message["message_id"],
            "ref": source["ref"],
            "actor": source["actor"],
            "observed_at": source["observed_at"],
            "evidence_kind": source["evidence_kind"],
            "session_kind": source["session_kind"],
            "origin_class": source["origin_class"],
            "archive_generation": source["archive_generation"],
            "span_sha256": evidence["span_sha256"],
        }
        scenario = scenario_map[message["scenario_id"]]
        candidate_expiries = [value for value in (message["expires_at"], scenario["expires_at"]) if value]
        expires_at = min(candidate_expiries) if candidate_expiries else None

        bucket = grouped.get(candidate_key)
        if bucket is None:
            bucket = {
                "candidate_key": candidate_key,
                "rejection_key": rejection_key_for(claim),
                "learning_candidate_id": learning_id,
                "computed_learning_candidate_id": learning_id,
                "claim": claim,
                "target_kind": matched_kind,
                "explicit_preference": matched_rule in PREFERENCE_RULES,
                "extractor_rule": matched_rule,
                "project_id": message["project_id"],
                "scenario_id": message["scenario_id"],
                "topic": message["topic"],
                "proposed_target": proposed_target,
                "observed_at": source["observed_at"],
                "expires_at": expires_at,
                "evidence": [],
                "sources": [],
                "supersedes": set(),
                "superseded_by": set(),
                "ingest_blocked_by_rejection": False,
                "provenance_verified": False,
            }
            grouped[candidate_key] = bucket
        bucket["evidence"].append(evidence)
        bucket["sources"].append(source_record)
        if expires_at and (bucket["expires_at"] is None or expires_at < bucket["expires_at"]):
            bucket["expires_at"] = expires_at
        if source["observed_at"] > bucket["observed_at"]:
            # observed_at in the derived view is the latest supporting observation.
            bucket["observed_at"] = source["observed_at"]
        message_to_candidate[message["message_id"]] = candidate_key

    # Deduplicate evidence and sources deterministically.
    candidates: list[dict[str, Any]] = []
    for candidate_key in sorted(grouped):
        bucket = grouped[candidate_key]
        evidence_by_json: dict[str, dict[str, Any]] = {}
        for item in bucket["evidence"]:
            evidence_by_json.setdefault(compact_json(item), item)
        bucket["evidence"] = [
            evidence_by_json[key] for key in sorted(
                evidence_by_json, key=lambda k: (
                    json.loads(k)["observed_at"], json.loads(k)["ref"], k
                )
            )
        ]
        sources_by_id: dict[str, dict[str, Any]] = {}
        for source_item in bucket["sources"]:
            sources_by_id.setdefault(source_item["message_id"], source_item)
        bucket["sources"] = [sources_by_id[key] for key in sorted(sources_by_id)]
        bucket["supersedes"] = set()
        bucket["superseded_by"] = set()
        candidates.append(bucket)
    by_key = {candidate["candidate_key"]: candidate for candidate in candidates}

    # Apply explicit supersession links between extracted candidates.
    candidate_edges: dict[str, list[str]] = {key: [] for key in by_key}
    for message in doc["messages"]:
        current_key = message_to_candidate.get(message["message_id"])
        if current_key is None:
            continue
        for target_message_id in message["supersedes"]:
            target_key = message_to_candidate.get(target_message_id)
            if target_key is None:
                continue
            if target_key == current_key:
                raise ToolError(
                    "INPUT_INVALID",
                    f"message {message['message_id']!r} cannot supersede a message deriving "
                    "the same candidate",
                )
            by_key[target_key]["superseded_by"].add(current_key)
            by_key[current_key]["supersedes"].add(target_key)
            candidate_edges[current_key].append(target_key)
    if _has_directed_cycle(candidate_edges):
        raise ToolError(
            "INPUT_INVALID",
            "explicit replacement between derived candidates forms a directed cycle",
        )

    for candidate in candidates:
        candidate["supersedes"] = sorted(candidate["supersedes"])
        candidate["superseded_by"] = sorted(candidate["superseded_by"])

    return {
        "extractor": EXTRACTOR,
        "projects": doc["projects"],
        "scenarios": doc["scenarios"],
        "rules": doc["rules"],
        "candidates": candidates,
        "skipped": skipped,
    }


# ---------------------------------------------------------------------------
# Learning CLI integration (real channel; no direct DB access)
# ---------------------------------------------------------------------------


class LearningCallError(ToolError):
    def __init__(self, message: str, *, learning_code: str, learning_exit: int) -> None:
        super().__init__(
            "LEARNING_COMMAND_FAILED",
            message,
            exit_code=3,
            http_status=500,
            details={"learning_code": learning_code, "learning_exit": learning_exit},
        )
        self.learning_code = learning_code
        self.learning_exit = learning_exit


class LearningClient:
    """Thin subprocess client over the existing ``agent-memory learning`` CLI."""

    def __init__(self, root: Path, binary: Path, spool_dir: Path) -> None:
        self.root = root
        self.binary = binary
        self.spool_dir = spool_dir

    def _env(self) -> dict[str, str]:
        # Never hand the real HOME/USERPROFILE to the Learning subprocess.  The
        # learning root is explicit; only the minimum Windows process variables
        # are kept so the signed executable can start.
        allowed = (
            "SystemRoot", "WINDIR", "PATH", "PATHEXT", "COMSPEC",
            "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
        )
        return {key: os.environ[key] for key in allowed if key in os.environ}

    def _run(self, args: list[str], *, timeout: int = 45) -> dict[str, Any]:
        if self.spool_dir.is_dir():
            cwd = self.spool_dir
        elif self.spool_dir.parent.is_dir():
            cwd = self.spool_dir.parent
        else:
            cwd = self.binary.parent
        try:
            proc = subprocess.run(
                [str(self.binary), *args],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="strict",
                env=self._env(),
                cwd=str(cwd),
                timeout=timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            raise LearningCallError(
                f"agent-memory learning timed out after {timeout}s",
                learning_code="LEARNING_TIMEOUT",
                learning_exit=124,
            ) from exc
        except (OSError, UnicodeError) as exc:
            raise LearningCallError(
                f"cannot run agent-memory learning: {exc}",
                learning_code="LEARNING_EXEC_FAILED",
                learning_exit=127,
            ) from exc
        stdout = proc.stdout.strip()
        if proc.returncode != 0:
            code = f"LEARNING_EXIT_{proc.returncode}"
            message = proc.stderr.strip() or stdout or "agent-memory learning failed"
            try:
                parsed_err = json.loads(message.splitlines()[-1])
                if isinstance(parsed_err.get("error"), dict):
                    code = str(parsed_err["error"].get("code") or code)
                    message = str(parsed_err["error"].get("message") or message)
            except (ValueError, AttributeError, IndexError):
                pass
            raise LearningCallError(message, learning_code=code, learning_exit=proc.returncode)
        try:
            parsed = json.loads(stdout)
        except ValueError as exc:
            raise LearningCallError(
                f"agent-memory learning returned non-JSON stdout: {exc}",
                learning_code="LEARNING_OUTPUT_INVALID",
                learning_exit=proc.returncode,
            ) from exc
        if not isinstance(parsed, dict):
            raise LearningCallError(
                "agent-memory learning returned a non-object JSON value",
                learning_code="LEARNING_OUTPUT_INVALID",
                learning_exit=proc.returncode,
            )
        return parsed

    def init_store(self) -> dict[str, Any]:
        return self._run(["learning", "init", "--root", str(self.root)])

    def ingest_candidate(self, payload: dict[str, Any], candidate_key: str) -> dict[str, Any]:
        self.spool_dir.mkdir(parents=True, exist_ok=True)
        spool = self.spool_dir / f"candidate-{candidate_key}.json"
        atomic_write_json(spool, payload)
        try:
            return self._run([
                "learning", "ingest",
                "--root", str(self.root),
                "--candidate", "@" + str(spool),
            ])
        finally:
            try:
                spool.unlink(missing_ok=True)
            except OSError:
                pass

    def qualified(self) -> dict[str, Any]:
        return self._run([
            "learning", "qualified",
            "--root", str(self.root),
            "--json",
            "--limit", "100000",
        ])

    def show_candidate(self, learning_candidate_id: str) -> dict[str, Any]:
        return self._run([
            "learning", "show",
            "--root", str(self.root),
            "--candidate-id", learning_candidate_id,
        ])

    def find_existing_candidate(self, learning_candidate_id: str) -> dict[str, Any] | None:
        """Return the stored candidate record, or None when Learning has no such id."""
        try:
            shown = self.show_candidate(learning_candidate_id)
        except LearningCallError as exc:
            if exc.learning_code == "CANDIDATE_NOT_FOUND":
                return None
            raise
        record = shown.get("candidate")
        if not isinstance(record, dict):
            raise LearningCallError(
                "learning show output has no candidate object",
                learning_code="LEARNING_OUTPUT_INVALID",
                learning_exit=0,
            )
        if record.get("candidate_id") != learning_candidate_id:
            raise LearningCallError(
                "learning show returned a different candidate_id",
                learning_code="LEARNING_ID_MISMATCH",
                learning_exit=0,
            )
        return record


    def qualify(
        self,
        learning_candidate_id: str,
        state: str,
        actor: str,
        *,
        basis: str = "",
        counterexample: str = "",
        owner: str = "",
        trigger: str = "",
    ) -> dict[str, Any]:
        args = [
            "learning", "qualify",
            "--root", str(self.root),
            "--candidate-id", learning_candidate_id,
            "--state", state,
            "--actor", actor,
        ]
        if basis:
            args += ["--basis", basis]
        if counterexample:
            args += ["--counterexample", counterexample]
        if owner:
            args += ["--owner", owner]
        if trigger:
            args += ["--trigger", trigger]
        return self._run(args)


def _qualification_details(shown: dict[str, Any]) -> dict[str, Any]:
    """Extract the current qualification state and latest event sequence from ``learning show``."""
    qualification = shown.get("qualification")
    if not isinstance(qualification, dict):
        raise LearningCallError(
            "learning show output has no qualification object",
            learning_code="LEARNING_OUTPUT_INVALID",
            learning_exit=0,
        )
    latest = qualification.get("latest")
    history = qualification.get("history")
    if latest is None:
        return {"state": str(qualification.get("state") or "open"), "latest_event_seq": 0, "history_states": []}
    if not isinstance(latest, dict) or type(latest.get("event_seq")) is not int:
        raise LearningCallError(
            "learning show qualification.latest has no integer event_seq",
            learning_code="LEARNING_OUTPUT_INVALID",
            learning_exit=0,
        )
    states: list[str] = []
    if isinstance(history, list):
        for row in history:
            if isinstance(row, dict) and isinstance(row.get("state"), str):
                states.append(row["state"])
    return {
        "state": str(qualification.get("state") or latest.get("state") or "open"),
        "latest_event_seq": latest["event_seq"],
        "history_states": states,
    }


def _learning_state_map(client: LearningClient) -> dict[str, dict[str, Any]]:
    report = client.qualified()
    entries = report.get("qualified")
    if not isinstance(entries, list):
        raise LearningCallError(
            "learning qualified output has no qualified array",
            learning_code="LEARNING_OUTPUT_INVALID",
            learning_exit=0,
        )
    result: dict[str, dict[str, Any]] = {}
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("candidate_id"), str):
            continue
        result[entry["candidate_id"]] = entry
    return result


def build_learning_payload(
    doc: dict[str, Any],
    candidate: dict[str, Any],
    existing: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Build the strict Learning candidate v1 payload for one extracted candidate.

    When Learning already holds the deterministic candidate id, the first
    ``created_at`` is reused verbatim and the current revision is fetched so a
    rebuild never blindly resubmits revision 1.  A raw claim / target /
    applicability change under the same normalized identity becomes
    ``current + 1`` with a non-decreasing ``updated_at``.
    """
    evidence = candidate["evidence"]
    evidence_digest = sha256_text(compact_json(evidence))
    learning_id = candidate_id_for(
        candidate["claim"], candidate["target_kind"], candidate["proposed_target"]
    )
    checkpoint = (
        f"suite-recall:{learning_id}:{doc['updated_at']}:{evidence_digest[:24]}"
    )
    applicability = [
        f"project:{candidate['project_id']}",
        f"scenario:{candidate['scenario_id']}",
        f"topic:{candidate['topic']}",
    ]
    payload: dict[str, Any] = {
        "schema_version": 1,
        "candidate_id": learning_id,
        "revision": 1,
        "status": "candidate",
        "claim": candidate["claim"],
        "target_kind": candidate["target_kind"],
        "proposed_target": candidate["proposed_target"],
        "applicability": applicability,
        "counterexamples": [],
        "unknowns": [],
        "evidence": evidence,
        "contradicting_evidence": [],
        "dedup": {"query": "", "matches": [], "disposition": "pending", "checked_at": None},
        "reuse": [],
        "validation": [],
        "promotion": {"approval": None, "apply": None, "verification": None},
        "ingestions": [],
        "source_checkpoint": checkpoint,
        "extractor": EXTRACTOR,
        "created_at": doc["created_at"],
        "updated_at": doc["updated_at"],
    }
    if existing is None:
        return payload

    stored_revision = existing.get("revision")
    if type(stored_revision) is not int or stored_revision < 1:
        raise LearningCallError(
            "learning show candidate.revision is not a positive integer",
            learning_code="LEARNING_OUTPUT_INVALID",
            learning_exit=0,
        )
    for field in ("claim", "proposed_target", "created_at", "updated_at"):
        if type(existing.get(field)) is not str:
            raise LearningCallError(
                f"learning show candidate.{field} is not a string",
                learning_code="LEARNING_OUTPUT_INVALID",
                learning_exit=0,
            )
    stored_applicability = existing.get("applicability")
    if not isinstance(stored_applicability, list):
        raise LearningCallError(
            "learning show candidate.applicability is not an array",
            learning_code="LEARNING_OUTPUT_INVALID",
            learning_exit=0,
        )
    stored_updated = parse_rfc3339(existing["updated_at"], "stored candidate updated_at")
    incoming_updated = parse_rfc3339(doc["updated_at"], "$.updated_at")
    payload["created_at"] = existing["created_at"]
    payload["updated_at"] = fmt_time(max(stored_updated, incoming_updated))
    content_changed = any([
        existing["claim"] != payload["claim"],
        existing["proposed_target"] != payload["proposed_target"],
        existing.get("target_kind") != payload["target_kind"],
        stored_applicability != payload["applicability"],
        existing.get("counterexamples", []) != payload["counterexamples"],
        existing.get("unknowns", []) != payload["unknowns"],
        existing.get("promotion", payload["promotion"]) != payload["promotion"],
    ])
    payload["revision"] = stored_revision + 1 if content_changed else stored_revision
    return payload


def read_input_document(path: Path) -> tuple[Any, str]:
    """Read input bytes once; parse strict JSON and hash the same byte string."""
    try:
        raw_bytes = path.read_bytes()
    except OSError as exc:
        raise ToolError(
            "INPUT_INVALID", f"cannot read input: {exc}", exit_code=3, http_status=500
        ) from exc
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ToolError("INPUT_INVALID", f"input is not valid UTF-8: {exc}", exit_code=2) from exc
    try:
        doc = strict_json_loads(text)
    except (json.JSONDecodeError, ValueError) as exc:
        raise ToolError("INPUT_INVALID", f"input is not valid strict JSON: {exc}", exit_code=2) from exc
    return doc, hashlib.sha256(raw_bytes).hexdigest()


def sync_input(
    input_path: Path,
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None = None,
    now: str | datetime | None = None,
) -> dict[str, Any]:
    """Validate input, extract, ingest through Learning and persist derived state."""
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    raw_document, input_sha256 = read_input_document(input_path)
    validated = validate_input(raw_document)
    extraction = extract_candidates(validated)
    evaluated_at = now_utc(now)

    # The Learning root may be created by the existing learning init command.
    init_client = LearningClient(learning_root, learning_bin, state_dir / WORK_DIR)
    init_client.init_store()
    state_dir.mkdir(parents=True, exist_ok=True)
    work_dir = state_dir / WORK_DIR
    work_dir.mkdir(parents=True, exist_ok=True)
    client = LearningClient(learning_root, learning_bin, work_dir)

    # Read-only preflight: fetch every existing candidate's current revision,
    # immutable creation time and raw content before any write.  This lets a
    # rebuild reuse the stored revision and a first sync stay revision 1.
    existing_records: dict[str, dict[str, Any] | None] = {}
    for candidate in extraction["candidates"]:
        existing_records[candidate["candidate_key"]] = client.find_existing_candidate(
            candidate["computed_learning_candidate_id"]
        )
    payloads = {
        candidate["candidate_key"]: build_learning_payload(
            validated, candidate, existing=existing_records[candidate["candidate_key"]]
        )
        for candidate in extraction["candidates"]
    }

    # From here on Learning may change.  The sentinel makes an interrupted
    # multi-candidate sync fail closed: load_state refuses the old state.json
    # until a successful sync writes fresh state and removes the sentinel.
    sentinel_path = state_dir / SYNC_SENTINEL_FILE
    sentinel = {
        "contract": SYNC_SENTINEL_CONTRACT,
        "version": OUTPUT_VERSION,
        "started_at": fmt_time(evaluated_at),
        "input_sha256": input_sha256,
    }
    atomic_write_json(sentinel_path, sentinel)

    actions: list[dict[str, Any]] = []
    rejected_index: dict[str, dict[str, Any]] | None = None
    candidates: list[dict[str, Any]] = []
    for candidate in extraction["candidates"]:
        candidate = dict(candidate)
        payload = payloads[candidate["candidate_key"]]
        try:
            outcome = client.ingest_candidate(payload, candidate["candidate_key"])
        except LearningCallError as exc:
            if exc.learning_code != "REJECTED_CLAIM_MATCH":
                raise
            if rejected_index is None:
                qualified = client.qualified()
                rejected_index = {}
                for entry in qualified.get("qualified", []):
                    if isinstance(entry, dict) and entry.get("state") == "rejected":
                        norm = normalize_rejection(str(entry.get("claim", "")))
                        if norm:
                            rejected_index.setdefault(norm, entry)
            norm = normalize_rejection(candidate["claim"])
            matched = rejected_index.get(norm)
            if matched is None:
                raise
            candidate["learning_candidate_id"] = matched["candidate_id"]
            candidate["ingest_blocked_by_rejection"] = True
            action = {
                "candidate_key": candidate["candidate_key"],
                "learning_candidate_id": matched["candidate_id"],
                "outcome": "blocked_by_rejection",
                "replayed": False,
                "evidence_added": 0,
                "learning_code": "REJECTED_CLAIM_MATCH",
            }
        else:
            outcome_id = outcome.get("candidate_id")
            if outcome_id != candidate["computed_learning_candidate_id"]:
                raise LearningCallError(
                    "Learning returned a candidate_id that differs from the deterministic id",
                    learning_code="LEARNING_ID_MISMATCH",
                    learning_exit=0,
                )
            candidate["learning_candidate_id"] = outcome_id
            candidate["ingest_blocked_by_rejection"] = False
            action = {
                "candidate_key": candidate["candidate_key"],
                "learning_candidate_id": outcome_id,
                "outcome": "ok",
                "replayed": bool(outcome.get("replayed")),
                "evidence_added": int(outcome.get("evidence_added", 0)),
                "revision": outcome.get("revision"),
            }
        actions.append(action)
        candidates.append(candidate)

    state = {
        "contract": STATE_CONTRACT,
        "version": OUTPUT_VERSION,
        "synced_at": fmt_time(evaluated_at),
        "input": {
            "created_at": validated["created_at"],
            "updated_at": validated["updated_at"],
            "sha256": input_sha256,
        },
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "extractor": EXTRACTOR,
        "projects": validated["projects"],
        "scenarios": validated["scenarios"],
        "rules": validated["rules"],
        "candidates": candidates,
        "skipped": extraction["skipped"],
        "ingest_summary": {
            "total": len(actions),
            "replayed": sum(1 for item in actions if item.get("replayed")),
            "blocked_by_rejection": sum(
                1 for item in actions if item["outcome"] == "blocked_by_rejection"
            ),
        },
    }
    atomic_write_json(state_dir / STATE_FILE, state)
    sentinel_path.unlink(missing_ok=True)

    return {
        "contract": SYNC_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "synced_at": fmt_time(evaluated_at),
        "state_dir": str(state_dir),
        "learning_root": str(learning_root),
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "input": state["input"],
        "counts": {
            "projects": len(state["projects"]),
            "scenarios": len(state["scenarios"]),
            "rules": len(state["rules"]),
            "candidates": len(candidates),
            "skipped": len(state["skipped"]),
            "ingested_ok": sum(1 for item in actions if item["outcome"] == "ok"),
            "replayed": sum(1 for item in actions if item.get("replayed")),
            "blocked_by_rejection": sum(
                1 for item in actions if item["outcome"] == "blocked_by_rejection"
            ),
        },
        "actions": actions,
        "skipped": state["skipped"],
        "candidates": [
            {
                "candidate_key": item["candidate_key"],
                "learning_candidate_id": item["learning_candidate_id"],
                "claim": item["claim"],
                "target_kind": item["target_kind"],
                "project_id": item["project_id"],
                "scenario_id": item["scenario_id"],
                "topic": item["topic"],
                "provenance_verified": False,
            }
            for item in candidates
        ],
    }


# ---------------------------------------------------------------------------
# Derived state, decisions ledger and profile controls
# ---------------------------------------------------------------------------


def _strict_load_json(path: Path, code: str, label: str) -> Any:
    return read_json_file(path, code=code, label=label)


def load_state(state_dir: Path) -> dict[str, Any]:
    path = state_dir / STATE_FILE
    sentinel_path = state_dir / SYNC_SENTINEL_FILE
    if sentinel_path.exists():
        raise ToolError(
            "SYNC_IN_PROGRESS",
            f"derived state is unavailable because a sync did not complete ({sentinel_path}); "
            "rerun `sync` to recover",
            exit_code=3,
            http_status=409,
        )
    if not path.is_file():
        raise ToolError(
            "STATE_MISSING",
            f"derived state is missing: {path}; run `sync` first",
            exit_code=3,
            http_status=404,
        )
    try:
        state = _strict_load_json(path, "STATE_INVALID", "derived state")
        check_keys(
            state, "state",
            {"contract", "version", "synced_at", "input", "extractor",
             "projects", "scenarios", "rules", "candidates", "skipped", "ingest_summary"},
            {"provenance_verified", "provenance_boundary"},
            code="STATE_INVALID", exit_code=3,
        )
        if state["contract"] != STATE_CONTRACT or state["version"] != OUTPUT_VERSION:
            raise ValueError("unsupported state contract/version")
        for key in ("projects", "scenarios", "rules", "candidates", "skipped"):
            if type(state[key]) is not list:
                raise ValueError(f"state.{key} must be an array")
        for candidate in state["candidates"]:
            if type(candidate) is not dict:
                raise ValueError("state candidate must be an object")
            for required in (
                "candidate_key", "rejection_key", "learning_candidate_id",
                "computed_learning_candidate_id", "claim", "target_kind",
                "explicit_preference", "extractor_rule", "project_id",
                "scenario_id", "topic", "proposed_target", "observed_at",
                "expires_at", "evidence", "sources", "supersedes", "superseded_by",
                "ingest_blocked_by_rejection",
            ):
                if required not in candidate:
                    raise ValueError(f"state candidate missing {required}")
    except (ValueError, ToolError) as exc:
        raise ToolError(
            "STATE_INVALID",
            f"derived state is invalid: {exc}",
            exit_code=3,
            http_status=500,
        ) from exc
    return state


def _new_decisions() -> dict[str, Any]:
    return {"contract": DECISIONS_CONTRACT, "version": OUTPUT_VERSION, "decisions": []}


def load_decisions(state_dir: Path) -> dict[str, Any]:
    path = state_dir / DECISIONS_FILE
    if not path.exists():
        return _new_decisions()
    try:
        doc = _strict_load_json(path, "STATE_INVALID", "decision ledger")
        check_keys(
            doc, "decisions",
            {"contract", "version", "decisions"},
            code="STATE_INVALID", exit_code=2,
        )
        if doc["contract"] != DECISIONS_CONTRACT or doc["version"] != OUTPUT_VERSION:
            raise ValueError("unsupported decisions contract/version")
        if type(doc["decisions"]) is not list:
            raise ValueError("decisions must be an array")
        seen_seq: set[int] = set()
        for entry in doc["decisions"]:
            if type(entry) is not dict:
                raise ValueError("decision entry must be an object")
            check_keys(
                entry, "decision",
                {"seq", "candidate_key", "rejection_key", "learning_candidate_id",
                 "action", "actor", "reason", "counterexample", "owner", "trigger",
                 "recorded_at", "learning_event_seq"},
                code="STATE_INVALID", exit_code=2,
            )
            for field in ("candidate_key", "rejection_key", "learning_candidate_id",
                          "action", "actor", "reason", "counterexample", "owner",
                          "trigger", "recorded_at"):
                if type(entry[field]) is not str:
                    raise ValueError(f"decision.{field} must be a string")
            if entry["action"] not in ACTION_VALUES:
                raise ValueError(f"unknown decision action {entry['action']!r}")
            if type(entry["seq"]) is not int or entry["seq"] < 1 or entry["seq"] in seen_seq:
                raise ValueError("decision seq must be a unique positive integer")
            seen_seq.add(entry["seq"])
            if entry["learning_event_seq"] is not None and type(entry["learning_event_seq"]) is not int:
                raise ValueError("learning_event_seq must be an integer or null")
            parse_rfc3339(entry["recorded_at"], "decision.recorded_at")
    except (ValueError, ToolError) as exc:
        raise ToolError(
            "STATE_INVALID",
            f"decision ledger is invalid: {exc}",
            exit_code=3,
            http_status=500,
        ) from exc
    return doc


def _save_decisions(state_dir: Path, doc: dict[str, Any]) -> None:
    atomic_write_json(state_dir / DECISIONS_FILE, doc)


def _append_decision(
    state_dir: Path,
    *,
    candidate: dict[str, Any],
    action: str,
    actor: str,
    reason: str,
    counterexample: str,
    owner: str,
    trigger: str,
    recorded_at: datetime,
    learning_event_seq: int | None,
) -> dict[str, Any]:
    ledger = load_decisions(state_dir)
    seq = max((item["seq"] for item in ledger["decisions"]), default=0) + 1
    entry = {
        "seq": seq,
        "candidate_key": candidate["candidate_key"],
        "rejection_key": candidate["rejection_key"],
        "learning_candidate_id": candidate["learning_candidate_id"],
        "action": action,
        "actor": actor,
        "reason": reason,
        "counterexample": counterexample,
        "owner": owner,
        "trigger": trigger,
        "recorded_at": fmt_time(recorded_at),
        "learning_event_seq": learning_event_seq,
    }
    ledger["decisions"].append(entry)
    _save_decisions(state_dir, ledger)
    return entry


def _new_controls() -> dict[str, Any]:
    return {
        "contract": PROFILE_CONTROLS_CONTRACT,
        "version": OUTPUT_VERSION,
        "enabled": False,
        "history": [],
        "corrections": {},
        "withdrawn": {},
    }


def load_profile_controls(state_dir: Path) -> dict[str, Any]:
    path = state_dir / PROFILE_CONTROLS_FILE
    if not path.exists():
        return _new_controls()
    try:
        doc = _strict_load_json(path, "STATE_INVALID", "profile controls")
        check_keys(
            doc, "profile_controls",
            {"contract", "version", "enabled", "history", "corrections", "withdrawn"},
            code="STATE_INVALID", exit_code=2,
        )
        if doc["contract"] != PROFILE_CONTROLS_CONTRACT or doc["version"] != OUTPUT_VERSION:
            raise ValueError("unsupported profile-controls contract/version")
        if type(doc["enabled"]) is not bool:
            raise ValueError("profile_controls.enabled must be boolean")
        if type(doc["history"]) is not list or type(doc["corrections"]) is not dict or type(doc["withdrawn"]) is not dict:
            raise ValueError("profile controls collections have wrong type")
        for entry in doc["history"]:
            if type(entry) is not dict:
                raise ValueError("profile history entry must be an object")
            check_keys(
                entry, "profile_control",
                {"seq", "action", "candidate_key", "claim", "actor", "reason", "recorded_at"},
                code="STATE_INVALID", exit_code=2,
            )
            for field in ("action", "candidate_key", "claim", "actor", "reason", "recorded_at"):
                if type(entry[field]) is not str:
                    raise ValueError(f"profile_control.{field} must be a string")
            if entry["action"] not in {"enable", "disable", "correct", "withdraw"}:
                raise ValueError("unknown profile control action")
            parse_rfc3339(entry["recorded_at"], "profile_control.recorded_at")
        for key, value in doc["corrections"].items():
            if type(key) is not str or type(value) is not dict:
                raise ValueError("corrections entry invalid")
            check_keys(value, "correction", {"claim", "actor", "reason", "recorded_at"}, code="STATE_INVALID", exit_code=2)
            if not all(type(value[k]) is str for k in ("claim", "actor", "reason", "recorded_at")):
                raise ValueError("correction fields must be strings")
            parse_rfc3339(value["recorded_at"], "correction.recorded_at")
        for key, value in doc["withdrawn"].items():
            if type(key) is not str or type(value) is not dict:
                raise ValueError("withdrawn entry invalid")
            check_keys(value, "withdrawn", {"actor", "reason", "recorded_at"}, code="STATE_INVALID", exit_code=2)
            if not all(type(value[k]) is str for k in ("actor", "reason", "recorded_at")):
                raise ValueError("withdrawn fields must be strings")
            parse_rfc3339(value["recorded_at"], "withdrawn.recorded_at")
    except (ValueError, ToolError) as exc:
        raise ToolError(
            "STATE_INVALID",
            f"profile controls are invalid: {exc}",
            exit_code=3,
            http_status=500,
        ) from exc
    return doc


def _save_controls(state_dir: Path, doc: dict[str, Any]) -> None:
    atomic_write_json(state_dir / PROFILE_CONTROLS_FILE, doc)


def _append_control(
    controls: dict[str, Any],
    *,
    action: str,
    candidate_key: str,
    claim: str,
    actor: str,
    reason: str,
    recorded_at: datetime,
) -> dict[str, Any]:
    seq = max((item["seq"] for item in controls["history"]), default=0) + 1
    entry = {
        "seq": seq,
        "action": action,
        "candidate_key": candidate_key,
        "claim": claim,
        "actor": actor,
        "reason": reason,
        "recorded_at": fmt_time(recorded_at),
    }
    controls["history"].append(entry)
    return entry


# ---------------------------------------------------------------------------
# Derived view and explanations
# ---------------------------------------------------------------------------


def _rule_applies(rule: dict[str, Any], candidate: dict[str, Any]) -> bool:
    if rule["project_id"] != candidate["project_id"]:
        return False
    if rule.get("scenario_id") is not None and rule["scenario_id"] != candidate["scenario_id"]:
        return False
    return normalize_identity(rule["topic"]) == normalize_identity(candidate["topic"])


def _latest_decision_for(
    decisions: list[dict[str, Any]], candidate: dict[str, Any]
) -> dict[str, Any] | None:
    """Resolve the newest decision governing a candidate.

    Decisions bound to the exact candidate_key (approve/reject/defer/clear) and
    claim-level reject/clear decisions sharing rejection_key are ordered by one
    global ledger sequence.  Thus a later clear for the same normalized claim
    supersedes an earlier cross-scope reject, while a candidate's own Learning
    rejection still independently keeps it rejected.  approve/defer never leak
    across candidates.
    """
    latest: dict[str, Any] | None = None
    for entry in sorted(decisions, key=lambda item: item["seq"]):
        exact = entry["candidate_key"] == candidate["candidate_key"]
        claim_level = (
            entry["action"] in {"reject", "clear"}
            and entry["rejection_key"] == candidate["rejection_key"]
        )
        if exact or claim_level:
            latest = entry
    return latest


def _approval_is_current(
    decision: dict[str, Any] | None,
    learning_state: str,
    qualification: dict[str, Any] | None,
) -> bool:
    """An approval is valid only against the exact qualification event baseline it recorded."""
    if decision is None or decision.get("action") != "approve":
        return False
    baseline = decision.get("learning_event_seq")
    if type(baseline) is not int or baseline < 0:
        return False
    if learning_state in {"rejected", "deferred"}:
        return False
    if qualification is not None and type(qualification.get("latest_event_seq")) is int:
        current_seq = qualification["latest_event_seq"]
    elif learning_state == "open":
        current_seq = 0
    else:
        return False
    return baseline == current_seq


def build_view(
    state: dict[str, Any],
    decisions_doc: dict[str, Any],
    controls: dict[str, Any],
    learning_qualifications: dict[str, dict[str, Any]],
    now: datetime,
    learning_details: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Pure projection from persisted extraction, ledger, controls and Learning state."""
    view_candidates: list[dict[str, Any]] = []
    for raw in state["candidates"]:
        candidate = dict(raw)
        candidate["provenance_verified"] = False
        learning_entry = learning_qualifications.get(candidate["learning_candidate_id"])
        learning_state = str(learning_entry.get("state")) if learning_entry else "open"
        latest_decision = _latest_decision_for(decisions_doc.get("decisions", []), candidate)
        decision_action = latest_decision["action"] if latest_decision else None
        approval_invalidated = (
            decision_action == "approve"
            and not _approval_is_current(
                latest_decision,
                learning_state,
                (learning_details or {}).get(candidate["learning_candidate_id"]),
            )
        )

        rejected = learning_state == "rejected" or decision_action == "reject"
        deferred = (not rejected) and (
            learning_state == "deferred"
            or (decision_action == "defer" and learning_state not in {"cleared"})
        )
        superseded = bool(candidate.get("superseded_by"))
        expires_at = candidate.get("expires_at")
        expired = bool(expires_at and now >= parse_rfc3339(expires_at, "expires_at"))

        authority_conflicts: list[dict[str, Any]] = []
        for rule in state["rules"]:
            if _rule_applies(rule, candidate) and normalize_identity(rule["statement"]) != normalize_identity(candidate["claim"]):
                authority_conflicts.append({
                    "rule_id": rule["rule_id"],
                    "statement": rule["statement"],
                    "topic": rule["topic"],
                })

        candidate.update({
            "learning_state": learning_state,
            "latest_decision": latest_decision,
            "approval_invalidated": approval_invalidated,
            "profile_enabled": bool(controls.get("enabled", False)),
            "_rejected": rejected,
            "_deferred": deferred,
            "_superseded": superseded,
            "_expired": expired,
            "_authority_conflicts": authority_conflicts,
        })
        view_candidates.append(candidate)

    # Peer conflicts are computed over unresolved, current claims in the same
    # project/scenario/topic scope. Rejected, superseded and expired claims do
    # not create live conflicts; all remaining distinct claims are conflicted.
    groups: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for candidate in view_candidates:
        if candidate["_rejected"] or candidate["_superseded"] or candidate["_expired"]:
            continue
        key = (
            candidate["project_id"], candidate["scenario_id"],
            normalize_identity(candidate["topic"]),
        )
        groups.setdefault(key, []).append(candidate)
    for group in groups.values():
        normalised_claims = {normalize_identity(item["claim"]) for item in group}
        if len(normalised_claims) <= 1:
            continue
        for candidate in group:
            own = normalize_identity(candidate["claim"])
            peers = sorted(
                item["candidate_key"] for item in group
                if normalize_identity(item["claim"]) != own
            )
            candidate["_peer_conflict"] = bool(peers)
            candidate["_conflicts_with"] = peers
        # continue

    for candidate in view_candidates:
        peer_conflict = bool(candidate.pop("_peer_conflict", False))
        conflicts_with = candidate.pop("_conflicts_with", [])
        authority_conflicts = candidate.pop("_authority_conflicts", [])
        rejected = bool(candidate.pop("_rejected", False))
        deferred = bool(candidate.pop("_deferred", False))
        superseded = bool(candidate.pop("_superseded", False))
        expired = bool(candidate.pop("_expired", False))
        approval_invalidated = bool(candidate.get("approval_invalidated", False))
        decision_action = candidate["latest_decision"]["action"] if candidate["latest_decision"] else None

        if rejected:
            status = "rejected"
        elif superseded:
            status = "superseded"
        elif expired:
            status = "expired"
        elif peer_conflict or authority_conflicts:
            status = "conflict"
        elif decision_action == "approve" and not approval_invalidated:
            status = "approved"
        elif deferred:
            status = "deferred"
        else:
            status = "pending"

        reasons: list[str] = []
        if rejected:
            if candidate["learning_state"] == "rejected":
                reasons.append("rejected: Learning qualification state is rejected")
            if decision_action == "reject":
                reasons.append("rejected: latest local review decision is reject")
        if superseded:
            reasons.append("superseded: explicitly replaced by " + ", ".join(candidate["superseded_by"]))
        if expired:
            reasons.append(f"expired: expiry {candidate['expires_at']} is at or before {fmt_time(now)}")
        if peer_conflict:
            reasons.append("conflict: other active claims on the same project/scenario/topic differ: " + ", ".join(conflicts_with))
        if authority_conflicts:
            reasons.append("conflict: would contradict authoritative rule(s): " + ", ".join(item["rule_id"] for item in authority_conflicts))
        if deferred and status == "deferred":
            reasons.append("deferred: Learning qualification state requires later re-review")
        if approval_invalidated:
            reasons.append(
                "approval_invalidated: Learning qualification changed after the recorded approval; "
                "explicit re-approval is required"
            )
        if status == "approved":
            reasons.append("approved: explicit local review decision")
        if status == "pending" and not approval_invalidated:
            reasons.append("pending: extracted from explicit source and awaiting review")
        if candidate.get("ingest_blocked_by_rejection"):
            reasons.append("learning_guard: Learning ingest refused this claim via REJECTED_CLAIM_MATCH")

        withdrawn = candidate["candidate_key"] in controls.get("withdrawn", {})
        correction = controls.get("corrections", {}).get(candidate["candidate_key"])
        effective_claim = correction["claim"] if correction else candidate["claim"]
        profile_blockers: list[str] = []
        if candidate["target_kind"] != TARGET_PROFILE:
            profile_blockers.append("not_a_user_profile_candidate")
        elif not candidate.get("explicit_preference"):
            profile_blockers.append("not_an_explicit_preference")
        if rejected:
            profile_blockers.append("rejected")
        if superseded:
            profile_blockers.append("superseded")
        if expired:
            profile_blockers.append("expired")
        if peer_conflict:
            profile_blockers.append("peer_conflict")
        if authority_conflicts:
            profile_blockers.append("authoritative_rule_conflict")
        if status != "approved":
            profile_blockers.append("not_approved")
        if approval_invalidated:
            profile_blockers.append("approval_invalidated")
        if withdrawn:
            profile_blockers.append("profile_item_withdrawn")
        if correction and (
            _speculative(correction["claim"]) or _is_question_like(correction["claim"])
            or not normalize_rejection(correction["claim"])
        ):
            profile_blockers.append("invalid_profile_correction")

        explanation: list[dict[str, Any]] = []
        for source in candidate["sources"]:
            tainted = next(
                (
                    e["recall_taint"] for e in candidate["evidence"]
                    if e["ref"] == source["ref"] and e["span_sha256"] == source["span_sha256"]
                ),
                False,
            )
            explanation.append({
                "kind": "source",
                "text": (
                    f"Explicit extraction rule {candidate['extractor_rule']} matched message "
                    f"{source['message_id']} ({source['ref']}). Self-declared source labels: "
                    f"origin_class={source['origin_class']}, session_kind={source['session_kind']}, "
                    f"evidence_kind={source['evidence_kind']}, archive_generation={source['archive_generation']}, "
                    f"tainted={tainted}; provenance_verified=false "
                    "(explicit synthetic input, not verified against a committed archive or Learning gate)."
                ),
                "refs": [source["message_id"], source["ref"]],
            })
        for reason in reasons:
            explanation.append({"kind": "status", "text": reason, "refs": []})
        for item in authority_conflicts:
            explanation.append({
                "kind": "conflict",
                "text": f"Authoritative rule {item['rule_id']} on topic {item['topic']!r} states a different requirement; preferences cannot override rules.",
                "refs": [item["rule_id"]],
            })
        if peer_conflict:
            explanation.append({
                "kind": "conflict",
                "text": "Conflicting active claims: " + ", ".join(conflicts_with),
                "refs": conflicts_with,
            })
        if candidate["latest_decision"]:
            decision = candidate["latest_decision"]
            explanation.append({
                "kind": "review",
                "text": (
                    f"Latest decision {decision['action']} by {decision['actor']} at "
                    f"{decision['recorded_at']}: {decision['reason'] or '(no reason)'}"
                    + (
                        " (invalidated: Learning qualification changed after approval)"
                        if approval_invalidated else ""
                    )
                ),
                "refs": [f"decision:{decision['seq']}"],
            })
        if candidate["learning_state"] in {"rejected", "deferred", "cleared"}:
            explanation.append({
                "kind": "learning",
                "text": f"Learning qualification state is {candidate['learning_state']}.",
                "refs": [candidate["learning_candidate_id"]],
            })

        candidate.update({
            "status": status,
            "approval_invalidated": approval_invalidated,
            "flags": {
                "rejected": rejected,
                "deferred": deferred,
                "superseded": superseded,
                "expired": expired,
                "peer_conflict": peer_conflict,
                "authority_conflict": bool(authority_conflicts),
                "approval_invalidated": approval_invalidated,
            },
            "provenance_verified": False,
            "reasons": reasons,
            "conflicts_with": conflicts_with,
            "rule_conflicts": authority_conflicts,
            "profile_eligible": not profile_blockers,
            "profile_blockers": profile_blockers,
            "profile_item_withdrawn": withdrawn,
            "correction": correction,
            "effective_profile_claim": effective_claim if candidate["target_kind"] == TARGET_PROFILE else None,
            "explanation": explanation,
        })
        candidate.pop("profile_enabled", None)

    view_candidates.sort(key=lambda item: (
        item["project_id"], item["scenario_id"], item["topic"],
        item["target_kind"], item["candidate_key"],
    ))
    counts: dict[str, int] = {}
    for candidate in view_candidates:
        counts[candidate["status"]] = counts.get(candidate["status"], 0) + 1
    return {
        "contract": VIEW_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "evaluated_at": fmt_time(now),
        "projects": state["projects"],
        "scenarios": state["scenarios"],
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "rules": state["rules"],
        "candidates": view_candidates,
        "skipped": state["skipped"],
        "profile_enabled": bool(controls.get("enabled", False)),
        "counts": counts,
    }


def current_view(
    state_dir: Path,
    learning_root: Path,
    learning_bin: Path,
    now: str | datetime | None = None,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any], dict[str, Any]]:
    state = load_state(state_dir)
    decisions = load_decisions(state_dir)
    controls = load_profile_controls(state_dir)
    client = LearningClient(learning_root, learning_bin, state_dir / WORK_DIR)
    quals = _learning_state_map(client)
    approved_learning_ids = {
        entry["learning_candidate_id"]
        for entry in decisions.get("decisions", [])
        if entry.get("action") == "approve"
    }
    details: dict[str, dict[str, Any]] = {}
    for candidate in state["candidates"]:
        cid = candidate["learning_candidate_id"]
        if cid in details:
            continue
        entry = quals.get(cid)
        learning_state = str(entry.get("state")) if entry else "open"
        if cid in approved_learning_ids or learning_state != "open":
            details[cid] = _qualification_details(client.show_candidate(cid))
    view = build_view(state, decisions, controls, quals, now_utc(now), learning_details=details)
    return view, state, decisions, controls


def _normalise_conflict_filter(value: str | None) -> str | None:
    if value is None or value == "" or value == "any":
        return None
    aliases = {"conflict": "peer", "rule": "authority"}
    value = aliases.get(value, value)
    if value not in {"peer", "authority", "superseded", "none"}:
        raise ToolError(
            "INVALID_USAGE",
            "--conflict must be one of none|peer|authority|superseded (aliases: conflict, rule)",
        )
    return value


def filter_candidates(
    candidates: list[dict[str, Any]],
    *,
    project_id: str | None = None,
    status: str | None = None,
    source: str | None = None,
    conflict: str | None = None,
) -> list[dict[str, Any]]:
    conflict = _normalise_conflict_filter(conflict)
    if status and status not in {"pending", "approved", "rejected", "deferred", "expired", "superseded", "conflict"}:
        raise ToolError("INVALID_USAGE", "--status filter is not a known candidate status")
    if source is not None and len(source) > 200:
        raise ToolError("INVALID_USAGE", "--source filter is too long")
    needle = source.casefold() if source else None
    result: list[dict[str, Any]] = []
    for candidate in candidates:
        if project_id and candidate["project_id"] != project_id:
            continue
        if status and candidate["status"] != status:
            continue
        if conflict is not None:
            flags = candidate["flags"]
            if conflict == "peer" and not flags["peer_conflict"]:
                continue
            if conflict == "authority" and not flags["authority_conflict"]:
                continue
            if conflict == "superseded" and not flags["superseded"]:
                continue
            if conflict == "none" and (
                flags["peer_conflict"] or flags["authority_conflict"] or flags["superseded"]
            ):
                continue
        if needle is not None:
            haystack = " ".join([
                *(item["message_id"] for item in candidate["sources"]),
                *(item["ref"] for item in candidate["sources"]),
                *(item["actor"] for item in candidate["sources"]),
            ]).casefold()
            if needle not in haystack:
                continue
        result.append(candidate)
    return result


def query_view(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None = None,
    *,
    project_id: str | None = None,
    status: str | None = None,
    source: str | None = None,
    conflict: str | None = None,
    explain: bool = False,
    now: str | datetime | None = None,
) -> dict[str, Any]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    view, state, _, _ = current_view(state_dir, learning_root, learning_bin, now)
    if project_id:
        if project_id not in {item["project_id"] for item in state["projects"]}:
            raise ToolError("INVALID_USAGE", f"unknown project_id {project_id!r}")
    filtered = filter_candidates(
        view["candidates"], project_id=project_id, status=status,
        source=source, conflict=_normalise_conflict_filter(conflict),
    )
    result = {
        "contract": QUERY_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "evaluated_at": view["evaluated_at"],
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "filters": {
            "project_id": project_id or None,
            "status": status or None,
            "source": source or None,
            "conflict": _normalise_conflict_filter(conflict),
        },
        "total": len(view["candidates"]),
        "count": len(filtered),
        "counts": view["counts"],
        "profile_enabled": view["profile_enabled"],
        "candidates": filtered,
        "skipped": view["skipped"] if not project_id else [
            item for item in view["skipped"] if item["project_id"] == project_id
        ],
    }
    if explain:
        result["explanation"] = {
            candidate["candidate_key"]: candidate["explanation"] for candidate in filtered
        }
    return result


def explain_candidate(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None,
    candidate_id: str,
    *,
    now: str | datetime | None = None,
) -> dict[str, Any]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    view, _, _, _ = current_view(state_dir, learning_root, learning_bin, now)
    candidate = resolve_candidate(view, candidate_id)
    return {
        "contract": "suite-recall.explanation",
        "version": OUTPUT_VERSION,
        "ok": True,
        "evaluated_at": view["evaluated_at"],
        "candidate_key": candidate["candidate_key"],
        "learning_candidate_id": candidate["learning_candidate_id"],
        "claim": candidate["claim"],
        "status": candidate["status"],
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "profile_eligible": candidate["profile_eligible"],
        "profile_blockers": candidate["profile_blockers"],
        "explanation": candidate["explanation"],
        "evidence": candidate["evidence"],
    }


# ---------------------------------------------------------------------------
# Review actions and profile governance
# ---------------------------------------------------------------------------


def resolve_candidate(view: dict[str, Any], identifier: str) -> dict[str, Any]:
    ident = require_text(identifier, "--candidate-id", 128)
    matches = [
        candidate for candidate in view["candidates"]
        if ident in {
            candidate["candidate_key"], candidate["learning_candidate_id"],
            candidate["computed_learning_candidate_id"],
        }
    ]
    exact_key = [c for c in matches if c["candidate_key"] == ident]
    if exact_key:
        return exact_key[0]
    unique_keys = {c["candidate_key"]: c for c in matches}
    if len(unique_keys) == 1:
        return next(iter(unique_keys.values()))
    if len(unique_keys) > 1:
        raise ToolError(
            "CANDIDATE_AMBIGUOUS",
            "that Learning candidate id maps to several derived candidates; use candidate_key",
            http_status=409,
        )
    raise ToolError("CANDIDATE_NOT_FOUND", f"no derived candidate matches {ident!r}", exit_code=3, http_status=404)


def _validate_actor(raw: str) -> str:
    return require_text(raw, "actor", 120, code="INVALID_ACTOR")


def _validate_reason(raw: str, field: str = "reason", *, allow_empty: bool = False) -> str:
    return require_text(raw, field, 1000, allow_empty=allow_empty, code="INVALID_REVIEW")


def _validate_correction_claim(raw: str) -> str:
    claim = require_text(raw, "claim", 500, code="INVALID_CORRECTION")
    if _speculative(claim):
        raise ToolError(
            "CORRECTION_NOT_EXPLICIT",
            "a corrected preference must be an explicit non-speculative statement",
            http_status=400,
        )
    if _is_question_like(claim):
        raise ToolError(
            "CORRECTION_NOT_EXPLICIT",
            "a corrected preference must not be a question",
            http_status=400,
        )
    if not normalize_rejection(claim):
        raise ToolError(
            "CORRECTION_NOT_EXPLICIT",
            "a corrected preference needs substantive text",
            http_status=400,
        )
    return claim


def _ensure_learning_duplicate_matches(
    outcome: dict[str, Any],
    *,
    basis: str,
    counterexample: str,
    owner: str,
    trigger: str,
    actor: str,
) -> None:
    """Reject a duplicate qualification whose stored governance fields differ.

    Learning treats ``rejected``/``cleared`` as idempotent by state + basis and
    ``deferred`` by state + basis + owner + trigger; it does not compare actor
    or the rejected counterexample.  The local ledger must never append a
    counterexample/actor that Learning did not actually store.
    """
    if not outcome.get("duplicate"):
        return
    requested = {
        "basis": basis,
        "counterexample": counterexample,
        "owner": owner,
        "trigger": trigger,
        "actor": actor,
    }
    stored = {key: str(outcome.get(key) or "") for key in requested}
    mismatched = [key for key in requested if stored[key] != requested[key]]
    if mismatched:
        raise ToolError(
            "REVIEW_CONFLICT",
            "Learning reports an idempotent duplicate qualification, but its stored "
            + ", ".join(mismatched)
            + " differs from this request; change the basis or clear the previous "
            "qualification before retrying instead of writing an unrecorded basis",
            exit_code=2,
            http_status=409,
            details={"fields": mismatched},
        )


def review_candidate(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None,
    *,
    candidate_id: str,
    action: str,
    actor: str,
    reason: str = "",
    counterexample: str = "",
    owner: str = "",
    trigger: str = "",
    now: str | datetime | None = None,
) -> dict[str, Any]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    if action not in ACTION_VALUES:
        raise ToolError("INVALID_USAGE", f"action must be one of {sorted(ACTION_VALUES)}")
    actor_text = _validate_actor(actor)
    reason_text = _validate_reason(reason, allow_empty=(action == "defer"))
    counterexample_text = _validate_reason(counterexample, "counterexample", allow_empty=(action != "reject"))
    owner_text = _validate_reason(owner, "owner", allow_empty=(action != "defer"))
    trigger_text = _validate_reason(trigger, "trigger", allow_empty=(action != "defer"))
    evaluated = now_utc(now)
    view, _state, decisions, _controls = current_view(
        state_dir, learning_root, learning_bin, evaluated
    )
    candidate = resolve_candidate(view, candidate_id)
    latest = candidate["latest_decision"]
    client = LearningClient(learning_root, learning_bin, state_dir / WORK_DIR)

    duplicate = False
    learning_event_seq: int | None = None
    if action == "approve":
        if candidate["status"] == "approved":
            duplicate = True
        else:
            if candidate["status"] != "pending":
                raise ToolError(
                    "DECISION_NOT_ELIGIBLE",
                    f"cannot approve a candidate with status {candidate['status']!r}",
                    http_status=409,
                )
            if not reason_text:
                raise ToolError("INVALID_REVIEW", "approval requires a reason")
            baseline = _qualification_details(
                client.show_candidate(candidate["learning_candidate_id"])
            )["latest_event_seq"]
            _append_decision(
                state_dir, candidate=candidate, action="approve", actor=actor_text,
                reason=reason_text, counterexample="", owner="", trigger="",
                recorded_at=evaluated, learning_event_seq=baseline,
            )
    elif action == "reject":
        if not reason_text or not counterexample_text:
            raise ToolError("INVALID_REVIEW", "rejection requires reason and counterexample")
        outcome = client.qualify(
            candidate["learning_candidate_id"], "rejected", actor_text,
            basis=reason_text, counterexample=counterexample_text,
        )
        learning_event_seq = outcome.get("event_seq")
        _ensure_learning_duplicate_matches(
            outcome, basis=reason_text, counterexample=counterexample_text,
            owner="", trigger="", actor=actor_text,
        )
        if (
            bool(outcome.get("duplicate"))
            and latest
            and latest["candidate_key"] == candidate["candidate_key"]
            and latest["action"] == "reject"
            and latest["reason"] == reason_text
            and latest["counterexample"] == counterexample_text
            and latest["actor"] == actor_text
        ):
            duplicate = True
        else:
            _append_decision(
                state_dir, candidate=candidate, action="reject", actor=actor_text,
                reason=reason_text, counterexample=counterexample_text, owner="", trigger="",
                recorded_at=evaluated, learning_event_seq=learning_event_seq,
            )
    elif action == "defer":
        if candidate["status"] not in {"pending", "deferred"}:
            raise ToolError(
                "DECISION_NOT_ELIGIBLE",
                f"cannot defer a candidate with status {candidate['status']!r}",
                http_status=409,
            )
        if not owner_text or not trigger_text:
            raise ToolError("INVALID_REVIEW", "deferral requires owner and trigger")
        outcome = client.qualify(
            candidate["learning_candidate_id"], "deferred", actor_text,
            basis=reason_text, owner=owner_text, trigger=trigger_text,
        )
        learning_event_seq = outcome.get("event_seq")
        _ensure_learning_duplicate_matches(
            outcome, basis=reason_text, counterexample="", owner=owner_text,
            trigger=trigger_text, actor=actor_text,
        )
        if (
            bool(outcome.get("duplicate"))
            and latest
            and latest["candidate_key"] == candidate["candidate_key"]
            and latest["action"] == "defer"
            and latest["reason"] == reason_text
            and latest["actor"] == actor_text
            and latest["owner"] == owner_text
            and latest["trigger"] == trigger_text
        ):
            duplicate = True
        else:
            _append_decision(
                state_dir, candidate=candidate, action="defer", actor=actor_text,
                reason=reason_text, counterexample="", owner=owner_text, trigger=trigger_text,
                recorded_at=evaluated, learning_event_seq=learning_event_seq,
            )
    else:  # clear
        if candidate["status"] not in {"rejected", "deferred"}:
            if (
                latest and latest["action"] == "clear"
                and latest["reason"] == reason_text
                and latest["actor"] == actor_text
            ):
                duplicate = True
            else:
                raise ToolError(
                    "DECISION_NOT_ELIGIBLE",
                    f"cannot clear a candidate with status {candidate['status']!r}",
                    http_status=409,
                )
        else:
            if not reason_text:
                raise ToolError("INVALID_REVIEW", "clearing a qualification requires a reason")
            outcome: dict[str, Any] | None = None
            if candidate["learning_state"] in {"rejected", "deferred"}:
                try:
                    outcome = client.qualify(
                        candidate["learning_candidate_id"], "cleared", actor_text, basis=reason_text
                    )
                except LearningCallError as exc:
                    if exc.learning_code == "NOTHING_TO_CLEAR":
                        raise ToolError(
                            "NOTHING_TO_CLEAR",
                            "Learning has no qualification row to clear for this candidate",
                            http_status=409,
                        ) from exc
                    raise
                _ensure_learning_duplicate_matches(
                    outcome, basis=reason_text, counterexample="", owner="", trigger="",
                    actor=actor_text,
                )
                learning_event_seq = outcome.get("event_seq")
            if (
                outcome is not None
                and bool(outcome.get("duplicate"))
                and latest
                and latest["candidate_key"] == candidate["candidate_key"]
                and latest["action"] == "clear"
                and latest["reason"] == reason_text
                and latest["actor"] == actor_text
            ):
                duplicate = True
            else:
                _append_decision(
                    state_dir, candidate=candidate, action="clear", actor=actor_text,
                    reason=reason_text, counterexample="", owner="", trigger="",
                    recorded_at=evaluated, learning_event_seq=learning_event_seq,
                )

    refreshed, _, _, _ = current_view(state_dir, learning_root, learning_bin, evaluated)
    updated = resolve_candidate(refreshed, candidate["candidate_key"])
    return {
        "contract": REVIEW_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "action": action,
        "duplicate": duplicate,
        "candidate": updated,
    }


def _profile_disabled(controls: dict[str, Any], state: dict[str, Any], view: dict[str, Any], now: datetime) -> dict[str, Any]:
    approved = sum(
        1 for item in view["candidates"]
        if item["target_kind"] == TARGET_PROFILE
        and item["explicit_preference"]
        and item["status"] == "approved"
    )
    return {
        "contract": PROFILE_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "enabled": False,
        "evaluated_at": fmt_time(now),
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "authority_notice": (
            "Approved explicit user preferences are advisory; authoritative project rules "
            "always take precedence and are never overridden."
        ),
        "projects": [],
        "excluded_counts": {"profile_disabled": approved},
    }


def build_profile(view: dict[str, Any], state: dict[str, Any], controls: dict[str, Any], now: datetime) -> dict[str, Any]:
    if not controls.get("enabled", False):
        return _profile_disabled(controls, state, view, now)

    excluded: dict[str, int] = {}
    withdrawn = controls.get("withdrawn", {})
    corrections = controls.get("corrections", {})
    raw_items: list[tuple[dict[str, Any], str, dict[str, Any] | None]] = []

    for candidate in view["candidates"]:
        if candidate["target_kind"] != TARGET_PROFILE:
            excluded["not_a_preference_candidate"] = excluded.get("not_a_preference_candidate", 0) + 1
            continue
        if not candidate["explicit_preference"]:
            excluded["not_explicit_preference"] = excluded.get("not_explicit_preference", 0) + 1
            continue
        key = candidate["candidate_key"]
        if candidate["status"] != "approved":
            code = f"status_{candidate['status']}"
            excluded[code] = excluded.get(code, 0) + 1
            continue
        if key in withdrawn:
            excluded["item_withdrawn"] = excluded.get("item_withdrawn", 0) + 1
            continue
        correction = corrections.get(key)
        effective = correction["claim"] if correction else candidate["claim"]
        if _speculative(effective) or _is_question_like(effective) or not normalize_rejection(effective):
            excluded["invalid_correction"] = excluded.get("invalid_correction", 0) + 1
            continue
        rule_conflict = any(
            _rule_applies(rule, candidate)
            and normalize_identity(rule["statement"]) != normalize_identity(effective)
            for rule in state["rules"]
        )
        if rule_conflict:
            excluded["authoritative_rule_conflict"] = excluded.get("authoritative_rule_conflict", 0) + 1
            continue
        raw_items.append((candidate, effective, correction))

    # Profile-level peer conflict check prevents corrected preferences from
    # silently overriding or contradicting another approved preference.
    by_scope: dict[tuple[str, str, str], list[tuple[dict[str, Any], str, dict[str, Any] | None]]] = {}
    for item in raw_items:
        candidate, effective, _ = item
        by_scope.setdefault((
            candidate["project_id"], candidate["scenario_id"],
            normalize_identity(candidate["topic"]),
        ), []).append(item)
    conflicting_keys: set[str] = set()
    for group in by_scope.values():
        if len({normalize_identity(effective) for _, effective, _ in group}) > 1:
            conflicting_keys.update(candidate["candidate_key"] for candidate, _, _ in group)
    if conflicting_keys:
        excluded["profile_peer_conflict"] = excluded.get(
            "profile_peer_conflict", 0
        ) + len([item for item in raw_items if item[0]["candidate_key"] in conflicting_keys])
    raw_items = [item for item in raw_items if item[0]["candidate_key"] not in conflicting_keys]

    projects_payload: list[dict[str, Any]] = []
    for project in sorted(state["projects"], key=lambda item: item["project_id"]):
        prefs: list[dict[str, Any]] = []
        for candidate, effective, correction in sorted(
            [item for item in raw_items if item[0]["project_id"] == project["project_id"]],
            key=lambda item: (item[0]["scenario_id"], item[0]["topic"], item[0]["candidate_key"]),
        ):
            review = candidate["latest_decision"] or {}
            prefs.append({
                "candidate_key": candidate["candidate_key"],
                "learning_candidate_id": candidate["learning_candidate_id"],
                "project_id": candidate["project_id"],
                "scenario_id": candidate["scenario_id"],
                "topic": candidate["topic"],
                "statement": effective,
                "original_statement": candidate["claim"],
                "corrected": bool(correction),
                "correction": correction,
                "source": "explicit_user_preference",
                "authority": "advisory_preference_not_a_rule",
                "approved_by": review.get("actor"),
                "approved_at": review.get("recorded_at"),
                "source_count": len(candidate["sources"]),
                "sources": [
                    {
                        "message_id": src["message_id"],
                        "ref": src["ref"],
                        "observed_at": src["observed_at"],
                        "provenance_verified": False,
                    }
                    for src in candidate["sources"]
                ],
            })
        rules = [
            {
                "rule_id": rule["rule_id"],
                "scenario_id": rule.get("scenario_id"),
                "topic": rule["topic"],
                "statement": rule["statement"],
            }
            for rule in sorted(state["rules"], key=lambda item: item["rule_id"])
            if rule["project_id"] == project["project_id"]
        ]
        projects_payload.append({
            "project_id": project["project_id"],
            "name": project["name"],
            "authoritative_rules": rules,
            "preferences": prefs,
        })

    return {
        "contract": PROFILE_CONTRACT,
        "version": OUTPUT_VERSION,
        "ok": True,
        "enabled": True,
        "evaluated_at": fmt_time(now),
        "provenance_verified": False,
        "provenance_boundary": PROVENANCE_BOUNDARY,
        "authority_notice": (
            "Approved explicit user preferences are advisory; authoritative project rules "
            "always take precedence and are never overridden."
        ),
        "projects": projects_payload,
        "excluded_counts": excluded,
    }


def get_profile(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None = None,
    *,
    project_id: str | None = None,
    now: str | datetime | None = None,
) -> dict[str, Any]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    evaluated = now_utc(now)
    view, state, _, controls = current_view(state_dir, learning_root, learning_bin, evaluated)
    profile = build_profile(view, state, controls, evaluated)
    if project_id:
        if project_id not in {item["project_id"] for item in state["projects"]}:
            raise ToolError("INVALID_USAGE", f"unknown project_id {project_id!r}")
        profile["projects"] = [p for p in profile["projects"] if p["project_id"] == project_id]
    return profile


def profile_control(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None,
    *,
    action: str,
    actor: str,
    reason: str,
    now: str | datetime | None = None,
) -> tuple[dict[str, Any], bool]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    if action not in PROFILE_ACTIONS:
        raise ToolError("INVALID_USAGE", "profile action must be enable or disable")
    actor_text = _validate_actor(actor)
    reason_text = _validate_reason(reason)
    evaluated = now_utc(now)
    controls = load_profile_controls(state_dir)
    wanted = action == "enable"
    duplicate = controls["enabled"] == wanted
    if not duplicate:
        controls["enabled"] = wanted
        _append_control(
            controls, action=action, candidate_key="", claim="", actor=actor_text,
            reason=reason_text, recorded_at=evaluated,
        )
        _save_controls(state_dir, controls)
    profile = get_profile(state_dir, learning_root, learning_bin, now=evaluated)
    return profile, duplicate


def correct_profile_item(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None,
    *,
    candidate_id: str,
    claim: str,
    actor: str,
    reason: str,
    now: str | datetime | None = None,
) -> tuple[dict[str, Any], bool]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    actor_text = _validate_actor(actor)
    reason_text = _validate_reason(reason)
    new_claim = _validate_correction_claim(claim)
    evaluated = now_utc(now)
    view, state, _, controls = current_view(state_dir, learning_root, learning_bin, evaluated)
    if not controls.get("enabled", False):
        raise ToolError(
            "PROFILE_DISABLED",
            "enable the profile explicitly before correcting an item",
            http_status=409,
        )
    candidate = resolve_candidate(view, candidate_id)
    if candidate["target_kind"] != TARGET_PROFILE or candidate["status"] != "approved":
        raise ToolError(
            "PROFILE_ITEM_NOT_ACTIVE",
            "only an approved explicit preference can be corrected",
            http_status=409,
        )
    key = candidate["candidate_key"]
    if key in controls.get("withdrawn", {}):
        raise ToolError("PROFILE_ITEM_NOT_ACTIVE", "the preference has been withdrawn", http_status=409)
    for rule in state["rules"]:
        if _rule_applies(rule, candidate) and normalize_identity(rule["statement"]) != normalize_identity(new_claim):
            raise ToolError(
                "AUTHORITATIVE_RULE_CONFLICT",
                f"corrected preference would contradict authoritative rule {rule['rule_id']}",
                http_status=409,
            )
    for other in view["candidates"]:
        if (
            other["candidate_key"] == key
            or other["target_kind"] != TARGET_PROFILE
            or other["status"] != "approved"
            or other["candidate_key"] in controls.get("withdrawn", {})
        ):
            continue
        if (
            other["project_id"] != candidate["project_id"]
            or other["scenario_id"] != candidate["scenario_id"]
            or normalize_identity(other["topic"]) != normalize_identity(candidate["topic"])
        ):
            continue
        other_claim = controls.get("corrections", {}).get(other["candidate_key"], {}).get("claim", other["claim"])
        if normalize_identity(other_claim) != normalize_identity(new_claim):
            raise ToolError(
                "PROFILE_CONFLICT",
                "corrected preference would conflict with another approved preference on the same topic",
                http_status=409,
            )
    current = controls.setdefault("corrections", {}).get(key)
    if current and current["claim"] == new_claim and current["reason"] == reason_text and current["actor"] == actor_text:
        duplicate = True
    else:
        duplicate = False
        _append_control(
            controls, action="correct", candidate_key=key, claim=new_claim,
            actor=actor_text, reason=reason_text, recorded_at=evaluated,
        )
        controls["corrections"][key] = {
            "claim": new_claim,
            "actor": actor_text,
            "reason": reason_text,
            "recorded_at": fmt_time(evaluated),
        }
        _save_controls(state_dir, controls)
    profile = get_profile(state_dir, learning_root, learning_bin, now=evaluated)
    return profile, duplicate


def withdraw_profile_item(
    state_dir_raw: str | os.PathLike[str],
    learning_root_raw: str | os.PathLike[str],
    learning_bin_raw: str | None,
    *,
    candidate_id: str,
    actor: str,
    reason: str,
    now: str | datetime | None = None,
) -> tuple[dict[str, Any], bool]:
    state_dir, learning_root = validate_roots(state_dir_raw, learning_root_raw, must_exist_state=True)
    learning_bin = resolve_learning_bin(learning_bin_raw)
    actor_text = _validate_actor(actor)
    reason_text = _validate_reason(reason)
    evaluated = now_utc(now)
    view, _state, _, controls = current_view(state_dir, learning_root, learning_bin, evaluated)
    if not controls.get("enabled", False):
        raise ToolError(
            "PROFILE_DISABLED",
            "enable the profile explicitly before withdrawing an item",
            http_status=409,
        )
    candidate = resolve_candidate(view, candidate_id)
    if candidate["target_kind"] != TARGET_PROFILE or candidate["status"] != "approved":
        raise ToolError(
            "PROFILE_ITEM_NOT_ACTIVE",
            "only an approved explicit preference can be withdrawn",
            http_status=409,
        )
    key = candidate["candidate_key"]
    if key in controls.get("withdrawn", {}):
        duplicate = True
    else:
        duplicate = False
        _append_control(
            controls, action="withdraw", candidate_key=key, claim="",
            actor=actor_text, reason=reason_text, recorded_at=evaluated,
        )
        controls.setdefault("withdrawn", {})[key] = {
            "actor": actor_text,
            "reason": reason_text,
            "recorded_at": fmt_time(evaluated),
        }
        _save_controls(state_dir, controls)
    profile = get_profile(state_dir, learning_root, learning_bin, now=evaluated)
    return profile, duplicate
