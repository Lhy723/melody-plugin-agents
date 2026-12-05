# melody-plugin-agents

面向 [Lhy723/melody-alpha](https://github.com/Lhy723/melody-alpha) 的多智能体 AI 编码工作台插件（`id = "melody.agents"`，Tier 2 Native Sidecar，纯 GPUI 原生界面、零 WebView），完整覆盖 [spacering-net/codeg](https://github.com/spacering-net/codeg)（v0.50.2）除去登录认证与桌面宠物外的全部 18 个核心功能域。

## 项目定位与当前状态

- **宿主前置已就绪**：`melody-alpha` 已完成 `PL-19`（提交 `11080be..220a034`），正式具备 Tier 2 Sidecar 托管（`SidecarPluginBackend` + `CompositePluginBackend`）、事件驱动增量推流（`ViewPatchOp` + `PushSignal`）、UI V3 工作台节点（可拖拽 `Split`、可关闭/脏点 `Tabs`、`VirtualList`、`MentionInput`）以及 `code-view` / `diff-view` / `terminal`（`alacritty_terminal`）三大原生高阶槽。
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
