# 05. 调度 Agent 完整终态实现提示词

将下方提示词完整交给运行在 `melody-plugin-agents` 仓库中的调度 Agent 即可。

---

```markdown
请在 `melody-plugin-agents` 仓库中直接按**最终生产架构**完整实现 `melody.agents` 插件（Tier 2 Native Sidecar，纯 GPUI 原生风格、零 WebView），覆盖 `spacering-net/codeg`（v0.50.2）除去登录认证与桌面宠物外的全部 18 个功能域，并在**页面结构（三栏工作台骨架）与操作逻辑**上与 Codeg 保持一致。

请先阅读本仓库内的 `README.md` 与 `docs/01`–`docs/04` 全部规范文档，严格遵守以下约束：
- **禁止 MVP / 占位假数据 / 临时架构**：从第 1 个提交开始直接建立最终 9-crate Workspace、最终 SQLite + FTS5 Schema 与真实领域模块，按 `docs/04` 的 Batch 1–5 纵向交付永久代码；
- **全工作区红线**：`unsafe_code = "forbid"`、`unwrap_used = "deny"`、`expect_used = "deny"`、零硬编码色值（全部使用 `melody-plugin-api` 的 `ColorToken` 与宿主原生组件）、全中文 UI、无登录页、无桌面宠物；
- **开源合规**：添加 `LICENSE`（Apache-2.0）与 `NOTICE`（注明对 Codeg 上游协议与设计的致谢）。

### 一、严格对齐 `melody-alpha` 宿主真实契约（详见 `docs/03`）
1. **清单（`plugin.toml`）**：
   - `id = "melody.agents"`、`runtime_tier = "sidecar"`、`entry = "bin/melody-agents-macos-aarch64"`；
   - `[sidecar_entries]` 声明 `macos-aarch64` 与 `windows-x86_64`；
   - `[permissions]` 声明 `fs_read`、`fs_write`、`kv`、`notifications`、`process_exec`、`pty`、`background_daemon`、`local_server`、`os_automation`、`http_domains`；
   - 读取宿主注入的 `MELODY_PLUGIN_ID`、`MELODY_CONFIG_DIR`、`MELODY_AUTHORIZED_DIRS`（JSON 数组）、`MELODY_PLUGIN_DIR`、`MELODY_PROTOCOL_VERSION`。
2. **Sidecar NDJSON 协议（`stdout` 仅走协议帧，每行 ≤ 1 MiB；日志一律写 `stderr`）**：
   - 处理宿主请求（带 `request_id`）：`start`、`render`、`dispatch`、`settings_changed`、`stop`，回 `{"type":"response","request_id":...,"ok":true,"view":...}`；
   - 处理单向控制帧：`terminal_input`（局部 `pane_id` + `bytes`）、`terminal_resize`（局部 `pane_id` + `cols`/`rows`）、`shutdown`；
   - 主动推流：`view_replaced`、`view_patched`（`ViewPatchOp`）、`terminal_output`（局部 `pane_id` + `bytes` ≤ 64 KiB）、`notification`、`log`；
   - 收到 `stop`/`shutdown`/stdin EOF 时 2 秒内优雅终止全部 Agent 子进程、PTY 与后台任务，确保零孤儿进程。
3. **三大原生 Widget 槽真实 Props & 事件**：
   - `code-view`：`{"code"(≤16KiB), "language"?, "path"?, "start_line"?, "selected"?: [u32, u32]}` → `WidgetEvent { event: "add_to_chat", payload: {"path", "from", "to", "language", "text"} }`；
   - `diff-view`：`{"diff"(≤512KiB), "path"?, "mode"?: "unified" | "side_by_side"}` → `WidgetEvent { event: "resolve_hunk", payload: {"hunk_index", "choice": "ours" | "theirs" | "both"} }`；
   - `terminal`：`{"pane_id": "melody.agents:<local>", "title"?, "cols"?, "rows"?}`（props 必须带 `melody.agents:` 前缀，而 NDJSON 终端帧用 `<local>`）。

### 二、按最终 Workspace 完整落地 9 个 Crate
1. **`crates/agents-protocol`**：完整 NDJSON 帧类型、`ViewNode` / `UiEvent` / `ViewPatchOp` / `DrawCmd` 协议模型与编解码测试；
2. **`crates/agents-db`**：SQLite（WAL 模式）+ FTS5 终态迁移与仓储层，一次建齐 `workspaces`、`sessions`、`messages`、`messages_fts`、`tags`、`session_tags`、`todos`、`automations`、`token_usage`、`custom_agents`、`skills`、`mcp_servers`、`repo_connections`、`sync_configs`；
3. **`crates/agents-acp`**：
   - 完整 ACP（stdio JSON-RPC）客户端运行时（会话管理、流式内容/思考/工具调用/权限审批、Fork、运行中 Steer、取消、临时目录隔离）；
   - 20 个内置 Agent 预设注册表 + 公开 ACP Registry/自定义 Distribution JSON 接入 + 20+ 本地会话历史磁盘解析器（`parsers/`）与跨 Agent 会话交接；
4. **`crates/agents-git`**：
   - Git 状态/暂存/提交、分支与隔离 Worktree 生命周期、实时 Unified/Side-by-Side Diff、`resolve_hunk` 冲突文件真实写回；
   - GitHub / GitLab / Gitea / Forgejo 仓库面板客户端（Issues / PRs / Checks / Merge / 一键转 To-do）；
5. **`crates/agents-runtime`**：
   - `portable-pty` 多终端会话托管；
   - 无人值守 To-do 队列（自动建独立 Worktree → 指定 Agent 执行 → 审查 Diff → 一键合并与删 Worktree）；
   - Cron Automations 无头调度器；
   - Skills & MCP 扫描/安装与管理、Token 用量多维统计与 API 成本估算（含 `ViewNode::Canvas` 趋势图与热力图生成）、Project Boot 脚手架向导；
   - 原生适配高阶模块：多 Agent 并行监控看板、OfficeCLI/PDF 预览与系统 QuickLook 唤起、Browser Agent 控制面与可选 Computer Use 开关、可选 Axum 本地/局域网 HTTP+WS 服务（默认关闭、无登录页）、Telegram/Lark/WeChat 渠道适配器、加密备份与 WebDAV 配置同步；
6. **`crates/agents-ui`**：
   - 完整三栏工作台 GPUI 原生视图状态机：`Page::sidebar`（工作区/导航/检索/标签/`Tree` 会话列表）+ `Page::content`（外层垂直 `Split` 挂底部多终端 `terminal` 槽，上方水平 `Split` 挂中间多 `Tabs` 对话/代码/Diff/专项视图 + 右侧文件树/`code-view`/Git `diff-view`/仓库抽屉）；
   - 对话流使用 `VirtualList(stick_to_bottom = true)` + `ViewPatchOp` 增量推流 + `MentionInput`（`@`/`/` 补全、附件芯片、模型/推理强度/模式选择、发送/Steer/中止）；
   - 空闲时零定时器、零轮询（0% CPU）；
7. **`crates/agents-daemon`**（主 Sidecar 二进制 `melody-agents`）：Tokio 运行时 + stdin/stdout NDJSON 调度 + 进程组优雅回收；
8. **`crates/agents-mcp`**（伴生二进制 `melody-agents-mcp`）：stdio MCP Server，注入 Agent 配置并通过本地回调通道实现 `@` 多 Agent 异步委托与进度回流；
9. **`crates/agents-cli`**（伴生命令行工具 `melody-agents-cli`）：支持标准输入管道与 JSON 事件流连接运行中的 `agents-daemon`。

### 三、打包、CI 与全量验证
1. 新增 `scripts/package.sh`（产出包含 `plugin.toml`、主二进制与伴生二进制的合法插件 `.zip`）与 `.github/workflows/ci.yml`、`release.yml`（macOS arm64 + Windows x86_64）；
2. 补齐覆盖每个 crate 的单元测试与端到端集成测试（含 SQLite/FTS5、Mock ACP 流式对话与审批/Fork/Steer、临时 Git 仓库 Worktree 与冲突写回、PTY 字节流、NDJSON 全闭环 `start → render → dispatch → view_patched → terminal_output → stop → shutdown`）；
3. 跑通以下全部检查并汇报每个 crate 的测试统计与产物校验结果：
   - `cargo fmt --all --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`
   - `./scripts/package.sh`
```
