# melody-plugin-agents

面向 [Lhy723/melody-alpha](https://github.com/Lhy723/melody-alpha) 的多智能体 AI 编码工作台插件（`id = "melody.agents"`，Tier 2 Native Sidecar，纯 GPUI 原生界面、零 WebView），完整覆盖 [spacering-net/codeg](https://github.com/spacering-net/codeg)（v0.50.2）除去登录认证与桌面宠物外的全部 18 个核心功能域。

## 项目定位与当前状态

- **宿主前置已就绪**：`melody-alpha` 的旁路协议 **v2** 是当前基线（`ready` 握手、动态授权目录、宿主动作、`CodeEditor` / `Image` / `Page.shortcuts` / `Box.context_menu` / `NotificationClicked`），本插件实现并声明 `SIDECAR_PROTOCOL_VERSION = 2`，单帧上限 `MAX_LINE_BYTES = 4 MiB`（与宿主一致）。宿主侧提供 Tier 2 Sidecar 托管（`SidecarPluginBackend` + `CompositePluginBackend`）、事件驱动增量推流（`ViewPatchOp` + `PushSignal`）、UI V3 工作台节点（可拖拽 `Split`、可关闭/脏点 `Tabs`、`VirtualList`、`MentionInput`）以及 `code-view` / `diff-view` / `terminal`（`alacritty_terminal`）三大原生高阶槽。
- **视觉与交互原则**：完全使用 `melody-alpha` 原生 `gpui-kit` 组件与 `TokenPalette` 语义色（零 WebView、零硬编码色值、全中文界面），在**三栏工作台页面结构与操作逻辑**上与 Codeg 保持一致。
- **研发策略（零 MVP）**：不做临时骨架或假数据原型，直接按最终 Cargo Workspace、最终 SQLite + FTS5 Schema 与真实领域模块一步到位落地完整实现。

## 文档索引

| 文档 | 内容说明 |
| :--- | :--- |
| [01-CODEG-ARCHITECTURE-AND-FEATURES.md](docs/01-CODEG-ARCHITECTURE-AND-FEATURES.md) | Codeg（v0.50.2）底层架构、技术栈与 18 个目标功能域拆解 |
| [02-FEASIBILITY-AND-BOTTLENECKS.md](docs/02-FEASIBILITY-AND-BOTTLENECKS.md) | 纯 GPUI 原生路线下的瓶颈复盘与 18 个功能域原生适配矩阵 |
| [03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md](docs/03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md) | 宿主通信与组件契约真源（旁路协议 v2） |
| [04-IMPLEMENTATION-ROADMAP.md](docs/04-IMPLEMENTATION-ROADMAP.md) | `melody-plugin-agents` 终态 Workspace 架构、SQLite Schema、页面结构与垂直交付计划 |
| [05-AGENT-EXECUTION-PROMPT.md](docs/05-AGENT-EXECUTION-PROMPT.md) | 可直接交给调度 Agent 的完整终态实现提示词 |
| [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md) | 交付状态、18 域判定、安装验收步骤与下一版清单 |
| [DOCKER-DEPLOYMENT.md](docs/DOCKER-DEPLOYMENT.md) | headless 部署：镜像构建、Bearer token 认证、`/data` 持久化 |

## 当前状态与已知边界

- **基线**：`feat/wave2-core-capabilities`（本 PR 分支，基于 `main` `93f3eb6`），版本 `0.1.0`；`cargo test --workspace` 为 **1132 passed / 0 failed / 0 ignored**，fmt / clippy / test 三条门禁全绿。
- **产物**：本分支未重新打包（`dist/` 里的 `melody.agents-0.1.0-aarch64-apple-darwin.zip` 是上一版基线），进程级冒烟 12/12。
- **18 域**：按「关键行为」口径 13 PASS / 5 PARTIAL / 0 FAIL；按 docs/07 严格口径 0 PASS / 18 PARTIAL / 0 FAIL。完整状态见 [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md)。
- **已知边界**：未做真实宿主 GUI 安装验收；动态 UI 只支持 card/table/line-chart/bar-chart 白名单（单条消息 ≤8 块，表格 ≤12×100，原始 JSON ≤12 KiB）；PR 文件只读且 ≤300 条（单条 patch ≤4 KiB），仓库分页每页 50 条；委托嵌套深度上限默认 2（`settings.json` 私有设置）；Browser 截图只能在面板列清单后用系统预览打开（协议无 image 节点，不能内嵌），DOM 选择器不转义 class 特殊字符；MCP 安装预览不含远端包内容/许可证，Registry env 清单未按 `isRequired` 过滤；文件拖拽与多窗口能力待宿主侧 PR 落地后接续；本版不含 IM 渠道（Telegram/飞书/企微）；Agent 一键安装无流式日志/取消；Windows 包未构建；Windows 的 PTY 未打通：ConPTY 只回握手帧、`cmd.exe` 收不到输入，`close` 还会以「句柄无效」失败，因此终端相关用例仅 Unix 跑、Windows 终端未做验收；大文件编辑 >16 KiB 只读、>5 MiB 拒绝，行分页未实现；Office 编辑只覆盖「追加/替换段落、写单元格、替换整表、替换单页」，不做样式、图表与公式。
- **本轮（Wave 2）新增**：委托任务落库 + 重启恢复（`delegations` 表，DB v5）与主对话流内嵌进度卡；`[[exports]]` 能力总线（`agents.list_sessions` / `agents.create_todo` / `agents.delegate_task` / `agents.get_status`，`invoke` 真实路由到服务）；远程 MCP（`http` / `sse`）序列化注入；Cron 离线漏跑检测与逐条 `catch_up_missed` 补跑；Token 页四维筛选 + 明细分页；导入历史读取源 Agent 原生会话 id 并支持原地续接；本地 HTTP 服务 Bearer token 认证 + 可配置监听地址；Docker / compose headless 部署；Office 文档新建与基础编辑（`.docx` / `.xlsx` / `.pptx`，原子写回）。
- **发版**：本分支已 push 到 `origin` 并开 Ready PR；未打 tag、未构建 Windows 包；发版前需补真实宿主 GUI 验收。
