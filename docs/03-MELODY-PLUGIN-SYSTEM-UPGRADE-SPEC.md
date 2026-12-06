# 03. 宿主通信与原生组件契约真源（对齐 `melody-alpha` 协议 `d4b0ce2` · 宿主 `461e643` · 旁路协议 v2）

`melody-alpha` 的插件系统升级（旁路协议 **v2**，含 PR #1 自由度升级 + PR #2 文件拖放与多窗口/独立浮窗）**已全部落地**，`melody-plugin-agents` 的 `Cargo.lock` 当前仍 pin `melody-plugin-api` 于 `d4b0ce2`（`d4b0ce2..461e643` 间协议 crate 零改动），宿主运行时与交互行为已同步对齐至 `melody-alpha#4`（`461e643`）。

本文档直接从以下真实源码核对，作为插件开发与维护的唯一接口真源：

- 宿主协议底座：`melody-alpha/crates/melody-plugin-api/src/`（`lib.rs`、`manifest.rs`、`permission.rs`、`view.rs`、`event.rs`、`patch.rs`、`window.rs`）
- 宿主旁路后端：`melody-alpha/crates/melody-plugin-host/src/`（`backend.rs`、`sidecar_backend.rs`）
- 宿主插件运行时、渲染与子窗口管理：`melody-alpha/crates/melody-app/src/plugins/`（`manager.rs`、`pages.rs`、`renderer.rs`、`window_manager.rs`、`widgets/`）与 `melody-alpha/crates/melody-app/src/shell/mod.rs`
- 本插件协议真源：`crates/agents-protocol/src/`（`lib.rs`、`frame.rs`、`pane.rs`、`bridge.rs`、`error.rs`）

---

## 一、清单与环境变量契约

- 源码真源：`melody-plugin-api/src/manifest.rs`、`permission.rs`、`melody-plugin-host/src/sidecar_backend.rs`、本仓 `plugin.toml`

### 1.1 `plugin.toml` 关键字段

> **注意**：`PluginManifest` **没有** `protocol` 字段。旁路协议版本由宿主在 `start` 帧下发，插件在 `ready` 帧声明自己实现的版本（`2`），清单不重复声明，避免出现第二个可漂移的版本源。

```toml
id = "melody.agents"
name = "多智能体工作台"
version = "0.1.0"
description = "纯 GPUI 原生的多智能体 AI 编码工作台：多 Agent 会话编排、Worktree 隔离、To-do 队列、Cron 自动化、仓库面板与 Token 用量统计"
entry = "bin/melody-agents-macos-aarch64"
runtime_tier = "sidecar"

[sidecar_entries]
macos-aarch64 = "bin/melody-agents-macos-aarch64"
windows-x86_64 = "bin/melody-agents-windows-x86_64.exe"

[navigation]
icon = "bot"
label = "智能体"
order = 10

[permissions]
fs_read = true
fs_write = true
notifications = true
process_exec = true
pty = true
background_daemon = true
local_server = true
os_automation = true
# 显式域名白名单（禁止 `*`，仅允许裸域名与 `*.` 前缀通配，上限 64 条）
http_domains = [
  "api.github.com",
  "github.com",
  "gitlab.com",
  "gitea.com",
  "codeberg.org",
  "*.githubusercontent.com",
  "registry.modelcontextprotocol.io",
]
# 能力总线调用白名单（上限 64 条；本插件不主动调用其他插件）
bus_invoke = []

# 导出的能力（`[[exports]]`，单插件上限 256 个；宿主注册为 `<plugin_id>::<method>`）
[[exports]]
method = "agents.list_sessions"
title = "列出会话"
description = "按工作区列出最近更新的会话，供外部 Agent 找到可续接的上下文。"
input_schema = { type = "object", properties = { workspace_id = { type = "string" }, limit = { type = "integer", minimum = 1, maximum = 200, default = 20 } }, required = [] }
```

