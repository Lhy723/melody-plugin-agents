//! 宿主 ↔ sidecar 的 NDJSON 帧契约。
//!
//! 真源：`melody-plugin-host/src/sidecar_backend.rs`（`OutgoingFrame` /
//! `IncomingFrame`）与 `docs/03-MELODY-PLUGIN-SYSTEM-UPGRADE-SPEC.md`。
//!
//! 三条硬规则：
//! 1. `stdout` 上**只有**协议帧，一行一个紧凑 JSON，单行 ≤ [`MAX_LINE_BYTES`]；
//!    日志一律写 `stderr`。本 crate 不打印任何东西；
//! 2. 带 `request_id` 的宿主请求必须原样回传同一个 `request_id`；
//! 3. 终端帧用**局部** pane id，`ViewNode::Widget("terminal")` 的 props 用**完整**
//!    id（见 [`crate::pane`]）。
//!
//! # 向前兼容
//!
//! 两侧都按「未知 `type` 忽略」处理：解码未知帧**不报错**，而是落到
//! [`HostFrame::Unknown`] / [`PluginFrame::Unknown`] 里，调用方可以打一行日志后
//! 继续跑。这与宿主的 `KNOWN_FRAME_KINDS` 策略一致。

use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use melody_plugin_api::{
    SettingsValues, UiEvent, ViewNode, ViewPatchOp, WindowClose, WindowSpec, WindowUpdate,
};

use crate::{
    error::ProtocolError,
    pane::{validate_local_pane_id, MAX_LOCAL_PANE_ID_BYTES},
};

/// 单行帧的字节上限（与宿主 `MAX_SIDECAR_FRAME_BYTES` 一致）。
///
/// v2 从 1 MiB 提到 4 MiB：可编辑代码视图（256 KiB 字符）与整树补丁都需要
/// 更大的单帧预算。
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// 本插件声明的旁路协议版本（宿主按 `ready` 帧协商）。
pub const SIDECAR_PROTOCOL_VERSION: u32 = 2;
/// 仍接受的最低旁路协议版本（v1 宿主没有 `ready` / 热授权 / 宿主动作）。
pub const SIDECAR_PROTOCOL_MIN: u32 = 1;

/// 单块终端输出的字节上限（与宿主 `MAX_TERMINAL_CHUNK_BYTES` 一致）。
pub const MAX_TERMINAL_CHUNK: usize = 64 * 1024;

/// 宿主 → 插件的帧（sidecar 从 `stdin` 读到）。
///
/// 带 `request_id` 的变体必须回一条 [`PluginFrame::Response`]；其余是单向控制帧。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostFrame {
    /// 拉起进程后的第一条请求：注入身份、目录、授权根与设置快照。
    Start {
        /// 应答时原样回传。
        request_id: u64,
        /// 宿主插件协议版本（当前 [`crate::PROTOCOL_VERSION`]）。
        protocol: u32,
        /// 宿主愿意接受的最低旁路协议版本（v2 起下发；缺省按 1）。
        #[serde(default)]
        min_protocol: Option<u32>,
        /// 插件 id（应为 [`crate::PLUGIN_ID`]）。
        plugin_id: String,
        /// 插件包目录绝对路径（用于定位随包分发的伴生二进制）。
        plugin_dir: String,
        /// 宿主配置根目录绝对路径（插件私有 SQLite 与状态放这里）。
        config_dir: String,
        /// 用户授权目录的绝对路径列表。
        #[serde(default)]
        authorized_dirs: Vec<String>,
        /// 设置快照（键 → 标量）。
        #[serde(default)]
        settings: SettingsValues,
    },
    /// 请求整棵视图树。
    Render {
        /// 应答时原样回传；应答必须带 `view`。
        request_id: u64,
        /// 设置快照。
        #[serde(default)]
        settings: SettingsValues,
    },
    /// 回传一个 UI 事件。
    Dispatch {
        /// 应答时原样回传；`view` 可省略（省略即沿用上一棵树）。
        request_id: u64,
        /// 交互事件。
        event: UiEvent,
        /// 设置快照。
        #[serde(default)]
        settings: SettingsValues,
        /// 事件来源子窗口（`None` = 主窗口，v2 起宿主才下发）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<String>,
    },
    /// 设置被修改后推一帧，插件应重建视图。
    SettingsChanged {
        /// 应答时原样回传；`view` 可省略。
        request_id: u64,
        /// 新的设置快照。
        #[serde(default)]
        settings: SettingsValues,
    },
    /// 要求优雅退出（宿主等待 500ms）。
    Stop {
        /// 应答时原样回传。
        request_id: u64,
    },
    /// 终端键盘输入（单向，不应答）。
    TerminalInput {
        /// **局部** pane id（不含插件前缀）。
        pane_id: String,
        /// 原始按键字节（UTF-8 / 控制序列）。
        bytes: Vec<u8>,
    },
    /// 终端尺寸变化（单向，不应答）。
    TerminalResize {
        /// **局部** pane id（不含插件前缀）。
        pane_id: String,
        /// 列数。
        cols: u16,
        /// 行数。
        rows: u16,
    },
    /// 授权目录被动态修改（v2，单向）：插件必须热更新，不需要重启。
    AuthorizedDirsChanged {
        /// 新的完整授权目录列表（整份替换，不是增量）。
        #[serde(default)]
        authorized_dirs: Vec<String>,
    },
    /// 能力总线调用（v2）：插件声明了 `exports` 时宿主转发过来，必须应答。
    Invoke {
        /// 应答时原样回传。
        request_id: u64,
        /// 方法名（`plugin.method` 形式）。
        method: String,
        /// 调用方插件 id。
        #[serde(default)]
        caller: String,
        /// 调用深度（防环）。
        #[serde(default)]
        depth: usize,
        /// 参数（JSON）。
        #[serde(default)]
        params: Value,
    },
    /// 宿主动作的结果回填（`pick_path` / `authorize_dir`）。
    HostActionResult {
        /// 插件在请求里给出的 `request_id`，原样带回。
        request_id: u64,
        /// 是否成功。
        #[serde(default)]
        ok: bool,
        /// 选中的路径（成功时）。
        #[serde(default)]
        path: Option<String>,
        /// 失败原因（人话）。
        #[serde(default)]
        error: Option<String>,
    },
    /// 关 stdin 前的最后一帧：插件应在 2 秒内退出并回收所有子进程 / PTY。
    Shutdown,
    /// 未知帧（向前兼容）：保留原始 `type` 与整帧载荷，供调用方记日志后忽略。
    ///
    /// 该变体只出现在**解码**侧；序列化它会直接报错（协议 crate 不替调用方
    /// 伪造一个自己都不认识的帧）。
    #[serde(skip_serializing)]
    Unknown {
        /// 原始的 `type` 字符串。
        kind: String,
        /// 整帧原始 JSON。
        payload: Value,
    },
}

