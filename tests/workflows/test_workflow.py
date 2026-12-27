"""Local catalogue and real AM checks. No production roots or host history."""
import hashlib
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import unittest.mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/workflows"))
import workflow as wf


def dump(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")


class Catalogue(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name).resolve()
        self.catalog = base / "目录.json"
        self.root, self.other = base / "甲", base / "乙"
        self.tool = Path("scripts/test.py")
        for project in (self.root, self.other):
            (project / "scripts").mkdir(parents=True)
            (project / self.tool).write_bytes(b"raise RuntimeError('never execute')")
        pin = wf.digest((self.root / self.tool).read_bytes())
        self.entry = {"title": "整合", "guide": "only-on-request", "source": "fixture",
                      "requires": {self.tool.as_posix(): pin}}
        self.data = {"projects": {str(self.root): ["test"]}, "methods": {"test": self.entry}}
        dump(self.catalog, self.data)

    def read(self, ref=None):
        return wf.query(self.catalog, self.root, ref)

    def test_only_title_and_ref_until_open(self):
        original = self.catalog.read_bytes()
        item, = self.read()["methods"]
        self.assertEqual(set(item), {"title", "ref"})
        reply = self.read(item["ref"])
        self.assertEqual(reply["guide"], "only-on-request")
        self.assertTrue(reply["advisory_only"])
        self.assertEqual(original, self.catalog.read_bytes())

    def test_no_implicit_project_and_no_cross_project_ref(self):
        ref = self.read()["methods"][0]["ref"]
        for path in (self.other, self.root / "scripts"):
            self.assertEqual(wf.query(self.catalog, path)["methods"], [])
        self.data["projects"][str(self.other)] = ["test"]
        dump(self.catalog, self.data)
        self.assertEqual(len(wf.query(self.catalog, self.other)["methods"]), 1)
        with self.assertRaises(ValueError):
            wf.query(self.catalog, self.other, ref)

    @unittest.skipUnless(os.name == "nt", "Windows path spelling")
    def test_project_ref_survives_case_change_only_within_bound_directory(self):
        project = self.root.rename(self.root.with_name("Project"))
        alias = project.with_name("pROJECT")
        if not alias.exists():
            self.skipTest("case-sensitive directory")
        self.data["projects"] = {str(project): ["test"], str(self.other): ["test"]}
        dump(self.catalog, self.data)
        ref = wf.query(self.catalog, project)["methods"][0]["ref"]
        self.assertEqual(wf.query(self.catalog, alias)["methods"][0]["ref"], ref)
        self.assertEqual(wf.query(self.catalog, alias, ref)["guide"], self.entry["guide"])
        with self.assertRaises(ValueError):
            wf.query(self.catalog, self.other, ref)

    def test_update_revoke_and_rollback(self):
        old = self.catalog.read_bytes()
        first = self.read()["methods"][0]["ref"]
        self.entry["guide"] = "revision2"
        dump(self.catalog, self.data)
        second = self.read()["methods"][0]["ref"]
        with self.assertRaises(ValueError):
            self.read(first)
        self.assertEqual(self.read(second)["guide"], "revision2")
        self.data["projects"].clear()
        dump(self.catalog, self.data)
        with self.assertRaises(ValueError):
            self.read(second)
        self.catalog.write_bytes(old)
        self.assertEqual(self.read(first)["guide"], "only-on-request")

    def test_one_edit_updates_two_bound_projects_without_writing_either(self):
        projects = [self.root, self.other]
        self.data["projects"][str(self.other)] = ["test"]
        dump(self.catalog, self.data)
        files = {p: (p / self.tool).read_bytes() for p in projects}
        refs = [wf.query(self.catalog, p)["methods"][0]["ref"] for p in projects]
        self.entry["guide"] = "one shared revision"
        dump(self.catalog, self.data)
        for p, previous in zip(projects, refs):
            with self.assertRaises(ValueError):
                wf.query(self.catalog, p, previous)
            current = wf.query(self.catalog, p)["methods"][0]["ref"]
            self.assertEqual(wf.query(self.catalog, p, current)["guide"], self.entry["guide"])
            self.assertEqual((p / self.tool).read_bytes(), files[p])
            self.assertEqual(list((p / "scripts").iterdir()), [p / self.tool])

    def test_unrecognized_controls_or_ambiguous_source_disable_entry(self):
        ref = self.read()["methods"][0]["ref"]
        for key, value in [("enabled", False), ("candidate", {})]:
            self.entry[key] = value
            dump(self.catalog, self.data)
            self.assertEqual(self.read()["methods"], [])
            with self.assertRaises(ValueError):
                self.read(ref)
            del self.entry[key]

    def test_two_reviewed_tool_versions_still_require_rediscovery_on_upgrade(self):
        name = self.tool.as_posix()
        updated = b"version two"
        self.entry["requires"][name] = [self.entry["requires"][name], wf.digest(updated)]
        dump(self.catalog, self.data)
        old = self.read()["methods"][0]["ref"]
        (self.root / self.tool).write_bytes(updated)
        fresh = self.read()["methods"][0]["ref"]
        self.assertNotEqual(old, fresh)
        self.assertEqual(self.read(fresh)["guide"], self.entry["guide"])
        with self.assertRaises(ValueError):
            self.read(old)
        (self.root / self.tool).write_bytes(b"untested")
        self.assertEqual(self.read()["methods"], [])

    def test_tool_drift_and_unknown_tool(self):
        old = self.read()["methods"][0]["ref"]
        for data in (b"unknown", None):
            path = self.root / self.tool
            if data is None:
                path.unlink()
            else:
                path.write_bytes(data)
            self.assertEqual(self.read()["methods"], [])
            with self.assertRaises(ValueError):
                self.read(old)

    def test_binding_cannot_read_outside_script_directory(self):
        for name in ("../test.py", "scripts/../test.py", "scripts/sub/file.py", "C:/test.py"):
            self.entry["requires"] = {name: "0" * 64}
            dump(self.catalog, self.data)
            self.assertEqual(self.read()["methods"], [])
        with self.assertRaises(ValueError):
            wf.query(self.root / self.tool, self.root)

    def test_fail_closed_without_leaking_private_fields(self):
        self.catalog.write_text('{"secret":"sensitive","a":2,"a":3}', encoding="utf-8")
        result = subprocess.run([sys.executable, "-B", "-I", wf.__file__, "--catalog",
                                 self.catalog, "--project", self.root, "list"], capture_output=True)
        self.assertEqual(result.returncode, 2)
        self.assertFalse(result.stdout)
        self.assertEqual(json.loads(result.stderr), {"error": "unavailable"})

    def test_linked_learning_revision_and_veto(self):
        if "AM_WORKFLOW_TEST_EXE" not in os.environ:
            self.skipTest("requires a verified read-only AM_WORKFLOW_TEST_EXE")
        binary = Path(os.environ["AM_WORKFLOW_TEST_EXE"])
        pin = wf.digest(binary.read_bytes())
        self.assertNotEqual(pin, wf.WRITABLE_EXPORT)
        build = unittest.mock.patch.object(wf, "AM", binary)
        build.start()
        self.addCleanup(build.stop)
        learning = self.catalog.parent / "learning"

        def am(action, *args):
            cmd = [wf.AM, "learning", action, "--root", learning, *args]
            run = subprocess.run(cmd, cwd=self.catalog.parent, capture_output=True)
            self.assertEqual(run.returncode, 0, run.stderr.decode(errors="replace"))
            return json.loads(run.stdout)

        now = "2026-12-01T01:00:00Z"
        guide = "use a verified source"
        cid = "cand_" + hashlib.sha256(json.dumps([guide, "workflow", "guide"],
                                                     separators=(",", ":")).encode()).hexdigest()[:32]
        evidence = dict(ref="synthetic://trial", span_sha256="a"*64, archive_generation="synthetic",
                        observed_at=now, actor="test", session_kind="interactive",
                        origin_class="agent_derived", evidence_kind="test_result", recall_taint=False)
        record = dict(schema_version=1, candidate_id=cid, revision=1, status="candidate",
                      claim=guide, target_kind="workflow", proposed_target="guide",
                      applicability=["isolated trial"], counterexamples=[], unknowns=[],
                      evidence=[evidence], contradicting_evidence=[], ingestions=[],
                      dedup=dict(query="", matches=[], disposition="pending", checked_at=None),
                      promotion=dict(approval=None, apply=None, verification=None),
                      reuse=[], validation=[], extractor="test", source_checkpoint="fixture",
                      created_at=now, updated_at=now)
        am("init")
        am("ingest", "--candidate", json.dumps(record))
        key = ["--candidate-id", cid]
        am("dedup", *key, "--report", '{"query":"test","results":[]}',
           "--disposition", "new", "--reason", "isolated")
        self.entry.pop("guide")
        self.entry.pop("source")
        link = {"id": cid, "root": str(learning)}
        self.entry["candidate"] = link
        dump(self.catalog, self.data)

        def query(ref=None):
            return wf.query(self.catalog, self.root, ref)
        for task in ["first", "second"]:
            self.assertEqual(query()["methods"], [])
            am("reuse", *key, "--task", task, "--actor", "local:test", "--outcome", "pass")
        before = am("show", *key)
        self.assertTrue(am("export", *key)["target_report"]["ok"])
        self.assertEqual(self.read()["methods"], [])  # eligible, still unpublished
        approval = {"ref": "synthetic-review-1", "qualification_seq": 0,
                    "revision": 1, "sha256": wf.digest(guide.encode()), "export_sha256": pin}
        link["approval"] = approval
        dump(self.catalog, self.data)
        ref = query()["methods"][0]["ref"]
        self.assertEqual(query(ref)["guide"], guide)
        self.assertEqual(before, am("show", *key))
        with unittest.mock.patch.object(wf, "AM", learning.parent / "missing.exe"):
            self.assertEqual(query()["methods"], [])
            with self.assertRaises(ValueError):
                query(ref)
        for field, wrong in (("revision", 2), ("sha256", "0"*64), ("ref", "")):
            original = approval[field]
            approval[field] = wrong
            dump(self.catalog, self.data)
            self.assertEqual(query()["methods"], [])
            approval[field] = original
        dump(self.catalog, self.data)
        old = learning.parent / "old"
        shutil.copytree(learning, old)
        am("qualify", *key, "--state", "deferred", "--actor", "local:test",
           "--owner", "local:review", "--trigger", "review")
        self.assertEqual(query()["methods"], [])
        am("qualify", *key, "--state", "rejected", "--actor", "local:test",
           "--basis", "new issue", "--counterexample", "bad input")
        self.assertEqual(query()["methods"], [])
        with self.assertRaises(ValueError):
            query(ref)
        alt = subprocess.run([sys.executable, "-B", "-I", wf.__file__, "--catalog", self.catalog,
                              "--project", self.root, "--learning", old, "read", ref], capture_output=True)
        self.assertEqual(alt.returncode, 2)
        self.assertFalse(alt.stdout)
        link["root"] = str(old)
        dump(self.catalog, self.data)
        with self.assertRaises(ValueError):
            query(ref)
        link["root"] = str(learning)
        dump(self.catalog, self.data)
        am("qualify", *key, "--state", "cleared", "--actor", "local:test", "--basis", "rechecked")
        self.assertEqual(query()["methods"], [])
        approval["qualification_seq"] = am("export", *key)["qualification"]["latest"]["seq"]
        approval["ref"] = "synthetic-review-2"
        dump(self.catalog, self.data)
        self.assertEqual(len(query()["methods"]), 1)
        with self.assertRaises(ValueError):
            query(ref)
        am("validate", *key, "--reviewer", "other:test", "--verdict", "fail",
           "--report-ref", "synthetic://review")
        self.assertEqual(query()["methods"], [])


if __name__ == "__main__":
    unittest.main()
