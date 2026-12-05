//! 本地桥接协议：伴生二进制（`melody-agents-mcp` / `melody-agents-cli`）与
//! `agents-daemon` 之间的 TCP NDJSON 帧。
//!
//! 为什么需要这层桥：`agents-mcp` 是**独立进程**（由宿主或 MCP 客户端按需拉起），
//! 它没有宿主的 sidecar 管道，但又要能把任务提交给正在运行的 daemon、并流式拿回
//! 进度。于是 daemon 在本机回环地址上开一个极小的 NDJSON 服务，端口写在
//! `MELODY_CONFIG_DIR/bridge.json`，两个伴生二进制读这个文件即可接入。
//!
//! 安全边界：
//! - 只绑定 `127.0.0.1`，不监听外部网卡；
//! - `bridge.json` 必须以 `0600` 写入并在 daemon 退出时删除（由 daemon 负责，
//!   本 crate 只提供数据模型）；
//! - 帧里不携带凭据，任何持有该文件的同用户进程都可以接入 —— 这与宿主
//!   `local_server` 权限的信任模型一致。
//!
//! 请求/事件的方向是固定的：`submit_task` / `query_status` / `cancel_task` /
//! `steer_task` 由客户端发给 daemon，`progress` / `completed` / `failed` 由 daemon
//! 推给客户端。

use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::ProtocolError,
    frame::{check_range, FrameReader, FrameWriter},
};

/// 桥接端口文件名（相对 `MELODY_CONFIG_DIR`）。
pub const BRIDGE_ENDPOINT_FILE: &str = "bridge.json";

/// 桥接协议版本（与 sidecar 的 [`crate::PROTOCOL_VERSION`] 独立演进）。
pub const BRIDGE_PROTOCOL_VERSION: u32 = 1;

/// 桥接服务的监听地址（只允许回环）。
pub const BRIDGE_BIND_ADDR: &str = "127.0.0.1";

/// `steer_task` 文本的字节上限（16 KiB）。
///
/// steer 是「插一句话」而不是「再提交一个任务」：超过这个量级说明调用方真正
/// 需要的是新的 `submit_task`，而不是给运行中的回合追加指令。单帧 1 MiB 的
/// 总上限仍然存在，这里收得更紧是为了让 daemon 不必为一条 steer 分配大缓冲。
pub const MAX_STEER_TEXT_BYTES: usize = 16 * 1024;

