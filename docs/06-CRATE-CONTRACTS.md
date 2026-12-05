# 06. Crate 契约（工程边界）

本文是**工程契约**，不是需求文档：它规定 9 个 crate 各自拥有什么、谁能依赖谁、
`agents-protocol` 对外暴露哪些类型与函数，以及跨 crate 的命名约定。
读 `docs/04` 了解要做什么，读本文了解代码放在哪、叫什么、能引谁。

> 真源提醒：宿主契约（`ViewNode` / `UiEvent` / `ViewPatchOp` / `DrawCmd` /
> `ColorToken` / `PluginManifest` / `SettingsValues`）**只有一份**，即
> `melody-plugin-api`（git rev `220a034`）。任何 crate 都不得手抄这些类型。

---

## 一、目录所有权

`Cargo.toml` 用 `members = ["crates/*"]` 通配：新增 crate 不需要改根清单，
但**必须**遵守下表的所有权边界，不得在别人的 crate 里写实现。

| # | crate（包名） | 二进制 | 拥有的内容 | 允许依赖（除 protocol 外） |
| :- | :--- | :--- | :--- | :--- |
| 1 | `agents-protocol` | — | NDJSON 帧、终端 pane 规则、本地桥接帧、宿主类型重导出、单行读写器 | 仅 `melody-plugin-api` / serde / thiserror |
| 2 | `agents-db` | — | SQLite（WAL + FTS5）终态 Schema、迁移、仓储层 | protocol |
| 3 | `agents-acp` | — | ACP stdio JSON-RPC 客户端、20 内置 Agent 预设、自定义 ACP、20+ 会话历史解析器 | protocol、db |
| 4 | `agents-git` | — | Git 状态/暂存/提交、Worktree 生命周期、Diff 解析与冲突写回、GitHub/GitLab/Gitea/Forgejo 客户端 | protocol |
| 5 | `agents-runtime` | — | PTY 托管、To-do 队列、Cron 调度、Skills/MCP、Token 统计、Project Boot、Axum 本地服务、IM 渠道、WebDAV、Office/PDF、Browser/CUA | protocol、db、acp、git |
| 6 | `agents-ui` | — | 三栏工作台状态机、`ViewNode` 树构造、`ViewPatchOp` 增量推流、`Canvas` 图表 | **仅 protocol** |
| 7 | `agents-daemon` | `melody-agents` | sidecar 主进程：stdin/stdout NDJSON 调度、进程组回收、把上面所有 crate 接起来 | protocol、db、acp、git、runtime、ui |
| 8 | `agents-mcp` | `melody-agents-mcp` | stdio MCP Server，经本地桥接把任务委托给 daemon | protocol |
| 9 | `agents-cli` | `melody-agents-cli` | 命令行工具：stdin 管道 + JSON 事件流 | protocol |

约束：

- `agents-ui` **不得**依赖 `db` / `acp` / `git`。它只产出 `Effect`（用户意图）与
  `ViewNode`（渲染结果），由 `agents-daemon` 把 `Effect` 翻译成对 runtime/db 的调用。
  这是「UI 可单测、可回放」的前提。
- 任何 crate 都不得依赖 `agents-daemon`（二进制 crate 是叶子）。
- `agents-mcp` / `agents-cli` 不链接 `agents-runtime`：它们是**跨进程**客户端，
  只依赖协议与桥接，避免把 daemon 的体积与生命周期拖进一个短命进程。
- 每个 crate 的 `Cargo.toml` **必须**写 `[lints] workspace = true`。不写就不会继承
  根清单的 `unsafe_code = "forbid"` / `unwrap_used`、`expect_used = "deny"`，
  三条红线在这个 crate 里等于不存在（cargo 只会给一条 `missing_lints_inheritance`
  警告，很容易被刷过去）。
- 每个 crate 的 `Cargo.toml` 用 `version/edition/license/rust-version.workspace = true`
  继承根清单，不写死版本号。

## 二、依赖方向（无环）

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

要点：`runtime → db/acp/git`；`daemon → 全部`；`ui` 只依赖 `protocol`。

## 三、`agents-protocol` 公开 API

包名 `agents-protocol`，库名 `agents_protocol`。

### 3.1 常量与重导出

