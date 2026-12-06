# 变更记录

## 2026-12-06

### 初始化文档体系

#### 变更内容
- 按 IAD large+git 拆分 README 到 docs 专题；新增 AGENTS/STRUCTURE/治理/审计/脚本；迁移映射见 docs/migration-map.md

### WorkBuddy 会话源

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`：索引 message / reasoning / function_call / function_call_result，支持 lexical、full-text exact、readback、`memory_recent` 与 worker 会话分类；格式与差异见 `docs/recall.md`，实现与测试矩阵见 `workbuddy-provider.md`

---
