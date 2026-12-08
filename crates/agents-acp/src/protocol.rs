//! ACP（Agent Client Protocol）的类型层。
//!
//! ACP 是 **JSON-RPC 2.0 over stdio** 的编辑器 ↔ Agent 协议：客户端发起
//! `initialize` / `session/new` / `session/load` / `session/prompt` /
//! `session/cancel` / `session/fork`，Agent 用 `session/update` 通知流式回传
//! 内容，并在需要时用 `session/request_permission`、`fs/*`、`terminal/*`
//! 反向请求客户端。
//!
//! 这一层只做**类型与解析**，不做 IO，也不知道 tokio 的存在：所有 `from_value`
//! 都是纯函数，便于拿真实 Agent 的报文做快照测试。
//!
//! # 字段命名
//!
//! ACP 线上字段是 camelCase（`sessionId`、`toolCallId`、`rawInput`…）。这里统一
//! 用 `#[serde(rename_all = "camelCase")]`，同时**接受 snake_case 作为别名**：
//! 社区实现里确实两种都出现过，宽松一点不会造成歧义。
//!
//! # 容错
//!
//! - 多态字段（`sessionUpdate`、`toolCall.content[].type`）全部手写 `from_value`，
//!   未知取值落到 `Unknown` 分支并保留原始 JSON；
//! - 所有结构体都带 `#[serde(flatten)] extra`，Agent 多写的字段不会丢，方便
//!   daemon 原样回传给 UI 做调试面板。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{AcpError, AcpResult};
use crate::rpc::RpcId;

/// ACP 协议版本（`initialize` 握手的 `protocolVersion`）。
pub const ACP_PROTOCOL_VERSION: i64 = 1;

// ── 小工具 ─────────────────────────────────────────────────────────────────

fn value_str(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// 从对象里按「camelCase 优先、snake_case 兜底」取字符串。
fn get_str(object: &Map<String, Value>, camel: &str, snake: &str) -> Option<String> {
    object
        .get(camel)
        .and_then(value_str)
        .or_else(|| object.get(snake).and_then(value_str))
}

fn get_bool(object: &Map<String, Value>, camel: &str, snake: &str) -> Option<bool> {
    object
        .get(camel)
        .and_then(Value::as_bool)
        .or_else(|| object.get(snake).and_then(Value::as_bool))
}

fn get_u64(object: &Map<String, Value>, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(number) = object.get(*key).and_then(Value::as_u64) {
            return number;
        }
    }
    0
}

fn get_array<'a>(object: &'a Map<String, Value>, camel: &str, snake: &str) -> &'a [Value] {
    object
        .get(camel)
        .or_else(|| object.get(snake))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn get_object<'a>(
    object: &'a Map<String, Value>,
    camel: &str,
    snake: &str,
) -> Option<&'a Map<String, Value>> {
    object
        .get(camel)
        .or_else(|| object.get(snake))
        .and_then(Value::as_object)
}

/// 把 `_meta` 里的能力声明读出来（`_meta.fork` / `_meta.steer`）。
fn meta_flag(object: &Map<String, Value>, key: &str) -> Option<bool> {
    object
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(key))
        .and_then(Value::as_bool)
}

// ── 能力声明 ───────────────────────────────────────────────────────────────

/// 客户端（我们）声明的能力。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientCapabilities {
    /// 文件系统能力。
    pub fs: FsCapabilities,
    /// 是否实现 `terminal/*` 反向请求。
    pub terminal: bool,
    /// 未知字段保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for ClientCapabilities {
    fn default() -> Self {
        Self {
            fs: FsCapabilities::default(),
            terminal: false,
            extra: Map::new(),
        }
    }
}

impl ClientCapabilities {
    /// 本 crate 真实实现的能力集：`fs/read_text_file`、`fs/write_text_file`、
    /// `terminal/*`。声明必须与实现一致，否则 Agent 会发来我们答不了的反向请求。
    pub fn full() -> Self {
        Self {
            fs: FsCapabilities {
                read_text_file: true,
                write_text_file: true,
            },
            terminal: true,
            extra: Map::new(),
        }
    }
}

/// 文件系统能力。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FsCapabilities {
    /// 支持 `fs/read_text_file`。
    pub read_text_file: bool,
    /// 支持 `fs/write_text_file`。
    pub write_text_file: bool,
}

/// Agent 声明的能力。
#[derive(Clone, Debug, Default)]
pub struct AgentCapabilities {
    /// 支持 `session/load`（恢复历史会话）。
    pub load_session: bool,
    /// 提示内容能力（图片/音频/内嵌上下文）。
    pub prompt_capabilities: PromptCapabilities,
    /// MCP 传输能力。
    pub mcp_capabilities: McpCapabilities,
    /// 支持 `session/fork`（原生分叉）。
    pub fork: bool,
    /// 支持并发 prompt 实现运行中 steer（写入 `_meta.steer`）。
    pub steer: bool,
    /// 原始能力对象（未知字段原样保留）。
    pub raw: Value,
}

impl AgentCapabilities {
    /// 从 `initialize` 的 `agentCapabilities` 字段解析。缺字段一律按「不支持」。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        let prompt = get_object(&object, "promptCapabilities", "prompt_capabilities")
            .cloned()
            .unwrap_or_default();
        let mcp = get_object(&object, "mcpCapabilities", "mcp_capabilities")
            .cloned()
            .unwrap_or_default();
        let session = get_object(&object, "sessionCapabilities", "session_capabilities")
            .cloned()
            .unwrap_or_default();

