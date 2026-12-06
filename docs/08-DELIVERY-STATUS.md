# 08. 交付状态与验收说明（melody.agents 0.1.0）

> 基线：`2ee83f8`（`origin/main`，已合入 PR #1、PR #2、PR #3 与 PR #4），版本 `0.1.0`，宿主协议依赖 `melody-plugin-api` 对齐 `Lhy723/melody-alpha` `main`（`d4b0ce2`）。
>
> Wave 2 与首轮实机 GUI 修复已合入 `main`：
> - **PR #1（`4af81ed`）**：委托持久化与对话流进度卡、能力总线 `[[exports]]`、远程 MCP（`http`/`sse`）注入、Cron 离线漏跑检测与逐条补跑、Token 四维筛选与分页、导入历史原地续接、本地 HTTP Bearer token 认证与 Docker headless 部署、Office 新建与基础编辑；
> - **PR #2（`460f77d`）**：宿主文件拖放附件 / 页面级拖放边界校验与多窗口独立浮窗（会话 / 文件编辑器 / 终端）；
> - **PR #4（`2ee83f8`）**：首轮真实宿主 GUI 排查与修复——事件统一置脏立即整树推流、消息窗口线性批量裁剪、选目录授权直切/创建工作区、单弹窗互斥、可关闭去重横幅（上限 2 条）、Composer 去重与取消、无终端自动折叠为单行、Lucide 图标对齐与主区 7 项中心标签收敛。
>
> 判定口径（三档）：
> - **可用（关键行为 PASS）**：docs/07 该域核心用户路径可达，且有真实断言测试；
> - **部分**：核心路径可用，但 docs/07 仍有 1–3 条用户可见行为缺失；
> - **未实现**：整块能力缺失。
>
> 交付线口径：**关键行为 13 PASS / 5 PARTIAL / 0 FAIL**；严格口径（docs/07 每条都满足）：**0 PASS / 18 PARTIAL / 0 FAIL**。验收判定：**有条件交付（内部 alpha）**，未达到「18 域完成版」。

## 一、这是什么

`melody.agents`（「多智能体工作台」）是 melody-alpha 的 **Tier 2 Native Sidecar** 插件：宿主按 `plugin.toml` 拉起本机 `bin/melody-agents-macos-aarch64`（或 `bin/melody-agents-windows-x86_64.exe`），通过 stdin/stdout 的 NDJSON 帧（旁路协议 v2）交换视图树与事件。

- 纯 GPUI 原生三栏工作台（`ViewNode::Page` + `Split` + `Tabs` + 独立子窗口/浮窗），**零 WebView**；
- **无登录/注册**、**无桌面宠物**；全中文界面，颜色只用宿主 `TokenPalette` 语义色；
- 目标覆盖 Codeg v0.50.2 除登录/宠物外的 18 个功能域；当前版本 0.1.0，完成度见 §五。

| # | crate（包名） | 职责 | 二进制 |
| :-: | :--- | :--- | :--- |
| 1 | `agents-protocol` | NDJSON 帧（含 v2 宿主动作/拖放/多窗口）、ViewNode/UiEvent/补丁重导出、桥接帧、pane 规则 | — |
| 2 | `agents-db` | SQLite（WAL + FTS5）Schema、迁移（v5）、仓储 | — |
| 3 | `agents-acp` | ACP stdio JSON-RPC（含 stdio/http/sse MCP）、内置 Agent 预设注册表、26 个历史解析器 | — |
| 4 | `agents-git` | Git/Worktree/Diff 与冲突写回、四平台仓库 API | — |
| 5 | `agents-runtime` | PTY、Cron、Skills/MCP、Token、脚手架、Office 读写、Browser CDP/CUA、HTTP 服务与备份 | — |
| 6 | `agents-ui` | 三栏状态机、`ViewNode` 树、增量补丁、Canvas 图表、拖放路径过滤与子窗口视图 | — |
| 7 | `agents-daemon` | 主 Sidecar：帧调度 + 子窗口注册表 + 能力导出 + 编排全部 crate | `melody-agents` |
| 8 | `agents-mcp` | stdio MCP Server，经本地桥接委托任务 | `melody-agents-mcp` |
| 9 | `agents-cli` | 命令行：stdin 管道 + JSON 事件流 | `melody-agents-cli` |

## 二、交付数字

### 2.1 测试（`cargo test --workspace`，基线 `main` `2ee83f8` 实测）

| crate | passed | 备注 |
| :--- | ---: | :--- |
| agents-acp | 116 | 另 1 条 `lib.rs` doc-test 标 `ignore` |
| agents-cli | 48 | — |
| agents-daemon | 263 | 含子窗口、能力总线端到端及 PR #4 推流/裁剪/切工作区用例 |
| agents-db | 76 | 75 单元/集成 + 1 doc-test |
| agents-git | 119 | 另 1 条 `lib.rs` doc-test 标 `ignore` |
| agents-mcp | 57 | — |
| agents-protocol | 39 | 另 1 条 `lib.rs` doc-test 标 `ignore` |
| agents-runtime | 171 | — |
| agents-ui | 277 | 含 `gui_interactions.rs` 回归用例；另 1 条 `lib.rs` doc-test 标 `ignore` |
| **合计** | **1166 passed / 0 failed / 4 ignored** | 单元与集成 **1165 passed / 0 failed / 0 ignored** |

