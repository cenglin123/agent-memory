# README 迁移映射

| 原章节 | 迁移去向 | 原始起止行 |
|---|---|---|
| preamble | `docs/overview.md` | 1–13 |
| Isolation: no default real-session-root channels | `docs/overview.md` | 14–40 |
| Build & test | `docs/overview.md` | 41–50 |
| Release 0.3.0 — Stage 3B `audit-tcf` read-only verifier & TCF working-context skill | `docs/releases/0.3.0.md` | 51–95 |
| Release 0.2.6 — OpenCode parts coverage, channel freshness & session export | `docs/releases/0.2.6.md` | 96–134 |
| Release 0.2.5 — Hermes carrier observation (`src/recall/carrier.rs`) | `docs/releases/0.2.5.md` | 135–170 |
| SQLite evidence capture (`src/capture_sqlite.rs`, P3, stage-2 S1) | `docs/capture.md` | 171–434 |
| JSONL incremental capture (`src/capture_jsonl.rs`, P2) | `docs/capture.md` | 435–515 |
| DSH archive capture (`src/capture_dsh.rs`) | `docs/capture.md` | 516–559 |
| Attachments and complete ContentRefs (`src/attachment.rs`, P4) | `docs/capture.md` | 560–669 |
| Multi-source capture driver (`src/capture_all.rs`) | `docs/capture.md` | 670–851 |
| Object storage encoding and `compact` (stage-2 S2.5) | `docs/capture.md` | 852–925 |
| Coverage report, derived replay and scrub (P5) | `docs/capture.md` | 926–1038 |
| Recall slice (`src/recall/`, P0/P1/P2) | `docs/recall.md` | 1039–1160 |
| Recall sources (`src/recall/providers/`, P2) and transports (P3) | `docs/recall.md` | 1161–1723 |
| Live full-text index, exact mode and hybrid recall (L2/L3/L5b) | `docs/recall.md` | 1724–2590 |
| Candidate learning store (stage 3 S1, `src/learning/`) | `docs/learning.md` | 2591–2805 |
| Source and evidence gate (stage 3 S2, `src/learning/gate.rs`, `src/learning/provenance.rs`) | `docs/learning.md` | 2806–2938 |
| Dedup dispositions, supersession and gated ingest (stage 3 S3, `src/learning/dedup.rs`) | `docs/learning.md` | 2939–3085 |
| Target routing, reuse/validation events and review export (stage 3 S5, `src/learning/{events,routing}.rs`) | `docs/learning.md` | 3086–3246 |
| Workspace tasks (stage 4, schema v4, `src/learning/task.rs`) | `docs/learning.md` | 3247–3498 |
| Rejection and deferral qualification (stage 7, schema v5, `src/learning/qualify.rs`) | `docs/learning.md` | 3499–3670 |
| Derived-text grounding and statement conflicts (stage 7 §B, `src/grounding/`) | `docs/grounding.md` | 3671–3830 |
| Unified retrieval cross-check (stage 7 §C, `eval-recall`) | `docs/grounding.md` | 3831–4013 |
| Injection surface (stage 5, `src/learning/inject.rs`) | `docs/transports.md` | 4014–4155 |
| Governance and self-reflection (stage 6, `src/learning/anomalies.rs`) | `docs/governance-impl.md` | 4156–4204 |
| Recent-session hot layer (`memory_recent`, `src/recall/recent.rs`) | `docs/recall.md` | 4205–4422 |
| Opening pointer (`agent-memory pointer`, implementation-005B) | `docs/transports.md` | 4423–4471 |
| OpenCode plugin (`assets/opencode/plugins/agent-memory-brief/`) | `docs/transports.md` | 4472–4543 |
| Codex SessionStart hook (`recall_brief_hook.py`) | `docs/transports.md` | 4544–4703 |
| WorkBuddy opening brief (`assets/scripts/workbuddy_brief_hook.py`) | `docs/transports.md` | 4704–4742 |
| Hermes opening brief (`assets/hermes/plugins/agent-memory-brief/`) | `docs/transports.md` | 4743–4783 |
| Skill entry (`assets/skills/agent-memory/`) | `docs/transports.md` | 4784–4843 |
| Device task observability (`src/tasks/`, read-only) | `docs/transports.md` | 4844–4951 |
| CLI | `docs/cli.md` | 4952–5140 |
| Committed-manifest snapshot and object access index (implementation-005) | `docs/storage.md` | 5141–5200 |
| Capture round: one ledger read/write and one reconcile (implementation-005) | `docs/storage.md` | 5201–5229 |
| Record ledger: canonical + journal (implementation-006) | `docs/storage.md` | 5230–5406 |
| Heavy-job gate (§E, `src/gate.rs`) | `docs/storage.md` | 5407–5464 |
| Regression foundation (§G) | `docs/storage.md` | 5465–5547 |
| Runtime root layout (created by `init`, temp roots in tests) | `docs/storage.md` | 5548–5595 |
| Atomicity contract | `docs/storage.md` | 5596–5642 |
| Access model (fail-closed) | `docs/storage.md` | 5643–5661 |
| Format-generation support matrix (P0 contract) | `docs/storage.md` | 5662–5677 |