        let fork = get_bool(&object, "fork", "fork")
            .or_else(|| meta_flag(&object, "fork"))
            .or_else(|| get_bool(&session, "fork", "fork"))
            .unwrap_or(false);
        let steer = get_bool(&object, "steer", "steer")
            .or_else(|| meta_flag(&object, "steer"))
            .or_else(|| get_bool(&session, "steer", "steer"))
            .unwrap_or(false);

        Self {
            load_session: get_bool(&object, "loadSession", "load_session").unwrap_or(false),
            prompt_capabilities: PromptCapabilities {
                image: get_bool(&prompt, "image", "image").unwrap_or(false),
                audio: get_bool(&prompt, "audio", "audio").unwrap_or(false),
                embedded_context: get_bool(&prompt, "embeddedContext", "embedded_context")
                    .unwrap_or(false),
            },
            mcp_capabilities: McpCapabilities {
                http: get_bool(&mcp, "http", "http").unwrap_or(false),
                sse: get_bool(&mcp, "sse", "sse").unwrap_or(false),
            },
            fork,
            steer,
            raw: value.clone(),
        }
    }

    /// 是否声明了任何「非 ACP 标准」的扩展能力（用于日志提示）。
    pub fn has_extensions(&self) -> bool {
        self.fork || self.steer
    }
}

/// 提示内容能力。
#[derive(Clone, Copy, Debug, Default)]
pub struct PromptCapabilities {
    /// 接受图片内容块。
    pub image: bool,
    /// 接受音频内容块。
    pub audio: bool,
    /// 接受内嵌资源（`resource_link` / `resource`）。
    pub embedded_context: bool,
}

/// MCP 传输能力。
#[derive(Clone, Copy, Debug, Default)]
pub struct McpCapabilities {
    /// 支持 HTTP MCP server。
    pub http: bool,
    /// 支持 SSE MCP server。
    pub sse: bool,
}

// ── 握手 ───────────────────────────────────────────────────────────────────

/// `initialize` 请求参数。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// ACP 版本。
    pub protocol_version: i64,
    /// 客户端能力。
    pub client_capabilities: ClientCapabilities,
}

/// `initialize` 响应。
#[derive(Clone, Debug)]
pub struct InitializeResult {
    /// Agent 选择的 ACP 版本。
    pub protocol_version: i64,
    /// Agent 能力。
    pub agent_capabilities: AgentCapabilities,
    /// Agent 信息（名称/版本，可选）。
    pub agent_info: Option<AgentInfo>,
    /// 认证方式（本插件不做登录，仅记录）。
    pub auth_methods: Vec<Value>,
    /// 原始响应。
    pub raw: Value,
}

/// Agent 自报的名称与版本。
#[derive(Clone, Debug, Default)]
pub struct AgentInfo {
    /// 名称。
    pub name: String,
    /// 版本。
    pub version: String,
    /// 标题（展示名，可选）。
    pub title: Option<String>,
}

impl InitializeResult {
    /// 从响应 JSON 解析。
    pub fn from_value(value: &Value) -> AcpResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| AcpError::protocol("`initialize` 响应必须是对象"))?;
        let protocol_version = object
            .get("protocolVersion")
            .or_else(|| object.get("protocol_version"))
            .and_then(Value::as_i64)
            .unwrap_or(ACP_PROTOCOL_VERSION);
        let capabilities = object
            .get("agentCapabilities")
            .or_else(|| object.get("agent_capabilities"))
            .cloned()
            .unwrap_or(Value::Null);
        let agent_info = get_object(object, "agentInfo", "agent_info").map(|info| AgentInfo {
            name: get_str(info, "name", "name").unwrap_or_default(),
            version: get_str(info, "version", "version").unwrap_or_default(),
            title: get_str(info, "title", "title"),
        });
        Ok(Self {
            protocol_version,
            agent_capabilities: AgentCapabilities::from_value(&capabilities),
            agent_info,
            auth_methods: object
                .get("authMethods")
                .or_else(|| object.get("auth_methods"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            raw: value.clone(),
        })
    }
}

// ── 内容块 ─────────────────────────────────────────────────────────────────

/// Prompt 里的一个内容块，或 Agent 流式回传的一段内容。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// 纯文本。
    Text {
        /// 文本内容。
        text: String,
    },
    /// 图片（base64）。
    Image {
        /// base64 数据。
        data: String,
        /// MIME 类型。
        #[serde(rename = "mimeType")]
        mime_type: String,
        /// 可选 URI。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
    /// 资源链接（Agent 自己去读的文件/URL）。
    ResourceLink {
        /// 资源 URI。
        uri: String,
        /// 展示名。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// MIME 类型。
        #[serde(default, rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    /// 内嵌资源（原文 + mime）。
    Resource {
        /// `{ uri, mimeType, text }` 或 `{ uri, mimeType, blob }`。
        resource: Value,
    },
    /// 未知内容块（保留原始 JSON，UI 降级成 code-block）。
    Unknown(Value),
}

impl ContentBlock {
    /// 从 JSON 解析；未知 `type` 落到 [`ContentBlock::Unknown`]。
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::Unknown(value.clone());
        };
        let kind = get_str(object, "type", "type").unwrap_or_default();
        match kind.as_str() {
            "text" => Self::Text {
                text: get_str(object, "text", "text").unwrap_or_default(),
            },
            "image" => Self::Image {
                data: get_str(object, "data", "data").unwrap_or_default(),
                mime_type: get_str(object, "mimeType", "mime_type").unwrap_or_default(),
                uri: get_str(object, "uri", "uri"),
            },
            "resource_link" => Self::ResourceLink {
                uri: get_str(object, "uri", "uri").unwrap_or_default(),
                name: get_str(object, "name", "name"),
                mime_type: get_str(object, "mimeType", "mime_type"),
            },
            "resource" => Self::Resource {
                resource: object.get("resource").cloned().unwrap_or(Value::Null),
            },
            _ => Self::Unknown(value.clone()),
        }
    }

    /// 文本内容（非文本块返回 `None`）。
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text.as_str()),
            _ => None,
        }
    }
}