增量明细：
- **PR #1（Wave 2 核心能力）**：较上版 1063 增加 69 → 1132（`delegations` 表与仓储、`[[exports]]` 能力总线、远程 MCP 序列化、Cron 漏跑检测、Token 四维筛选与分页、导入原地续接、Bearer 认证、Office 写入）；
- **PR #2（文件拖放与多窗口/独立浮窗）**：较 1132 再增 21 → 1153（`agents-protocol` +2 子窗口/拖放帧校验、`agents-ui` +9 拖放路径边界/页面级与输入框拖放/多窗口状态机、`agents-daemon` +10 子窗口注册表与 `open_window`/`update_window`/`close_window`/`WindowClosed` 端到端回路）；
- **PR #4（首轮实机 GUI 交互与布局修复）**：较 1153 再增 13 → **1166**（`agents-ui` +10：`crates/agents-ui/tests/gui_interactions.rs` 覆盖本地事件置脏重绘、单弹窗互斥与关闭重绘、设置弹窗去重关闭按钮、通知去重/上限 2 条/可关闭、错误单次展示、Composer 去重与无会话隐藏标签行、终端区折叠与展开、Select 选中值合法性、主区 7 项中心标签收敛及标准 Lucide 图标名校验；`agents-daemon` +3：`app.rs` 覆盖本地 UI 事件立即推流、消息窗口线性批量裁剪 `proportional_keep` 与选目录授权后直切已有工作区）。

### 2.2 四条门禁（基线 `main` `2ee83f8` 实测）

| 命令 | 结果 |
| :--- | :--- |
| `cargo fmt --all --check` | 退出码 0，全绿 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 退出码 0，0 warning |
| `cargo test --workspace` | 退出码 0，1166 passed / 0 failed / 4 ignored（单元与集成 1165/0/0） |
| `./scripts/package.sh` | PR #1 / PR #2 / PR #4 合入后尚未重打包（发版前需重打最新 zip 并由 `release.yml` 构建双平台包） |

### 2.3 仓库与提交里程碑

| 项 | 值 |
| :--- | :--- |
| 远端仓库 | `https://github.com/Lhy723/melody-plugin-agents`（`origin` 已配置并持续推送） |
| Stage 2 基线 | `93f3eb6`（宿主 v2 协议对接完成） |
| Wave 2 PR #1 | `4af81ed`（`Merge pull request #1 from Lhy723/feat/wave2-core-capabilities`） |
| Wave 2 PR #2 | `460f77d`（`Merge pull request #2 from Lhy723/feat/wave2-drop-and-multiwindow`，`melody-plugin-api` 切回 `melody-alpha` `main` `d4b0ce2`） |
| 文档同步 PR #3 | `990d5ca`（`Merge pull request #3 from Lhy723/docs/wave2-docs-sync`） |
| GUI 修复 PR #4 | `2ee83f8`（`Merge pull request #4 from Lhy723/fix/gui-interactions-and-polish`，提交 `27b9b7e`） |
| CI 状态 | `.github/workflows/ci.yml` 已启用（`macos-26` + `windows-latest` 双平台跑 fmt / clippy / test；纯文档改动命中 `paths-ignore`） |
| 发布状态 | **未打 tag、未发 Release** |

## 三、产物（上一打包基线参考）

> 注意：下表为 PR #1 / PR #2 / PR #4 合入前的 macOS arm64 打包基线数据；当前 `plugin.toml` 已新增 4 个 `[[exports]]`（7,275 B），主区中心标签已于 PR #4 收敛为 7 项，尚未重跑 `./scripts/package.sh`，正式发版前需重打最新 zip、刷新包体与 SHA-256 并重新执行验收。

| 项 | 值（上一打包基线） |
| :--- | :--- |
| 文件 | `dist/melody.agents-0.1.0-aarch64-apple-darwin.zip` |
| 大小 | 4,727,725 B（约 4.5 MiB，上限 32 MiB） |
| SHA-256 | `c2faa088223505ca73576fcdca10beadf5caec4da67d8528af2ec0ae18fa643e` |
| 条目数 | 5（根级 `plugin.toml` + `bin/` 下 3 个 0755 二进制，上限 64） |

