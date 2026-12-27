"""Exercise a trusted unpacked Suite via --suite, using only disposable projects and home."""
import argparse
import json
from pathlib import Path
import shutil
from tempfile import TemporaryDirectory

from pilot import python, snapshot


def state(base):
    return snapshot(base), {p: p.stat().st_mtime_ns for p in base.rglob("*")}


def trial(suite, base):
    home = base / "用户 home"
    home.mkdir()
    cli = suite / "assets/scripts/project_workflows.py"
    reader = home / ".agent-memory/workflows/workflow.py"
    catalog = suite / "assets/workflows/AM/examples/workflows/catalog.json"
    methods = json.loads(catalog.read_bytes())["methods"]
    backups = home / ".agent-memory/workflow-backups"
    iad, ikb = base / "开发项目", base / "知识库"

    def invoke(project, *args, code=0):
        return python(home, cli, "--home", home, "--project", project, *args, code=code)

    def read(project, *args):
        return json.loads(python(project, reader, *args))

    for project, key, source, entry in (
        (iad, "iad-integration", suite / "skills/init-agent-docs/assets", "references/workflow-entry.md"),
        (ikb, "ikb-evidence", suite / "skills/init-kb-harness-skill", "refs/workflow-entry.md"),
    ):
        project.mkdir()
        original = "本地规则：禁止发布。\r\n".encode()
        agents = project / "AGENTS.md"
        agents.write_bytes(original)
        before = state(base)
        invoke(project, "--apply", code=2)
        assert state(base) == before
        for name in methods[key]["requires"]:
            tool = project / name
            tool.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / "scripts" / tool.name, tool)
        before = state(base)
        assert key in invoke(project)
        assert state(base) == before
        prior = set(backups.glob("*"))
        invoke(project, "--apply")
        assert agents.read_bytes() == original + b"\r\n" + (source / entry).read_bytes()
        backup, = set(backups.glob("*")) - prior
        assert (backup / "AGENTS.md").read_bytes() == original
        before = state(base)
        invoke(project, "--apply")
        assert state(base) == before
        print(key, "missing=blocked preview=read-only backup=verified repeat=no-op")

    def verify(project, key):
        listing = read(project, "list")
        item, = listing["methods"]
        assert not listing["unavailable"] and item["ref"].startswith(key + "@")
        result = read(project, "read", item["ref"])
        assert result["advisory_only"] and result["guide"] == methods[key]["guide"]
        return item["ref"]

    first = verify(iad, "iad-integration")
    second = verify(ikb, "ikb-evidence")
    offline = iad.rename(base / "offline")
    projects = state(offline), state(ikb)
    before = state(base)
    invoke(iad, "--remove")
    assert state(base) == before
    invoke(iad, "--remove", "--apply")
    assert not iad.exists()
    assert verify(ikb, "ikb-evidence") == second
    assert projects == (state(offline), state(ikb))
    offline.rename(iad)
    assert read(iad, "list") == {"methods": [], "unavailable": []}
    python(iad, reader, "read", first, code=2)
    print("reader=both offline-remove=revoked other=preserved")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enforce assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", required=True, type=Path)
    args = parser.parse_args()
    with TemporaryDirectory() as tmp:
        trial(args.suite.absolute(), Path(tmp).resolve())
