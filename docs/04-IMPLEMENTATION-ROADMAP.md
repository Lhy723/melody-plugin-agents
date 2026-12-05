# 04. `melody-plugin-agents` 终态架构与完整实现计划（零 MVP）

本项目不走「先做简陋 MVP 再推翻重构」的路径，而是**从第 1 个提交开始直接建立最终生产级 Workspace、最终 SQLite Schema 与真实领域模块**，按自底向上的永久垂直模块顺序完成全部 18 个功能域。

---

## 一、最终 Cargo Workspace 结构

```text
melody-plugin-agents/
├── Cargo.toml                        # workspace lints: unsafe_code=forbid, unwrap/expect=deny
├── LICENSE                           # Apache-2.0
├── NOTICE                            # Codeg 上游致谢与版权声明
├── plugin.toml                       # Tier 2 Sidecar 清单与 [[settings]]
├── crates/
│   ├── agents-protocol/              # Sidecar NDJSON 帧 + ViewNode/UiEvent/ViewPatchOp 协议定义
│   ├── agents-db/                    # SQLite (WAL + FTS5) 终态 Schema、迁移与仓储层
│   ├── agents-acp/                   # ACP stdio JSON-RPC 客户端 + 20 内置 Agent + 自定义 ACP + 20+ 会话解析器
│   ├── agents-git/                   # Git / Worktree / 实时 Diff / 冲突块裁决写回 + GitHub/GitLab/Gitea/Forgejo API
│   ├── agents-runtime/               # PTY + To-do 队列 + Cron Automations + Skills/MCP + Token 统计 + Project Boot + Axum/IM/WebDAV/Office/Browser/CUA
│   ├── agents-ui/                    # 三栏工作台状态机 + ViewNode 渲染 + 增量 ViewPatchOp 推流 + Canvas 统计图
│   ├── agents-daemon/                # 主 Sidecar 二进制（melody-agents）
│   ├── agents-mcp/                   # 伴生 stdio MCP Server（melody-agents-mcp，支撑 @ 多 Agent 异步委托）
│   └── agents-cli/                   # 伴生命令行工具（melody-agents-cli，管道与 JSON 事件流）
├── scripts/
│   └── package.sh                    # 跨平台打包脚本（产出符合 melody-alpha 校验规则的 .zip）
└── .github/workflows/
    ├── ci.yml                        # macOS + Windows fmt / clippy / test
    └── release.yml                   # v* tag 双平台构建打包并发布 GitHub Release
```

---

## 二、最终 SQLite + FTS5 Schema（`agents-db` 一次建齐）

| 表名 | 核心字段与职责 |
| :--- | :--- |
| `workspaces` | `id`, `name`, `root_path`, `default_agent`, `split_ratio`, `bottom_ratio`, `open_tabs_json`, `updated_at` |
| `sessions` | `id`, `workspace_id`, `agent_id`, `external_path`, `title`, `model`, `reasoning_effort`, `mode`, `parent_session_id`（Fork）, `status`（`idle/running/waiting_approval/error`）, `created_at`, `updated_at` |
| `messages` | `id`, `session_id`, `role`, `content_md`, `thinking_md`, `tool_calls_json`, `inline_diffs_json`, `ui_render_json`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `created_at` |
| `messages_fts` | SQLite FTS5 虚拟表，索引 `messages.content_md` 与 `sessions.title`，支撑跨 20+ Agent 毫秒级全文搜索 |
| `tags` / `session_tags` | 标签定义与会话多对多关联 |
| `todos` | `id`, `workspace_id`, `title`, `prompt`, `agent_id`, `model`, `source_ref`（Issue/PR URL）, `worktree_path`, `branch_name`, `delete_worktree_on_merge`, `auto_merge`, `status`, `session_id`, `created_at`, `updated_at` |
| `automations` | `id`, `workspace_id`, `name`, `cron_expr`, `composer_json`, `enabled`, `last_run_at`, `last_status` |
| `token_usage` | `id`, `date`, `workspace_id`, `agent_id`, `model`, `session_id`, `input_tokens`, `output_tokens`, `cache_read`, `cache_write`, `estimated_cost_usd` |
| `custom_agents` | 自定义 ACP Agent（名称、命令、参数、环境变量、Distribution JSON） |
| `skills` / `mcp_servers` | 按 Agent 维度管理的 Skill 包（含内置专家/科研 Skill）与本地/Registry MCP 配置 |
| `repo_connections` | GitHub / GitLab / Gitea / Forgejo 实例地址、Token 引用、仓库绑定 |
| `sync_configs` | WebDAV 地址、加密备份元数据与同步时间戳 |