**进程级冒烟（上一打包基线）：12/12 PASS**（解包后的 release 二进制，隔离临时目录模拟安装）：`start` 应答 ok → `bridge.json` 启动存在 → `agents.db` 生成 → `render` 应答 ok → 根节点 `page` → center-tabs 为 `Tabs` 且恰好 10 页（`center-tab-conversation/code/diff/board/tokens/automations/repo/office/browser/delegations`）→ 10 个中心页逐页切换后均正常渲染 → `stop` 应答 ok → 退出码 0 且 ≤2s → `bridge.json` 已清理 → stdout 全部为合法 JSON → stderr 无 panic。`agents-protocol` 的 `manifest` 集成测试校验 `plugin.toml` 全部 7 条 `http_domains`（含 `registry.modelcontextprotocol.io`）与 4 个 `[[exports]]`。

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
- **协议与桥接现状**：
  - 宿主 ↔ daemon：Sidecar NDJSON 协议 **v2**（`SIDECAR_PROTOCOL_VERSION = 2`、`MAX_LINE_BYTES = 4 MiB`），已完整对接 `ready` 握手、`authorized_dirs_changed`、`invoke`/`[[exports]]`、`pick_path`/`authorize_dir`/`clipboard_write`、`FilesDropped` 与 `open_window`/`update_window`/`close_window`/`WindowClosed`（完整契约见 [03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md](03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md)）；
  - 伴生进程 ↔ daemon：本地回环 TCP NDJSON 桥接（`BRIDGE_PROTOCOL_VERSION = 1`，见 `$MELODY_CONFIG_DIR/bridge.json`）；
  - 可选本地 HTTP/WS 服务：默认关闭，开启后通过 `Authorization: Bearer <token>`（WS 亦支持 `?token=`）鉴权，支持配置监听地址供 Docker headless 部署使用（详见 [DOCKER-DEPLOYMENT.md](DOCKER-DEPLOYMENT.md)）。

| 数据 | 位置 | 说明 |
| :--- | :--- | :--- |
| SQLite | `$MELODY_CONFIG_DIR/agents.db` | WAL + `foreign_keys=ON` + `busy_timeout=5000ms`；FTS5 `messages_fts`；**迁移 v5**（v4 新增 `sessions.acp_session_id`，v5 新增 `delegations` 表与 `automations.catch_up_missed` 列），共 **16 张业务表**（见 `crates/agents-db/src/schema.rs::BUSINESS_TABLES`） |
| 插件设置 | `$MELODY_CONFIG_DIR/settings.json` | 原子写；secret-like 键名跳过；启动合并：Schema 默认 → 持久值 → 宿主显式值 |
| 本地桥接 | `$MELODY_CONFIG_DIR/bridge.json` | `{port, protocol: 1, pid}`；仅绑定 `127.0.0.1`，unix 权限 0600；daemon 退出时清理 |
| Worktree | `$MELODY_CONFIG_DIR/worktrees/` | 会话 / 待办的隔离工作树 |
| 备份 | `$MELODY_CONFIG_DIR/backups/<时间戳>.mab` | Argon2id + XChaCha20-Poly1305；恢复写到 `restored-<时间戳>/`，不覆盖运行中配置 |

`$MELODY_CONFIG_DIR` 由宿主在 `start` 帧注入，是插件私有目录；上面的路径都不会写到用户仓库里。

## 五、18 域状态

按 docs/07 域顺序。判定为**关键行为口径**；PASS 域仍有少量 docs/07 条目未满足，所以严格口径仍是 0 PASS。以下逐条对照 `origin/main`（`2ee83f8`）真实源码核对更新。可用 13 个为：富结构化对话（2）、委托（4）、Git（6）、终端（7）、布局（8）、待办（10）、Automations（11）、仓库（12）、看板（13）、MCP（14）、Token（15）、Office（16）、Browser（17）。

