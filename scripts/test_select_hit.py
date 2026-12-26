"""Test the optional skill filter entirely on synthetic data and in memory."""
import json
import os
import tempfile
from pathlib import Path
import subprocess
import sys
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "assets/skills/agent-memory/scripts/select_hit.py"


def hit(number):
    ref = {
        "source_id": "cx", "source_kind": "codex",
        "root_sha256": "f" * 64, "rel_path": "例子/设备.jsonl", "schema_gen": "codex-rollout-v1",
        "locator": {"record_index": number, "session_id": "fixture"},
        "fingerprint": {"range_sha256": "1" * 64, "row_sha256": "0" * 64},
        "text_range": {"line_start": 0, "line_end": 1, "byte_start": 0, "byte_end": 3},
    }
    return dict(source_id="cx", source_kind="codex", snippet="private fixture text", ref=ref)


def run(data, *args):
    if not isinstance(data, bytes):
        data = json.dumps(data, ensure_ascii=False).encode("utf-8-sig")
    return subprocess.run(
        [sys.executable, "-I", "-B", SCRIPT, *args],
        input=data, capture_output=True, timeout=15, check=False,
    )


class ReadRequest(unittest.TestCase):
    def test_exact_selected_object_only(self):
        response = dict(errors=[], results=[hit(3), hit(9)])
        result = run(response, "2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {"ref": hit(9)["ref"]})
        self.assertNotIn(b"private", result.stdout + result.stderr)

    @unittest.skipUnless(os.environ.get("AM_TEST_EXE"), "set AM_TEST_EXE to the built test binary")
    def test_live_search_to_read_across_compactions(self):
        exe = Path(os.environ["AM_TEST_EXE"]).resolve(strict=True)
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            root = home / "codex"
            env = dict(os.environ, HOME=tmp, USERPROFILE=tmp, CODEX_HOME=str(root),
                       APPDATA=str(home / "app"), LOCALAPPDATA=str(home / "local"), TEMP=tmp, TMP=tmp)
            data = {}
            for n, label in enumerate(("blue", "green"), 1):
                session = f"{n:08d}-1111-4111-8111-111111111111"
                date = f"2026-11-0{n}"
                folder = root / "sessions" / "2026" / "11" / f"0{n}"
                folder.mkdir(parents=True)
                path = folder / f"rollout-{date}T10-00-00-{session}.jsonl"
                records = [
                    ("session_meta", dict(id=session, cwd=str(home / "project"))),
                    ("response_item", dict(type="message", role="user", content="marker " + label)),
                    ("compacted", dict(message="shortened")),
                    ("response_item", dict(type="message", role="assistant", content="noted")),
                    ("compacted", dict(message="shortened again")),
                ]
                blob = "".join(json.dumps(dict(timestamp=f"{date}T10:00:0{i}Z", type=k, payload=v))
                               + "\n" for i, (k, v) in enumerate(records)).encode()
                path.write_bytes(blob)
                data[session] = (label, path, blob)
            config = home / "recall.json"
            config.write_text(json.dumps(dict(
                version=2, sources=[dict(source_id="cx", kind="codex", root=str(root), enabled=True)],
                source_order=["cx"], cache_root=str(home / "cache"), domain="default",
                interpreter={"kb": {"command": sys.executable}}, telemetry={"enabled": False},
            )), encoding="utf-8")

            def invoke(name, *args, request=b""):
                return subprocess.run(
                    [exe, name, "--config", config, *args], cwd=home, env=env, input=request,
                    capture_output=True, timeout=45, check=True,
                ).stdout

            invoke("index", "--source", "cx")
            query = dict(query="marker", mode="exact", sources=["cx"], roles=["user"])
            result = json.loads(invoke("memory_search", request=json.dumps(query).encode()))
            self.assertEqual(len(result["results"]), 2)
            seen = set()
            for i, hit in enumerate(result["results"], 1):
                sid = hit["ref"]["locator"]["session_id"]
                seen.add(sid)
                req = run(result, str(i))
                self.assertEqual(req.returncode, 0, req.stderr)
                self.assertEqual(json.loads(req.stdout), {"ref": hit["ref"]})
                raw = json.loads(invoke("memory_read", request=req.stdout))
                self.assertTrue(raw["ok"])
                self.assertEqual(raw["text"], "marker " + data[sid][0])
            self.assertEqual(seen, set(data))
            for _, path, original in data.values():
                self.assertEqual(path.read_bytes(), original)

    def test_invalid_selection_or_response_never_prints_a_request(self):
        for item in (
            None, [], {}, dict(results=[hit(4)]), dict(results=[], errors=[]),
            dict(errors=["private error"], results=[hit(3)]),
            dict(errors=[], results=[dict(hit(1), ref=json.dumps(hit(1)["ref"]))]),
            dict(errors=[], results=[dict(hit(1), source_id="elsewhere")]),
            dict(errors=[], results=[dict(hit(1), ref={})]),
            b"\xff", b'{"errors": ["private"], "errors": [], "results": [' + json.dumps(hit(7)).encode() + b']}',
        ):
            with self.subTest(kind=type(item)):
                result = run(item, "1")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")
                self.assertNotIn(b"private", result.stderr)
        for args in ((), ("0",), ("1", "2"), ("2",), ("-1",), ("1.5",)):
            result = run(dict(errors=[], results=[hit(4)]), *args)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")


if __name__ == "__main__":
    unittest.main()