```rust
pub const PLUGIN_ID: &str = "melody.agents";
pub const PROTOCOL_VERSION: u32;              // = melody_plugin_api::PROTOCOL_VERSION（当前 1）
pub use melody_plugin_api as host_api;        // 逃生口：宿主新增类型时不必改本 crate
// 宿主类型（举例，实际见 lib.rs）：ViewNode / UiEvent / ViewPatchOp / DrawCmd /
// ColorToken / PluginManifest / SettingsValues / SettingValue / ViewSelectOption /
// TabSpec / SplitDirection / Spacing / StackAlign / StackJustify / TextStyle /
// ButtonStyle / ControlSize / TransitionKind / ManifestError / ViewError
```

### 3.2 `frame`：宿主 ↔ sidecar

```rust
pub const MAX_LINE_BYTES: usize = 1024 * 1024;   // 单行上限
pub const MAX_TERMINAL_CHUNK: usize = 64 * 1024; // 单块终端输出上限

pub enum HostFrame {
    Start { request_id: u64, protocol: u32, plugin_id: String, plugin_dir: String,
            config_dir: String, authorized_dirs: Vec<String>, settings: SettingsValues },
    Render { request_id: u64, settings: SettingsValues },
    Dispatch { request_id: u64, event: UiEvent, settings: SettingsValues },
    SettingsChanged { request_id: u64, settings: SettingsValues },
    Stop { request_id: u64 },
    TerminalInput { pane_id: String, bytes: Vec<u8> },   // pane_id = 局部 id
    TerminalResize { pane_id: String, cols: u16, rows: u16 },
    Shutdown,
    Unknown { kind: String, payload: serde_json::Value }, // 仅解码侧出现
}

impl HostFrame {
    pub const KNOWN_KINDS: [&str; 8];
    pub fn kind(&self) -> &str;
    pub fn request_id(&self) -> Option<u64>;
    pub fn is_known_kind(kind: &str) -> bool;
    pub fn from_json_value(value: serde_json::Value) -> Result<Self, ProtocolError>;
    pub fn decode(line: &str) -> Result<Self, ProtocolError>;
    pub fn encode(&self) -> Result<String, ProtocolError>;   // 单行，无结尾换行
    pub fn validate(&self) -> Result<(), ProtocolError>;
}

pub enum PluginFrame {
    Response { request_id: u64, ok: bool, error: Option<String>, view: Option<ViewNode> },
    ViewReplaced { view: ViewNode },
    ViewPatched { ops: Vec<ViewPatchOp> },
    TerminalOutput { pane_id: String, bytes: Vec<u8> },   // pane_id = 局部 id，≤ 64 KiB
    Notification { title: String, subtitle: Option<String>, body: String, silent: bool },
    Log { level: LogLevel, message: String },
    Unknown { kind: String, payload: serde_json::Value },
}

impl PluginFrame {
    pub const KNOWN_KINDS: [&str; 6];
    pub fn ok(request_id: u64) -> Self;
    pub fn ok_with_view(request_id: u64, view: ViewNode) -> Self;
    pub fn error(request_id: u64, message: impl Into<String>) -> Self;
    pub fn log(level: LogLevel, message: impl Into<String>) -> Self;
    pub fn terminal_output(pane_id: impl Into<String>, bytes: Vec<u8>)
        -> Result<Self, ProtocolError>;
    pub fn request_id(&self) -> Option<u64>;
    pub fn kind(&self) -> &str;
    pub fn is_known_kind(kind: &str) -> bool;
    pub fn from_json_value(value: serde_json::Value) -> Result<Self, ProtocolError>;
    pub fn decode(line: &str) -> Result<Self, ProtocolError>;
    pub fn encode(&self) -> Result<String, ProtocolError>;
    pub fn validate(&self) -> Result<(), ProtocolError>;
}

pub enum LogLevel { Error, Warn, Info, Debug, Trace }   // 线上值 "error"…"trace"
impl LogLevel { pub fn as_str(self) -> &'static str; }   // + Display

pub fn check_protocol(protocol: u32) -> Result<(), ProtocolError>;
pub fn check_range(field: &'static str, value: i64, min: i64, max: i64)
    -> Result<(), ProtocolError>;

pub struct FrameReader<R> { /* … */ }
impl<R: BufRead> FrameReader<R> {
    pub fn new(inner: R) -> Self;
    pub fn read_line(&mut self) -> Result<Option<String>, ProtocolError>;
    pub fn read_host_frame(&mut self) -> Result<Option<HostFrame>, ProtocolError>;
    pub fn read_plugin_frame(&mut self) -> Result<Option<PluginFrame>, ProtocolError>;
    pub fn read_bridge_frame(&mut self) -> Result<Option<BridgeFrame>, ProtocolError>;
}
impl<R> FrameReader<R> { pub fn into_inner(self) -> R; }

pub struct FrameWriter<W> { /* … */ }
impl<W: Write> FrameWriter<W> {
    pub fn new(inner: W) -> Self;
    pub fn write_host(&mut self, frame: &HostFrame) -> Result<(), ProtocolError>;
    pub fn write_plugin(&mut self, frame: &PluginFrame) -> Result<(), ProtocolError>;
    pub fn write_bridge(&mut self, frame: &BridgeFrame) -> Result<(), ProtocolError>;
    pub fn write_line<T: Serialize + ?Sized>(&mut self, value: &T)
        -> Result<(), ProtocolError>;
    pub fn flush(&mut self) -> Result<(), ProtocolError>;
}
impl<W> FrameWriter<W> { pub fn into_inner(self) -> W; }
```

