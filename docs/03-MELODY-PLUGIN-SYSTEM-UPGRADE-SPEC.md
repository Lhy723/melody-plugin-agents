# 03. 宿主通信与原生组件契约真源（对齐 `melody-alpha` `220a034`）

`melody-alpha` 的插件系统升级（`PL-19`，提交 `11080be..220a034`）**已全部落地**。本文档直接从 `/Users/lhy/Project/Client/melody-alpha` 源码核对，作为 `melody-plugin-agents` 开发时唯一可信的接口真源。

---

## 一、清单与环境变量契约

- 源码真源：`crates/melody-plugin-api/src/manifest.rs`、`permission.rs`、`crates/melody-plugin-host/src/sidecar_backend.rs`

### 1.1 `plugin.toml` 关键字段
```toml
id = "melody.agents"
name = "多智能体工作台"
version = "0.1.0"
description = "纯 GPUI 原生多智能体 AI 编码工作台"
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
kv = true
notifications = true
process_exec = true
pty = true
background_daemon = true
local_server = true
os_automation = true
http_domains = ["api.github.com", "gitlab.com", "*"]
```

### 1.2 宿主注入的环境变量（spawn 时一次性注入）
| 变量名 | 说明 |
| :--- | :--- |
| `MELODY_PLUGIN_ID` | 插件 id（`melody.agents`） |
| `MELODY_CONFIG_DIR` | 宿主配置根目录绝对路径（插件私有 SQLite 与状态存放在此目录下独立子目录） |
| `MELODY_AUTHORIZED_DIRS` | 用户授权目录的 **JSON 字符串数组**（如 `["/Users/foo/proj"]`，无授权时为 `[]`） |
| `MELODY_PLUGIN_DIR` | 插件包目录绝对路径（用于定位随包分发的 `melody-agents-mcp` 等伴生二进制） |
| `MELODY_PROTOCOL_VERSION` | `"1"` |

---

## 二、Sidecar NDJSON 双向帧契约

- 源码真源：`crates/melody-plugin-host/src/sidecar_backend.rs`
- **硬规则**：`stdout` 仅输出单行合法 JSON（`\n` 分隔，单帧 ≤ 1 MiB）；所有诊断日志一律写 `stderr`；单块 `terminal_output` ≤ 64 KiB；推流队列上限 64 帧。

### 2.1 宿主 → 插件（stdin）

| `type` | 是否需应答 | 实际字段 |
| :--- | :---: | :--- |
| `start` | 是（回 `request_id`） | `request_id`, `protocol`, `plugin_id`, `plugin_dir`, `config_dir`, `authorized_dirs`, `settings` |
| `render` | 是（必带 `view`） | `request_id`, `settings` |
| `dispatch` | 是（`view` 可省略） | `request_id`, `event`（`UiEvent`）, `settings` |
| `settings_changed` | 是（`view` 可省略） | `request_id`, `settings` |
| `stop` | 是（超时 500ms） | `request_id` |
| `terminal_input` | 否（单向） | `pane_id`（**局部 id，不含插件前缀**）, `bytes`（`u8` 数组） |
| `terminal_resize` | 否（单向） | `pane_id`（**局部 id**）, `cols`, `rows` |
| `shutdown` | 否（随后关 stdin） | 无额外字段（插件读到 `shutdown` 或 EOF 后应 2s 内优雅退出并清理所有子进程/PTY） |

### 2.2 插件 → 宿主（stdout）

| `type` | 语义 | 实际字段 |
| :--- | :--- | :--- |
| `response` | 应答宿主请求 | `request_id`, `ok: bool`, `error?: String`, `view?: ViewNode` |
| `view_replaced` | 主动推送整棵视图树 | `view: ViewNode` |
| `view_patched` | 主动推送局部增量补丁 | `ops: Vec<ViewPatchOp>` |
| `terminal_output` | 主动推送终端原始字节 | `pane_id: String`（**局部 id**，宿主自动拼成 `melody.agents:<local>`）, `bytes: Vec<u8>` |
| `notification` | 主动发送系统通知 | `title`, `subtitle?`, `body`, `silent` |
| `log` | 结构化日志 | `level`（`error`/`warn`/`info`/`debug`/`trace`）, `message` |

