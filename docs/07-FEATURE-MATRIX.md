# 07. Codeg 18 功能域验收矩阵

> 范围：`spacering-net/codeg` v0.50.2 剔除「登录认证」「桌面宠物」后的 18 个功能域。
> 真源：`docs/01`（域定义）、`docs/02`（原生裁剪）、`docs/03`（宿主契约）、`docs/04`（9 crate / 14 表 / 页面结构）。
> 用法：每域固定 8 个字段；「不做」只在 `docs/02` 有裁剪或宿主能力缺失时出现；总表状态列留空，验收后打 ✅。

## 一、使用约定

- **crate 缩写**：`protocol`=agents-protocol、`db`=agents-db、`acp`=agents-acp、`git`=agents-git、`runtime`=agents-runtime、`ui`=agents-ui、`daemon`=agents-daemon、`mcp`=agents-mcp、`cli`=agents-cli。
- **归属 ≠ 依赖**：本矩阵的 crate 归属是「实现落点」；依赖方向以 `docs/06` 为准（`ui` 只依赖 `protocol`，`mcp`/`cli` 只依赖 `protocol`，跨 crate 调用由 `daemon` 编排）。
- **页面归属只有五种**：`Page::sidebar`（宿主中间侧栏，默认 240px，可拖 180–380）、`Page::content`（主工作区）、`右侧抽屉`、`底部终端`、`设置页`（`plugin.toml [[settings]]` 渲染）。插件自绘管理页一律记为 `Page::content › 专项视图`。
- **测试命名**：单测与被测模块同文件；跨 crate 集成测试放 `crates/agents-daemon/tests/<域>.rs`。矩阵给的是建议名，允许拆分，但断言点不得合并丢失。
- **宿主原语**只列 `melody-plugin-api`（rev `220a034`）真实存在的节点；不存在而本域必须的，显式标「宿主缺口」。

## 二、Codeg 三栏骨架还原图

```text
Page（宿主窗口；下列尺寸以 1440px 窗口为例）
├─ IconRail 56px（宿主图标栏，不属于插件）
├─ Page::sidebar 240px（宿主中间侧栏，可拖 180–380）
│  ├─ 工作区头：Select(工作区) + Button(新建/导入)
│  ├─ 导航 List：对话｜待办｜自动化｜多 Agent 看板｜仓库｜Skills & MCP｜Token｜脚手架与同步
│  ├─ 检索行：Input(全文搜索) + 标签胶囊 HStack(wrap)
│  └─ Tree：会话树（按项目/标签分组；运行中/待审批用 Badge）
└─ Page::content（约 1144px）
   └─ Split(direction=vertical, resizable=true, ratio=0.72)          ← 上主区 : 下终端
      ├─ first：Split(direction=horizontal, resizable=true, ratio=0.72)  ← 中间 : 右抽屉
      │  ├─ first：Tabs(main)（closable + dirty，选中项持久化）
      │  │  ├─ Tab「对话」→ VirtualList(stick_to_bottom) + MentionInput
      │  │  ├─ Tab「文件」→ code-view（>16 KiB 按 2 000 行分页只读）
      │  │  ├─ Tab「Diff」→ diff-view（unified / side_by_side）
      │  │  └─ Tab「专项」→ 待办 / 自动化 / 看板 / 仓库 / Skills / Token / 脚手架
      │  └─ second：Tabs(drawer)（右侧抽屉，content 的 28% ≈ 320px）
      │     ├─ Tab「文件树」→ Tree + code-view（选中代码「加入对话」）
      │     ├─ Tab「Git 与变更」→ 变更列表 + diff-view(resolve_hunk)
      │     └─ Tab「仓库」→ Issues / PRs 快速面板
      └─ second：Tabs(terminal)（底部终端，content 的 28%）
         ├─ Tab「zsh 1」→ terminal(pane_id=melody.agents:term-1)
         ├─ Tab「zsh 2」→ terminal(pane_id=melody.agents:term-2)
         └─ Button「+」→ 新建 PTY
```

- `Split.ratio` = 第一侧占比（0.05–0.95）。插件默认上:下 = 0.72:0.28、中:右 = 0.72:0.28；拖拽回传 `SplitResized` 后写入 `workspaces.bottom_ratio` / `split_ratio`。
- `Tabs(main)` 混排对话、代码、diff 与专项视图，`closable=true`，未保存文件 `dirty=true`；`TabClosed` 只关闭视图，不杀后端会话。
- `Tabs(drawer)` 是右侧抽屉，宽度为 content 的 28%（1440 下约 320px）；折叠用 `Presence` 渐隐，Tab 状态保留。
- `Tabs(terminal)` 固定在底部，每个 Tab 对应一个独立 PTY；关闭 Tab 才杀 PTY，最后一个关闭时折叠底部区。
- sidebar 宽度由宿主统一管理，插件不另存；sidebar 内的导航与树全部是 `Page::sidebar` 子树。

| 区域 | 默认尺寸/比例 | 交互 | 持久化 |
| :--- | :--- | :--- | :--- |
| sidebar | 240px（180–380） | 宿主拖宽、折叠；插件内导航/搜索/树 | 宿主 `layout.sidebar_width` |
| 上主区 : 下终端 | 0.72 : 0.28 | 拖分隔条、双击复位、折叠终端 | `workspaces.bottom_ratio` |
| 中间 : 右抽屉 | 0.72 : 0.28 | 拖分隔条、折叠抽屉、切抽屉 Tab | `workspaces.split_ratio` |
| 主区 Tabs | 占中间 100% | 选中/关闭/脏点；文件与对话混排 | `workspaces.open_tabs_json` |
| 底部终端 Tabs | 占 content 28% | 新建/关闭/切换；`terminal_input` 透传 | 不入库（进程态） |

## 三、18 域验收矩阵

### 3.1 统一 ACP 智能体接入与管理