/// 客户端要发送的一段 prompt。
#[derive(Clone, Debug, PartialEq)]
pub enum PromptPart {
    /// 纯文本。
    Text(String),
    /// 资源链接。
    ResourceLink {
        /// URI。
        uri: String,
        /// 展示名。
        name: Option<String>,
        /// MIME 类型。
        mime_type: Option<String>,
    },
    /// 图片（base64）。
    Image {
        /// base64 数据。
        data_base64: String,
        /// MIME 类型。
        mime_type: String,
    },
}

impl PromptPart {
    /// 文本简写。
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// 转成 ACP 内容块。
    pub fn to_content_block(&self) -> ContentBlock {
        match self {
            Self::Text(text) => ContentBlock::Text { text: text.clone() },
            Self::ResourceLink {
                uri,
                name,
                mime_type,
            } => ContentBlock::ResourceLink {
                uri: uri.clone(),
                name: name.clone(),
                mime_type: mime_type.clone(),
            },
            Self::Image {
                data_base64,
                mime_type,
            } => ContentBlock::Image {
                data: data_base64.clone(),
                mime_type: mime_type.clone(),
                uri: None,
            },
        }
    }
}

// ── 工具调用 ───────────────────────────────────────────────────────────────

/// 工具调用类别。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolKind {
    /// 读文件。
    Read,
    /// 改文件。
    Edit,
    /// 删除。
    Delete,
    /// 移动/重命名。
    Move,
    /// 搜索。
    Search,
    /// 执行命令。
    Execute,
    /// 思考（部分 Agent 用工具卡展示）。
    Think,
    /// 抓取网页。
    Fetch,
    /// 切换模式。
    SwitchMode,
    /// 其他（缺省值）。
    #[default]
    Other,
    /// 未知取值（原样保留）。
    Unknown(String),
}

impl ToolKind {
    /// 从线上值解析。
    pub fn parse(value: &str) -> Self {
        match value {
            "read" => Self::Read,
            "edit" => Self::Edit,
            "delete" => Self::Delete,
            "move" => Self::Move,
            "search" => Self::Search,
            "execute" => Self::Execute,
            "think" => Self::Think,
            "fetch" => Self::Fetch,
            "switch_mode" => Self::SwitchMode,
            "" => Self::Other,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// 稳定字符串（写回 `tool_calls_json` 用）。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Search => "search",
            Self::Execute => "execute",
            Self::Think => "think",
            Self::Fetch => "fetch",
            Self::SwitchMode => "switch_mode",
            Self::Other => "other",
            Self::Unknown(value) => value,
        }
    }
}

/// 工具调用状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// 等待中（缺省值）。
    #[default]
    Pending,
    /// 运行中。
    InProgress,
    /// 成功完成。
    Completed,
    /// 失败。
    Failed,
    /// 未知取值。
    Unknown(String),
}

impl ToolCallStatus {
    /// 从线上值解析。
    pub fn parse(value: &str) -> Self {
        match value {
            "pending" => Self::Pending,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// 稳定字符串。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown(value) => value,
        }
    }

    /// 是否是终态。
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// 工具调用的一个内容片段。
#[derive(Clone, Debug, PartialEq)]
pub enum ToolCallContent {
    /// 文本/图片等内容块。
    Content(ContentBlock),
    /// 文件 diff。
    Diff {
        /// 文件路径。
        path: String,
        /// 旧文本（新建文件时为 `None`）。
        old_text: Option<String>,
        /// 新文本。
        new_text: String,
    },
    /// 关联终端。
    Terminal {
        /// 终端 id。
        terminal_id: String,
    },
    /// 未知片段。
    Unknown(Value),
}

impl ToolCallContent {
    fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::Unknown(value.clone());
        };
        match get_str(object, "type", "type").unwrap_or_default().as_str() {
            "content" => Self::Content(ContentBlock::from_value(
                object.get("content").unwrap_or(&Value::Null),
            )),
            "diff" => Self::Diff {
                path: get_str(object, "path", "path").unwrap_or_default(),
                old_text: get_str(object, "oldText", "old_text"),
                new_text: get_str(object, "newText", "new_text").unwrap_or_default(),
            },
            "terminal" => Self::Terminal {
                terminal_id: get_str(object, "terminalId", "terminal_id").unwrap_or_default(),
            },
            _ => Self::Unknown(value.clone()),
        }
    }
}

/// 工具调用涉及的位置（文件 + 行号）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCallLocation {
    /// 文件路径。
    pub path: String,
    /// 行号（1-based）。
    pub line: Option<u64>,
}