- 本插件共声明 4 个 `[[exports]]`：`agents.list_sessions`、`agents.create_todo`、`agents.delegate_task`、`agents.get_status`（与 `crates/agents-daemon/src/exports.rs` 同名常量由单测逐条钉住）。
- `[[settings]]` 映射 `Vec<SettingField>`，其中 `type = "path"` + `directory = true` 选中后宿主会自动把该目录加入本插件的授权目录列表。

### 1.2 宿主注入的环境变量（spawn 时一次性注入）

| 变量名 | 说明 |
| :--- | :--- |
| `MELODY_PLUGIN_ID` | 插件 id（`melody.agents`） |
| `MELODY_CONFIG_DIR` | 宿主配置根目录绝对路径（插件私有 SQLite 与状态存放在此目录下） |
| `MELODY_AUTHORIZED_DIRS` | 用户授权目录的 **JSON 字符串数组**（如 `["/Users/foo/proj"]`，无授权时为 `[]`；运行期变化由 `authorized_dirs_changed` 帧热推送） |
| `MELODY_PLUGIN_DIR` | 插件包目录绝对路径（用于定位随包分发的 `melody-agents-mcp` / `melody-agents-cli` 等伴生二进制） |
| `MELODY_PROTOCOL_VERSION` | **`"2"`**（来自宿主 `SIDECAR_PROTOCOL_VERSION = 2`；与清单/视图基础协议常量 `melody_plugin_api::PROTOCOL_VERSION = 1` 独立编号） |

---

## 二、Sidecar NDJSON 双向帧契约（v2）

- 源码真源：`melody-plugin-host/src/sidecar_backend.rs`、`crates/agents-protocol/src/frame.rs`

### 2.1 硬规则与传输常量

| 常量 / 规则 | 现行值（v2） | 源码位置 |
| :--- | :--- | :--- |
| `SIDECAR_PROTOCOL_VERSION` / `MIN` | `2` / `1` | `sidecar_backend.rs`、`frame.rs` |
| 单帧上限（`MAX_SIDECAR_FRAME_BYTES` / `MAX_LINE_BYTES`） | **4 MiB**（`4 * 1024 * 1024`，v1 为 1 MiB） | `sidecar_backend.rs`、`frame.rs` |
| 推流队列容量（`MAX_PENDING_PUSHES`） | **256 帧**（v1 为 64 帧；满则丢弃新帧并记错误，不阻塞读线程） | `sidecar_backend.rs` |
| 单块终端输出上限（`MAX_TERMINAL_CHUNK_BYTES` / `MAX_TERMINAL_CHUNK`） | **64 KiB**（`64 * 1024`） | `sidecar_backend.rs`、`frame.rs` |
| 默认超时与停机阶梯 | 请求 `10s`、`ready` 握手 `2s`、`stop` 应答 `500ms`、关 stdin 后优雅退出 `2s` | `sidecar_backend.rs` |
| 通道分离 | `stdout` 仅输出单行紧凑 JSON（`\n` 分隔）；诊断日志一律写 `stderr`（单行截断 8192 B） | `sidecar_backend.rs`、`frame.rs` |
| 进程回收与代际隔离 | Unix `process_group(0)` 整组回收，Windows `taskkill /T /F`；重启按进程 `generation` 原子隔离在途请求、推流与握手状态 | `sidecar_backend.rs` |
| 向前兼容 | 两侧遇到未知 `type` 均不报错：插件侧解码为 `Unknown`，宿主侧对照 `KNOWN_FRAME_KINDS` 记日志丢弃 | `sidecar_backend.rs`、`frame.rs` |

### 2.2 握手与版本协商

1. 宿主拉起 sidecar 后发 `start` 帧（携带 `protocol = 2` 与 `min_protocol = 1`）。
2. 插件收到 `start` 后立即发 `ready { protocol: 2, plugin_version }` 握手帧，并按 `request_id` 回复 `response`。
3. 宿主在 `DEFAULT_READY_TIMEOUT`（2s）内收到 `ready` 即协商为 v2；若旧插件不发 `ready` 或超时，宿主按 v1 兼容运行且不再发送 v2 帧。插件校验 `min_protocol > SIDECAR_PROTOCOL_VERSION` 时直接拒绝。