impl HostFrame {
    /// 解码侧认可的全部帧类型（顺序与宿主 `KNOWN_FRAME_KINDS` 对齐）。
    pub const KNOWN_KINDS: [&'static str; 11] = [
        "start",
        "render",
        "dispatch",
        "settings_changed",
        "stop",
        "terminal_input",
        "terminal_resize",
        "authorized_dirs_changed",
        "invoke",
        "host_action_result",
        "shutdown",
    ];

    /// 帧类型名（未知帧返回它原始的 `type`）。
    pub fn kind(&self) -> &str {
        match self {
            Self::Start { .. } => "start",
            Self::Render { .. } => "render",
            Self::Dispatch { .. } => "dispatch",
            Self::SettingsChanged { .. } => "settings_changed",
            Self::Stop { .. } => "stop",
            Self::TerminalInput { .. } => "terminal_input",
            Self::TerminalResize { .. } => "terminal_resize",
            Self::AuthorizedDirsChanged { .. } => "authorized_dirs_changed",
            Self::Invoke { .. } => "invoke",
            Self::HostActionResult { .. } => "host_action_result",
            Self::Shutdown => "shutdown",
            Self::Unknown { kind, .. } => kind,
        }
    }

    /// 该帧是否需要应答；需要时返回必须原样回传的 `request_id`。
    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::Start { request_id, .. }
            | Self::Render { request_id, .. }
            | Self::Dispatch { request_id, .. }
            | Self::SettingsChanged { request_id, .. }
            | Self::Stop { request_id }
            | Self::Invoke { request_id, .. }
            | Self::HostActionResult { request_id, .. } => Some(*request_id),
            Self::TerminalInput { .. }
            | Self::TerminalResize { .. }
            | Self::AuthorizedDirsChanged { .. }
            | Self::Shutdown
            | Self::Unknown { .. } => None,
        }
    }

    /// `type` 是否属于已知帧类型。
    pub fn is_known_kind(kind: &str) -> bool {
        Self::KNOWN_KINDS.contains(&kind)
    }

    /// 从 JSON 值解码；未知 `type` 落到 [`HostFrame::Unknown`]。
    pub fn from_json_value(value: Value) -> Result<Self, ProtocolError> {
        let kind = value
            .as_object()
            .and_then(|object| object.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(ProtocolError::MissingKind)?;
        if !Self::is_known_kind(&kind) {
            return Ok(Self::Unknown {
                kind,
                payload: value,
            });
        }
        let frame: Self = serde_json::from_value(value)?;
        frame.validate()?;
        Ok(frame)
    }

    /// 从单行 JSON 文本解码。
    pub fn decode(line: &str) -> Result<Self, ProtocolError> {
        let value: Value = serde_json::from_str(line)?;
        Self::from_json_value(value)
    }

    /// 编码为单行 JSON（不含结尾换行）。
    pub fn encode(&self) -> Result<String, ProtocolError> {
        encode_single_line(self)
    }

    /// 结构校验：终端帧只接受局部 pane id，`start` 必须协议版本相容。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Start {
                protocol,
                min_protocol,
                ..
            } => {
                check_protocol(*protocol)?;
                // 宿主声明的最低版本高于本插件实现时，继续跑只会用错帧。
                if min_protocol.is_some_and(|min| min > SIDECAR_PROTOCOL_VERSION) {
                    return Err(ProtocolError::IncompatibleProtocol {
                        got: min_protocol.unwrap_or_default(),
                        expected: SIDECAR_PROTOCOL_VERSION,
                    });
                }
                Ok(())
            }
            Self::TerminalInput { pane_id, bytes } => {
                validate_local_pane_id(pane_id)?;
                if bytes.len() > MAX_TERMINAL_CHUNK {
                    return Err(ProtocolError::TerminalChunkTooLarge {
                        size: bytes.len(),
                        limit: MAX_TERMINAL_CHUNK,
                    });
                }
                Ok(())
            }
            Self::TerminalResize {
                pane_id,
                cols,
                rows,
            } => {
                validate_local_pane_id(pane_id)?;
                check_range("cols", i64::from(*cols), 1, i64::from(u16::MAX))?;
                check_range("rows", i64::from(*rows), 1, i64::from(u16::MAX))
            }
            Self::HostActionResult { ok, error, .. } => {
                // 失败必须带原因，否则插件只能显示一句「宿主动作失败」。
                if !ok && error.as_deref().is_none_or(str::is_empty) {
                    return Err(ProtocolError::EmptyField { field: "error" });
                }
                Ok(())
            }
            Self::Render { .. }
            | Self::Dispatch { .. }
            | Self::SettingsChanged { .. }
            | Self::Stop { .. }
            | Self::AuthorizedDirsChanged { .. }
            | Self::Invoke { .. }
            | Self::Shutdown
            | Self::Unknown { .. } => Ok(()),
        }
    }
}