/// 一次完整的工具调用（`session/update` 的 `tool_call`）。
#[derive(Clone, Debug, Default)]
pub struct ToolCall {
    /// 工具调用 id（后续 `tool_call_update` 用它定位）。
    pub tool_call_id: String,
    /// 标题（Agent 生成的展示文本）。
    pub title: String,
    /// 类别。
    pub kind: ToolKind,
    /// 状态。
    pub status: ToolCallStatus,
    /// 内容片段。
    pub content: Vec<ToolCallContent>,
    /// 涉及位置。
    pub locations: Vec<ToolCallLocation>,
    /// 原始输入参数。
    pub raw_input: Option<Value>,
    /// 原始输出。
    pub raw_output: Option<Value>,
    /// 原始 JSON。
    pub raw: Value,
}

impl ToolCall {
    /// 从 JSON 解析（缺 `toolCallId` 时退回空串，由调用方决定是否丢弃）。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        let kind = get_str(&object, "kind", "kind").unwrap_or_default();
        let status = get_str(&object, "status", "status").unwrap_or_default();
        Self {
            tool_call_id: get_str(&object, "toolCallId", "tool_call_id").unwrap_or_default(),
            title: get_str(&object, "title", "title").unwrap_or_default(),
            kind: ToolKind::parse(&kind),
            status: ToolCallStatus::parse(&status),
            content: get_array(&object, "content", "content")
                .iter()
                .map(ToolCallContent::from_value)
                .collect(),
            locations: get_array(&object, "locations", "locations")
                .iter()
                .filter_map(|location| location.as_object())
                .map(|location| ToolCallLocation {
                    path: get_str(location, "path", "path").unwrap_or_default(),
                    line: location.get("line").and_then(Value::as_u64),
                })
                .collect(),
            raw_input: object
                .get("rawInput")
                .or_else(|| object.get("raw_input"))
                .cloned(),
            raw_output: object
                .get("rawOutput")
                .or_else(|| object.get("raw_output"))
                .cloned(),
            raw: value.clone(),
        }
    }
}

/// `tool_call_update` 的增量字段：只有出现的字段才更新。
#[derive(Clone, Debug, Default)]
pub struct ToolCallUpdate {
    /// 定位用的工具调用 id。
    pub tool_call_id: String,
    /// 新标题。
    pub title: Option<String>,
    /// 新状态。
    pub status: Option<ToolCallStatus>,
    /// 新增/替换的内容片段。
    pub content: Option<Vec<ToolCallContent>>,
    /// 新输出。
    pub raw_output: Option<Value>,
    /// 原始 JSON。
    pub raw: Value,
}

impl ToolCallUpdate {
    /// 从 JSON 解析。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        Self {
            tool_call_id: get_str(&object, "toolCallId", "tool_call_id").unwrap_or_default(),
            title: get_str(&object, "title", "title"),
            status: get_str(&object, "status", "status")
                .map(|status| ToolCallStatus::parse(&status)),
            content: object
                .get("content")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(ToolCallContent::from_value).collect()),
            raw_output: object
                .get("rawOutput")
                .or_else(|| object.get("raw_output"))
                .cloned(),
            raw: value.clone(),
        }
    }
}

// ── 计划 / 命令 / 模式 ─────────────────────────────────────────────────────

/// 计划条目的优先级。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanPriority {
    /// 高。
    High,
    /// 中。
    Medium,
    /// 低。
    Low,
    /// 未知。
    Unknown(String),
}

impl PlanPriority {
    fn parse(value: &str) -> Self {
        match value {
            "high" => Self::High,
            "medium" => Self::Medium,
            "low" => Self::Low,
            other => Self::Unknown(other.to_string()),
        }
    }
}

/// 计划条目的状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanStatus {
    /// 待办。
    Pending,
    /// 进行中。
    InProgress,
    /// 已完成。
    Completed,
    /// 未知。
    Unknown(String),
}

impl PlanStatus {
    fn parse(value: &str) -> Self {
        match value {
            "pending" => Self::Pending,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// 是否未完成（交接时提取「未完成待办」用）。
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::Completed)
    }
}

/// 计划中的一条。
#[derive(Clone, Debug)]
pub struct PlanEntry {
    /// 内容。
    pub content: String,
    /// 优先级。
    pub priority: PlanPriority,
    /// 状态。
    pub status: PlanStatus,
}

impl PlanEntry {
    fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        Self {
            content: get_str(&object, "content", "content").unwrap_or_default(),
            priority: PlanPriority::parse(
                &get_str(&object, "priority", "priority").unwrap_or_default(),
            ),
            status: PlanStatus::parse(&get_str(&object, "status", "status").unwrap_or_default()),
        }
    }
}

/// Agent 暴露的斜杠命令。
#[derive(Clone, Debug, Default)]
pub struct AvailableCommand {
    /// 命令名（不带 `/`）。
    pub name: String,
    /// 描述。
    pub description: String,
    /// 输入提示（可选）。
    pub input_hint: Option<String>,
}

impl AvailableCommand {
    fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        let input_hint = object
            .get("input")
            .and_then(Value::as_object)
            .and_then(|input| get_str(input, "hint", "hint"));
        Self {
            name: get_str(&object, "name", "name").unwrap_or_default(),
            description: get_str(&object, "description", "description").unwrap_or_default(),
            input_hint,
        }
    }
}

// ── session/update ─────────────────────────────────────────────────────────

