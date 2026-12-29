"""Offline synthetic upgrade benchmark. Standard library only, no model or scheduler.

Run generate first in a NEW disposable directory. Run index with each binary
in turn and verify the published generation after each change. Use snapshot
and restore to branch from an identical cache at its original absolute path.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import time
from datetime import datetime, timezone

WEIGHTS = {"opencode": 477258, "codex": 274752, "claude_code": 61950,
           "dsh": 21557, "workbuddy": 1848}
BASE = 1772833812000
SCHEMA = """
CREATE TABLE session_v2(id TEXT PRIMARY KEY,title TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER,parent_id TEXT);
CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,seq INTEGER,type TEXT,time_created INTEGER,data TEXT);
CREATE INDEX session_message_session_id_seq_idx ON session_message(session_id,seq);
"""


def dump(value):
    return json.dumps(value, separators=(",", ":"))


def save(path, value):
    path.write_text(json.dumps(value, indent=2), encoding="utf8")


def load(path):
    return json.loads(path.read_bytes())


def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inventory(root):
    return {p.relative_to(root).as_posix(): [p.stat().st_size, checksum(p)]
            for p in sorted(root.rglob("*")) if p.is_file()}


def body(host, i):
    return f"amprobe{host.replace('_', '')}{i:08} check batch {i // 512} item {i} measure {(19*i+7)%1009} ms"


def generate_oc(root, count, chunk, width):
    with sqlite3.connect(root / "opencode.db") as db:
        db.executescript(SCHEMA)
        for start in range(0, count, chunk):
            sid = f"s{start:08}"
            end = min(start + chunk, count)
            db.execute("INSERT INTO session_v2 VALUES (?,?,?,?,?,NULL)",
                       (sid, f"Batch {start}", "C:/bench", BASE + start, BASE + end))
            for i in range(start, end):
                data = {"text": body("opencode", i)}
                if width and i % 4 == 1:
                    text = output_text(i, width)
                    data = {"content": [dict(type="tool", tool="read", state={"output": text})]}
                db.execute("INSERT INTO session_message VALUES (?,?,?,?,?,?)",
                           (f"m{i:08}", sid, i-start+1, "assistant" if i % 2 else "user",
                            BASE+i, dump(data)))


def generate_log(root, host, start, end):
    sid = f"20000000-1111-4111-8111-{start:012}"
    if host == "codex":
        path = root / "sessions/2026/03/06" / f"rollout-2026-03-06T21-50-12-{sid}.jsonl"
    elif host == "dsh":
        path = root / "--C-bench--" / f"session-{sid}" / "session.v4.jsonl"
    else:
        path = root / "proj" / f"{sid}.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("xb") as stream:
        def emit(obj):
            stream.write((dump(obj) + "\n").encode())
        if host == "codex":
            emit(dict(type="session_meta", timestamp="2026-03-06T21:50:12Z",
                      payload=dict(id=sid, cwd="C:/bench")))
        elif host == "dsh":
            emit(dict(type="session", version=4, id=sid, createdAt=BASE, cwd="C:/bench"))
        for i in range(start, end):
            stamp = BASE + i + 1
            role = "assistant" if i % 2 else "user"
            msg = body(host, i)
            mid = f"m{i:08}"
            text = [dict(type="text", text=msg)]
            if host in ("codex", "claude_code"):
                iso = datetime.fromtimestamp(stamp / 1000, timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
            if host == "codex":
                emit(dict(timestamp=iso, type="response_item", payload=dict(type="message", role=role, content=msg)))
            elif host == "dsh":
                data = dict(id=mid, role=role, source=dict(kind="user" if role == "user" else "model"), content=text)
                emit(dict(type=role + "/message", seq=i-start+1, time=stamp,
                          data=data if role == "user" else dict(message=data)))
            elif host == "workbuddy":
                emit(dict(type="message", id=mid, timestamp=stamp, sessionId=sid,
                          role=role, content=text, cwd="C:/bench"))
            else:
                emit(dict(type=role, uuid=mid, sessionId=sid, timestamp=iso,
                          message=dict(role=role, content=msg), isSidechain=False))


def generate(root, args):
    counts = {k: round(args.rows * v / sum(WEIGHTS.values())) for k, v in WEIGHTS.items()}
    counts["opencode"] += args.rows - sum(counts.values())
    sources = []
    if args.tool_bytes > 48000:
        raise ValueError("tool output would exceed the verification read limit")
    if args.tool_bytes and args.source != "opencode":
        raise ValueError("tool output requires --source opencode")
    if args.source:
        counts = {args.source: args.rows}
    root.mkdir(parents=True, exist_ok=False)
    for host, count in counts.items():
        folder = root / "input" / host
        folder.mkdir(parents=True)
        sources.append(dict(source_id=host, kind=host, enabled=True, root=str(folder)))
        if host == "opencode":
            generate_oc(folder, count, args.chunk, args.tool_bytes)
        else:
            if host == "codex":
                (folder / "sessions").mkdir()
            for start in range(0, count, args.chunk):
                generate_log(folder, host, start, min(start+args.chunk, count))
    if args.archive:
        if not args.exe:
            raise ValueError("--archive requires --exe")
        archive = root / "archive"
        env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR", "ComSpec") if k in os.environ}
        env.update(HOME=str(root), USERPROFILE=str(root), TEMP=str(root), TMP=str(root))
        subprocess.run([args.exe.resolve(), "init", "--root", archive], check=True, cwd=root, env=env)
        sources.append(dict(source_id="archive", kind="archive", enabled=True, root=str(archive)))
    save(root / "recall.json", dict(version=2, sources=sources, source_order=[x["source_id"] for x in sources],
         interpreter=dict(kb=dict(command=sys.executable)), domain="default",
         telemetry=dict(enabled=False), cache_root=str(root / "cache")))
    save(root / "fixture.json", dict(counts=counts, chunk=args.chunk, tool_bytes=args.tool_bytes,
         input_files=inventory(root / "input"), config_sha256=checksum(root / "recall.json")))


def windows_sample(process):
    import ctypes as ct
    size = ct.c_size_t

    class Counters(ct.Structure):
        _fields_ = [("size", ct.c_uint32), ("faults", ct.c_uint32),
                    ("peak_ws", size), ("ws", size), ("peak_pool", size),
                    ("pool", size), ("peak_np", size), ("np", size),
                    ("commit", size), ("peak_commit", size), ("private", size)]
    stats = Counters()
    handle = ct.c_void_p(int(process._handle))
    if not ct.windll.psapi.GetProcessMemoryInfo(handle, ct.byref(stats), ct.sizeof(stats)):
        return {}
    times = (ct.c_uint64*4)()
    if not ct.windll.kernel32.GetProcessTimes(handle, *(ct.byref(times, 8*j) for j in range(4))):
        return {}
    io = (ct.c_uint64*6)()
    if not ct.windll.kernel32.GetProcessIoCounters(handle, ct.byref(io)):
        return {}
    return dict(faults=stats.faults, peak_ws=stats.peak_ws, ws=stats.ws, private=stats.private,
                cpu_s=(times[2]+times[3])/10000000, read=io[3], write=io[4])


def invoke(root, exe, action, *flags, trace=None):
    env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR", "ComSpec") if k in os.environ}
    for var in ("USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP"):
        env[var] = str(root)
    started = time.monotonic()
    with subprocess.Popen([exe, action, "--config", root / "recall.json", *flags],
                          cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          stdin=subprocess.DEVNULL) as proc:
        if trace is not None and os.name == "nt":
            with trace.open("x", encoding="utf8") as log:
                while True:
                    try:
                        stdout, stderr = proc.communicate(timeout=0.5)
                    except subprocess.TimeoutExpired:
                        pass
                    print(dump(dict(t=time.monotonic()-started, **windows_sample(proc))), file=log, flush=True)
                    if proc.returncode is not None:
                        stdout, stderr = proc.communicate()
                        break
        else:
            stdout, stderr = proc.communicate()
    elapsed = time.monotonic() - started
    if not stdout:
        raise RuntimeError((proc.returncode, stderr.decode(errors="replace")))
    return dict(exit=proc.returncode, elapsed=elapsed, stderr=stderr.decode(errors="replace"),
                response=json.loads(stdout))


def output_text(i, width):
    return body("opencode", i) + "\n" + "".join(
        f"fixture line {n} status ok checks {i*n%101:04} bytes {i+n}\n"
        for n in range(width // 48))


def expected(host, i, chunk, width):
    offset = i % chunk
    start = i - offset
    sid = f"20000000-1111-4111-8111-{start:012}"
    mid = f"m{i:08}"
    role = "assistant" if i % 2 else "user"
    msg = body(host, i)
    if host == "opencode":
        sid = f"s{start:08}"
        if width and i % 4 == 1:
            yield ("read\n{}", sid, mid, None, "/content/0", role, "tool_input")
            # FTS stores only the prefix. memory_read checks the full output.
            yield (output_text(i, width)[:20000], sid, mid, None, "/content/0", "tool", "tool_output")
            return
        yield (msg, sid, mid, None, "/text", role, "text")
    elif host == "dsh":
        pointer = "/data/message/content/0" if i % 2 else "/data/content/0"
        yield (msg, sid, None, offset+1, pointer, role, "text")
    elif host == "codex":
        yield (msg, sid, None, offset+1, "/payload/content", role, "text")
    else:
        pointer = "/message/content" if host == "claude_code" else "/content/0"
        yield (msg, sid, mid, offset, pointer, role, "text")


def verify(root, exe, fixture, label):
    if inventory(root / "input") != fixture["input_files"]:
        raise ValueError("synthetic input changed")
    result = {}
    errors = 0
    for host, count in fixture["counts"].items():
        folder = root / "cache" / "live" / host
        path = folder / "current.json"
        db = folder / (load(path)["file"] if path.exists() else "fts.sqlite")
        if db.resolve().parent != folder or not db.is_file():
            raise ValueError("invalid published index")
        seen = bytearray(count)
        outputs = bytearray(count)
        inputs = bytearray(count)
        width = fixture["tool_bytes"]
        chunk = fixture["chunk"]
        units = 0
        digest = hashlib.sha256()
        with sqlite3.connect(db.as_uri()+"?mode=ro", uri=True) as conn:
            for row in conn.execute("""SELECT text || tool_input || tool_output,session_id,
                         message_id,record_index,pointer,role,kind FROM units ORDER BY rowid"""):
                units += 1
                digest.update(dump(row).encode() + b"\n")
                text, sid, mid, _, _, _, kind = row
                i = int(mid[1:]) if mid else int(text.split()[0][-8:])
                if i >= count or row not in expected(host, i, chunk, width):
                    raise ValueError((host, i, "unexpected unit"))
                if kind == "tool_input":
                    inputs[i] += 1
                elif kind == "tool_output":
                    outputs[i] += 1
                else:
                    seen[i] += 1
            expected_counts = bytearray(width > 0 and host == "opencode" and i%4 == 1 for i in range(count))
            if inputs != expected_counts or outputs != expected_counts or seen != expected_counts.translate(
                    bytes([1, 0]) + bytes(254)):
                raise ValueError((host, "missing or duplicate units"))
            keys = conn.execute("SELECT count(*) FROM doc_keys").fetchone()[0]
            if keys != units:
                raise ValueError((host, keys, units))
        result[host] = dict(messages=count, units=units, keys=keys, tool_outputs=sum(outputs),
                            generation=db.name, units_sha256=digest.hexdigest(), samples=[])
        points = {0, count//2, count-1, 1, chunk-1, chunk, 1023, 1024}
        for i in sorted(x for x in points if 0 <= x < count):
            msg, sid, mid, record, pointer, role, kind = list(expected(host, i, chunk, width))[-1]
            req = dict(mode="exact", sources=[host], query=msg.split()[0])
            if kind == "tool_output":
                msg = "read\n{}\n" + output_text(i, width)
            search = invoke(root, exe, "memory_search", "--request", dump(req))
            hits = search["response"].get("results", [])
            ok = search["exit"] == 0 and len(hits) == 1
            sample = dict(i=i, search_s=search["elapsed"], hits=len(hits), expected_sha256=hashlib.sha256(msg.encode()).hexdigest())
            if ok:
                ref = hits[0]["ref"]
                locator = ref["locator"]
                read = invoke(root, exe, "memory_read", "--request",
                              dump(dict(ref=ref, context_before=0, context_after=0, max_bytes=65536)))
                data = read["response"]
                ok = (ref["source_id"] == host and locator["session_id"] == sid and
                      locator.get("record_index") == record and locator["pointer"] == pointer and
                      (not mid or locator.get("message_id", locator.get("session_message_id")) == mid) and
                      read["exit"] == 0 and data["ok"] and data.get("text") == msg and
                      data.get("range_sha256") == sample["expected_sha256"])
                sample.update(read_s=read["elapsed"], ref=ref, actual_sha256=data.get("range_sha256"))
            sample["ok"] = ok
            errors += int(not ok)
            result[host]["samples"].append(sample)
    report = root / ("verify-" + label + ".json")
    if report.exists():
        raise FileExistsError(report)
    save(report, dict(exe_sha256=checksum(exe), errors=errors, sources=result))
    print(report.name, "errors", errors)
    return int(bool(errors))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("action", choices=["generate", "index", "snapshot", "restore", "verify"])
    parser.add_argument("--exe", type=Path)
    parser.add_argument("--label", default="run")
    parser.add_argument("--archive", action="store_true")
    parser.add_argument("--source", choices=sorted(WEIGHTS))
    parser.add_argument("--rows", type=int, default=10000, help="Message count excluding log headers and extra tool projections")
    parser.add_argument("--chunk", type=int, default=512)
    parser.add_argument("--tool-bytes", type=int, default=0, help="Approximate tool output every fourth OpenCode record")
    parser.add_argument("--background", action="store_true")
    parser.add_argument("--rebuild", action="store_true")
    args = parser.parse_args()
    root = args.root.resolve()
    if args.action == "generate":
        if args.rows < 0 or args.rows > 99999999 or args.chunk <= 0 or args.tool_bytes < 0:
            parser.error("invalid fixture size")
        generate(root, args)
        return
    fixture = load(root / "fixture.json")
    if checksum(root / "recall.json") != fixture["config_sha256"]:
        parser.error("configuration changed")
    if not args.label.isalnum():
        parser.error("use an alphanumeric label")
    cache = root / "cache"
    snapshot = root / ("snapshot-" + args.label)
    if args.action == "snapshot":
        if not cache.is_dir():
            parser.error("cache missing")
        shutil.copytree(cache, snapshot)
        return
    if args.action == "restore":
        if not snapshot.is_dir() or not cache.is_dir():
            parser.error("snapshot missing")
        stamp = str(time.time_ns())
        staged = root / ("restore-" + stamp)
        shutil.copytree(snapshot, staged)
        previous = root / ("previous-" + stamp)
        cache.rename(previous)
        try:
            staged.rename(cache)
        except OSError:
            previous.rename(cache)
            raise
        return
    if not args.exe:
        parser.error("--exe required")
    exe = args.exe.resolve(strict=True)
    if args.action == "verify":
        sys.exit(verify(root, exe, fixture, args.label))
    if args.action == "index":
        report = root / ("index-" + args.label + ".json")
        if report.exists():
            parser.error("use a new label")
        flags = []
        if args.rebuild:
            flags.append("--rebuild")
        if args.background:
            flags.append("--background")
        result = invoke(root, exe, "index", *flags, trace=report.with_suffix(".jsonl"))
        result.update(background=args.background)
        result.update(exe_sha256=checksum(exe), rebuild=args.rebuild, end=time.time())
        save(report, result)
        print(result["elapsed"], result["response"].get("total_rows"), result["exit"])
        sys.exit(result["exit"])


if __name__ == "__main__":
    main()