**① 目标**：用一套 ACP（stdio JSON-RPC）驱动 20+ 内置 Agent 与任意自定义 Agent，并负责检测、安装、版本锁定与启动自检。

**② Codeg 页面位置与操作路径**：设置 › Agents 看已安装/可安装列表与版本；新建会话浮层选 Agent；对话顶部工具条随时切换。点「安装」看流式日志，点「测试」看握手结果。

**③ 用户可见行为**
- [ ] 列出不少于 20 个内置预设：名称、启动命令、检测状态（已安装/未安装/版本不符）、当前版本。
- [ ] 检测本机命令与版本（`--version` 或 ACP `initialize`），失败给出可复制的原因。
- [ ] 一键安装/升级内置 Agent：调用官方安装器，实时日志，可取消。
- [ ] 锁定版本：记录期望版本，启动前校验，不匹配阻止启动并提示升级。
- [ ] 新建自定义 ACP Agent：名称、命令、参数、环境变量、Distribution JSON 校验。
- [ ] 启动自检：命令存在 + `initialize` 握手成功 + 展示能力集（模型/权限/流式）。
- [ ] 设为工作区默认 Agent，新会话默认选中。

**④ 数据表**：`custom_agents`；`workspaces.default_agent`；`sessions.agent_id`。

**⑤ 归属 crate 与页面**：`acp`（注册表/检测/安装/握手）· `db`（custom_agents 仓储）· `ui`（管理视图）· `daemon`（子进程拉起）；`设置页`（默认 Agent）+ `Page::content › Agent 管理` + `Page::sidebar`（顶部选择器）。

**⑥ 宿主原语**：`Table`、`List`、`Select`、`Input`（`secret` 用于环境变量）、`Textarea`、`Switch`、`Modal`、`Badge`、`Alert`、`Button`、`Accordion`。

**⑦ 验收方式**：单测 `builtin_registry_covers_twenty_presets`、`custom_agent_roundtrip`、`version_lock_blocks_mismatch`；集成 `acp_initialize_reports_capabilities`；手工走未安装/版本不符/正常三态，确认安装日志实时。

**⑧ 不做**：docs/02 判定完整实现，无功能裁剪。边界：不托管 Agent 二进制、不做账号登录；安装只调用官方安装器。

### 3.2 富结构化对话流与交互卡片

**① 目标**：流式呈现 Markdown、思考、工具卡、权限审批、行内 Diff 与白名单动态 UI，并支持 Fork 与运行中 Steer。

**② Codeg 页面位置与操作路径**：中间对话 Tab：顶部工具条（Agent/模型/推理强度/模式/Fork/交接/导出），消息流内折叠思考、工具卡、审批卡、Diff、动态卡，底部 Composer（`@`、附件、发送/Steer/中止）。

**③ 用户可见行为**
- [ ] 流式追加助手文本与思考；默认跟随底部，用户上滑时暂停并显示「回到底部」。
- [ ] 折叠思考块：默认收起，展开看完整 thinking。
- [ ] 渲染工具调用卡：名称、状态（运行/成功/失败）、耗时、参数与结果（JSON 折叠），失败可重试。
- [ ] 弹出权限审批卡：允许一次/总是允许/拒绝，选择后卡片固化并回传 ACP。
- [ ] 嵌入行内 Diff：用 `diff-view` 展示文件修改，可切 unified / side_by_side。
- [ ] 按白名单渲染动态 UI：card/table/line-chart/bar-chart → `Card`/`Table`/`Canvas`；未知类型降级 `code-block` 并提示。
- [ ] 切换会话级模型/推理强度/模式，并即时写入 `sessions`。
- [ ] 从任意助手消息 Fork：复制到该消息为止的历史，`parent_session_id` 指向源会话。
- [ ] 在 running 时 Steer：插话引导，不新建回合，消息标记「已插话」。
- [ ] 中止当前回合并保留已生成内容。

**④ 数据表**：`sessions`（model/reasoning_effort/mode/parent_session_id/status）；`messages`（content_md/thinking_md/tool_calls_json/inline_diffs_json/ui_render_json/三类 token）。

**⑤ 归属 crate 与页面**：`acp`（流式/审批/Fork/Steer）· `protocol`（`ViewPatchOp`）· `ui`（对话视图状态）· `db`（消息仓储）；`Page::content`。

**⑥ 宿主原语**：`VirtualList(stick_to_bottom=true)`、`markdown-preview`、`code-block`、`diff-view`、`Accordion`、`Card`、`Table`、`Canvas`、`MentionInput`、`Select`、`Button`、`Badge`、`Progress`；补丁用 `insert_child`/`set_widget_props`/`replace_node`（`append_text` 仅用于带 `id` 的文本块，纯 `Text` 节点无 id）。

**⑦ 验收方式**：单测 `streaming_chunks_append_in_order`、`tool_card_state_transitions`、`permission_decision_roundtrip`、`json_render_rejects_unknown_node`；集成 `fork_copies_history_until_message`、`steer_reaches_running_turn`；手工：发一条长回复中途上滑再回底。

**⑧ 不做**：动态 UI 不执行任意 JS/HTML，只支持上述四类白名单（docs/02 零 WebView）；不做消息全文编辑与多版本重生成树（仅重试当前回合）。

### 3.3 跨 Agent 会话聚合、检索与流转

**① 目标**：扫描 20+ Agent 的本地历史，统一入库并提供全文检索、标签与跨 Agent 交接。

**② Codeg 页面位置与操作路径**：左栏搜索框输入关键词 → 结果列表 → 中间 Tab 只读回放；标签胶囊过滤会话树；会话详情点「交给其他 Agent」。

