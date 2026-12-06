# Grounding 与检索交叉校验

> 迁移自 `agent-memory/README.md`；正文保持原语义。
> 导航：[docs/overview.md](overview.md) · [docs/STRUCTURE.md](STRUCTURE.md) · [项目 README](../README.md)

## Derived-text grounding and statement conflicts (stage 7 §B, `src/grounding/`)

`audit-grounding` checks whether the mechanically extractable key items of a
*derived* text really occur in the original text it claims to summarize, and
optionally pairs contradictory user statements about the same identifier. It is
strictly read-only (no knowledge-base write, no learning write, no archive
write, no model call) and warn-only: it is not wired into a hook or a gate.

```
agent-memory audit-grounding [--kb-summaries <vault-root>] \
    [--learning-root <absolute-learning-root> \
     [--archive <absolute-archive-root> --domain <access-domain>]] \
    [--conflicts --config <recall.json> [--since <rfc3339>]] \
    [--json] [--limit <n>] [--sample <n> --seed <n>] [--out <file>]
```

Exit codes: `0` every checked item is grounded, `1` at least one ungrounded
item, `2` usage or runtime error (fail closed). At least one input is required.

### Input pairs

- `--kb-summaries <vault-root>`: every `.meta/summaries/**/*.md` body against
  the original file named by its frontmatter `source` (vault-relative). A
  `source` that is absolute or contains `..` is `skipped: path_escape`; a
  non-text original (`.docx`, `.pdf`, …) is `skipped: binary_source`; a missing
  original is `skipped: source_missing`; a missing `source` field is
  `skipped: summary_invalid`.
- `--learning-root <R>` with an explicit `--archive <abs> --domain <d>`: each
  knowledge candidate's `claim` against the read-back text of all its
  `evidence[].ref`s (the gate-v1 shape `archive-record:<64 lowercase hex>` and
  the same fingerprint check; `contradicting_evidence` is not a grounding
  source). Without an archive the whole class is
  `skipped: archive_not_supplied`; an unreadable ref is
  `skipped: ref_unreadable`. `applicability` is a generalization condition, not
  a restatement of evidence: its items are counted separately
  (`applicability_checked` / `applicability_ungrounded`) and never change the
  exit code.

### Key items and equivalence

Version 1 extracts only mechanically decidable items: dates (`2026-11-07`,
`2026-11-7`, `2026年11月7日`, `2026/11/07`, a bare `2024年`, and a year-less
`9月22日`), versions (`v0.3`), numbers (with an optional unit, `16 MiB`) and
ASCII identifiers of at least three characters containing a digit, `_`, `-`,
`.` or an internal capital (`memory_recent`, `GLM-5.3`). CJK proper nouns are
not extracted (they need a lexicon; open item).

A number's **numeric core** is matched: one trailing `%`/`‰` or Chinese
quantity/unit word (`个`, `项`, `条`, `篇`, `名`, `位`, `人`, `次`, `元`, `万`,
`亿`, `倍`, `年`, `月`, `日`, `号`, …) is dropped, so 「约385个样本」 is grounded
by an original that only says `385`. A Latin unit stays part of the item
(`16 MiB`, `285MB`), so a rounded rewrite such as `285MB` versus `285.52 MB`
remains a real ungrounded item. `万`/`亿` additionally keep the full magnitude
spelling; when only the core matches, the item is disclosed in the
`unit_dropped` counter. A small integer (≤ 20) plus a counting quantifier
(`个`, `项`, `条`, `类`, `点`, `步`, `种`, `方面`) is the summary author's own
count (`指出了5个问题`): it is reported as `count_checked` /
`count_ungrounded` with its own `count_items[]` and never affects the exit
code. A bare `YYYY年` is equivalent to any date spelling containing that year;
`9月22日` is equivalent to `9.22`, `9/22`, `9-22` and `09-22`.

Extraction runs on an NFKC projection with an offset map back to the original
bytes, so full-width spellings and superscripts are the same item
(`E=mc²` → `mc2`). Matching is a substring test on the **single §A normalizer**
(`learning::qualify::normalize_for_rejection`: NFKC, drop
whitespace/punctuation/symbols, ASCII lower-case) applied to both sides.
Equivalence classes are produced by generating accepted spellings before that
normalization: the date forms plus the digit-only form, thousands separators
(`1,129` = `1129`), case and full/half width. There is no semantic matching and
no approximate matching in the decision.

### Report, correction report and body ratio