/// 插件 → 宿主的帧（sidecar 写到 `stdout`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginFrame {
    /// 对宿主请求的应答。
    Response {
        /// 原样回传宿主请求里的 `request_id`。
        request_id: u64,
        /// 是否成功。
        #[serde(default)]
        ok: bool,
        /// 失败原因（人话，中文）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// 成功时的新视图树（`render` 必填，其余请求可省略）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<ViewNode>,
        /// `invoke` 的结果（能力总线调用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    /// 握手：插件声明自己的旁路协议版本（宿主据此决定是否发 v2 帧）。
    Ready {
        /// 插件实现的协议版本。
        protocol: u32,
        /// 插件版本（清单 `version`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_version: Option<String>,
    },
    /// 主动推送整棵视图树（不需要宿主请求触发）。
    ViewReplaced {
        /// 新的视图树。
        view: ViewNode,
    },
    /// 主动推送增量补丁。
    ViewPatched {
        /// 按顺序应用的补丁操作。
        ops: Vec<ViewPatchOp>,
    },
    /// 终端原始输出（单向）。
    TerminalOutput {
        /// **局部** pane id（宿主自动拼成 `melody.agents:<local>`）。
        pane_id: String,
        /// 原始字节，单块 ≤ [`MAX_TERMINAL_CHUNK`]。
        bytes: Vec<u8>,
    },
    /// 系统通知（单向）。
    Notification {
        /// 标题。
        title: String,
        /// 副标题。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        /// 正文。
        body: String,
        /// 是否静默（不播放提示音）。
        #[serde(default)]
        silent: bool,
        /// 点击动作 id（宿主点击通知后回传 `UiEvent::NotificationClicked`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_id: Option<String>,
    },
    /// 写入系统剪贴板（宿主动作）。
    ClipboardWrite {
        /// 文本内容。
        text: String,
    },
    /// 打开原生文件 / 目录选择器；结果经 `host_action_result` 回填。
    PickPath {
        /// 插件侧请求 id（宿主回填时原样带回）。
        request_id: u64,
        /// `directory` 或 `file`。
        #[serde(default)]
        mode: String,
        /// 面板标题。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// 把用户刚选定的目录加入授权目录（宿主动作）。
    AuthorizeDir {
        /// 插件侧请求 id。
        request_id: u64,
        /// 目录绝对路径。
        path: String,
    },
    /// 打开一个子窗口（v2）：宿主按 `window_id` 建一个**独立原生窗口**。
    ///
    /// `window_id` 已存在时宿主聚焦并整树更新它，不会开第二个；最多同时
    /// [`melody_plugin_api::MAX_PLUGIN_WINDOWS`] 个。结果经 `host_action_result`
    /// 回填（成功时 `path` 为空，失败时 `error` 是原因）。
    OpenWindow {
        /// 插件侧请求 id；宿主回填时原样带回。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 窗口规格（id / 标题 / 尺寸 / 是否置顶 / 内容树）。
        #[serde(flatten)]
        spec: WindowSpec,
    },
    /// 更新已存在的子窗口（v2）：整树替换或增量补丁，二选一。
    UpdateWindow {
        /// 插件侧请求 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 更新内容。
        #[serde(flatten)]
        update: WindowUpdate,
    },
    /// 关闭自己的一个子窗口（v2）：用户点关闭时宿主也会回 `window_closed`。
    CloseWindow {
        /// 插件侧请求 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 目标窗口。
        #[serde(flatten)]
        close: WindowClose,
    },
    /// 插件自认故障（宿主计入熔断阈值）。
    Fault {
        /// 原因（中文）。
        message: String,
    },
    /// 结构化日志（单向）。真正的诊断信息请写 `stderr`，这里只放要让宿主留痕的。
    Log {
        /// 级别。
        level: LogLevel,
        /// 内容（中文）。
        message: String,
    },
    /// 未知帧（向前兼容），语义同 [`HostFrame::Unknown`]。
    #[serde(skip_serializing)]
    Unknown {
        /// 原始的 `type` 字符串。
        kind: String,
        /// 整帧原始 JSON。
        payload: Value,
    },
}

impl PluginFrame {
    /// 解码侧认可的全部帧类型（顺序与宿主 `KNOWN_FRAME_KINDS` 对齐）。
    pub const KNOWN_KINDS: [&'static str; 14] = [
        "ready",
        "response",
        "view_replaced",
        "view_patched",
        "terminal_output",
        "notification",
        "clipboard_write",
        "pick_path",
        "authorize_dir",
        "open_window",
        "update_window",
        "close_window",
        "fault",
        "log",
    ];

    /// 成功的应答（不带视图）。
    pub fn ok(request_id: u64) -> Self {
        Self::Response {
            request_id,
            ok: true,
            error: None,
            view: None,
            result: None,
        }
    }

    /// 成功的应答（带新视图树）。
    pub fn ok_with_view(request_id: u64, view: ViewNode) -> Self {
        Self::Response {
            request_id,
            ok: true,
            error: None,
            view: Some(view),
            result: None,
        }
    }

    /// 能力总线调用的成功应答。
    pub fn ok_with_result(request_id: u64, result: Value) -> Self {
        Self::Response {
            request_id,
            ok: true,
            error: None,
            view: None,
            result: Some(result),
        }
    }

    /// 失败的应答。
    pub fn error(request_id: u64, message: impl Into<String>) -> Self {
        Self::Response {
            request_id,
            ok: false,
            error: Some(message.into()),
            view: None,
            result: None,
        }
    }

    /// v2 `ready` 握手帧。
    pub fn ready(plugin_version: impl Into<String>) -> Self {
        Self::Ready {
            protocol: SIDECAR_PROTOCOL_VERSION,
            plugin_version: Some(plugin_version.into()),
        }
    }

    /// 一条日志帧。
    pub fn log(level: LogLevel, message: impl Into<String>) -> Self {
        Self::Log {
            level,
            message: message.into(),
        }
    }

    /// 一块终端输出；超过 [`MAX_TERMINAL_CHUNK`] 直接报错（调用方负责切片）。
    pub fn terminal_output(
        local_pane_id: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Result<Self, ProtocolError> {
        let frame = Self::TerminalOutput {
            pane_id: local_pane_id.into(),
            bytes,
        };
        frame.validate()?;
        Ok(frame)
    }

    /// 应答里回声的 `request_id`（非 `response` 帧为 `None`）。
    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::Response { request_id, .. } => Some(*request_id),
            Self::OpenWindow { request_id, .. }
            | Self::UpdateWindow { request_id, .. }
            | Self::CloseWindow { request_id, .. } => *request_id,
            Self::Ready { .. }
            | Self::ViewReplaced { .. }
            | Self::ViewPatched { .. }
            | Self::TerminalOutput { .. }
            | Self::Notification { .. }
            | Self::ClipboardWrite { .. }
            | Self::PickPath { .. }
            | Self::AuthorizeDir { .. }
            | Self::Fault { .. }
            | Self::Log { .. }
            | Self::Unknown { .. } => None,
        }
    }

    /// 帧类型名（未知帧返回它原始的 `type`）。
    pub fn kind(&self) -> &str {
        match self {
            Self::Ready { .. } => "ready",
            Self::Response { .. } => "response",
            Self::ViewReplaced { .. } => "view_replaced",
            Self::ViewPatched { .. } => "view_patched",
            Self::TerminalOutput { .. } => "terminal_output",
            Self::Notification { .. } => "notification",
            Self::ClipboardWrite { .. } => "clipboard_write",
            Self::PickPath { .. } => "pick_path",
            Self::AuthorizeDir { .. } => "authorize_dir",
            Self::OpenWindow { .. } => "open_window",
            Self::UpdateWindow { .. } => "update_window",
            Self::CloseWindow { .. } => "close_window",
            Self::Fault { .. } => "fault",
            Self::Log { .. } => "log",
            Self::Unknown { kind, .. } => kind,
        }
    }

    /// `type` 是否属于已知帧类型。
    pub fn is_known_kind(kind: &str) -> bool {
        Self::KNOWN_KINDS.contains(&kind)
    }

    /// 从 JSON 值解码；未知 `type` 落到 [`PluginFrame::Unknown`]。
    pub fn from_json_value(value: Value) -> Result<Self, ProtocolError> {
        let kind = value
            .as_object()
            .and_then(|object| object.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(ProtocolError::MissingKind)?;
        if !Self::is_known_kind(&kind) {
            return Ok(Self::Unknown {
                kind,
                payload: value,
            });
        }
        let frame: Self = serde_json::from_value(value)?;
        frame.validate()?;
        Ok(frame)
    }

    /// 从单行 JSON 文本解码。
    pub fn decode(line: &str) -> Result<Self, ProtocolError> {
        let value: Value = serde_json::from_str(line)?;
        Self::from_json_value(value)
    }

    /// 编码为单行 JSON（不含结尾换行）。
    pub fn encode(&self) -> Result<String, ProtocolError> {
        encode_single_line(self)
    }

    /// 结构校验：终端帧只接受局部 pane id，单块输出不超过 64 KiB。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::TerminalOutput { pane_id, bytes } => {
                validate_local_pane_id(pane_id)?;
                if bytes.len() > MAX_TERMINAL_CHUNK {
                    return Err(ProtocolError::TerminalChunkTooLarge {
                        size: bytes.len(),
                        limit: MAX_TERMINAL_CHUNK,
                    });
                }
                Ok(())
            }
            Self::Response {
                request_id: _,
                ok,
                error,
                view: _,
                result: _,
            } => {
                // 失败应答必须带原因：否则宿主只能显示一句「插件出错了」。
                if !ok && error.as_deref().is_none_or(str::is_empty) {
                    return Err(ProtocolError::EmptyField { field: "error" });
                }
                Ok(())
            }
            Self::Ready { protocol, .. } => check_protocol(*protocol),
            Self::PickPath { mode, .. } => {
                if mode != "directory" && mode != "file" {
                    return Err(ProtocolError::InvalidField {
                        field: "mode",
                        detail: format!("只能是 directory / file，实际 `{mode}`"),
                    });
                }
                Ok(())
            }
            Self::OpenWindow { spec, .. } => {
                // 宿主才是开窗的唯一裁判（数量上限 / 窗口句柄都在那边），这里
                // 只做同一套结构校验，避免把明显非法的树写上线。
                spec.clone().normalized().map(|_| ()).map_err(Into::into)
            }
            Self::UpdateWindow { update, .. } => update.validate().map_err(Into::into),
            Self::CloseWindow { close, .. } => close.validate().map_err(Into::into),
            Self::ViewReplaced { .. }
            | Self::ViewPatched { .. }
            | Self::Notification { .. }
            | Self::ClipboardWrite { .. }
            | Self::AuthorizeDir { .. }
            | Self::Fault { .. }
            | Self::Log { .. }
            | Self::Unknown { .. } => Ok(()),
        }
    }
}

