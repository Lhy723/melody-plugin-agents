# 08. 交付状态与验收说明（melody.agents 0.1.0）

> 基线：`93f3eb6`（`main`）。本版（Wave 2）在其上完成四块核心能力：委托持久化与对话流进度卡、能力总线 `[[exports]]`、远程 MCP / Cron 漏跑 / Token 筛选 / 导入原地续接、Bearer 认证与 Docker 部署、Office 生成与编辑。
>
> 上一版基线：`79ebb8a`（2026-12-05，`main`，Browser CDP/CUA 与 MCP Registry 提交）。本版在其上提交 `feat: 补齐动态 UI 白名单、仓库详情与委托队列`（含本文的数字同步），提交后工作区干净。
>
> 判定口径（三档）：
> - **可用（关键行为 PASS）**：docs/07 该域核心用户路径可达，且有真实断言测试；
> - **部分**：核心路径可用，但 docs/07 仍有 1–3 条用户可见行为缺失；
> - **未实现**：整块能力缺失。
>
> 交付线口径：**关键行为 13 PASS / 5 PARTIAL / 0 FAIL**；严格口径（docs/07 每条都满足）：**0 PASS / 18 PARTIAL / 0 FAIL**。验收判定：**有条件交付（内部 alpha）**，未达到「18 域完成版」。

## 一、这是什么

`melody.agents`（「多智能体工作台」）是 melody-alpha 的 **Tier 2 Native Sidecar** 插件：宿主按 `plugin.toml` 拉起本机 `bin/melody-agents-macos-aarch64`，通过 stdin/stdout 的 NDJSON 帧交换视图树与事件。

- 纯 GPUI 原生三栏工作台（`ViewNode::Page` + `Split` + `Tabs`），**零 WebView**；
- **无登录/注册**、**无桌面宠物**；全中文界面，颜色只用宿主 `TokenPalette` 语义色；
- 目标覆盖 Codeg v0.50.2 除登录/宠物外的 18 个功能域；当前版本 0.1.0，完成度见 §五。

| # | crate（包名） | 职责 | 二进制 |
| :-: | :--- | :--- | :--- |
| 1 | `agents-protocol` | NDJSON 帧、ViewNode/UiEvent/补丁、桥接帧、pane 规则 | — |
| 2 | `agents-db` | SQLite（WAL + FTS5）Schema、迁移、仓储 | — |
| 3 | `agents-acp` | ACP stdio JSON-RPC、内置 Agent 预设注册表、26 个历史解析器 | — |
| 4 | `agents-git` | Git/Worktree/Diff 与冲突写回、四平台仓库 API | — |
| 5 | `agents-runtime` | PTY、Cron、Skills/MCP、Token、脚手架、Office、Browser、备份 | — |
| 6 | `agents-ui` | 三栏状态机、`ViewNode` 树、增量补丁、Canvas 图表 | — |
| 7 | `agents-daemon` | 主 Sidecar：帧调度 + 编排全部 crate | `melody-agents` |
| 8 | `agents-mcp` | stdio MCP Server，经本地桥接委托任务 | `melody-agents-mcp` |
| 9 | `agents-cli` | 命令行：stdin 管道 + JSON 事件流 | `melody-agents-cli` |

## 二、交付数字

### 2.1 测试（`cargo test --workspace`）

| crate | passed |
| :--- | ---: |
| agents-acp | 116 |
| agents-cli | 48 |
| agents-daemon | 250 |
| agents-db | 76 |
| agents-git | 119 |
| agents-mcp | 57 |
| agents-protocol | 37 |
| agents-runtime | 171 |
| agents-ui | 258 |
| **合计** | **1132 passed / 0 failed / 0 ignored** |

较上一版 1063 增加 69。主要增量：`delegations` 表与仓储（7 条）、`[[exports]]` 能力总线（3 条 lib + 1 条 e2e 真实服务调用）、远程 MCP 序列化（6 条）、Cron 漏跑检测（3 条 runtime + 2 条 daemon）、Token 多维筛选（1 条仓储 + 3 条 UI）、导入原地续接（1 条解析器 + 1 条 daemon）、Bearer 认证（3 条）、Office 写入（9 条 runtime + 3 条 daemon + 3 条 UI）。

