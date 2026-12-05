//! stdio MCP Server 的协议层：JSON-RPC 2.0 分发 + 六个工具。
//!
//! 传输帧是「一行一条 JSON」（MCP 的 stdio 传输），由 [`crate::serve_stdio`] 负责
//! 读写；本模块只做纯函数式的请求分发，因此可以在没有任何 socket 的情况下单测。
//!
//! # 为什么工具是六个而不是文档里写的 `list_workspaces`
//!
//! `docs/04` 把可选工具列为 `list_workspaces`，但桥接协议 v1
//! （[`agents_protocol::bridge`]）没有任何「工作区列表」应答帧。按红线「不许假造」，
//! 这个工具被删掉，换成**真实可用**的 `bridge_status`：它只读端口文件并建一次
//! 连接，用来诊断最常见的故障「daemon 未运行」。
//!
//! 任务生命周期相关的六个工具：
//!
//! | 工具 | 请求帧 | 用途 |
//! | :--- | :--- | :--- |
//! | `delegate_task` | `submit_task` | 提交任务并阻塞到终态 |
//! | `task_status` | `query_status` | 查单个任务 / 任务快照 |
//! | `cancel_task` | `cancel_task` | 取消任务 |
//! | `steer_task` | `steer_task` | 给运行中的任务追加指令 |
//! | `list_tasks` | `query_status`（无 task_id） | 只列任务，不查单个 |
//! | `bridge_status` | `query_status`（探活） | 诊断 daemon 是否在运行 |

use serde_json::{json, Value};

use crate::bridge::{
    BridgeInfo, DelegateRequest, Outcome, ProgressLine, StatusReport, SteerReport, TaskBackend,
    TaskReport, DEFAULT_QUERY_TIMEOUT, DEFAULT_STEER_TIMEOUT,
};

/// MCP 服务名（`initialize` 的 `serverInfo.name`）。
pub const SERVER_NAME: &str = "melody-agents-mcp";

/// MCP 服务版本。
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 本实现最新支持的 MCP 协议版本。
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// 支持的 MCP 协议版本（`initialize` 优先回显客户端版本）。
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// 工具名列表（错误信息里也用这份）。
pub const TOOL_NAMES: [&str; 6] = [
    "delegate_task",
    "task_status",
    "cancel_task",
    "steer_task",
    "list_tasks",
    "bridge_status",
];

/// 进度最多回带多少条（越早期的进度对调用方越没价值）。
const MAX_PROGRESS_LINES: usize = 20;

/// 单次工具结果的最大字符数。
///
/// 协议层单行上限 1 MiB：进度消息是 daemon 给的，20 条拼起来虽然极少超限，
/// 但 MCP Server 是长命进程，不能因为一次异常长的输出就把整条流写坏。
const MAX_RESULT_CHARS: usize = 120_000;

/// JSON-RPC：无法解析 JSON。
const PARSE_ERROR: i64 = -32_700;
/// JSON-RPC：不是合法请求对象。
const INVALID_REQUEST: i64 = -32_600;
/// JSON-RPC：方法不存在。
const METHOD_NOT_FOUND: i64 = -32_601;
/// JSON-RPC：参数不合法（含未知工具名）。
const INVALID_PARAMS: i64 = -32_602;
/// JSON-RPC：内部错误。
const INTERNAL_ERROR: i64 = -32_603;

/// stdio MCP Server。
pub struct McpServer<B: TaskBackend> {
    backend: B,
    delegate_timeout: std::time::Duration,
}