`FrameReader` 保证：任何一行都不会让内存超过 `MAX_LINE_BYTES`；超限时把该行
剩余字节丢到行尾再报错，因此一行脏数据不会让后面所有帧错位。`FrameWriter` 保证：
一次 `write_all` 写完整行 + 立刻 `flush`；超过上限或编码出裸换行直接报错，不留半帧。

### 3.3 `pane`：终端 pane id

```rust
pub const PANE_PREFIX: &str = "melody.agents:";
pub const MAX_LOCAL_PANE_ID_BYTES: usize = 64;

pub fn is_local_pane_id(local: &str) -> bool;                  // [a-z0-9_-]，1..=64
pub fn validate_local_pane_id(local: &str) -> Result<(), ProtocolError>;
pub fn qualify_pane_id(local: &str) -> Result<String, ProtocolError>;   // → "melody.agents:<local>"
pub fn local_pane_id(full: &str) -> Result<&str, ProtocolError>;        // 拒绝外来前缀
pub fn is_this_plugin_pane(full: &str) -> bool;
```

### 3.4 `bridge`：伴生二进制 ↔ daemon

```rust
pub const BRIDGE_ENDPOINT_FILE: &str = "bridge.json";
pub const BRIDGE_PROTOCOL_VERSION: u32 = 1;
pub const BRIDGE_BIND_ADDR: &str = "127.0.0.1";

pub enum BridgeFrame {
    SubmitTask { request_id: u64, task_id: Option<String>, prompt: String,
                 agent: Option<String>, workspace: Option<String>, model: Option<String> },
    QueryStatus { request_id: u64, task_id: Option<String> },
    CancelTask { request_id: u64, task_id: String },
    Progress { task_id: String, request_id: Option<u64>, percent: Option<u8>,
               message: Option<String> },
    Completed { task_id: String, request_id: Option<u64>, summary: Option<String>,
                session_id: Option<String> },
    Failed { task_id: String, request_id: Option<u64>, error: String },
    Unknown { kind: String, payload: serde_json::Value },
}

impl BridgeFrame {
    pub const KNOWN_KINDS: [&str; 6];
    pub fn submit(request_id: u64, prompt: impl Into<String>) -> Self;
    pub fn query(request_id: u64) -> Self;
    pub fn cancel(request_id: u64, task_id: impl Into<String>) -> Self;
    pub fn progress(task_id: impl Into<String>, percent: u8, message: impl Into<String>) -> Self;
    pub fn completed(task_id: impl Into<String>, summary: impl Into<String>) -> Self;
    pub fn failed(task_id: impl Into<String>, error: impl Into<String>) -> Self;
    pub fn kind(&self) -> &str;
    pub fn request_id(&self) -> Option<u64>;
    pub fn task_id(&self) -> Option<&str>;
    pub fn is_known_kind(kind: &str) -> bool;
    pub fn decode(line: &str) -> Result<Self, ProtocolError>;
    pub fn encode(&self) -> Result<String, ProtocolError>;
    pub fn validate(&self) -> Result<(), ProtocolError>;
}

pub struct BridgeEndpoint { pub port: u16, pub protocol: u32, pub pid: u32 }
impl BridgeEndpoint {
    pub fn new(port: u16, pid: u32) -> Self;
    pub fn address(&self) -> String;      // "127.0.0.1:<port>"
    pub fn is_compatible(&self) -> bool;
    pub fn to_json(&self) -> Result<String, ProtocolError>;
    pub fn from_json(text: &str) -> Result<Self, ProtocolError>;
}
```