### 2.3 宿主 → 插件（stdin，`HostFrame`，11 种已知类型）

| `type` | 协议 | 是否需应答 | 实际字段 |
| :--- | :---: | :---: | :--- |
| `start` | v1+ | 是（回 `request_id`） | `request_id`, `protocol`, `min_protocol?`, `plugin_id`, `plugin_dir`, `config_dir`, `authorized_dirs`, `settings` |
| `render` | v1+ | 是（必带 `view`） | `request_id`, `settings` |
| `dispatch` | v1+ | 是（`view` 可省略） | `request_id`, `event`（`UiEvent`）, `settings`, **`window_id?`**（v2：`None` = 主窗口，`Some(id)` = 事件来源子窗口） |
| `settings_changed` | v1+ | 是（`view` 可省略） | `request_id`, `settings` |
| `stop` | v1+ | 是（超时 500ms） | `request_id` |
| `terminal_input` | v1+ | 否（单向） | `pane_id`（**局部 id，不含插件前缀**）, `bytes`（`u8` 数组，≤ 64 KiB） |
| `terminal_resize` | v1+ | 否（单向） | `pane_id`（**局部 id**）, `cols`, `rows` |
| `authorized_dirs_changed` | **v2** | 否（单向） | `authorized_dirs: Vec<String>`（整份替换，插件热更新无需重启） |
| `invoke` | **v2** | 是（回 `result` 或 `error`） | `request_id`, `method`, `caller`, `depth`, `params: Value`（能力总线调用） |
| `host_action_result` | **v2** | 否（单向回填） | `request_id`, `ok: bool`, `path?: String`, `error?: String`（回填 `pick_path` / `authorize_dir` / 窗口帧；`ok == false` 时 `error` 必填） |
| `shutdown` | v1+ | 否（随后关 stdin） | 无额外字段（插件读到 `shutdown` 或 EOF 后应在 2s 内优雅退出并回收子进程/PTY） |

### 2.4 插件 → 宿主（stdout，`PluginFrame`，14 种已知类型）

| `type` | 协议 | 语义 | 实际字段 |
| :--- | :---: | :--- | :--- |
| `ready` | **v2** | 握手：声明协议版本 | `protocol: u32`（`2`）, `plugin_version?: String` |
| `response` | v1+ | 应答宿主请求 | `request_id`, `ok: bool`, `error?: String`, `view?: ViewNode`, **`result?: Value`**（v2：`invoke` 结果） |
| `view_replaced` | v1+ | 主动推送主窗口整棵视图树 | `view: ViewNode` |
| `view_patched` | v1+ | 主动推送主窗口增量补丁 | `ops: Vec<ViewPatchOp>` |
| `terminal_output` | v1+ | 主动推送终端原始字节 | `pane_id: String`（**局部 id**，宿主自动拼成 `melody.agents:<local>`）, `bytes: Vec<u8>`（≤ 64 KiB） |
| `notification` | v1+ | 主动发送系统通知 | `title`, `subtitle?`, `body`, `silent`, **`action_id?: String`**（v2：点击后宿主回传 `UiEvent::NotificationClicked { id }`） |
| `clipboard_write` | **v2** | 写入系统剪贴板 | `text: String` |
| `pick_path` | **v2** | 打开原生文件/目录选择器 | `request_id`, `mode`（`"directory"` \| `"file"`）, `title?: String`（结果经 `host_action_result` 回填） |
| `authorize_dir` | **v2** | 将用户选定目录加入授权根 | `request_id`, `path: String`（结果经 `host_action_result` 回填，生效后宿主推送 `authorized_dirs_changed`） |
| `open_window` | **v2** | 打开（或聚焦并更新）子窗口 | `request_id?: u64`, `window_id`, `title`, `width?`, `height?`, `floating`, `view`（平铺 `WindowSpec`） |
| `update_window` | **v2** | 更新已存在子窗口 | `request_id?: u64`, `window_id`, `view?`, `patches?`（平铺 `WindowUpdate`，二选一） |
| `close_window` | **v2** | 主动关闭子窗口 | `request_id?: u64`, `window_id`（平铺 `WindowClose`） |
| `fault` | **v2** | 插件自认故障 | `message: String`（宿主计入熔断阈值） |
| `log` | v1+ | 结构化日志 | `level`（`error`/`warn`/`info`/`debug`/`trace`）, `message` |

