"""Check tracked additions without printing their contents or scanning old history."""
from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
RULES = {
    "personal home path": re.compile(
        r"(?i)(?:[a-z]:[\\/]+users[\\/]+|(?<![\w:])/(?:home|users)/)"
        r"(?!<[^>]*>|\$|%|\{)[^\s/\\<>\"'{}]+"
    ),
    "private key": re.compile(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----"),
    "credential": re.compile(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}"
        r"|sk-(?:proj-)?[A-Za-z0-9_-]{28,})\b"
        r"|(?i:\b(?:https?|postgres(?:ql)?|mysql)://[^\s/:@]+:[^\s/@]+@)"
    ),
}


def findings(patch: str) -> list[str]:
    """Parse unified hunks, including source lines that themselves start with ++."""
    result = []
    path = None
    lineno = 0
    for line in patch.split("\n"):
        if line.startswith("diff --git "):
            path = None
            lineno = 0
        elif line.startswith("+++ ") and not lineno:
            path = line[4:].removeprefix("b/").rstrip("\t")
        elif line.startswith("@@ "):
            hunk = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)", line)
            if not hunk:
                raise ValueError("unrecognized Git hunk header")
            lineno = int(hunk.group(1))
        elif path and lineno and line.startswith(("+", " ")):
            if line.startswith("+"):
                for label, pattern in RULES.items():
                    if pattern.search(line[1:]):
                        result.append(f"{path}:{lineno} {label}")
            lineno += 1
    return result


def check(root: Path, base: str = "") -> list[str]:
    """CI compares the event base to HEAD. Locally inspect index and tracked edits."""
    if not (root / ".git").exists():
        if base or os.getenv("GITHUB_ACTIONS"):
            raise ValueError("Git checkout required")
        return []
    if base and not re.fullmatch("[a-fA-F0-9]{40}|[a-fA-F0-9]{64}", base):
        raise ValueError("expected a Git commit ID")
    if not base and os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch" and root == ROOT:
        # Manual verification checks the commit on which the workflow was started.
        parents = subprocess.check_output(
            ["git", "rev-list", "--parents", "-n1", "HEAD"], cwd=root,
        ).split()
        base = parents[1].decode() if len(parents) > 1 else "0" * 40
    if base and not base.strip("0"):
        # A first push can contain more than one commit.
        base = subprocess.check_output(
            ["git", "hash-object", "-t", "tree", "--stdin"], input=b"", cwd=root,
        ).decode().strip()
    ranges = [(base, "HEAD")] if base else [("--cached",), ("HEAD",)]
    problems = set()
    for args in ranges:
        patch = subprocess.check_output(
            ["git", "-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff",
             "--no-textconv", "--unified=0", "--no-renames", *args, "--"],
            cwd=root,
        )
        problems.update(findings(patch.decode("utf-8", "replace")))
    return sorted(problems)


if __name__ == "__main__":
    errors = check(ROOT, os.environ.get("AM_DIFF_BASE", ""))
    for problem in errors:
        print(problem, file=sys.stderr)
    sys.exit(bool(errors))