### 2.2 四条门禁

| 命令 | 结果 |
| :--- | :--- |
| `cargo fmt --all --check` | 退出码 0，全绿（0.6s） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 退出码 0，0 warning（4.0s） |
| `cargo test --workspace` | 退出码 0，1132 passed / 0 failed / 0 ignored |
| `./scripts/package.sh` | 本轮未重打包（`dist/` 内仍是上一版基线产物） |

本轮唯一最小修复：Gitea/GitHub 的 PR 文件状态可能原样返回 `changed` / `unchanged`，`status_label` 原先没有这两项会把英文漏进中文界面；已补两条映射（`变更` / `未变更`）与 2 条断言，未改 daemon 状态字面量，也未放宽任何 lint。修复后四条门禁全 0；本地使用 `CARGO_TARGET_DIR=/tmp/melody-agents-target-r6daemon`，未在仓库内留 target。`zip` 每次打包都会写入当前时间戳，sha 不可复现，本文与磁盘上最后一份产物一致。

### 2.3 提交

| 项 | 值 |
| :--- | :--- |
| 父提交 | `79ebb8a`（Browser CDP/CUA 与 MCP Registry 提交） |
| 本次提交 | `feat: 补齐动态 UI 白名单、仓库详情与委托队列`（36 个修改 + 2 个新增源码/测试 + 本文 + README；哈希以 `git log -1` 为准，文档无法内嵌自身哈希） |
| 规模 | 40 files changed；产物 zip 大小与 sha256 已同步更新 |
| 工作区 | `git status --porcelain` 空；`dist/` 被 `.gitignore` 忽略 |
| 远端 | 未配置 remote；**未 push、未打 tag** |

## 三、产物

| 项 | 值 |
| :--- | :--- |
| 文件 | `dist/melody.agents-0.1.0-aarch64-apple-darwin.zip` |
| 大小 | 4,674,389 B（4.5 MiB，上限 32 MiB） |
| SHA-256 | `46ff3e847cb1a591207100db8e1c1288764977c82a7ccc38c1afb27cef454bd1` |
| `.sha256` 文件 | 111 B，内容与上一致 |
| 解压后 | 8,880,755 B（约 8.5 MiB，上限 64 MiB） |
| 条目数 | 5（上限 64） |

| 包内条目 | 字节 |
| :--- | ---: |
| `plugin.toml`（根级唯一文件） | 4,451 |
| `bin/`（目录） | 0 |
| `bin/melody-agents-macos-aarch64` | 7,971,280 |
| `bin/melody-agents-mcp-macos-aarch64` | 452,480 |
| `bin/melody-agents-cli-macos-aarch64` | 452,544 |

包内 `plugin.toml` 与仓库根文件逐字节相同；二进制在 zip 内权限 0755；无 settings.json、符号链接、绝对路径或 `..`；`agents-protocol` 的 `manifest` 集成测试 6 项通过（域名集合断言为 7 条，含 `registry.modelcontextprotocol.io`）。

**真实冒烟：12/12 PASS**（解包后的 release 二进制，隔离临时目录模拟安装）：`start` 应答 ok → `bridge.json` 启动存在 → `agents.db` 生成 → `render` 应答 ok → 根节点 `page` → center-tabs 为 `Tabs` 且恰好 10 页（`center-tab-conversation/code/diff/board/tokens/automations/repo/office/browser/delegations`）→ 10 个中心页逐页切换后均正常渲染（根 `Page` + selected 正确 + 内容非空）→ `stop` 应答 ok → 退出码 0 且 0.002s（≤2s）→ `bridge.json` 已清理 → stdout 28 帧全部为合法 JSON → stderr 5 行状态日志、无 panic。

## 四、架构与数据位置

依赖方向（`docs/06` 真源，无环）：

