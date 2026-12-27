"""Exercise real isolated entry points against disposable homes and projects."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPTS = Path(__file__).resolve().parents[2] / "scripts/workflows"


class Delivery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name).resolve()
        self.home = self.base / "用户 home"
        self.home.mkdir()
        self.folder = self.home / ".agent-memory/workflows"
        self.reader, self.catalog = self.folder / "workflow.py", self.folder / "catalog.json"
        self.project = self.base / "项目 one"
        self.tool = self.project / "scripts/test.py"
        self.tool.parent.mkdir(parents=True)
        self.raw = b"raise RuntimeError('never execute')\n"
        self.tool.write_bytes(self.raw)
        self.bind = ["--project", self.project, "--method", "custom"]

    def invoke(self, program, *args, fail=False, cwd=None):
        proc = subprocess.run([sys.executable, "-B", "-I", "-X", "utf8", program, *args],
                              cwd=cwd or self.project, capture_output=True, timeout=10)
        self.assertEqual(proc.returncode, 2 if fail else 0, proc.stderr)
        if fail:
            self.assertFalse(proc.stdout)
            self.assertEqual(set(json.loads(proc.stderr)), {"error"})
            self.assertNotIn(b"secret", proc.stderr)
            self.assertNotIn(str(self.base).encode(), proc.stderr)
            return
        self.assertFalse(proc.stderr)
        return json.loads(proc.stdout)

    def install(self, *args, **kwargs):
        return self.invoke(SCRIPTS / "setup.py", "--home", self.home, *args, **kwargs)

    def write(self, data):
        self.catalog.write_text(json.dumps(data), encoding="utf-8")

    def populate(self):
        self.install("--apply")
        data = json.loads(self.catalog.read_bytes())
        self.assertEqual(data["projects"], {})
        data["methods"]["custom"] = {
            "title": "合成", "guide": "secret", "source": "test",
            "requires": {"scripts/test.py": hashlib.sha256(self.raw).hexdigest()},
        }
        self.write(data)
        return data

    def test_binding_and_removal_back_up_only_the_replaced_catalogue(self):
        self.populate()
        for options in (self.bind, [*self.bind, "--remove"]):
            prior = self.catalog.read_bytes()
            previous = set(self.folder.glob("backup-*"))
            self.assertEqual(self.install(*options)["changes"], ["catalog.json"])
            self.assertEqual(previous, set(self.folder.glob("backup-*")))
            result = self.install(*options, "--apply")
            target = self.folder / result["backup"]
            self.assertEqual({p.name: p.read_bytes() for p in target.iterdir()},
                             {"catalog.json": prior})
            self.assertNotEqual(prior, self.catalog.read_bytes())
            self.assertEqual(self.install(*options, "--apply")["changes"], [])
            self.assertEqual(previous | {target}, set(self.folder.glob("backup-*")))

    def test_preview_isolation_repeated_install_and_selective_removal(self):
        for name in ("workflow.py", "argparse.py", "json.py", "setup.py"):
            (self.project / name).write_bytes(self.raw)
        (self.project / "catalog.json").write_bytes(b"{}")
        self.assertEqual(self.install()["changes"], ["workflow.py", "catalog.json", "receipt.json"])
        self.assertEqual(list(self.home.iterdir()), [])
        data = self.populate()
        self.invoke(self.reader, "show", "custom", fail=True)
        data["projects"][str(self.project)] = ["unrelated"]
        self.write(data)
        before = self.catalog.read_bytes()
        self.assertEqual(self.install(*self.bind)["changes"], ["catalog.json"])
        self.assertEqual(before, self.catalog.read_bytes())
        self.install(*self.bind, "--apply")
        saved = self.catalog.read_bytes()
        self.assertEqual(self.install(*self.bind, "--apply")["changes"], [])
        self.assertEqual(saved, self.catalog.read_bytes())
        result = self.invoke(self.reader, "show", "custom")
        self.assertTrue(result["advisory_only"])
        self.assertEqual(result["guide"], "secret")
        self.assertEqual(self.invoke(self.reader, "read", result["ref"]), result)
        self.invoke(self.reader, "show", result["ref"], fail=True)
        self.invoke(self.reader, "--project", self.tool.parent, "show", "custom", fail=True)
        self.tool.unlink()
        self.invoke(self.reader, "show", "custom", fail=True)
        self.install(*self.bind, "--remove", "--apply")
        self.assertEqual(json.loads(self.catalog.read_bytes()), data)
        self.tool.write_bytes(self.raw)
        self.invoke(self.reader, "show", "custom", fail=True)

    def test_shared_update_and_line_endings(self):
        self.populate()
        second = self.base / "second"
        (second / "scripts").mkdir(parents=True)
        (second / "scripts/test.py").write_bytes(self.raw.replace(b"\n", b"\r\n"))
        for root in (self.project, second):
            self.install("--project", root, "--method", "custom", "--apply")
        old = self.invoke(self.reader, "show", "custom")["ref"]
        self.tool.write_bytes(self.raw.replace(b"\n", b"\r\n"))
        self.invoke(self.reader, "read", old, fail=True)
        self.assertNotEqual(self.invoke(self.reader, "show", "custom")["ref"], old)
        data = json.loads(self.catalog.read_bytes())
        data["methods"]["custom"]["guide"] = "revision 2"
        self.write(data)
        for root in (self.project, second):
            method = self.invoke(self.reader, "--project", root, "show", "custom")
            self.assertEqual(method["guide"], "revision 2")
        self.tool.write_bytes(self.raw + b"# change")
        self.invoke(self.reader, "show", "custom", fail=True)
        self.install(*self.bind, "--apply", fail=True)
        self.catalog.unlink()
        self.invoke(self.reader, "--project", second, "show", "custom", fail=True)

    def test_remove_offline_key_without_following_replacement_or_losing_new_binding(self):
        self.populate()
        self.install(*self.bind, "--apply")
        moved = self.project.rename(self.base / "moved")
        new = ["--project", moved, "--method", "custom"]
        self.install(*new, "--apply", cwd=moved)
        self.install(*self.bind, "--apply", fail=True, cwd=moved)
        data = json.loads(self.catalog.read_bytes())
        del data["methods"]["custom"]  # globally withdrawn, even if project bindings remain
        self.write(data)
        self.assertEqual(self.install(*self.bind, "--remove", cwd=moved)["changes"], ["catalog.json"])
        self.assertEqual(json.loads(self.catalog.read_bytes()), data)
        self.install(*self.bind, "--remove", "--apply", cwd=moved)
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"], {str(moved): ["custom"]})
        self.assertEqual(self.install(*self.bind, "--remove", "--apply", cwd=moved)["changes"], [])
        self.invoke(self.reader, "show", "custom", cwd=moved, fail=True)

    def test_revoke_readable_method_despite_unrelated_invalid_entries(self):
        data = self.populate()
        data["projects"][str(self.project)] = ["custom", "broken"]
        data["methods"]["broken"] = {**data["methods"]["custom"], "title": ""}
        for invalid in (["broken"], {"bad": "binding"}):
            with self.subTest(invalid=invalid):
                data["projects"][str(self.base / "offline")] = invalid
                self.write(data)
                self.assertEqual(self.invoke(self.reader, "show", "custom")["guide"], "secret")
                self.install(*self.bind, "--apply", fail=True)
                original = self.catalog.read_bytes()
                self.assertEqual(self.install(*self.bind, "--remove")["changes"], ["catalog.json"])
                self.assertEqual(self.catalog.read_bytes(), original)
                self.install(*self.bind, "--remove", "--apply")
                expected = json.loads(original)
                expected["projects"][str(self.project)] = ["broken"]
                self.assertEqual(json.loads(self.catalog.read_bytes()), expected)
                self.invoke(self.reader, "show", "custom", fail=True)
                self.assertEqual(self.install(*self.bind, "--remove", "--apply")["changes"], [])

    def test_revoke_rejects_ambiguous_or_malformed_target(self):
        data = self.populate()
        root = str(self.project)
        for projects in ({root: ["custom"], root + "/": ["custom"]},
                         {root: ["custom", "custom"]}, {root: "custom"}):
            data["projects"] = projects
            self.write(data)
            original = self.catalog.read_bytes()
            self.install(*self.bind, "--remove", "--apply", fail=True)
            self.assertEqual(self.catalog.read_bytes(), original)

    @unittest.skipUnless(os.name == "nt", "Windows DACL")
    def test_binding_preserves_protected_catalogue_permissions(self):
        def dacl():
            saved = self.base / "acl"
            subprocess.run(["icacls", self.catalog, "/save", saved], check=True, capture_output=True)
            return saved.read_bytes()

        self.populate()
        subprocess.run(["icacls", self.catalog, "/inheritance:d", "/deny", "*S-1-1-0:(X)"],
                       check=True, capture_output=True)
        before = dacl()
        self.install(*self.bind, "--apply")
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"], {str(self.project): ["custom"]})
        self.assertEqual(dacl(), before)
        self.install(*self.bind, "--remove", "--apply")
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"], {})
        self.assertEqual(dacl(), before)

    @unittest.skipUnless(os.name == "nt", "Windows ACL merge error")
    def test_failed_replace_leaves_catalogue_untouched(self):
        self.populate()
        before = self.catalog.read_bytes()
        with patch("sys.path", sys.path.copy()), patch.dict(sys.modules):
            publish = runpy.run_path(str(SCRIPTS / "setup.py"))["publish"]
            with patch("ctypes.windll.kernel32.ReplaceFileW", return_value=0) as replace, \
                    self.assertRaises(OSError):
                publish(self.catalog, before, b"changed")
        self.assertEqual(replace.call_args.args[3], 0)
        self.assertEqual(self.catalog.read_bytes(), before)
        self.assertFalse((self.folder / "catalog.json.new").exists())

    @unittest.skipUnless(os.name == "nt", "Windows path syntax")
    def test_ambiguous_names_are_rejected_before_any_probe(self):
        local = runpy.run_path(str(SCRIPTS / "workflow.py"))["local"]
        with patch.object(Path, "resolve") as resolve, patch.object(Path, "lstat") as probe, \
                patch("ctypes.windll.kernel32.GetDriveTypeW") as drive:
            for name in (r"\\secret\share\project", r"\\?\C:\secret", r"\\.\C:\secret", "C:relative",
                         "C:/../secret", "C:/secret:stream", "C:/secret./child", "C:/secret ",
                         "C:/NUL.txt", "C:/COM1.py/x", "C:/LPT²", "C:/CONOUT$"):
                with self.subTest(name=name), self.assertRaises(ValueError):
                    local(Path(name))
            drive.assert_not_called()
            drive.return_value = 4  # mapped network drive
            with self.assertRaises(ValueError):
                local(self.project)
            probe.assert_not_called()
            resolve.assert_not_called()

    @unittest.skipUnless(os.name == "nt", "Windows volume checks")
    def test_revoke_does_not_probe_offline_drive(self):
        data = self.populate()
        offline = Path("Z:/offline" if self.home.drive != "Z:" else "Y:/offline")
        data["projects"] = {str(offline): ["custom"]}
        self.write(data)
        with patch("sys.path", sys.path.copy()), patch.dict(sys.modules):
            setup = runpy.run_path(str(SCRIPTS / "setup.py"))
            args = argparse.Namespace(home=self.home, project=offline, method="custom", remove=True, apply=True)
            with patch("ctypes.windll.kernel32.GetDriveTypeW", return_value=3) as drive:
                result, code = setup["setup"](args)
                self.assertFalse(any(call.args[0] == offline.anchor for call in drive.call_args_list))
        self.assertEqual((code, result["changes"]), (0, ["catalog.json"]))
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"], {})

    def test_junction_rejected_before_descending_but_old_key_can_be_removed(self):
        self.populate()
        self.install(*self.bind, "--apply")
        moved = self.project.rename(self.base / "other")
        if os.name == "nt":
            import _winapi
            _winapi.CreateJunction(str(moved), str(self.project))
        else:
            self.project.symlink_to(moved, target_is_directory=True)
        local = runpy.run_path(str(self.reader))["local"]
        original = Path.lstat
        visited = []

        def observe(path):
            visited.append(path)
            return original(path)

        with patch.object(Path, "lstat", observe), patch.object(Path, "resolve") as resolve:
            with self.assertRaises(ValueError):
                local(self.tool)
            self.assertEqual(visited, [*reversed(self.project.parents), self.project])
            resolve.assert_not_called()
        self.install(*self.bind, "--apply", cwd=moved, fail=True)
        self.invoke(self.reader, "--project", self.project, "show", "custom", cwd=moved, fail=True)
        self.install(*self.bind, "--remove", "--apply", cwd=moved)
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"], {})

    def test_installed_learning_path_and_targeted_lookup(self):
        data = self.populate()
        installed = runpy.run_path(str(self.reader))
        exe = self.home / ".agent-memory/bin/agent-memory.exe"
        self.assertEqual(installed["AM"], exe)
        learning = self.base / "learning"
        learning.mkdir()
        cid = "cand_" + "a" * 32
        data["methods"]["review"] = {
            "title": "pending", "requires": data["methods"]["custom"]["requires"],
            "candidate": {"id": cid, "root": str(learning), "approval": {
                "ref": "review", "revision": 1, "qualification_seq": 0,
                "export_sha256": hashlib.sha256(b"").hexdigest(),
                "sha256": hashlib.sha256(b"pending").hexdigest()}},
        }
        data["projects"][str(self.project)] = ["review", "custom"]
        self.write(data)
        self.invoke(self.reader, "show", "review", fail=True)
        exe.parent.mkdir()
        exe.touch()
        db = learning / "learning.db"
        db.touch()
        with patch("subprocess.run", side_effect=subprocess.TimeoutExpired("secret", 1)) as export:
            installed["query"](self.catalog, self.project, show="custom")
            approval = data["methods"]["review"]["candidate"]["approval"]
            for pin in (None, "0" * 64, installed["WRITABLE_EXPORT"]):
                if pin is None:
                    del approval["export_sha256"]
                else:
                    approval["export_sha256"] = pin
                self.write(data)
                with self.assertRaises(ValueError):
                    installed["query"](self.catalog, self.project, show="review")
            # Even explicit approval of the known index-repairing build must fail.
            with patch.object(Path, "read_bytes", side_effect=AssertionError("matched forbidden pin")):
                with self.assertRaises(ValueError):
                    installed["approved_guide"](data["methods"]["review"], self.project)
            approval["export_sha256"] = hashlib.sha256(b"").hexdigest()
            self.write(data)
            for target in (exe, db, *(learning / ("learning.db-" + ext) for ext in ("wal", "shm", "journal"))):
                target.touch()
                alias = self.project / "alias"
                os.link(target, alias)
                with self.subTest(target=target.name), self.assertRaises(ValueError):
                    installed["query"](self.catalog, self.project, show="review")
                alias.unlink()
            for root in (self.project, self.project / "sub", self.base):
                (root / "learning.db").parent.mkdir(exist_ok=True)
                (root / "learning.db").touch()
                data["methods"]["review"]["candidate"]["root"] = str(root)
                with self.assertRaises(ValueError):
                    installed["approved_guide"](data["methods"]["review"], self.project)
            export.assert_not_called()
            with self.assertRaises(ValueError):
                installed["query"](self.catalog, self.project, show="review")
            self.assertEqual(export.call_args.args[0][0], exe)
            self.assertEqual(export.call_args.kwargs["cwd"], exe.parent)

    def test_revocation_does_not_depend_on_reader_receipt_or_learning(self):
        data = self.populate()
        data["methods"]["pending"] = {
            "title": "pending", "requires": data["methods"]["custom"]["requires"],
            "candidate": {"root": "offline", "id": "pending"},
        }
        data["projects"][str(self.project)] = ["pending", "custom"]
        self.write(data)
        receipt = self.folder / "receipt.json"
        receipt.write_bytes(b"{}")
        self.install("--apply", fail=True)
        self.reader.write_bytes(b"custom reader")
        self.install("--project", self.project, "--method", "pending", "--remove", "--apply")
        data["projects"][str(self.project)] = ["custom"]
        self.assertEqual(json.loads(self.catalog.read_bytes()), data)
        self.assertEqual(self.reader.read_bytes(), b"custom reader")
        self.assertEqual(receipt.read_bytes(), b"{}")

    def test_brief_rechecks_and_returns_only_text(self):
        self.populate()
        self.install(*self.bind, "--apply")
        cmd = [sys.executable, "-B", "-I", "-X", "utf8", self.reader, "show", "custom", "--brief"]
        self.assertEqual(subprocess.check_output(cmd, cwd=self.project).decode().strip(), "secret")
        self.tool.unlink()
        self.invoke(self.reader, "show", "custom", "--brief", fail=True)

    def test_planned_tool_digest_is_only_for_preview(self):
        self.populate()
        setup = runpy.run_path(str(SCRIPTS / "setup.py"))["setup"]
        args = argparse.Namespace(home=self.home, project=self.project, method="custom",
                                  remove=False, apply=False)
        rel = self.tool.relative_to(self.project)
        self.tool.write_bytes(b"outdated")
        original = self.catalog.read_bytes()
        self.assertEqual(setup(args, planned={rel: self.raw})[0]["changes"], ["catalog.json"])
        for bad in (None, {rel: b"wrong"}, {self.tool: self.raw}):
            with self.assertRaises(ValueError):
                setup(args, planned=bad)
        args.apply = True
        for pretend in ({}, {rel: self.raw}, None):
            with self.assertRaises(ValueError):
                setup(args, planned=pretend)
        self.assertEqual(self.catalog.read_bytes(), original)
        self.tool.write_bytes(self.raw)
        self.assertEqual(setup(args)[1], 0)

    def test_update_factory_methods_and_reader_without_reviving_local_withdrawals(self):
        kit = self.base / "kit"
        scripts = kit / "scripts/workflows"
        sample = kit / "examples/workflows/catalog.json"
        scripts.mkdir(parents=True)
        sample.parent.mkdir(parents=True)
        for name in ("setup.py", "workflow.py"):
            shutil.copyfile(SCRIPTS / name, scripts / name)

        def setup(*args, **kwargs):
            return self.invoke(scripts / "setup.py", "--home", self.home, *args, **kwargs)

        def factory(guide):
            entry = dict(title="method", guide=guide, source="sample",
                         requires={"scripts/test.py": hashlib.sha256(self.raw).hexdigest()})
            defaults = {key: entry for key in ("one", "two", "three")}
            sample.write_bytes(json.dumps({"projects": {}, "methods": defaults}).encode())

        factory("v1")
        setup("--project", self.project, "--method", "one", "--apply")
        offline = self.base / "absent"
        data = json.loads(self.catalog.read_bytes())
        data["projects"][str(offline)] = ["two", "three", "other"]
        data["methods"]["two"]["guide"] = "locally maintained"
        del data["methods"]["three"]
        data["methods"]["other"] = data["methods"]["one"].copy()
        self.write(data)
        receipt = self.folder / "receipt.json"
        before = {path.name: path.read_bytes() for path in (self.reader, self.catalog, receipt)}
        factory("v2")
        source = scripts / "workflow.py"
        source.write_bytes(source.read_bytes() + b"\n# new build\n")
        self.assertEqual(set(setup()["changes"]), set(before))
        self.assertEqual({p.name: p.read_bytes() for p in self.folder.iterdir()}, before)
        # Simulate interruption after the reader update but before catalogue publication.
        pending = self.folder / "catalog.json.new"
        pending.write_bytes(b"occupied")
        failed = subprocess.run([sys.executable, "-B", "-I", scripts / "setup.py",
                                 "--home", self.home, "--apply"], capture_output=True, timeout=10)
        self.assertEqual(failed.returncode, 2)
        backup = self.folder / json.loads(failed.stderr)["backup"]
        self.assertEqual({p.name: p.read_bytes() for p in backup.iterdir()}, before)
        self.assertEqual({name: (self.folder / name).read_bytes() for name in before}, before)
        self.assertEqual(pending.read_bytes(), b"occupied")
        pending.unlink()
        result = setup("--apply")
        self.assertEqual(set(result["changes"]), set(before))
        self.assertEqual(self.reader.read_bytes(), source.read_bytes())
        data["methods"]["one"]["guide"] = "v2"
        self.assertEqual(json.loads(self.catalog.read_bytes()), data)
        self.assertEqual(self.invoke(self.reader, "show", "one")["guide"], "v2")
        self.assertEqual(setup("--apply")["changes"], [])
        factory("v3")
        source.write_bytes(source.read_bytes() + b"# third\n")
        setup("--project", offline, "--method", "three", "--remove", "--apply")
        self.assertEqual(self.invoke(self.reader, "show", "one")["guide"], "v2")
        self.assertNotEqual(self.reader.read_bytes(), source.read_bytes())
        self.assertEqual(json.loads(self.catalog.read_bytes())["projects"][str(offline)], ["two", "other"])
        setup("--apply")
        self.assertEqual(self.invoke(self.reader, "show", "one")["guide"], "v3")
        self.assertNotIn("three", json.loads(self.catalog.read_bytes())["methods"])

    def test_no_rewrite_of_custom_reader_or_ambiguous_catalogue(self):
        data = self.populate()
        reader = self.reader.read_bytes()
        self.reader.write_bytes(b"secret")
        original = self.catalog.read_bytes()
        self.install(*self.bind, "--apply", fail=True)
        self.assertEqual(self.reader.read_bytes(), b"secret")
        self.assertEqual(self.catalog.read_bytes(), original)
        self.reader.write_bytes(reader)
        pending = self.folder / "catalog.json.new"
        pending.write_bytes(b"secret")
        previous = set(self.folder.iterdir())
        self.install(*self.bind, fail=True)
        self.assertEqual(set(self.folder.iterdir()), previous)
        self.assertEqual(self.catalog.read_bytes(), original)
        self.assertEqual(pending.read_bytes(), b"secret")
        failed = subprocess.run([sys.executable, "-B", "-I", SCRIPTS / "setup.py",
                                 "--home", self.home, *self.bind, "--apply"],
                                capture_output=True, timeout=10)
        self.assertEqual(failed.returncode, 2)
        self.assertFalse(failed.stdout)
        error = json.loads(failed.stderr)
        self.assertEqual(set(error), {"error", "backup"})
        self.assertEqual(error["error"], "setup_failed_check_backup")
        self.assertRegex(error["backup"], r"^backup-[a-z0-9_]+$")
        self.assertNotIn(b"secret", failed.stderr)
        self.assertEqual((self.folder / error["backup"] / "catalog.json").read_bytes(), original)
        self.assertEqual(self.catalog.read_bytes(), original)
        self.assertEqual(pending.read_bytes(), b"secret")
        pending.unlink()
        data["projects"] = {str(self.project): ["custom"], str(self.project) + "/": []}
        for invalid in (json.dumps(data), '{"projects":{}, "projects":{}, "methods":{}}', '{"secret"'):
            self.catalog.write_bytes(invalid.encode())
            self.install(*self.bind, "--apply", fail=True)
            self.invoke(self.reader, "show", "custom", fail=True)
            self.assertEqual(self.catalog.read_bytes(), invalid.encode())

    def test_reject_overlap_and_links(self):
        for target in (self.project, self.base):
            self.invoke(SCRIPTS / "setup.py", "--home", target, *self.bind, "--apply", fail=True)
            self.assertFalse((target / ".agent-memory").exists())
        self.install("--project", self.base, "--method", "custom", "--apply", fail=True)
        self.assertFalse(self.folder.exists())
        self.populate()
        self.install(*self.bind, "--apply")
        alias = self.project / "catalog.json"
        os.link(self.catalog, alias)
        self.install(*self.bind, "--remove", "--apply", fail=True)
        self.invoke(self.reader, "show", "custom", fail=True)
        alias.unlink()
        os.link(self.tool, self.base / "linked.py")
        self.invoke(self.reader, "show", "custom", fail=True)


if __name__ == "__main__":
    unittest.main()
