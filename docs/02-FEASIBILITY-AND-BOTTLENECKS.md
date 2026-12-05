# 02. 可行性评估与核心瓶颈分析（纯 GPUI 原生路线）

## 一、总体判断

在明确目标为 **「完全使用 `melody-alpha` 原生 GPUI 组件与视觉风格（零 WebView），仅在页面结构、交互骨架和操作逻辑上与 Codeg 保持一致」** 后，结论为：

1. **在 `melody-alpha` 当前插件系统下依然不能直接实现**（18 个功能域中，当前 0 项可直接完整实现，5 项仅能严重降级，13 项完全阻断）。
2. **但瓶颈大幅收窄且更清晰**：不再受限于 CSS/Tailwind/shadcn 视觉复刻，真正卡住落地的是**「纯 WASM 运行时限制」**与**「UI V2 缺少 IDE 级布局/流式交互原语」**；而在这两层改造完成后，Codeg 约 **85%–90% 的功能与操作流可以用纯 GPUI 原生高质量实现**，只有 4 个重型子视图在纯 GPUI 下性价比极低，需要原生化改写或分期处理。

---

## 二、四大核心瓶颈定位

### 瓶颈 1：运行模型与后端能力瓶颈（插件系统限制 — 致命）

这部分瓶颈与是否用 WebView 无关，是纯 `wasm32-unknown-unknown` 沙箱的固有约束：

| 维度 | Codeg 操作逻辑需求 | Melody Alpha 当前现状 | 影响 |
| :--- | :--- | :--- | :--- |
| **常驻异步运行时** | 多线程 Tokio 管理并发 Agent、队列与广播 | 零线程、零定时器、同步事件回调 | 无法维护长连接、后台队列或并发任务 |
| **长驻流式子进程** | ACP 协议（双向 stdio JSON-RPC）驱动 20+ Agent | `process_exec` 仅支持单次短命令 | **核心多 Agent 对话直接不可用** |
| **伪终端 PTY** | 真实交互式 Shell 会话、resize、ANSI 输出 | 无 PTY 能力 | 集成终端不可用 |
| **主动推流（Push）** | 流式 token 输出、工具卡实时状态、子 Agent 进度 | 仅用户触发 `UiEvent` 同步返回树 | 无法做打字机流式回复与后台进度刷新 |
| **本地存储与检索** | SeaORM + SQLite + FTS5 全文搜索与多维聚合 | 仅有基础 `kv` 键值存储 | 跨 Agent 会话搜索、标签与 Token 统计受阻 |
| **跨目录权限** | 扫描 `~/.claude`、`~/.codex` 等 20+ Agent 历史目录 + Git Worktree | 严格收窄的 `fs_read` / `fs_write` | 无法聚合外部 Agent 会话与管理任意仓库 Worktree |
| **伴生进程与监听** | `codeg-mcp` 注入回调、`cua-driver`、`browser-agent`、本地 HTTP/WS 服务、Cron | 纯 WASM 无法启动原生伴生二进制或监听端口 | 多 Agent 委托、定时自动化、IM 渠道、CLI、Computer Use 不可用 |

### 瓶颈 2：工作台级页面结构与交互原语缺失（UI V2 协议限制 — 致命）

即使完全使用 `melody-alpha` 自己的组件风格，要还原 Codeg 的**三栏工作台结构 + 流畅操作逻辑**，现有 UI V2 协议（`VStack`/`HStack`/`Grid`/`Box`/`Table`/`Tabs`/`Modal`）仍存在 7 个关键缺口：