| # | 域 | 判定 | 当前现状与仍缺项（按真实源码核对） |
| :-: | :--- | :--- | :--- |
| 1 | 统一 ACP 接入与管理 | 部分 | 检测状态/版本/能力集与真实 `session/load` 续接已完备；仍缺安装/升级流式日志与取消，版本锁定只作用于安装命令、未在会话启动前校验 |
| 2 | 富结构化对话 | **可用** | 动态 UI 支持 card/table/line-chart/bar-chart 白名单（未知类型降级 code-block）；已支持消息级 Fork/导出、拖放文件转附件、独立窗口/浮窗弹出；docs/07 明确不做任意 JS/HTML 与消息全文编辑 |
| 3 | 跨 Agent 聚合/检索/流转 | 部分 | 导入历史已读取源 Agent 原生会话 id 并支持原地续接，对话页已展示「历史回放 · 源可用/源已失效」与 handoff 交接；仍缺跨来源持续增量同步与外部会话实时监听 |
| 4 | 多智能体协作委托 | **可用** | 委托已落库（`delegations` 表，DB v5）并支持重启中断恢复、主对话流内嵌进度卡、`[[exports]]` `agents.delegate_task` 异步受理、排队位次/深度上限/取消/steer；嵌套深度上限 `max_delegation_depth` 仍仅存插件私有 `settings.json` |
| 5 | 代码编辑器/文件标签 | 部分 | 已接入宿主 `CodeEditor`（编辑上限 256 KiB，`>256 KiB` 截断只读、`>8 MiB` 拒绝打开）、动态可关闭 Tab 与独立窗口/浮窗弹出；仍缺大文件行分页；关闭标签后中心面板仍显示内容但保存被拒（保守取向）；脏标记由 UI 本地维护 |
| 6 | Git/Worktree/冲突 | **可用** | 最近 20 条提交历史、删除 Worktree/分支二次确认与冲突写回均已落地；仍缺交互式 rebase/cherry-pick 与行级 hunk 暂存 |
| 7 | 集成终端 | **可用** | 已支持 `cmd+k` 快捷键（`Page.shortcuts`）与工具条清屏按钮，以及独立窗口/浮窗弹出；Windows ConPTY 回显与 `close` 句柄问题未打通（终端用例仅 Unix 运行） |
| 8 | 多栏分屏/布局 | **可用** | 已有「重置布局」（含 `cmd+shift+r` 快捷键）、独立原生子窗口/置顶浮窗（会话 / 文件编辑器 / 终端）以及「无终端或关闭最后一个终端时底部自动折叠为单行」（PR #4 落地，不占纵向 Split）；主区中心标签条已收敛为 7 项（代码 / 差异 / 仓库由右栏承载，单页路由仍可直达）；仍缺窄窗自适应、右抽屉手动折叠按钮以及有活跃终端时的手动折叠开关 |
| 9 | 项目脚手架 | 部分 | 缺空白/Next.js 模板；dry-run 预览未接 UI；无流式日志/取消 |
| 10 | To-do 队列与 Worktree 执行 | **可用** | 暂停/继续、重启恢复（启动时把 running 退回 queued 并提示）及 `[[exports]]` `agents.create_todo` 外部入队均已接通 |
| 11 | Automations | **可用** | 已补离线漏跑检测（写 `skipped` 审计记录）与逐条 `catch_up_missed` 补跑（启动后补跑最近一次）、手动/到点重叠守卫及通知点击回跳会话（`Notification.action_id`） |
| 12 | 仓库面板 | **可用** | PR 文件只读且最多 300 条（patch 每条 ≤4 KiB）；Issue/PR 分页每页 50 条 |
| 13 | 多 Agent 平铺看板 | **可用** | progress 仍是 0/0.5/1 粗粒度；无静音/置顶/虚拟化 |
| 14 | Skills 与 MCP 管理 | **可用** | 启用 Skills 注入 ACP 首次上下文；stdio 与远程 MCP（`http`/`sse`）均已序列化注入 ACP `mcpServers`；MCP 安装预览仍不含远端包内容/许可证，Registry 环境变量未按 `isRequired` 过滤 |
| 15 | Token 用量与成本 | **可用** | 已补四维筛选（工作区 / Agent / 模型 / 时间范围）与用量明细分页；未配置定价表模型仅以提示标明未定价，明细行暂不支持点击直跳会话 |
| 16 | Office/PDF 预览 | **可用** | 已支持 `.docx`/`.xlsx`/`.pptx` 新建与基础编辑（原子写回，不含样式/图表/公式）及图片预览内嵌宿主 `Image` 节点；PDF 仍走文本层分页提取，暂不栅格化分页图像 |
| 17 | Browser/CUA | **可用** | 截图已通过宿主 `Image` 节点内嵌预览（「用系统预览打开」保留为补充入口）；DOM 选择器不转义 class 特殊字符；CDP 只支持环回地址；CUA 平台边界见 §六 |
| 18 | 多端延伸与外围工具 | 部分 | 已补本地 HTTP/WS 服务 Bearer token 认证、可配置监听地址与 Docker headless 部署；仍无提示音/Dock 独立开关；IM 渠道明确不做（`channels.rs` 已删除） |

**合计**：可用 13 / 部分 5 / 未实现 0（严格口径 0 PASS / 18 PARTIAL / 0 FAIL）。

## 五点五、P0 闭环修复（已合入）

不依赖宿主新协议，先补齐 6 条用户可见断链：

