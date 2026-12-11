## agent-memory 0.2.0 — read-only device task observability

New capability: aggregate **explicit, self-reported, read-only** sources into one device-level task view.

- Sources: AM learning workspace (reuses the existing projection), a Hermes kanban board DB (SQLite read-only, column probing for old/new schemas), an OCSR dispatch-log tail, a captured OpenCode active-sessions payload with **explicit** session→task bindings. At least one source is required; nothing is discovered or guessed.
- Three independent columns: `acceptance` (only claim/accept/abandon events; exit 0 or a chat-reported "done" never promotes it), `run_state` (only identity-bearing start/end/heartbeat; a lost heartbeat reads as unknown, a blocked outcome reads as stopped) and `observation.freshness` (event time vs window).
- Metadata only: body-like keys are dropped, absolute paths are masked, artifacts carry reference/type/sha256/status only. Every source is labelled `authority: "self-reported"` — this is an honest-client convention, not authentication.
- Surfaces: CLI `agent-memory tasks [--json]` / `tasks show <id>` and MCP tools `tasks_list` / `tasks_show` (read-only; usage problems are `-32602 INVALID_PARAMS`, an unknown id answers `TASK_NOT_FOUND`, an unreadable source degrades to `source-unavailable`).

**Boundaries**: this is not a body reader — transcripts, prompts, tool I/O and attachments stay behind each source's own authorisation surface (`memory_read`, Archive access domains, or the host). It is not a scheduler or an index. Known non-coverage: Antigravity task events (no reliable start/end/heartbeat semantics — history line only), OCSR organisation-tree parent edges (dispatch-log tail only), a single global heartbeat window (default 600 s).

**Install**: download `agent-memory.exe` (SHA-256 `50ad4f2edceba66f277d098fac027ca5add97b1b00a59b82d60caef269b1e54f`, 15,662,592 bytes, static CRT, Windows x64, built from this tag via the reproducible suite pipeline) or use `assets/dist/agent-memory/build-manifest.json` in-repo for lineage. `INSTALL.md` documents hash checks.