1. **全量树序列化性能墙（缺增量 Patch / 流式文本）**：每次事件整棵 `ViewNode` 树 JSON 往返，无法承受 30–60 chunks/s 的 Agent 流式输出和终端字节流刷新。
2. **缺可拖拽分屏（`SplitPane`）**：Codeg 核心骨架是「左：项目/会话/标签树 | 中：多 Tab 对话与文件区 | 右：Diff/Git/终端/仓库抽屉」，且分割线可自由拖拽调宽与折叠。UI V2 只有静态 `HStack`/`VStack`。
3. **缺虚拟滚动（`VirtualList`）**：长对话流、千行代码/Diff、大型文件树和历史会话列表必须虚拟化，否则 GPUI 布局树会迅速卡顿。
4. **缺树形导航（`TreeView`）与可关闭多标签栏（`TabBar`）**：支撑项目文件树、分组会话列表，以及对话/文件/终端多 Tab 自由切换与关闭。
5. **缺富复合输入框（`MentionInput` / `Composer`）**：Codeg 的核心操作入口支持输入 `@` 弹出 Agent/文件/会话补全浮层、多行编辑、`Enter`/`Cmd+Enter` 发送、附加文件芯片与底部参数条（模型/推理强度/模式）。现有 `Textarea` 无法承载弹出式 `@` 补全与行内芯片。
6. **缺流式 Markdown + 代码块 / Diff 视图（`CodeView` / `DiffView`）**：对话内嵌实时工具卡与行内 Diff、右侧文件查看与选中代码「加入对话（Add to Chat）」均需要语法高亮与选区事件回传。
7. **缺终端视图（`TerminalView`）与图表/热力图（`Chart` / `Heatmap`）**：终端需要原生键盘透传与 ANSI 网格渲染；Token 分析与 `json-render` 需要折线/柱状图与热力图。

### 瓶颈 3：纯 GPUI 下性价比极低的 4 个重型子视图（GPUI 生态限制）

以下 4 个功能在 Codeg 里高度依赖成熟的 Web/浏览器生态组件。在纯 GPUI（零 WebView）下强行 1:1 复刻工程成本极高，需要明确接受**原生化交互改写**：

1. **三栏合并编辑器（Three-pane Merge Editor）**：纯 GPUI 从零实现三栏联动滚动、字符级 diff 对齐与内联编辑成本过高 → **建议原生化改写为「冲突文件列表 + 逐块三选一卡片（保留当前 / 采用传入 / 两者保留）+ 手动编辑」**，操作逻辑等价且体验极佳。
2. **无限画布（Infinite Canvas）**：在 GPUI 中将可交互的对话/终端/文件嵌入自由缩放平移的 2D 节点画布难度极高 → **建议首期改写为「多 Agent 平铺监控矩阵（2x2 / 自由网格看板）」，远期再用 GPUI `Canvas` 视口变换演进**。
3. **Office 文档与 PDF 并排实时预览**：纯 GPUI 无原生 DOCX/XLSX/PDF 排版引擎 → **建议后端转换 Markdown/结构化表格或分页光栅图（PNG）在 GPUI `Image` 视图预览，同时提供一键调用 macOS QuickLook / 系统默认应用**。
4. **Browser Agent 实时内嵌网页**：无 WebView 时无法在插件内直接渲染网页 → **建议插件内提供「浏览器控制栏 + 页面快照流 + DOM 元素树 + 控制台错误列表」，真实页面在外部浏览器中实时打开**。

### 瓶颈 4：宿主插件体积与零 `unsafe` 工程红线

- 如果把 `alacritty_terminal`、`syntect`/`tree-sitter`、图表绘制等原语放入 `melody-app` 宿主，需严格评估对 Release 二进制体积（CI 闸门 `< 55 MB`）与 `unsafe_code = "forbid"` 红线的影响；
- 好消息是：`syntect`、`alacritty_terminal` 与 GPUI 自绘图表均为纯 Rust crate（Zed 编辑器正是 GPUI + `alacritty_terminal`），体积极小（合计约 3–6 MB），完全可控，不会破坏 `melody-alpha` 的轻量定位。

---

## 三、逐功能可行性矩阵（18 个功能域，纯 GPUI 原生路线）

> 对比两栏：**当前插件系统状态** vs **按 `docs/03` 改造 `melody-alpha`（Sidecar + GPUI UI V3）后的可达状态**。