1. **ACP 会话真实续接**：迁移 v4 给 `sessions` 加 `acp_session_id`；首次 `session/new` 后立刻落库，重启/关闭后再发消息自动 `session/load`。Agent 未声明 `loadSession` 或恢复失败时退回 `session/new`，daemon 用 `fork_seed` 把最近 20 条 DB 历史压成前置上下文并推中文警告。导入历史会话在对话页显示「历史回放 · 源可用/源已失效」与「可续接/发送将开启新会话」徽章。
2. **文件树懒加载**：删除 `TREE_DEPTH = 2` 预扫；根只读一层，`TreeNodeToggled` 触发 `LoadTreeChildren` 按路径读该层，`ViewUpdate::TreeChildren` 增量合并。文件名过滤走 `SearchFiles`，服务端递归搜索（跳过 `.git`/`node_modules`/`target`，上限 200 命中 / 12 层），返回只含命中链路的树。
3. **IM 渠道死代码清理**：删除 `agents-runtime/src/channels.rs`（626 行）及模块声明/文档入口；全仓无 Telegram/飞书/企微与无限画布残留。
4. **Git 最近提交 + 删除二次确认**：仓库页展示最近 20 条提交（短 sha / 说明 / 作者 / 时间），提交后与刷新时重拉；删除 Worktree 与删除分支先弹 `Modal` 二次确认。
5. **Skills 真正生效**：每个新拉起的 ACP 会话注入一次「已启用技能（名称 + 路径 + 版本）」；同会话不重复注入，重连/新会话重新注入。
6. **动态可关闭 Tab + 重置布局**：中间区在固定页（PR #4 后主区收敛为 7 项，单页路由仍保留全量 10 项）之外增加会话/文件动态 Tab（`closable = true`），关闭后焦点落到同类标签，没有同类则回对话页；侧栏「重置布局」清空分栏比例与持久化打开标签。`plugin.toml` 移除未使用的 `kv` 权限。

## 五点六、Stage 2：宿主 v2 协议对接（已合入）

宿主 `melody-alpha` 将旁路协议升级至 v2（当前依赖已跟进至 `main` `d4b0ce2`），本插件逐项完成对接：

| # | 协议能力 | 落地位置 | 验证 |
| :-: | :--- | :--- | :--- |
| 1 | `ready` 握手（声明协议 2 + 插件版本） | `app.rs` 处理 `start` 时立即发 `PluginFrame::ready` | e2e `v2_ready_handshake_and_dynamic_authorized_dirs`；真实宿主联调读回 `protocol=2` |
| 2 | `authorized_dirs_changed` 热授权 | `app.rs::apply_authorized_dirs`（整份替换 + 保留进程环境目录 + 刷新工作区/文件树） | e2e 同上；真实宿主联调 `set_authorized_dirs` 后收到推流 |
| 3 | `invoke` / `[[exports]]` / `host_action_result` | `app.rs` + `exports.rs`：4 个导出能力真实路由到 SQLite 与委托表；宿主动作结果按用途续跑 | e2e 能力总线调用与委托异步受理测试 |
| 4 | `pick_path` / `authorize_dir` 原生目录选择 | 侧栏「选目录」、新建工作区模态「选择目录…」、预览页「选择文件」→ `Effect::PickPath`；结果回填输入框 | e2e `v2_host_actions_pick_path_authorize_dir_and_clipboard`；真实宿主联调 |
| 5 | `clipboard_write` | `Effect::CopyToClipboard` → 宿主帧；v1 宿主才退回本地 `pbcopy`/`clip`/`xclip` | 同 e2e（右键「复制路径」） |
| 6 | `CodeEditor`（256 KiB） | 文件编辑区从 `Textarea` 换成 `CodeEditor`；`code_editor_changed` / `code_editor_save` 接 `Effect::SaveFile`；`files.rs` 编辑上限 256 KiB、拒绝打开 8 MiB | `files::tests`、`ui_p1` 覆盖只读/超限/保存校验 |
| 7 | `Image` 节点 | Office 图片预览与浏览器截图选中项内嵌 `file:` 预览；系统打开保留为补充入口 | UI 契约测试 + 真实宿主渲染通过（零 fault） |
| 8 | `Page.shortcuts` / `Shortcut` | 声明 `cmd+k`（清屏）/`cmd+n`（新建会话）/`cmd+shift+r`（重置布局） | e2e 与真实宿主联调读回 3 条 shortcuts |
| 9 | `Box.context_menu` / `ContextMenuAction` | 文件面板容器挂「复制路径」 | e2e 同上 |
| 10 | `Notification.action_id` / `NotificationClicked` | 自动化通知带 `session:<id>`；点击切回该会话 | e2e 通知动作回跳用例 |
| 11 | `Text.id` | 流式助手气泡的「生成中…」文本带 `msg-stream-<stem>`，可被补丁定点替换 | UI 契约测试 |
| 12 | 单帧上限 1 MiB → 4 MiB | `agents-protocol::MAX_LINE_BYTES` 与宿主 `MAX_SIDECAR_FRAME_BYTES` 一致 | 协议测试 |

**仍未对齐**：`CodeEditor` 的脏标记仍由 UI 本地维护（宿主不提供独立的 dirty 事件）。

## 五点七、Wave 2 与首轮实机 GUI 修复（PR #1 / PR #2 / PR #4 已合入 `main`）

1. **委托持久化 + 主对话流进度卡 + 能力总线（PR #1）**：
   - 迁移 v5 新增 `delegations` 表，daemon 重启时把残留运行态标为 `interrupted`；主对话流按 `parent_session_id` 渲染内嵌委托进度卡；
   - `plugin.toml` 声明 4 个 `[[exports]]`（`agents.list_sessions` / `agents.create_todo` / `agents.delegate_task` / `agents.get_status`），与 `crates/agents-daemon/src/exports.rs` 由单测钉住；`agents.delegate_task` 拿到并发名额后立即返回 `task_id`，执行体交给 `tokio::spawn`，不阻塞宿主主循环。