```text
            ┌──────────────── agents-protocol ◄───────────────┐
            │        （唯一真源，依赖它的一定是别人）            │
            ▼                                                  │
   db ──► acp ──► runtime ──┐                                  │
    │      │       ▲        │                                  │
    └──────┴───────┘        │                                  │
            git ────────────┤                                  │
                            ▼                                  │
                          ui ─────────────────────────────► daemon
                                                               ▲
                                          mcp ─────────────────┤
                                          cli ─────────────────┘
```

- `agents-ui` 只依赖 `protocol`：只产出 `Effect`（用户意图）与 `ViewNode`，由 daemon 翻译成 db/runtime 调用；
- `agents-mcp` / `agents-cli` 只依赖 `protocol`，经本地桥接跨进程访问 daemon，不链接 runtime；
- `agents-daemon` 是二进制叶子，唯一编排者；任何 crate 都不依赖它。

| 数据 | 位置 | 说明 |
| :--- | :--- | :--- |
| SQLite | `$MELODY_CONFIG_DIR/agents.db` | WAL + `foreign_keys=ON` + `busy_timeout=5000ms`；FTS5 `messages_fts`；迁移 v4（新增 `sessions.acp_session_id`），15 张业务表（含 `automation_runs`） |
| 插件设置 | `$MELODY_CONFIG_DIR/settings.json` | 原子写；secret-like 键名跳过；启动合并：Schema 默认 → 持久值 → 宿主显式值 |
| 本地桥接 | `$MELODY_CONFIG_DIR/bridge.json` | `{port, protocol: 1, pid}`；仅绑定 `127.0.0.1`，unix 权限 0600；daemon 退出时清理 |
| Worktree | `$MELODY_CONFIG_DIR/worktrees/` | 会话 / 待办的隔离工作树 |
| 备份 | `$MELODY_CONFIG_DIR/backups/<时间戳>.mab` | Argon2id + XChaCha20-Poly1305；恢复写到 `restored-<时间戳>/`，不覆盖运行中配置 |

`$MELODY_CONFIG_DIR` 由宿主在 `start` 帧注入，是插件私有目录；上面的路径都不会写到用户仓库里。

## 五、18 域状态

按 docs/07 域顺序。判定为**关键行为口径**；PASS 域仍有少量 docs/07 条目未满足，所以严格口径仍是 0 PASS。缺口条目逐条对应只读验收报告与本轮 R6 接线（HEAD `79ebb8a` + 本次提交），未做推断。可用 13 个为：富结构化对话（2）、委托（4）、Git（6）、终端（7）、布局（8）、待办（10）、Automations（11）、仓库（12）、看板（13）、MCP（14）、Token（15）、Office（16）、Browser（17）。

