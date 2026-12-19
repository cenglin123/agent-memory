"""Synthetic end-to-end tests for suite-recall P1-P3 (stdlib + real Learning CLI).

All tests use temporary roots and the committed synthetic sample.  The
existing agent-memory binary under assets/dist is invoked for real; no mock
Learning server or database shortcut is used.
"""

from __future__ import annotations

import copy
import hashlib
import http.cookiejar
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts"
CLI = SCRIPTS / "suite_recall.py"
BIN = ROOT / "assets" / "dist" / "agent-memory" / "agent-memory.exe"
SAMPLE = ROOT / "examples" / "suite-recall" / "input.json"
NOW = "2026-12-16T00:00:00Z"
EARLY_NOW = "2026-12-11T00:00:00Z"

if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))
import suite_recall_engine as engine  # noqa: E402


def load_sample() -> dict:
    return json.loads(SAMPLE.read_text(encoding="utf-8"))


def make_message(
    message_id: str,
    project_id: str,
    scenario_id: str,
    topic: str,
    text: str,
    *,
    ref: str | None = None,
    observed_at: str = "2026-12-10T01:00:00Z",
    **source_overrides,
) -> dict:
    source = {
        "ref": ref or f"synthetic://{project_id}/{scenario_id}#{message_id}",
        "actor": "synthetic-owner",
        "archive_generation": "synthetic-1",
        "session_kind": "interactive",
        "origin_class": "owner",
        "evidence_kind": "user_statement",
        "observed_at": observed_at,
        "recall_taint": False,
    }
    source.update(source_overrides)
    return {
        "message_id": message_id,
        "project_id": project_id,
        "scenario_id": scenario_id,
        "topic": topic,
        "role": "user",
        "source": source,
        "text": text,
        "expires_at": None,
        "supersedes": [],
    }


def make_doc(messages: list[dict], *, created_at: str = "2026-12-09T00:00:00Z") -> dict:
    return {
        "contract": "suite-recall.input",
        "version": 1,
        "created_at": created_at,
        "updated_at": "2026-12-16T00:00:00Z",
        "projects": [
            {"project_id": "atlas", "name": "Atlas synthetic"},
            {"project_id": "beacon", "name": "Beacon synthetic"},
        ],
        "scenarios": [
            {"scenario_id": "atlas.release", "project_id": "atlas", "title": "Atlas release", "summary": "Synthetic scenario"},
            {"scenario_id": "beacon.ops", "project_id": "beacon", "title": "Beacon ops", "summary": "Synthetic scenario"},
        ],
        "rules": [],
        "messages": messages,
    }


def write_input(path: Path, doc: dict) -> Path:
    path.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return path


def test_env(tmp: Path) -> dict[str, str]:
    # Deliberately point HOME/USERPROFILE at a sentinel that must remain
    # untouched; the tool and the Learning CLI receive only explicit roots.
    allowed = (
        "SystemRoot", "WINDIR", "PATH", "PATHEXT", "COMSPEC",
        "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
    )
    env = {key: os.environ[key] for key in allowed if key in os.environ}
    env["HOME"] = str(tmp / "sentinel-home")
    env["USERPROFILE"] = str(tmp / "sentinel-home")
    env["PYTHONUTF8"] = "1"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def run_cli(args: list, env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, "-B", str(CLI), *(str(a) for a in args)],
        capture_output=True, text=True, encoding="utf-8", errors="strict",
        cwd=str(ROOT), env=env or os.environ.copy(), timeout=120, check=False,
    )