2. **远程 MCP / Cron 漏跑 / Token 四维筛选 / 导入续接 / Headless / Office 写入（PR #1）**：
   - `agents-acp` 与 `effects.rs::mcp_row_to_acp` 统一序列化 `stdio` / `http` / `sse` 三类 MCP 注入 ACP `mcpServers`；
   - `automations.catch_up_missed`（DB v5）与 `cron.rs` 启动漏跑对账（默认写 `skipped`，开启开关则补跑最近一次）；
   - Token 页支持工作区 / Agent / 模型 / 时间范围四维筛选与用量明细分页；
   - 历史导入解析器提取源 Agent 原生会话 id，支持导入后原地续接；
   - `agents-runtime/src/server.rs` 补齐 `Authorization: Bearer <token>`（WS 支持 `?token=`）与可配置监听地址，配套 `Dockerfile` / `docker-compose.yml` / `docs/DOCKER-DEPLOYMENT.md`；
   - `agents-runtime/src/office/write.rs` 支持 `.docx` / `.xlsx` / `.pptx` 新建与基础编辑，原子写回。
3. **宿主文件拖放与多窗口/独立浮窗（PR #2）**：
   - 聊天输入框（`MentionInput.accept_drops`）、输入区容器与整页（`Page.drop_target`）接入 `UiEvent::FilesDropped`；UI 与 daemon 复用 `crates/agents-ui/src/dropped_paths.rs` 统一边界（单条 ≤512 字符、附件 ≤16 条、页面级 ≤64 条、去重，超长/超量给出中文提示，被拒路径不进入授权或文件系统访问）；
   - `crates/agents-daemon/src/windows.rs` 与 `app.rs` 接入宿主 v2 子窗口协议（`open_window` / `update_window` / `close_window` / `dispatch.window_id` / `WindowClosed`），会话 / 文件编辑器 / 终端支持「独立窗口 / 置顶浮窗 / 收回窗口」，单插件上限 `MAX_PLUGIN_WINDOWS = 8`（超限先在插件侧给中文提示）。
4. **首轮实机 GUI 交互与布局修复（PR #4）**：
   - **响应与性能**：本地 UI 事件统一置脏并由 daemon 立即整树推流（候选词查询 `MentionQuery` 不触发整树重绘）；超限消息裁剪改为线性批量裁剪（`proportional_keep`），选目录授权后直接切换已有工作区或创建新工作区；
   - **弹窗与通知**：弹窗单实例互斥（任意时刻最多渲染一个弹窗、`ModalClosed` 触发重绘、设置弹窗去除重复关闭按钮）；顶栏通知按内容去重、上限 2 条（`MAX_NOTICES = 2`）、每条带唯一 id 可单独关闭，错误统一归入通知横幅不再重复叠加；
   - **对话与输入区**：移除与宿主 `MentionInput` 重复的发送/中止按钮（忙碌时收到 `ComposerCancelled` 触发 `Effect::CancelTurn`，仅补宿主没有的「引导」按钮）；未选择会话时整行隐藏会话标签输入栏；
   - **布局与图标**：无终端或关闭最后一个终端时底部自动折叠为单行「终端 + 新建终端」（不占纵向 Split）；主区中心标签条（`CenterTab::STRIP`）收敛为 7 项（对话 / 看板 / 统计 / 自动化 / 预览 / 浏览器 / 委托），「代码 / 差异 / 仓库」由右栏承载（单页路由 `CenterTab::ALL` 仍可直达）；全仓图标对齐标准 Lucide kebab-case 命名。

## 六、已知阻断 / 边界

