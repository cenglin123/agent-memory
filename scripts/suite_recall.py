#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""Offline local CLI for the suite-recall P1-P3 workflow.

Examples (all roots explicit; no HOME or user configuration is used):

    python scripts/suite_recall.py sync --input examples/suite-recall/input.json \
        --state-dir <temp-root>/state --learning-root <temp-root>/learning \
        --now 2026-12-16T00:00:00Z
    python scripts/suite_recall.py query --state-dir <temp-root>/state \
        --learning-root <temp-root>/learning --project atlas --explain
    python scripts/suite_recall.py serve --state-dir <temp-root>/state \
        --learning-root <temp-root>/learning --port 0
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

# Support both `python scripts/suite_recall.py` and importing as a package.
SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import suite_recall_engine as engine  # noqa: E402


class JsonArgumentParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:  # type: ignore[override]
        raise engine.ToolError("INVALID_USAGE", message, exit_code=2, http_status=400)


def add_common(parser: argparse.ArgumentParser, *, include_now: bool = False) -> None:
    parser.add_argument("--state-dir", required=True, help="explicit absolute derived-state directory")
    parser.add_argument("--learning-root", required=True, help="explicit absolute Learning root")
    parser.add_argument(
        "--learning-bin",
        default=None,
        help="agent-memory binary (default: <repo>/assets/dist/agent-memory/agent-memory.exe)",
    )
    if include_now:
        parser.add_argument("--now", default=None, help="RFC3339 evaluation time for deterministic runs")


