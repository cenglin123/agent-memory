"""Exercise trusted old and current skill packages on disposable local projects."""
import argparse
import json
from pathlib import Path
import shutil
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pilot import CLI, EXAMPLE, python, run, snapshot


def integrate(root):
    def git(*args, cwd=root):
        return run(cwd, "git", *args)

    def task(*args):
        return json.loads(python(root, "scripts/worktree_task.py", *args))

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Upgrade Trial")
    git("config", "user.email", "test@example.invalid")
    git("add", ".")
    git("commit", "-qm", "baseline")
    ids = []
    for name in ("one", "two"):
        job = task("create")
        tree = Path(job["path"])
        assert tree.resolve() == tree and tree.parent == root.with_suffix(".worktrees")
        (tree / name).write_bytes(name.encode())
        git("add", name, cwd=tree)
        git("commit", "-qm", name, cwd=tree)
        ids.append(job["id"])
    rows = task("merge-batch", *ids)["results"]
    assert [(r["id"], r["result"]) for r in rows] == [(i, "integrated") for i in ids]
    assert git("log", "-2", "--format=%s").splitlines() == ["two", "one"]
    assert not git("status", "--porcelain")


def search(root):
    (root / "notice.md").write_text("cedartrail 校车改走西门。", encoding="utf-8")
    python(root, ".meta/scripts/bm25_index.py", "--build")
    before = snapshot(root)
    result = python(root, ".meta/scripts/ask.py", "cedartrail", "--bm25", "--json",
                    "--no-log", "--scope", "notes")
    row, = json.loads(result)["results"]
    assert row["path"] == "notice.md" and "西门" in row["chunk_text"]
    assert before == snapshot(root)


def trial(base, iad, source, previous, method, exercise):
    project, home, backup = base / "project", base / "home", base / "backup"
    home.mkdir()
    reader = home / ".agent-memory/workflows/workflow.py"
    setup = (CLI.with_name("setup.py"), "--home", home, "--project", project, "--method", method)
    upgrade = [iad / "scripts/upgrade_workflow.py", "--target", project]
    if source != iad:
        upgrade.extend(["--ikb", source])
    old = ("--previous", previous)
    apply = ("--apply", "--backup", backup)
    names = json.loads(EXAMPLE.read_bytes())["methods"][method]["requires"]
    package = "assets/scripts" if source == iad else "scripts"
    for name in names:
        dest = project / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(previous / package / dest.name, dest)
    agents = project / "AGENTS.md"
    original = "本地规则：禁止发布。\r\n".encode()
    agents.write_bytes(original)
    (project / "custom.txt").write_bytes(b"local")
    baseline = snapshot(project)
    before = snapshot(base)
    python(project, *setup, "--apply", code=2)
    python(project, *upgrade)
    python(project, *upgrade, *old)
    assert snapshot(base) == before and not backup.exists()
    tool = project / next(iter(names))
    raw = tool.read_bytes()
    tool.write_bytes(raw + b"\n# local edit")
    custom = snapshot(base)
    python(project, *upgrade, *old, *apply, code=1)
    assert snapshot(base) == custom and not backup.exists()
    tool.write_bytes(raw)
    python(project, *upgrade, *apply)
    assert set(base.iterdir()) == {project, home, backup} and not list(home.iterdir())
    updated = snapshot(project)
    entry_file = "assets/references/workflow-entry.md" if source == iad else "refs/workflow-entry.md"
    assert agents.read_bytes() == original + b"\r\n" + (source / entry_file).read_bytes()
    for name in names:
        assert (project / name).read_bytes() == (source / package / Path(name).name).read_bytes()
    assert updated.keys() == baseline.keys() and (project / "custom.txt").read_bytes() == b"local"
    assert snapshot(backup) == {p: h for p, h in baseline.items() if updated[p] != h}
    python(project, *upgrade, "--apply", "--backup", base / "repeat")
    assert snapshot(project) == updated and not (base / "repeat").exists()
    # Restore an identical copy so the upgraded tree remains available for execution.
    second = shutil.copytree(project, base / "second")
    shutil.copytree(backup, second, dirs_exist_ok=True)
    assert snapshot(second) == baseline
    shutil.copytree(project, second, dirs_exist_ok=True)
    python(project, *setup, "--apply")
    python(second, CLI.with_name("setup.py"), "--home", home, "--project", second,
           "--method", method, "--apply")
    projects = (project, second)
    entries = [json.loads(python(root, reader, "show", method)) for root in projects]
    assert all(item["advisory_only"] and item["ref"].startswith(method + "@") for item in entries)
    exercise(project)
    prior = {root: snapshot(root) for root in projects}
    assert all(prior[project].get(path) == h for path, h in updated.items())
    catalog = reader.with_name("catalog.json")
    data = json.loads(catalog.read_bytes())
    data["methods"][method]["guide"] = "Shared revision"
    catalog.write_bytes(json.dumps(data).encode())
    for root, entry in zip(projects, entries):
        python(root, reader, "read", entry["ref"], code=2)
        assert json.loads(python(root, reader, "show", method))["guide"] == "Shared revision"
    del data["methods"][method]
    catalog.write_bytes(json.dumps(data).encode())
    for root in projects:
        python(root, reader, "show", method, code=2)
        assert snapshot(root) == prior[root]
    print(method, "old=blocked custom=blocked preview=read-only backup=restored",
          "repeat=no-op tool=passed shared=2 revoked=blocked", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("iad", "ikb", "previous-iad", "previous-ikb"):
        parser.add_argument("--" + flag, type=Path, required=True)
    if not __debug__:
        parser.error("enable assertions")
    args = parser.parse_args()
    iad = args.iad.resolve(strict=True)
    for source, old, key, exercise in ((iad, args.previous_iad, "iad-integration", integrate),
                                       (args.ikb, args.previous_ikb, "ikb-evidence", search)):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            assert base == base.resolve(strict=True) and not base.is_symlink()
            trial(base, iad, source.resolve(strict=True), old.resolve(strict=True), key, exercise)


if __name__ == "__main__":
    main()