---

## 三、`ViewPatchOp` 增量补丁契约

- 源码真源：`crates/melody-plugin-api/src/patch.rs`
- 标签：`#[serde(tag = "op", rename_all = "snake_case")]`
  - `replace_node { id, node }`
  - `append_text { id, delta }`（注意：`ViewNode::Text` 无 `id`，若流式更新纯文本块，推荐用带 `id` 的 `Box` 配合 `replace_node`，或 `Widget(markdown-preview)` 配合 `set_widget_props`，或在 `VirtualList` 中 `insert_child`）
  - `set_widget_props { id, props }`（整块替换 `Widget.props`）
  - `insert_child { parent_id, index, node }`（支持 `VStack`、`HStack`、`Grid`、`VirtualList`）
  - `remove_node { id }`（不可删根节点）

---

## 四、UI V3 节点与三大原生 Widget 槽真实契约

### 4.1 UI V3 工作台布局与交互节点（`view.rs` / `event.rs`）
- **`ViewNode::Page { sidebar, content }`** — `sidebar` 挂载宿主中间毛玻璃侧栏，`content` 挂载主工作区；
- **`ViewNode::Split { id?, direction: "horizontal" | "vertical", resizable: bool, first, second, ratio }`** → `UiEvent::SplitResized { id, ratio }`；
- **`ViewNode::Tabs { id, tabs: [{ id, label, badge?, closable, dirty }], selected? }`** → `UiEvent::TabSelected { id, tab_id }`、`UiEvent::TabClosed { id, tab_id }`；
- **`ViewNode::VirtualList { id, stick_to_bottom: bool, children }`**（≤ 2000 子节点）；
- **`ViewNode::MentionInput { id, value, placeholder?, attachments: Vec<String> (≤16), suggestions: Vec<SelectOption> (≤64), submit_on_enter: bool, busy: bool }`** → `MentionQuery { id, trigger, query }`、`MentionSelected { id, value }`、`ComposerSubmitted { id, value }`、`ComposerCancelled { id }`；
- **`ViewNode::Canvas { id, width, height, commands: Vec<DrawCmd> }`** → `UiEvent::CanvasClick { id, hit_id? }`（用于 Token 趋势图与活动热力图）。

### 4.2 原生 Widget 槽（`crates/melody-app/src/plugins/widgets/`）

| `kind` | 真实 Props（严格以源码为准） | 回传事件 / 旁路流 |
| :--- | :--- | :--- |
| `markdown-preview` | `{"markdown": String, "wrap"?: bool}` | — |
| `code-block` | `{"code": String, "language"?: String}` | `WidgetEvent { event: "copy", payload: {"bytes"} }` |
| `code-view` | `{"code": String(≤16KiB), "language"?: String, "path"?: String, "start_line"?: u32, "selected"?: [u32, u32]}` | `WidgetEvent { event: "add_to_chat", payload: {"path", "from", "to", "language", "text"} }` |
| `diff-view` | `{"diff": String(≤512KiB), "path"?: String, "mode"?: "unified" \| "side_by_side"}` | `WidgetEvent { event: "resolve_hunk", payload: {"hunk_index": usize, "choice": "ours" \| "theirs" \| "both"} }` |
| `terminal` | `{"pane_id": "melody.agents:<local>", "title"?: String, "cols"?: u16, "rows"?: u16}` | 输出走 `terminal_output` 帧；输入/缩放走 `terminal_input` / `terminal_resize` 帧 |

> **关键防踩坑提示**：`terminal` 槽的 `props.pane_id` **必须**包含插件前缀（`"melody.agents:<local>"`），而 Sidecar 发出的 `terminal_output` 与收到的 `terminal_input` / `terminal_resize` 帧里的 `pane_id` 是**局部名 `<local>`**（由宿主 `sidecar_backend.rs` 自动加/剥前缀）。