def build_parser() -> JsonArgumentParser:
    parser = JsonArgumentParser(
        prog="suite_recall.py",
        description="Offline suite-recall P1-P3 workflow (stdlib-only; explicit roots).",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    sync = sub.add_parser("sync", help="validate input, extract, ingest via Learning, rebuild derived state")
    sync.add_argument("--input", required=True, help="versioned suite-recall.input v1 JSON file")
    add_common(sync, include_now=True)

    query = sub.add_parser("query", help="query/explain derived candidates by project/source/status/conflict")
    add_common(query, include_now=True)
    query.add_argument("--project", default=None)
    query.add_argument("--status", default=None)
    query.add_argument("--source", default=None)
    query.add_argument("--conflict", default=None)
    query.add_argument("--explain", action="store_true")

    explain = sub.add_parser("explain", help="explain one candidate's source, status and conflicts")
    add_common(explain, include_now=True)
    explain.add_argument("--candidate-id", required=True)

    review = sub.add_parser("review", help="persist a review decision; reject/defer/clear use Learning qualify")
    add_common(review, include_now=True)
    review.add_argument("--candidate-id", required=True)
    review.add_argument("--action", required=True, choices=["approve", "reject", "defer", "clear"])
    review.add_argument("--actor", required=True)
    review.add_argument("--reason", default="")
    review.add_argument("--counterexample", default="")
    review.add_argument("--owner", default="")
    review.add_argument("--trigger", default="")

    profile = sub.add_parser("profile", help="explicitly enable, view, correct or withdraw the optional profile")
    profile_sub = profile.add_subparsers(dest="profile_command", required=True)

    p_show = profile_sub.add_parser("show", help="show the profile (disabled by default)")
    add_common(p_show, include_now=True)
    p_show.add_argument("--project", default=None)

    for action in ("enable", "disable"):
        p_toggle = profile_sub.add_parser(action, help=f"{action} the optional profile explicitly")
        add_common(p_toggle, include_now=True)
        p_toggle.add_argument("--actor", required=True)
        p_toggle.add_argument("--reason", required=True)

    p_correct = profile_sub.add_parser("correct", help="correct an approved explicit preference item")
    add_common(p_correct, include_now=True)
    p_correct.add_argument("--candidate-id", required=True)
    p_correct.add_argument("--claim", required=True)
    p_correct.add_argument("--actor", required=True)
    p_correct.add_argument("--reason", required=True)

    p_withdraw = profile_sub.add_parser("withdraw", help="withdraw one approved preference from the profile")
    add_common(p_withdraw, include_now=True)
    p_withdraw.add_argument("--candidate-id", required=True)
    p_withdraw.add_argument("--actor", required=True)
    p_withdraw.add_argument("--reason", required=True)

    serve = sub.add_parser("serve", help="run the local loopback management interface")
    add_common(serve, include_now=True)
    serve.add_argument("--port", type=int, default=0, help="loopback port (0 selects a free port)")
    return parser


def dispatch(args: argparse.Namespace) -> dict:
    if args.command == "sync":
        return engine.sync_input(
            Path(args.input), args.state_dir, args.learning_root,
            args.learning_bin, now=args.now,
        )
    if args.command == "query":
        return engine.query_view(
            args.state_dir, args.learning_root, args.learning_bin,
            project_id=args.project, status=args.status, source=args.source,
            conflict=args.conflict, explain=args.explain, now=args.now,
        )
    if args.command == "explain":
        return engine.explain_candidate(
            args.state_dir, args.learning_root, args.learning_bin,
            args.candidate_id, now=args.now,
        )
    if args.command == "review":
        return engine.review_candidate(
            args.state_dir, args.learning_root, args.learning_bin,
            candidate_id=args.candidate_id, action=args.action, actor=args.actor,
            reason=args.reason, counterexample=args.counterexample,
            owner=args.owner, trigger=args.trigger, now=args.now,
        )
    if args.command == "profile":
        sub = args.profile_command
        if sub == "show":
            return engine.get_profile(
                args.state_dir, args.learning_root, args.learning_bin,
                project_id=args.project, now=args.now,
            )
        if sub in ("enable", "disable"):
            profile, duplicate = engine.profile_control(
                args.state_dir, args.learning_root, args.learning_bin,
                action=sub, actor=args.actor, reason=args.reason, now=args.now,
            )
            profile["duplicate"] = duplicate
            return profile
        if sub == "correct":
            profile, duplicate = engine.correct_profile_item(
                args.state_dir, args.learning_root, args.learning_bin,
                candidate_id=args.candidate_id, claim=args.claim, actor=args.actor,
                reason=args.reason, now=args.now,
            )
            profile["duplicate"] = duplicate
            return profile
        if sub == "withdraw":
            profile, duplicate = engine.withdraw_profile_item(
                args.state_dir, args.learning_root, args.learning_bin,
                candidate_id=args.candidate_id, actor=args.actor, reason=args.reason,
                now=args.now,
            )
            profile["duplicate"] = duplicate
            return profile
        raise engine.ToolError("INVALID_USAGE", f"unknown profile command {sub!r}")
    if args.command == "serve":
        if not (0 <= args.port <= 65535):
            raise engine.ToolError("INVALID_USAGE", "--port must be between 0 and 65535")
        import suite_recall_ui as ui
        ui.serve(
            state_dir=args.state_dir, learning_root=args.learning_root,
            learning_bin=args.learning_bin, port=args.port, now=args.now,
        )
        return {}
    raise engine.ToolError("INVALID_USAGE", f"unknown command {args.command!r}")


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8")
        except (AttributeError, ValueError):
            pass
    try:
        parser = build_parser()
        args = parser.parse_args(argv)
        result = dispatch(args)
        if args.command != "serve":
            print(json.dumps(result, ensure_ascii=False, indent=2))
        return 0
    except engine.ToolError as exc:
        print(json.dumps(exc.payload(), ensure_ascii=False), file=sys.stderr)
        return int(exc.exit_code)
    except KeyboardInterrupt:
        return 0
    except Exception as exc:  # fail closed, machine-readable
        err = engine.ToolError(
            "INTERNAL_ERROR", f"{type(exc).__name__}: {exc}", exit_code=3, http_status=500
        )
        print(json.dumps(err.payload(), ensure_ascii=False), file=sys.stderr)
        return 3


if __name__ == "__main__":
    raise SystemExit(main())
