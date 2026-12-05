# 01. Codeg 架构与全量功能解剖（v0.50.2）

本文档基于 [spacering-net/codeg](https://github.com/spacering-net/codeg) 的公开仓库与 `AGENTS.md` 架构说明，系统梳理其底层实现与需要移植的功能边界（**已按需求剔除登录/认证中间件与桌面宠物**）。

---

## 一、底层技术栈与运行架构

Codeg 并非一个轻量前端套壳，而是一个**多二进制、全栈本地运行的多智能体 IDE 与编排平台**（代码占比：Rust 55.6%、TypeScript 41.9%）：

| 层级 | 技术选型 | 核心职责 |
| :--- | :--- | :--- |
| **桌面宿主** | Tauri 2（Rust 后端 + 系统 WebView） | 窗口管理、系统通知、Dock/任务栏提示、URL Scheme (`codeg://`)、自动更新 |
| **服务端模式** | 独立 Rust 二进制 `codeg-server`（Axum HTTP + WebSocket） | 无头运行，供远程浏览器、移动端、Docker 与 `codeg-cli` 接入 |
| **协作伴生进程** | `codeg-mcp`（stdio MCP Server） | 每次启动 Agent 时注入到其 MCP 配置中，向 LLM 暴露异步子智能体委托工具 |
| **系统辅助进程** | `codeg-computer-helper`（`cua-driver`） | Computer Use 窗口捕获与键鼠操控 |
| **浏览器代理** | `browser-agent`（独立 esbuild 构建，内嵌 Playwright isomorphic） | 页面 DOM 树提取、元素定位、控制台错误捕获、本地开发端口桥接 |
| **前端框架** | Next.js 16（静态导出 `output: "export"`）+ React 19 + TypeScript (strict) | 整个工作台 UI、多视图布局、实时状态订阅 |
| **样式与组件** | Tailwind CSS v4 + shadcn/ui（radix-maia 风格）+ `next-intl`（10 语言） | 12 套逐 token 可调主题、自定义 CSS、国际化 |
| **专业重型前端组件** | Monaco Editor、`@xterm/xterm`（含 ligatures）、无限画布、`json-render`、PDF/Office 预览 | 代码编辑、三栏合并、真实终端、自由画布、动态卡片/图表渲染 |
| **数据存储** | SeaORM + SQLite | 会话索引、标签、To-do 队列、Token 统计、自动化任务、配置存储 |
| **通信机制** | `Transport` 抽象层 + `EventEmitter`（Tauri Event / WebSocket 广播） | 后端持续流式推送 Agent 输出、终端字节流、子智能体进度、文件/Git 变更 |

---

## 二、目标功能清单（剔除登录认证与桌面宠物）

按工程模块划分为 **18 个功能域**：

### A. 核心对话与多智能体编排（4 项）
1. **统一 ACP 智能体接入与管理**：内置 20+ 主流 Agent（Claude Code、Codex、Gemini CLI、OpenClaw、OpenCode、Cline、Hermes、Kimi Code、MiniMax Code、Pi、Grok、Cursor、DeepSeek Harness、Qoder、Google Antigravity、Kiro CLI、ZCode、TRAE CLI、Command Code 等）及任意自定义 ACP Agent；支持自动安装、版本锁定、更新与启动自检；通过 ACP 协议（stdio JSON-RPC）统一驱动。
2. **富结构化对话流与交互卡片**：流式 Markdown、折叠式工具调用卡片（Tool Cards）、行内实时 Diff、权限审批交互、`json-render` 动态 UI（卡片/表格/图表）、单会话独立的模型/推理强度/模式配置，以及 **Fork & Steer**（从历史回复分叉会话、向运行中的回合中途插话引导）。
3. **跨 Agent 会话聚合、检索与流转**：扫描并解析 20+ Agent 保存在本机磁盘的历史会话文件（`parsers/` 每种 Agent 一个解析器），导入 SQLite、全文检索、标签管理、`@` 引用共享会话，并支持把一个 Agent 的历史上下文交给另一个 Agent 继续执行。
4. **多智能体协作委托（Multi-Agent Collaboration）**：在对话中 `@` 另一个 Agent 进行任务委托，通过注入 `codeg-mcp` 伴生进程实现并行运行与子智能体进度实时回流到主会话。

### B. 工程闭环与 IDE 工作台（5 项）
5. **代码编辑器与文件标签页**：基于 Monaco Editor，支持多标签页、语法高亮、选中代码浮现「加入对话（Add to Chat）」按钮、文件树浏览。
6. **Git、Worktree 与三栏合并编辑器**：实时 Diff 视图、暂存/提交、分支与 Git Worktree 生命周期管理、三栏冲突合并编辑器（Three-pane Merge Editor）。
7. **集成终端（Terminal）**：后端真实 PTY + 前端 xterm.js（支持连字、ANSI 色彩、刷新恢复会话、多终端分屏）。
8. **多栏可拖拽分屏与工作区布局（Split Views）**：对话、文件、Diff、终端、仓库面板可自由组合分屏并持久化布局。
9. **项目脚手架启动器（Project Boot）**：可视化创建新项目并带实时预览。

### C. 无人值守与自动化工作流（3 项）
10. **To-do 任务队列与隔离 Worktree 自动执行**：将待办任务排入队列，自动创建独立 Git Worktree 交由指定 Agent 无人值守执行，完成后用户审查并一键合并/清理 Worktree。
11. **Automations（定时/按需无头任务）**：保存配置好的提示词与 Agent 参数，按 Cron 计划或手动触发无头运行。
12. **仓库面板（Repository Panel）**：对接 GitHub / GitLab / Gitea / Forgejo，浏览 Issues、PRs、CI Checks 并执行 Merge；任意 Issue/PR 可一键转为 To-do 任务。

### D. 扩展视图与生产力生态（6 项）
13. **无限画布（Infinite Canvas）**：在可缩放/平移的二维画布上自由摆放多个 Chat、文件、终端与便签卡片，全局监控多 Agent 并行工作。
14. **Skills 与 MCP 管理**：按 Agent 管理 Skill 包（含内置专家/科研 Skill）、本地 MCP 扫描、公开 Registry 搜索与安装，以及插件权限预览。
15. **Token 用量与成本分析**：趋势图、缓存命中率、活动热力图（Heatmap），支持按目录/Agent/模型/会话维度汇总并按 API 标价估算成本。
16. **Office 文档与 PDF 预览**：结合 OfficeCLI 生成与实时预览 Office 文档，在对话旁并排预览 PDF 文件。
17. **Browser Agent 与 Computer Use**：共享桌面浏览器页面结构与控制台错误给 Agent，以及通过 `cua-driver` 允许 Agent 操作共享窗口。
18. **多端延伸、外围工具与深度个性化**：
    - 远程/服务端/Docker/移动端接入与聊天渠道（Telegram、Lark/飞书、WeChat）转发；
    - `codeg-cli` 命令行/CI 接入（支持管道与 JSON 事件流）；
    - URL Scheme (`codeg://session/<id>`)、桌面通知/提示音/Dock 弹跳；
    - 加密备份与 WebDAV 配置同步；
    - 12 套逐 token 调色主题、壁纸、圆角、聊天宽度、自定义 CSS、10 种界面语言。

---

## 三、界面复刻（≥ 90%）的关键视觉与交互特征

要做到与 Codeg 界面 90% 以上一致，必须同时满足以下视觉与交互骨架：

1. **三段/多段式 IDE 壳体**：左侧可折叠项目/会话/标签导航栏 + 中间多标签页对话与编辑器区 + 右侧可切换/分屏的 Diff / 文件树 / Git / 仓库 / 终端抽屉，且各区域分割线可自由拖拽调宽。
2. **高密度流式消息流**：消息内嵌可折叠思考过程、实时刷新的工具调用卡片、内联代码 Diff 块、`json-render` 动态表格/图表、底部带 `@` 补全与模型/模式/推理强度选择器的复合输入区（Composer）。
3. **专业子视图**：Monaco 级代码编辑与三栏合并界面、xterm 级终端界面、可缩放拖拽的 Infinite Canvas 节点画布、Token 热力图与多维图表页。
4. **精细主题与布局控制**：高自由度圆角/间距/配色 Token、聊天最大宽度调节与响应式多栏适配。