/// 一条 `session/update` 通知（已归一化）。
#[derive(Clone, Debug)]
pub enum SessionUpdate {
    /// 用户消息回显（部分 Agent 会把用户输入也推一份）。
    UserMessageChunk {
        /// 内容块。
        content: ContentBlock,
    },
    /// 助手正文增量。
    AgentMessageChunk {
        /// 内容块。
        content: ContentBlock,
    },
    /// 助手思考增量。
    AgentThoughtChunk {
        /// 内容块。
        content: ContentBlock,
    },
    /// 新的工具调用。
    ToolCall {
        /// 工具调用。
        tool_call: ToolCall,
    },
    /// 工具调用增量。
    ToolCallUpdate {
        /// 增量。
        update: ToolCallUpdate,
    },
    /// 计划更新。
    Plan {
        /// 全部条目。
        entries: Vec<PlanEntry>,
    },
    /// 可用命令更新。
    AvailableCommandsUpdate {
        /// 命令列表。
        commands: Vec<AvailableCommand>,
    },
    /// 当前模式更新。
    CurrentModeUpdate {
        /// 模式 id。
        current_mode_id: String,
    },
    /// 配置项更新（会话级模型/推理强度等，原样保留）。
    ConfigOptionUpdate {
        /// 原始 JSON。
        raw: Value,
    },
    /// 未知更新类型（保留原始 JSON）。
    Unknown {
        /// `sessionUpdate` 字段的取值。
        kind: String,
        /// 原始 JSON。
        raw: Value,
    },
}

impl SessionUpdate {
    /// 从 `session/update` 通知的 `params.update` 解析。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        let kind = get_str(&object, "sessionUpdate", "session_update").unwrap_or_default();
        match kind.as_str() {
            "user_message_chunk" => Self::UserMessageChunk {
                content: ContentBlock::from_value(object.get("content").unwrap_or(&Value::Null)),
            },
            "agent_message_chunk" => Self::AgentMessageChunk {
                content: ContentBlock::from_value(object.get("content").unwrap_or(&Value::Null)),
            },
            "agent_thought_chunk" => Self::AgentThoughtChunk {
                content: ContentBlock::from_value(object.get("content").unwrap_or(&Value::Null)),
            },
            "tool_call" => Self::ToolCall {
                tool_call: ToolCall::from_value(value),
            },
            "tool_call_update" => Self::ToolCallUpdate {
                update: ToolCallUpdate::from_value(value),
            },
            "plan" => Self::Plan {
                entries: get_array(&object, "entries", "entries")
                    .iter()
                    .map(PlanEntry::from_value)
                    .collect(),
            },
            "available_commands_update" => Self::AvailableCommandsUpdate {
                commands: get_array(&object, "availableCommands", "available_commands")
                    .iter()
                    .map(AvailableCommand::from_value)
                    .collect(),
            },
            "current_mode_update" => Self::CurrentModeUpdate {
                current_mode_id: get_str(&object, "currentModeId", "current_mode_id")
                    .unwrap_or_default(),
            },
            "config_option_update" => Self::ConfigOptionUpdate { raw: value.clone() },
            _ => Self::Unknown {
                kind,
                raw: value.clone(),
            },
        }
    }
}

// ── 权限 ───────────────────────────────────────────────────────────────────

/// 权限选项的语义类别。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOptionKind {
    /// 允许一次。
    AllowOnce,
    /// 总是允许（本会话内）。
    AllowAlways,
    /// 拒绝一次。
    RejectOnce,
    /// 总是拒绝。
    RejectAlways,
    /// 未知类别。
    Unknown(String),
}

impl PermissionOptionKind {
    fn parse(value: &str) -> Self {
        match value {
            "allow_once" => Self::AllowOnce,
            "allow_always" => Self::AllowAlways,
            "reject_once" => Self::RejectOnce,
            "reject_always" => Self::RejectAlways,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// 是否是「允许」类选项（UI 上默认高亮第一个允许项）。
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }

    /// 作用域提示（审批按钮上展示「本次 / 本会话 / 始终」）。
    pub fn scope_label(&self) -> Option<&'static str> {
        match self {
            Self::AllowOnce | Self::RejectOnce => Some("本次"),
            Self::AllowAlways => Some("本会话"),
            Self::RejectAlways => Some("始终"),
            Self::Unknown(_) => None,
        }
    }
}

/// 一个可选的审批选项。
#[derive(Clone, Debug)]
pub struct PermissionOption {
    /// 回传给 Agent 的 id。
    pub option_id: String,
    /// 展示名。
    pub name: String,
    /// 语义类别。
    pub kind: PermissionOptionKind,
}

impl PermissionOption {
    fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        Self {
            option_id: get_str(&object, "optionId", "option_id").unwrap_or_default(),
            name: get_str(&object, "name", "name").unwrap_or_default(),
            kind: PermissionOptionKind::parse(
                &get_str(&object, "kind", "kind").unwrap_or_default(),
            ),
        }
    }
}

/// `session/request_permission` 的归一化请求。
#[derive(Clone, Debug)]
pub struct PermissionRequest {
    /// 会话 id。
    pub session_id: String,
    /// 触发审批的工具调用。
    pub tool_call: ToolCall,
    /// 可选选项。
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    /// 从通知参数解析。
    pub fn from_params(params: &Value) -> Self {
        let object = params.as_object().cloned().unwrap_or_default();
        Self {
            session_id: get_str(&object, "sessionId", "session_id").unwrap_or_default(),
            tool_call: ToolCall::from_value(
                object
                    .get("toolCall")
                    .or_else(|| object.get("tool_call"))
                    .unwrap_or(&Value::Null),
            ),
            options: get_array(&object, "options", "options")
                .iter()
                .map(PermissionOption::from_value)
                .collect(),
        }
    }
}