**③ 用户可见行为**
- [ ] 首次启动扫描已授权目录下的 20+ Agent 历史（每 Agent 一个 parser），显示进度与跳过原因。
- [ ] 解析为统一消息模型（role/content/thinking/tool/timestamp），保留 `external_path`。
- [ ] 增量重扫：仅 mtime/size 变化才解析；源文件删除后标记「源已失效」。
- [ ] 提供 FTS5 搜索：覆盖标题与正文，按相关度排序并高亮片段。
- [ ] 增删改标签、给会话打多标签、按标签过滤会话树。
- [ ] 只读回放：消息流、工具卡、token、原始路径。
- [ ] `@` 引用共享会话，把摘要 + 最近 N 条注入当前 Composer。
- [ ] 交接：选目标 Agent，生成新会话与首条上下文消息并启动。

**④ 数据表**：`sessions.external_path`、`messages`、`messages_fts`、`tags`、`session_tags`。

**⑤ 归属 crate 与页面**：`acp`（20+ parsers）· `db`（FTS/仓储）· `ui`（搜索与回放）；`Page::sidebar` + `Page::content`。

**⑥ 宿主原语**：`Input`、`Tree`、`List`、`Table`、`Badge`、`VirtualList`、`MentionInput`、`Pagination`、可点击 `Box`、`Empty`、`Alert`。

**⑦ 验收方式**：单测 `parsers_extract_messages_from_each_fixture`、`fts5_search_returns_ranked_hits`、`rescan_only_touches_changed_files`、`tag_filter_narrows_session_tree`；集成 `handoff_builds_context_message`；手工：导入一个真实历史目录后搜中文关键词。

**⑧ 不做**：只读，不回写外部 Agent 目录；不解析加密/二进制会话（跳过并标记）。

### 3.4 多智能体协作委托（Multi-Agent Collaboration）

**① 目标**：在对话里 `@` 另一个 Agent 并行委托，子 Agent 进度实时回流主会话。

**② Codeg 页面位置与操作路径**：Composer 输入 `@` 选 Agent 发送 → 消息流出现子 Agent 进度卡 → 点卡片打开子会话 Tab；卡片可中止。

**③ 用户可见行为**
- [ ] 在 `@` 候选中合并可用 Agent 与运行中会话，并标注并发占用。
- [ ] 委托时启动子会话并立即返回 `task_id`，不阻塞主回合。
- [ ] 实时更新进度卡：排队/运行/当前工具/耗时/完成/失败。
- [ ] 回流完成后摘要、改动文件与 Diff；可展开完整子会话。
- [ ] 暴露 MCP 工具：`delegate_task`、`task_status`、`steer_task`、`cancel_task`、`list_tasks`。
- [ ] 限制并发受 `max_parallel` 约束，超出时排队并显示位次。
- [ ] 回收崩溃/超时的子进程，把失败原因与 stderr 尾部回传主会话。

**④ 数据表**：`sessions.parent_session_id`、`sessions.status`、`messages`。

**⑤ 归属 crate 与页面**：`mcp`（stdio Server）· `runtime`（委托管理）· `acp`（子会话）· `ui`（进度卡）；`Page::content` + `设置页`（并发上限）。

**⑥ 宿主原语**：`MentionInput`、`VirtualList`、`Card`/可点击 `Box`、`Badge`、`Progress`、`Accordion`、`Button`、`Alert`。

**⑦ 验收方式**：单测 `mcp_tool_schema_is_valid`、`delegate_creates_child_session`、`parallel_limit_queues_extra_tasks`；集成 `progress_events_stream_to_parent`、`cancel_terminates_child_process`；手工：委托一个耗时任务后切走再切回。

**⑧ 不做**：不做跨机器委托；嵌套深度上限 2 层，防止指数级拉起。

### 3.5 代码编辑器与文件标签页

**① 目标**：文件树 + 多标签代码查看，选中代码一键「加入对话」。

**② Codeg 页面位置与操作路径**：右侧抽屉文件树点文件 → 中间新 Tab 打开；选中行浮现「加入对话」→ 附件进 Composer；顶部面包屑与文件搜索。

**③ 用户可见行为**
- [ ] 按工作区根懒加载文件树，默认隐藏 `.git`/`target`/`node_modules`，可开关。
- [ ] 提供文件名搜索与路径面包屑。
- [ ] 打开文件为 Tab，保留滚动位置与语言高亮。
- [ ] 选中行区间后点「加入对话」，生成附件芯片（path:from-to）并回传 `add_to_chat`。
- [ ] 允许编辑 ≤16 384 字符的文件（切 `Textarea`，Cmd+S 保存）；更大文件按行分页（每页 ≤16 KiB）用 `code-view` 只读；>5 MiB 拒绝打开。
- [ ] 检测外部修改（mtime），提示重载并在 Tab 显示脏点。
- [ ] 关闭单个/全部 Tab；用 `open_tabs_json` 恢复标签。

**④ 数据表**：`workspaces.open_tabs_json`。

**⑤ 归属 crate 与页面**：`ui`（标签状态）· `runtime`（文件读写）· `protocol`；`右侧抽屉` + `Page::content`（Tabs）。

**⑥ 宿主原语**：`Tree`、`Tabs(closable/dirty)`、`code-view`、`Textarea`、`Breadcrumb`、`Input`、`Badge`、`Alert`、`Button`。

**⑦ 验收方式**：单测 `open_file_creates_tab_and_loads_code`、`add_to_chat_payload_matches_selection`、`oversize_file_is_rejected_with_alert`；集成 `edit_save_roundtrip_and_external_change_detected`；手工：选 10 行加入对话，确认芯片与消息引用一致。

**⑧ 不做**：不做 Monaco 级 LSP/补全/多光标/格式化；二进制与超大文件只读或拒绝。

### 3.6 Git、Worktree 与冲突合并

**① 目标**：在工作台内完成状态查看、暂存提交、分支与 Worktree 生命周期，以及冲突逐块裁决。

**② Codeg 页面位置与操作路径**：右侧抽屉「Git 与变更」：变更分组列表 → 点文件看 Diff → 暂存/提交；分支/Worktree 子页；冲突文件打开块级三选一。