The JSON report carries `pairs_checked`, `pairs_ungrounded`, `items_checked`,
`items_ungrounded`, `count_checked`, `count_ungrounded`, `unit_dropped`,
`applicability_checked`, `applicability_ungrounded`,
`skipped{reason: count}`, `elapsed_ms` and per pair the ungrounded items with
their byte `offset`, 1-based `line` and a short `context`. Each ungrounded item
also carries `candidates[]`: the nearest key items of the source text ranked by
character 3-gram Jaccard similarity (`learning::qualify::jaccard_similarity`);
the same rows are repeated in the top-level `corrections[]`. This is the
read-only correction report: nothing rewrites the derived text. Count-class
items are listed in the pair's `count_items[]`, never in `ungrounded[]` and
never in `corrections[]`.

`body_ratio[]` gives, per input class, the pair count, total derived bytes,
total source bytes, their ratio and `single_over_source` (pairs whose derived
text is longer than the original). It only discloses; there is no threshold.

`--sample <n> --seed <s>` selects a deterministic subset (same seed and same
pair set select the same pairs, reported in `sample`), `--limit <n>` then caps
the checked pairs. `--out <file>` writes the whole report through a sibling
temporary file and one rename (atomic, overwrite-style); without `--out` the
report only goes to stdout. `--json` is accepted for CLI parity; the report has
exactly one format.

### Old-vs-new statement conflicts

`--conflicts --config <recall.json> [--since <rfc3339>]` reads **user** text
units (`role = 'user'`, `kind = 'text'`, `session_kind = 'interactive'`) of the
existing live full-text indexes, including archive-fallback rows
(`origin = 'archive'`) built from committed evidence. Assistant/tool channels,
worker sessions (dispatched subagent prompts are recorded as user text there)
and the agent-written compaction summaries are never re-introduced (the
projector already excludes the latter). Each source reports `rows_examined`
(bounded at 50 000, newest first) and `truncated`.

Only concrete-object identifiers are anchors: they must contain a digit, `:` or
`@` (`qwen3.5:9b`, `deepseek-v4-flash`, `gpt-5.5`, `user@host`). Plain words
(`Glob`, `Read`, `Users`, `Only`, `API`), all-uppercase abbreviations (`SDS`,
`UNCERTAIN`, and model tokens such as `GLM-5.3`) and file names (`*.py`,
`*.md`) are not anchors.

Polarity is bound to the identifier: a usage verb must end within six
characters before the anchor in the same clause. Affirmative verbs are `用`,
`使用`, `改用`, `采用`, `选用`, `默认用`, `换成`, `use`, `switch to`; prohibitions
are `不要用`, `不要使用`, `不用`, `不使用`, `不得使用`, `别用`, `禁止使用`,
`停止使用`, `不再使用`, `don't use`, `stop using`. `不要改 X` / `不要读 X`
therefore carry no polarity, and a `不要` elsewhere in the paragraph does not
pair.

Each identifier yields **one** group: its newest affirmative and newest
negative occurrence (different times; a same-turn self-correction is skipped),
plus `affirmative_count` / `negative_count`. Each side carries the readable
`ref`, `hit_id`, snippet, time, session, session kind and `origin`; both refs
read back through `memory_read`. Groups are ordered by the newest side's time,
descending. **The command decides nothing and writes nothing.**

Six exclusion classes are rules, each covered by a synthetic positive and
negative test: `negated_question` (`要不要…？`), `question` (including
no-question-mark forms such as `是不是` / `能不能`), `conditional` (`如果`,
`要是`, `……的话`, `if`), `example` (`比如`, `例如`, `for example`),
`quotation` (quoted spans and `>` lines) and `third_party` (`他说`, `某某：`).
Counts are disclosed in `conflict_excluded`.

### Daily signal and tests

The scheduled refresh wrapper runs
`agent-memory audit-grounding --kb-summaries <vault> --conflicts --config
<recall.json> --out <user-home>/.agent-memory/logs/grounding-last.json` (same
overwrite-style derived-report location as `index-last.json`) at most once per
local day, after capture/index; the wrapper's `index-last.json` gains a
metadata-only `grounding` section (status, exit code, duration). The stage is
on by default with `-IndexSchedule` / `-CaptureSchedule` and is disabled with
`-SkipGroundingDaily`. `90-audit.ps1` grades `AM-GROUND` from that file and
never runs the scan itself. A missing file is "no signal" (PASS, says the check
has not run); `pairs_ungrounded > 0` or a non-empty `conflicts[]` is WARN; an
unreadable report is WARN; a report whose file has not been refreshed for more
than 48 hours is WARN (the daily job may not be running).

`src/grounding/{extract,conflicts}.rs` and `src/grounding/mod.rs` carry unit
tests; `tests/audit_grounding.rs` covers exit codes and locations, date /
thousands / full-width / superscript equivalence, Chinese-unit stripping,
`count` disclosure, year-only and month-day equivalence, rounding and
abbreviation findings, skipped classes, body ratio, corrections, sampling
reproducibility, atomic `--out`, byte-identical inputs, the conflict positive
case with six exclusion classes, the interactive-session and anchor gates,
per-identifier convergence with counts, and `memory_read` readback;
`assets/scripts/test-ground-audit.ps1` covers the `AM-GROUND` grading.

