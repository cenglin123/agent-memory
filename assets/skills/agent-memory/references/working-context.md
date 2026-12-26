# 多轮任务的工作记录（TCF）

TCF 是可改写的草稿。核实结论要回读原文，进入学习库或知识库须另行授权。禁止用 TCF 作 `learning ingest` 的证据。文件操作可能进入宿主转录和全文索引，对话和任务事件只写增量、路径与 SHA-256，禁止粘贴全文。

## 建档与写入权限

用实际路径、仓库和会话替换尖括号。下列命令用 PATH 中的 `agent-memory`，PowerShell 也可用 `& "$HOME\.agent-memory\bin\agent-memory.exe"` 调用。

```text
agent-memory learning task create --root "<learning_root>" --claim "[project:<repo>] <一句话目标>" --actor "<host>:<session_a>"
```

取返回的 `candidate_id` 作 `task_id`。在工作区建立非链接目录 `.am-context/`，加入本地 `.git/info/exclude`，从 `recall.json` 的 docs、memfiles、host_instr 源排除。

- 仅当前写者维护 `<task_id>/main.tcf.md`。worker 和 reviewer 各自只写 `<task_id>/actors/<actor_id>.tcf.md`，只读沙箱内只读。主控回收结果前复算主文件 SHA-256。
- 任务事件沿用 `host:session`。文件内和文件名用 `host-session`，大小写与路径一致。用文件工具原子保存 UTF-8 无 BOM、LF，禁用 shell 重定向和 heredoc。原地合并旧待办，尽量控制在 12 KiB 内。

照例替换任务、身份、角色（orchestrator / worker / reviewer）、时间和证据。

```markdown
---
tcf_version: 1
task_id: <candidate_id>
actor_id: <actor_id>
role: orchestrator
updated_at: 2026-12-04T20:50:00+08:00
---

## Verified Facts

- 超时阈值为 7ms [ref: file:docs/spec.md#L1-L2]

## Working Ledger

当前进度、返工原因、下一步及待回读的历史线索。
```

每条事实末尾附 1–8 条工作区相对 `file:` 引用。每个日期、版本、数值或标识符等实体必须在至少一条引用里完整出现。禁止用任何层级的 `.am-context` 自证。历史线索留在 Working Ledger，凭命中的 ref 用 `memory_read` 回读。

## 只读核验

```text
agent-memory audit-tcf --tcf "<workspace>/.am-context/<task_id>/main.tcf.md" --tcf-root "<workspace>/.am-context" --workspace "<workspace>" --learning-root "<learning_root>" --json
```

每份文件传一次 `--tcf`（最多 64 份）。`--learning-root` 启用已否决结论的精确匹配检查。退出 1 看 stdout 的失败明细，退出 2 看 stderr 的 JSON 错误，修正后重验。

验收须同时满足退出 0、`command == "audit-tcf"`、`files_checked` 等于输入数，且 `files[]` 的相对 `path` 和 `tcf_sha256` 与事先计算的清单逐一对应，无重复、遗漏或替换。查看 `warnings[]`。即使通过也只核验了实体（`entity_grounding_only`），逻辑和语义交独立评审核实。

## 交接

`claim` 只追加事件。由唯一协调者串行安排同一任务的创建、接手和取消。任一核验失败立即停写，交回用户。

1. 写者最后一次原子保存后计算主文件 SHA-256，执行下列命令，记录顶层 `.owner` 和 `.last_event.event_seq`，冻结写入。向唯一接手方交付学习根、工作区、任务 ID、原持有人、序号和哈希。

```text
agent-memory learning task show --root "<learning_root>" --candidate-id "<task_id>"
```

2. 接手方重跑 show、重算磁盘哈希，逐项核对持有人、序号和哈希。
3. 一致后执行下列命令，记返回的 `.event_seq` 为新序号，立即重跑 show。核对 owner 是接手方，last_event 的 kind 为 claim、actor 是接手方、event_seq 等于新序号。本任务 `.events[]` 在新旧序号之间必须为空。全库共享序号，其他任务占号允许跳号。

```text
agent-memory learning task claim --root "<learning_root>" --candidate-id "<task_id>" --actor "<host>:<session_b>" --note "handoff_from=<actor_a> seq=<expected_event_seq> tcf=.am-context/<task_id>/main.tcf.md sha256=<expected_tcf_sha256>"
```

4. 取得实际验证结果后，仅由获授权的协调者按结果记账（`agent-memory learning reuse --root "<learning_root>" --candidate-id "<task_id>" --task "<task_id>" --outcome <pass|fail> --actor "<actor_b>" --client-seq <n> --idempotent --notes "tcf=.am-context/<task_id>/main.tcf.md sha256=<new_tcf_sha256>"`）。取消时执行 abandon。

```text
agent-memory learning task abandon --root "<learning_root>" --candidate-id "<task_id>" --actor "<actor>" --reason "<原因>"
```