**③ 用户可见行为**
- [ ] 按已暂存/未暂存/未跟踪/冲突分组显示变更，并给出 +/− 行数统计。
- [ ] 切换 `diff-view` 的 unified / side_by_side 版式。
- [ ] 暂存/取消暂存/全部暂存；提交标题+描述，空标题禁用。
- [ ] 创建/切换/删除分支（当前分支禁删）。
- [ ] 创建/移除 Worktree（创建时选路径与分支；脏工作区移除需二次确认）。
- [ ] 逐 hunk 裁决冲突文件（ours/theirs/both），写回并重扫；全部解决后提示可继续。
- [ ] 操作后刷新状态与最近 20 条提交历史。

**④ 数据表**：无独立表；`workspaces.root_path` 定位仓库。

**⑤ 归属 crate 与页面**：`git`（全部 Git 操作）· `ui`（Git 面板）；`右侧抽屉` + `Page::content`（Diff Tab）。

**⑥ 宿主原语**：`Tree`/`List`、`Tabs`、`diff-view(resolve_hunk)`、`code-view`/`Textarea`、`Button`、`Input`、`Badge`、`Alert`、`Modal`、`Accordion`。

**⑦ 验收方式**：单测 `git_status_groups_changes`、`stage_and_commit_in_temp_repo`、`worktree_create_and_remove_lifecycle`、`resolve_hunk_writes_ours_theirs_both`；手工：制造一个冲突文件，三选一后 `git diff` 确认无冲突标记。

**⑧ 不做**：不做字符级三栏联动合并编辑器（docs/02 改写为块级三选一 + 手动编辑）；不做交互式 rebase/reflog/force push；凭据交给系统 git。

### 3.7 集成终端（Terminal）

**① 目标**：底部多标签真实 PTY，键盘透传、ANSI 渲染、resize 同步与关停回收。

**② Codeg 页面位置与操作路径**：底部终端区点 `+` 新建 → 直接输入命令；拖分隔条调高；Tab 切换；关闭 Tab 结束进程。

**③ 用户可见行为**
- [ ] 新建终端（shell 取设置，默认 `$SHELL`/PowerShell），显示序号或进程标题。
- [ ] 透传键盘/粘贴输入与 ANSI/UTF-8 输出，并随窗口同步 `cols`/`rows`。
- [ ] 并行运行多 Tab，互不串流；每个 pane 独立 256 KiB ring buffer。
- [ ] 关闭 Tab 时杀 PTY；最后一个关闭时折叠底部区。
- [ ] 视图重新 render 后回放 ring buffer，不丢最近输出。
- [ ] 支持 Cmd+K 清屏、复制粘贴，字号跟随宿主。
- [ ] 进程退出时显示退出码与「进程已结束」状态条。

**④ 数据表**：无表（pane 状态在 daemon 内存；Tab 布局随 `open_tabs_json`）。

**⑤ 归属 crate 与页面**：`runtime`（portable-pty）· `daemon`（帧路由）· `protocol`（pane id）· `ui`；`底部终端` + `设置页`（Shell）。

**⑥ 宿主原语**：`Tabs`、`Split`、`terminal`（`props.pane_id` 必须为 `melody.agents:term-<n>`，NDJSON 帧里只用 `term-<n>`）、`Button`、`Select`、`Alert`、`Badge`。

**⑦ 验收方式**：单测 `pty_echo_roundtrip`、`terminal_resize_propagates`、`pane_buffer_replays_on_render`；集成 `shutdown_kills_all_ptys`；手工：`vim`/`top` 各开一次，确认全屏程序与颜色正常。

**⑧ 不做**：不做终端内搜索/超链接/图片协议（Sixel/Kitty）；shell 集成（OSC 133）暂不做；多终端分屏用 Tabs + Split 组合，不做单 Tab 四象限。

### 3.8 多栏可拖拽分屏与工作区布局

**① 目标**：三栏骨架的比例、折叠与标签布局按工作区持久化，切换即恢复。

**② Codeg 页面位置与操作路径**：任意分隔条拖拽即时改比例；双击复位；折叠按钮收起右抽屉/底部终端；切项目恢复各自布局。

**③ 用户可见行为**
- [ ] 拖上下分隔写 `bottom_ratio`，拖左右写 `split_ratio`；插件限制 0.15–0.85。
- [ ] 双击分隔复位 0.72/0.72。
- [ ] 折叠右侧抽屉与底部终端（`Presence` 渐隐，Tab 状态保留）。
- [ ] 按工作区独立保存 `split_ratio`/`bottom_ratio`/`open_tabs_json`。
- [ ] 切换工作区时恢复布局与选中 Tab。
- [ ] 在窄窗口自适应：<1100 自动折叠抽屉，<900 折叠终端。
- [ ] 提供「重置当前工作区布局」入口。

**④ 数据表**：`workspaces.split_ratio`、`bottom_ratio`、`open_tabs_json`。

**⑤ 归属 crate 与页面**：`ui`（布局状态机）· `db`（持久化）；`Page::content`（全局）。

**⑥ 宿主原语**：`Split(horizontal/vertical, resizable, id)`、`Tabs`、`Presence`、`Button`、`Icon`、`Alert`。

**⑦ 验收方式**：单测 `split_resized_updates_workspace_row`、`layout_restored_on_workspace_switch`、`collapse_hides_drawer_presence`；手工：拖到 0.3 后重启插件，确认比例仍是 0.3。

**⑧ 不做**：不做任意深度自定义布局编辑器；不做 Tab 拖拽换栏/拖出窗口（宿主 `Tabs` 无拖拽事件）；sidebar 宽度由宿主管理，插件不另存。

### 3.9 项目脚手架启动器（Project Boot）

**① 目标**：用向导从模板创建可运行项目，创建前可预览文件树与命令。

**② Codeg 页面位置与操作路径**：左栏「脚手架」→ 中间向导：模板 → 父目录/名称/包管理器 → 预览 → 创建；日志实时滚动。

