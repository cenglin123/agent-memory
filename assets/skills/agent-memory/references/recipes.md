# 检索与回读

没有 MCP 工具时检查已安装的 CLI 和配置。缺少时报告。下例把 UTF-8 请求存入临时文件；不同操作替换子命令。字段按[当前程序](requests.md)核对。

```powershell
& "$HOME\.agent-memory\bin\agent-memory.exe" memory_search `
  --config "$HOME\.agent-memory\recall.json" --request "@request.json"
```

```bash
"$HOME/.agent-memory/bin/agent-memory" memory_search \
  --config "$HOME/.agent-memory/recall.json" --request @request.json
```

## 当前或指定的会话

来源 ID 来自已授权配置。把示例 `cc`、`$SESSION_ID` 和 `needle` 换成已确认的来源、会话和关键事项。精确查找要求索引；缺少索引可移除 `mode` 后在同一范围重试。

```json am-example:memory_search
{"sources": ["cc"], "query": "needle", "mode": "exact", "session_id": "$SESSION_ID"}
```

按时间过滤用 RFC 3339，保留授权范围。

```json am-example:memory_search
{"sources": ["cc"], "query": "needle", "session_id": "$SESSION_ID", "since": "2026-01-01T00:00:00Z", "order": "newest", "limit": 10}
```

## 接上其他窗口

目标不明时先列会话，再按标题和本地时间确认。已知标识可直接取尾部。已有简报不重复读取。

```json am-example:memory_recent
{"sources": ["cc"], "limit": 3, "tail_turns": 0}
```

```json am-example:memory_recent
{"sources": ["cc"], "session_id": "$SESSION_ID", "tail_turns": 6}
```

## 回读

把 `$REF` 换成命中的完整对象。能在程序中传值就用 `hit.ref`。仅有命令行时，在技能目录把本次检索的完整 UTF-8 响应交给脚本。先核对要读的序号，从 1 开始。换了响应需重新确认，出错就停止。

```json am-example:memory_read
{
  "ref": "$REF",
  "context_before": 1,
  "context_after": 1
}
```

选取第 2 条并生成可交给 `memory_read` 标准输入的请求，脚本本身不发起查询。

```bash
python -I -B scripts/select_hit.py 2 < results.json
```

## 没有命中

先看 `errors`、`source_status` 和 `detail.coverage`。区分来源不可用、范围不全、会话不符、索引落后和确无匹配。索引滞后用 `memory_recent` 查看已确认会话的实时尾部。尾部不够时按会话检索。引用失效时重新检索，不改写引用或直接读宿主日志。