impl<B: TaskBackend> McpServer<B> {
    /// 用给定后端构造。
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            delegate_timeout: crate::bridge::DEFAULT_DELEGATE_TIMEOUT,
        }
    }

    /// 底层任务后端（测试与诊断用）。
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// 覆盖 `delegate_task` 的最长阻塞时间。
    pub fn with_delegate_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.delegate_timeout = timeout;
        self
    }

    /// 处理一行请求。
    ///
    /// 返回 `None` 表示这是通知（JSON-RPC 规定不得回包）。返回值是完整应答对象，
    /// 由调用方按单行 JSON 写出。
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                return Some(error_response(
                    Value::Null,
                    PARSE_ERROR,
                    format!("请求不是合法 JSON：{error}"),
                ));
            }
        };
        self.handle_request(&value)
    }

    /// 读侧遇到坏行（超长行等）时的标准应答，id 用 `null`。
    pub fn malformed_reply(&self, detail: &str) -> Value {
        error_response(
            Value::Null,
            PARSE_ERROR,
            format!("请求不是合法 JSON：{detail}"),
        )
    }

    fn handle_request(&self, value: &Value) -> Option<Value> {
        let Some(object) = value.as_object() else {
            return Some(error_response(
                Value::Null,
                INVALID_REQUEST,
                "请求顶层必须是 JSON 对象".to_string(),
            ));
        };
        let id = object.get("id").cloned();
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(error_response(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "请求缺少字符串字段 `method`".to_string(),
            ));
        };
        // 通知一律不回包（MCP 的 `notifications/initialized` 就走这条）。
        if method.starts_with("notifications/") {
            return None;
        }
        // 没有 id 的请求按通知处理：JSON-RPC 不允许给通知回包。
        let id = id?;
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => success(id, self.initialize(&params)),
            "ping" => success(id, json!({})),
            "tools/list" => success(id, json!({ "tools": tool_definitions() })),
            "tools/call" => self.call_tool(id, &params),
            other => error_response(id, METHOD_NOT_FOUND, format!("方法 `{other}` 不存在")),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let protocol_version = match requested {
            Some(version) if SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => version,
            _ => LATEST_PROTOCOL_VERSION,
        };
        json!({
            "protocolVersion": protocol_version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
        })
    }

    fn call_tool(&self, id: Value, params: &Value) -> Value {
        let Some(object) = params.as_object() else {
            return error_response(id, INVALID_PARAMS, "参数 `params` 必须是对象".to_string());
        };
        let Some(name) = object.get("name").and_then(Value::as_str) else {
            return error_response(
                id,
                INVALID_PARAMS,
                "参数 `name` 缺失或不是字符串".to_string(),
            );
        };
        let arguments = object
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return error_response(
                id,
                INVALID_PARAMS,
                "参数 `arguments` 必须是对象".to_string(),
            );
        }
        let result = match name {
            "delegate_task" => self.delegate_tool(&arguments),
            "task_status" => self.status_tool(&arguments),
            "cancel_task" => self.cancel_tool(&arguments),
            "steer_task" => self.steer_tool(&arguments),
            "list_tasks" => self.list_tasks_tool(),
            "bridge_status" => self.bridge_tool(),
            other => {
                return error_response(
                    id,
                    INVALID_PARAMS,
                    format!("未知工具 `{other}`（可用：{}）", TOOL_NAMES.join(" / ")),
                );
            }
        };
        match result {
            Ok(result) => match serde_json::to_value(&result) {
                Ok(value) => success(id, value),
                Err(error) => error_response(
                    id,
                    INTERNAL_ERROR,
                    format!("内部错误：工具结果无法序列化（{error}）"),
                ),
            },
            Err(message) => error_response(id, INVALID_PARAMS, message),
        }
    }

    fn delegate_tool(&self, arguments: &Value) -> Result<ToolResult, String> {
        let request = DelegateRequest {
            prompt: required_string(arguments, "prompt")?,
            agent: optional_string(arguments, "agent")?,
            workspace: optional_string(arguments, "workspace")?,
            model: optional_string(arguments, "model")?,
            parent_task_id: optional_string(arguments, "parent_task_id")?,
        };
        // MCP 没有服务端主动推送：阻塞收集进度，最后把末尾若干条拼进文本。
        match self.backend.delegate(
            request,
            self.delegate_timeout,
            &mut |_line: &ProgressLine| {},
        ) {
            Ok(report) => match report.outcome {
                Outcome::Completed { .. } => Ok(ToolResult::ok(render_report(&report))),
                Outcome::Failed { .. } => Ok(ToolResult::failed(render_report(&report))),
            },
            Err(error) => Ok(ToolResult::failed(format!("任务提交失败：{error}"))),
        }
    }

    fn status_tool(&self, arguments: &Value) -> Result<ToolResult, String> {
        let task_id = optional_string(arguments, "task_id")?;
        match self
            .backend
            .status(task_id.as_deref(), DEFAULT_QUERY_TIMEOUT)
        {
            Ok(entries) => Ok(ToolResult::ok(render_snapshot(
                task_id.as_deref(),
                &entries,
            ))),
            Err(error) => Ok(ToolResult::failed(format!("状态查询失败：{error}"))),
        }
    }

    fn cancel_tool(&self, arguments: &Value) -> Result<ToolResult, String> {
        let task_id = required_string(arguments, "task_id")?;
        match self.backend.cancel(&task_id, DEFAULT_QUERY_TIMEOUT) {
            Ok(report) => Ok(ToolResult::ok(render_cancel(
                &report.task_id,
                report.acknowledgement.as_ref(),
            ))),
            Err(error) => Ok(ToolResult::failed(format!("取消请求失败：{error}"))),
        }
    }

    /// `steer_task`：给运行中的任务插一条指令，最多收集 5 秒进度。
    fn steer_tool(&self, arguments: &Value) -> Result<ToolResult, String> {
        let task_id = required_string(arguments, "task_id")?;
        let text = required_string(arguments, "text")?;
        match self.backend.steer(&task_id, &text, DEFAULT_STEER_TIMEOUT) {
            Ok(report) => {
                let failed = matches!(report.outcome, Some(Outcome::Failed { .. }));
                let rendered = render_steer(&report);
                if failed {
                    Ok(ToolResult::failed(rendered))
                } else {
                    Ok(ToolResult::ok(rendered))
                }
            }
            Err(error) => Ok(ToolResult::failed(format!("steer 失败：{error}"))),
        }
    }

    /// `list_tasks`：只列任务，不要求 `task_id`。
    ///
    /// 与 `task_status` 共用「700 毫秒静默窗口」的快照语义；单独暴露是因为
    /// 「现在有哪些任务在跑」是 MCP 客户端最常用的一个调用，不该夹带
    /// `task_status` 的单任务分支参数。
    fn list_tasks_tool(&self) -> Result<ToolResult, String> {
        match self.backend.status(None, DEFAULT_QUERY_TIMEOUT) {
            Ok(entries) => Ok(ToolResult::ok(render_snapshot(None, &entries))),
            Err(error) => Ok(ToolResult::failed(format!("任务列表查询失败：{error}"))),
        }
    }

    fn bridge_tool(&self) -> Result<ToolResult, String> {
        match self.backend.describe() {
            Ok(info) => Ok(ToolResult::ok(render_bridge_info(&info))),
            Err(error) => Ok(ToolResult::failed(format!("桥接不可用：{error}"))),
        }
    }
}