**③ 用户可见行为**
- [ ] 列出模板：空白、Rust CLI、Node/TS、Python、Next.js，显示所需工具与缺失提示。
- [ ] 选父目录（授权目录内）、项目名、包管理器；校验非法名与非空目录。
- [ ] 预览 dry-run：用 `Tree` 展示文件树、`code-block` 展示将执行的命令。
- [ ] 创建项目：后台执行，流式日志，可取消；失败清理半成品（默认开）。
- [ ] 创建完成后注册为工作区并打开根目录。
- [ ] 用「在浏览器预览」调系统浏览器打开 dev server。
- [ ] 失败时保留完整日志与清理结果说明。

**④ 数据表**：`workspaces`（新项目根目录）。

**⑤ 归属 crate 与页面**：`runtime`（模板与进程）· `ui`（向导）；`Page::content › 脚手架`。

**⑥ 宿主原语**：`Input`、`Select`、`Switch`、`Tree`、`Card`、`Alert`、`Progress`、`code-block`、`Button`、`Empty`。

**⑦ 验收方式**：单测 `scaffold_dry_run_lists_files`、`invalid_project_name_rejected`、`failure_cleans_partial_dir`；集成 `create_project_from_template_in_temp_dir`；手工：创建一个 Rust CLI 后 `cargo run` 成功。

**⑧ 不做**：不做内嵌网页实时预览（docs/02：改外部浏览器）；不做在线模板市场/远程模板下载。

### 3.10 To-do 队列与隔离 Worktree 无人值守执行

**① 目标**：待办排队后自动建独立 Worktree 交 Agent 执行，人工审查 Diff 后一键合并/丢弃。

**② Codeg 页面位置与操作路径**：左栏「待办」→ 新建 → 队列 → 运行卡 → 待审查页看 Diff 与会话日志 → 合并/丢弃。

**③ 用户可见行为**
- [ ] 新建/编辑待办：标题、提示词、Agent/模型、工作区、来源 Issue/PR URL。
- [ ] 流转状态：待处理→排队→执行→待审查→完成/失败/取消，列表用 Badge 展示。
- [ ] 自动创建独立 Worktree 分支（`worktree add`），写 `worktree_path`/`branch_name`。
- [ ] 无头执行并实时输出日志与进度；失败保留现场与 stderr。
- [ ] 展示待审查 Diff、改动文件与会话日志，可逐文件查看。
- [ ] 合并：合入目标分支，按开关删 Worktree；丢弃：删 Worktree+分支（二次确认）。
- [ ] 限制并发上限，支持暂停/继续队列。
- [ ] 重启 daemon 后恢复队列；未终结任务标「已中断」可重试。

**④ 数据表**：`todos`（全字段）、`sessions`。

**⑤ 归属 crate 与页面**：`runtime`（队列）· `git`（Worktree）· `acp`（执行）· `ui` · `db`；`Page::sidebar` + `Page::content` + `设置页`（并发上限）。

**⑥ 宿主原语**：`Table`、`Badge`、`Button`、`Modal`、`Input`、`Textarea`、`Select`、`Switch`、`diff-view`、`Alert`、`Progress`、`Pagination`。

**⑦ 验收方式**：单测 `todo_lifecycle_creates_and_merges_worktree`、`queue_respects_max_parallel`、`discard_removes_worktree_when_flag`；集成 `review_gate_blocks_merge_until_approved`、`queue_recovers_after_daemon_restart`；手工：跑一个改一行的任务，审查后合并并确认分支干净。

**⑧ 不做**：不自动解决合并冲突（转人工）；`auto_merge` 默认关闭，仅在该任务成功结束且无冲突时可用。

### 3.11 Automations（Cron 定时/按需无头任务）

**① 目标**：保存提示词与 Agent 参数，按 Cron 或手动触发无头执行并留运行历史。

**② Codeg 页面位置与操作路径**：左栏「自动化」→ 列表 → 编辑器（Cron/提示词/Agent/工作区）→ 启用 → 运行历史看状态与日志。

**③ 用户可见行为**
- [ ] 增删改自动化；校验五段式 Cron 并预览「下次运行」时间。
- [ ] 启用/停用/立即运行一次。
- [ ] 按计划无头执行，写 `last_run_at`/`last_status`。
- [ ] 记录运行历史：时间、耗时、状态、会话链接、日志。
- [ ] 结束时发送系统通知（受开关控制）。
- [ ] 跳过 daemon 离线期间错过的计划，记「已跳过」。
- [ ] 避免同一自动化重叠执行：上次未完则本次跳过并记录。

**④ 数据表**：`automations`、`sessions`。

**⑤ 归属 crate 与页面**：`runtime`（调度器）· `daemon`（宿主循环）· `ui` · `db`；`Page::content › 自动化` + `Page::sidebar`。

**⑥ 宿主原语**：`Table`、`Input`、`Select`、`Switch`、`Textarea`、`Badge`、`Button`、`Alert`、`Modal`、`VirtualList`。

**⑦ 验收方式**：单测 `cron_next_run_matches_spec`、`disabled_automation_not_scheduled`、`overlapping_run_is_skipped`；集成 `manual_trigger_creates_run`；手工：设 `*/2 * * * *` 观察两次运行与通知。

**⑧ 不做**：不做秒级/分布式 Cron；每条自动化只绑一个工作区，不跨区共享。

### 3.12 仓库面板（GitHub / GitLab / Gitea / Forgejo）

**① 目标**：在工作台内浏览 Issues、PR、CI Checks，执行 Merge，并把任意 Issue/PR 转成 To-do。

**② Codeg 页面位置与操作路径**：左栏「仓库」→ 连接配置 → Issues/PRs/Checks 三个 Tab → 详情 → Merge 或「转为待办」；右抽屉有快速面板。