/// 客户端 → daemon 的请求与 daemon → 客户端的事件。
///
/// 判别字段是 `type`，与 sidecar 帧保持同一套「紧凑单行 JSON」约定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeFrame {
    /// 提交一个任务（`@` 多 Agent 委托、CLI 管道都走这条）。
    SubmitTask {
        /// 应答时原样回传。
        request_id: u64,
        /// 调用方指定的任务 id；缺省时由 daemon 生成并在应答里返回。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        /// 任务提示词。
        prompt: String,
        /// 目标 Agent 预设 id（缺省用设置的 `default_agent`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// 目标工作区根目录（必须在用户授权目录内）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        /// 覆盖默认模型。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// 父任务 id（嵌套委托时由调用方带上）。
        ///
        /// daemon 用它算深度（parent.depth + 1），并按设置 `max_delegation_depth`
        /// 拒绝过深的调用；找不到父任务时按 0 层处理。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_task_id: Option<String>,
    },
    /// 查询任务状态；`task_id` 缺省表示列出全部任务。
    QueryStatus {
        /// 应答时原样回传。
        request_id: u64,
        /// 目标任务 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
    },
    /// 取消一个任务。
    CancelTask {
        /// 应答时原样回传。
        request_id: u64,
        /// 目标任务 id。
        task_id: String,
    },
    /// 给运行中的任务追加一段指令（steer），不新开回合。
    ///
    /// 语义与 ACP 客户端的「运行中 steer」一致：文本进入当前回合的下一步，
    /// 而不是排队成新任务。daemon 若找不到该任务，应以 `Failed` 事件回答。
    SteerTask {
        /// 应答时原样回传。
        request_id: u64,
        /// 目标任务 id。
        task_id: String,
        /// 要追加的指令文本（≤ [`MAX_STEER_TEXT_BYTES`] 字节）。
        text: String,
    },
    /// 进度推送。
    Progress {
        /// 任务 id。
        task_id: String,
        /// 关联的提交请求 id（用于把事件配回原调用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 进度百分比（0..=100）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
        /// 进度描述（中文）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// 任务完成。
    Completed {
        /// 任务 id。
        task_id: String,
        /// 关联的提交请求 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 结果摘要（中文）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// 落库的会话 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// 任务失败。
    Failed {
        /// 任务 id。
        task_id: String,
        /// 关联的提交请求 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 失败原因（中文）。
        error: String,
    },
    /// 未知帧（向前兼容），语义同 [`crate::frame::HostFrame::Unknown`]。
    #[serde(skip_serializing)]
    Unknown {
        /// 原始的 `type` 字符串。
        kind: String,
        /// 整帧原始 JSON。
        payload: Value,
    },
}

impl BridgeFrame {
    /// 解码侧认可的全部帧类型。
    pub const KNOWN_KINDS: [&'static str; 7] = [
        "submit_task",
        "query_status",
        "cancel_task",
        "steer_task",
        "progress",
        "completed",
        "failed",
    ];

    /// 提交任务。
    pub fn submit(request_id: u64, prompt: impl Into<String>) -> Self {
        Self::SubmitTask {
            request_id,
            task_id: None,
            prompt: prompt.into(),
            agent: None,
            workspace: None,
            model: None,
            parent_task_id: None,
        }
    }

    /// 查询全部任务。
    pub fn query(request_id: u64) -> Self {
        Self::QueryStatus {
            request_id,
            task_id: None,
        }
    }

    /// 取消任务。
    pub fn cancel(request_id: u64, task_id: impl Into<String>) -> Self {
        Self::CancelTask {
            request_id,
            task_id: task_id.into(),
        }
    }

    /// 给运行中的任务追加指令。
    pub fn steer(request_id: u64, task_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::SteerTask {
            request_id,
            task_id: task_id.into(),
            text: text.into(),
        }
    }

    /// 进度推送。
    pub fn progress(task_id: impl Into<String>, percent: u8, message: impl Into<String>) -> Self {
        Self::Progress {
            task_id: task_id.into(),
            request_id: None,
            percent: Some(percent),
            message: Some(message.into()),
        }
    }

    /// 完成事件。
    pub fn completed(task_id: impl Into<String>, summary: impl Into<String>) -> Self {
        Self::Completed {
            task_id: task_id.into(),
            request_id: None,
            summary: Some(summary.into()),
            session_id: None,
        }
    }

    /// 失败事件。
    pub fn failed(task_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self::Failed {
            task_id: task_id.into(),
            request_id: None,
            error: error.into(),
        }
    }

    /// 帧类型名。
    pub fn kind(&self) -> &str {
        match self {
            Self::SubmitTask { .. } => "submit_task",
            Self::QueryStatus { .. } => "query_status",
            Self::CancelTask { .. } => "cancel_task",
            Self::SteerTask { .. } => "steer_task",
            Self::Progress { .. } => "progress",
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Unknown { kind, .. } => kind,
        }
    }

    /// 关联的请求 id（事件侧可能没有）。
    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::SubmitTask { request_id, .. }
            | Self::QueryStatus { request_id, .. }
            | Self::CancelTask { request_id, .. }
            | Self::SteerTask { request_id, .. } => Some(*request_id),
            Self::Progress { request_id, .. }
            | Self::Completed { request_id, .. }
            | Self::Failed { request_id, .. } => *request_id,
            Self::Unknown { .. } => None,
        }
    }

    /// 关联的任务 id（`submit_task` 未指定时为空）。
    pub fn task_id(&self) -> Option<&str> {
        match self {
            Self::SubmitTask { task_id, .. } | Self::QueryStatus { task_id, .. } => {
                task_id.as_deref()
            }
            Self::CancelTask { task_id, .. }
            | Self::SteerTask { task_id, .. }
            | Self::Progress { task_id, .. }
            | Self::Completed { task_id, .. }
            | Self::Failed { task_id, .. } => Some(task_id.as_str()),
            Self::Unknown { .. } => None,
        }
    }

    /// `type` 是否属于已知帧类型。
    pub fn is_known_kind(kind: &str) -> bool {
        Self::KNOWN_KINDS.contains(&kind)
    }

    /// 从 JSON 值解码；未知 `type` 落到 [`BridgeFrame::Unknown`]。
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
        let bytes = serde_json::to_vec(self)?;
        String::from_utf8(bytes).map_err(|error| ProtocolError::Utf8(error.utf8_error()))
    }

    /// 结构校验。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::SubmitTask {
                prompt,
                task_id,
                parent_task_id,
                ..
            } => {
                if prompt.trim().is_empty() {
                    return Err(ProtocolError::EmptyField { field: "prompt" });
                }
                if let Some(task_id) = task_id {
                    check_non_empty("task_id", task_id)?;
                }
                if let Some(parent) = parent_task_id {
                    check_non_empty("parent_task_id", parent)?;
                }
                Ok(())
            }
            Self::QueryStatus { task_id, .. } => {
                if let Some(task_id) = task_id {
                    check_non_empty("task_id", task_id)?;
                }
                Ok(())
            }
            Self::CancelTask { task_id, .. } => check_non_empty("task_id", task_id),
            Self::SteerTask { task_id, text, .. } => {
                check_non_empty("task_id", task_id)?;
                check_non_empty("text", text)?;
                if text.len() > MAX_STEER_TEXT_BYTES {
                    return Err(ProtocolError::FieldTooLong {
                        field: "text",
                        size: text.len(),
                        limit: MAX_STEER_TEXT_BYTES,
                    });
                }
                Ok(())
            }
            Self::Progress {
                task_id, percent, ..
            } => {
                check_non_empty("task_id", task_id)?;
                if let Some(percent) = percent {
                    check_range("percent", i64::from(*percent), 0, 100)?;
                }
                Ok(())
            }
            Self::Completed { task_id, .. } => check_non_empty("task_id", task_id),
            Self::Failed {
                task_id,
                error,
                request_id: _,
            } => {
                check_non_empty("task_id", task_id)?;
                check_non_empty("error", error)
            }
            Self::Unknown { .. } => Ok(()),
        }
    }
}