/// 工具调用结果（MCP `tools/call` 的 `result`）。
#[derive(Debug, serde::Serialize)]
pub struct ToolResult {
    content: Vec<ToolContent>,
    #[serde(rename = "isError")]
    is_error: bool,
}

/// 一段文本内容。
#[derive(Debug, serde::Serialize)]
pub struct ToolContent {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

impl ToolResult {
    fn ok(text: String) -> Self {
        Self::new(text, false)
    }

    fn failed(text: String) -> Self {
        Self::new(text, true)
    }

    fn new(text: String, is_error: bool) -> Self {
        Self {
            content: vec![ToolContent {
                kind: "text",
                text: clamp_text(text),
            }],
            is_error,
        }
    }
}

/// 截断过长的输出（按字符切，不会切碎 UTF-8）。
fn clamp_text(text: String) -> String {
    if text.chars().count() <= MAX_RESULT_CHARS {
        return text;
    }
    let mut clamped: String = text.chars().take(MAX_RESULT_CHARS).collect();
    clamped.push_str("\n…（输出过长，已截断）");
    clamped
}

/// 四个工具的 JSON Schema。
fn tool_definitions() -> Value {
    json!([
        {
            "name": "delegate_task",
            "description": "把一个编码任务委托给 Melody Alpha 的 agents-daemon，并阻塞等待任务结束（默认最长 120 秒）。\
    返回末尾 20 条进度与完成摘要；任务失败时 isError 为 true。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "任务提示词，不能为空"
                    },
                    "agent": {
                        "type": "string",
                        "description": "目标 Agent 预设 id（例如 claude-code）；缺省使用插件的 default_agent"
                    },
                    "workspace": {
                        "type": "string",
                        "description": "工作区根目录绝对路径，必须已授权给插件"
                    },
                    "model": {
                        "type": "string",
                        "description": "覆盖该 Agent 的默认模型 id"
                    },
                    "parent_task_id": {
                        "type": "string",
                        "description": "父任务 id。嵌套委托时传入当前任务的 id，daemon 据此计算委托深度并挡住超过上限的调用；没有父任务时省略"
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "task_status",
            "description": "查询任务状态。带 task_id 时返回该任务的最近进度与终态；\
    省略时返回当前任务快照（桥接协议 v1 没有列表终止帧，按 700 毫秒静默窗口收口）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "任务 id；省略时列出当前任务"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "cancel_task",
            "description": "取消一个正在运行的任务。daemon 可能不回确认帧，此时只表示取消请求已送达。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "要取消的任务 id"
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "steer_task",
            "description": "给正在运行的任务追加一条指令（steer），不新开回合。\
    指令送达后最多等待 5 秒收集该任务的进度：任务在窗口内结束就返回终态，\
    否则返回「指令已送达，仍在运行」以及已收到的进度。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "要 steer 的任务 id"
                    },
                    "text": {
                        "type": "string",
                        "description": "追加的指令文本（不能为空，最长 16 KiB）"
                    }
                },
                "required": ["task_id", "text"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_tasks",
            "description": "列出当前任务快照（正在运行/刚结束的任务）。\
    桥接协议 v1 没有列表终止帧，按 700 毫秒静默窗口收口；没有任务时明确返回「当前没有运行中的任务」。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "bridge_status",
            "description": "检查本地桥接是否可用：返回 daemon 的监听地址、协议版本与进程 id。\
    遇到「daemon 未运行」时先调用它。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
}

/// 取必填字符串参数。
fn required_string(arguments: &Value, field: &str) -> Result<String, String> {
    match arguments.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(format!("参数 `{field}` 不能为空")),
        Some(_) => Err(format!("参数 `{field}` 必须是字符串")),
        None => Err(format!("缺少参数 `{field}`")),
    }
}

/// 取可选字符串参数（`null` 视为未传）。
fn optional_string(arguments: &Value, field: &str) -> Result<Option<String>, String> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("参数 `{field}` 必须是字符串")),
    }
}