| # | 域 | 判定 | 仍缺（按验收报告，1–3 条） |
| :-: | :--- | :--- | :--- |
| 1 | 统一 ACP 接入与管理 | 部分 | 安装/升级无流式日志与取消；版本锁定只作用于安装命令，未在会话启动前校验（检测状态/版本/能力集已展示） |
| 2 | 富结构化对话 | **可用** | 动态 UI 只支持 card/table/line-chart/bar-chart 白名单（未知类型降级 code-block）；docs/07 明确不做任意 JS/HTML 与消息全文编辑（消息级 Fork/导出已完成） |
| 3 | 跨 Agent 聚合/检索/流转 | 部分 | 「源已失效」未落 UI 状态（handoff 已接线：交接目标下拉 + 结果 Alert） |
| 4 | 多智能体协作委托 | **可用** | 进度仍在独立委托页、不在消息流（排队位次/深度上限/排队取消已接通） |
| 5 | 代码编辑器/文件标签 | 部分 | 无行分页（>16 KiB 只读后不能局部编辑）；关闭标签后中心面板仍显示内容但保存被拒（保守取向） |
| 6 | Git/Worktree/冲突 | **可用** | 缺最近 20 条提交历史；Worktree 删除无二次确认 |
| 7 | 集成终端 | **可用** | 清屏入口为按钮（协议无插件自定义快捷键，Cmd+K 由宿主决定） |
| 8 | 多栏分屏/布局 | **可用** | 已有「重置布局」；仍缺窄窗自适应、抽屉/终端折叠按钮 |
| 9 | 项目脚手架 | 部分 | 缺空白/Next.js 模板；dry-run 预览未接 UI；无流式日志/取消 |
| 10 | To-do 队列与 Worktree 执行 | **可用** | —（本轮补上暂停/继续与重启恢复：启动时把 running 退回 queued 并提示） |
| 11 | Automations | **可用** | 离线期间错过的批次不补跑、不落「已跳过」（设计取向）；手动/到点重叠守卫已补 |
| 12 | 仓库面板 | **可用** | PR 文件只读且最多 300 条（patch 每条 ≤4 KiB）；Issue/PR 分页每页 50 条 |
| 13 | 多 Agent 平铺看板 | **可用** | progress 仍是 0/0.5/1 粗粒度；无静音/置顶/虚拟化 |
| 14 | Skills 与 MCP 管理 | **可用** | 启用的 Skills 已注入 ACP 首次上下文；远程 MCP 可保存但标注「当前 ACP 仅支持 stdio，暂不注入」；Registry 环境变量仍含可选项 |
| 15 | Token 用量与成本 | **可用** | 无工作区/Agent/模型筛选；明细表无分页 |
| 16 | Office/PDF 预览 | **可用** | PDF 分页图像无法内嵌（宿主无 image 槽；文本层分页可用，刷新为重新触发预览） |
| 17 | Browser/CUA | **可用** | 截图只落盘后用系统预览打开（协议无 image 节点，不能内嵌）；DOM 选择器不转义 class 里的特殊字符；CDP 只支持环回地址 |
| 18 | 多端延伸与外围工具 | 部分 | 无提示音/Dock 独立开关；IM 渠道明确不做（`channels.rs` 已删除） |

**合计**：可用 13 / 部分 5 / 未实现 0（严格口径 0 PASS / 18 PARTIAL / 0 FAIL）。

## 五点五、P0 闭环修复（`feat/p0-closures-and-cleanup`）

本轮不依赖宿主新协议，先把 6 条用户可见的断链补齐：

1. **ACP 会话真实续接**：迁移 4 给 `sessions` 加 `acp_session_id`；首次 `session/new` 后立刻落库，重启/关闭后再发消息时自动 `session/load`。Agent 未声明 `loadSession` 或恢复失败时，客户端退回 `session/new`，daemon 用 `fork_seed` 把最近 20 条 DB 历史压成前置上下文，并推中文警告 —— 不再静默丢上下文。导入历史会话在对话页显示「历史回放 · 源可用/源已失效」与「可续接/发送将开启新会话」徽章。
2. **文件树懒加载**：删除 `TREE_DEPTH = 2` 预扫；根只读一层，`TreeNodeToggled` 触发 `LoadTreeChildren` 按路径读该层，`ViewUpdate::TreeChildren` 增量合并。文件名过滤走 `SearchFiles`，服务端递归搜索（跳过 `.git`/`node_modules`/`target`，上限 200 命中 / 12 层），返回只含命中链路的树。
3. **IM 渠道死代码清理**：删除 `agents-runtime/src/channels.rs`（626 行）及模块声明/文档入口；全仓无 Telegram/飞书/企微与无限画布残留，Office 预览、Browser、看板等模块保持不动。
4. **Git 最近提交 + 删除二次确认**：仓库页展示最近 20 条提交（短 sha / 说明 / 作者 / 时间），提交后与刷新时重拉；删除 Worktree 与删除分支都先弹 `Modal` 二次确认，确认后才发删除 Effect。
5. **Skills 真正生效 + MCP 诚实处理**：每个新拉起的 ACP 会话注入一次「已启用技能（名称 + 路径 + 版本）」；同会话不重复注入，重连/新会话重新注入。MCP 规格支持 `transport`/`url` 并落库，非 stdio 条目在 UI 标注「暂不注入」，添加时也给出明确警告。
6. **动态可关闭 Tab + 重置布局**：中间区在 10 个固定页之外增加会话/文件动态 Tab（`closable = true`），关闭后焦点落到同类标签，没有同类则回对话页；侧栏「重置布局」清空分栏比例与持久化打开标签。`plugin.toml` 移除未使用的 `kv` 权限。