/// 桥接端口文件的内容（`MELODY_CONFIG_DIR/bridge.json`）。
///
/// daemon 启动本地服务后写入，退出时删除；客户端读它拿到端口与协议版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeEndpoint {
    /// 监听端口。
    pub port: u16,
    /// 协议版本，必须是 [`BRIDGE_PROTOCOL_VERSION`]。
    #[serde(default = "default_bridge_protocol")]
    pub protocol: u32,
    /// daemon 进程 id（用于识别陈旧文件）。
    pub pid: u32,
}

fn default_bridge_protocol() -> u32 {
    BRIDGE_PROTOCOL_VERSION
}

impl BridgeEndpoint {
    /// 构造一个端点描述。
    pub fn new(port: u16, pid: u32) -> Self {
        Self {
            port,
            protocol: BRIDGE_PROTOCOL_VERSION,
            pid,
        }
    }

    /// 监听地址（`127.0.0.1:<port>`）。
    pub fn address(&self) -> String {
        format!("{BRIDGE_BIND_ADDR}:{}", self.port)
    }

    /// 协议版本是否与本机一致。
    pub fn is_compatible(&self) -> bool {
        self.protocol == BRIDGE_PROTOCOL_VERSION
    }

    /// 序列化为单行 JSON（写文件用，调用方自行处理权限与换行）。
    pub fn to_json(&self) -> Result<String, ProtocolError> {
        Ok(serde_json::to_string(self)?)
    }

    /// 从文件内容解析。
    pub fn from_json(text: &str) -> Result<Self, ProtocolError> {
        let endpoint: Self = serde_json::from_str(text)?;
        if endpoint.port == 0 {
            return Err(ProtocolError::OutOfRange {
                field: "port",
                value: 0,
                min: 1,
                max: i64::from(u16::MAX),
            });
        }
        Ok(endpoint)
    }
}

impl<R: BufRead> FrameReader<R> {
    /// 读一帧桥接帧；空行跳过，EOF 返回 `Ok(None)`。
    pub fn read_bridge_frame(&mut self) -> Result<Option<BridgeFrame>, ProtocolError> {
        loop {
            let Some(line) = self.read_line()? else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            return BridgeFrame::decode(&line).map(Some);
        }
    }
}

impl<W: Write> FrameWriter<W> {
    /// 写一帧桥接帧（校验后写入，保证单行）。
    pub fn write_bridge(&mut self, frame: &BridgeFrame) -> Result<(), ProtocolError> {
        frame.validate()?;
        self.write_line(frame)
    }
}