**③ 用户可见行为**
- [ ] 新增连接：平台、实例 URL、PAT、仓库（owner/name），可测试连接。
- [ ] 浏览 Issues：状态/标签/关键词筛选、分页；详情正文与评论只读。
- [ ] 浏览 PRs：状态、源/目标分支、checks 汇总；详情含文件变更。
- [ ] 查看 Checks：名称/状态/耗时/日志链接。
- [ ] 执行 Merge：merge/squash/rebase 三选一，确认后调 API 并刷新。
- [ ] 把 Issue/PR 一键转待办，`source_ref` 落库。
- [ ] 保证 Token 只写不读：界面只显示「已配置」，视图 JSON 与日志不出现明文。

**④ 数据表**：`repo_connections`、`todos.source_ref`。

**⑤ 归属 crate 与页面**：`git`（四平台客户端）· `db` · `ui`；`Page::sidebar` + `Page::content` + `右侧抽屉` + `设置页`（默认平台）。

**⑥ 宿主原语**：`Tabs`、`Table`、`Badge`、`Button`、`Input(secret)`、`Select`、`Modal`、`markdown-preview`、`Pagination`、`Avatar`、`Alert`。

**⑦ 验收方式**：单测 `github_client_lists_issues_with_fixture`（四平台各一套 fixture）、`pr_merge_choice_maps_to_api`、`issue_to_todo_carries_source_ref`；集成 `token_never_rendered_in_view_json`；手工：拿一个真实 PR 走一次 Merge。

**⑧ 不做**：不做新建/编辑 Issue、评论、行内 Review；不做 OAuth（登录已剔除，统一 PAT）。

### 3.13 多 Agent 平铺看板（Codeg 无限画布首期替代）

**① 目标**：把并行会话铺成可点击的监控网格，一眼看清每个 Agent 的状态与产出。

**② Codeg 页面位置与操作路径**：左栏「画布」→ 无限画布节点；本项目首期为「多 Agent 看板」：中间网格卡片，点卡片进对话。

**③ 用户可见行为**
- [ ] 覆盖所有 running / waiting_approval 会话，支持 2/3/4 列切换。
- [ ] 在卡片展示 Agent、标题、状态、当前工具、最近一行输出、耗时、token。
- [ ] 点卡片打开/聚焦对应对话 Tab。
- [ ] 支持卡片操作：中止、静音通知、置顶。
- [ ] 空态引导「新建会话」。
- [ ] 只渲染可视卡片；50 个会话不卡。
- [ ] 持久化每个工作区的列数。

**④ 数据表**：`sessions.status`、`messages`（最近一条）、`workspaces.open_tabs_json`（看板列数）。

**⑤ 归属 crate 与页面**：`ui`（看板）· `runtime`（会话快照）；`Page::content › 多 Agent 看板`。

**⑥ 宿主原语**：`Grid`、`Card`/可点击 `Box`、`Badge`、`Progress`、`Avatar`、`Empty`、`Select`、`Button`、`Presence`、`Text`。

**⑦ 验收方式**：单测 `board_renders_one_card_per_running_session`、`card_click_focuses_chat_tab`、`grid_columns_persist_per_workspace`；集成 `fifty_sessions_render_within_budget`；手工：并发 4 个任务观察卡片状态流转。

**⑧ 不做**：不做缩放/平移无限画布与自由拖拽节点（docs/02 首期平铺看板，远期 `Canvas` 演进）。

### 3.14 Skills 与 MCP 管理

**① 目标**：按 Agent 管理 Skill 与 MCP 配置，支持本地扫描、Registry 搜索安装与权限预览。

**② Codeg 页面位置与操作路径**：左栏「Skills & MCP」→ 三个 Tab（Skills / MCP / Registry）→ 选 Agent → 启用/安装；安装前弹权限预览。

**③ 用户可见行为**
- [ ] 列出每个 Agent 的已装 Skills（名称、来源、版本、启用状态）。
- [ ] 扫描本地 MCP 配置（Claude/Codex/Cursor 等）并归一化展示（stdio/http、命令/URL）。
- [ ] 启用/禁用并写回对应 Agent 配置：先备份，失败回滚。
- [ ] 搜索 Registry：关键词 + 分页。
- [ ] 安装前预览权限（文件/网络/命令），确认后安装。
- [ ] 卸载/更新并记录来源；同名不同源冲突提示。
- [ ] 变更后提示「重启对应 Agent 会话生效」。

**④ 数据表**：`skills`、`mcp_servers`。

**⑤ 归属 crate 与页面**：`runtime`（扫描/安装）· `db` · `ui`；`Page::content › Skills & MCP`。

**⑥ 宿主原语**：`Tabs`、`Table`/`List`、`Input`、`Badge`、`Switch`、`Modal`、`Alert`、`Accordion`、`Button`、`Pagination`。

**⑦ 验收方式**：单测 `scan_local_mcp_configs_from_fixtures`、`toggle_skill_writes_backup_then_config`、`registry_search_parses_results`、`permission_preview_lists_scopes`；手工：装一个 MCP 后启动 Agent 确认工具可见。

**⑧ 不做**：不做账号/付费市场；不执行 Skill 代码，只做清单与配置管理。

### 3.15 Token 用量与成本分析

**① 目标**：多维度汇总 token 与成本，用趋势图和热力图定位消耗。

**② Codeg 页面位置与操作路径**：左栏「Token 用量」→ KPI 卡 + 趋势图 + 活动热力图 + 明细表；顶部筛选维度。

**③ 用户可见行为**
- [ ] 展示 KPI：今日/本周/本月 tokens、成本、缓存命中率。
- [ ] 绘制趋势折线/柱状（按天），点数据点看当天明细。
- [ ] 绘制 7×24 活动热力图（`Rect` 色阶）。
- [ ] 筛选维度：工作区/Agent/模型/会话/日期范围。
- [ ] 分页展示明细表（日期/Agent/模型/会话/输入/输出/缓存/成本）。
- [ ] 内置常见模型价目表并允许覆盖；未知模型标「未定价」。
- [ ] 显示无数据空态与「无价」提示。

**④ 数据表**：`token_usage`、`messages`（三类 token）。