## Unified retrieval cross-check (stage 7 §C, `eval-recall`)

`agent-memory eval-recall` measures the **unified** search entry — the same
`SearchRequest` + `memory_search` implementation every host calls — against a
JSONL question set. It does not rebuild an index, write the learning store or
write the knowledge base. The only writes are the explicit `--out` report
(atomic, overwrite-style, through a sibling temporary file and one rename) and
the pause marker held for the duration of the run (removed by its guard, see
below).

```
agent-memory eval-recall --config <recall.json> --queries <jsonl> \
    [--repeat <n>] [--against <prior-report.json>] \
    [--groups <sessions,kb,all>] [--json] [--out <file>]
```

Exit codes: `0` the run completed; `2` usage error, invalid question set, a
runtime failure, or `corpus_changed` (the comparison is refused). `--json` is
accepted for CLI parity; the report has exactly one format.

### Question set

One JSON object per line; blank lines are ignored.

```json
{"id": "s6-quote", "query": "needle-recall-001", "mode": "exact",
 "sources": ["oc"], "session_id": "ses_…", "kind": "single_session_quote",
 "gold": [{"source_id": "oc", "session_id": "ses_…", "snippet": "needle-recall-001"}],
 "negative": false, "rewrite_of": "s6-natural"}
```

- `kind` is one of `single_session_quote`, `cross_session_fact`,
  `kb_multi_doc` (the metrics are reported per kind).
- `mode` / `sources` / `session_id` are optional request fields. `sources` is
  intersected with the run group; a question that names no source of the group
  is recorded as `unavailable` for that group and excluded from its metrics.
- `gold` identifies the expected result: `source_id` plus `rel_path` and/or
  `session_id` (at least one is required; `source_id` alone is not an
  identity). When `snippet` is given, the returned snippet must contain it
  after NFKC + whitespace removal + ASCII lower-case.
- A negative question (`negative: true`) must not carry gold and passes only
  when the result list is empty.
- `rewrite_of` names another question with the same intent (the natural-language
  form and the identifier/`exact` form). The report compares their hit and rank
  per group; the `exact` side is reported as `identifier` when exactly one side
  is `exact`.
- Validation is line-by-line and all-or-nothing: unknown fields, unknown
  `kind`/`mode`, missing required fields, bad JSON, duplicate ids, an unknown
  `rewrite_of` target and an empty set are reported with their 1-based line
  numbers and the run is refused (exit `2`, nothing measured).

The real question set contains real content and is **not** part of the suite;
keep it at `<user-home>/.agent-memory/eval/queries.jsonl`. The suite ships a
synthetic sample at `agent-memory/tests/fixtures/eval/queries.sample.jsonl`
with its own synthetic Codex home and knowledge base (`manifest.json` describes
the source ids `sessions` and `kb`).

### Judging and metrics

Each question is answered by `SearchRequest::parse` + `memory_search_with`
(the same call `memory_search` makes) with `limit = 10`. A hit is the first of
the returned top-10 results that matches any gold item (`source_id` equality
plus the `session_id` / `rel_path` identity and the optional normalized snippet
containment). The report carries only ids, metrics, ranks and refs — never
retrieved text.

Per group and per `kind` the report gives `hit_at_1`, `hit_at_5`, `hit_at_10`,
`mrr` (mean reciprocal rank over positive questions), `negative_empty_rate`
(over negative questions), `source_status_entries`, `source_status_non_ok`,
`source_status_non_ok_ratio`, `errors`, `latency_ms_p50`, `latency_ms_p95`,
`positives`, `negatives`, `unavailable`. A rate with a zero denominator is
`0.0`. Latency is wall-clock per question (nearest-rank percentiles).

### Source groups (control table)

`--groups` (default all three) runs the same questions three ways by setting
the request `sources` field only — the configuration is never modified:

- `sessions`: enabled `opencode` / `codex` / `claude_code` / `workbuddy` / `dsh` / `archive`
  sources;
- `kb`: enabled `kb` sources;
- `all`: every enabled source.

A group with no matching source is `skipped_no_sources` (no metrics). With at
least two groups the report adds `comparison`: per-group rows with the metrics
and `delta_vs_baseline` against `all` (or the first group), plus the same table
per `kind`, so "does the knowledge base help this question class" is read
directly.

### Freezing and the corpus fingerprint