- **`pick_path` 进程级单面板并发锁与冲突回填**（`melody-alpha/crates/melody-app/src/plugins/pages.rs`）：
  - 宿主对原生文件/目录选择器使用**跨插件进程内全局**互斥锁（静态锁 `PATH_PICK_IN_FLIGHT` + RAII 守卫 `PathPickGuard`）：同一时刻整个宿主进程只允许打开一个系统选择器，A 插件的 `pick_path` 会同时阻塞 B 插件的 `pick_path` 与宿主设置页路径选择器；打开系统面板前宿主调用 `cx.activate(true)` 将应用窗口置前，避免面板被主窗口遮挡导致看似无响应；
  - 若已有系统选择器处于打开状态，新的 `pick_path` 不会叠加第二个面板，而是立即收到 `host_action_result`（`ok: false`，`error: "已有系统文件选择面板打开，请先完成或取消它"`）；待在途面板完成或取消后，互斥锁随守卫释放自动解除；
  - **插件侧处理建议**：收到 `host_action_result` 且 `ok == false` 时应读取或向用户透出 `error` 字段，不要把所有 `!ok` 一概当作用户主动取消（例如统一提示「未选择路径」），避免将锁冲突误报为取消操作。

---

## 三、`ViewPatchOp` 增量补丁与视图推流校验契约

- 源码真源：`melody-alpha/crates/melody-plugin-api/src/patch.rs`、`melody-alpha/crates/melody-plugin-host/src/sidecar_backend.rs`、`melody-alpha/crates/melody-app/src/plugins/manager.rs`、`melody-alpha/crates/melody-app/src/plugins/pages.rs`
- 原子性：`apply_patches` 在克隆树上顺序应用全部操作，末尾再跑整树 `ViewNode::validate()`；任意一步失败时原树保持不变。
- 标签：`#[serde(tag = "op", rename_all = "snake_case")]`
  - `replace_node { id, node }`（可替换根节点）
  - `append_text { id, delta }`（支持带 `id` 的 `Text.content`、`CodeEditor.value` 以及 `Button`/`Badge`/`Alert`/`Card`/`Empty`/`Progress`/`Switch`/`Checkbox`/`Modal`/`Input`/`Textarea`/`MentionInput` 的主文本字段；字符长度校验上限 `MAX_TEXT_LEN = 16 KiB`）
  - `set_widget_props { id, props }`（整块替换 `Widget.props`，序列化上限 `MAX_WIDGET_PROPS_BYTES = 64 KiB`）
  - `insert_child { parent_id, index, node }`（支持 `VStack`、`HStack`、`Grid`、`VirtualList`）
  - `remove_node { id }`（不可删根节点）
- 可定位节点：除所有必填 `id` 的交互/高阶节点（含 `CodeEditor`、`Presence`）外，`Box`、`Split`、`Text`、`Image` 提供可选 `id: Some(...)` 后均可被补丁直接定位（例如本插件流式助手气泡通过 `Text.id = "msg-stream-<stem>"` 定点更新）。
- **视图推流校验或应用失败时的非破坏提示**：
  - 当 Sidecar 主动推送的 `view_replaced` 未通过 `ViewNode::validate()`（传输层作为 `PluginPush::ViewRejected` 上报或管理层校验失败），或 `view_patched` 应用失败时，宿主仍保持插件为 `Running` 状态（**不计入故障熔断**，也不会替换为故障占位页），并保留上一次有效视图；
  - **单向内部消化（无回传帧）**：校验或补丁失败的拒绝**只在宿主内部消化，不会向插件回传任何帧**；插件侧无法感知当次推流被丢弃，只能依靠宿主页头提示定位并等待下一次有效推流恢复；
  - **页头非破坏警告条与固定文案**：宿主会在插件页面顶部展示非破坏性警告条（`Alert::warning`，id 为 `plugin-view-warning`），固定文案前缀为 `「插件推来的视图未通过校验，正在显示上一次有效视图：{reason}」`（`view_patched` 应用失败同样走这一固定前缀），避免界面停留在旧视图上看似静默无响应；
  - 当下一次有效的 `view_replaced` 或 `view_patched` 到达并成功应用后，该警告条自动清除。

