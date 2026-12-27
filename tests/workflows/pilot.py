"""Opt-in integration checks against installed IAD and IKB tools, on disposable data."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT / "scripts/workflows/workflow.py"
EXAMPLE = ROOT / "examples/workflows/catalog.json"


def run(cwd, *args, code=0, stdin=None):
    env = {k: v for k, v in os.environ.items()
           if k.upper() in {"PATH", "PATHEXT", "SYSTEMROOT", "TEMP", "TMP", "WINDIR",
                            "COMSPEC", "LOCALAPPDATA", "APPDATA"}}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_TERMINAL_PROMPT="0", GIT_ATTR_NOSYSTEM="1",
               PRIVACY_DIRS="private", VAULT_ROOT=str(cwd))
    # Keep Git's line protocol LF-only on Windows.
    p = subprocess.run(args, env=env, cwd=cwd, input=stdin.encode() if stdin else None,
                       capture_output=True, timeout=100)
    if code is None:
        return p
    if p.returncode != code:
        raise RuntimeError(f"exit {p.returncode} {p.stderr[:450]} {p.stdout[:220]}")
    return p.stdout.decode("utf-8").strip()


def python(cwd, script, *args, **kw):
    return run(cwd, sys.executable, "-B", "-I", "-X", "utf8", script, *args, **kw)


def snapshot(root):
    return {p.relative_to(root): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in root.rglob("*") if p.is_file()}


def discover(project, catalog):
    def invoke(*args):
        return json.loads(python(project, CLI, "--catalog", catalog, *args))
    start = time.monotonic()
    listing = invoke("list")
    assert not listing["unavailable"], listing
    item, = listing["methods"]
    assert set(item) == {"title", "ref"}
    method = invoke("read", item["ref"])
    print(item["title"], "list+read ms", round((time.monotonic() - start) * 1000),
          "ref", item["ref"][:24], flush=True)
    return method


def iad(root, skill, catalog):
    tool = root / "scripts/worktree_task.py"
    tool.parent.mkdir(parents=True)
    shutil.copyfile(skill / "assets/scripts/worktree_task.py", tool)

    def git(*args, cwd=root):
        return run(cwd, "git", *args)

    def task(*args, **kw):
        return json.loads(python(root, tool, *args, **kw))

    git("init", "-q", "-b", "main")
    git("config", "user.name", "AM Trial")
    git("config", "user.email", "trial@example.invalid")
    git("config", "core.autocrlf", "false")
    git("config", "rebase.updateRefs", "true")
    hook = root / ".git/hooks/reference-transaction"
    shutil.copyfile(skill / "assets/hooks/reference-transaction.sh", hook)
    hook.chmod(0o755)

    def commit(tree, name, value):
        (tree / name).write_text(value, encoding="utf-8")
        git("add", "--", name, cwd=tree)
        git("commit", "-qm", value, cwd=tree)

    git("add", "scripts")
    commit(root, "tag.txt", "baseline")
    method = discover(root, catalog)
    assert "merge-batch" in method["guide"]
    tasks = [task("create", "--name", f"job{i}", "--owner", f"worker{i}") for i in range(15)]
    start_times, end_times = [], []

    def author(i):
        start_times.append(time.monotonic())
        commit(Path(tasks[i]["path"]), f"part{i}", f"task{i}")
        end_times.append(time.monotonic())

    with ThreadPoolExecutor(15) as pool:
        list(pool.map(author, range(15)))
    overlap = min(end_times) - max(start_times)
    assert overlap > 0, "concurrent commits did not overlap"
    ids = [x["id"] for x in tasks]
    commit(root, "tag.txt", "advanced")
    base = git("rev-parse", "HEAD")
    # A prepared rewind must be blocked by the actual hook. Even an inactive hook cannot commit it.
    rewind = run(root, "git", "update-ref", "--stdin", code=None,
                 stdin=f"start\nupdate refs/heads/main {git('rev-parse', 'HEAD~1')} {base}\nprepare\nabort\n")
    assert rewind.returncode and b"hook" in rewind.stderr.lower(), rewind.stderr
    assert git("rev-parse", "HEAD") == base
    task("claim-main", "--owner", "holder")
    blocked = task("merge-batch", *ids, code=1)
    assert blocked["result"] == "timeout" and blocked["last_blocker"] == "main-claim"
    assert git("rev-parse", "HEAD") == base
    task("release-main", "--owner", "holder")
    start = time.monotonic()
    merged = task("merge-batch", *ids)
    elapsed = time.monotonic() - start
    rows = merged["results"]
    assert [r["id"] for r in rows] == ids and all(r["result"] == "integrated" for r in rows)
    assert git("log", "--reverse", "--format=%s", base + "..HEAD").splitlines() == [
        f"task{i}" for i in range(15)]
    assert not git("rev-list", "--merges", base + "..HEAD")
    assert git("rev-parse", "main@{1}") == base
    head = git("rev-parse", "HEAD")
    assert task("merge-batch", *ids)["result"] == "already-integrated"
    assert git("rev-parse", "HEAD") == head
    for i, ident in enumerate(ids):
        assert (root / f"part{i}").read_text() == f"task{i}"
        info = task("check", ident)
        assert info["integrated"] and info["clean"]
        assert task("cleanup", ident)["result"] == "cleaned"

    solo = task("create")
    commit(Path(solo["path"]), "solo", "solo")
    solo_sha = git("rev-parse", solo["branch"])
    assert task("integrate", solo["id"])["result"] == "integrated"
    assert git("rev-parse", "HEAD") == solo_sha
    task("cleanup", solo["id"])

    conflict, good = task("create"), task("create")
    commit(Path(conflict["path"]), "tag.txt", "alternative")
    original = git("rev-parse", conflict["branch"])
    commit(Path(good["path"]), "ok", "independent")
    commit(root, "tag.txt", "latest")
    result = task("merge-batch", conflict["id"], good["id"], code=1)
    assert [r["result"] for r in result["results"]] == ["merge-conflict", "integrated"]
    assert git("rev-parse", conflict["branch"]) == original
    assert (root / "tag.txt").read_text() == "latest" and (root / "ok").read_text() == "independent"
    assert not git("status", "--porcelain")
    git("fsck", "--no-dangling")
    print(f"IAD authors=15 overlap={overlap:.3f}s merge={elapsed:.3f}s updates=1",
          "hook=blocked claim=blocked retry=no-op cleanups=15 solo=ff mixed=preserved fsck=ok", flush=True)


def ikb(root, skill, catalog, requires):
    scripts = root / ".meta/scripts"
    scripts.mkdir(parents=True)
    for path in requires:
        name = Path(path).name
        shutil.copyfile(skill / "scripts" / name, scripts / name)
    (root / "AGENTS.md").write_text("Synthetic trial, read only. Exclude private.", encoding="utf-8")
    (root / "private").mkdir()
    (root / "private/secret.md").write_text("hiddenmeadow", encoding="utf-8")
    doc = root / "notice.md"
    initial = "校车 cedartrail 暂定北门，待现场确认。\n"
    doc.write_text(initial, encoding="utf-8")
    direct = "pinewatch 的报名截止时间为周三。"
    (root / "schedule.md").write_text(direct, encoding="utf-8")
    python(root, scripts / "bm25_index.py", "--build")
    # A later amendment is in a different chunk. BM25 may rehydrate the hit from disk.
    doc.write_text(initial + "\n说明材料。\n" * 620 + "\n生效通知：校车改为西门，北门取消。\n",
                   encoding="utf-8")
    before = snapshot(root)
    method = discover(root, catalog)
    assert "原文" in method["guide"]

    def search(term):
        return json.loads(python(root, scripts / "ask.py", term, "--bm25", "--json",
                                 "--no-log", "--scope", "notes"))["results"]

    hit, = search("cedartrail")
    assert hit["path"] == doc.name and "北门" in hit["chunk_text"] and "西门" not in hit["chunk_text"]
    assert doc.read_text(encoding="utf-8").rstrip().endswith("校车改为西门，北门取消。")
    sufficient, = search("pinewatch")
    assert direct in sufficient["chunk_text"]
    assert search("hiddenmeadow") == []
    assert before == snapshot(root)
    print("IKB provisional=北门 current=西门 direct=周三 private=excluded content=unchanged", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--iad", type=Path, help="trusted IAD package root")
    parser.add_argument("--ikb", type=Path, help="trusted IKB package root")
    args = parser.parse_args()
    if not __debug__ or not (args.iad or args.ikb):
        parser.error("use --iad and/or --ikb with Python assertions enabled")
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory).resolve()
        catalog = base / "trusted.json"
        data = json.loads(EXAMPLE.read_text(encoding="utf-8"))
        assert data["projects"] == {}
        data["projects"] = {str(base / "repo"): ["iad-integration"],
                            str(base / "vault"): ["ikb-evidence"]}
        catalog.write_text(json.dumps(data), encoding="utf-8")
        if args.ikb:
            ikb(base / "vault", args.ikb.resolve(strict=True), catalog,
                data["methods"]["ikb-evidence"]["requires"])
        if args.iad:
            iad(base / "repo", args.iad.resolve(strict=True), catalog)


if __name__ == "__main__":
    main()