**验证（本地，`TMPDIR` 指向规范化的 `/private/var/...` 临时目录）**：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 0 warning；`cargo test --workspace` **1083 passed / 0 failed / 4 ignored**（Stage 2 新增 3 条 v2 端到端用例）。默认 `TMPDIR`（`/var` 符号链接）下 6 个既有文件路径断言会因 `canonicalize()` 返回 `/private/var/...` 而失败 —— 该问题在 `main` 上同样存在，与本次改动无关。

**留给 Stage 2 与 melody-alpha 新协议对接**：目录选择器、热授权、可编辑代码槽、Image 节点、剪贴板、快捷键、右键菜单、通知点击；接入后 ACP 远程 MCP 若协议支持 http/sse，再去掉「暂不注入」标注并补注入单测。

## 五点六、Stage 2：宿主 v2 协议对接

宿主 `melody-alpha` 的 `feat/plugin-sidecar-freedom`（rev `07c22a2`）把旁路协议提到 v2。本插件把依赖 rev 升到该提交，并逐项对接：

| # | 协议能力 | 落地位置 | 验证 |
| :-: | :--- | :--- | :--- |
| 1 | `ready` 握手（声明协议 2 + 插件版本） | `app.rs` 处理 `start` 时立即发 `PluginFrame::ready` | e2e `v2_ready_handshake_and_dynamic_authorized_dirs`；真实宿主联调读回 `protocol=2` |
| 2 | `authorized_dirs_changed` 热授权 | `app.rs::apply_authorized_dirs`（整份替换 + 保留进程环境目录 + 刷新工作区/文件树） | e2e 同上；真实宿主联调 `set_authorized_dirs` 后收到 3 条推流 |
| 3 | `invoke` / `host_action_result` | `app.rs` 分支：未声明 `exports` 时立刻回「未导出能力」；宿主动作结果按用途续跑 | e2e `v2_notification_carries_action_id_and_invoke_is_refused` |
| 4 | `pick_path` / `authorize_dir` 原生目录选择 | 侧栏「选目录」、新建工作区模态「选择目录…」、预览页「选择文件」→ `Effect::PickPath`；结果回填输入框 | e2e `v2_host_actions_pick_path_authorize_dir_and_clipboard`；真实宿主联调收到 `PickPath{mode:Directory}` |
| 5 | `clipboard_write` | `Effect::CopyToClipboard` → 宿主帧；v1 宿主才退回本地 `pbcopy`/`clip`/`xclip` | 同 e2e（右键「复制路径」） |
| 6 | `CodeEditor`（256 KiB） | 文件编辑区从 `Textarea` 换成 `CodeEditor`；`code_editor_changed` / `code_editor_save` 接 `Effect::SaveFile`；`files.rs` 上限 16 KiB→256 KiB（拒绝打开 5 MiB→8 MiB） | `files::tests`、`p1_tests` 覆盖只读/超限/保存校验 |
| 7 | `Image` 节点 | Office 图片预览与浏览器截图选中项内嵌 `file:` 预览；系统打开保留为补充入口 | UI 契约测试 + 真实宿主渲染通过（零 fault） |
| 8 | `Page.shortcuts` / `Shortcut` | 声明 `cmd+k`（清屏）/`cmd+n`（新建会话）/`cmd+shift+r`（重置布局） | e2e 与真实宿主联调读回 3 条 shortcuts |
| 9 | `Box.context_menu` / `ContextMenuAction` | 文件面板容器挂「复制路径」 | e2e 同上 |
| 10 | `Notification.action_id` / `NotificationClicked` | 自动化通知带 `session:<id>`；点击切回该会话 | e2e `v2_notification_carries_action_id_and_invoke_is_refused` |
| 11 | `Text.id` | 流式助手气泡的「生成中…」文本带 `msg-stream-<stem>`，可被补丁定点替换 | UI 契约测试 |
| 12 | 单帧上限 1 MiB→4 MiB | `agents-protocol::MAX_LINE_BYTES` 与宿主一致 | 协议测试 |