---

## 四、UI 节点、文件拖放、多窗口与原生 Widget 槽契约

### 4.1 工作台布局与 v2 交互节点（`view.rs` / `event.rs`）

- **`ViewNode::Page { sidebar?, shortcuts: Vec<ShortcutSpec> (≤24), drop_target?: String, content }`**
  - `sidebar` 挂载宿主中间毛玻璃侧栏（`None` 时自动隐藏），`content` 挂载主工作区；只允许作为根节点；
  - `shortcuts`：页面获得焦点时生效的快捷键列表，`ShortcutSpec { id, key, label? }`（如 `cmd+k` / `cmd+n` / `cmd+shift+r`，`cmd` 在 Windows/Linux 映射为 `ctrl`）→ `UiEvent::Shortcut { id, key }`；
  - `drop_target`：页面级拖放接收 id（全局唯一，见 §4.2）→ `UiEvent::FilesDropped { target_id, paths }`。
- **`ViewNode::Box { id?, padding, radius, background?, border?, max_width?, clickable, context_menu: Vec<ContextMenuItem> (≤16), accept_drops: bool, child }`**
  - `clickable == true` 或 `accept_drops == true` 时 `id` 必填且全局唯一；
  - `context_menu`：`ContextMenuItem { id, label, disabled }` → `UiEvent::ContextMenuAction { id, item_id }`；
  - `accept_drops`：开启后接收本地文件/目录拖放 → `UiEvent::FilesDropped { target_id, paths }`。
- **`ViewNode::Text { id?, content, style }`** — 可选 `id` 支持 `ViewPatchOp` 定点替换/追加。
- **`ViewNode::CodeEditor { id, value, language?, read_only, rows (1..=200), line_numbers }`**
  - 文本上限 `MAX_CODE_EDITOR_LEN = 256 KiB` 字符（与 `Textarea` 的 16 KiB 区分），带行号与语法高亮；
  - 回传事件：`UiEvent::CodeEditorChanged { id, value }`（失焦/去抖）、`UiEvent::CodeEditorSave { id, value }`（保存快捷键）。
- **`ViewNode::Image { id?, src, alt?, width?, height?, fit: "contain" | "cover" | "fill", radius }`**
  - `src` 上限 `MAX_IMAGE_SRC_LEN = 1024` 字符，只接受 `plugin:<包内相对路径>` 与 `file:<绝对路径>`；`file:` 必须落在该插件授权目录、包目录或配置目录内，否则宿主渲染拒绝占位卡。
- **`ViewNode::Split { id?, direction: "horizontal" | "vertical", resizable: bool, first, second, ratio (0.05..=0.95) }`** → `UiEvent::SplitResized { id, ratio }`；
- **`ViewNode::Tabs { id, tabs: [{ id, label, badge?, closable, dirty }], selected? }`** → `UiEvent::TabSelected { id, tab_id }`、`UiEvent::TabClosed { id, tab_id }`；
- **`ViewNode::VirtualList { id, stick_to_bottom: bool, children (≤2000) }`**；
- **`ViewNode::MentionInput { id, value, placeholder?, attachments: Vec<String> (≤16 条, 每条 ≤512 字符), suggestions: Vec<SelectOption> (≤64), submit_on_enter: bool, busy: bool, accept_drops: bool (默认 true) }`** → `MentionQuery`、`MentionSelected`、`ComposerSubmitted`、`ComposerCancelled`、`FilesDropped`；
- **`ViewNode::Canvas { id, width (≤8192), height (≤8192), commands: Vec<DrawCmd> (≤4096) }`** → `UiEvent::CanvasClick { id, hit_id? }`；
- **`ViewNode::Transition { key, kind, child }`** / **`ViewNode::Presence { id, visible, child }`**。

