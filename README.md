# melody-plugin-agents

面向 [Lhy723/melody-alpha](https://github.com/Lhy723/melody-alpha) 的多智能体 AI 编码工作台插件（`id = "melody.agents"`，Tier 2 Native Sidecar，纯 GPUI 原生界面、零 WebView），完整覆盖 [spacering-net/codeg](https://github.com/spacering-net/codeg)（v0.50.2）除去登录认证与桌面宠物外的全部 18 个核心功能域。

## 项目定位与当前状态

- **宿主前置已就绪**：基于 `melody-alpha` `main`（`d4b0ce2`）的旁路协议 **v2**（`ready` 握手、动态授权目录、能力总线 `invoke`/`[[exports]]`、宿主动作、`CodeEditor` / `Image` / `Page.shortcuts` / `Box.context_menu` / `NotificationClicked`、文件拖放 `FilesDropped` 与多窗口/独立浮窗 `open_window`/`update_window`/`close_window`/`WindowClosed`），本插件实现并声明 `SIDECAR_PROTOCOL_VERSION = 2`，单帧上限 `MAX_LINE_BYTES = 4 MiB`（与宿主一致）。宿主侧提供 Tier 2 Sidecar 托管（`SidecarPluginBackend` + `CompositePluginBackend`）、事件驱动增量推流（`ViewPatchOp` + `PushSignal`，推流队列 256 帧）、UI V3 工作台节点（可拖拽 `Split`、可关闭/脏点 `Tabs`、`VirtualList`、`MentionInput`）以及 `code-view` / `diff-view` / `terminal`（`alacritty_terminal`）三大原生高阶槽。
- **视觉与交互原则**：完全使用 `melody-alpha` 原生 `gpui-kit` 组件与 `TokenPalette` 语义色（零 WebView、零硬编码色值、全中文界面），在**三栏工作台页面结构与操作逻辑**上与 Codeg 保持一致。
- **研发策略（零 MVP）**：不做临时骨架或假数据原型，直接按最终 Cargo Workspace、最终 SQLite + FTS5 Schema 与真实领域模块一步到位落地完整实现。

## 文档索引

| 文档 | 内容说明 |
| :--- | :--- |
| [01-CODEG-ARCHITECTURE-AND-FEATURES.md](docs/01-CODEG-ARCHITECTURE-AND-FEATURES.md) | Codeg（v0.50.2）底层架构、技术栈与 18 个目标功能域拆解 |
| [02-FEASIBILITY-AND-BOTTLENECKS.md](docs/02-FEASIBILITY-AND-BOTTLENECKS.md) | 纯 GPUI 原生路线下的瓶颈复盘与 18 个功能域原生适配矩阵 |
| [03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md](docs/03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md) | 宿主通信与组件契约真源（旁路协议 v2 + 文件拖放 + 多窗口/独立浮窗） |
| [04-IMPLEMENTATION-ROADMAP.md](docs/04-IMPLEMENTATION-ROADMAP.md) | `melody-plugin-agents` 终态 Workspace 架构、SQLite Schema、页面结构与垂直交付计划 |
| [05-AGENT-EXECUTION-PROMPT.md](docs/05-AGENT-EXECUTION-PROMPT.md) | 可直接交给调度 Agent 的完整终态实现提示词 |
| [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md) | 交付状态、18 域判定、安装验收步骤与下一版清单 |
| [DOCKER-DEPLOYMENT.md](docs/DOCKER-DEPLOYMENT.md) | headless 部署：镜像构建、Bearer token 认证、`/data` 持久化 |

## 当前状态与已知边界

- **基线**：`main`（`2ee83f8`，已合入 PR #1 Wave 2 核心能力、PR #2 宿主文件拖放与多窗口/独立浮窗、PR #3 Wave 2 文档同步与 PR #4 首轮实机 GUI 交互与布局修复），版本 `0.1.0`；`cargo test --workspace` 实测 **1166 passed / 0 failed / 4 ignored**（含 1 条 `agents-db` doc-test，4 条 ignored 均为 `lib.rs` 文档示例；单元与集成测试 **1165 passed / 0 failed / 0 ignored**），`cargo fmt --all --check` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo test --workspace` 三条门禁全绿。
- **产物**：PR #1 / PR #2 / PR #4 合入后尚未重新打包（本地按需执行 `./scripts/package.sh`，双平台产物由发版 workflow 构建）；上一基线解包进程级冒烟 12/12。
- **18 域**：按「关键行为」口径 13 PASS / 5 PARTIAL / 0 FAIL；按 docs/07 严格口径 0 PASS / 18 PARTIAL / 0 FAIL。完整状态见 [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md)。
- **已合入的关键能力与修复（PR #1 / PR #2 / PR #4）**：
  - **PR #1（Wave 2 核心能力）**：委托任务落库 + 重启恢复（`delegations` 表，DB v5）与主对话流内嵌进度卡；`[[exports]]` 能力总线（`agents.list_sessions` / `agents.create_todo` / `agents.delegate_task` / `agents.get_status`，`invoke` 真实路由到服务且委托异步执行不阻塞主循环）；远程 MCP（`http` / `sse`）序列化注入 ACP；Cron 离线漏跑检测与逐条 `catch_up_missed` 补跑；Token 页四维筛选（工作区 / Agent / 模型 / 时间范围）+ 明细分页；导入历史读取源 Agent 原生会话 id 并支持原地续接；本地 HTTP 服务 Bearer token 认证 + 可配置监听地址；Docker / compose headless 部署；Office 文档新建与基础编辑（`.docx` / `.xlsx` / `.pptx`，原子写回）。
  - **PR #2（宿主文件拖放与多窗口/独立浮窗）**：聊天输入框（`MentionInput.accept_drops`）与输入区容器支持拖入本地文件转为附件并自动授权目录，整页（`Page.drop_target`）拖放统一经过路径边界校验（单条 ≤512 字符、页面级 ≤64 条、附件 ≤16 条、去重，超长/超量给出中文提示）；会话 / 文件编辑器 / 终端支持弹出独立原生窗口与置顶浮窗（`open_window` / `update_window` / `close_window`，单插件上限 8 窗口，`dispatch.window_id` 定向路由与 `WindowClosed` 自动回收）。
  - **PR #4（首轮实机 GUI 交互与布局修复）**：本地 UI 事件统一置脏并立即整树推流、消息窗口改为线性批量裁剪、选目录授权后直接切换或新建工作区；单弹窗互斥与关闭重绘、顶栏通知去重/可关闭且上限 2 条（错误统一归入通知横幅不重复叠加）；Composer 移除与宿主 `MentionInput` 重复的发送/中止按钮（忙碌时 `ComposerCancelled` 触发回合取消、仅补「引导」按钮）并在未选会话时隐藏标签行；无终端或关闭最后一个终端时底部自动折叠为单行；全仓图标对齐标准 Lucide 命名，主区中心标签条收敛为 **7 项（对话 / 看板 / 统计 / 自动化 / 预览 / 浏览器 / 委托）**，「代码 / 差异 / 仓库」由右栏承载（单页路由仍可直达）。
- **已知边界**：已完成首轮真实宿主 GUI 排查与修复（PR #4），但尚未重打最新 zip 并在最新宿主上完成新一轮复验；动态 UI 只支持 card/table/line-chart/bar-chart 白名单（单条消息 ≤8 块，表格 ≤12×100，原始 JSON ≤12 KiB）；PR 文件只读且 ≤300 条（单条 patch ≤4 KiB），仓库分页每页 50 条；委托嵌套深度上限默认 2（`settings.json` 私有设置）；Browser 截图已通过宿主 `Image` 节点内嵌预览（「用系统预览打开」保留为补充入口），DOM 选择器不转义 class 特殊字符、CDP 只支持环回地址；MCP 安装预览不含远端包内容/许可证，Registry env 清单未按 `isRequired` 过滤；本版不含 IM 渠道（Telegram/飞书/企微）；Agent 一键安装无流式日志/取消；Windows 包未构建；Windows 的 PTY 未打通：ConPTY 只回握手帧、`cmd.exe` 收不到输入，`close` 还会以「句柄无效」失败，因此终端相关用例仅 Unix 跑、Windows 终端未做验收；大文件编辑经 `CodeEditor` 上限为 **256 KiB**（`>256 KiB` 截断为前 256 KiB 只读展示、`>8 MiB` 拒绝打开，行分页未实现；只读 `code-view` 槽单次 props 上限 16 KiB）；Office 编辑只覆盖新建与「追加/替换段落、写单元格、替换整表、替换单页」，不做样式、图表与公式。
- **发版**：远端仓库为 [Lhy723/melody-plugin-agents](https://github.com/Lhy723/melody-plugin-agents)，PR #1 / PR #2 / PR #3 / PR #4 已合入 `main`；尚未打 tag、未重打最新 zip、未构建 Windows 包；发版前需重打最新 zip 并在最新宿主完成新一轮 GUI 复验。
