# melody-plugin-agents

面向 [Lhy723/melody-alpha](https://github.com/Lhy723/melody-alpha) 的多智能体 AI 编码工作台插件（`id = "melody.agents"`，Tier 2 Native Sidecar，纯 GPUI 原生界面、零 WebView），完整覆盖 [spacering-net/codeg](https://github.com/spacering-net/codeg)（v0.50.2）除去登录认证与桌面宠物外的全部 18 个核心功能域。

## 项目定位与当前状态

- **宿主前置已就绪**：`melody-alpha` 已完成旁路协议 v2（提交 `07c22a2`：`ready` 握手、动态授权目录、宿主动作、`CodeEditor` / `Image` / `Page.shortcuts` / `Box.context_menu` / `NotificationClicked`）；上一轮基线为 `PL-19`（提交 `11080be..220a034`），正式具备 Tier 2 Sidecar 托管（`SidecarPluginBackend` + `CompositePluginBackend`）、事件驱动增量推流（`ViewPatchOp` + `PushSignal`）、UI V3 工作台节点（可拖拽 `Split`、可关闭/脏点 `Tabs`、`VirtualList`、`MentionInput`）以及 `code-view` / `diff-view` / `terminal`（`alacritty_terminal`）三大原生高阶槽。
- **视觉与交互原则**：完全使用 `melody-alpha` 原生 `gpui-kit` 组件与 `TokenPalette` 语义色（零 WebView、零硬编码色值、全中文界面），在**三栏工作台页面结构与操作逻辑**上与 Codeg 保持一致。
- **研发策略（零 MVP）**：不做临时骨架或假数据原型，直接按最终 Cargo Workspace、最终 SQLite + FTS5 Schema 与真实领域模块一步到位落地完整实现。

## 文档索引

| 文档 | 内容说明 |
| :--- | :--- |
| [01-CODEG-ARCHITECTURE-AND-FEATURES.md](docs/01-CODEG-ARCHITECTURE-AND-FEATURES.md) | Codeg（v0.50.2）底层架构、技术栈与 18 个目标功能域拆解 |
| [02-FEASIBILITY-AND-BOTTLENECKS.md](docs/02-FEASIBILITY-AND-BOTTLENECKS.md) | 纯 GPUI 原生路线下的瓶颈复盘与 18 个功能域原生适配矩阵 |
| [03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md](docs/03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md) | 宿主通信与组件契约真源（逐字段对齐 `melody-alpha` `220a034` 源码） |
| [04-IMPLEMENTATION-ROADMAP.md](docs/04-IMPLEMENTATION-ROADMAP.md) | `melody-plugin-agents` 终态 Workspace 架构、SQLite Schema、页面结构与垂直交付计划 |
| [05-AGENT-EXECUTION-PROMPT.md](docs/05-AGENT-EXECUTION-PROMPT.md) | 可直接交给调度 Agent 的完整终态实现提示词 |
| [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md) | 交付状态、18 域判定、安装验收步骤与下一版清单 |

## 当前状态与已知边界

- **基线**：`79ebb8a` + 本轮 `feat: 补齐动态 UI 白名单、仓库详情与委托队列`（哈希见 `git log -1`），版本 `0.1.0`；`cargo test --workspace` 为 1063 passed / 0 failed / 4 ignored，fmt / clippy / test / package 四条门禁全绿。
- **产物**：`dist/melody.agents-0.1.0-aarch64-apple-darwin.zip`（4,674,389 B，sha256 `46ff3e84…`），进程级冒烟 12/12。
- **18 域**：按「关键行为」口径 13 PASS / 5 PARTIAL / 0 FAIL；按 docs/07 严格口径 0 PASS / 18 PARTIAL / 0 FAIL。完整状态见 [08-DELIVERY-STATUS.md](docs/08-DELIVERY-STATUS.md)。
- **已知边界**：未做真实宿主 GUI 安装验收；动态 UI 只支持 card/table/line-chart/bar-chart 白名单（单条消息 ≤8 块，表格 ≤12×100，原始 JSON ≤12 KiB）；PR 文件只读且 ≤300 条（单条 patch ≤4 KiB），仓库分页每页 50 条；委托队列只在内存（重启丢失），嵌套深度上限默认 2（`settings.json` 私有设置）；Browser 截图只能在面板列清单后用系统预览打开（协议无 image 节点，不能内嵌），DOM 选择器不转义 class 特殊字符；MCP 安装预览不含远端包内容/许可证，Registry env 清单未按 `isRequired` 过滤；本版不含 IM 渠道（Telegram/飞书/企微，`channels.rs` 已删除，`plugin.toml` 不声明三家域名）；Agent 一键安装无流式日志/取消；Windows 包未构建；大文件编辑已改为 >16 KiB 只读、>5 MiB 拒绝、保存前检测外部修改（详见 08 §六.6），行分页仍未实现。
- **发版**：未 push、未打 tag、未构建 Windows 包；发版前需补真实宿主 GUI 验收。
