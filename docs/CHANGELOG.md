# 变更记录

## 2026-12-07

### agent-memory 0.3.1

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`，支持 message / reasoning / function_call / function_call_result、worker 会话与 `memory_recent`
- 统一载体受保护 open（symlink/reparse、Windows 句柄路径、Unix dev+ino），回读增加位置/身份/上下文预算加固，旧 ref 超预算返回 `REF_LEGACY_UNBOUNDED`
- IAD 文档体系与凭据/发布分包闸门文档同步更新；详见 `docs/releases/0.3.1.md` 与 `am-release-0.3.1.md`

## 2026-12-06

### 初始化文档体系

#### 变更内容
- 按 IAD large+git 拆分 README 到 docs 专题；新增 AGENTS/STRUCTURE/治理/审计/脚本；迁移映射见 docs/migration-map.md

### WorkBuddy 会话源

#### 变更内容
- 新增 `workbuddy` 源与 `workbuddy-jsonl-v1`：索引 message / reasoning / function_call / function_call_result，支持 lexical、full-text exact、readback、`memory_recent` 与 worker 会话分类；格式与差异见 `docs/recall.md`，实现与测试矩阵见 `workbuddy-provider.md`
- 审计修复：统一载体校验（symlink/reparse/布局/worker 文件名），ref 增加 `record_offset`/`record_len` 并直接定位，回读校验 session/message 身份并按 `max_bytes` 限制上下文；详见 `workbuddy-rework1.md`
- 第二次审计修复：所有读入口共用受保护 open（Windows 句柄最终路径、Unix fstat dev+ino），上下文回读增加累计扫描预算并只读取目标附近区域；详见 `workbuddy-rework2.md`
- 第三次审计修复：旧格式 ref 的上下文回读同样受累计扫描预算约束，无法在预算内定位返回 `REF_LEGACY_UNBOUNDED`，不退回全文件扫描；详见 `workbuddy-rework3.md`

---