**⑤ 归属 crate 与页面**：`runtime`（聚合与定价）· `ui`（图表）· `db`；`Page::content › Token 用量`。

**⑥ 宿主原语**：`Canvas`（`DrawCmd` Line/Rect/Circle/Text）、`Grid`、`Table`、`Select`、`Card`、`Badge`、`Empty`、`Pagination`、`Button`。

**⑦ 验收方式**：单测 `aggregate_by_day_sums_tokens_and_cost`、`cache_hit_rate_computed`、`filter_by_agent_narrows_rows`、`unknown_model_marked_unpriced`；集成 `canvas_commands_generated_for_trend`；手工：比对一个会话的 usage 与明细行。

**⑧ 不做**：不做在线账单/发票/多币种（固定 USD 价目表）。

### 3.16 Office 文档与 PDF 预览

**① 目标**：在对话旁并排预览 PDF 与 Office 文件，不能解析时一键交给系统应用。

**② Codeg 页面位置与操作路径**：右侧抽屉/中间 Tab 打开 `.pdf`/`.docx`/`.xlsx`/`.pptx`；与对话 Split 并排；顶部「用系统应用打开」。

**③ 用户可见行为**
- [ ] 识别 `.pdf`/`.docx`/`.xlsx`/`.pptx` 并选择对应预览器。
- [ ] 转换 docx→Markdown、xlsx→`Table`（多 sheet 切换）、pptx→分页文本。
- [ ] 分页展示 PDF 文本层；分页图像依赖宿主 `image` 槽（缺口时降级为文本 + 外部打开）。
- [ ] 用「用系统应用打开」调 QuickLook/默认应用。
- [ ] 并排显示对话与预览（`Split`，宽度可拖）。
- [ ] 手动刷新文件变更；解析失败显示可读原因。
- [ ] 拒绝 >50 MiB 的内嵌预览并提示外部打开。

**④ 数据表**：无表（路径来自工作区）。

**⑤ 归属 crate 与页面**：`runtime`（转换/QuickLook）· `ui`（预览视图）；`右侧抽屉` + `Page::content`。

**⑥ 宿主原语**：`markdown-preview`、`Table`、`Tabs`、`Tree`、`Button`、`Alert`、`Split`、`code-block`；**宿主缺口：`image` Widget 槽**（`220a034` 无 Image 节点，分页 PNG 无法内嵌）。

**⑦ 验收方式**：单测 `docx_converts_to_markdown_fixture`、`xlsx_converts_to_table_rows`、`pdf_text_layer_extracted`；集成 `quicklook_invocation_is_guarded`；手工：打开一份真实 PDF 与一份 xlsx。

**⑧ 不做**：不做内嵌 PDF/DOCX 排版引擎与编辑（docs/02：转 Markdown/表格/分页图 + QuickLook）；分页图内嵌待宿主补 `image` 槽。

### 3.17 Browser Agent 与 Computer Use

**① 目标**：把外部浏览器的页面结构、控制台错误与可选桌面操作暴露给 Agent，并保留人工确认。

**② Codeg 页面位置与操作路径**：专项视图「浏览器」：控制栏 + 标签页列表 + DOM 树 + console 列表 + 截图；Computer Use 在浏览器专项视图顶部开关。

**③ 用户可见行为**
- [ ] 启动/连接 `browser-agent`，显示连接状态与标签页列表。
- [ ] 打开/切换 URL，显示标题与加载状态。
- [ ] 浏览 DOM 树，点节点复制选择器。
- [ ] 列出 console 错误/警告（时间/级别/文本/来源）。
- [ ] 保存截图为 PNG 并外部打开；宿主补 `image` 槽后内嵌。
- [ ] 提供 Computer Use 开关（默认关）；开启前列出可操作窗口，每个动作逐次确认。
- [ ] 记录所有控制动作的审计日志（动作/目标/结果/时间）。

**④ 数据表**：无表；截图存插件配置目录 `screenshots/`。

**⑤ 归属 crate 与页面**：`runtime`（browser/cua 适配）· `ui` · `protocol`；`Page::content › 浏览器`。

**⑥ 宿主原语**：`Input`、`Button`、`Tree`、`Table`、`code-block`、`Alert`、`Switch`、`Modal`、`Badge`、`Presence`；快照显示需 `image` 槽（缺口）。

**⑦ 验收方式**：单测 `browser_agent_connects_and_lists_tabs`、`dom_tree_parsed_to_tree_nodes`、`console_errors_rendered`；集成 `cua_action_requires_confirmation`；手工：打开一个本地页面，点元素复制选择器。

**⑧ 不做**：不内嵌 WebView（docs/02 红线）；不做无确认的自动系统操作；不随包分发 Chromium（复用本机浏览器）。

### 3.18 多端延伸、外围工具与深度个性化

**① 目标**：用本地服务、CLI、IM 渠道、通知、加密备份与 WebDAV 把工作台接出去，外观统一走宿主主题。

**② Codeg 页面位置与操作路径**：设置页配置本地服务与通知；左栏「脚手架与同步」的同步子页配置渠道/备份并看状态；CLI 在终端外部使用。

**③ 用户可见行为**
- [ ] 启用/停用本地 HTTP/WS 服务（端口可配，默认关，仅 `127.0.0.1`），显示运行状态。
- [ ] 提供 CLI 子命令、stdin 管道与 `--json` 事件流。
- [ ] 配置 IM 渠道（Telegram/飞书/企业微信）并测试发送；消息转发到指定会话。
- [ ] 提供通知三开关：系统通知/提示音/Dock 弹跳。
- [ ] 导出/导入加密备份（AES-256-GCM 口令）；上传/下载 WebDAV 配置。
- [ ] 跟随宿主主题；聊天最大宽度可调；无自定义 CSS/壁纸。
- [ ] 统一收纳外部消息到「外部消息」会话并标注来源。
- [ ] 保护现有数据库：备份/恢复失败时给出可读原因，不破坏数据。