def run_learning(root: Path, *args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    if env is None:
        env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR", "PATH", "PATHEXT", "COMSPEC") if k in os.environ}
    return subprocess.run(
        [str(BIN), "learning", *args, "--root", str(root)],
        capture_output=True, text=True, encoding="utf-8", errors="strict",
        cwd=str(ROOT), env=env, timeout=60, check=False,
    )


def learning_json(root: Path, *args: str) -> dict:
    proc = run_learning(root, *args)
    if proc.returncode != 0:
        raise AssertionError(f"learning {args} failed ({proc.returncode}): {proc.stderr}")
    return json.loads(proc.stdout)


class TestValidationAndExtraction(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_obj = tempfile.TemporaryDirectory(prefix="suite-recall-unit-")
        self.addCleanup(self.tmp_obj.cleanup)
        self.tmp = Path(self.tmp_obj.name)

    def test_sample_contract_extraction_and_skip_reasons(self) -> None:
        doc = load_sample()
        validated = engine.validate_input(doc)
        extraction = engine.extract_candidates(validated)
        self.assertEqual(len(extraction["candidates"]), 12)
        skipped = {item["message_id"]: item["reason"] for item in extraction["skipped"]}
        self.assertEqual(skipped, {
            "m3": "non_user_role",
            "m4": "speculative",
            "m6": "untrusted_source",
            "m7": "tainted_source",
            "m17": "synthetic_source",
            "m18": "non_user_role",
            "m19": "speculative",
            "m20": "question_not_explicit_statement",
            "m21": "non_interactive_source",
            "m22": "untrusted_source",
        })
        by_claim = {c["claim"]: c for c in extraction["candidates"]}
        pytest_candidate = by_claim["测试运行器使用 pytest。"]
        self.assertEqual(len(pytest_candidate["evidence"]), 2)
        self.assertEqual([s["message_id"] for s in pytest_candidate["sources"]], ["m2", "m8"])
        self.assertTrue(pytest_candidate["explicit_preference"])
        self.assertEqual(pytest_candidate["target_kind"], "user_profile")
        # Explicit correction supersedes the earlier preference.
        old = by_claim["提交信息使用中文。"]
        new = by_claim["提交信息使用英文和中文。"]
        self.assertEqual(old["superseded_by"], [new["candidate_key"]])
        self.assertEqual(new["supersedes"], [old["candidate_key"]])
        self.assertEqual(new["target_kind"], "feedback")
        self.assertEqual(by_claim["交付报告必须注明限制和待办。"]["target_kind"], "feedback")
        self.assertEqual(by_claim["版本号由手工修改。"]["target_kind"], "user_profile")

    def test_extra_extraction_negative_and_source_cases(self) -> None:
        doc = load_sample()
        doc["messages"] = []
        base = load_sample()["messages"][0]

        def msg(mid: str, role: str, text: str, **source_changes) -> dict:
            item = copy.deepcopy(base)
            item["message_id"] = mid
            item["role"] = role
            item["text"] = text
            for key, value in source_changes.items():
                if key in item["source"]:
                    item["source"][key] = value
                else:
                    item[key] = value
            return item

        doc["messages"] = [
            msg("a1", "user", "偏好: 显式偏好。".replace("偏好: ", "我明确偏好: ")),
            msg("a2", "user", "Preference: use tabs"),
            msg("a3", "user", "I explicitly prefer green builds"),
            msg("a4", "user", "Remember: keep reports short"),
            msg("a5", "user", "Always run offline checks"),
            msg("a6", "user", "偏好: 执行结果伪装", evidence_kind="test_result"),
            msg("a7", "user", "偏好: 未知来源", evidence_kind="unknown"),
            msg("a8", "user", "普通陈述：没有明确标记。"),
            msg("a9", "assistant", "偏好: 助手说的不算。"),
            msg("a10", "tool", "偏好: 工具说的不算。"),
            msg("a11", "synthetic", "偏好: 合成的不算。"),
            msg("a12", "user", "偏好: 外部来源", origin_class="external"),
            msg("a13", "user", "偏好: 回忆污染", recall_taint=True, evidence_kind="recalled_material"),
            msg("a14", "user", "偏好: 非交互", session_kind="heartbeat"),
            msg("a15", "user", "偏好: 也许可以这样。"),
            msg("a16", "user", "偏好: 是不是这样？"),
            msg("a17", "user", "偏好: 合法批准语句。", evidence_kind="approval"),
        ]
        validated = engine.validate_input(doc)
        extraction = engine.extract_candidates(validated)
        skipped = {item["message_id"]: item["reason"] for item in extraction["skipped"]}
        self.assertEqual(skipped["a6"], "non_testimony_evidence_kind")
        self.assertEqual(skipped["a7"], "non_testimony_evidence_kind")
        self.assertEqual(skipped["a8"], "no_explicit_marker")
        self.assertEqual(skipped["a9"], "non_user_role")
        self.assertEqual(skipped["a10"], "non_user_role")
        self.assertEqual(skipped["a11"], "synthetic_source")
        self.assertEqual(skipped["a12"], "untrusted_source")
        self.assertEqual(skipped["a13"], "tainted_source")
        self.assertEqual(skipped["a14"], "non_interactive_source")
        self.assertEqual(skipped["a15"], "speculative")
        self.assertEqual(skipped["a16"], "question_not_explicit_statement")
        claims = {c["claim"] for c in extraction["candidates"]}
        self.assertEqual(claims, {
            "显式偏好。", "use tabs", "green builds", "keep reports short",
            "run offline checks", "合法批准语句。",
        })

    def test_invalid_input_rejected_before_any_write(self) -> None:
        env = test_env(self.tmp)
        sentinel = self.tmp / "sentinel-home"
        cases: list[tuple[str, dict, str]] = []

        def add(name: str, mutate, expected: str = "INPUT_INVALID") -> None:
            doc = load_sample()
            mutate(doc)
            cases.append((name, doc, expected))

        add("wrong-version", lambda d: d.__setitem__("version", 2))
        add("bool-version", lambda d: d.__setitem__("version", True))
        add("wrong-contract", lambda d: d.__setitem__("contract", "other.input"))
        add("unknown-top", lambda d: d.__setitem__("extra", 1))
        add("missing-top", lambda d: d.pop("rules"))
        add("unknown-source-field", lambda d: d["messages"][0]["source"].__setitem__("extra", "x"))
        add("missing-source-field", lambda d: d["messages"][0]["source"].pop("ref"))
        add("bad-role", lambda d: d["messages"][0].__setitem__("role", "admin"))
        add("bad-session", lambda d: d["messages"][0]["source"].__setitem__("session_kind", "fake"))
        add("bad-origin", lambda d: d["messages"][0]["source"].__setitem__("origin_class", "fake"))
        add("bad-evidence-kind", lambda d: d["messages"][0]["source"].__setitem__("evidence_kind", "fake"))
        add("bad-taint-type", lambda d: d["messages"][0]["source"].__setitem__("recall_taint", 1))
        add("created-after-updated", lambda d: d.__setitem__("created_at", "2027-01-01T00:00:00Z"))
        add("observed-future", lambda d: d["messages"][0]["source"].__setitem__("observed_at", "2026-12-17T00:00:00Z"))
        add("expired-before-observed", lambda d: d["messages"][0].__setitem__("expires_at", "2026-12-10T00:30:00Z"))
        add("duplicate-project", lambda d: d["projects"].append(copy.deepcopy(d["projects"][0])))
        add("unknown-project-ref", lambda d: d["messages"][0].__setitem__("project_id", "missing"))
        add("cross-project-scenario", lambda d: d["messages"][0].__setitem__("scenario_id", "beacon.ops"))
        add("self-supersede", lambda d: d["messages"][0].__setitem__("supersedes", ["m1"]))
        add("unknown-supersede", lambda d: d["messages"][0].__setitem__("supersedes", ["missing"]))
        add("supersede-later", lambda d: d["messages"][0].__setitem__("supersedes", ["m2"]))
        add("supersede-other-project", lambda d: next(m for m in d["messages"] if m["message_id"] == "b1").__setitem__("supersedes", ["m1"]))
        add("empty-text", lambda d: d["messages"][0].__setitem__("text", " "))
        add("newline-text", lambda d: d["messages"][0].__setitem__("text", "偏好: a\nb"))
        add("no-rfc3339", lambda d: d.__setitem__("updated_at", "2026-12-16 00:00:00"))
        add("nonfinite", lambda d: None)

        for name, doc, expected in cases:
            with self.subTest(case=name):
                base = self.tmp / ("invalid-" + name)
                input_path = base / "input.json"
                base.mkdir(parents=True, exist_ok=True)
                if name == "nonfinite":
                    input_path.write_text(SAMPLE.read_text(encoding="utf-8").replace('"version": 1', '"version": 1, "bad": NaN', 1), encoding="utf-8")
                elif name == "duplicate-key":
                    pass
                else:
                    write_input(input_path, doc)
                state = base / "state"
                learning = base / "learning"
                proc = run_cli([
                    "sync", "--input", input_path, "--state-dir", state,
                    "--learning-root", learning, "--learning-bin", BIN,
                    "--now", NOW,
                ], env=env)
                self.assertEqual(proc.returncode, 2, f"{name}: stdout={proc.stdout} stderr={proc.stderr}")
                err = json.loads(proc.stderr)
                self.assertEqual(err["contract"], "suite-recall.error")
                self.assertEqual(err["version"], 1)
                self.assertFalse(err["ok"])
                self.assertEqual(err["error"]["code"], expected, name)
                self.assertFalse(state.exists(), f"{name} created state dir")
                self.assertFalse(learning.exists(), f"{name} created learning dir")
                self.assertFalse(sentinel.exists(), f"{name} touched HOME sentinel")

        # Raw duplicate JSON key is rejected as strict JSON, not silently collapsed.
        dup = self.tmp / "duplicate-json" / "input.json"
        dup.parent.mkdir()
        dup.write_text(SAMPLE.read_text(encoding="utf-8").replace('"version": 1,', '"version": 1, "version": 1,', 1), encoding="utf-8")
        proc = run_cli(["sync", "--input", dup, "--state-dir", self.tmp / "dup-state", "--learning-root", self.tmp / "dup-learn"], env=env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "INPUT_INVALID")
        self.assertFalse((self.tmp / "dup-state").exists())

    def test_root_validation_and_overlap_rejected_before_write(self) -> None:
        env = test_env(self.tmp)
        input_path = write_input(self.tmp / "input.json", load_sample())
        base = self.tmp / "roots"
        cases = [
            ("relative-state", "state", str(base / "learning"), "ROOT_INVALID"),
            ("tilde-state", "~/state", str(base / "learning"), "ROOT_INVALID"),
            ("relative-learning", str(base / "state"), "learning", "ROOT_INVALID"),
            ("same-root", str(base / "same"), str(base / "same"), "ROOT_OVERLAP"),
            ("state-inside-learning", str(base / "learning" / "derived"), str(base / "learning"), "ROOT_OVERLAP"),
            ("learning-inside-state", str(base / "state"), str(base / "state" / "learning"), "ROOT_OVERLAP"),
        ]
        for name, state, learning, expected in cases:
            with self.subTest(case=name):
                proc = run_cli([
                    "sync", "--input", input_path, "--state-dir", state,
                    "--learning-root", learning, "--learning-bin", BIN,
                ], env=env)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertEqual(json.loads(proc.stderr)["error"]["code"], expected)
                self.assertFalse(base.exists(), f"{name} created roots")


    def test_unverified_references_question_precision_and_label_consistency(self) -> None:
        env = test_env(self.tmp)
        forged_doc = load_sample()
        forged_doc["messages"][0]["source"]["ref"] = "archive-record:" + "0" * 64
        forged = write_input(self.tmp / "forged.json", forged_doc)
        forged_state = self.tmp / "forged-state"
        forged_learning = self.tmp / "forged-learn"
        proc = run_cli([
            "sync", "--input", forged, "--state-dir", forged_state,
            "--learning-root", forged_learning, "--learning-bin", BIN, "--now", NOW,
        ], env=env)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "INPUT_INVALID")
        self.assertFalse(forged_state.exists())
        self.assertFalse(forged_learning.exists())
        for bad_ref in ("archive-record:" + "f" * 64, "https://example.invalid/x", "synthetic://"):
            with self.subTest(ref=bad_ref):
                bad_doc = make_doc([
                    make_message("x1", "atlas", "atlas.release", "topic", "偏好: 合法声明。", ref=bad_ref),
                ])
                with self.assertRaises(engine.ToolError) as ctx:
                    engine.validate_input(bad_doc)
                self.assertEqual(ctx.exception.code, "INPUT_INVALID")
                self.assertIn("synthetic://", ctx.exception.message)

        messages = [
            make_message("q1", "atlas", "atlas.release", "q", "偏好: 使用 pytest 好吗", ref="synthetic://atlas/release#q1"),
            make_message("q2", "atlas", "atlas.release", "q", "偏好: 使用 pytest 好么。", ref="synthetic://atlas/release#q2"),
            make_message("q3", "atlas", "atlas.release", "q", "偏好: 使用 pytest 吗！", ref="synthetic://atlas/release#q3"),
            make_message("q4", "atlas", "atlas.release", "q", "Preference: do you use pytest", ref="synthetic://atlas/release#q4"),
            make_message("q5", "atlas", "atlas.release", "q", "Preference: why use tabs", ref="synthetic://atlas/release#q5"),
            make_message("q6", "atlas", "atlas.release", "q", "Preference: Use pytest?", ref="synthetic://atlas/release#q6"),
            make_message(
                "l1", "atlas", "atlas.release", "label", "偏好: 助手自称主人。",
                ref="synthetic://atlas/release#l1", actor="synthetic-assistant",
            ),
            make_message(
                "l2", "atlas", "atlas.release", "label", "偏好: 定时任务自称主人。",
                ref="synthetic://atlas/release#l2", actor="synthetic-cron",
            ),
            make_message(
                "l3", "atlas", "atlas.release", "label", "偏好: AI 自称主人。",
                ref="synthetic://atlas/release#l3", actor="synthetic-ai",
            ),
            make_message(
                "l4", "atlas", "atlas.release", "label", "偏好: LLM 自称主人。",
                ref="synthetic://atlas/release#l4", actor="synthetic-llm",
            ),
            make_message(
                "l5", "atlas", "atlas.release", "label", "偏好: 模型自称主人。",
                ref="synthetic://atlas/release#l5", actor="synthetic-model",
            ),
            make_message(
                "l6", "atlas", "atlas.release", "label", "偏好: 辅助程序自称主人。",
                ref="synthetic://atlas/release#l6", actor="synthetic-helper",
            ),
            make_message(
                "l7", "atlas", "atlas.release", "label", "偏好: 中文助手自称主人。",
                ref="synthetic://atlas/release#l7", actor="助手",
            ),
            make_message(
                "p1", "atlas", "atlas.release", "ok", "Preference: use pytest when running tests.",
                ref="synthetic://atlas/release#p1",
            ),
            make_message(
                "p2", "atlas", "atlas.release", "ok", "偏好: 使用 pytest 即可！",
                ref="synthetic://atlas/release#p2",
            ),
        ]
        extraction = engine.extract_candidates(engine.validate_input(make_doc(messages)))
        skipped = {item["message_id"]: item["reason"] for item in extraction["skipped"]}
        self.assertEqual(skipped, {
            "q1": "question_not_explicit_statement",
            "q2": "question_not_explicit_statement",
            "q3": "question_not_explicit_statement",
            "q4": "question_not_explicit_statement",
            "q5": "question_not_explicit_statement",
            "q6": "question_not_explicit_statement",
            "l1": "contradictory_source_labels",
            "l2": "contradictory_source_labels",
            "l3": "contradictory_source_labels",
            "l4": "contradictory_source_labels",
            "l5": "contradictory_source_labels",
            "l6": "contradictory_source_labels",
            "l7": "contradictory_source_labels",
        })
        self.assertEqual(
            {candidate["claim"] for candidate in extraction["candidates"]},
            {"use pytest when running tests.", "使用 pytest 即可！"},
        )
        self.assertTrue(engine._actor_contradicts_owner("Synthetic-AI"))
        self.assertTrue(engine._actor_contradicts_owner("synthetic_助手"))
        self.assertFalse(engine._actor_contradicts_owner("synthetic-owner"))
        self.assertFalse(engine._actor_contradicts_owner("local-ui:alice"))
        with self.assertRaises(engine.ToolError) as ctx:
            engine._validate_correction_claim("使用 pytest 好吗")
        self.assertEqual(ctx.exception.code, "CORRECTION_NOT_EXPLICIT")
        self.assertEqual(engine._validate_correction_claim("使用 pytest 即可！"), "使用 pytest 即可！")

    def test_supersedes_cycle_rejected_before_write(self) -> None:
        doc = load_sample()
        by_id = {message["message_id"]: message for message in doc["messages"]}
        stamp = "2026-12-10T03:00:00Z"
        by_id["m2"]["source"]["observed_at"] = stamp
        by_id["m9"]["source"]["observed_at"] = stamp
        by_id["m2"]["supersedes"] = ["m9"]
        by_id["m9"]["supersedes"] = ["m2"]
        with self.assertRaises(engine.ToolError) as ctx:
            engine.validate_input(doc)
        self.assertEqual(ctx.exception.code, "INPUT_INVALID")
        self.assertIn("cycle", ctx.exception.message)

        env = test_env(self.tmp)
        cycle_input = write_input(self.tmp / "cycle.json", doc)
        cycle_state = self.tmp / "cycle-state"
        cycle_learning = self.tmp / "cycle-learn"
        proc = run_cli([
            "sync", "--input", cycle_input, "--state-dir", cycle_state,
            "--learning-root", cycle_learning, "--learning-bin", BIN, "--now", NOW,
        ], env=env)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        err = json.loads(proc.stderr)
        self.assertEqual(err["error"]["code"], "INPUT_INVALID")
        self.assertIn("cycle", err["error"]["message"])
        self.assertFalse(cycle_state.exists())
        self.assertFalse(cycle_learning.exists())

        three = make_doc([
            make_message("c1", "atlas", "atlas.release", "t", "偏好: 一。", ref="synthetic://atlas/release#c1", observed_at=stamp),
            make_message("c2", "atlas", "atlas.release", "t", "偏好: 二。", ref="synthetic://atlas/release#c2", observed_at=stamp),
            make_message("c3", "atlas", "atlas.release", "t", "偏好: 三。", ref="synthetic://atlas/release#c3", observed_at=stamp),
        ])
        three["messages"][0]["supersedes"] = ["c2"]
        three["messages"][1]["supersedes"] = ["c3"]
        three["messages"][2]["supersedes"] = ["c1"]
        with self.assertRaises(engine.ToolError) as ctx:
            engine.validate_input(three)
        self.assertEqual(ctx.exception.code, "INPUT_INVALID")
        self.assertIn("cycle", ctx.exception.message)


class LearningWorkflowBase(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(BIN.is_file(), f"Learning binary missing: {BIN}")
        self.tmp_obj = tempfile.TemporaryDirectory(prefix="suite-recall-e2e-")
        self.addCleanup(self.tmp_obj.cleanup)
        self.tmp = Path(self.tmp_obj.name)
        self.env = test_env(self.tmp)
        self.sentinel = self.tmp / "sentinel-home"
        self.input_path = write_input(self.tmp / "input.json", load_sample())
        self.state = self.tmp / "state"
        self.learning = self.tmp / "learning"
        self.sync_result = self.sync(self.input_path, self.state, self.learning)

    def sync(self, input_path: Path, state: Path | None = None, learning: Path | None = None) -> dict:
        state = state or self.state
        learning = learning or self.learning
        proc = run_cli([
            "sync", "--input", input_path, "--state-dir", state,
            "--learning-root", learning, "--learning-bin", BIN,
            "--now", NOW,
        ], env=self.env)
        if proc.returncode != 0:
            self.fail(f"sync failed ({proc.returncode}): {proc.stderr}")
        self.assertFalse(self.sentinel.exists(), "HOME sentinel was touched")
        return json.loads(proc.stdout)

    def q(self, *extra: str, state: Path | None = None, learning: Path | None = None, now: str = NOW) -> dict:
        proc = run_cli([
            "query", "--state-dir", state or self.state,
            "--learning-root", learning or self.learning,
            "--learning-bin", BIN, "--now", now, *extra,
        ], env=self.env)
        if proc.returncode != 0:
            self.fail(f"query failed ({proc.returncode}): {proc.stderr}")
        return json.loads(proc.stdout)

    def review(
        self,
        candidate_key: str,
        action: str,
        *,
        state: Path | None = None,
        learning: Path | None = None,
        now: str = NOW,
        **fields: str,
    ) -> dict:
        args = [
            "review", "--state-dir", state or self.state, "--learning-root", learning or self.learning,
            "--learning-bin", BIN, "--now", now,
            "--candidate-id", candidate_key, "--action", action,
            "--actor", fields.pop("actor", "local-ui:alice"),
        ]
        for key, value in fields.items():
            args += [f"--{key}", value]
        proc = run_cli(args, env=self.env)
        if proc.returncode != 0:
            self.fail(f"review failed ({proc.returncode}): {proc.stderr}")
        return json.loads(proc.stdout)

    def profile(self, *args: str) -> dict:
        proc = run_cli([
            "profile", *args, "--state-dir", self.state,
            "--learning-root", self.learning, "--learning-bin", BIN, "--now", NOW,
        ], env=self.env)
        if proc.returncode != 0:
            self.fail(f"profile failed ({proc.returncode}): {proc.stderr}")
        return json.loads(proc.stdout)

    def by_topic(self, query: dict) -> dict[str, dict]:
        return {c["topic"]: c for c in query["candidates"]}


class TestLearningWorkflow(LearningWorkflowBase):
    def test_sync_uses_real_learning_and_is_idempotent(self) -> None:
        result = self.sync_result
        self.assertEqual(result["contract"], "suite-recall.sync")
        self.assertEqual(result["version"], 1)
        self.assertTrue(result["ok"])
        self.assertEqual(result["counts"], {
            "projects": 2, "scenarios": 3, "rules": 2, "candidates": 12,
            "skipped": 10, "ingested_ok": 12, "replayed": 0, "blocked_by_rejection": 0,
        })
        self.assertTrue((self.learning / "learning.db").is_file())
        self.assertFalse((self.state / "learning.db").exists())
        self.assertEqual({p.name for p in self.state.iterdir()}, {"state.json", "work"})
        self.assertEqual({p.name for p in self.learning.iterdir()}, {"learning.db"})
        listed = learning_json(self.learning, "list")
        self.assertEqual(listed["count"], 12)
        pytest_candidate = next(c for c in self.q()["candidates"] if c["claim"] == "测试运行器使用 pytest。")
        pytest_id = pytest_candidate["learning_candidate_id"]
        shown = learning_json(self.learning, "show", "--candidate-id", pytest_id)
        self.assertEqual(shown["candidate"]["target_kind"], "user_profile")
        self.assertEqual(len(shown["candidate"]["evidence"]), 2)
        self.assertEqual(shown["qualification"]["state"], "open")
        # Learning schema is the existing v5 contract, untouched.
        conn = sqlite3.connect(f"file:{self.learning / 'learning.db'}?mode=ro", uri=True)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone()[0], 5)
            tables = {row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            self.assertIn("qualification_history", tables)
            self.assertIn("rejection_overrides", tables)
        finally:
            conn.close()
        # Second sync replays every batch and never doubles evidence.
        again = self.sync(self.input_path, self.state, self.learning)
        self.assertEqual(again["counts"]["replayed"], 12)
        self.assertEqual(again["counts"]["ingested_ok"], 12)
        self.assertEqual(learning_json(self.learning, "list")["count"], 12)
        shown2 = learning_json(self.learning, "show", "--candidate-id", pytest_id)
        self.assertEqual(len(shown2["candidate"]["evidence"]), 2)
        self.assertFalse(self.sentinel.exists())

    def test_status_conflicts_expiry_supersession_filters_and_explanations(self) -> None:
        query = self.q()
        self.assertEqual(query["contract"], "suite-recall.query")
        self.assertEqual(query["version"], 1)
        self.assertTrue(query["ok"])
        self.assertEqual(query["count"], 12)
        self.assertEqual(query["total"], 12)
        self.assertEqual(query["counts"], {"pending": 7, "expired": 1, "superseded": 1, "conflict": 3})
        by_topic = self.by_topic(query)
        self.assertEqual(by_topic["comments"]["status"], "pending")
        self.assertEqual(by_topic["cache"]["status"], "expired")
        self.assertTrue(by_topic["cache"]["flags"]["expired"])
        self.assertEqual(by_topic["cache"]["profile_blockers"][0], "expired")
        self.assertEqual(by_topic["commit_lang"]["status"], "superseded")
        self.assertEqual(len(by_topic["commit_lang"]["superseded_by"]), 1)
        # Same-topic differing claims are both conflicts with each other.
        conflicts = self.q("--status", "conflict")
        self.assertEqual(conflicts["count"], 3)
        for item in conflicts["candidates"]:
            if item["topic"] == "test_runner":
                self.assertTrue(item["flags"]["peer_conflict"])
                self.assertEqual(len(item["conflicts_with"]), 1)
                self.assertNotEqual(item["conflicts_with"][0], item["candidate_key"])
            elif item["topic"] == "version_bump":
                self.assertTrue(item["flags"]["authority_conflict"])
                self.assertEqual(item["rule_conflicts"][0]["rule_id"], "r_version_bump")
        # Expiry is evaluated against --now, not wall clock.
        early = self.q(now=EARLY_NOW)
        early_by_topic = self.by_topic(early)
        self.assertEqual(early_by_topic["cache"]["status"], "pending")
        self.assertNotIn("cache", {k for k, v in early_by_topic.items() if v["status"] == "expired"})
        # Filters: source, status, conflict, project.
        self.assertEqual(self.q("--source", "m10")["count"], 1)
        self.assertEqual(self.q("--source", "m10")["candidates"][0]["topic"], "comments")
        self.assertEqual(self.q("--source", "synthetic://beacon/ops#b1")["count"], 1)
        self.assertEqual(self.q("--conflict", "authority")["count"], 1)
        self.assertEqual(self.q("--conflict", "peer")["count"], 2)
        self.assertEqual(self.q("--conflict", "superseded")["count"], 1)
        self.assertEqual(self.q("--status", "expired")["count"], 1)
        beacon = self.q("--project", "beacon")
        self.assertEqual(beacon["count"], 1)
        self.assertEqual(beacon["candidates"][0]["topic"], "log_retention")
        self.assertEqual(len(beacon["skipped"]), 0)
        # Explanation is available inline and through the dedicated command.
        explained = self.q("--project", "beacon", "--explain")
        self.assertIn(by_topic["log_retention"]["candidate_key"], explained["explanation"])
        comments_key = by_topic["comments"]["candidate_key"]
        proc = run_cli([
            "explain", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", comments_key,
        ], env=self.env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        single = json.loads(proc.stdout)
        self.assertEqual(single["contract"], "suite-recall.explanation")
        self.assertEqual(single["candidate_key"], comments_key)
        self.assertTrue(any(e["kind"] == "source" for e in single["explanation"]))
        self.assertTrue(any(e["kind"] == "status" for e in single["explanation"]))
        # Invalid filters are rejected with a versioned error contract.
        proc = run_cli([
            "query", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--status", "bogus",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "INVALID_USAGE")

    def test_approve_reject_persist_and_rebuild_does_not_resurrect(self) -> None:
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        delivery = by_topic["delivery_report"]["candidate_key"]
        approved = self.review(comments, "approve", reason="explicit preference confirmed")
        self.assertEqual(approved["contract"], "suite-recall.review")
        self.assertEqual(approved["version"], 1)
        self.assertEqual(approved["candidate"]["status"], "approved")
        duplicate = self.review(comments, "approve", reason="explicit preference confirmed")
        self.assertTrue(duplicate["duplicate"])
        ledger = json.loads((self.state / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual(ledger["contract"], "suite-recall.decisions")
        self.assertEqual(ledger["version"], 1)
        self.assertEqual(len(ledger["decisions"]), 1)
        self.assertEqual(ledger["decisions"][0]["action"], "approve")
        # Reject through real Learning qualify with mandatory basis/counterexample.
        rejected = self.review(
            delivery, "reject", reason="report template changed",
            counterexample="version 2 template has no todo section",
        )
        self.assertEqual(rejected["candidate"]["status"], "rejected")
        self.assertEqual(rejected["candidate"]["learning_state"], "rejected")
        rejected_rows = learning_json(self.learning, "qualified", "--state", "rejected", "--json")
        self.assertEqual(rejected_rows["total"], 1)
        self.assertEqual(rejected_rows["qualified"][0]["candidate_id"], rejected["candidate"]["learning_candidate_id"])
        # Rejecting through the CLI requires concrete basis and counterexample.
        bad = run_cli([
            "review", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW,
            "--candidate-id", by_topic["release_checks"]["candidate_key"],
            "--action", "reject", "--actor", "local-ui:alice", "--reason", "no counterexample",
        ], env=self.env)
        self.assertEqual(bad.returncode, 2)
        self.assertEqual(json.loads(bad.stderr)["error"]["code"], "INVALID_REVIEW")
        # Delete only the derived state and rebuild: both decisions survive and
        # the rejected candidate cannot be resurrected by re-ingest/re-extraction.
        (self.state / "state.json").unlink()
        rebuilt = self.sync(self.input_path, self.state, self.learning)
        self.assertEqual(rebuilt["counts"]["candidates"], 12)
        after = self.by_topic(self.q())
        self.assertEqual(after["comments"]["status"], "approved")
        self.assertEqual(after["delivery_report"]["status"], "rejected")
        ledger_after = json.loads((self.state / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual([d["action"] for d in ledger_after["decisions"]], ["approve", "reject"])
        self.assertEqual(learning_json(self.learning, "qualified", "--state", "rejected", "--json")["total"], 1)
        # A new candidate with the same normalized claim but different scope
        # must be stopped by Learning's real anti-rebirth guard.
        doc = load_sample()
        clone = copy.deepcopy(next(m for m in doc["messages"] if m["message_id"] == "m5"))
        clone["message_id"] = "m23"
        clone["project_id"] = "beacon"
        clone["scenario_id"] = "beacon.ops"
        clone["topic"] = "delivery_report_copy"
        clone["source"]["ref"] = "synthetic://beacon/ops#m23"
        clone["source"]["observed_at"] = "2026-12-15T00:00:00Z"
        doc["messages"].append(clone)
        new_input = write_input(self.tmp / "input-rebirth.json", doc)
        state2 = self.tmp / "state2"
        blocked = self.sync(new_input, state2, self.learning)
        self.assertEqual(blocked["counts"]["blocked_by_rejection"], 1)
        blocked_candidate = [c for c in self.q(state=state2)["candidates"] if c["topic"] == "delivery_report_copy"][0]
        self.assertEqual(blocked_candidate["status"], "rejected")
        self.assertTrue(blocked_candidate["ingest_blocked_by_rejection"])
        self.assertEqual(blocked_candidate["learning_candidate_id"], rejected["candidate"]["learning_candidate_id"])
        # Explicit clearing through Learning is recorded and allows review again.
        cleared = self.review(delivery, "clear", reason="new report policy accepts the note")
        self.assertEqual(cleared["action"], "clear")
        self.assertEqual(cleared["candidate"]["status"], "pending")
        self.assertEqual(cleared["candidate"]["learning_state"], "cleared")
        history = learning_json(self.learning, "qualified", "--json")
        delivery_entry = [e for e in history["qualified"] if e["candidate_id"] == rejected["candidate"]["learning_candidate_id"]][0]
        self.assertEqual(delivery_entry["state"], "cleared")
        self.assertEqual(learning_json(self.learning, "qualified", "--state", "rejected", "--json")["total"], 0)

    def test_defer_requires_owner_trigger_and_conflicts_are_not_approvable(self) -> None:
        by_topic = self.by_topic(self.q())
        delivery = by_topic["delivery_report"]["candidate_key"]
        deferred = self.review(
            delivery, "defer", reason="waiting for template",
            owner="docs-owner", trigger="template v3 published",
        )
        self.assertEqual(deferred["candidate"]["status"], "deferred")
        self.assertEqual(deferred["candidate"]["learning_state"], "deferred")
        rows = learning_json(self.learning, "qualified", "--state", "deferred", "--json")
        self.assertEqual(rows["qualified"][0]["owner"], "docs-owner")
        self.assertEqual(rows["qualified"][0]["trigger"], "template v3 published")
        # Approve is refused while deferred; conflict/expired/superseded also refused.
        for topic in ("delivery_report", "test_runner", "version_bump", "cache", "commit_lang"):
            proc = run_cli([
                "review", "--state-dir", self.state, "--learning-root", self.learning,
                "--learning-bin", BIN, "--now", NOW,
                "--candidate-id", by_topic[topic]["candidate_key"],
                "--action", "approve", "--actor", "local-ui:alice", "--reason", "try",
            ], env=self.env)
            self.assertEqual(proc.returncode, 2, f"{topic}: {proc.stderr}")
            err = json.loads(proc.stderr)
            self.assertEqual(err["error"]["code"], "DECISION_NOT_ELIGIBLE", topic)
        # Deferral validation and clear -> approve path.
        bad = run_cli([
            "review", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW,
            "--candidate-id", by_topic["release_checks"]["candidate_key"],
            "--action", "defer", "--actor", "local-ui:alice", "--reason", "later",
        ], env=self.env)
        self.assertEqual(bad.returncode, 2)
        self.assertEqual(json.loads(bad.stderr)["error"]["code"], "INVALID_REVIEW")
        cleared = self.review(delivery, "clear", reason="template v3 is now published")
        self.assertEqual(cleared["candidate"]["status"], "pending")
        approved = self.review(delivery, "approve", reason="reviewed after re-open")
        self.assertEqual(approved["candidate"]["status"], "approved")

    def test_error_contracts_for_missing_or_corrupt_state(self) -> None:
        proc = run_cli([
            "query", "--state-dir", self.tmp / "missing", "--learning-root", self.learning,
            "--learning-bin", BIN,
        ], env=self.env)
        self.assertEqual(proc.returncode, 3)
        err = json.loads(proc.stderr)
        self.assertEqual(err["contract"], "suite-recall.error")
        self.assertEqual(err["error"]["code"], "STATE_MISSING")
        (self.state / "state.json").write_text("{not json", encoding="utf-8")
        proc = run_cli([
            "query", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN,
        ], env=self.env)
        self.assertEqual(proc.returncode, 3)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "STATE_INVALID")
        # Parser usage errors also carry the versioned JSON envelope.
        proc = run_cli(["query", "--state-dir", self.state], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "INVALID_USAGE")


    def test_provenance_is_explicitly_unverified_synthetic_input(self) -> None:
        query = self.q("--project", "atlas", "--explain")
        self.assertFalse(query["provenance_verified"])
        self.assertIn("synthetic", query["provenance_boundary"])
        for candidate in query["candidates"]:
            self.assertFalse(candidate["provenance_verified"])
            source_items = [item for item in candidate["explanation"] if item["kind"] == "source"]
            self.assertTrue(source_items)
            for item in source_items:
                self.assertIn("Self-declared source labels", item["text"])
                self.assertIn("provenance_verified=false", item["text"])
                self.assertNotIn("source is owner", item["text"])
        key = next(c["candidate_key"] for c in query["candidates"] if c["topic"] == "comments")
        proc = run_cli([
            "explain", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", key,
        ], env=self.env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        single = json.loads(proc.stdout)
        self.assertFalse(single["provenance_verified"])
        self.assertIn("synthetic", single["provenance_boundary"])
        state = json.loads((self.state / "state.json").read_text(encoding="utf-8"))
        self.assertFalse(state["provenance_verified"])
        self.assertTrue(all(not item["provenance_verified"] for item in state["candidates"]))

    def test_cross_scope_reject_and_clear_consistency(self) -> None:
        claim = "偏好: 跨项目隔离声明。"
        doc = make_doc([
            make_message("a1", "atlas", "atlas.release", "shared_topic", claim, ref="synthetic://atlas/release#a1"),
            make_message("b1", "beacon", "beacon.ops", "shared_topic", claim, ref="synthetic://beacon/ops#b1"),
        ])
        cross_input = write_input(self.tmp / "cross.json", doc)
        state = self.tmp / "cross_state"
        learning = self.tmp / "cross_learning"
        synced = self.sync(cross_input, state, learning)
        self.assertEqual(synced["counts"]["candidates"], 2)
        initial = self.q(state=state, learning=learning)
        by_project = {c["project_id"]: c for c in initial["candidates"]}
        atlas, beacon = by_project["atlas"], by_project["beacon"]
        self.assertEqual(atlas["rejection_key"], beacon["rejection_key"])
        self.assertNotEqual(atlas["candidate_key"], beacon["candidate_key"])
        self.assertNotEqual(atlas["learning_candidate_id"], beacon["learning_candidate_id"])
        # Cross-project query isolation remains intact.
        atlas_only = self.q("--project", "atlas", state=state, learning=learning)
        self.assertEqual({c["project_id"] for c in atlas_only["candidates"]}, {"atlas"})

        self.review(
            beacon["candidate_key"], "reject", state=state, learning=learning,
            reason="bad", counterexample="case1",
        )
        rejected = {c["project_id"]: c for c in self.q(state=state, learning=learning)["candidates"]}
        self.assertEqual(rejected["atlas"]["status"], "rejected")
        self.assertEqual(rejected["beacon"]["status"], "rejected")
        self.assertEqual(rejected["atlas"]["learning_state"], "open")
        self.assertEqual(rejected["beacon"]["learning_state"], "rejected")

        cleared = self.review(
            beacon["candidate_key"], "clear", state=state, learning=learning,
            reason="claim now accepted",
        )
        self.assertFalse(cleared["duplicate"])
        after_clear = {c["project_id"]: c for c in self.q(state=state, learning=learning)["candidates"]}
        self.assertEqual(after_clear["atlas"]["status"], "pending")
        self.assertEqual(after_clear["beacon"]["status"], "pending")
        self.assertEqual(after_clear["beacon"]["learning_state"], "cleared")
        # Rebuild derived state only: the cross-scope clear persists and does not resurrect rejection.
        (state / "state.json").unlink()
        rebuilt = self.sync(cross_input, state, learning)
        self.assertEqual(rebuilt["counts"]["candidates"], 2)
        rebuilt_view = {c["project_id"]: c for c in self.q(state=state, learning=learning)["candidates"]}
        self.assertEqual(rebuilt_view["atlas"]["status"], "pending")
        self.assertEqual(rebuilt_view["beacon"]["status"], "pending")
        # Repeated identical clear is idempotent.
        repeated = self.review(
            beacon["candidate_key"], "clear", state=state, learning=learning,
            reason="claim now accepted",
        )
        self.assertTrue(repeated["duplicate"])

        # Clearing the scope that has no own Learning qualification row must also work.
        state2 = self.tmp / "cross_state2"
        learning2 = self.tmp / "cross_learning2"
        self.sync(cross_input, state2, learning2)
        self.review(
            beacon["candidate_key"], "reject", state=state2, learning=learning2,
            reason="bad", counterexample="case1",
        )
        local_clear = self.review(
            atlas["candidate_key"], "clear", state=state2, learning=learning2,
            reason="cleared from local claim ledger",
        )
        self.assertFalse(local_clear["duplicate"])
        after_local = {c["project_id"]: c for c in self.q(state=state2, learning=learning2)["candidates"]}
        self.assertEqual(after_local["atlas"]["status"], "pending")
        # Beacon's own Learning qualification is still rejected; a local claim-level clear
        # does not fabricate a Learning clear for another candidate.
        self.assertEqual(after_local["beacon"]["status"], "rejected")
        self.assertEqual(after_local["beacon"]["learning_state"], "rejected")
        cleared_beacon = self.review(
            beacon["candidate_key"], "clear", state=state2, learning=learning2,
            reason="clear beacon qualification too",
        )
        self.assertFalse(cleared_beacon["duplicate"])
        final = {c["project_id"]: c for c in self.q(state=state2, learning=learning2)["candidates"]}
        self.assertEqual(final["atlas"]["status"], "pending")
        self.assertEqual(final["beacon"]["status"], "pending")
        ledger2 = json.loads((state2 / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual([d["action"] for d in ledger2["decisions"]], ["reject", "clear", "clear"])
        self.assertIsNone(ledger2["decisions"][1]["learning_event_seq"])
        self.assertIsInstance(ledger2["decisions"][2]["learning_event_seq"], int)

    def test_external_learning_reject_clear_does_not_resurrect_approval(self) -> None:
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        approved = self.review(comments, "approve", reason="confirmed preference")
        self.assertEqual(approved["candidate"]["status"], "approved")
        self.assertTrue(approved["candidate"]["profile_eligible"])
        ledger = json.loads((self.state / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual(ledger["decisions"][0]["action"], "approve")
        self.assertEqual(ledger["decisions"][0]["learning_event_seq"], 0)
        enabled = self.profile("enable", "--actor", "local-ui:alice", "--reason", "explicit opt-in")
        self.assertIn("代码注释使用中文。", json.dumps(enabled, ensure_ascii=False))
        cid = approved["candidate"]["learning_candidate_id"]

        external_reject = learning_json(
            self.learning, "qualify", "--candidate-id", cid, "--state", "rejected",
            "--actor", "external:auditor", "--basis", "external finding",
            "--counterexample", "external case",
        )
        self.assertFalse(external_reject["duplicate"])
        rejected = self.by_topic(self.q())["comments"]
        self.assertEqual(rejected["status"], "rejected")
        self.assertEqual(rejected["learning_state"], "rejected")
        self.assertFalse(rejected["profile_eligible"])
        self.assertNotIn("代码注释使用中文。", json.dumps(self.profile("show"), ensure_ascii=False))

        external_clear = learning_json(
            self.learning, "qualify", "--candidate-id", cid, "--state", "cleared",
            "--actor", "external:auditor", "--basis", "external resolution",
        )
        self.assertGreater(external_clear["event_seq"], external_reject["event_seq"])
        after_clear = self.by_topic(self.q())["comments"]
        self.assertEqual(after_clear["status"], "pending")
        self.assertEqual(after_clear["learning_state"], "cleared")
        self.assertEqual(after_clear["latest_decision"]["action"], "approve")
        self.assertTrue(after_clear["approval_invalidated"])
        self.assertTrue(after_clear["flags"]["approval_invalidated"])
        self.assertIn("approval_invalidated", after_clear["profile_blockers"])
        self.assertFalse(after_clear["profile_eligible"])
        self.assertNotIn("代码注释使用中文。", json.dumps(self.profile("show"), ensure_ascii=False))

        reapproved = self.review(comments, "approve", reason="explicitly re-approved after external change")
        self.assertFalse(reapproved["duplicate"])
        self.assertEqual(reapproved["candidate"]["status"], "approved")
        self.assertFalse(reapproved["candidate"]["approval_invalidated"])
        ledger2 = json.loads((self.state / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual([d["action"] for d in ledger2["decisions"]], ["approve", "approve"])
        self.assertEqual(ledger2["decisions"][1]["learning_event_seq"], external_clear["event_seq"])
        self.assertIn("代码注释使用中文。", json.dumps(self.profile("show"), ensure_ascii=False))
        self.assertTrue(self.review(comments, "approve", reason="again")["duplicate"])

    def test_reject_duplicate_with_different_counterexample_is_a_conflict(self) -> None:
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        first = self.review(comments, "reject", reason="bad", counterexample="case1")
        self.assertFalse(first["duplicate"])
        cid = first["candidate"]["learning_candidate_id"]
        ledger_path = self.state / "decisions.json"
        self.assertEqual(len(json.loads(ledger_path.read_text(encoding="utf-8"))["decisions"]), 1)

        proc = run_cli([
            "review", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", comments,
            "--action", "reject", "--actor", "local-ui:alice", "--reason", "bad",
            "--counterexample", "case2 NEW",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        err = json.loads(proc.stderr)
        self.assertEqual(err["error"]["code"], "REVIEW_CONFLICT")
        self.assertIn("counterexample", err["error"]["details"]["fields"])
        ledger = json.loads(ledger_path.read_text(encoding="utf-8"))
        self.assertEqual(len(ledger["decisions"]), 1)
        self.assertEqual(ledger["decisions"][0]["counterexample"], "case1")
        shown = learning_json(self.learning, "show", "--candidate-id", cid)
        history = shown["qualification"]["history"]
        self.assertEqual(len(history), 1)
        self.assertEqual(history[0]["counterexample"], "case1")
        self.assertEqual(history[0]["basis"], "bad")

        # Same request/actor is an idempotent duplicate on both ledgers.
        same = self.review(comments, "reject", reason="bad", counterexample="case1")
        self.assertTrue(same["duplicate"])
        self.assertEqual(len(json.loads(ledger_path.read_text(encoding="utf-8"))["decisions"]), 1)
        self.assertEqual(len(learning_json(self.learning, "show", "--candidate-id", cid)["qualification"]["history"]), 1)
        # Different actor with same basis is also refused instead of claiming an unrecorded actor.
        proc = run_cli([
            "review", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", comments,
            "--action", "reject", "--actor", "local-ui:bob", "--reason", "bad",
            "--counterexample", "case1",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "REVIEW_CONFLICT")
        self.assertIn("actor", json.loads(proc.stderr)["error"]["details"]["fields"])
        self.assertEqual(len(json.loads(ledger_path.read_text(encoding="utf-8"))["decisions"]), 1)

        # A changed basis appends a real new Learning qualification and matching local decision.
        changed = self.review(comments, "reject", reason="stronger basis", counterexample="case2 NEW")
        self.assertFalse(changed["duplicate"])
        ledger2 = json.loads(ledger_path.read_text(encoding="utf-8"))
        self.assertEqual(len(ledger2["decisions"]), 2)
        self.assertEqual(ledger2["decisions"][-1]["counterexample"], "case2 NEW")
        history2 = learning_json(self.learning, "show", "--candidate-id", cid)["qualification"]["history"]
        self.assertEqual(len(history2), 2)
        self.assertEqual(history2[-1]["basis"], "stronger basis")
        self.assertEqual(history2[-1]["counterexample"], "case2 NEW")

    def test_rebuild_preserves_creation_metadata_and_uses_new_revision_for_raw_change(self) -> None:
        doc = make_doc([
            make_message(
                "e1", "atlas", "atlas.release", "tool", "Preference: Use pytest.",
                ref="synthetic://atlas/release#e1", observed_at="2026-12-10T01:00:00Z",
            ),
        ], created_at="2026-12-09T00:00:00Z")
        first_input = write_input(self.tmp / "rebuild-1.json", doc)
        state = self.tmp / "rebuild_state"
        learning = self.tmp / "rebuild_learning"
        first = self.sync(first_input, state, learning)
        self.assertEqual(first["counts"]["ingested_ok"], 1)
        candidate_key = first["candidates"][0]["candidate_key"]
        cid = first["candidates"][0]["learning_candidate_id"]
        shown = learning_json(learning, "show", "--candidate-id", cid)
        self.assertEqual(shown["candidate"]["revision"], 1)
        self.assertEqual(shown["candidate"]["claim"], "Use pytest.")
        self.assertEqual(shown["candidate"]["created_at"], "2026-12-09T00:00:00.000Z")

        # Rebuild with identical input replays without mutating content.
        (state / "state.json").unlink()
        replay = self.sync(first_input, state, learning)
        self.assertEqual(replay["counts"]["replayed"], 1)
        self.assertEqual(learning_json(learning, "show", "--candidate-id", cid)["candidate"]["revision"], 1)

        # Changing only the input global created_at rebuilds against stored creation metadata.
        changed_created = copy.deepcopy(doc)
        changed_created["created_at"] = "2026-12-09T12:00:00Z"
        created_input = write_input(self.tmp / "rebuild-2.json", changed_created)
        (state / "state.json").unlink()
        rebuilt_created = self.sync(created_input, state, learning)
        self.assertEqual(rebuilt_created["counts"]["candidates"], 1)
        shown2 = learning_json(learning, "show", "--candidate-id", cid)
        self.assertEqual(shown2["candidate"]["revision"], 1)
        self.assertEqual(shown2["candidate"]["created_at"], "2026-12-09T00:00:00.000Z")

        # A raw claim case change under the same normalized identity becomes current+1,
        # keeps the first created_at and never moves updated_at backwards.
        changed_case = copy.deepcopy(changed_created)
        changed_case["updated_at"] = "2026-12-15T00:00:00Z"
        changed_case["messages"][0]["text"] = "Preference: use pytest."
        case_input = write_input(self.tmp / "rebuild-3.json", changed_case)
        (state / "state.json").unlink()
        rebuilt_case = self.sync(case_input, state, learning)
        self.assertEqual(rebuilt_case["candidates"][0]["candidate_key"], candidate_key)
        self.assertEqual(rebuilt_case["candidates"][0]["learning_candidate_id"], cid)
        self.assertEqual(rebuilt_case["actions"][0]["revision"], 2)
        shown3 = learning_json(learning, "show", "--candidate-id", cid)
        self.assertEqual(shown3["candidate"]["revision"], 2)
        self.assertEqual(shown3["candidate"]["claim"], "use pytest.")
        self.assertEqual(shown3["candidate"]["created_at"], "2026-12-09T00:00:00.000Z")
        self.assertEqual(shown3["candidate"]["updated_at"], "2026-12-16T00:00:00.000Z")
        self.assertEqual([rev["revision"] for rev in shown3["revisions"]], [1, 2])
        view = self.q(state=state, learning=learning)
        self.assertEqual(view["candidates"][0]["claim"], "use pytest.")
        self.assertEqual(view["candidates"][0]["status"], "pending")
        # Another identical rebuild stays at revision 2 and replays.
        again = self.sync(case_input, state, learning)
        self.assertEqual(again["counts"]["replayed"], 1)
        self.assertEqual(learning_json(learning, "show", "--candidate-id", cid)["candidate"]["revision"], 2)

    def test_failed_sync_leaves_sentinel_recovers_and_reads_input_once(self) -> None:
        old_state_bytes = (self.state / "state.json").read_bytes()
        old_state = json.loads(old_state_bytes)
        doc = load_sample()
        doc["updated_at"] = "2026-12-16T01:00:00Z"
        changed_input = write_input(self.tmp / "input-midfail.json", doc)
        original_ingest = engine.LearningClient.ingest_candidate
        calls: list[str] = []

        def flaky_ingest(client, payload, candidate_key):
            calls.append(candidate_key)
            if len(calls) == 1:
                return original_ingest(client, payload, candidate_key)
            raise engine.LearningCallError(
                "injected mid-sync failure", learning_code="INJECTED_FAILURE", learning_exit=3
            )

        with mock.patch.object(engine.LearningClient, "ingest_candidate", flaky_ingest):
            with self.assertRaises(engine.LearningCallError):
                engine.sync_input(changed_input, self.state, self.learning, str(BIN), now=NOW)
        self.assertEqual(len(calls), 2)
        sentinel = self.state / "sync_in_progress.json"
        self.assertTrue(sentinel.is_file())
        self.assertEqual((self.state / "state.json").read_bytes(), old_state_bytes)

        proc = run_cli([
            "query", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW,
        ], env=self.env)
        self.assertEqual(proc.returncode, 3, proc.stderr)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "SYNC_IN_PROGRESS")
        proc = run_cli([
            "profile", "show", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW,
        ], env=self.env)
        self.assertEqual(proc.returncode, 3, proc.stderr)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "SYNC_IN_PROGRESS")

        first_candidate = next(c for c in old_state["candidates"] if c["candidate_key"] == calls[0])
        mutated = learning_json(self.learning, "show", "--candidate-id", first_candidate["learning_candidate_id"])
        self.assertEqual(mutated["candidate"]["updated_at"], "2026-12-16T01:00:00.000Z")

        read_calls: list[Path] = []
        real_read_bytes = Path.read_bytes

        def counting_read_bytes(path):
            if path == changed_input:
                read_calls.append(path)
            return real_read_bytes(path)

        with mock.patch.object(Path, "read_bytes", new=counting_read_bytes):
            recovered = engine.sync_input(changed_input, self.state, self.learning, str(BIN), now=NOW)
        self.assertEqual(len(read_calls), 1)
        self.assertEqual(recovered["contract"], "suite-recall.sync")
        self.assertEqual(recovered["counts"]["candidates"], 12)
        self.assertFalse(sentinel.exists())
        self.assertEqual({p.name for p in self.state.iterdir()}, {"state.json", "work"})
        new_state = json.loads((self.state / "state.json").read_text(encoding="utf-8"))
        self.assertEqual(new_state["input"]["updated_at"], "2026-12-16T01:00:00.000Z")
        self.assertEqual(new_state["input"]["sha256"], hashlib.sha256(changed_input.read_bytes()).hexdigest())
        self.assertNotEqual((self.state / "state.json").read_bytes(), old_state_bytes)
        query = self.q()
        self.assertEqual(query["total"], 12)
        self.assertEqual(query["counts"], {"pending": 7, "expired": 1, "superseded": 1, "conflict": 3})


class TestProfile(LearningWorkflowBase):
    def test_profile_default_off_and_only_approved_explicit_preferences(self) -> None:
        by_topic = self.by_topic(self.q())
        # Default off: even an approved preference is not emitted.
        disabled = self.profile("show")
        self.assertEqual(disabled["contract"], "suite-recall.profile")
        self.assertEqual(disabled["version"], 1)
        self.assertFalse(disabled["enabled"])
        self.assertEqual(disabled["projects"], [])
        self.assertNotIn("代码注释使用中文", json.dumps(disabled, ensure_ascii=False))
        self.review(by_topic["comments"]["candidate_key"], "approve", reason="confirmed")
        self.review(by_topic["delivery_report"]["candidate_key"], "approve", reason="feedback confirmed")
        still_disabled = self.profile("show")
        self.assertFalse(still_disabled["enabled"])
        self.assertEqual(still_disabled["projects"], [])
        # Explicit enable.
        enabled = self.profile("enable", "--actor", "local-ui:alice", "--reason", "explicit opt-in")
        self.assertTrue(enabled["enabled"])
        statements = [
            pref["statement"] for project in enabled["projects"] for pref in project["preferences"]
        ]
        self.assertEqual(statements, ["代码注释使用中文。"])
        # Feedback (delivery_report), pending, conflicts, expired and superseded
        # candidates never enter the profile.
        self.assertNotIn("交付报告必须注明限制和待办。", json.dumps(enabled, ensure_ascii=False))
        # Rule-conflicting preference cannot be approved or included.
        for topic in ("version_bump", "cache", "commit_lang"):
            proc = run_cli([
                "review", "--state-dir", self.state, "--learning-root", self.learning,
                "--learning-bin", BIN, "--now", NOW,
                "--candidate-id", by_topic[topic]["candidate_key"],
                "--action", "approve", "--actor", "local-ui:alice", "--reason", "not eligible",
            ], env=self.env)
            self.assertEqual(proc.returncode, 2, topic)
        self.assertEqual(
            [p["statement"] for pr in self.profile("show")["projects"] for p in pr["preferences"]],
            ["代码注释使用中文。"],
        )
        # Authoritative rules are shown separately and untouched.
        all_rules = [r["rule_id"] for pr in enabled["projects"] for r in pr["authoritative_rules"]]
        self.assertEqual(all_rules, ["r_display_policy", "r_version_bump"])
        self.assertIn("never overridden", enabled["authority_notice"])

    def test_profile_correct_withdraw_disable_and_authority_conflict(self) -> None:
        # Add a rule and a pending preference identical to it in a fresh
        # beacon topic, so it can be approved and then corrected into a
        # rule-conflicting statement.
        doc = load_sample()
        doc["rules"].append({
            "rule_id": "r_log_format",
            "project_id": "beacon",
            "scenario_id": "beacon.ops",
            "topic": "log_format",
            "statement": "日志格式只使用 JSON。",
        })
        template = copy.deepcopy(next(m for m in doc["messages"] if m["message_id"] == "b1"))
        template["message_id"] = "m24"
        template["topic"] = "log_format"
        template["source"]["ref"] = "synthetic://beacon/ops#m24"
        template["source"]["observed_at"] = "2026-12-10T05:10:00Z"
        template["text"] = "偏好: 日志格式只使用 JSON。"
        doc["messages"].append(template)
        self.input_path = write_input(self.tmp / "input-rule-ok.json", doc)
        self.sync_result = self.sync(self.input_path, self.state, self.learning)
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        self.review(comments, "approve", reason="confirmed")
        # Correcting while disabled is refused.
        proc = run_cli([
            "profile", "correct", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", comments,
            "--claim", "代码注释使用简体中文。", "--actor", "local-ui:alice", "--reason", "clarify",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "PROFILE_DISABLED")
        self.profile("enable", "--actor", "local-ui:alice", "--reason", "explicit opt-in")
        # Correcting a non-approved candidate is refused.
        proc = run_cli([
            "profile", "correct", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", by_topic["release_checks"]["candidate_key"],
            "--claim", "不要这样做。", "--actor", "local-ui:alice", "--reason", "x",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "PROFILE_ITEM_NOT_ACTIVE")
        # Valid correction.
        corrected = self.profile(
            "correct", "--candidate-id", comments, "--claim", "代码注释使用简体中文。",
            "--actor", "local-ui:alice", "--reason", "clarify wording",
        )
        item = [p for pr in corrected["projects"] for p in pr["preferences"] if p["candidate_key"] == comments][0]
        self.assertEqual(item["statement"], "代码注释使用简体中文。")
        self.assertEqual(item["original_statement"], "代码注释使用中文。")
        self.assertTrue(item["corrected"])
        self.assertEqual(item["correction"]["actor"], "local-ui:alice")
        self.assertEqual(item["authority"], "advisory_preference_not_a_rule")
        controls = json.loads((self.state / "profile_controls.json").read_text(encoding="utf-8"))
        self.assertEqual(controls["contract"], "suite-recall.profile-controls")
        self.assertEqual(controls["version"], 1)
        self.assertEqual(controls["corrections"][comments]["claim"], "代码注释使用简体中文。")
        # Negative corrections: speculative, empty, and rule conflict.
        for claim, code in [
            ("可能使用英文注释。", "CORRECTION_NOT_EXPLICIT"),
            ("   ", "INVALID_CORRECTION"),
        ]:
            proc = run_cli([
                "profile", "correct", "--state-dir", self.state, "--learning-root", self.learning,
                "--learning-bin", BIN, "--now", NOW, "--candidate-id", comments,
                "--claim", claim, "--actor", "local-ui:alice", "--reason", "bad",
            ], env=self.env)
            self.assertEqual(proc.returncode, 2, claim)
            self.assertEqual(json.loads(proc.stderr)["error"]["code"], code)
        # Approve the rule-identical candidate, then try to correct it into an override.
        rule_key = next(c["candidate_key"] for c in self.q()["candidates"] if c["claim"] == "日志格式只使用 JSON。")
        self.assertEqual(next(c["status"] for c in self.q()["candidates"] if c["candidate_key"] == rule_key), "pending")
        self.review(rule_key, "approve", reason="same as rule for this test")
        proc = run_cli([
            "profile", "correct", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", NOW, "--candidate-id", rule_key,
            "--claim", "日志格式只使用纯文本。", "--actor", "local-ui:alice", "--reason", "override attempt",
        ], env=self.env)
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(json.loads(proc.stderr)["error"]["code"], "AUTHORITATIVE_RULE_CONFLICT")
        statements = [p["statement"] for pr in self.profile("show")["projects"] for p in pr["preferences"]]
        self.assertIn("代码注释使用简体中文。", statements)
        # Reload (fresh CLI process) keeps the correction.
        again = self.profile("show")
        self.assertIn("代码注释使用简体中文。", [p["statement"] for pr in again["projects"] for p in pr["preferences"]])
        # Withdraw one item; it disappears and survives reload/re-enable.
        withdrawn = self.profile(
            "withdraw", "--candidate-id", comments, "--actor", "local-ui:alice", "--reason", "no longer want it",
        )
        self.assertNotIn(comments, [p["candidate_key"] for pr in withdrawn["projects"] for p in pr["preferences"]])
        self.assertNotIn("代码注释使用简体中文。", json.dumps(self.profile("show"), ensure_ascii=False))
        # Disable (switch the whole profile off): no preferences emitted.
        disabled = self.profile("disable", "--actor", "local-ui:alice", "--reason", "pause profile")
        self.assertFalse(disabled["enabled"])
        self.assertEqual(disabled["projects"], [])
        disabled_text = json.dumps(self.profile("show"), ensure_ascii=False)
        self.assertNotIn("代码注释使用简体中文。", disabled_text)
        self.assertNotIn("版本号只由发布脚本修改。", disabled_text)
        # Explicit re-enable still does not bring the individually withdrawn item back.
        re_enabled = self.profile("enable", "--actor", "local-ui:alice", "--reason", "opt in again")
        self.assertTrue(re_enabled["enabled"])
        statements = [p["statement"] for pr in re_enabled["projects"] for p in pr["preferences"]]
        self.assertNotIn("代码注释使用简体中文。", statements)
        self.assertIn("日志格式只使用 JSON。", statements)
        controls = json.loads((self.state / "profile_controls.json").read_text(encoding="utf-8"))
        self.assertEqual(
            [h["action"] for h in controls["history"]],
            ["enable", "correct", "withdraw", "disable", "enable"],
        )
        self.assertFalse(controls["enabled"] is False)  # re-enabled state persists


    def test_profile_excludes_expired_and_newly_conflicting_approved_preferences(self) -> None:
        # Approve a preference while it is still valid, enable the profile,
        # then evaluate it after expiry: it must disappear from the profile.
        by_topic = self.by_topic(self.q(now=EARLY_NOW))
        cache = by_topic["cache"]["candidate_key"]
        proc = run_cli([
            "review", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", EARLY_NOW, "--candidate-id", cache,
            "--action", "approve", "--actor", "local-ui:alice", "--reason", "valid today",
        ], env=self.env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(json.loads(proc.stdout)["candidate"]["status"], "approved")
        proc = run_cli([
            "profile", "enable", "--state-dir", self.state, "--learning-root", self.learning,
            "--learning-bin", BIN, "--now", EARLY_NOW, "--actor", "local-ui:alice", "--reason", "opt-in",
        ], env=self.env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        early_profile = json.loads(proc.stdout)
        self.assertIn("临时使用旧缓存。", json.dumps(early_profile, ensure_ascii=False))
        later = self.profile("show")
        self.assertNotIn("临时使用旧缓存。", json.dumps(later, ensure_ascii=False))
        # Approve a currently valid preference, then add a conflicting claim
        # through the real input contract: both become conflict and the
        # previously approved one is removed from the profile.
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        self.review(comments, "approve", reason="confirmed")
        self.assertIn("代码注释使用中文。", json.dumps(self.profile("show"), ensure_ascii=False))
        doc = load_sample()
        candidate = copy.deepcopy(next(m for m in doc["messages"] if m["message_id"] == "m10"))
        candidate["message_id"] = "m25"
        candidate["text"] = "偏好: 代码注释使用英文。"
        candidate["source"]["ref"] = "synthetic://atlas/release#m25"
        candidate["source"]["observed_at"] = "2026-12-15T05:00:00Z"
        doc["messages"].append(candidate)
        self.input_path = write_input(self.tmp / "input-conflict.json", doc)
        self.sync(self.input_path, self.state, self.learning)
        after = self.q("--source", "m10")
        self.assertEqual(after["count"], 1)
        self.assertEqual(after["candidates"][0]["status"], "conflict")
        self.assertNotIn("代码注释使用中文。", json.dumps(self.profile("show"), ensure_ascii=False))
        self.assertNotIn("代码注释使用英文。", json.dumps(self.profile("show"), ensure_ascii=False))


class UiClient:
    def __init__(self, base_url: str) -> None:
        self.base = base_url.rstrip("/")
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            urllib.request.HTTPCookieProcessor(self.jar),
        )

    def request(self, path: str, data: bytes | None = None, headers: dict | None = None) -> tuple[int, dict, str, str]:
        url = self.base + path
        request = urllib.request.Request(url, data=data, headers=headers or {}, method="POST" if data is not None else "GET")
        try:
            with self.opener.open(request, timeout=30) as response:
                body = response.read().decode("utf-8")
                return response.status, dict(response.headers), response.geturl(), body
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            return exc.code, dict(exc.headers), exc.geturl(), body

    def get(self, path: str) -> tuple[int, dict, str, str]:
        return self.request(path)

    def post_form(
        self,
        path: str,
        fields: dict[str, str] | None = None,
        *,
        raw: bytes | None = None,
        headers: dict[str, str] | None = None,
    ) -> tuple[int, dict, str, str]:
        if raw is None:
            raw = urllib.parse.urlencode(fields or {}).encode("utf-8")
        request_headers = {"Content-Type": "application/x-www-form-urlencoded"}
        request_headers.update(headers or {})
        return self.request(path, data=raw, headers=request_headers)


def extract_csrf(body: str) -> str:
    match = re.search(r'name="csrf" value="([^"]+)"', body)
    if not match:
        raise AssertionError("CSRF hidden input missing from page")
    return match.group(1)


def candidate_segment(body: str, candidate_key: str) -> str:
    marker = f"candidate_key {candidate_key}"
    pos = body.find(marker)
    if pos < 0:
        raise AssertionError(f"candidate {candidate_key} not found in page")
    start = body.rfind("<article", 0, pos)
    end = body.find("</article>", pos)
    return body[start:end + len("</article>")] if end >= 0 else body[start:pos + 800]


def without_details(body: str) -> str:
    """Return only content that is visible without expanding <details>."""
    return re.sub(r"<details\b.*?</details>", "", body, flags=re.DOTALL)


def action_forms(body: str) -> list[str]:
    return re.findall(r'<form class="actionform".*?</form>', body, flags=re.DOTALL)


UI_BOUNDARY_TERMS = (
    "输入仅声明来源",
    "显式合成输入",
    "自报",
    "未独立核验",
    "provenance_verified=false",
)


class UiTestBase(LearningWorkflowBase):
    def assert_visible_boundary(self, body: str, where: str) -> None:
        visible = without_details(body)
        for term in UI_BOUNDARY_TERMS:
            self.assertIn(term, visible, f"{where}: visible page lacks boundary term {term!r}")
        for stale in (
            "显式用户来源（owner / interactive / 无召回污染）",
            "从显式、可追溯的用户来源抽取候选",
        ):
            self.assertNotIn(stale, body, f"{where}: stale unqualified provenance wording")
            self.assertNotIn(stale, visible, f"{where}: stale unqualified provenance wording")

    def assert_action_forms_boundary(self, body: str, where: str, expected_actions: tuple[str, ...]) -> None:
        forms = action_forms(body)
        self.assertTrue(forms, f"{where}: expected rendered action forms")
        for action in expected_actions:
            matching = [form for form in forms if f'action="{action}"' in form]
            self.assertTrue(matching, f"{where}: missing action form {action}")
            for form in matching:
                for term in ("输入自报", "未独立核验", "provenance_verified=false"):
                    self.assertIn(term, form, f"{where}: action form {action} lacks {term!r}")
        for form in forms:
            for term in ("输入自报", "未独立核验", "provenance_verified=false"):
                self.assertIn(term, form, f"{where}: action form lacks {term!r}")

    def start_ui(self) -> tuple[subprocess.Popen, str]:
        proc = subprocess.Popen(
            [
                sys.executable, "-B", str(CLI), "serve",
                "--state-dir", str(self.state), "--learning-root", str(self.learning),
                "--learning-bin", str(BIN), "--port", "0", "--now", NOW,
            ],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            encoding="utf-8", cwd=str(ROOT), env=self.env,
        )

        def stop() -> None:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            for stream in (proc.stdout, proc.stderr):
                try:
                    stream.close()
                except Exception:
                    pass

        self.addCleanup(stop)
        line = proc.stdout.readline()
        match = re.search(r"=(http://127\.0\.0\.1:\d+/)", line)
        if not match:
            stderr = proc.stderr.read() if proc.stderr else ""
            self.fail(f"UI did not announce a loopback URL: {line!r} stderr={stderr[:1000]}")
        return proc, match.group(1)


class TestUiInteraction(UiTestBase):
    def test_ui_security_escaping_and_actual_interactions(self) -> None:
        proc, url = self.start_ui()
        client = UiClient(url)
        # Dashboard and security headers.
        status, headers, _, body = client.get("/")
        self.assertEqual(status, 200)
        self.assertIn("default-src 'none'", headers.get("Content-Security-Policy", ""))
        self.assertEqual(headers.get("X-Content-Type-Options"), "nosniff")
        self.assertEqual(headers.get("X-Frame-Options"), "DENY")
        self.assertEqual(headers.get("Cache-Control"), "no-store")
        # no-referrer makes Chromium send Origin: null on same-origin form POSTs.
        self.assertEqual(headers.get("Referrer-Policy"), "same-origin")
        self.assertIn("画像：关闭（默认）", body)
        self.assertIn('data-provenance-boundary="unverified"', body)
        self.assert_visible_boundary(body, "dashboard")
        self.assertNotIn("<script>", body.lower())
        # Project browse: malicious synthetic text is escaped everywhere.
        status, _, _, atlas = client.get("/project?project_id=atlas")
        self.assertEqual(status, 200)
        self.assert_visible_boundary(atlas, "project")
        self.assert_action_forms_boundary(atlas, "project", ("/review",))
        for raw in (
            '<script>alert("claim")</script>',
            '<script>alert("title")</script>',
            '<script>alert("rule")</script>',
            '<img src=x onerror=alert(1)>',
        ):
            self.assertNotIn(raw, atlas)
        self.assertIn("&lt;script&gt;", atlas)
        self.assertNotIn("<img src=x", atlas)
        self.assertIn("合成安全样例", atlas)
        # Source/status/conflict filters actually work in the UI.
        status, _, _, filtered = client.get("/project?project_id=atlas&status=conflict&conflict=authority")
        self.assertEqual(status, 200)
        self.assertIn("r_version_bump", filtered)
        self.assertNotIn("代码注释使用中文。", filtered)
        status, _, _, by_source = client.get("/project?project_id=atlas&source=m10")
        self.assertEqual(status, 200)
        self.assertIn("代码注释使用中文。", by_source)
        self.assertNotIn("发布前先运行离线测试。", by_source)
        # The rendered page exposes real forms (hidden candidate key + action endpoints).
        comments_key_for_form = self.by_topic(self.q())["comments"]["candidate_key"]
        self.assertIn('action="/review"', atlas)
        self.assertIn(f'name="candidate_key" value="{comments_key_for_form}"', atlas)
        self.assertIn('name="csrf"', atlas)
        self.assertIn('href="/profile"', body)
        # Candidate evidence panel and approval controls state the unverified,
        # self-declared synthetic boundary in visible (non-collapsed) text too.
        comments_card = candidate_segment(atlas, comments_key_for_form)
        self.assert_visible_boundary(comments_card, "candidate card")
        self.assertIn("显式合成输入的自报标签", comments_card)
        self.assertIn("未对归档或 Learning gate 独立核验", comments_card)
        self.assertNotIn("显式用户来源", comments_card)
        # Cross-project isolation: beacon page contains only beacon material.
        status, _, _, beacon = client.get("/project?project_id=beacon")
        self.assertEqual(status, 200)
        self.assertIn("日志保留三十天。", beacon)
        self.assertNotIn("代码注释使用中文。", beacon)
        self.assertNotIn("合成安全样例", beacon)
        self.assertNotIn("r_version_bump", beacon)
        # Host and CSRF/origin defenses.
        status, _, _, _ = client.request("/", headers={"Host": "evil.example"})
        self.assertEqual(status, 403)
        fresh = UiClient(url)
        status, _, _, bad = fresh.post_form("/review", {"candidate_key": "x", "action": "approve"})
        self.assertEqual(status, 403)
        self.assertIn("CSRF_FAILED", bad)
        status, _, _, bad = client.post_form("/review", {"candidate_key": "x", "action": "approve"})
        self.assertEqual(status, 403)
        self.assertIn("CSRF_FAILED", bad)
        token = extract_csrf(atlas)
        parsed_url = urllib.parse.urlsplit(url)
        same_origin = f"{parsed_url.scheme}://{parsed_url.netloc}"
        for rejected_origin in (
            "http://evil.example",
            "null",
            f"http://127.0.0.1:{parsed_url.port + 1}",
            f"http://localhost:{parsed_url.port}",
            f"https://127.0.0.1:{parsed_url.port}",
        ):
            status, _, _, bad = client.request(
                "/review",
                data=urllib.parse.urlencode({
                    "csrf": token, "candidate_key": "x", "action": "approve",
                }).encode("utf-8"),
                headers={"Content-Type": "application/x-www-form-urlencoded", "Origin": rejected_origin},
            )
            self.assertEqual(status, 403, rejected_origin)
            self.assertIn("ORIGIN_REJECTED", bad, rejected_origin)
        self.assertFalse((self.state / "decisions.json").exists())
        # An accepted same-origin Origin still requires the session cookie and
        # CSRF hidden field.
        status, _, _, bad = fresh.request(
            "/review",
            data=urllib.parse.urlencode({
                "csrf": token, "candidate_key": "x", "action": "approve",
            }).encode("utf-8"),
            headers={"Content-Type": "application/x-www-form-urlencoded", "Origin": same_origin},
        )
        self.assertEqual(status, 403)
        self.assertIn("CSRF_FAILED", bad)
        status, _, _, _ = client.get("/review")
        self.assertEqual(status, 404)
        # Oversized form and wrong content type are rejected before action processing.
        huge = b"csrf=" + b"a" * 70000
        status, _, _, _ = client.post_form("/review", raw=huge)
        self.assertEqual(status, 413)
        status, _, _, _ = client.request(
            "/review", data=b"{}", headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 415)
        # State-changing actual interaction: approve via the rendered form endpoint.
        by_topic = self.by_topic(self.q())
        comments = by_topic["comments"]["candidate_key"]
        delivery = by_topic["delivery_report"]["candidate_key"]
        release = by_topic["release_checks"]["candidate_key"]
        display = by_topic["display_name"]["candidate_key"]
        conflict = by_topic["test_runner"]["candidate_key"]
        # Real approve on /review with the exact same-origin Origin header a
        # browser sends for the rendered form.
        status, _, final_url, body = client.post_form("/review", {
            "csrf": token, "candidate_key": comments, "action": "approve",
            "reviewer": "alice", "reason": "explicit preference confirmed",
        }, headers={"Origin": same_origin})
        self.assertEqual(status, 200)
        self.assertIn("notice=", final_url)
        self.assertIn("已保存审核决定", body)
        self.assert_visible_boundary(body, "post-approve project")
        seg = candidate_segment(body, comments)
        self.assertIn("已批准", seg)
        self.assertIn("local-ui:alice", seg)
        self.assert_visible_boundary(seg, "approved candidate card")
        ledger = json.loads((self.state / "decisions.json").read_text(encoding="utf-8"))
        self.assertEqual(ledger["decisions"][0]["action"], "approve")
        # Reject delivery_report through the UI form with a counterexample.
        status, _, final_url, body = client.post_form("/review", {
            "csrf": token, "candidate_key": delivery, "action": "reject",
            "reviewer": "alice", "reason": "template changed",
            "counterexample": "new template has no todo section",
        })
        self.assertEqual(status, 200)
        seg = candidate_segment(body, delivery)
        self.assertIn("已拒绝", seg)
        self.assertEqual(learning_json(self.learning, "qualified", "--state", "rejected", "--json")["total"], 1)
        # Conflict candidate cannot be approved via crafted form either.
        status, _, final_url, body = client.post_form("/review", {
            "csrf": token, "candidate_key": conflict, "action": "approve",
            "reviewer": "alice", "reason": "attempt",
        })
        self.assertEqual(status, 409)
        self.assertIn("DECISION_NOT_ELIGIBLE", body)
        # Reload in the same server confirms persisted decisions.
        status, _, _, reloaded = client.get("/project?project_id=atlas")
        self.assertEqual(status, 200)
        self.assertIn("已批准", candidate_segment(reloaded, comments))
        self.assertIn("已拒绝", candidate_segment(reloaded, delivery))
        # Stop server, delete only derived state, rebuild via real sync, restart.
        proc.terminate()
        proc.wait(timeout=8)
        (self.state / "state.json").unlink()
        self.sync(self.input_path, self.state, self.learning)
        proc2, url2 = self.start_ui()
        client2 = UiClient(url2)
        status, _, _, body = client2.get("/project?project_id=atlas")
        self.assertEqual(status, 200)
        self.assertNotEqual(extract_csrf(body), token)
        self.assertIn("已批准", candidate_segment(body, comments))
        self.assertIn("已拒绝", candidate_segment(body, delivery))
        token2 = extract_csrf(body)
        # Profile is still default-off before explicit opt-in.
        status, _, _, profile_page = client2.get("/profile")
        self.assertEqual(status, 200)
        self.assertIn("当前状态：关闭（默认）", profile_page)
        self.assertNotIn("代码注释使用中文。", profile_page)
        self.assert_visible_boundary(profile_page, "profile disabled")
        self.assert_action_forms_boundary(profile_page, "profile disabled", ("/profile/control",))
        self.assertIn('value="enable"', profile_page)
        # Explicit enable.
        status, _, _, profile_enabled = client2.post_form("/profile/control", {
            "csrf": token2, "action": "enable", "actor": "alice", "reason": "explicit opt-in",
        })
        self.assertEqual(status, 200)
        self.assertIn("当前状态：已显式启用", profile_enabled)
        self.assert_visible_boundary(profile_enabled, "profile enabled")
        # Approve a second benign preference through the UI to test isolation of profile aggregation.
        status, _, _, after_approve = client2.post_form("/review", {
            "csrf": token2, "candidate_key": display, "action": "approve",
            "reviewer": "alice", "reason": "synthetic display preference",
        })
        self.assertEqual(status, 200)
        self.assertNotIn('<script>alert("claim")</script>', after_approve)
        self.assert_visible_boundary(after_approve, "approve with enabled profile")
        status, _, _, profile_page = client2.get("/profile")
        self.assertEqual(status, 200)
        self.assert_visible_boundary(profile_page, "profile with preferences")
        self.assert_action_forms_boundary(
            profile_page, "profile with preferences", ("/profile/control", "/profile/correct", "/profile/withdraw"),
        )
        self.assertIn("代码注释使用中文。", profile_page)
        self.assertIn("synthetic://atlas/release#m10", profile_page)
        self.assertIn("&lt;script&gt;alert(&quot;claim&quot;)&lt;/script&gt;", profile_page)
        self.assertNotIn('<script>alert("claim")</script>', profile_page)
        self.assertIn('action="/profile/correct"', profile_page)
        self.assertIn('action="/profile/withdraw"', profile_page)
        self.assertIn("停用整个画像（可再次启用）", profile_page)
        self.assertIn("停用整个画像", profile_page)
        self.assertNotIn("撤回并关闭整个画像", profile_page)
        self.assertNotIn("撤回并关闭画像", profile_page)
        self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", profile_page)
        self.assertIn("单项撤回会持久移除该偏好，重新启用画像不会恢复该项", profile_page)
        # Unapproved, feedback, conflict, expired, superseded, rule-conflicting and beacon items stay out.
        for excluded in (
            "发布前先运行离线测试。", "交付报告必须注明限制和待办。", "版本号由手工修改。",
            "临时使用旧缓存。", "提交信息使用英文和中文。", "日志保留三十天。",
        ):
            self.assertNotIn(excluded, profile_page)
        # Correct through the UI; malicious-looking correction is escaped.
        new_claim = "代码注释使用 <em>简体</em> 中文。"
        status, _, _, corrected = client2.post_form("/profile/correct", {
            "csrf": token2, "candidate_key": comments, "claim": new_claim,
            "actor": "alice", "reason": "clarify wording",
        })
        self.assertEqual(status, 200)
        self.assertIn("已保存画像纠正", corrected)
        self.assert_visible_boundary(corrected, "after profile correction")
        self.assertIn("代码注释使用 &lt;em&gt;简体&lt;/em&gt; 中文。", corrected)
        self.assertNotIn("代码注释使用 <em>简体</em> 中文。", corrected)
        self.assertIn("原偏好：", corrected)
        self.assertIn("代码注释使用中文。", corrected)
        # Reload keeps corrected value.
        status, _, _, reloaded_profile = client2.get("/profile")
        self.assertIn("代码注释使用 &lt;em&gt;简体&lt;/em&gt; 中文。", reloaded_profile)
        self.assertIn("代码注释使用中文。", reloaded_profile)  # shown only as original provenance
        # Withdraw one item via UI.
        status, _, _, withdrawn = client2.post_form("/profile/withdraw", {
            "csrf": token2, "candidate_key": comments, "actor": "alice", "reason": "remove preference",
        })
        self.assertEqual(status, 200)
        self.assertIn("已从画像撤回该偏好；单项撤回持久生效，重新启用画像也不会恢复。", withdrawn)
        self.assertNotIn("代码注释使用 &lt;em&gt;简体&lt;/em&gt; 中文。", withdrawn)
        self.assertNotIn("代码注释使用中文。", withdrawn)
        self.assertIn("&lt;script&gt;", withdrawn)  # display preference remains
        self.assert_visible_boundary(withdrawn, "after item withdraw")
        status, _, _, reloaded_profile = client2.get("/profile")
        self.assertNotIn("代码注释使用 &lt;em&gt;简体&lt;/em&gt; 中文。", reloaded_profile)
        self.assert_visible_boundary(reloaded_profile, "reloaded profile")
        # Disable (switch off) the whole profile via UI: no preference text remains.
        status, _, _, disabled = client2.post_form("/profile/control", {
            "csrf": token2, "action": "disable", "actor": "alice", "reason": "pause consent",
        })
        self.assertEqual(status, 200)
        self.assertIn("已停用偏好画像；再次显式启用会恢复未单项撤回的已批准偏好，单项撤回的偏好不会恢复。", disabled)
        self.assertIn("当前状态：关闭（默认）", disabled)
        self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", disabled)
        self.assertNotIn("&lt;script&gt;", disabled)
        self.assertNotIn("代码注释使用", disabled)
        self.assert_visible_boundary(disabled, "after profile disable")
        status, _, _, disabled_reload = client2.get("/profile")
        self.assertIn("当前状态：关闭（默认）", disabled_reload)
        self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", disabled_reload)
        self.assertNotIn("&lt;script&gt;", disabled_reload)
        self.assertNotIn("代码注释使用", disabled_reload)
        self.assert_visible_boundary(disabled_reload, "profile disabled reload")
        controls = json.loads((self.state / "profile_controls.json").read_text(encoding="utf-8"))
        self.assertFalse(controls["enabled"])
        self.assertIn("withdraw", [h["action"] for h in controls["history"]])
        self.assertIn("correct", [h["action"] for h in controls["history"]])
        # Explicit re-enable restores non-withdrawn approved preferences but never
        # revives the individually withdrawn comments item.
        status, _, _, reenabled = client2.post_form("/profile/control", {
            "csrf": token2, "action": "enable", "actor": "alice", "reason": "opt in again",
        })
        self.assertEqual(status, 200)
        self.assertIn("已显式启用偏好画像。", reenabled)
        self.assertNotIn("代码注释使用", reenabled)
        self.assertIn("&lt;script&gt;", reenabled)
        self.assert_visible_boundary(reenabled, "profile re-enabled")
        self.assertFalse(self.sentinel.exists())


class TestUiRealBrowserOptional(UiTestBase):
    """Optional real-browser regression for the loopback UI.

    Playwright and an installed Edge/Chrome are optional; the test skips when
    either is unavailable and adds no dependency to the stdlib-only tool.
    """

    def test_real_browser_approve_enable_correct_withdraw_reload(self) -> None:
        try:
            from playwright.sync_api import sync_playwright
        except ImportError as exc:
            self.skipTest(f"optional Playwright unavailable: {exc}")
        with sync_playwright() as pw:
            browser = None
            launch_errors: list[str] = []
            for channel in ("msedge", "chrome", None):
                try:
                    if channel is None:
                        browser = pw.chromium.launch(headless=True)
                    else:
                        browser = pw.chromium.launch(channel=channel, headless=True)
                    break
                except Exception as exc:  # missing browser binary or host library
                    first_line = str(exc).splitlines()[0][:160] if str(exc) else ""
                    launch_errors.append(f"{channel or 'bundled'}: {type(exc).__name__}: {first_line}")
            if browser is None:
                self.skipTest("optional real browser unavailable: " + "; ".join(launch_errors))
            try:
                _, url = self.start_ui()
                page = browser.new_page(viewport={"width": 1280, "height": 840})
                page.set_default_timeout(6000)

                page.goto(url)
                body = page.locator("body").inner_text()
                self.assertIn("输入仅声明来源", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)
                self.assertTrue(page.locator('[data-provenance-boundary="unverified"]').first.is_visible())
                page.get_by_text("Beacon 运维", exact=True).first.click()
                body = page.locator("body").inner_text()
                self.assertIn("输入仅声明来源", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)
                self.assertTrue(page.locator('[data-provenance-boundary="unverified"]').first.is_visible())
                page.get_by_text("审核操作", exact=True).first.click()
                approve_form = page.locator('form[action="/review"]').filter(
                    has=page.get_by_role("button", name="批准", exact=True)
                )
                approve_text = approve_form.inner_text()
                self.assertIn("未独立核验", approve_text)
                self.assertIn("provenance_verified=false", approve_text)
                approve_form.locator('input[name="reviewer"]').fill("synthetic-reviewer")
                approve_form.locator('input[name="reason"]').fill("verified browser sample")
                approve_form.get_by_role("button", name="批准", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=review_approve(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertNotIn("ORIGIN_REJECTED", body)
                self.assertNotIn("CSRF_FAILED", body)
                self.assertIn("已保存审核决定：批准", body)
                self.assertIn("已批准", body)
                self.assertIn("local-ui:synthetic-reviewer", body)
                self.assertIn("输入仅声明来源", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                reloaded = page.locator("body").inner_text()
                self.assertIn("已批准", reloaded)
                self.assertIn("日志保留三十天。", reloaded)
                self.assertIn("未独立核验", reloaded)
                self.assertIn("provenance_verified=false", reloaded)

                # Approve a second preference in Atlas so profile disable/re-enable
                # can be distinguished from the persistent single-item withdrawal.
                page.get_by_role("link", name="项目总览").first.click()
                page.wait_for_url(re.compile(r"/$"))
                page.get_by_text("Atlas 发布工程", exact=True).first.click()
                page.wait_for_url(re.compile(r"/project\?project_id=atlas(?:&|$)"))
                comments_card = page.locator("article.candidate").filter(has_text="代码注释使用中文。")
                comments_card.get_by_text("审核操作", exact=True).click()
                comments_approve = comments_card.locator('form[action="/review"]').filter(
                    has=page.get_by_role("button", name="批准", exact=True)
                )
                comments_approve.locator('input[name="reviewer"]').fill("synthetic-reviewer")
                comments_approve.locator('input[name="reason"]').fill("second synthetic preference")
                comments_approve.get_by_role("button", name="批准", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=review_approve(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已保存审核决定：批准", body)
                self.assertIn("代码注释使用中文。", body)

                page.get_by_role("link", name="偏好画像").first.click()
                page.wait_for_url(re.compile(r"/profile(?:\?|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("当前状态：关闭（默认）", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertIn("输入仅声明来源", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)
                enable_form = page.locator('form[action="/profile/control"]').filter(
                    has=page.get_by_role("button", name="显式启用画像", exact=True)
                )
                enable_text = enable_form.inner_text()
                self.assertIn("未独立核验", enable_text)
                self.assertIn("provenance_verified=false", enable_text)
                enable_form.locator('input[name="actor"]').fill("synthetic-reviewer")
                enable_form.locator('input[name="reason"]').fill("explicit synthetic opt-in")
                enable_form.get_by_role("button", name="显式启用画像", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=profile_enable(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已显式启用偏好画像", body)
                self.assertIn("当前状态：已显式启用", body)
                self.assertIn("日志保留三十天。", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                body = page.locator("body").inner_text()
                self.assertIn("当前状态：已显式启用", body)
                self.assertIn("日志保留三十天。", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)
                disable_text = page.locator('form[action="/profile/control"]').filter(
                    has=page.get_by_role("button", name="停用整个画像", exact=True)
                ).inner_text()
                self.assertIn("停用整个画像（可再次启用）", disable_text)
                self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", disable_text)
                self.assertIn("只有对单个条目执行", disable_text)
                self.assertIn("才会持久移除，重新启用也不会恢复", disable_text)
                self.assertIn("provenance_verified=false", disable_text)

                log_item = page.locator("article.profile-item").filter(has_text="主题：log_retention")
                log_item.get_by_text("来源与纠正/撤回", exact=True).click()
                self.assertIn("synthetic://beacon/ops#b1", log_item.inner_text())
                correct_form = log_item.locator('form[action="/profile/correct"]')
                correct_text = correct_form.inner_text()
                self.assertIn("未独立核验", correct_text)
                self.assertIn("provenance_verified=false", correct_text)
                correct_form.locator('input[name="claim"]').fill("日志保留十四天。")
                correct_form.locator('input[name="actor"]').fill("synthetic-reviewer")
                correct_form.locator('input[name="reason"]').fill("corrected in browser")
                correct_form.get_by_role("button", name="保存纠正", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=profile_corrected(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已保存画像纠正", body)
                self.assertIn("日志保留十四天。", body)
                self.assertIn("原偏好：日志保留三十天。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                body = page.locator("body").inner_text()
                self.assertIn("日志保留十四天。", body)
                self.assertIn("原偏好：日志保留三十天。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                log_item.get_by_text("来源与纠正/撤回", exact=True).click()
                withdraw_form = log_item.locator('form[action="/profile/withdraw"]')
                withdraw_text = withdraw_form.inner_text()
                self.assertIn("撤回该偏好（持久生效）", withdraw_text)
                self.assertIn("单项撤回会持久移除该偏好，重新启用画像不会恢复该项。", withdraw_text)
                self.assertIn("未独立核验", withdraw_text)
                self.assertIn("provenance_verified=false", withdraw_text)
                withdraw_form.locator('input[name="actor"]').fill("synthetic-reviewer")
                withdraw_form.locator('input[name="reason"]').fill("withdrawn in browser")
                withdraw_form.get_by_role("button", name="从画像撤回该项", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=profile_item_withdrawn(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已从画像撤回该偏好；单项撤回持久生效，重新启用画像也不会恢复。", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                body = page.locator("body").inner_text()
                self.assertIn("当前状态：已显式启用", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                disable_form = page.locator('form[action="/profile/control"]').filter(
                    has=page.get_by_role("button", name="停用整个画像", exact=True)
                )
                disable_form.locator('input[name="actor"]').fill("synthetic-reviewer")
                disable_form.locator('input[name="reason"]').fill("pause synthetic profile")
                disable_form.get_by_role("button", name="停用整个画像", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=profile_disable(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已停用偏好画像；再次显式启用会恢复未单项撤回的已批准偏好，单项撤回的偏好不会恢复。", body)
                self.assertIn("当前状态：关闭（默认）", body)
                self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertNotIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                body = page.locator("body").inner_text()
                self.assertIn("当前状态：关闭（默认）", body)
                self.assertIn("再次显式启用会恢复未被单项撤回的已批准偏好", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertNotIn("代码注释使用中文。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                # Re-enable through the real browser: non-withdrawn approved
                # preference returns, individually withdrawn item stays gone.
                enable_again = page.locator('form[action="/profile/control"]').filter(
                    has=page.get_by_role("button", name="显式启用画像", exact=True)
                )
                enable_again.locator('input[name="actor"]').fill("synthetic-reviewer")
                enable_again.locator('input[name="reason"]').fill("explicit synthetic re-enable")
                enable_again.get_by_role("button", name="显式启用画像", exact=True).click()
                page.wait_for_url(re.compile(r"[?&]notice=profile_enable(?:&|$)"))
                body = page.locator("body").inner_text()
                self.assertIn("已显式启用偏好画像", body)
                self.assertIn("当前状态：已显式启用", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)

                page.reload(wait_until="load")
                body = page.locator("body").inner_text()
                self.assertIn("当前状态：已显式启用", body)
                self.assertIn("代码注释使用中文。", body)
                self.assertNotIn("日志保留十四天。", body)
                self.assertNotIn("日志保留三十天。", body)
                self.assertIn("未独立核验", body)
                self.assertIn("provenance_verified=false", body)
                self.assertFalse(self.sentinel.exists())
            finally:
                browser.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