/// 权限审批的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOutcome {
    /// 选中了某个选项。
    Selected {
        /// 选项 id。
        option_id: String,
    },
    /// 用户取消（关闭审批卡/中止回合）。
    Cancelled,
}

impl PermissionOutcome {
    /// 转成 ACP 的 `outcome` 字段。
    pub fn to_value(&self) -> Value {
        match self {
            Self::Selected { option_id } => serde_json::json!({
                "outcome": "selected",
                "optionId": option_id,
            }),
            Self::Cancelled => serde_json::json!({ "outcome": "cancelled" }),
        }
    }
}

// ── 会话 ───────────────────────────────────────────────────────────────────

/// MCP server 的环境变量。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvVar {
    /// 变量名。
    pub name: String,
    /// 变量值。
    pub value: String,
}

/// MCP server 的传输方式（ACP `mcpServers` 条目的判别字段）。
///
/// ACP 规范里 `mcpServers` 是带 `type` 判别字段的联合：`stdio` 条目带
/// `command` / `args` / `env`，`http` 与 `sse` 条目带 `url` / `headers`。
/// 序列化时 `type` 一律写出（省略会让严格实现把它当成未知形态拒收）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    /// 本地子进程。
    #[default]
    Stdio,
    /// 远程 HTTP（Streamable HTTP）。
    Http,
    /// 远程 SSE。
    Sse,
}

impl McpTransport {
    /// 落库 / 配置里的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }

    /// 从字面量还原（不认识的一律 `None`，由调用方决定是拒绝还是降级）。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stdio" => Some(Self::Stdio),
            "http" | "streamable-http" | "streamable_http" => Some(Self::Http),
            "sse" => Some(Self::Sse),
            _ => None,
        }
    }

    /// 是否远程（http / sse）。
    pub fn is_remote(self) -> bool {
        !matches!(self, Self::Stdio)
    }
}

/// 传给 Agent 的 MCP server 配置（`session/new` 的 `mcpServers`）。
///
/// stdio 与远程两种形态共用一个结构：ACP 的联合类型在 JSON 上是「同层字段 +
/// `type` 判别」，用 `Option` 承载另一侧的字段比定义两个 Rust 类型更好对账
/// （序列化时 `None` 一律不写出，不会出现「stdio 条目带着 url」的脏数据）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    /// 名称（Agent 侧展示用）。
    pub name: String,
    /// 传输方式。
    #[serde(rename = "type", default)]
    pub transport: McpTransport,
    /// 启动命令（仅 stdio）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// 命令参数（仅 stdio）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// 环境变量（仅 stdio）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    /// 远程地址（仅 http / sse）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 远程请求头（仅 http / sse，例如 `Authorization: Bearer …`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<EnvVar>,
}