| # | Codeg 功能域 | 当前插件系统 | 改造后（纯 GPUI 原生） | 改造后页面结构与操作逻辑一致性 |
| :-: | :--- | :---: | :---: | :--- |
| 1 | 统一 ACP 智能体接入与管理（20+ 内置 + 自定义） | 不可实现 | **完整实现** | 100% 一致（Sidecar 跑 ACP + GPUI 设置/列表页） |
| 2 | 富结构化对话流、工具卡、Fork & Steer、`json-render` | 不可实现 | **完整实现** | 95%+ 一致（流式 Patch + 折叠工具卡 + 行内 Diff + 原生图表卡） |
| 3 | 跨 Agent 会话聚合、全文检索、标签与交接 | 严重降级 | **完整实现** | 100% 一致（Sidecar SQLite/FTS5 + 受控目录授权） |
| 4 | 多智能体 `@` 协作委托（`codeg-mcp`） | 不可实现 | **完整实现** | 100% 一致（Sidecar 随附 `codeg-mcp` + `MentionInput`） |
| 5 | 代码查看/轻编辑与文件标签页（含选中加入对话） | 不可实现 | **完整实现** | 90%+ 一致（`TreeView` + 多 Tab + `CodeView` 选区浮层） |
| 6 | Git、Worktree 与冲突合并 | 严重降级 | **大部分实现（合并视图原生改写）** | Diff/Worktree 95% 一致；三栏合并改写为块级三选一视图 |
| 7 | 集成终端（PTY） | 不可实现 | **完整实现** | 95%+ 一致（Sidecar PTY + GPUI `alacritty_terminal` 视图） |
| 8 | 多栏可拖拽分屏工作区（Split Views） | 不可实现 | **完整实现** | 100% 一致（UI V3 `SplitPane` 嵌套与布局持久化） |
| 9 | 项目脚手架启动器（Project Boot） | 严重降级 | **完整实现（去网页实时预览）** | 向导与创建流程 100% 一致，预览改为外部浏览器打开 |
| 10 | To-do 任务队列与隔离 Worktree 无人值守执行 | 不可实现 | **完整实现** | 100% 一致（Sidecar 后台队列 + 审查/一键合并流） |
| 11 | Automations（Cron 定时/按需无头运行） | 不可实现 | **完整实现** | 100% 一致（Sidecar Cron 调度器 + 原生配置页） |
| 12 | 仓库面板（GitHub/GitLab/Gitea/Forgejo） | 严重降级 | **完整实现** | 100% 一致（Issue/PR/Checks 列表 + 一键转 To-do） |
| 13 | 无限画布（Infinite Canvas） | 不可实现 | **分期实现（首期平铺看板）** | 首期用多窗格监控看板替代，远期 GPUI `Canvas` 演进 |
| 14 | Skills & MCP 扫描、管理与 Registry 安装 | 严重降级 | **完整实现** | 100% 一致（Sidecar 本地扫描 + 原生市场/权限弹窗） |
| 15 | Token 用量分析（趋势图、热力图、成本估算） | 严重降级 | **完整实现** | 95%+ 一致（GPUI 原生折线/柱状图 + Heatmap 组件） |
| 16 | Office 文档与 PDF 预览 | 不可实现 | **原生降级实现** | 后端转分页图/Markdown 预览 + 一键 QuickLook |
| 17 | Browser Agent 与 Computer Use | 不可实现 | **可控实现（控制面原生化）** | 随附辅助进程，插件内展示控制栏/截图/DOM 树 |
| 18 | 远程服务/IM 渠道、`codeg-cli`、WebDAV、通知/URL Scheme | 不可实现 | **完整实现（去自定义 CSS/壁纸）** | 后端与操作逻辑 100% 一致；主题统一走 `melody-alpha` |

**汇总**：改造后，**14 项可 95%–100% 原生完整实现**，**4 项（三栏合并、无限画布、Office/PDF、Browser 画面）通过原生化交互改写无缝融入 `melody-alpha` 风格**，全程**零 WebView**。
