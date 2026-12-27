"""Synthetic manual review fixture. Only disposable roots and a verified AM build."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
AM = Path(os.environ.get("AM_WORKFLOW_TEST_EXE", ""))
STAMP = "2026-12-01T01:00:00Z"


@unittest.skipUnless(AM.is_file(), "requires a verified read-only AM_WORKFLOW_TEST_EXE")
class LearningDelivery(unittest.TestCase):
    def test_manual_review_across_projects(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name).resolve()
        learning, archive = base / "learning", base / "archive"
        folder = base / ".agent-memory/workflows"
        catalog, reader = folder / "catalog.json", folder / "workflow.py"
        projects = [base / "first", base / "second"]
        python = [sys.executable, "-B", "-I", "-X", "utf8"]
        domain = ["--domain", "fixture"]
        gate = ["--archive", archive, *domain]
        exe = folder.parent / "bin/agent-memory.exe"

        def call(*args, cwd=base, denied=False):
            result = subprocess.run(args, cwd=cwd, capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 2 if denied else 0, result.stderr)
            if denied:
                self.assertFalse(result.stdout)
                self.assertEqual(json.loads(result.stderr), {"error": "unavailable"})
            else:
                return json.loads(result.stdout)

        def learn(action, *args):
            return call(exe, "learning", action, "--root", learning, *args)

        def snapshot():
            return {p: p.read_bytes() for root in projects for p in root.rglob("*") if p.is_file()}

        exe.parent.mkdir(parents=True)
        shutil.copyfile(AM, exe)
        pin = sha256(exe.read_bytes()).hexdigest()
        self.assertNotEqual(pin, "66e01e8e0be08eca8e27e3f4ae372c23ef1481db4e27b90826b6d32a0440cdb7")
        setup = [*python, ROOT / "scripts/workflows/setup.py", "--home", base, "--apply"]
        call(*setup)
        call(exe, "init", "--root", archive)
        learn("init")
        trials, evidence = {}, []
        tool = b"from pathlib import Path\nprint(Path('notice').read_text().splitlines()[-1])\n"
        for project, place in zip(projects, ["west", "east"]):
            task = call(exe, "learning", "task", "create", "--root", learning,
                        "--claim", f"Check {project.name} venue", "--actor", "local:test")
            blocked = learn("export", "--candidate-id", task["candidate_id"])
            self.assertIn("TASK_NOT_ROUTEABLE", blocked["blocking"])
            (project / "scripts").mkdir(parents=True)
            (project / "scripts/check.py").write_bytes(tool)
            (project / "notice").write_bytes(f"tentative north\nconfirmed {place}\n".encode())
            # Only independent synthetic tool results enter the archive.
            value = subprocess.check_output([*python, "scripts/check.py"], cwd=project, timeout=10).strip()
            self.assertEqual(value, f"confirmed {place}".encode())
            trials[project] = task["candidate_id"], value
            result = dict(type="tool_result", tool_use_id=project.name, content=value.decode())
            row = dict(type="user", message=dict(role="user", content=[result]), timestamp=STAMP)
            source = base / (project.name + ".jsonl")
            raw = json.dumps(row).encode()
            source.write_bytes(raw + b"\n")
            saved = call(exe, "capture", "--root", archive, "--source", source, "--provider", "claude", *domain)
            digest = sha256(raw).hexdigest()
            self.assertEqual(call(exe, "read", "--root", archive, "--sha256", digest, *domain), row)
            manifests = (json.loads(f.read_bytes()) for f in (archive / "archive/manifests").glob("*.json"))
            manifest, = [doc for doc in manifests if doc["capture_id"] == saved["captureId"]]
            obj, = manifest["objects"]
            evidence.append(dict(ref="archive-record:" + digest, span_sha256=digest,
                                 archive_generation=str(obj["generation"]), observed_at=STAMP, actor="fixture:tool",
                                 session_kind="interactive", origin_class="runtime",
                                 evidence_kind="test_result", recall_taint=False))

        before = snapshot()
        guide = "Read the confirmed venue on the final line when the first line is tentative."
        draft = dict(schema_version=1, candidate_id="", revision=1, status="candidate", claim=guide,
                     target_kind="workflow", proposed_target="venue", applicability=["two-line notices"],
                     counterexamples=[], unknowns=[], evidence=evidence, contradicting_evidence=[],
                     dedup=dict(query="", matches=[], disposition="pending", checked_at=None),
                     promotion=dict(approval=None, apply=None, verification=None), ingestions=[],
                     reuse=[], validation=[], extractor="fixture", source_checkpoint="venues",
                     created_at=STAMP, updated_at=STAMP)
        cid = learn("ingest", "--candidate", json.dumps(draft), *gate)["candidate_id"]
        key = ["--candidate-id", cid]
        learn("dedup", *key, "--report", '{"query":"venue","results":[]}', "--disposition", "new",
              "--reason", "isolated")
        method = dict(title="Venue", requires={"scripts/check.py": sha256(tool).hexdigest()},
                      candidate={"root": str(learning), "id": cid})
        catalog.write_text(json.dumps(dict(projects={}, methods={"venue": method})), encoding="utf8")
        for project, (task, expected) in trials.items():
            call(*setup, "--project", project, "--method", "venue")
            output = subprocess.check_output([*python, "scripts/check.py"], cwd=project, timeout=10)
            self.assertEqual(output.strip(), expected)
            learn("reuse", *key, "--task", task, "--actor", "local:test", "--outcome", "pass")
        report = learn("export", *key, *gate)["target_report"]
        self.assertEqual(report["source_gate"]["report"]["counts"], {"passed": 2, "failed": 0})
        self.assertEqual(report["verdict"], "ready_for_approval")
        show = [*python, reader, "show", "venue"]
        for project in projects:
            call(*show, cwd=project, denied=True)
        # Simulate a maintainer's separate decision only inside the disposable catalogue.
        data = json.loads(catalog.read_bytes())
        data["methods"]["venue"]["candidate"]["approval"] = dict(
            ref="fixture-review", revision=1, sha256=sha256(guide.encode()).hexdigest(),
            qualification_seq=0, export_sha256=pin)
        catalog.write_text(json.dumps(data), encoding="utf8")
        db = learning / "learning.db"
        with sqlite3.connect(db) as conn:
            conn.execute("DROP INDEX candidates_status_updated_idx")
        conn.close()
        original_db = db.read_bytes()
        for project in projects:
            item = call(*show, cwd=project)
            self.assertEqual(item["guide"], guide)
            self.assertTrue(item["advisory_only"])
        self.assertEqual(db.read_bytes(), original_db)
        learn("qualify", *key, "--state", "rejected", "--actor", "local:review",
              "--basis", "new example", "--counterexample", "final line is a signature")
        for project in projects:
            call(*show, cwd=project, denied=True)
        self.assertEqual(before, snapshot())