impl McpServerConfig {
    /// 用命令与参数构造一个 stdio 条目（无 env）。
    pub fn new(name: impl Into<String>, command: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            name: name.into(),
            transport: McpTransport::Stdio,
            command: Some(command.into()),
            args,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
        }
    }

    /// 构造一个远程条目（http / sse）。
    ///
    /// `transport` 传 `Stdio` 时退回 [`Self::new`] 的形态是不合理的，因此这里
    /// 只接受远程形态；调用方拿到的 `None` 表示「这个 transport 不能建远程条目」。
    pub fn remote(
        name: impl Into<String>,
        transport: McpTransport,
        url: impl Into<String>,
    ) -> Option<Self> {
        if !transport.is_remote() {
            return None;
        }
        Some(Self {
            name: name.into(),
            transport,
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(url.into()),
            headers: Vec::new(),
        })
    }

    /// 追加一个请求头（远程条目用）。
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push(EnvVar {
            name: name.into(),
            value: value.into(),
        });
        self
    }

    /// 序列化前的自检：stdio 必须有 command，远程必须有 url。
    ///
    /// 返回中文原因，调用方决定是丢弃这条还是整批失败。
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("MCP Server 名称不能为空".to_string());
        }
        match self.transport {
            McpTransport::Stdio => {
                if self
                    .command
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(format!(
                        "MCP Server `{}` 是 stdio 但缺少 command",
                        self.name
                    ));
                }
            }
            McpTransport::Http | McpTransport::Sse => {
                let url = self.url.as_deref().map(str::trim).unwrap_or("");
                if url.is_empty() {
                    return Err(format!(
                        "MCP Server `{}` 是 {} 但缺少 url",
                        self.name,
                        self.transport.as_str()
                    ));
                }
                let lower = url.to_ascii_lowercase();
                if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                    return Err(format!(
                        "MCP Server `{}` 的 url 必须是 http(s) 地址：{url}",
                        self.name
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `session/new` 请求参数。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionParams {
    /// 工作目录（绝对路径）。
    pub cwd: String,
    /// MCP server 列表。
    pub mcp_servers: Vec<McpServerConfig>,
}

/// `session/load` 请求参数。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionParams {
    /// Agent 侧的会话 id。
    pub session_id: String,
    /// 工作目录。
    pub cwd: String,
    /// MCP server 列表。
    pub mcp_servers: Vec<McpServerConfig>,
    /// 扩展字段（例如把外部 transcript 路径塞进 `_meta.externalPath`）。
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// 会话可用的模型。
#[derive(Clone, Debug, Default)]
pub struct SessionModels {
    /// 当前模型 id。
    pub current_model_id: String,
    /// 可选模型。
    pub available: Vec<ModelInfo>,
}

/// 单个模型信息。
#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    /// 模型 id。
    pub model_id: String,
    /// 名称。
    pub name: String,
    /// 描述。
    pub description: Option<String>,
}

/// 会话可用的模式。
#[derive(Clone, Debug, Default)]
pub struct SessionModes {
    /// 当前模式 id。
    pub current_mode_id: String,
    /// 可选模式。
    pub available: Vec<ModeInfo>,
}

/// 单个模式信息。
#[derive(Clone, Debug, Default)]
pub struct ModeInfo {
    /// 模式 id。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 描述。
    pub description: Option<String>,
}

/// `session/new` / `session/load` / `session/fork` 的响应。
#[derive(Clone, Debug, Default)]
pub struct SessionInfo {
    /// Agent 侧会话 id。
    pub session_id: String,
    /// 模型信息。
    pub models: Option<SessionModels>,
    /// 模式信息。
    pub modes: Option<SessionModes>,
    /// 原始响应。
    pub raw: Value,
}

impl SessionInfo {
    /// 从响应 JSON 解析。
    pub fn from_value(value: &Value) -> AcpResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| AcpError::protocol("会话响应必须是对象"))?;
        let session_id = get_str(object, "sessionId", "session_id")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AcpError::protocol("会话响应缺少 `sessionId`"))?;

        let models = get_object(object, "models", "models").map(|models| SessionModels {
            current_model_id: get_str(models, "currentModelId", "current_model_id")
                .unwrap_or_default(),
            available: get_array(models, "availableModels", "available_models")
                .iter()
                .filter_map(Value::as_object)
                .map(|model| ModelInfo {
                    model_id: get_str(model, "modelId", "model_id").unwrap_or_default(),
                    name: get_str(model, "name", "name").unwrap_or_default(),
                    description: get_str(model, "description", "description"),
                })
                .collect(),
        });
        let modes = get_object(object, "modes", "modes").map(|modes| SessionModes {
            current_mode_id: get_str(modes, "currentModeId", "current_mode_id").unwrap_or_default(),
            available: get_array(modes, "availableModes", "available_modes")
                .iter()
                .filter_map(Value::as_object)
                .map(|mode| ModeInfo {
                    id: get_str(mode, "id", "id").unwrap_or_default(),
                    name: get_str(mode, "name", "name").unwrap_or_default(),
                    description: get_str(mode, "description", "description"),
                })
                .collect(),
        });

        Ok(Self {
            session_id,
            models,
            modes,
            raw: value.clone(),
        })
    }
}

/// 回合结束原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// 正常结束。
    EndTurn,
    /// 达到 token 上限。
    MaxTokens,
    /// 达到单回合请求上限。
    MaxTurnRequests,
    /// Agent 拒绝执行。
    Refusal,
    /// 被取消。
    Cancelled,
    /// 未知取值。
    Unknown(String),
}

impl StopReason {
    /// 从线上值解析。
    pub fn parse(value: &str) -> Self {
        match value {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// 稳定字符串。
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
            Self::Unknown(value) => value,
        }
    }

    /// 是否是「被主动取消」。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

/// token 用量。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// 输入 token。
    pub input_tokens: u64,
    /// 输出 token。
    pub output_tokens: u64,
    /// 命中缓存的输入 token。
    pub cache_read_tokens: u64,
    /// 写入缓存的 token。
    pub cache_write_tokens: u64,
    /// 总 token（部分 Agent 直接给）。
    pub total_tokens: u64,
}

impl Usage {
    /// 从 JSON 解析（缺字段按 0）。
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        Self {
            input_tokens: get_u64(object, &["inputTokens", "input_tokens"]),
            output_tokens: get_u64(object, &["outputTokens", "output_tokens"]),
            cache_read_tokens: get_u64(object, &["cacheReadTokens", "cache_read_tokens"]),
            cache_write_tokens: get_u64(object, &["cacheWriteTokens", "cache_write_tokens"]),
            total_tokens: get_u64(object, &["totalTokens", "total_tokens"]),
        }
    }

    /// 输入 + 输出（不含缓存）的总量，UI 上的「本回合用量」用这个。
    pub fn billable_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// `session/prompt` 的响应。
#[derive(Clone, Debug)]
pub struct PromptResponse {
    /// 结束原因。
    pub stop_reason: StopReason,
    /// 用量。
    pub usage: Option<Usage>,
    /// 原始响应。
    pub raw: Value,
}

impl PromptResponse {
    /// 从响应 JSON 解析。
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object().cloned().unwrap_or_default();
        Self {
            stop_reason: StopReason::parse(
                &get_str(&object, "stopReason", "stop_reason").unwrap_or_default(),
            ),
            usage: object
                .get("usage")
                .filter(|usage| !usage.is_null())
                .map(Usage::from_value),
            raw: value.clone(),
        }
    }
}

/// 反向请求里携带的会话 id（`fs/*`、`terminal/*` 都有）。
pub fn session_id_of(params: &Value) -> Option<String> {
    params
        .as_object()
        .and_then(|object| get_str(object, "sessionId", "session_id"))
}