/// 一次任务提交的文本结果。
fn render_report(report: &TaskReport) -> String {
    let elapsed = format!("{:.1} 秒", report.elapsed.as_secs_f64());
    let mut lines = Vec::new();
    match &report.outcome {
        Outcome::Completed {
            summary,
            session_id,
        } => {
            lines.push(format!("任务 {} 已完成（用时 {elapsed}）", report.task_id));
            lines.extend(progress_block(&report.progress));
            if let Some(summary) = summary {
                lines.push(format!("摘要：{summary}"));
            }
            if let Some(session_id) = session_id {
                lines.push(format!("会话：{session_id}"));
            }
        }
        Outcome::Failed { error } => {
            lines.push(format!("任务 {} 失败：{error}", report.task_id));
            lines.extend(progress_block(&report.progress));
        }
    }
    lines.join("\n")
}

/// 进度块：只回带末尾若干条，并注明总数。
fn progress_block(progress: &[ProgressLine]) -> Vec<String> {
    if progress.is_empty() {
        return vec!["进度：（无）".to_string()];
    }
    let tail: Vec<&ProgressLine> = progress
        .iter()
        .rev()
        .take(MAX_PROGRESS_LINES)
        .rev()
        .collect();
    let mut lines = vec![format!(
        "进度（末尾 {} 条，共 {} 条）：",
        tail.len(),
        progress.len()
    )];
    lines.extend(tail.into_iter().map(progress_line_text));
    lines
}

/// 一条进度。
fn progress_line_text(line: &ProgressLine) -> String {
    match (line.percent, line.message.as_deref()) {
        (Some(percent), Some(message)) => format!("- [{percent}%] {message}"),
        (Some(percent), None) => format!("- [{percent}%]"),
        (None, Some(message)) => format!("- {message}"),
        (None, None) => "- （空进度）".to_string(),
    }
}

/// 一条任务状态。
fn render_status(entry: &StatusReport) -> String {
    let mut text = match (&entry.outcome, entry.percent) {
        (None, Some(percent)) => format!("任务 {}：运行中（{percent}%）", entry.task_id),
        (None, None) => format!("任务 {}：运行中", entry.task_id),
        (
            Some(Outcome::Completed {
                summary,
                session_id,
            }),
            _,
        ) => {
            let mut line = format!("任务 {}：已完成", entry.task_id);
            if let Some(session_id) = session_id {
                line.push_str(&format!("（会话 {session_id}）"));
            }
            if let Some(summary) = summary {
                line.push_str(&format!("\n摘要：{summary}"));
            }
            line
        }
        (Some(Outcome::Failed { error }), _) => {
            format!("任务 {}：失败（{error}）", entry.task_id)
        }
    };
    if let Some(message) = &entry.message {
        text.push_str(&format!("\n最近进度：{message}"));
    }
    text
}

/// 列表里的一条任务。
fn render_task_line(entry: &StatusReport) -> String {
    let state = match (&entry.outcome, entry.percent) {
        (None, Some(percent)) => format!("运行中（{percent}%）"),
        (None, None) => "运行中".to_string(),
        (Some(Outcome::Completed { .. }), _) => "已完成".to_string(),
        (Some(Outcome::Failed { error }), _) => format!("失败（{error}）"),
    };
    match &entry.message {
        Some(message) => format!("- {}：{} · {}", entry.task_id, state, message),
        None => format!("- {}：{}", entry.task_id, state),
    }
}

/// 状态查询的文本结果。
fn render_snapshot(task_id: Option<&str>, entries: &[StatusReport]) -> String {
    if entries.is_empty() {
        return match task_id {
            Some(id) => format!("没有查到任务 {id} 的状态（daemon 未回传该任务）"),
            None => format!(
                "当前没有运行中的任务（桥接协议 v1 没有「列表结束」帧：{} 毫秒内没有收到任何任务快照）。",
                crate::bridge::SNAPSHOT_QUIET_WINDOW.as_millis()
            ),
        };
    }
    if let [only] = entries {
        return render_status(only);
    }
    let mut lines = vec![format!("当前任务（{} 个）：", entries.len())];
    for entry in entries {
        lines.push(render_task_line(entry));
    }
    lines.join("\n")
}

/// steer 的文本结果。
fn render_steer(report: &SteerReport) -> String {
    let waited = format!("{:.1} 秒", report.waited.as_secs_f64());
    let mut lines = vec![format!(
        "已向任务 {} 发送 steer 指令（等待 {waited}）：{}",
        report.task_id, report.text
    )];
    lines.extend(progress_block(&report.progress));
    match &report.outcome {
        Some(Outcome::Completed {
            summary,
            session_id,
        }) => {
            lines.push(format!("任务已完成（等待 {waited}）"));
            if let Some(summary) = summary {
                lines.push(format!("摘要：{summary}"));
            }
            if let Some(session_id) = session_id {
                lines.push(format!("会话：{session_id}"));
            }
        }
        Some(Outcome::Failed { error }) => {
            lines.push(format!("任务失败：{error}"));
        }
        None => lines.push(format!(
            "任务仍在运行（{waited}内没有收到终态）；指令已送达，可稍后用 task_status 继续查看"
        )),
    }
    lines.join("\n")
}