`eval-recall` calls the KB provider with `--decay 1.0,1.0,1.0` appended to the
`ask.py` invocation (an internal provider option, **not** part of the request
contract; ordinary `memory_search` never sends it), so the knowledge base's
wall-clock time decay does not move between runs.

Before and after the run the tool fingerprints every enabled source:

| source | fingerprint | judged |
|---|---|---|
| opencode / codex / claude_code / workbuddy / dsh / device | `coverage.indexed_at` + row count | yes (needs a readable index; otherwise `unavailable`) |
| archive | derived search generation (`derived/state.json`: highest generation + status) | yes |
| kb | none (no built-in fingerprint) | no, disclosed as `untracked` |

Any tracked source that changes during the run sets `corpus_changed` and exits
`2` (the metrics are still printed, but the run is not a valid comparison). With
`--against`, the prior report's end-of-run fingerprints are compared with this
run's starting fingerprints for the same reason: a corpus change between the
two runs refuses the comparison (`corpus_changed_reason` contains `against`).

### Pausing the index refresh

A long run would otherwise race the scheduled refresh (`capture-all` → `index`):
a rebuild during measurement changes `coverage.indexed_at`/`rows` and the
corpus fingerprint correctly reports `corpus_changed`. The cooperative marker
prevents that:

- Before the first question, `eval-recall` creates
  `<cache_root>/locks/eval-pause.lock` exclusively (`create_new`, content
  `pid=… acquired_at_unix_ms=…`, the same shape as the archive named locks).
  The guard's `Drop` removes it — including error paths and early returns.
- If the marker already exists and is not expired, the second run is refused
  with `EVAL_IN_PROGRESS` (exit `2`); two evaluations never overlap. A marker
  older than six hours (or unparseable) is residue: it is replaced and the
  report's `notes` discloses `stale_eval_pause`.
- `agent-memory index` (`--source` or the full run) sees an unexpired marker
  and skips every indexable source: exit `0`, `status:
  "skipped_eval_in_progress"`, `reason: "eval_in_progress"`, no index bytes
  written; the next refresh cycle catches up. The wrapper's
  `index-last.json` carries `skipped_reason` and `eval_pause` for the same
  cycle.
- An expired marker is ignored by `index` (reported as `stale_eval_pause` in
  `eval_pause` / `warnings`) but **never deleted by `index`**; only the eval
  guard deletes the marker it owns.
- No PID liveness probe: Windows PID reuse makes it unreliable, and the
  six-hour ceiling is enough for an abandoned marker. An `index` that was
  already running before the marker appeared is not stopped; the before/after
  corpus fingerprint remains the backstop.
- With no `cache_root` (or no existing cache directory) there is no live index
  to pause, so the run proceeds without a marker.

### `--repeat` and `--against`

`--repeat N` (1–20) answers every question N times and requires the ordered
`hit_id` list to be identical position by position. A mismatch is reported per
question (`nondeterministic: true`, `differences["run K differs from run 1 at
position P"]`) and counted in the group/total `nondeterministic`; it never
changes the exit code. Metrics use the first run.

`--against <prior-report.json>` reads an earlier `--out` report (same
`schema_version`) and prints a per-question change table for a source group
present in both reports (`all` when both ran it): `new_hit`, `new_miss`,
`rank_changed` (with `before_rank` / `after_rank` / `rank_delta`), plus
`unchanged`, `missing` (questions only the prior report has) and `added`
(questions only this run has) counters. A different schema version is a
usage error.

### Daily corpus signal

The scheduled refresh wrapper (`64 -IndexSchedule` / `-CaptureSchedule`) runs
the grounding audit at most once per local day after capture/index and records
only its status, exit code and duration in `index-last.json`'s `grounding`
section; a failure never affects capture or index. `-SkipGroundingDaily` turns
it off; `-CheckOnly` reports the `grounding-daily` item (whether the wrapper
carries the stage and the last run time). See the grounding section for the
report itself.

### Tests

`tests/eval_recall.rs` covers question-set validation (line-by-line, all bad
lines, unknown kinds, unknown `rewrite_of`), hand-computed `hit@k`/MRR/negative
rates, the three-group difference table and per-kind rows, rewrite comparison,
the eval-only frozen decay (both directions, with a stub interpreter), forced
`--repeat` nondeterminism, `--against` changes and corpus-change refusal,
report-without-bodies, atomic `--out`, read-only runs (index cache, session
root and KB tree byte-identical, pause marker removed), the pause marker
(second run refused with `EVAL_IN_PROGRESS`, `index` skipping while it is live,
stale replacement/disclosure, cleanup on success and on a runtime error, and a
concurrent `index` during a slow run leaving `corpus_changed` false), the
sample fixture end to end, and the usage surface. `recall_kb_device.rs` keeps
the ordinary `memory_search` argument shape that the freeze assertion contrasts
with.
