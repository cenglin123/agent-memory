"""Read an operator-selected local workflow catalogue. Never run project code."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys


HERE = Path(__file__).absolute().parent
AM = (HERE.parent.parent / "assets/dist/agent-memory/agent-memory.exe"
      if HERE.parts[-2:] == ("scripts", "workflows")
      else HERE.parent / "bin/agent-memory.exe")
METHOD = re.compile(r"[a-z0-9][a-z0-9_-]{0,63}")
# This Windows binary can repair missing Learning indexes during export.
WRITABLE_EXPORT = "66e01e8e0be08eca8e27e3f4ae372c23ef1481db4e27b90826b6d32a0440cdb7"


class Parser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, '{"error":"invalid_arguments"}\n')


def absolute_key(path):
    """Check the spelling only. A revoked project may be offline."""
    if not path.is_absolute() or ".." in path.parts or "\0" in str(path):
        raise ValueError("absolute local path required")
    if os.name == "nt":
        if not re.fullmatch("[a-zA-Z]:", path.drive):
            raise ValueError("local drive required")
        for name in path.parts[1:]:
            device = name.partition(".")[0].rstrip().upper()
            if (name.endswith((" ", ".")) or re.search(r'[\x00-\x1f:*?"<>|]', name)
                    or device in {"CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"}
                    or re.fullmatch(r"(COM|LPT)[0-9¹²³]", device)):
                raise ValueError("ambiguous path")
    return path


def local(path):
    """Check each ancestor before touching descendants or resolving aliases."""
    absolute_key(path)
    if os.name == "nt":
        from ctypes import windll
        if windll.kernel32.GetDriveTypeW(path.anchor) not in (2, 3, 5, 6):
            raise ValueError("local volume required")
    for part in (*reversed(path.parents), path):
        try:
            info = part.lstat()
        except FileNotFoundError:
            break
        if (stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0)
                & stat.FILE_ATTRIBUTE_REPARSE_POINT
                or (part == path and stat.S_ISREG(info.st_mode) and info.st_nlink != 1)):
            raise ValueError("linked path")
        if part == path and path.resolve(strict=True) != path:
            raise ValueError("aliased path")
    return path


def digest(data):
    return hashlib.sha256(data).hexdigest()


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate key")
    return result


def approved_guide(method, project):
    """Only the trusted catalogue can select a revision. Learning can veto it."""
    if "candidate" not in method:
        return method["guide"], method["source"]
    link = method["candidate"]
    if set(link) != {"id", "root", "approval"} or set(link["approval"]) != {
            "ref", "revision", "sha256", "qualification_seq", "export_sha256"}:
        raise ValueError("invalid approval")
    cid, approval = link["id"], link["approval"]
    learning = absolute_key(Path(link["root"]))
    if (not re.fullmatch(r"cand_[a-f0-9]{32}", cid) or project in AM.parents
            or project == learning or project in learning.parents or learning in project.parents
            or not isinstance(approval["ref"], str) or not approval["ref"].strip()
            or not local(AM).is_file() or AM.stat().st_size > 200_000_000):
        raise ValueError("invalid Learning reference")
    # A maintainer must independently verify this exact read-only build.
    pin = approval["export_sha256"]
    if (pin == WRITABLE_EXPORT or not re.fullmatch(r"[a-f0-9]{64}", pin)
            or digest(AM.read_bytes()) != pin or not local(learning / "learning.db").is_file()):
        raise ValueError("unverified Learning export")
    for name in ("learning.db-wal", "learning.db-shm", "learning.db-journal"):
        try:
            info = local(learning / name).lstat()
        except FileNotFoundError:
            continue
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("invalid database sidecar")
    # One snapshot includes the candidate, gate and latest qualification.
    run = subprocess.run([AM, "learning", "export", "--root", learning, "--candidate-id", cid],
                         capture_output=True, check=True, timeout=4, cwd=AM.parent)
    package = json.loads(run.stdout)
    entry, gate = package["candidate"], package["target_report"]
    guide = entry["claim"]
    qualification = package["qualification"]
    seq = 0 if qualification["state"] == "open" else qualification["latest"]["seq"]
    # Eligibility alone is insufficient. A withdrawal (cleared) also needs a new decision.
    if not (qualification["state"] in {"open", "cleared"}
            and gate["ok"] is True and gate["verdict"] == "ready_for_approval"
            and entry["target_kind"] == gate["target_kind"] == "workflow"
            and entry["candidate_id"] == gate["candidate_id"] == cid
            and type(approval["qualification_seq"]) is int and approval["qualification_seq"] == seq
            and type(approval["revision"]) is int
            and entry["revision"] == approval["revision"]
            and digest(guide.encode()) == approval["sha256"]
            and all(v["verdict"] == "pass" for v in package["validation"])):
        raise ValueError("not eligible")
    return guide, {"candidate": cid, "revision": entry["revision"], "review": approval["ref"]}


def check_method(method):
    if set(method) not in ({"title", "requires", "guide", "source"},
                           {"title", "requires", "candidate"}):
        raise ValueError("ambiguous or unknown method fields")
    title = method["title"]
    if not isinstance(title, str) or not 0 < len(title.strip()) <= 100 or not title.isprintable():
        raise ValueError("invalid title")
    if "candidate" not in method:
        if any(not isinstance(method[k], str) or not method[k].strip() for k in ("guide", "source")):
            raise ValueError("invalid content")
        if len(method["guide"]) > 2400:
            raise ValueError("oversized guide")
    pins = method["requires"]
    if not isinstance(pins, dict) or not pins:
        raise ValueError("missing tools")
    for name, expected in pins.items():
        allowed = expected if isinstance(expected, list) else [expected]
        if (not re.fullmatch(r"(?:\.meta/)?scripts/[a-zA-Z0-9_.-]+\.py", name)
                or not allowed or not all(re.fullmatch(r"[a-f0-9]{64}", h) for h in allowed)):
            raise ValueError("invalid tool or digest")


def checked_tools(project, pins, *, planned=None):
    """A reviewed script may also be checked out with Windows line endings."""
    actual = {}
    for name, expected in pins.items():
        path = local(project / name)
        if planned is not None and Path(name) in planned:
            raw = planned[Path(name)]
            if not isinstance(raw, bytes) or len(raw) > 2_000_000:
                return None
        else:
            if not path.is_file() or path.stat().st_size > 2_000_000:
                return None
            raw = path.read_bytes()
        allowed = expected if isinstance(expected, list) else [expected]
        actual[name] = digest(raw)
        if actual[name] not in allowed and digest(raw.replace(b"\r\n", b"\n")) not in allowed:
            return None
    return actual


def parse_catalog(raw):
    if len(raw) > 1_000_000:
        raise ValueError("oversized catalogue")
    data = json.loads(raw.decode("utf-8-sig"), object_pairs_hook=unique)
    if (not isinstance(data, dict) or set(data) != {"projects", "methods"}
            or not all(isinstance(v, dict) for v in data.values())):
        raise ValueError("unexpected catalogue structure")
    return data


def query(catalog, project, ref=None, *, show=None):
    absolute_key(catalog)
    if (not local(project).is_dir() or project in HERE.parents or project == HERE
            or project in local(catalog).parents or not catalog.is_file()
            or catalog.stat().st_size > 1_000_000):
        raise ValueError("expected project directory and external catalogue")
    return select(parse_catalog(catalog.read_bytes()), project, ref, show=show)


def check_ids(ids):
    if (not isinstance(ids, list) or not all(METHOD.fullmatch(k) for k in ids)
            or len(set(ids)) != len(ids)):
        raise ValueError("invalid project binding")


def select(data, project, ref=None, *, show=None):
    if show is not None and (not METHOD.fullmatch(show) or ref is not None):
        raise ValueError("expected one workflow id")
    # Keys are physical project roots, never inherited by children.
    matches = [ids for root, ids in data["projects"].items() if absolute_key(Path(root)) == project]
    if len(matches) > 1:
        raise ValueError("ambiguous project")
    ids = matches[0] if matches else []
    check_ids(ids)
    found, unavailable = [], []
    for key in ids:
        if show is not None and show != key:
            continue
        if ref is not None and ref.partition("@")[0] != key:
            continue
        try:
            method = data["methods"][key]
            check_method(method)
            tools = checked_tools(project, method["requires"])
            if not tools:
                unavailable.append({"id": key, "reason": "tool_mismatch"})
                continue
            guide, source = approved_guide(method, project)
            if not isinstance(guide, str) or not guide.strip() or len(guide) > 2400:
                raise ValueError("invalid guide")
            # A new version, tool pin, project or method invalidates an old selection.
            version = digest(json.dumps([os.path.normcase(project), key, method, tools], sort_keys=True).encode())
            item = {"title": method["title"], "ref": key + "@" + version}
            if show is not None or ref == item["ref"]:
                return {**item, "guide": guide, "source": source, "advisory_only": True}
            if ref is None:
                found.append(item)
        except (KeyError, ValueError, OSError, TypeError, AttributeError, subprocess.SubprocessError):
            unavailable.append({"id": key, "reason": "unavailable"})
    if ref is not None or show is not None:
        raise ValueError("not available")
    return {"methods": found, "unavailable": unavailable}


def main():
    parser = Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--catalog", default=HERE / "catalog.json", type=Path, help="trusted absolute JSON path")
    parser.add_argument("--project", type=Path)
    sub = parser.add_subparsers(dest="action", required=True)
    sub.add_parser("list", help="list applicable titles without their instructions")
    sub.add_parser("read", help="recheck and read one advisory method").add_argument("ref")
    show = sub.add_parser("show", help="open one current advisory method by id", allow_abbrev=False)
    show.add_argument("show")
    show.add_argument("--brief", action="store_true", help="print only the advisory text")
    args = parser.parse_args()
    try:
        local(Path(__file__).absolute())
        result = query(args.catalog, args.project or Path.cwd(), getattr(args, "ref", None),
                       show=getattr(args, "show", None))
        if getattr(args, "brief", False):
            print(result["guide"])
        else:
            print(json.dumps(result, ensure_ascii=False))
    except (OSError, KeyError, TypeError, ValueError, AttributeError, RuntimeError):
        # Never echo catalogue data, private paths, or Learning output on failure.
        print('{"error":"unavailable"}', file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