/// 取消请求的文本结果。
fn render_cancel(task_id: &str, acknowledgement: Option<&StatusReport>) -> String {
    let mut lines = vec![format!("已向 daemon 发送取消请求：{task_id}")];
    match acknowledgement {
        Some(snapshot) => lines.push(render_status(snapshot)),
        None => lines.push("（daemon 未回传确认帧；任务可能已结束或正在收尾）".to_string()),
    }
    lines.join("\n")
}

/// 桥接诊断的文本结果。
fn render_bridge_info(info: &BridgeInfo) -> String {
    let mut text = format!("daemon 正在运行：{}", info.address);
    let mut details = Vec::new();
    if let Some(protocol) = info.protocol {
        details.push(format!("协议 v{protocol}"));
    }
    if let Some(pid) = info.pid {
        details.push(format!("pid {pid}"));
    }
    if !details.is_empty() {
        text.push_str(&format!("（{}）", details.join("，")));
    }
    if !info.responded {
        text.push_str(
            "\n端口已接受连接，但 500 毫秒内没有回传状态帧（daemon 可能正在启动或卡住）。",
        );
    }
    text
}

/// 成功应答。
fn success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// 错误应答。
fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BridgeError, CancelReport, SteerReport};
    use std::cell::RefCell;
    use std::time::Duration;

    /// 按脚本回放的假后端。
    #[derive(Default)]
    struct FakeBackend {
        delegate: RefCell<Option<Result<TaskReport, BridgeError>>>,
        status: RefCell<Option<Result<Vec<StatusReport>, BridgeError>>>,
        cancel: RefCell<Option<Result<CancelReport, BridgeError>>>,
        steer: RefCell<Option<Result<SteerReport, BridgeError>>>,
        describe: RefCell<Option<Result<BridgeInfo, BridgeError>>>,
        seen_requests: RefCell<Vec<DelegateRequest>>,
        seen_steers: RefCell<Vec<(String, String)>>,
    }

    impl FakeBackend {
        fn with_report(report: TaskReport) -> Self {
            let backend = Self::default();
            *backend.delegate.borrow_mut() = Some(Ok(report));
            backend
        }
    }

    impl TaskBackend for FakeBackend {
        fn delegate(
            &self,
            request: DelegateRequest,
            _timeout: Duration,
            on_progress: &mut dyn FnMut(&ProgressLine),
        ) -> Result<TaskReport, BridgeError> {
            self.seen_requests.borrow_mut().push(request);
            let scripted = self.delegate.borrow_mut().take();
            match scripted {
                Some(Ok(report)) => {
                    for line in &report.progress {
                        on_progress(line);
                    }
                    Ok(report)
                }
                Some(Err(error)) => Err(error),
                None => Err(BridgeError::ConnectionClosed),
            }
        }

        fn status(
            &self,
            _task_id: Option<&str>,
            _timeout: Duration,
        ) -> Result<Vec<StatusReport>, BridgeError> {
            self.status
                .borrow_mut()
                .take()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        fn cancel(&self, task_id: &str, _timeout: Duration) -> Result<CancelReport, BridgeError> {
            self.cancel.borrow_mut().take().unwrap_or(Ok(CancelReport {
                task_id: task_id.to_string(),
                acknowledgement: None,
            }))
        }

        fn steer(
            &self,
            task_id: &str,
            text: &str,
            _timeout: Duration,
        ) -> Result<SteerReport, BridgeError> {
            self.seen_steers
                .borrow_mut()
                .push((task_id.to_string(), text.to_string()));
            self.steer.borrow_mut().take().unwrap_or(Ok(SteerReport {
                task_id: task_id.to_string(),
                text: text.to_string(),
                progress: Vec::new(),
                outcome: None,
                waited: Duration::from_secs(5),
            }))
        }

        fn describe(&self) -> Result<BridgeInfo, BridgeError> {
            self.describe.borrow_mut().take().unwrap_or_else(|| {
                Ok(BridgeInfo {
                    address: "127.0.0.1:1".to_string(),
                    protocol: Some(1),
                    pid: Some(1),
                    responded: true,
                })
            })
        }
    }

    fn report(outcome: Outcome, progress: Vec<ProgressLine>) -> TaskReport {
        TaskReport {
            task_id: "mcp-1-1".to_string(),
            progress,
            outcome,
            elapsed: Duration::from_millis(1200),
        }
    }

    fn call(server: &McpServer<FakeBackend>, name: &str, arguments: Value) -> Value {
        server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": arguments },
                })
                .to_string(),
            )
            .unwrap_or(Value::Null)
    }

    #[test]
    fn initialize_echoes_supported_protocol_version() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test" } },
                })
                .to_string(),
            )
            .unwrap_or(Value::Null);
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        assert_eq!(reply["result"]["serverInfo"]["name"], SERVER_NAME);
        assert_eq!(reply["result"]["serverInfo"]["version"], SERVER_VERSION);
    }

    #[test]
    fn initialize_falls_back_to_latest_for_unknown_version() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": "abc",
                    "method": "initialize",
                    "params": { "protocolVersion": "1999-01-01" },
                })
                .to_string(),
            )
            .unwrap_or(Value::Null);
        assert_eq!(reply["id"], "abc");
        assert_eq!(reply["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn notifications_get_no_reply() {
        let server = McpServer::new(FakeBackend::default());
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)
            .is_none());
        // 没有 id 的其它方法也按通知处理。
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"ping"}"#)
            .is_none());
    }

    #[test]
    fn ping_returns_empty_object() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
            .unwrap_or(Value::Null);
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"], json!({}));
    }

    #[test]
    fn tools_list_exposes_six_well_formed_tools() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap_or(Value::Null);
        let tools = reply["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(tools.len(), TOOL_NAMES.len());
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, TOOL_NAMES.to_vec());
        for tool in &tools {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{tool}");
            assert!(schema["properties"].is_object(), "{tool}");
            assert_eq!(schema["additionalProperties"], false, "{tool}");
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            for field in required {
                let Some(field) = field.as_str() else {
                    panic!("required 里必须是字符串：{tool}");
                };
                assert!(
                    schema["properties"].get(field).is_some(),
                    "required 字段 `{field}` 不在 properties 里：{tool}"
                );
            }
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "工具必须有非空 description：{tool}"
            );
        }
        // 文档里的可选 list_workspaces 因桥接 v1 没有对应帧而删除，这里钉住现状。
        assert!(!names.contains(&"list_workspaces"));
        // 嵌套委托的父任务 id 是可选参数，必须出现在 delegate_task 的 schema 里。
        let delegate = tools
            .iter()
            .find(|tool| tool["name"] == "delegate_task")
            .cloned()
            .unwrap_or(Value::Null);
        assert!(
            delegate["inputSchema"]["properties"]
                .get("parent_task_id")
                .is_some(),
            "delegate_task 缺 parent_task_id：{delegate}"
        );
    }

    #[test]
    fn delegate_task_returns_completion_summary() {
        let backend = FakeBackend::with_report(report(
            Outcome::Completed {
                summary: Some("已更新 3 个文件".to_string()),
                session_id: Some("sess-1".to_string()),
            },
            vec![ProgressLine {
                task_id: "mcp-1-1".to_string(),
                percent: Some(40),
                message: Some("已读取 12 个文件".to_string()),
            }],
        ));
        let server = McpServer::new(backend);
        let reply = call(
            &server,
            "delegate_task",
            json!({"prompt": "修一个 bug", "parent_task_id": "parent-7"}),
        );
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("已完成"), "{text}");
        assert!(text.contains("[40%] 已读取 12 个文件"), "{text}");
        assert!(text.contains("摘要：已更新 3 个文件"), "{text}");
        assert!(text.contains("会话：sess-1"), "{text}");

        let requests = server.backend().seen_requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].prompt, "修一个 bug");
        assert_eq!(
            requests[0].parent_task_id.as_deref(),
            Some("parent-7"),
            "parent_task_id 必须原样透传给桥接层"
        );
    }

    #[test]
    fn delegate_task_keeps_only_the_last_twenty_progress_lines() {
        let progress: Vec<ProgressLine> = (1..=25)
            .map(|index| ProgressLine {
                task_id: "mcp-1-1".to_string(),
                percent: Some(index),
                message: Some(format!("第 {index} 步")),
            })
            .collect();
        let backend = FakeBackend::with_report(report(
            Outcome::Completed {
                summary: None,
                session_id: None,
            },
            progress,
        ));
        let server = McpServer::new(backend);
        let reply = call(&server, "delegate_task", json!({"prompt": "长任务"}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("末尾 20 条，共 25 条"), "{text}");
        assert!(text.contains("第 6 步"), "第 6 步应在末尾 20 条里：{text}");
        assert!(!text.contains("第 5 步"), "第 5 步应被截掉：{text}");
    }

    #[test]
    fn delegate_task_failure_sets_is_error() {
        let backend = FakeBackend::with_report(report(
            Outcome::Failed {
                error: "工作区未授权".to_string(),
            },
            Vec::new(),
        ));
        let server = McpServer::new(backend);
        let reply = call(&server, "delegate_task", json!({"prompt": "任务"}));
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("工作区未授权"), "{text}");
        assert!(text.contains("进度：（无）"), "{text}");
    }

    #[test]
    fn delegate_task_transport_error_is_tool_error() {
        let backend = FakeBackend::default();
        // 没有脚本 → delegate 返回 ConnectionClosed。
        let server = McpServer::new(backend);
        let reply = call(&server, "delegate_task", json!({"prompt": "任务"}));
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("任务提交失败"), "{text}");
    }

    #[test]
    fn missing_prompt_is_invalid_params() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "delegate_task", json!({}));
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
        let message = reply["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("prompt"), "{message}");
    }

    #[test]
    fn blank_prompt_and_wrong_types_are_rejected() {
        let server = McpServer::new(FakeBackend::default());
        for arguments in [
            json!({"prompt": "   "}),
            json!({"prompt": 42}),
            json!({"prompt": "任务", "agent": 7}),
        ] {
            let reply = call(&server, "delegate_task", arguments);
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
        }
    }

    #[test]
    fn unknown_tool_is_invalid_params() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "list_workspaces", json!({}));
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("未知工具"));
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#)
            .unwrap_or(Value::Null);
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn malformed_json_is_parse_error_with_null_id() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server.handle_line("{不是 JSON").unwrap_or(Value::Null);
        assert_eq!(reply["id"], Value::Null);
        assert_eq!(reply["error"]["code"], PARSE_ERROR);
        let text = reply["error"]["message"].as_str().unwrap_or_default();
        assert!(text.contains("请求不是合法 JSON"), "{text}");
    }

    #[test]
    fn ids_are_echoed_with_their_own_type() {
        let server = McpServer::new(FakeBackend::default());
        for request in [
            json!({"jsonrpc":"2.0","id":12,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":"req-9","method":"ping"}),
            json!({"jsonrpc":"2.0","id":null,"method":"ping"}),
        ] {
            let reply = server
                .handle_line(&request.to_string())
                .unwrap_or(Value::Null);
            assert_eq!(reply["id"], request["id"], "id 必须原样回传：{request}");
        }
    }

    #[test]
    fn task_status_renders_running_and_snapshot() {
        let backend = FakeBackend::default();
        *backend.status.borrow_mut() = Some(Ok(vec![StatusReport {
            task_id: "task-1".to_string(),
            percent: Some(40),
            message: Some("已读取 12 个文件".to_string()),
            outcome: None,
        }]));
        let server = McpServer::new(backend);
        let reply = call(&server, "task_status", json!({"task_id": "task-1"}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(reply["result"]["isError"], false);
        assert!(text.contains("运行中（40%）"), "{text}");
        assert!(text.contains("最近进度：已读取 12 个文件"), "{text}");
    }

    #[test]
    fn task_status_lists_multiple_entries() {
        let backend = FakeBackend::default();
        *backend.status.borrow_mut() = Some(Ok(vec![
            StatusReport {
                task_id: "task-a".to_string(),
                percent: Some(40),
                message: Some("读文件中".to_string()),
                outcome: None,
            },
            StatusReport {
                task_id: "task-b".to_string(),
                percent: Some(100),
                message: None,
                outcome: Some(Outcome::Completed {
                    summary: Some("已完成".to_string()),
                    session_id: None,
                }),
            },
        ]));
        let server = McpServer::new(backend);
        let reply = call(&server, "task_status", json!({}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("当前任务（2 个）"), "{text}");
        assert!(text.contains("task-a：运行中（40%）"), "{text}");
        assert!(text.contains("task-b：已完成"), "{text}");
    }

    #[test]
    fn task_status_without_frames_reports_empty_snapshot() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "task_status", json!({}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(reply["result"]["isError"], false);
        assert!(text.contains("当前没有运行中的任务"), "{text}");
    }

    #[test]
    fn list_tasks_collects_snapshot_without_task_id() {
        let backend = FakeBackend::default();
        *backend.status.borrow_mut() = Some(Ok(vec![
            StatusReport {
                task_id: "task-a".to_string(),
                percent: Some(40),
                message: Some("读文件中".to_string()),
                outcome: None,
            },
            StatusReport {
                task_id: "task-b".to_string(),
                percent: None,
                message: None,
                outcome: Some(Outcome::Completed {
                    summary: None,
                    session_id: None,
                }),
            },
        ]));
        let server = McpServer::new(backend);
        let reply = call(&server, "list_tasks", json!({}));
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("当前任务（2 个）"), "{text}");
        assert!(text.contains("task-a：运行中（40%）"), "{text}");
        assert!(text.contains("task-b：已完成"), "{text}");
    }

    #[test]
    fn list_tasks_reports_the_explicit_empty_message() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "list_tasks", json!({}));
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("当前没有运行中的任务"), "{text}");
    }

    #[test]
    fn steer_task_forwards_and_returns_running_state() {
        let backend = FakeBackend::default();
        *backend.steer.borrow_mut() = Some(Ok(SteerReport {
            task_id: "task-1".to_string(),
            text: "补一个测试".to_string(),
            progress: vec![ProgressLine {
                task_id: "task-1".to_string(),
                percent: Some(55),
                message: Some("正在写补丁".to_string()),
            }],
            outcome: None,
            waited: Duration::from_millis(5000),
        }));
        let server = McpServer::new(backend);
        let reply = call(
            &server,
            "steer_task",
            json!({"task_id": "task-1", "text": "补一个测试"}),
        );
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("发送 steer 指令"), "{text}");
        assert!(text.contains("补一个测试"), "{text}");
        assert!(text.contains("[55%] 正在写补丁"), "{text}");
        assert!(text.contains("仍在运行"), "{text}");

        let seen = server.backend().seen_steers.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "task-1");
        assert_eq!(seen[0].1, "补一个测试");
    }

    #[test]
    fn steer_task_completion_and_failure_are_rendered() {
        for (outcome, expected_error) in [
            (
                Outcome::Completed {
                    summary: Some("已改完".to_string()),
                    session_id: Some("sess-9".to_string()),
                },
                false,
            ),
            (
                Outcome::Failed {
                    error: "任务已被取消".to_string(),
                },
                true,
            ),
        ] {
            let backend = FakeBackend::default();
            *backend.steer.borrow_mut() = Some(Ok(SteerReport {
                task_id: "task-1".to_string(),
                text: "继续".to_string(),
                progress: Vec::new(),
                outcome: Some(outcome),
                waited: Duration::from_millis(1200),
            }));
            let server = McpServer::new(backend);
            let reply = call(
                &server,
                "steer_task",
                json!({"task_id": "task-1", "text": "继续"}),
            );
            assert_eq!(
                reply["result"]["isError"],
                json!(expected_error),
                "isError 必须跟随终态：{reply}"
            );
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(text.contains("进度：（无）"), "{text}");
            if expected_error {
                assert!(text.contains("任务失败"), "{text}");
                assert!(text.contains("任务已被取消"), "{text}");
            } else {
                assert!(text.contains("任务已完成"), "{text}");
                assert!(text.contains("摘要：已改完"), "{text}");
            }
        }
    }

    #[test]
    fn steer_task_unknown_task_surfaces_daemon_failure() {
        let backend = FakeBackend::default();
        *backend.steer.borrow_mut() = Some(Ok(SteerReport {
            task_id: "missing-task".to_string(),
            text: "继续".to_string(),
            progress: Vec::new(),
            outcome: Some(Outcome::Failed {
                error: "没有找到任务 missing-task".to_string(),
            }),
            waited: Duration::from_millis(30),
        }));
        let server = McpServer::new(backend);
        let reply = call(
            &server,
            "steer_task",
            json!({"task_id": "missing-task", "text": "继续"}),
        );
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("没有找到任务 missing-task"), "{text}");
    }

    #[test]
    fn steer_task_transport_error_is_tool_error() {
        let backend = FakeBackend::default();
        *backend.steer.borrow_mut() = Some(Err(BridgeError::EmptySteerText));
        let server = McpServer::new(backend);
        let reply = call(
            &server,
            "steer_task",
            json!({"task_id": "task-1", "text": "继续"}),
        );
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("steer 失败"), "{text}");
    }

    #[test]
    fn steer_task_requires_task_id_and_text() {
        let server = McpServer::new(FakeBackend::default());
        for arguments in [json!({}), json!({"task_id": "t"}), json!({"text": "x"})] {
            let reply = call(&server, "steer_task", arguments);
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
        }
    }

    #[test]
    fn task_status_requires_string_id() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "task_status", json!({"task_id": 5}));
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn cancel_task_reports_acknowledgement() {
        let backend = FakeBackend::default();
        *backend.cancel.borrow_mut() = Some(Ok(CancelReport {
            task_id: "task-1".to_string(),
            acknowledgement: Some(StatusReport {
                task_id: "task-1".to_string(),
                percent: None,
                message: None,
                outcome: Some(Outcome::Failed {
                    error: "已被用户取消".to_string(),
                }),
            }),
        }));
        let server = McpServer::new(backend);
        let reply = call(&server, "cancel_task", json!({"task_id": "task-1"}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("已向 daemon 发送取消请求"), "{text}");
        assert!(text.contains("已被用户取消"), "{text}");
    }

    #[test]
    fn cancel_task_without_id_is_invalid_params() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "cancel_task", json!({}));
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn bridge_status_reports_endpoint_details() {
        let server = McpServer::new(FakeBackend::default());
        let reply = call(&server, "bridge_status", json!({}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(reply["result"]["isError"], false);
        assert!(text.contains("daemon 正在运行"), "{text}");
        assert!(text.contains("协议 v1"), "{text}");
    }

    #[test]
    fn bridge_status_failure_is_tool_error() {
        let backend = FakeBackend::default();
        *backend.describe.borrow_mut() = Some(Err(BridgeError::ConfigDirMissing));
        let server = McpServer::new(backend);
        let reply = call(&server, "bridge_status", json!({}));
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("桥接不可用"), "{text}");
    }

    #[test]
    fn oversized_tool_output_is_clamped() {
        let long = "长".repeat(MAX_RESULT_CHARS + 10);
        let clamped = clamp_text(long);
        assert!(clamped.chars().count() <= MAX_RESULT_CHARS + 20);
        assert!(clamped.ends_with("（输出过长，已截断）"));
        // 正常长度的输出原样返回。
        assert_eq!(clamp_text("短".to_string()), "短");
    }

    #[test]
    fn tools_call_params_must_be_objects() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":"nope"}).to_string(),
            )
            .unwrap_or(Value::Null);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);

        let reply = server
            .handle_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"delegate_task","arguments":"nope"}})
                    .to_string(),
            )
            .unwrap_or(Value::Null);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn missing_method_is_invalid_request() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1}"#)
            .unwrap_or(Value::Null);
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn non_object_request_is_invalid_request() {
        let server = McpServer::new(FakeBackend::default());
        let reply = server.handle_line("[1,2,3]").unwrap_or(Value::Null);
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);
    }
}