### 3.5 `error`

```rust
pub enum ProtocolError { Io, Json, MissingKind, LineTooLong, EmbeddedNewline,
    TerminalChunkTooLarge, EmptyPaneId, PaneIdTooLong, InvalidPaneId, ForeignPaneId,
    Utf8, IncompatibleProtocol, EmptyField, OutOfRange }
pub type ProtocolResult<T> = Result<T, ProtocolError>;
```

## 四、命名与路径约定

| 对象 | 约定 | 示例 | 谁校验 |
| :--- | :--- | :--- | :--- |
| ViewNode id | `区-功能-序号`，全小写连字符，全局唯一 | `chat-send-1`、`sidebar-nav-3`、`studio-tab-2` | 宿主 `ViewNode::validate` |
| 终端局部 pane id | `term-<n>` | `term-1` | `agents_protocol::pane` |
| 终端完整 pane id | `melody.agents:<local>` | `melody.agents:term-1` | 宿主 `qualify_pane_id` |
| 插件数据库 | `${MELODY_CONFIG_DIR}/agents.db`（WAL + FTS5） | — | `agents-db` |
| 桥接端口文件 | `${MELODY_CONFIG_DIR}/bridge.json`（0600，退出删除） | — | `agents-daemon` |
| 主二进制（包内） | `bin/melody-agents-<platform>` | `bin/melody-agents-macos-aarch64` | `scripts/package.sh` |
| 伴生二进制（包内） | `bin/melody-agents-<tool>-<platform>` | `bin/melody-agents-mcp-windows-x86_64.exe` | `scripts/package.sh` |
| Cargo 二进制名 | `melody-agents` / `melody-agents-mcp` / `melody-agents-cli` | — | `scripts/package.sh` |
| 设置键 | 小写 + `.`/`-`/`_`，与 `plugin.toml` 一致 | `max_parallel` | 宿主 `SettingField` |

语言与输出：

- 注释、UI 文案、错误信息、日志内容一律**中文**；
- `stdout` 只走协议帧；诊断日志一律 `stderr`（`eprintln!` / `tracing` 的 stderr 层）；
- 零 `unsafe`、零 `unwrap` / `expect`（含测试，测试函数返回 `Result`）；
- 零颜色字面量：颜色只能用 `ColorToken`。

## 五、与 `docs/03` 的差异裁决

`docs/03` 是从宿主源码抄录的规范，但有三处与真实类型/字段对不上，本文按源码裁决：

1. **清单没有 `protocol` 字段**。`PluginManifest` 只有 `id/name/version/description/
   entry/runtime_tier/sidecar_entries/navigation/permissions/exports/settings`；
   协议版本由宿主在 `start` 帧下发。`plugin.toml` 不写 `protocol`（多写会被
   serde 静默忽略，等于一个永远不会生效的假开关）。
2. **设置项类型标签是 `bool`，不是 `boolean`**。`SettingField` 的合法标签只有
   `bool` / `text` / `secret` / `select` / `path` / `number`；写 `boolean` 会让整份
   清单解析失败（已有 `tests/manifest.rs` 钉住）。
3. **终端帧的 `pane_id` 是局部 id**。`terminal_input` / `terminal_resize` /
   `terminal_output` 里写完整 id（哪怕带的是本插件前缀）都会被协议层判为
   `InvalidPaneId`；只有 `ViewNode::Widget("terminal")` 的 `props.pane_id` 才用
   完整 id。这样「错帧」在解码阶段就暴露，而不是被宿主宽容地切成两半。
4. **`entry` 与平台键**：`entry` 指向 macOS 入口（平台键未命中时的回退路径），
   宿主优先用 `sidecar_entries["<os>-<arch>"]`。两个平台的包各只放本平台二进制。

另：`docs/03` 表格里写 `[permissions] http_domains = [..., "*"]`，本仓库**禁止**
全通配（`tests/manifest.rs` 会拒绝），域名必须逐条显式列出。