**④ 数据表**：`sync_configs`。

**⑤ 归属 crate 与页面**：`runtime`（服务/渠道/备份）· `cli` · `daemon` · `ui`；`设置页` + `Page::content › 脚手架与同步`。

**⑥ 宿主原语**：`Input(secret)`、`Switch`、`Select`、`Button`、`Alert`、`Table`、`Modal`、`Badge`、`Progress`。

**⑦ 验收方式**：单测 `local_server_disabled_by_default`、`cli_streams_json_events`、`webdav_backup_roundtrip_encrypted`、`wrong_passphrase_is_rejected`；集成 `notification_emitted_on_task_done`；手工：导出备份到 WebDAV，换机恢复后再打开会话。

**⑧ 不做**：不做 URL Scheme（宿主无注册能力）；不做自定义 CSS/壁纸/12 主题（统一 `TokenPalette`）；不做 10 语言（全中文红线）；不做远程浏览器工作台/Docker/移动端 UI（零 WebView；本地 HTTP 只提供 JSON API）。

## 四、18 域清单总表

| 序号 | 域 | crate | 页面 | 验收测试（代表） | 状态 |
| :-: | :--- | :--- | :--- | :--- | :-: |
| 1 | 统一 ACP 智能体接入与管理 | acp / db / ui | 设置页 + content | `builtin_registry_covers_twenty_presets` | |
| 2 | 富结构化对话流与交互卡片 | acp / protocol / ui | content | `permission_decision_roundtrip` | |
| 3 | 跨 Agent 会话聚合与检索 | acp / db / ui | sidebar + content | `fts5_search_returns_ranked_hits` | |
| 4 | 多智能体协作委托 | mcp / runtime / acp | content | `delegate_creates_child_session` | |
| 5 | 代码编辑器与文件标签页 | ui / runtime | 右侧抽屉 + content | `add_to_chat_payload_matches_selection` | |
| 6 | Git、Worktree 与冲突合并 | git / ui | 右侧抽屉 + content | `resolve_hunk_writes_ours_theirs_both` | |
| 7 | 集成终端 | runtime / daemon / ui | 底部终端 | `pty_echo_roundtrip` | |
| 8 | 多栏分屏与工作区布局 | ui / db | content | `layout_restored_on_workspace_switch` | |
| 9 | 项目脚手架启动器 | runtime / ui | content | `create_project_from_template_in_temp_dir` | |
| 10 | To-do 队列与 Worktree 执行 | runtime / git / acp / ui | sidebar + content | `todo_lifecycle_creates_and_merges_worktree` | |
| 11 | Automations | runtime / daemon / ui | content + sidebar | `cron_next_run_matches_spec` | |
| 12 | 仓库面板 | git / db / ui | sidebar + content + 抽屉 | `pr_merge_choice_maps_to_api` | |
| 13 | 多 Agent 平铺看板 | ui / runtime | content | `board_renders_one_card_per_running_session` | |
| 14 | Skills 与 MCP 管理 | runtime / db / ui | content | `toggle_skill_writes_backup_then_config` | |
| 15 | Token 用量与成本分析 | runtime / ui / db | content | `aggregate_by_day_sums_tokens_and_cost` | |
| 16 | Office 与 PDF 预览 | runtime / ui | 右侧抽屉 + content | `xlsx_converts_to_table_rows` | |
| 17 | Browser Agent 与 Computer Use | runtime / ui / protocol | content | `cua_action_requires_confirmation` | |
| 18 | 多端延伸与外围工具 | runtime / cli / daemon / ui | 设置页 + content | `webdav_backup_roundtrip_encrypted` | |

## 五、跨域红线核对表

| 红线 | 可检查判据 | 验证方式 |
| :--- | :--- | :--- |
| 无登录页 | ① 首帧根节点是 `Page`，无登录 `Modal`；② 14 张表无 users/accounts/身份表；③ UI 文案不出现「登录/注册/验证码/密码」；④ 冷启动不需要任何凭证 | 集成 `first_render_has_no_auth_gate`；`rg -n "登录\|注册\|验证码\|password" crates/`（仅允许备份口令）；手工冷启动 |
| 无桌面宠物 | ① 无宠物窗口/透明置顶窗口；② 无 pet/桌宠资源与依赖；③ `plugin.toml` 不申请窗口类能力 | `rg -n "pet\|桌宠\|宠物\|always_on_top" crates/ scripts/ plugin.toml` 0 命中；检查插件包资源清单 |
| 无 WebView | ① `Cargo.lock` 无 wry/tauri/webkit/cef；② 包内无 `.html/.js/.css`；③ 视图节点只在白名单内 | `rg -n "wry\|tauri\|webkit\|cef" Cargo.toml Cargo.lock crates/`；`view_json_uses_only_whitelisted_kinds` |
| 零硬编码色 | ① 无 `#RRGGBB`/`rgb()`/`hsl()` 字面量；② 颜色字段只出现 `ColorToken`；③ 无自定义 CSS/主题包 | `rg -n "#[0-9a-fA-F]{6}\|rgb(\|hsl(" crates/`；序列化视图快照断言只含 token |
| 全中文 | ① 所有 Text/Button/Alert/Tab/tooltip 文案为中文；② 英文白名单仅专有名词（ACP/GitHub/PR 等）与路径；③ 报错与日志中文 | 单测 `all_view_labels_are_chinese`（白名单表）；逐页走查 18 域 |
| 空闲零轮询 | ① 无常驻 `interval`/`sleep` 循环（Cron 用下次到期定时、PTY 用阻塞读）；② 空闲 60s 无 `view_patched`/`terminal_output` 帧；③ 空闲 CPU <0.5% | 集成 `idle_120s_emits_zero_frames`；`sample`/活动监视器 60s；人工审 `rg "interval\(\|loop \{"` |

> 红线判定为「任一判据失败即整体不通过」，不允许用「后续补」豁免。