1. **已完成首轮真实宿主 GUI 排查与修复，待新一轮全量复验**：PR #4 已针对首轮实机宿主排查暴露的问题落地单弹窗互斥、可关闭去重横幅、Composer 去重与取消、无终端自动折叠、Lucide 图标对齐与主区 7 项中心标签收敛等修复；但尚未重打最新 zip 并在最新宿主上按 §七 对 Modal / Table / Terminal / Presence / 子窗口 / 拖放等完整路径完成新一轮复验。
2. **Browser / CDP 边界**：CDP 已实现（只接受 `ws://` + 环回地址、DOM 快照深度 4 / 1500 节点、console 环形 200 条、截图 15 MiB 上限并保留 20 张），CUA 执行后端已在启动时注入；截图已通过宿主 `Image` 节点（`file:` 授权路径）内嵌预览，「用系统预览打开」保留为放大/标注补充入口。仍存边界：DOM 选择器不转义 class 里的特殊字符；`CdpClient` 空闲时每 10ms 轮询一次；console 事件只在 client 存在时缓冲。
3. **IM 渠道本版明确不做（2026-12-05 决定）**：`channels.rs`（Telegram/飞书/企微）已删除；`plugin.toml` 的 `http_domains` 不含三家域名，也不再声明未使用的 `kv` 权限。后续若要接线，需新增模块并同时恢复白名单与「测试发送」路径。
4. **MCP 安装预览不含远端包内容**：已实现 Registry 搜索（分页）、本地 6 个常见配置位置扫描、安装前权限清单、原子写回与每次写前备份（保留 10 份、回滚需二次确认）；但 Registry 的 env 清单把可选变量也列出来（未按 `isRequired` 过滤），也不展示远端包内容与许可证。
5. **Windows 包未构建与 Windows PTY 限制**：尚未通过 `release.yml` 构建 `windows-x86_64` 打包产物；此外 **Windows 的 PTY 尚未打通**——ConPTY 仅回握手帧、`cmd.exe` 收不到输入，`close` 会以「句柄无效」失败，因此终端相关用例目前收窄到 Unix 运行，Windows 终端未做验收。
6. **大文件编辑边界（`files.rs` + `CodeEditor`）**：打开文件统一走 `files::open_text` —— **>8 MiB 直接拒绝**（不读内容、不进标签）、非 UTF-8 只读、**>256 KiB 只读**并按字符边界截断展示前 256 KiB（与宿主 `CodeEditor` 的 256 KiB 字符上限对齐；只读高亮槽 `code-view` 单次 props 上限仍为 16 KiB）；只读内容禁用保存。保存前依次校验：文件仍存在 → `mtime`/`size` 与打开时一致 → 当前仍 ≤256 KiB → 仍为 UTF-8，全部通过才以同目录临时文件 + 保留权限 + `sync_all` + `rename` 原子替换。剩余风险：temp+rename 不保留 xattrs/ACL、会打断硬链接；Windows 目标被其它进程占用时 rename 失败；256 KiB 字符的多字节内容首次保存后字节数可能超过 256 KiB，再次保存会被双保险拒绝；大文件行分页仍未实现。
7. **Agent 安装/升级只覆盖官方安装器**：npx / uvx / 二进制三类；安装过程只回状态帧，**没有流式日志与取消**；「版本锁定」作用于安装命令（`pkg@ver`），没有在每次会话启动前校验版本。
8. **自动化离线错过**：启动时按 `automations.last_run_at` 对账，错过的计划点默认写一条 `skipped` 运行记录（`automation_runs.status = skipped`），逐条自动化可开 `catch_up_missed` 在启动后补跑**最近一次**（不批量回补停机期间全部次数）。重叠跳过仍写 `last_status`。
9. **CUA 后端的平台边界**：macOS 文本/按键走 `osascript` + System Events，点击走 `cliclick`（缺失时给 `brew install cliclick` 中文提示），滚动走 JXA CoreGraphics（需要辅助功能权限）；Windows 只用 PowerShell SendKeys + user32（鼠标/滚轮），未做真实 GUI 验收；Linux 明确不支持。所有动作退出码非 0 一律报错，不假成功。
10. **硬上限与设计取舍**：动态 UI 白名单单条消息最多 8 个块、表格 12 列 × 100 行、原始 JSON 12 KiB（解析上限 64 KiB），未知类型跳过并记 note、坏 JSON 降级 `code-block`；PR 文件列表最多 300 条、单条 patch 只保留 4 KiB，仓库分页每页 50 条；委托运行中取消会先把名额让给下一个（旧 ACP 收尾期间可能短暂超过 `max_parallel`）；嵌套深度上限 `max_delegation_depth`（默认 2，夹紧 1..=8）存插件私有 `settings.json`，宿主设置页不可见；Office 编辑只覆盖新建与追加/替换段落、写单元格、替换整表、替换单页，不做样式、图表与公式。

## 七、安装与验收步骤（用户）