---

## 三、页面结构与操作逻辑映射（纯 GPUI 原生风格）

严格对齐 Codeg 的三栏工作台骨架与交互闭环：

1. **左栏（`ViewNode::Page::sidebar`）**：
   - 顶部工作区下拉选择（`Select`）+ 新建/导入工作区按钮；
   - 导航切换（`Tabs` / `List`）：**对话**、**To-do 队列**、**自动化**、**多 Agent 看板**、**仓库面板**、**Skills & MCP**、**Token 用量**、**脚手架 & 同步**；
   - 全文检索输入框（`Input`）+ 标签筛选胶囊；
   - 分组会话树（`Tree`，按项目/标签分组，附运行中/待审批状态标记）+「新建会话」「新建 Worktree」快捷按钮。
2. **中右主工作区（`ViewNode::Page::content`）**：
   - 外层垂直分栏 `Split(Vertical, resizable)`：上方「工作台主区」+ 下方可折叠「多标签集成终端区（`Tabs` + `terminal` 槽）」；
   - 上方水平分栏 `Split(Horizontal, resizable)`：
     - **中间主区**：可关闭/脏点 `Tabs`（混排多对话、代码文件 `code-view`、差异 `diff-view` 或侧栏选中的专项视图）：
       - **对话视图**：顶部会话工具条（Agent 切换、模型/推理强度/模式 `Select`、Fork 按钮、交接给其他 Agent 按钮、导出/标签）+ `VirtualList(stick_to_bottom = true)` 消息流（流式 Markdown、可折叠思考与工具调用卡片、权限审批「允许/拒绝」按钮、内联 `diff-view`、`json-render` 表格/卡片、子 Agent 并行进度卡片）+ 底部 `MentionInput`（`@` 提及 Agent/文件/会话、`/` 快捷命令、附件芯片、发送/Steer/中止）；
       - **其余 7 个专项视图**（To-do 队列、Cron 自动化、多 Agent 平铺看板、仓库 Issues/PRs/Checks、Skills & MCP 市场、Token 趋势与 `Canvas` 热力图、Project Boot / Office&PDF / Browser&CUA / 渠道与 WebDAV 同步配置）均复用宿主原生 `Grid` / `Card` / `Table` / `Canvas` / `Modal` 呈现；
     - **右侧抽屉**：顶部 `Tabs` 切换「文件树（`Tree` + `code-view`，选中代码点「加入对话」自动追加为 `MentionInput` 附件）」「Git 与变更（暂存/提交、分支/Worktree 管理、`diff-view` 含冲突块三选一）」「仓库 Issue/PR 快速面板」。

---

## 四、垂直生产交付批次（每批均为永久模块，无推翻重写）

| 批次 | 目标模块 | 交付验收标准 |
| :--- | :--- | :--- |
| **Batch 1** | `agents-protocol` + `agents-db` + `agents-daemon` 基础通信骨架 | 完整 SQLite 迁移 + FTS5 单测；NDJSON 协议与 `melody-alpha` 逐字段对齐；`start → render → dispatch → view_patched → stop → shutdown` 集成测试全绿 |
| **Batch 2** | `agents-acp`（ACP 引擎 + 20 内置/自定义 Agent + 20+ 会话解析器） | Mock ACP stdio 进程流式对话、工具审批、Fork & Steer 与多 Agent 会话解析测试全绿 |
| **Batch 3** | `agents-git` + `agents-runtime`（PTY、Worktree、To-do 队列、Cron、仓库 API、`agents-mcp`） | 临时 Git 仓库 Worktree 全生命周期 + 冲突块 `resolve_hunk` 写回测试；`portable-pty` 字节流测试；`agents-mcp` 跨 Agent 委托测试 |
| **Batch 4** | `agents-runtime` 扩展（Skills/MCP、Token 统计、`Canvas` 图表、Project Boot、Office/Browser/CUA 适配、Axum/IM/WebDAV）+ `agents-cli` | 全部服务与 CLI 管道/JSON 事件流测试全绿 |
| **Batch 5** | `agents-ui` 全量三栏工作台视图与增量推流 + `scripts/package.sh` + CI/Release 工作流 | 全工作区 `fmt`/`clippy -D warnings`/`test` 全绿；产出可直接安装到 `melody-alpha` 的 `.zip` 插件包 |