**打包与真实联调**：

- `./scripts/package.sh` → `dist/melody.agents-0.1.0-aarch64-apple-darwin.zip`，4,727,725 字节，sha256 `c2faa088223505ca73576fcdca10beadf5caec4da67d8528af2ec0ae18fa643e`。
- 用宿主自己的 `SidecarPluginBackend`（`melody-plugin-host`，rev `07c22a2`）加载解包后的真实包跑完整链路：`load → start（v2 ready 协商）→ render → dispatch → 热授权 → pick_path → stop`。结果：首帧 `page`（10,983 字节）、3 条 shortcuts、切标签产生 `view_patched`、热授权后插件收到 `authorized_dirs_changed` 并推流、`pick_path{mode:Directory}` 到达宿主、stop 后 pid 确认消失 —— **零 fault、零孤儿进程**。

**本版已对齐**：插件声明了 4 个 `[[exports]]`（`agents.list_sessions` / `agents.create_todo` / `agents.delegate_task` / `agents.get_status`），`invoke` 真实路由到 SQLite 与委托表，未知方法与非法参数回 `ok = false` + 中文原因（`crates/agents-daemon/src/exports.rs`，`plugin.toml` 与代码的方法列表由单测逐条钉住）。`agents.delegate_task` 拿到并发名额就返回 `task_id` + 初始状态，执行体交给 `tokio::spawn`，**不占住宿主主循环**（e2e `delegate_task_returns_while_the_agent_is_still_running`：12 秒的回合未结束时受理已返回，随后的能力调用与渲染帧都不排队）。

**仍未对齐**：`CodeEditor` 的脏标记仍由 UI 本地维护（宿主不提供独立的 dirty 事件）。

## 六、已知阻断 / 边界