/// 日志级别（字符串与宿主 `IncomingFrame::Log.level` 完全一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// 错误。
    Error,
    /// 警告。
    Warn,
    /// 信息。
    Info,
    /// 调试。
    Debug,
    /// 详细跟踪。
    Trace,
}

impl LogLevel {
    /// 线上表示（小写字符串）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 校验宿主 `start` 帧声明的协议版本。
/// 校验旁路协议版本。
///
/// `start` 帧带的是宿主的 sidecar 协议版本（v2），而 `ready` 帧带的是插件自己
/// 声明的版本；两者都落在 [`SIDECAR_PROTOCOL_MIN`]..=[`SIDECAR_PROTOCOL_VERSION`]
/// 内即可。旧宿主发 v1 时插件按 v1 能力降级运行。
pub fn check_protocol(protocol: u32) -> Result<(), ProtocolError> {
    if !(SIDECAR_PROTOCOL_MIN..=SIDECAR_PROTOCOL_VERSION).contains(&protocol) {
        return Err(ProtocolError::IncompatibleProtocol {
            got: protocol,
            expected: SIDECAR_PROTOCOL_VERSION,
        });
    }
    Ok(())
}

/// 校验整数区间（闭区间）。
pub fn check_range(
    field: &'static str,
    value: i64,
    min: i64,
    max: i64,
) -> Result<(), ProtocolError> {
    if value < min || value > max {
        return Err(ProtocolError::OutOfRange {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

/// 把任意可序列化值编码成「无裸换行、不超过单行上限」的 JSON 字符串。
fn encode_single_line<T>(value: &T) -> Result<String, ProtocolError>
where
    T: Serialize + ?Sized,
{
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_LINE_BYTES {
        return Err(ProtocolError::LineTooLong {
            limit: MAX_LINE_BYTES,
        });
    }
    if bytes.iter().any(|byte| *byte == b'\n' || *byte == b'\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    String::from_utf8(bytes).map_err(|error| ProtocolError::Utf8(error.utf8_error()))
}

/// 按行读取 NDJSON 帧。
///
/// 关键点：**任何情况下都不会为一行分配超过 [`MAX_LINE_BYTES`] 的内存**。
/// 超限时把这一行剩余字节丢掉（一直读到换行或 EOF）再报错，这样后续帧仍能
/// 被正确解析，不会因为一行脏数据把整条流读废。
pub struct FrameReader<R> {
    inner: R,
    buffer: Vec<u8>,
}

impl<R> FrameReader<R> {
    /// 用给定的字节流构造读取器。
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
        }
    }

    /// 底层读取端。
    ///
    /// 读超时必须在真正用来读的那一端设置：Windows 的 `TcpStream::try_clone` 生成的
    /// 副本不共享 `SO_RCVTIMEO`，在别的副本上设置对这里不生效。
    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// 取出内部读取器。
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: BufRead> FrameReader<R> {
    /// 读一行（不含结尾 `\n`，容忍 `\r\n`）。EOF 返回 `Ok(None)`。
    pub fn read_line(&mut self) -> Result<Option<String>, ProtocolError> {
        self.buffer.clear();
        let mut overflow = false;
        loop {
            let mut eof = false;
            let mut newline = false;
            let mut take = 0usize;
            {
                let chunk = self.inner.fill_buf()?;
                if chunk.is_empty() {
                    eof = true;
                } else {
                    match chunk.iter().position(|byte| *byte == b'\n') {
                        Some(index) => {
                            take = index;
                            newline = true;
                        }
                        None => take = chunk.len(),
                    }
                    if !overflow {
                        if self.buffer.len() + take > MAX_LINE_BYTES {
                            overflow = true;
                        } else {
                            self.buffer.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            if eof {
                break;
            }
            self.inner.consume(take + if newline { 1 } else { 0 });
            if newline {
                if overflow {
                    return Err(ProtocolError::LineTooLong {
                        limit: MAX_LINE_BYTES,
                    });
                }
                return self.take_line().map(Some);
            }
        }
        if overflow {
            return Err(ProtocolError::LineTooLong {
                limit: MAX_LINE_BYTES,
            });
        }
        if self.buffer.is_empty() {
            return Ok(None);
        }
        self.take_line().map(Some)
    }

    /// 读一帧宿主帧；空行跳过，EOF 返回 `Ok(None)`。
    pub fn read_host_frame(&mut self) -> Result<Option<HostFrame>, ProtocolError> {
        loop {
            let Some(line) = self.read_line()? else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            return HostFrame::decode(&line).map(Some);
        }
    }

    /// 读一帧插件帧（测试与 mock 宿主用）。
    pub fn read_plugin_frame(&mut self) -> Result<Option<PluginFrame>, ProtocolError> {
        loop {
            let Some(line) = self.read_line()? else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            return PluginFrame::decode(&line).map(Some);
        }
    }

    /// 把当前缓冲取出成一行文本（校验 UTF-8、去掉 `\r`）。
    fn take_line(&mut self) -> Result<String, ProtocolError> {
        let text = std::str::from_utf8(&self.buffer)?;
        let trimmed = text.trim_end_matches('\r');
        Ok(trimmed.to_string())
    }
}

/// 按行写入 NDJSON 帧。
///
/// 关键点：一次 `write_all` 写完整行并立刻 `flush`。管道上的下游读线程按行
/// 阻塞读取，攒包只会让宿主 UI 卡顿。
pub struct FrameWriter<W> {
    inner: W,
}

impl<W> FrameWriter<W> {
    /// 用给定的字节流构造写入器。
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// 取出内部写入器。
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> FrameWriter<W> {
    /// 写一帧宿主帧（校验后写入）。
    pub fn write_host(&mut self, frame: &HostFrame) -> Result<(), ProtocolError> {
        frame.validate()?;
        self.write_line(frame)
    }

    /// 写一帧插件帧（校验后写入）。
    pub fn write_plugin(&mut self, frame: &PluginFrame) -> Result<(), ProtocolError> {
        frame.validate()?;
        self.write_line(frame)
    }

    /// 写任意可序列化值，保证「一行一帧」且不超过上限。
    pub fn write_line<T>(&mut self, value: &T) -> Result<(), ProtocolError>
    where
        T: Serialize + ?Sized,
    {
        let mut bytes = serde_json::to_vec(value)?;
        if bytes.len() > MAX_LINE_BYTES {
            return Err(ProtocolError::LineTooLong {
                limit: MAX_LINE_BYTES,
            });
        }
        if bytes.iter().any(|byte| *byte == b'\n' || *byte == b'\r') {
            return Err(ProtocolError::EmbeddedNewline);
        }
        bytes.push(b'\n');
        self.inner.write_all(&bytes)?;
        self.inner.flush()?;
        Ok(())
    }

    /// 显式刷新。
    pub fn flush(&mut self) -> Result<(), ProtocolError> {
        self.inner.flush()?;
        Ok(())
    }
}

/// 局部 pane id 的最大长度（重新导出，免得调用方再引一次 [`crate::pane`]）。
pub const MAX_PANE_ID_BYTES: usize = MAX_LOCAL_PANE_ID_BYTES;

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// 一个最小的合法视图树：宿主对 `Text` 只要求 `content`。
    fn sample_view() -> Result<ViewNode, ProtocolError> {
        let view: ViewNode = serde_json::from_str(r#"{"type":"text","content":"你好"}"#)?;
        Ok(view)
    }

    /// 构造每种宿主帧各一份，用于「类型清单」与「往返」两组测试。
    fn sample_host_frames() -> Result<Vec<HostFrame>, ProtocolError> {
        let settings = SettingsValues::new();
        Ok(vec![
            HostFrame::Start {
                request_id: 1,
                protocol: crate::PROTOCOL_VERSION,
                min_protocol: Some(SIDECAR_PROTOCOL_MIN),
                plugin_id: crate::PLUGIN_ID.to_string(),
                plugin_dir: "/tmp/plugin".to_string(),
                config_dir: "/tmp/config".to_string(),
                authorized_dirs: vec!["/tmp/work".to_string()],
                settings: settings.clone(),
            },
            HostFrame::Render {
                request_id: 2,
                settings: settings.clone(),
            },
            HostFrame::Dispatch {
                request_id: 3,
                event: UiEvent::ButtonClick {
                    id: "chat-send-1".to_string(),
                },
                settings: settings.clone(),
                window_id: Some("win-1".to_string()),
            },
            HostFrame::SettingsChanged {
                request_id: 4,
                settings,
            },
            HostFrame::Stop { request_id: 5 },
            HostFrame::TerminalInput {
                pane_id: "term-1".to_string(),
                bytes: b"ls\r".to_vec(),
            },
            HostFrame::TerminalResize {
                pane_id: "term-1".to_string(),
                cols: 120,
                rows: 32,
            },
            HostFrame::AuthorizedDirsChanged {
                authorized_dirs: vec!["/tmp/work".to_string(), "/tmp/docs".to_string()],
            },
            HostFrame::Invoke {
                request_id: 6,
                method: "melody.agents.search".to_string(),
                caller: "melody.other".to_string(),
                depth: 1,
                params: serde_json::json!({"query": "x"}),
            },
            HostFrame::HostActionResult {
                request_id: 900,
                ok: true,
                path: Some("/tmp/picked".to_string()),
                error: None,
            },
            HostFrame::Shutdown,
        ])
    }

    fn sample_plugin_frames() -> Result<Vec<PluginFrame>, ProtocolError> {
        Ok(vec![
            PluginFrame::ready("0.1.0"),
            PluginFrame::ok(11),
            PluginFrame::ok_with_view(12, sample_view()?),
            PluginFrame::error(13, "渲染失败：视图节点 id 重复"),
            PluginFrame::ViewReplaced {
                view: sample_view()?,
            },
            PluginFrame::ViewPatched {
                ops: vec![ViewPatchOp::RemoveNode {
                    id: "chat-msg-9".to_string(),
                }],
            },
            PluginFrame::terminal_output("term-1", b"hello".to_vec())?,
            PluginFrame::Notification {
                title: "任务完成".to_string(),
                subtitle: Some("melody.agents".to_string()),
                body: "3 个任务已完成".to_string(),
                silent: false,
                action_id: Some("session:s1".to_string()),
            },
            PluginFrame::ClipboardWrite {
                text: "/repo/src/main.rs".to_string(),
            },
            PluginFrame::PickPath {
                request_id: 900,
                mode: "directory".to_string(),
                title: Some("选择目录".to_string()),
            },
            PluginFrame::AuthorizeDir {
                request_id: 901,
                path: "/tmp/picked".to_string(),
            },
            PluginFrame::OpenWindow {
                request_id: Some(902),
                spec: WindowSpec {
                    window_id: "win-preview".to_string(),
                    title: "预览".to_string(),
                    width: Some(800.0),
                    height: None,
                    floating: true,
                    view: sample_view()?,
                },
            },
            PluginFrame::UpdateWindow {
                request_id: None,
                update: WindowUpdate {
                    window_id: "win-preview".to_string(),
                    view: Some(sample_view()?),
                    patches: None,
                },
            },
            PluginFrame::CloseWindow {
                request_id: Some(903),
                close: WindowClose {
                    window_id: "win-preview".to_string(),
                },
            },
            PluginFrame::Fault {
                message: "数据库损坏".to_string(),
            },
            PluginFrame::log(LogLevel::Info, "启动完成"),
        ])
    }

    #[test]
    fn known_kinds_cover_every_variant() -> Result<(), ProtocolError> {
        // 类型清单是最容易漂移的地方：新增变体却忘了登记，未知帧策略就会把它
        // 静默丢掉。这里用「每种变体都编码一次」反向钉住清单。
        let mut host_kinds: Vec<String> = sample_host_frames()?
            .iter()
            .map(|frame| frame.kind().to_string())
            .collect();
        host_kinds.sort();
        let mut declared_host = HostFrame::KNOWN_KINDS.to_vec();
        declared_host.sort_unstable();
        assert_eq!(host_kinds, declared_host);

        let mut plugin_kinds: Vec<String> = sample_plugin_frames()?
            .iter()
            .map(|frame| frame.kind().to_string())
            .collect();
        plugin_kinds.sort();
        // 四种应答共用 `response`，去重后才能与清单逐项对齐。
        plugin_kinds.dedup();
        let mut declared_plugin = PluginFrame::KNOWN_KINDS.to_vec();
        declared_plugin.sort_unstable();
        assert_eq!(plugin_kinds, declared_plugin);

        for kind in HostFrame::KNOWN_KINDS {
            assert!(HostFrame::is_known_kind(kind));
        }
        assert!(!HostFrame::is_known_kind("future_frame"));
        Ok(())
    }

    #[test]
    fn dispatch_without_window_id_decodes_as_main_window() -> Result<(), ProtocolError> {
        let frame = HostFrame::decode(
            r#"{"type":"dispatch","request_id":7,"event":{"type":"window_closed","window_id":"win-1"}}"#,
        )?;
        match frame {
            HostFrame::Dispatch {
                window_id, event, ..
            } => {
                assert_eq!(window_id, None, "缺省 window_id 必须视为主窗口");
                assert_eq!(
                    event,
                    UiEvent::WindowClosed {
                        window_id: "win-1".to_string()
                    }
                );
            }
            other => panic!("dispatch 解错了：{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn window_frames_use_flat_json_and_validate() -> Result<(), ProtocolError> {
        // 扁平化后的线上形状必须与宿主 `IncomingFrame` 完全一致：窗口字段在
        // 顶层，而不是嵌在 `spec` / `update` / `close` 里。
        let frame = PluginFrame::OpenWindow {
            request_id: Some(5),
            spec: WindowSpec {
                window_id: "win-1".to_string(),
                title: "会话".to_string(),
                width: Some(900.0),
                height: Some(600.0),
                floating: false,
                view: sample_view()?,
            },
        };
        let encoded = frame.encode()?;
        let value: Value = serde_json::from_str(&encoded)?;
        assert_eq!(value["type"], "open_window");
        assert_eq!(value["window_id"], "win-1");
        assert_eq!(value["title"], "会话");
        assert!(value.get("spec").is_none(), "窗口规格必须摊平在顶层");
        frame.validate()?;

        // 非法窗口 id / 空更新必须在插件侧就被拒，而不是等宿主回 ok=false。
        assert!(PluginFrame::CloseWindow {
            request_id: None,
            close: WindowClose {
                window_id: "has space".to_string(),
            },
        }
        .validate()
        .is_err());
        assert!(PluginFrame::UpdateWindow {
            request_id: None,
            update: WindowUpdate {
                window_id: "win-1".to_string(),
                view: None,
                patches: None,
            },
        }
        .validate()
        .is_err());
        Ok(())
    }

    #[test]
    fn host_frames_roundtrip() -> Result<(), ProtocolError> {
        for frame in sample_host_frames()? {
            let encoded = frame.encode()?;
            assert!(!encoded.contains('\n'), "编码结果必须单行");
            let decoded = HostFrame::decode(&encoded)?;
            assert_eq!(decoded, frame, "往返后必须与原帧完全一致");
            assert_eq!(decoded.request_id(), frame.request_id());
        }
        Ok(())
    }

    #[test]
    fn plugin_frames_roundtrip() -> Result<(), ProtocolError> {
        for frame in sample_plugin_frames()? {
            let encoded = frame.encode()?;
            assert!(!encoded.contains('\n'), "编码结果必须单行");
            let decoded = PluginFrame::decode(&encoded)?;
            assert_eq!(decoded, frame);
        }
        Ok(())
    }

    #[test]
    fn unknown_host_kind_is_kept_instead_of_failing() -> Result<(), ProtocolError> {
        let frame = HostFrame::decode(r#"{"type":"future_frame","request_id":7,"extra":true}"#)?;
        match frame {
            HostFrame::Unknown { kind, payload } => {
                assert_eq!(kind, "future_frame");
                assert_eq!(payload.get("extra").and_then(Value::as_bool), Some(true));
            }
            other => panic!("未知帧必须落到 Unknown，实际：{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn unknown_plugin_kind_is_kept_instead_of_failing() -> Result<(), ProtocolError> {
        let frame = PluginFrame::decode(r#"{"type":"future_push","payload":1}"#)?;
        match frame {
            PluginFrame::Unknown { kind, .. } => assert_eq!(kind, "future_push"),
            other => panic!("未知帧必须落到 Unknown，实际：{other:?}"),
        }
        // 未知帧只用于解码侧：序列化它必须报错，不允许伪造。
        assert!(HostFrame::Unknown {
            kind: "future_frame".to_string(),
            payload: Value::Null,
        }
        .encode()
        .is_err());
        Ok(())
    }

    #[test]
    fn missing_or_non_string_kind_is_rejected() -> Result<(), ProtocolError> {
        for line in [r#"{"request_id":1}"#, r#"{"type":42}"#, r#"[]"#] {
            assert!(
                matches!(HostFrame::decode(line), Err(ProtocolError::MissingKind)),
                "`{line}` 必须报 MissingKind"
            );
        }
        Ok(())
    }

    #[test]
    fn start_frame_requires_a_supported_protocol() -> Result<(), ProtocolError> {
        let mut value = serde_json::json!({
            "type": "start",
            "request_id": 1,
            "protocol": SIDECAR_PROTOCOL_VERSION + 1,
            "plugin_id": crate::PLUGIN_ID,
            "plugin_dir": "/tmp/plugin",
            "config_dir": "/tmp/config",
        });
        // v2 宿主发 2、旧宿主发 1；再高就是协议不兼容。
        assert!(matches!(
            HostFrame::from_json_value(value.clone()),
            Err(ProtocolError::IncompatibleProtocol { .. })
        ));
        value["protocol"] = serde_json::json!(1);
        assert!(matches!(
            HostFrame::from_json_value(value.clone())?,
            HostFrame::Start { .. }
        ));
        value["protocol"] = serde_json::json!(SIDECAR_PROTOCOL_VERSION);
        assert!(matches!(
            HostFrame::from_json_value(value)?,
            HostFrame::Start { .. }
        ));
        Ok(())
    }

    #[test]
    fn terminal_frames_require_local_pane_ids() -> Result<(), ProtocolError> {
        // 帧里写完整 id（带任何前缀）都是错的：这一类必须按「局部 id 非法」拒绝，
        // 而不是被宽容地切一刀后把输出送到别人的终端。
        let line = r#"{"type":"terminal_input","pane_id":"melody.notes:term-1","bytes":[97]}"#;
        assert!(matches!(
            HostFrame::decode(line),
            Err(ProtocolError::InvalidPaneId { .. })
        ));
        let own_prefix =
            r#"{"type":"terminal_input","pane_id":"melody.agents:term-1","bytes":[97]}"#;
        assert!(matches!(
            HostFrame::decode(own_prefix),
            Err(ProtocolError::InvalidPaneId { .. })
        ));
        let resize = r#"{"type":"terminal_resize","pane_id":"term-1","cols":0,"rows":32}"#;
        assert!(matches!(
            HostFrame::decode(resize),
            Err(ProtocolError::OutOfRange { field: "cols", .. })
        ));
        Ok(())
    }

    #[test]
    fn terminal_output_chunk_is_capped() -> Result<(), ProtocolError> {
        let oversized = vec![b'x'; MAX_TERMINAL_CHUNK + 1];
        assert!(matches!(
            PluginFrame::terminal_output("term-1", oversized),
            Err(ProtocolError::TerminalChunkTooLarge { .. })
        ));
        // 恰好等于上限是合法的。
        let exact = vec![b'x'; MAX_TERMINAL_CHUNK];
        let frame = PluginFrame::terminal_output("term-1", exact)?;
        assert!(frame.encode()?.len() > MAX_TERMINAL_CHUNK);
        Ok(())
    }

    #[test]
    fn oversized_frame_is_rejected_on_write() -> Result<(), ProtocolError> {
        // 超过 1 MiB 的日志帧：编码与写入两侧都必须拒绝，而不是把宿主读挂。
        let frame = PluginFrame::log(LogLevel::Info, "x".repeat(MAX_LINE_BYTES + 1));
        assert!(matches!(
            frame.encode(),
            Err(ProtocolError::LineTooLong { .. })
        ));
        let mut sink: Vec<u8> = Vec::new();
        let mut writer = FrameWriter::new(&mut sink);
        assert!(matches!(
            writer.write_plugin(&frame),
            Err(ProtocolError::LineTooLong { .. })
        ));
        assert!(sink.is_empty(), "失败的写入不能留下半帧");
        Ok(())
    }

    #[test]
    fn oversized_line_is_rejected_without_poisoning_the_stream() -> Result<(), ProtocolError> {
        let mut input: Vec<u8> = Vec::new();
        input.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 64));
        input.push(b'\n');
        input.extend_from_slice(b"{\"type\":\"shutdown\"}\n");

        let mut reader = FrameReader::new(Cursor::new(input));
        assert!(matches!(
            reader.read_line(),
            Err(ProtocolError::LineTooLong { limit }) if limit == MAX_LINE_BYTES
        ));
        // 超限行已被整行丢弃，下一帧仍能正常读出。
        let frame = reader.read_host_frame()?;
        assert_eq!(frame, Some(HostFrame::Shutdown));
        Ok(())
    }

    #[test]
    fn reader_skips_blank_lines_and_tolerates_crlf() -> Result<(), ProtocolError> {
        let payload = b"\n  \r\n{\"type\":\"stop\",\"request_id\":9}\r\n".to_vec();
        let mut reader = FrameReader::new(Cursor::new(payload));
        match reader.read_host_frame()? {
            Some(HostFrame::Stop { request_id }) => assert_eq!(request_id, 9),
            other => panic!("应读到 stop 帧，实际：{other:?}"),
        }
        assert_eq!(reader.read_host_frame()?, None);
        Ok(())
    }

    #[test]
    fn request_id_is_echoed_verbatim() -> Result<(), ProtocolError> {
        // 宿主用 request_id 匹配应答：错一位就等于整个请求超时。
        let encoded = r#"{"type":"render","request_id":18446744073709551615,"settings":{}}"#;
        let frame = HostFrame::decode(encoded)?;
        let request_id = frame.request_id().ok_or(ProtocolError::MissingKind)?;
        assert_eq!(request_id, u64::MAX);

        let response = PluginFrame::ok_with_view(request_id, sample_view()?);
        let line = response.encode()?;
        match PluginFrame::decode(&line)? {
            PluginFrame::Response {
                request_id: echoed,
                ok,
                view,
                error,
                result: _,
            } => {
                assert_eq!(echoed, u64::MAX);
                assert!(ok);
                assert!(error.is_none());
                assert!(view.is_some());
            }
            other => panic!("应解码成 response，实际：{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn failed_response_requires_an_error_message() -> Result<(), ProtocolError> {
        let bad = PluginFrame::Response {
            request_id: 1,
            ok: false,
            error: None,
            view: None,
            result: None,
        };
        assert!(matches!(
            bad.validate(),
            Err(ProtocolError::EmptyField { field: "error" })
        ));
        Ok(())
    }

    #[test]
    fn writer_and_reader_agree_on_a_full_exchange() -> Result<(), ProtocolError> {
        // 用同一块缓冲区模拟「插件写 → 宿主读」的整条链路。
        let mut sink: Vec<u8> = Vec::new();
        {
            let mut writer = FrameWriter::new(&mut sink);
            for frame in sample_plugin_frames()? {
                writer.write_plugin(&frame)?;
            }
        }
        let mut reader = FrameReader::new(Cursor::new(sink));
        let mut decoded = Vec::new();
        while let Some(frame) = reader.read_plugin_frame()? {
            decoded.push(frame);
        }
        assert_eq!(decoded, sample_plugin_frames()?);
        Ok(())
    }

    #[test]
    fn empty_input_yields_no_frames() -> Result<(), ProtocolError> {
        let mut reader = FrameReader::new(Cursor::new(Vec::new()));
        assert_eq!(reader.read_host_frame()?, None);
        Ok(())
    }
}