### 4.2 文件拖放契约（PR #2）

- 源码真源：`melody-plugin-api/src/view.rs`、`event.rs`，本仓 `crates/agents-ui/src/dropped_paths.rs`、`crates/agents-ui/src/view/mod.rs`
- **三种拖放目标**：
  1. `MentionInput.accept_drops`（默认 `true`）：拖入即添加聊天附件；
  2. `Box.accept_drops`（默认 `false`，开启时 `id` 必填）：指定容器接收拖放（如输入区容器 / 文件区）；
  3. `Page.drop_target`（默认 `None`）：整页级兜底拖放目标（本插件设为 `PAGE_DROP`）。
- **回传事件**：`UiEvent::FilesDropped { target_id, paths }`。宿主在渲染层将路径规范化为绝对路径、去重、校验存在性，并执行硬上限：`MAX_DROPPED_PATHS = 64`、`MAX_DROPPED_PATH_LEN = 4096`。
- **插件侧统一边界（`dropped_paths.rs`）**：UI 与 daemon 复用同一过滤器——单条长度上限 512 字符（`MAX_MENTION_ATTACHMENT_LEN`）、输入框附件上限 16 条（`MAX_MENTION_ATTACHMENTS`）、页面级上限 64 条（`MAX_DROPPED_PATHS`），去重并对超长/超量给出中文提示；被拒路径不会进入目录授权或文件系统访问。

### 4.3 子窗口 / 独立浮窗契约（PR #2）

- 源码真源：`melody-plugin-api/src/window.rs`、`event.rs`、`melody-app/src/plugins/window_manager.rs`，本仓 `crates/agents-daemon/src/windows.rs`、`app.rs`
- **请求数据结构与约束**：
  - `WindowSpec`（`open_window`）：`window_id`（遵循节点 id 规则，插件内唯一）、`title`（≤ `MAX_WINDOW_TITLE_LEN = 128` 字符，空串回退 `"插件窗口"`）、`width`/`height`（默认 `720 × 480`，合法区间 `[240..=3840] × [160..=2160]`，越界裁剪，非有限数拒绝）、`floating: bool`（`true` 为置顶浮窗）、`view: ViewNode`。
  - 数量上限：单插件同时最多 **`MAX_PLUGIN_WINDOWS = 8`** 个子窗口；对已存在的 `window_id` 再发 `open_window` 会聚焦并整树更新，不重复创建。
  - `WindowUpdate`（`update_window`）：`window_id` + `view` 或 `patches` 二选一（同时给出以 `view` 为准，皆空拒绝）。
  - `WindowClose`（`close_window`）：`window_id`。
  - 以上三帧均可带可选 `request_id`，宿主通过 `host_action_result` 回填结果（成功时 `path` 为空，失败时 `error` 为中文原因）。
- **事件路由与关闭语义**：
  - 子窗口内触发的交互经 `dispatch` 帧附带 `window_id: Some("<id>")` 送达插件（主窗口省略/`None`）；
  - 用户点击子窗口关闭按钮后，宿主回传 `UiEvent::WindowClosed { window_id }`（按实例代际隔离，防旧窗口迟到事件污染新实例），后续针对该 `window_id` 的更新/关闭会被宿主拒绝；
  - 本插件支持三类内容弹出（`WindowContent::Session` / `Editor` / `Terminal`），窗口 id 单调递增不复用（`win-1`、`win-2`…）。

### 4.4 原生 Widget 槽（`melody-alpha/crates/melody-app/src/plugins/widgets/`）