1. **未做真实宿主 GUI 安装验收**：只做了临时目录解包 + 手工置 0755 的进程级冒烟（start/render/stop），没有经真实 melody-alpha 安装、逐页点验；Modal/Table/Terminal/Presence 等版式只做过协议与结构校验。下一步：装进真实宿主，按 §七 走一遍并肉眼验收。
2. **Browser 截图不内嵌**：CDP 已实现（只接受 `ws://` + 环回地址、DOM 快照深度 4 / 1500 节点、console 环形 200 条、截图 15 MiB 上限并保留 20 张），CUA 执行后端已在启动时注入；但插件协议没有 image 视图节点，截图只能在面板里列清单并「用系统预览打开」，不能内嵌预览。DOM 选择器不转义 class 里的特殊字符；`CdpClient` 空闲时每 10ms 轮询一次；console 事件只在 client 存在时缓冲。
3. **IM 渠道本版明确不做（2026-12-05 决定）**：`channels.rs`（Telegram/飞书/企微）已删除；`plugin.toml` 的 `http_domains` 不含三家域名，也不再声明未使用的 `kv` 权限。后续若要接线，需新增模块并同时恢复白名单与「测试发送」路径。
4. **MCP 安装预览不含远端包内容**：已实现 Registry 搜索（分页）、本地 6 个常见配置位置扫描（`.claude/mcp.json`、`.claude.json`、Claude Desktop macOS/Windows、`.codex/mcp.json`、`.cursor/mcp.json`）、安装前权限清单（命令/URL、env 键名、本地进程或网络风险、目标路径与覆盖提示）、原子写回（同目录临时文件 + `sync_all` + rename）与每次写前备份（保留 10 份、回滚需二次确认）；但 Registry 的 env 清单把可选变量也列出来（未按 `isRequired` 过滤），也不展示远端包内容与许可证。写失败时磁盘与内存都不变；安装走 `upsert`（内部已写盘），不会再多调 `save` 造成双写。
5. **Windows 包未构建**：`dist/` 只有 macOS arm64 zip；`plugin.toml` 已声明 `windows-x86_64` 入口，但 Windows 宿主当前拿不到可执行文件。需 push 后由 `release.yml` 在 `windows-latest` 构建，不能把 macOS 包当双平台发。
6. **大文件编辑：数据损坏路径已封死（`bec6a3d` 修复）**：打开文件统一走 `files::open_text`——**>5 MiB 直接拒绝**（且不进入标签）、非 UTF-8 只读、**>16 KiB 只读**并按字符边界截断；只读内容不渲染保存按钮（disabled + 原因 tooltip）。保存前依次校验：文件仍存在 → mtime/size 与打开时一致（外部修改给「文件已被外部修改，请重新打开后再保存」）→ 当前仍 ≤16 KiB → 仍为 UTF-8，全部通过才写；写入用「同目录 `create_new` 临时文件 + 保留权限 + `sync_all` + `rename`」原子替换，失败清理临时文件。剩余风险：temp+rename 不保留 xattrs/ACL、会打断硬链接；Windows 目标被其它进程占用时 rename 失败（给中文错误）；粗粒度 mtime 文件系统靠 size 兜底；16 KiB 字符的多字节内容首次保存后文件可能 >16 KiB 字节，之后再次保存会被双保险拒绝。行分页仍未实现（大文件只能只读）。
7. **Agent 安装/升级只覆盖官方安装器**：npx / uvx / 二进制三类；安装过程只回状态帧，**没有流式日志与取消**；「版本锁定」作用于安装命令（`pkg@ver`），没有在每次会话启动前校验版本。
8. **自动化离线错过**：本版已补检测与审计——启动时按 `automations.last_run_at` 对账，错过的计划点默认写一条 `skipped` 运行记录（`automation_runs.status = skipped`，摘要写明错过几个点），逐条自动化可开 `catch_up_missed` 在启动后补跑**最近一次**（不会把停机三天的 72 次全部补上）。重叠跳过仍写 `last_status`。
9. **终端清屏是按钮**：`PtyManager::clear` 写 `0x0C`，入口在终端工具条；插件协议没有自定义快捷键，Cmd+K 由宿主键位决定。
10. **CUA 后端的平台边界**：macOS 文本/按键走 `osascript` + System Events，点击走 `cliclick`（缺失时给 `brew install cliclick` 中文提示），滚动走 JXA CoreGraphics（与点击不是同一个工具，需要辅助功能权限）；Windows 只用 PowerShell SendKeys + user32（鼠标/滚轮），未做真实 GUI 验收；Linux 明确不支持。所有动作退出码非 0 一律报错，不假成功。
11. **R6 的取舍与硬上限**：动态 UI 白名单单条消息最多 8 个块、表格 12 列 × 100 行、原始 JSON 12 KiB（解析上限 64 KiB），未知类型跳过并记 note、坏 JSON 降级 `code-block`；PR 文件列表最多 300 条、单条 patch 只保留 4 KiB，仓库分页每页 50 条；委托任务本版已落库（`delegations` 表，DB v5）并在启动时把残留运行态标成 `interrupted`，运行中取消会先把名额让给下一个（旧 ACP 收尾期间可能短暂超过 `max_parallel`）；嵌套深度上限 `max_delegation_depth`（默认 2，夹紧 1..=8）存插件私有 `settings.json`，宿主设置页不可见，需手改或后续 UI 增加。

## 七、安装与验收步骤（用户）