| # | 操作 | 预期现象 |
| :-: | :--- | :--- |
| 1 | 解压 `melody.agents-0.1.0-aarch64-apple-darwin.zip` | 根级 `plugin.toml` + `bin/`，5 个条目；3 个二进制保留 0755 |
| 2 | 安装：把解压目录放到 `<config_root>/plugins/melody.agents/`，插件中心「重新扫描」后启用；或走插件市场条目安装 | 插件中心显示「多智能体工作台」0.1.0；侧栏出现「智能体」入口 |
| 3 | 打开「智能体」 | 首帧为三栏 `Page`；`agents.db`（v5）生成，运行期出现 `bridge.json`；主区 7 个中心标签加载（「代码 / 差异 / 仓库」由右栏承载，单页路由仍可直达）；无终端时底部折叠为单行「终端 + 新建终端」 |
| 4 | 依次点 7 个主区中心标签：对话 / 看板 / 统计 / 自动化 / 预览 / 浏览器 / 委托（并在右栏核验文件 / 代码 / 差异 / 仓库） | 每页渲染为 `Page`，无 fault、无英文 UI 词（专有名词除外）、图标均为正常 Lucide 图标；看板/统计/预览有各自的空态文案；「代码 / 差异 / 仓库」由右栏承载，单页路由仍可直达 |
| 5 | 底部「新建终端」→ 输入 `echo hello` → 按 `Cmd+K` | 终端回显 `hello`；`Cmd+K` 与清屏按钮均可清屏；关闭最后一个终端 Tab 后底部区折叠，退出时显示退出码 |
| 6 | 拖拽本地文件到聊天输入框 / 整页，并在会话/文件/终端点「独立窗口」「置顶浮窗」「收回窗口」 | 拖入输入框自动添加附件并授权目录；子窗口正常弹出、同步更新，用户关闭或点「收回窗口」后主窗口按钮即时恢复 |
| 7 | 侧栏「导入历史」→ 选来源 Agent（默认全部）→ 开始导入 | 进度/通知汇总会话数、消息数、跳过数；重复导入 0 新增；上限 500 文件 / 单会话 20,000 条消息；支持原地续接 |
| 8 | 侧栏「新建项目」→ 选模板（Rust CLI / Rust 库 / Node+TS / Python）→ 名称 + 父目录 → 创建 | 父目录下生成项目文件；开关打开时自动注册为工作区并出现在下拉中 |
| 9 | 「预览」页输入 docx/xlsx/pptx/图片路径 → 预览或新建/编辑 | docx 转 Markdown；xlsx 渲染为表格且可切 sheet；图片与浏览器截图通过 `Image` 内嵌展示；>50 MiB 拒绝内嵌预览 |
| 10 | 「仓库」页新建连接：平台 + 实例 URL + owner/repo + **令牌环境变量名**（如 `GITHUB_TOKEN`）→ 测试 | 连接卡出现并显示「已配置」；401/403/404 给中文原因；界面与视图 JSON 都不出现令牌明文 |
| 11 | 设置页「备份与恢复」→ 立即备份；填备份目录 → 从备份恢复 | 启动宿主前在同一环境 `export MELODY_AGENTS_BACKUP_PASSPHRASE=…`（≥8 字符）；生成 `<时间戳>.mab`；恢复先弹二次确认，成功后数据写到 `restored-<时间戳>/`，失败给「缺口令/口令错误/坏包」中文原因 |

## 八、下一版清单（P1/P2，按影响排序）

> Wave 2 已完成并从清单移除：委托持久化与主对话流进度卡、能力总线 `[[exports]]`、远程 MCP 注入、Cron 离线漏跑补跑、Token 四维筛选与分页、导入原地续接、Bearer 认证与 Docker 部署、Office 新建与基础编辑、宿主文件拖放与多窗口/独立浮窗。剩余 4 项（IM 渠道本版明确不做，不列入）：

| # | 优先级 | 项 | 完成标准 |
| :-: | :---: | :--- | :--- |
| 1 | P1 | 真实宿主 GUI 新一轮复验 | 已于 PR #4 完成首轮真实宿主 GUI 排查与修复；待重打最新 zip 并在最新 melody-alpha 上按 §七 完成新一轮全量复验 |
| 2 | P1 | 大文件行分页 | 打开 `>256 KiB`（`≤8 MiB`）的文件可分页只读浏览（当前 `CodeEditor` 上限 256 KiB、只读 `code-view` 上限 16 KiB），保存链路维持现有只读/拒绝策略 |
| 3 | P2 | Windows 包构建 | `release.yml` 在 `windows-latest` 产出 `melody-agents-windows-x86_64.exe` 并随包分发 |
| 4 | P2 | Windows ConPTY 打通 | 修复 Windows ConPTY 输入回显与 `close` 句柄问题，恢复 Windows 终端集成测试并完成验收 |

## 九、发版注意

- **版本仍是 `0.1.0`**：`plugin.toml` 与 workspace `Cargo.toml` 一致；发版前确认两处同步升级。
- **本版不含 IM 渠道**：Telegram / 飞书 / 企微的 `channels.rs` 已删除，`plugin.toml` 不声明三家域名。
- **远端与 CI 已就绪，尚未发版**：远端仓库为 `Lhy723/melody-plugin-agents`，PR #1 / PR #2 / PR #3 / PR #4 已合入 `main`，CI（`ci.yml`）在 `macos-26` 与 `windows-latest` 正常运行；**尚未打 `v*` tag、未触发 `release.yml`、未重打最新本地 zip**。
- **Windows 必须走 CI**：`release.yml` 在 `macos-26` + `windows-latest` 双平台打包；在拿到 Windows zip 与补齐 Windows 终端验收之前，不要把单平台产物当作双平台发布。
- **发版前必须完成**：重打最新 zip 并在最新宿主上完成新一轮 GUI 复验（§七）；docs/07 的状态列尚未打 ✅，以本文判定为准。

DOCS_DONE