| `kind` | 真实 Props（严格以源码为准） | 回传事件 / 旁路流 |
| :--- | :--- | :--- |
| `markdown-preview` | `{"markdown": String, "wrap"?: bool}` | — |
| `code-block` | `{"code": String, "language"?: String}` | `WidgetEvent { event: "copy", payload: {"bytes"} }` |
| `code-view` | `{"code": String(≤16KiB), "language"?: String, "path"?: String, "start_line"?: u32, "selected"?: [u32, u32]}` | `WidgetEvent { event: "add_to_chat", payload: {"path", "from", "to", "language", "text"} }` |
| `diff-view` | `{"diff": String(≤512KiB，最多渲染 4000 行), "path"?: String, "mode"?: "unified" \| "side_by_side"}` | `WidgetEvent { event: "resolve_hunk", payload: {"hunk_index": usize, "choice": "ours" \| "theirs" \| "both"} }` |
| `terminal` | `{"pane_id": "melody.agents:<local>", "title"?: String, "cols"?: u16, "rows"?: u16}` | 输出走 `terminal_output` 帧；输入/缩放走 `terminal_input` / `terminal_resize` 帧 |

> **关键防踩坑提示**：`terminal` 槽的 `props.pane_id` **必须**包含插件前缀（`"melody.agents:<local>"`），而 Sidecar 发出的 `terminal_output` 与收到的 `terminal_input` / `terminal_resize` 帧里的 `pane_id` 是**局部名 `<local>`**（由宿主 `sidecar_backend.rs` 自动加/剥前缀；对应工具函数见 `crates/agents-protocol/src/pane.rs`）。

### 4.5 `Modal` 单弹窗与 `Esc` 兜底运行时契约（PR #4）

- 源码真源：`melody-alpha/crates/melody-app/src/plugins/renderer.rs`（`topmost_open_modal`、`pin_topmost_modal`）、`melody-alpha/crates/melody-app/src/plugins/pages.rs`、`melody-alpha/crates/melody-app/src/shell/mod.rs`（`on_rail_menu_key_down`、`close_topmost_plugin_modal`）
- **同帧单弹窗选择与渲染约束**：
  - 宿主在渲染前调用 `pin_topmost_modal` 对整棵 `ViewNode` 树（跨 `Page.sidebar` 与 `Page.content`）选出唯一顶层弹窗，同一帧仅渲染 **DFS 最后一个可见且 `open: true` 的 `Modal`**，压制其余同帧 `open` 弹窗以防遮罩叠加；
  - DFS 先遍历 `Page.sidebar` 再遍历 `Page.content`，因此 `Page.content` 内的打开弹窗优先于 `Page.sidebar`；
  - 嵌套 `open: true` 的 `Modal` 停在最外层（不继续下钻内层 `Modal`，避免压制父弹窗导致整片空白）；
  - 仅下钻可见子树：关闭的父弹窗（`open: false`）、不可见的 `Presence`（`visible: false`）与收起的 `Accordion` 条目（`expanded: false`）内的弹窗均不参与选择。
- **壳层 `Esc` 兜底关闭顺序**（捕获阶段原始按键事件）：
  1. 若侧栏 `...` 菜单处于展开状态，优先关闭菜单（插件弹窗保持）；
  2. 若命令面板当前可见，壳层不介入（交由命令面板自行处理 `Esc`）；
  3. 否则若当前路由在插件页且 `topmost_open_modal` 命中打开的 `Modal`，宿主向该最顶层 `Modal` 派发 `UiEvent::ModalClosed { id }` 并调用 `stop_propagation`（阻止底层输入框等控件同时收到本次 `Esc`）。

---

## 五、伴生进程本地桥接契约（与 Sidecar 通道区分）

- 源码真源：`crates/agents-protocol/src/bridge.rs`、`crates/agents-daemon/src/bridge_server.rs`
- 独立伴生二进制（`melody-agents-mcp`、`melody-agents-cli`）不经宿主 stdin/stdout，而是读取 `$MELODY_CONFIG_DIR/bridge.json`（`{port, protocol: 1, pid}`，仅监听 `127.0.0.1`、unix 权限 `0600`、daemon 退出时删除），以紧凑单行 NDJSON 收发 `submit_task` / `query_status` / `cancel_task` / `steer_task`（steer 上限 16 KiB）与 `progress` / `completed` / `failed` 事件。