/// 拿到反向请求的 id（用于 `respond_permission` 定位）。
pub fn request_id_of(id: &RpcId) -> RpcId {
    id.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// stdio 条目：`type` 必须写出，远程字段一个都不能出现。
    #[test]
    fn stdio_entry_serializes_without_remote_fields() -> Result<(), Box<dyn std::error::Error>> {
        let mut config =
            McpServerConfig::new("files", "npx", vec!["-y".to_string(), "srv".to_string()]);
        config.env.push(EnvVar {
            name: "TOKEN".to_string(),
            value: "x".to_string(),
        });
        let value = serde_json::to_value(&config)?;
        assert_eq!(value["type"], "stdio");
        assert_eq!(value["name"], "files");
        assert_eq!(value["command"], "npx");
        assert_eq!(value["args"][1], "srv");
        assert_eq!(value["env"][0]["name"], "TOKEN");
        assert!(value.get("url").is_none(), "stdio 条目不该带 url：{value}");
        assert!(
            value.get("headers").is_none(),
            "stdio 条目不该带 headers：{value}"
        );
        Ok(())
    }

    /// 远程条目：带 `type` / `url` / `headers`，不带 command / args / env。
    #[test]
    fn remote_entry_serializes_with_url_and_headers() -> Result<(), Box<dyn std::error::Error>> {
        let config = McpServerConfig::remote("docs", McpTransport::Sse, "https://example.com/sse")
            .ok_or("远程条目构造失败")?
            .with_header("Authorization", "Bearer abc");
        let value = serde_json::to_value(&config)?;
        assert_eq!(value["type"], "sse");
        assert_eq!(value["url"], "https://example.com/sse");
        assert_eq!(value["headers"][0]["name"], "Authorization");
        assert_eq!(value["headers"][0]["value"], "Bearer abc");
        assert!(
            value.get("command").is_none(),
            "远程条目不该带 command：{value}"
        );
        assert!(value.get("args").is_none(), "远程条目不该带 args：{value}");
        assert!(value.get("env").is_none(), "远程条目不该带 env：{value}");
        Ok(())
    }

    /// 往返：ACP 收到的 JSON 能原样解析回同一个结构。
    #[test]
    fn entries_round_trip_through_json() -> Result<(), Box<dyn std::error::Error>> {
        let stdio = McpServerConfig::new("local", "/usr/bin/srv", Vec::new());
        let remote = McpServerConfig::remote("remote", McpTransport::Http, "https://x.test/mcp")
            .ok_or("远程条目构造失败")?;
        for config in [stdio, remote] {
            let text = serde_json::to_string(&config)?;
            let parsed: McpServerConfig = serde_json::from_str(&text)?;
            assert_eq!(parsed.name, config.name);
            assert_eq!(parsed.transport, config.transport);
            assert_eq!(parsed.command, config.command);
            assert_eq!(parsed.url, config.url);
            assert_eq!(parsed.headers.len(), config.headers.len());
        }
        Ok(())
    }

    /// `session/new` 的 `mcpServers` 里两种形态并存，序列化后仍是合法联合。
    #[test]
    fn new_session_params_carry_mixed_transports() -> Result<(), Box<dyn std::error::Error>> {
        let params = NewSessionParams {
            cwd: "/tmp".to_string(),
            mcp_servers: vec![
                McpServerConfig::new("a", "srv", Vec::new()),
                McpServerConfig::remote("b", McpTransport::Http, "https://x.test/mcp")
                    .ok_or("远程条目构造失败")?,
            ],
        };
        let value = serde_json::to_value(&params)?;
        let servers = value["mcpServers"]
            .as_array()
            .ok_or("mcpServers 不是数组")?;
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["type"], "stdio");
        assert_eq!(servers[1]["type"], "http");
        Ok(())
    }

    #[test]
    fn transport_parsing_accepts_aliases_and_rejects_junk() {
        assert_eq!(McpTransport::parse("stdio"), Some(McpTransport::Stdio));
        assert_eq!(McpTransport::parse(" HTTP "), Some(McpTransport::Http));
        assert_eq!(
            McpTransport::parse("streamable-http"),
            Some(McpTransport::Http)
        );
        assert_eq!(McpTransport::parse("sse"), Some(McpTransport::Sse));
        assert_eq!(McpTransport::parse("websocket"), None);
        assert!(McpTransport::Http.is_remote());
        assert!(!McpTransport::Stdio.is_remote());
        assert_eq!(McpTransport::Sse.as_str(), "sse");
    }

    #[test]
    fn validation_rejects_incomplete_entries() -> Result<(), Box<dyn std::error::Error>> {
        let stdio_without_command = McpServerConfig {
            name: "a".to_string(),
            ..McpServerConfig::default()
        };
        assert!(stdio_without_command.validate().is_err());

        let remote_without_url = McpServerConfig {
            name: "b".to_string(),
            transport: McpTransport::Sse,
            ..McpServerConfig::default()
        };
        let error = remote_without_url
            .validate()
            .err()
            .unwrap_or_else(|| "应当拒绝缺 url 的远程条目".to_string());
        assert!(error.contains("url"), "{error}");

        let remote_bad_scheme = McpServerConfig::remote("c", McpTransport::Http, "ftp://x")
            .ok_or("远程条目构造失败")?;
        assert!(
            remote_bad_scheme.validate().is_err(),
            "非 http(s) 的地址要拒绝"
        );

        assert!(McpServerConfig::new("d", "srv", Vec::new())
            .validate()
            .is_ok());
        assert!(
            McpServerConfig::remote("e", McpTransport::Stdio, "https://x").is_none(),
            "stdio 不能建成远程条目"
        );
        Ok(())
    }
}