/// 校验字段非空（去掉首尾空白后）。
fn check_non_empty(field: &'static str, value: &str) -> Result<(), ProtocolError> {
    if value.trim().is_empty() {
        return Err(ProtocolError::EmptyField { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn sample_frames() -> Vec<BridgeFrame> {
        vec![
            BridgeFrame::submit(1, "把 docs/06 的 crate 契约补全"),
            BridgeFrame::QueryStatus {
                request_id: 2,
                task_id: Some("task-1".to_string()),
            },
            BridgeFrame::cancel(3, "task-1"),
            BridgeFrame::steer(4, "task-1", "顺便补一个测试"),
            BridgeFrame::progress("task-1", 40, "已读取 12 个文件"),
            BridgeFrame::completed("task-1", "已更新 3 个文件"),
            BridgeFrame::failed("task-2", "工作区未授权"),
        ]
    }

    #[test]
    fn known_kinds_cover_every_variant() {
        let mut kinds: Vec<String> = sample_frames()
            .iter()
            .map(|frame| frame.kind().to_string())
            .collect();
        kinds.sort();
        let mut declared = BridgeFrame::KNOWN_KINDS.to_vec();
        declared.sort_unstable();
        assert_eq!(kinds, declared);
    }

    /// 用穷尽 match 把「变体 ↔ 线上类型名」钉死：新增变体时这里会编译失败，
    /// 强制作者同时决定它的 `type` 字符串并更新 [`BridgeFrame::KNOWN_KINDS`]。
    fn pinned_kind(frame: &BridgeFrame) -> &'static str {
        match frame {
            BridgeFrame::SubmitTask { .. } => "submit_task",
            BridgeFrame::QueryStatus { .. } => "query_status",
            BridgeFrame::CancelTask { .. } => "cancel_task",
            BridgeFrame::SteerTask { .. } => "steer_task",
            BridgeFrame::Progress { .. } => "progress",
            BridgeFrame::Completed { .. } => "completed",
            BridgeFrame::Failed { .. } => "failed",
            BridgeFrame::Unknown { .. } => "unknown",
        }
    }

    #[test]
    fn variants_are_pinned_to_their_wire_kinds() {
        for frame in sample_frames() {
            assert_eq!(pinned_kind(&frame), frame.kind(), "变体与 kind 不一致");
        }
        // 七个已知变体都应出现在样本里（样本少一个，roundtrip 与互钉就会漏）。
        let mut kinds: Vec<&str> = sample_frames().iter().map(pinned_kind).collect();
        kinds.sort_unstable();
        let mut declared = BridgeFrame::KNOWN_KINDS.to_vec();
        declared.sort_unstable();
        assert_eq!(kinds, declared);
    }

    #[test]
    fn steer_roundtrip_and_limits() -> Result<(), ProtocolError> {
        let frame = BridgeFrame::steer(9, "task-7", "先别改 UI，补测试");
        assert_eq!(frame.request_id(), Some(9));
        assert_eq!(frame.task_id(), Some("task-7"));
        assert_eq!(frame.kind(), "steer_task");
        let line = frame.encode()?;
        assert_eq!(BridgeFrame::decode(&line)?, frame);

        // 空 task_id / 空文本都拒绝。
        assert!(matches!(
            BridgeFrame::steer(1, " ", "文本").validate(),
            Err(ProtocolError::EmptyField { field: "task_id" })
        ));
        assert!(matches!(
            BridgeFrame::steer(1, "task-1", "  ").validate(),
            Err(ProtocolError::EmptyField { field: "text" })
        ));
        // 恰好 16 KiB 通过，多一个字节拒绝（按字节而不是字符计）。
        let at_limit = "a".repeat(MAX_STEER_TEXT_BYTES);
        assert!(BridgeFrame::steer(1, "task-1", at_limit).validate().is_ok());
        let over_limit = "a".repeat(MAX_STEER_TEXT_BYTES + 1);
        assert!(matches!(
            BridgeFrame::steer(1, "task-1", over_limit).validate(),
            Err(ProtocolError::FieldTooLong {
                field: "text",
                limit: MAX_STEER_TEXT_BYTES,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn bridge_frames_roundtrip() -> Result<(), ProtocolError> {
        for frame in sample_frames() {
            let line = frame.encode()?;
            assert!(!line.contains('\n'));
            assert_eq!(BridgeFrame::decode(&line)?, frame);
        }
        Ok(())
    }

    #[test]
    fn submit_task_carries_parent_for_nested_delegation() -> Result<(), ProtocolError> {
        let frame = BridgeFrame::SubmitTask {
            request_id: 11,
            task_id: Some("task-child".to_string()),
            prompt: "子任务".to_string(),
            agent: None,
            workspace: None,
            model: None,
            parent_task_id: Some("task-parent".to_string()),
        };
        let line = frame.encode()?;
        assert!(
            line.contains("parent_task_id"),
            "父任务 id 必须上线：{line}"
        );
        assert_eq!(BridgeFrame::decode(&line)?, frame);

        // 旧客户端不带该字段：解码成功且按「没有父任务」处理。
        let legacy =
            BridgeFrame::decode(r#"{"type":"submit_task","request_id":1,"prompt":"旧版"}"#)?;
        match legacy {
            BridgeFrame::SubmitTask { parent_task_id, .. } => {
                assert!(parent_task_id.is_none(), "缺省应为 None");
            }
            other => panic!("应解码为 SubmitTask，实际：{other:?}"),
        }

        // 空白父任务 id 是坏数据，不静默当成 None。
        let blank = BridgeFrame::SubmitTask {
            request_id: 12,
            task_id: None,
            prompt: "子任务".to_string(),
            agent: None,
            workspace: None,
            model: None,
            parent_task_id: Some("   ".to_string()),
        };
        assert!(matches!(
            blank.validate(),
            Err(ProtocolError::EmptyField {
                field: "parent_task_id"
            })
        ));
        Ok(())
    }

    #[test]
    fn accessors_expose_request_and_task_ids() {
        let submit = BridgeFrame::submit(7, "x");
        assert_eq!(submit.request_id(), Some(7));
        assert_eq!(submit.task_id(), None);

        let cancel = BridgeFrame::cancel(8, "task-9");
        assert_eq!(cancel.request_id(), Some(8));
        assert_eq!(cancel.task_id(), Some("task-9"));

        // 事件侧 request_id 可以缺省（daemon 主动推送时没有对应请求）。
        let progress = BridgeFrame::progress("task-9", 10, "开始");
        assert_eq!(progress.request_id(), None);
        assert_eq!(progress.task_id(), Some("task-9"));
    }

    #[test]
    fn unknown_bridge_kind_is_kept() -> Result<(), ProtocolError> {
        let frame = BridgeFrame::decode(r#"{"type":"future_event","task_id":"t"}"#)?;
        match frame {
            BridgeFrame::Unknown { kind, .. } => assert_eq!(kind, "future_event"),
            other => panic!("未知帧必须落到 Unknown，实际：{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn invalid_frames_are_rejected() {
        // 空提示词无法提交。
        assert!(matches!(
            BridgeFrame::submit(1, "   ").validate(),
            Err(ProtocolError::EmptyField { field: "prompt" })
        ));
        // 进度百分比必须落在 0..=100。
        assert!(matches!(
            BridgeFrame::progress("task-1", 101, "越界").validate(),
            Err(ProtocolError::OutOfRange {
                field: "percent",
                ..
            })
        ));
        // 失败事件必须带原因。
        assert!(matches!(
            BridgeFrame::failed("task-1", "").validate(),
            Err(ProtocolError::EmptyField { field: "error" })
        ));
    }

    #[test]
    fn endpoint_json_roundtrip() -> Result<(), ProtocolError> {
        let endpoint = BridgeEndpoint::new(8790, 4321);
        assert_eq!(endpoint.address(), "127.0.0.1:8790");
        assert!(endpoint.is_compatible());
        let json = endpoint.to_json()?;
        assert_eq!(BridgeEndpoint::from_json(&json)?, endpoint);
        // 少了 protocol 字段时按当前版本补全（旧文件仍可读）。
        let legacy = BridgeEndpoint::from_json(r#"{"port":8790,"pid":4321}"#)?;
        assert_eq!(legacy.protocol, BRIDGE_PROTOCOL_VERSION);
        // 端口 0 是非法值。
        assert!(BridgeEndpoint::from_json(r#"{"port":0,"pid":1}"#).is_err());
        Ok(())
    }

    #[test]
    fn bridge_reader_and_writer_agree() -> Result<(), ProtocolError> {
        let mut sink: Vec<u8> = Vec::new();
        {
            let mut writer = FrameWriter::new(&mut sink);
            for frame in sample_frames() {
                writer.write_bridge(&frame)?;
            }
        }
        let mut reader = FrameReader::new(Cursor::new(sink));
        let mut decoded = Vec::new();
        while let Some(frame) = reader.read_bridge_frame()? {
            decoded.push(frame);
        }
        assert_eq!(decoded, sample_frames());
        Ok(())
    }
}