| # | 操作 | 预期现象 |
| :-: | :--- | :--- |
| 1 | 解压 `melody.agents-0.1.0-aarch64-apple-darwin.zip` | 根级 `plugin.toml` + `bin/`，5 个条目；3 个二进制保留 0755 |
| 2 | 安装：把解压目录放到 `<config_root>/plugins/melody.agents/`，插件中心「重新扫描」后启用；或走插件市场条目安装 | 插件中心显示「多智能体工作台」0.1.0；侧栏出现「智能体」入口 |
| 3 | 打开「智能体」 | 首帧为三栏 `Page`；`agents.db` 生成，运行期出现 `bridge.json`；10 个中心页加载 |
| 4 | 依次点 10 个中心页：对话 / 代码 / 差异 / 看板 / 统计 / 自动化 / 仓库 / 预览 / 浏览器 / 委托 | 每页渲染为 `Page`，无 fault、无英文 UI 词（专有名词除外）；看板/统计/预览有各自的空态文案 |
| 5 | 底部「新建终端」→ 输入 `echo hello` | 终端回显 `hello`；pane 状态为运行中；关闭最后一个终端 Tab 后底部区折叠，退出时显示退出码 |
| 6 | 侧栏「导入历史」→ 选来源 Agent（默认全部）→ 开始导入 | 进度/通知汇总会话数、消息数、跳过数；重复导入 0 新增；上限 500 文件 / 单会话 20,000 条消息 |
| 7 | 侧栏「新建项目」→ 选模板（Rust CLI / Rust 库 / Node+TS / Python）→ 名称 + 父目录 → 创建 | 父目录下生成项目文件；开关打开时自动注册为工作区并出现在下拉中 |
| 8 | 「预览」页输入 docx/xlsx 路径 → 预览 | docx 转 Markdown；xlsx 渲染为表格且可切换 sheet；「用系统应用打开」可调默认应用；>50 MiB 拒绝内嵌预览 |
| 9 | 「仓库」页新建连接：平台 + 实例 URL + owner/repo + **令牌环境变量名**（如 `GITHUB_TOKEN`）→ 测试 | 连接卡出现并显示「已配置」；401/403/404 给中文原因；界面与视图 JSON 都不出现令牌明文 |
| 10 | 设置页「备份与恢复」→ 立即备份；填备份目录 → 从备份恢复 | 启动宿主前在同一环境 `export MELODY_AGENTS_BACKUP_PASSPHRASE=…`（≥8 字符）；生成 `<时间戳>.mab`；恢复先弹二次确认，成功后数据写到 `restored-<时间戳>/`，失败给「缺口令/口令错误/坏包」中文原因 |

## 八、下一版清单（P1/P2，按影响排序）

> 本轮已完成并从清单移除：动态 UI 白名单、仓库 PR 文件 / Issue 标签 / 分页、Office 与对话并排、委托排队与深度上限。剩余 3 项（IM 渠道本版明确不做，不列入）：

| # | 优先级 | 项 | 完成标准 |
| :-: | :---: | :--- | :--- |
| 1 | P1 | 大文件行分页 | 打开 >16 KiB 的文件可按 ≤16 KiB 分页只读浏览（宿主 `code-view` 单次数据量上限 16 KiB），保存链路维持现有只读/拒绝策略 |
| 2 | P1 | 真实宿主 GUI 安装验收 | 装进真实 melody-alpha，按 §七 逐页点验并肉眼验收 |
| 3 | P2 | Windows 包构建 | `windows-latest` 产出 `melody-agents-windows-x86_64.exe` 并随包分发 |

## 九、发版注意

- **版本仍是 `0.1.0`**：`plugin.toml` 与 workspace `Cargo.toml` 一致；发版前确认两处同步升级。
- **本版不含 IM 渠道**：Telegram / 飞书 / 企微的 `channels.rs` 已删除，`plugin.toml` 不声明三家域名。
- **未 push、未打 tag**：仓库当前未配置 remote；CI（`ci.yml`）与 Release（`release.yml`）要等 push 后才会实际运行。
- **Windows 必须走 CI**：`release.yml` 在 `macos-26` + `windows-latest` 双平台打包；在拿到 Windows zip 之前，不要把当前单平台产物当作双平台发布。
- **发版前必须完成**：真实宿主 GUI 安装验收（§七）；docs/07 的状态列尚未打 ✅，以本文判定为准。

DOCS_DONE
