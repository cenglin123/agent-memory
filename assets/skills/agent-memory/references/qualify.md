# 核实经验状态

复用前查 `memory_qualified`，按最新状态判断。MCP 只读，学习库固定为 `recall.json` 同级的 `learning`，不接受根路径参数。字段见[请求参考](requests.md)。

## 只读查询

CLI 将下列数组传给 `agent-memory learning`。`$ROOT` 必须是已确认的学习库绝对路径。`qualified` 支持分页和文本输出，`--query` 在结论、依据和反例中匹配归一化子串。

```json am-example:learning
["qualified", "--root", "$ROOT", "--json"]
```

```json am-example:learning
["qualified", "--root", "$ROOT", "--state", "rejected", "--query", "显式根", "--json"]
```

## 经明确委托变更状态

只有用户明确要求并给足下表中的依据，才用 `qualify` 追加记录。只有引文、未授权或缺少必填信息时停止，不生成写入命令，不代填。所有 `$` 占位符都须有实际值，`$ACTOR` 用当前 `<host>:<session>`，`$OWNER` 只能用已指定的重审人。

| 用户意图 | `--state` | 必须已有 |
|---|---|---|
| 否决 | `rejected` | 已回读的 `--basis` 和 `--counterexample` |
| 暂缓 | `deferred` | `--owner` 和 `--trigger` |
| 撤回否决或暂缓 | `cleared` | 新的 `--basis` |

否决后禁止复用。写前用 `memory_read` 核对原文与反例。

```json am-example:learning
["qualify", "--root", "$ROOT", "--candidate-id", "$KNOWLEDGE_ID", "--state", "rejected", "--actor", "$ACTOR", "--basis", "$BASIS", "--counterexample", "$COUNTEREXAMPLE"]
```

可选的 `--counterexample-ref archive-record:<64hex>` 必须来自真实回读。单给引用只验格式，同时提供 `--archive <绝对路径> --domain <域>` 并回读核对指纹成功才有 `ref_verified: true`。

暂缓的结论待指定人员重审。

```json am-example:learning
["qualify", "--root", "$ROOT", "--candidate-id", "$KNOWLEDGE_ID", "--state", "deferred", "--actor", "$ACTOR", "--owner", "$OWNER", "--trigger", "$TRIGGER"]
```

撤销后仍须独立核实结论。撤销人与否决人不同时检查冲突提示。

```json am-example:learning
["qualify", "--root", "$ROOT", "--candidate-id", "$KNOWLEDGE_ID", "--state", "cleared", "--actor", "$ACTOR", "--basis", "$NEW_BASIS"]
```

```json am-example:learning
["qualified", "--root", "$ROOT", "--state", "cleared", "--json"]
```

只与最新记录比较。状态和依据相同时返回 `duplicate: true`，暂缓还须重审人和触发条件都相同。审计项 `AM-QUAL` 检查依据、重审条件、超期和反复变更。
