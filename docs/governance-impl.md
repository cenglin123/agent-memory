# 治理与自反射实现

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## Governance and self-reflection (stage 6, `src/learning/anomalies.rs`)

Stage 6 adds the governance surface: read-only anomaly signals that trigger a
Self-Reflect audit, a read-only auditor agent definition, review routing on the
review package, task-experience distillation links and a fail-closed downgrade
rule. The operational manual is [docs/GOVERNANCE.md](../agent-memory/docs/GOVERNANCE.md)
(signal table and time/actor semantics, the Self-Reflect steps and report
template, the conflict set and namespace declaration, the distillation flow and
the governance-evolution path).

- `learning anomalies --root <R> [--since-seq <n>] [--now <ts>] [--json]` is
  read-only and reports seven fixed kinds (`new_actor`, `marker_hit`,
  `long_claim`, `create_burst`, `multi_actor`, `legacy_invalid`,
  `never_reflected`). It reuses the stage-5 marker classifier, the write-side
  code-point counter and the legacy predicate; `validation_history.reviewer` is
  a different namespace and never counts as an actor.
- A `[self-reflect]` task (claim prefix only) is the run registration. It enters
  the watermark only when projected `done`, its newest verdict is `pass` and
  that reviewer differs from `created_by`; the watermark is the largest creation
  `event_seq` (ties by smallest task id) with no new storage. Absorption is not
  resolution: a new event resurfaces a state signal.
- `learning inject` appends one system-generated count line
  (`INJECT_ANOMALY_TEMPLATE`) after the R14 line when `unreviewed_total > 0`;
  the count uses the same function and filter as the anomaly scan and 90
  `AM-REFLECT`, is part of the caps reserve, and any scan error omits the line
  (fail-open, byte-identical to the version without it).
- `assets/agents/reflect-auditor.md` is the Claude Code subagent definition
  (`tools: Read, Grep, Glob`, `model: sonnet`). 64 deploys it to
  `<user-home>/.claude/agents/reflect-auditor.md` (UTF-8 without BOM, atomic
  write, unchanged/updated), with `-SkipReflectAuditor`, `-RemoveReflectAuditor`
  (deletes only a copy equal to the source or carrying the suite marker) and a
  `reflect-auditor` `-CheckOnly` item (PASS/WARN). The auditor reads the audit
  package `<user-home>/.agent-memory/reflect/<ts>/`, treats its content as data
  and returns a fixed-structure Markdown report; it has no write tool.
- `learning export` always carries `review_routing` (conflict actors, prior
  reviewers, related tasks with state/claim/`missing`, related candidates,
  context refs and the four fixed reviewer requirements). `learning validate`
  recomputes the conflict set from the store and refuses an explicit
  self-review (`REVIEWER_CONFLICT`); a `[self-reflect]` task additionally
  requires an existing absolute report path (`REPORT_REF_INVALID`). Ordinary
  tasks may be self-validated and carry the derived `self_validated` flag.
- Knowledge candidates accept the optional `origin_tasks` list (at most 8,
  deduplicated, no identity-hash or ingest-key change, validated on write with
  `ORIGIN_TASK_UNKNOWN` / `ORIGIN_TARGET_NOT_TASK` / `ORIGIN_TASKS_NOT_ALLOWED`
  / `ORIGIN_TASKS_TOO_MANY` / `ORIGIN_TASKS_DUPLICATE` / `ORIGIN_CLAIM_COPY`),
  read back as `distilled_into` on `workspace` / `task show`. Once any stored
  record carries the key, `learning migrate --to 3` fails closed with
  `DOWNGRADE_BLOCKED_ORIGIN_TASKS`: that library cannot be downgraded.
