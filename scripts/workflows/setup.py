"""Preview or apply a local workflow installation and one optional binding.

Use a trusted directory writable only by maintainers, with no concurrent edits.
"""

import json
import os
from pathlib import Path
import re
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).absolute().parent))  # isolated Python (-I)
import workflow as wf


def snapshot(path):
    try:
        info = wf.local(path).stat()
    except FileNotFoundError:
        return None
    if not path.is_file() or info.st_size > 1_000_000:
        raise ValueError("invalid file")
    return path.read_bytes()


def publish(path, previous, content):
    """Prepare and verify a sibling file. Never overwrite a differing snapshot."""
    # Only one setup writer can check and replace this file at a time.
    staged = path.with_suffix(path.suffix + ".new")
    fd = os.open(staged, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    moved = False
    try:
        with os.fdopen(fd, "wb") as out:
            out.write(content)
            out.flush()
            os.fsync(out.fileno())
        if snapshot(staged) != content or snapshot(path) != previous:
            raise ValueError("changed during setup")
        if previous is None:
            os.link(staged, path)  # atomic, fails if another writer got there first
        else:
            if os.name == "nt":
                import ctypes
                # Preserve the target DACL. Flags zero makes ACL merge errors fatal.
                if not ctypes.windll.kernel32.ReplaceFileW(str(path), str(staged), None, 0, None, None):
                    raise ctypes.WinError()
            else:
                os.replace(staged, path)
            moved = True
    finally:
        if not moved:
            staged.unlink(missing_ok=True)
    if snapshot(path) != content:
        raise ValueError("verification failed")


def bind(data, project, method, remove, folder, *, planned=None):
    projects = data["projects"]
    if remove:
        # Match the reader's project selection without probing any project or method.
        matches = [name for name in projects if wf.absolute_key(Path(name)) == project]
        if len(matches) > 1:
            raise ValueError("ambiguous project")
        if not matches:
            return False
        key = matches[0]
        ids = projects[key]
        wf.check_ids(ids)
        if method not in ids:
            return False
        ids.remove(method)
        if not ids:
            del projects[key]
        return True

    roots = {}
    for key, entry in data["methods"].items():
        if not wf.METHOD.fullmatch(key):
            raise ValueError("invalid method id")
        wf.check_method(entry)
    for name, ids in projects.items():
        path = wf.absolute_key(Path(name))
        wf.check_ids(ids)
        if path in roots or path in folder.parents or path == folder or folder.parent in path.parents:
            raise ValueError("invalid or ambiguous binding")
        roots[path] = name
    if project is None:
        return False
    key = roots.get(project, str(project))
    ids = projects.get(key, [])
    entry = data["methods"][method]
    if not wf.checked_tools(project, entry["requires"], planned=planned):
        raise ValueError("method or tools unavailable")
    if method in ids:
        return False
    projects[key] = [*ids, method]
    return True


# The pilot predates installation receipts. Only these original bytes can migrate.
PILOT_READER = "37e83176c034bda41e96cefa1942f70cf126e6afd6460da458d7c2a15a4ef4d6"
PILOT_METHODS = {
    "iad-integration": "a802a7a97c6c368f35918a565cf438f8d431c707ddf31bca1c818b9bfaea7496",
    "ikb-evidence": "ce9cb83c507d2f7a46f8270f41dca6ea0f9af03fe945b1ce3c642f4794fb7f0f",
}


def encoded(data):
    return (json.dumps(data, ensure_ascii=False, indent=2, allow_nan=False) + "\n").encode()


def original_methods(receipt, installed, source):
    if receipt is None:
        allowed = {source, PILOT_READER}
        pins = PILOT_METHODS
    else:
        record = json.loads(receipt.decode(), object_pairs_hook=wf.unique)
        if (not isinstance(record, dict) or set(record) != {"reader", "methods"}
                or not isinstance(record["methods"], dict)
                or not re.fullmatch("[a-f0-9]{64}", record["reader"])
                or not all(wf.METHOD.fullmatch(k) and re.fullmatch("[a-f0-9]{64}", v)
                           for k, v in record["methods"].items())):
            raise ValueError("invalid receipt")
        allowed = {source, record["reader"]}
        pins = record["methods"]
    if installed is not None and wf.digest(installed) not in allowed:
        raise ValueError("unknown reader")
    return pins.copy()


def fingerprint(entry):
    return wf.digest(json.dumps(entry, sort_keys=True).encode())


def refresh(data, defaults, pins):
    """Track factory entries only. A missing tracked id remains withdrawn."""
    methods = data["methods"]
    bound = {key for ids in data["projects"].values() for key in ids}
    changed = False
    for key, original in list(pins.items()):
        if key not in methods or fingerprint(methods[key]) != original:
            continue
        if key not in defaults:
            del methods[key]
            changed = True
        elif methods[key] != defaults[key]:
            methods[key] = defaults[key]
            pins[key] = fingerprint(methods[key])
            changed = True
    for key, entry in defaults.items():
        if key not in pins and key not in methods and key not in bound:
            methods[key] = entry
            pins[key] = fingerprint(entry)
            changed = True
    return changed


def apply_updates(folder, updates, result):
    """Back up previous bytes before publication. Publish the receipt last."""
    folder.mkdir(mode=0o700, parents=True, exist_ok=True)
    if any(old is not None for _, old, _ in updates):
        backup = Path(tempfile.mkdtemp(prefix="backup-", dir=folder))
        result["backup"] = backup.name
        for path, old, _ in updates:
            if old is not None:
                publish(backup / path.name, None, old)
    completed = []
    try:
        for path, old, new in updates:
            publish(path, old, new)
            completed.append((path, old, new))
    except (OSError, ValueError, RuntimeError):
        for path, old, new in reversed(completed):
            if snapshot(path) != new:
                raise ValueError("changed during restore")
            if old is None:
                path.unlink()
            else:
                publish(path, new, old)
        raise


def setup(args, *, planned=None):
    if planned is not None and (args.apply or args.remove or not args.project):
        raise ValueError("planned tools are for binding previews only")
    wf.absolute_key(args.home)
    if args.project:
        # Removal addresses only a catalogue key. Never access an offline or reused root.
        wf.absolute_key(args.project)
    if (not wf.local(args.home).is_dir() or bool(args.project) != (args.method is not None)
            or (args.remove and not args.project)):
        raise ValueError("expected home and optional project/method pair")
    folder = wf.local(args.home / ".agent-memory/workflows")
    if args.project and (not wf.METHOD.fullmatch(args.method)
                         or args.project in folder.parents or folder.parent in args.project.parents
                         or (not args.remove and not wf.local(args.project).is_dir())):
        raise ValueError("invalid project or method")
    reader, catalog = folder / "workflow.py", folder / "catalog.json"
    receipt = folder / "receipt.json"
    prior = snapshot(catalog)
    updates = []
    if args.remove:
        if prior is None:
            raise ValueError("no catalogue")
        data = wf.parse_catalog(prior)
        changed = bind(data, args.project, args.method, True, folder)
    else:
        source = snapshot(wf.HERE / "workflow.py")
        installed = snapshot(reader)
        record = snapshot(receipt)
        if not source or (record is not None and prior is None):
            raise ValueError("missing source or managed catalogue")
        try:
            pins = original_methods(record, installed, wf.digest(source))
        except ValueError:
            return {"error": "reader_differs_back_up_existing_reader"}, 2
        if installed != source:
            updates.append((reader, installed, source))
        sample = wf.parse_catalog(snapshot(wf.HERE.parents[1] / "examples/workflows/catalog.json"))
        if sample["projects"]:
            raise ValueError("sample must be unbound")
        data = wf.parse_catalog(prior) if prior is not None else {"projects": {}, "methods": {}}
        if prior is None:
            pins.clear()
        changed = refresh(data, sample["methods"], pins)
        if bind(data, args.project, args.method, False, folder, planned=planned):
            changed = True
        stamp = encoded({"reader": wf.digest(source), "methods": pins})
    if changed or prior is None:
        content = encoded(data)
        if wf.parse_catalog(content) != data:
            raise ValueError("invalid catalogue")
        updates.append((catalog, prior, content))
    if not args.remove and stamp != record:
        updates.append((receipt, record, stamp))
    result = {"apply": args.apply, "changes": [path.name for path, _, _ in updates]}
    # The Suite previews binding before changing project files. Leave interrupted writes alone.
    if not args.apply and any(os.path.lexists(str(path) + ".new") for path, _, _ in updates):
        return {"error": "pending_update"}, 2
    if updates and args.apply:
        try:
            apply_updates(folder, updates, result)
        except (OSError, ValueError, RuntimeError):
            if "backup" in result:
                return {"error": "setup_failed_check_backup", "backup": result["backup"]}, 2
            return {"error": "unavailable"}, 2
    return result, 0


def main():
    parser = wf.Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--project", type=Path)
    parser.add_argument("--method")
    parser.add_argument("--remove", action="store_true")
    parser.add_argument("--apply", action="store_true")
    try:
        result, code = setup(parser.parse_args())
    except (OSError, KeyError, ValueError, AttributeError, TypeError, RuntimeError):
        result, code = {"error": "unavailable"}, 2
    print(json.dumps(result), file=sys.stderr if code else sys.stdout)
    return code


if __name__ == "__main__":
    sys.exit(main())
