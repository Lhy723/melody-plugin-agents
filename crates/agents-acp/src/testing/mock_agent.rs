//! 可脚本化的 Mock ACP Agent。
//!
//! 它跑在**当前进程的一个 tokio 任务**里，通过 `tokio::io::duplex` 与客户端
//! 对接 —— 不 spawn 子进程、不依赖 `CARGO_BIN_EXE_*`，所以测试在
//! macOS / Windows / CI 上行为一致，也不会因为路径或权限问题变成 flaky。
//!
//! 能力（与 docs/05 的测试要求一一对应）：
//! - 正常流式回复（多 chunk 顺序）；
//! - 思考块、工具调用与增量；
//! - `session/request_permission` 反向请求 → 等客户端回传后继续；
//! - `session/fork`（可开关，关掉时回 `-32601` 以触发降级）；
//! - 并发 prompt（steer）：第二路 prompt 立刻单独回，不打断第一路；
//! - `session/cancel`：可配置「听话」或「装死」（后者用来验证 5s 强杀）；
//! - 崩溃：`crash_on_prompt` 直接结束任务，客户端会读到 EOF；
//! - 记录收到过的每一个请求，测试可断言 `_meta.steer`、`mcpServers` 等细节。
//!
//! 生产代码不引用本模块（`#[cfg(any(test, feature = "testing"))]`）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::error::AcpResult;
use crate::rpc::{RpcErrorObject, RpcId, RpcMessage, METHOD_NOT_FOUND};
use crate::transport::{FrameLine, LineReader, LineWriter};

/// 一个工具调用的脚本。
#[derive(Clone, Debug)]
pub struct MockToolCall {
    /// 工具调用 id。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 类别（`read` / `edit` / `execute` …）。
    pub kind: String,
    /// 初始状态。
    pub status: String,
    /// 结束状态（发一条 `tool_call_update`）。
    pub final_status: Option<String>,
}

impl MockToolCall {
    /// 一个「读取文件」工具调用。
    pub fn read(id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: format!("读取 {}", path.into()),
            kind: "read".to_string(),
            status: "pending".to_string(),
            final_status: Some("completed".to_string()),
        }
    }
}

/// Mock 的行为脚本。
#[derive(Clone, Debug)]
pub struct MockBehavior {
    /// `session/new` 返回的会话 id。
    pub session_id: String,
    /// `session/fork` 返回的会话 id。
    pub fork_session_id: String,
    /// 正文分片（按顺序推送）。
    pub chunks: Vec<String>,
    /// 思考分片。
    pub thoughts: Vec<String>,
    /// 工具调用。
    pub tool_calls: Vec<MockToolCall>,
    /// 是否在推完正文后请求一次权限。
    pub ask_permission: bool,
    /// 是否声明支持 `session/fork`。
    pub supports_fork: bool,
    /// 是否声明支持并发 prompt（steer）。
    pub supports_steer: bool,
    /// 是否声明支持 `session/load`（默认 true）。
    pub supports_load_session: bool,
    /// 对任何 `session/load` 都回 -32601（模拟「声明了但恢复失败」）。
    pub reject_load: bool,
    /// 收到 `session/cancel` 时是否老实回 `cancelled`。
    pub honor_cancel: bool,
    /// 收到 prompt 直接退出（模拟崩溃）。
    pub crash_on_prompt: bool,
    /// 收到 prompt 后永不响应（用来验证取消宽限期强杀）。
    pub hang_after_prompt: bool,
    /// 收到 prompt 直接回错误。
    pub prompt_error: Option<(i64, String)>,
    /// 每个分片之间插入的延迟（默认 0，避免测试变慢）。
    pub chunk_delay: Duration,
    /// 忽略 `session/load` 的 `_meta.externalPath`（模拟「不支持外部 transcript」）。
    pub reject_external_load: bool,
    /// 在正文之前依次发出的反向请求（`fs/read_text_file`、`terminal/create` 等）。
    /// 每一条都会等到客户端响应后才继续 —— 这正是要验证的往返。
    pub reverse_calls: Vec<(String, Value)>,
}

impl Default for MockBehavior {
    fn default() -> Self {
        Self {
            session_id: "mock-session-1".to_string(),
            fork_session_id: "mock-fork-1".to_string(),
            chunks: vec!["你好".to_string(), "，我是 Mock。".to_string()],
            thoughts: vec!["先想一想".to_string()],
            tool_calls: Vec::new(),
            ask_permission: false,
            supports_fork: false,
            supports_steer: false,
            supports_load_session: true,
            reject_load: false,
            honor_cancel: true,
            crash_on_prompt: false,
            hang_after_prompt: false,
            prompt_error: None,
            chunk_delay: Duration::ZERO,
            reject_external_load: false,
            reverse_calls: Vec::new(),
        }
    }
}

impl MockBehavior {
    /// 只回一段简单文本。
    pub fn simple() -> Self {
        Self::default()
    }

    /// 带权限请求。
    pub fn with_permission(mut self) -> Self {
        self.ask_permission = true;
        self
    }

    /// 声明支持 fork / steer。
    pub fn with_extensions(mut self) -> Self {
        self.supports_fork = true;
        self.supports_steer = true;
        self
    }
}

/// 记录下来的请求。
#[derive(Clone, Debug)]
pub struct MockRequest {
    /// 方法名。
    pub method: String,
    /// 参数。
    pub params: Value,
    /// 是否带 id（请求 vs 通知）。
    pub is_request: bool,
}

/// 启动后的 Mock 会话：持有客户端侧的读写端与后台任务。
pub struct MockSession {
    client_reader: Option<Box<dyn AsyncRead + Send + Unpin>>,
    client_writer: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    /// 后台任务句柄（测试结束可以 abort）。
    pub handle: tokio::task::JoinHandle<AcpResult<()>>,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    permission_replies: mpsc::UnboundedReceiver<Value>,
    reverse_responses: Arc<Mutex<Vec<(String, Value)>>>,
}

impl MockSession {
    /// 启动一个 Mock Agent，返回客户端侧的两个端。
    pub fn start(behavior: MockBehavior) -> Self {
        let (client_end, agent_end) = tokio::io::duplex(256 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_end);
        let (agent_reader, agent_writer) = tokio::io::split(agent_end);

        let requests = Arc::new(Mutex::new(Vec::new()));
        let reverse_responses = Arc::new(Mutex::new(Vec::new()));
        let (reply_sender, permission_replies) = mpsc::unbounded_channel();
        let recorded = Arc::clone(&requests);
        let recorded_reverse = Arc::clone(&reverse_responses);
        let handle = tokio::spawn(async move {
            run(
                behavior,
                agent_reader,
                agent_writer,
                recorded,
                recorded_reverse,
                reply_sender,
            )
            .await
        });

        Self {
            client_reader: Some(Box::new(client_reader)),
            client_writer: Some(Box::new(client_writer)),
            handle,
            requests,
            permission_replies,
            reverse_responses,
        }
    }

    /// 取走交给 `AcpClient::spawn_with_stdio` 的读写端（只能取一次）。
    pub fn take_stdio(
        &mut self,
    ) -> Option<(
        Box<dyn AsyncRead + Send + Unpin>,
        Box<dyn AsyncWrite + Send + Unpin>,
    )> {
        let reader = self.client_reader.take()?;
        let writer = self.client_writer.take()?;
        Some((reader, writer))
    }

    /// 收到过的请求快照。
    pub fn requests(&self) -> Vec<MockRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 按方法名筛请求。
    pub fn requests_of(&self, method: &str) -> Vec<MockRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == method)
            .collect()
    }

    /// 取一次 Mock 自动回传的审批结论（验证「回传后继续」）。
    pub fn take_permission_reply(&mut self) -> Option<Value> {
        self.permission_replies.try_recv().ok()
    }

    /// 反向请求收到过的响应（方法名 + 原始响应 JSON）。
    pub fn reverse_responses(&self) -> Vec<(String, Value)> {
        self.reverse_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 按方法名取一次反向请求的响应。
    pub fn reverse_response_of(&self, method: &str) -> Option<Value> {
        self.reverse_responses()
            .into_iter()
            .find(|(recorded, _)| recorded == method)
            .map(|(_, value)| value)
    }
}

// ── 状态机 ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    Text(String),
    Thought(String),
    ToolCall(MockToolCall),
    Permission,
    Reverse { method: String, params: Value },
}

/// 一个等待客户端响应的反向请求。
enum PendingReverse {
    Permission,
    Call { method: String },
}

struct MockState {
    behavior: MockBehavior,
    steps: VecDeque<Step>,
    prompt_id: Option<RpcId>,
    pending: std::collections::HashMap<RpcId, PendingReverse>,
    reverse_counter: u32,
    steer_count: u32,
}

async fn run(
    behavior: MockBehavior,
    agent_reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    agent_writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    reverse_responses: Arc<Mutex<Vec<(String, Value)>>>,
    permission_replies: mpsc::UnboundedSender<Value>,
) -> AcpResult<()> {
    let mut reader = LineReader::new(Box::new(agent_reader));
    let mut writer = LineWriter::new(Box::new(agent_writer));
    let mut state = MockState {
        behavior,
        steps: VecDeque::new(),
        prompt_id: None,
        pending: std::collections::HashMap::new(),
        reverse_counter: 0,
        steer_count: 0,
    };

    loop {
        let line = match reader.read_line().await? {
            FrameLine::Line(line) => line,
            FrameLine::Eof => return Ok(()),
        };
        let frame = RpcMessage::parse_line(&line)?;
        match frame {
            RpcMessage::Request { id, method, params } => {
                requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(MockRequest {
                        method: method.clone(),
                        params: params.clone().unwrap_or(Value::Null),
                        is_request: true,
                    });
                let keep_going = handle_request(
                    &mut state,
                    &mut writer,
                    id,
                    &method,
                    params.unwrap_or(Value::Null),
                )
                .await?;
                if !keep_going {
                    return Ok(());
                }
            }
            RpcMessage::Notification { method, params } => {
                requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(MockRequest {
                        method: method.clone(),
                        params: params.clone().unwrap_or(Value::Null),
                        is_request: false,
                    });
                if method == "session/cancel" && state.behavior.honor_cancel {
                    let prompt = state.prompt_id.take();
                    state.steps.clear();
                    if let Some(prompt) = prompt {
                        write_frame(
                            &mut writer,
                            &RpcMessage::success(prompt, json!({ "stopReason": "cancelled" })),
                        )
                        .await?;
                    }
                }
            }
            RpcMessage::Response { id, result, error } => {
                match state.pending.remove(&id) {
                    Some(PendingReverse::Permission) => {
                        let _ = permission_replies.send(result.clone().unwrap_or(Value::Null));
                        drive(&mut state, &mut writer).await?;
                    }
                    Some(PendingReverse::Call { method }) => {
                        // 连错误响应一起记下来：越权拒绝就是靠它断言。
                        reverse_responses
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((method, json!({ "result": result, "error": error })));
                        drive(&mut state, &mut writer).await?;
                    }
                    None => {}
                }
            }
        }
    }
}

/// 处理一个请求。返回 `false` 表示 Mock 主动「崩溃」，调用方应立即退出循环。
async fn handle_request(
    state: &mut MockState,
    writer: &mut LineWriter,
    id: RpcId,
    method: &str,
    params: Value,
) -> AcpResult<bool> {
    // 崩溃模拟放在最外层：不写任何响应，直接让读写端随任务结束一起关闭。
    if method == "session/prompt" && state.behavior.crash_on_prompt {
        return Ok(false);
    }
    handle_request_inner(state, writer, id, method, params).await?;
    Ok(true)
}

async fn handle_request_inner(
    state: &mut MockState,
    writer: &mut LineWriter,
    id: RpcId,
    method: &str,
    params: Value,
) -> AcpResult<()> {
    match method {
        "initialize" => {
            let capabilities = json!({
                "loadSession": state.behavior.supports_load_session,
                "promptCapabilities": { "image": true, "audio": false, "embeddedContext": true },
                "mcpCapabilities": { "http": true, "sse": false },
                "fork": state.behavior.supports_fork,
                "steer": state.behavior.supports_steer,
            });
            write_frame(
                writer,
                &RpcMessage::success(
                    id,
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": capabilities,
                        "agentInfo": { "name": "mock-agent", "version": "0.1.0" },
                    }),
                ),
            )
            .await
        }
        "session/new" => {
            write_frame(
                writer,
                &RpcMessage::success(
                    id,
                    json!({
                        "sessionId": state.behavior.session_id,
                        "models": {
                            "currentModelId": "mock-model",
                            "availableModels": [
                                { "modelId": "mock-model", "name": "Mock 模型" }
                            ]
                        },
                        "modes": {
                            "currentModeId": "code",
                            "availableModes": [
                                { "id": "code", "name": "编码" },
                                { "id": "ask", "name": "问答" }
                            ]
                        }
                    }),
                ),
            )
            .await
        }
        "session/load" => {
            if state.behavior.reject_load {
                return write_frame(
                    writer,
                    &RpcMessage::failure(
                        id,
                        RpcErrorObject::new(METHOD_NOT_FOUND, "不支持 session/load"),
                    ),
                )
                .await;
            }
            if state.behavior.reject_external_load
                && params
                    .get("_meta")
                    .and_then(|meta| meta.get("externalPath"))
                    .is_some()
            {
                return write_frame(
                    writer,
                    &RpcMessage::failure(id, RpcErrorObject::new(-32602, "不支持外部 transcript")),
                )
                .await;
            }
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or(&state.behavior.session_id)
                .to_string();
            write_frame(
                writer,
                &RpcMessage::success(id, json!({ "sessionId": session_id })),
            )
            .await
        }
        "session/set_model" | "session/set_mode" => {
            write_frame(writer, &RpcMessage::success(id, Value::Null)).await
        }
        "session/fork" => {
            if state.behavior.supports_fork {
                write_frame(
                    writer,
                    &RpcMessage::success(
                        id,
                        json!({ "sessionId": state.behavior.fork_session_id }),
                    ),
                )
                .await
            } else {
                write_frame(
                    writer,
                    &RpcMessage::failure(
                        id,
                        RpcErrorObject::new(METHOD_NOT_FOUND, "不支持 session/fork"),
                    ),
                )
                .await
            }
        }
        "session/prompt" => {
            if let Some((code, message)) = &state.behavior.prompt_error {
                return write_frame(
                    writer,
                    &RpcMessage::failure(id, RpcErrorObject::new(*code, message.clone())),
                )
                .await;
            }
            let is_steer = params
                .get("_meta")
                .and_then(|meta| meta.get("steer"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_steer {
                // 插话立刻得到自己的回复，不影响正在进行的回合。
                state.steer_count += 1;
                write_frame(
                    writer,
                    &RpcMessage::notification(
                        "session/update",
                        Some(json!({
                            "sessionId": state.behavior.session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "（已插话）" }
                            }
                        })),
                    ),
                )
                .await?;
                return write_frame(
                    writer,
                    &RpcMessage::success(id, json!({ "stopReason": "end_turn" })),
                )
                .await;
            }
            if state.behavior.hang_after_prompt {
                // 记下 id 但永不回 —— 用来验证取消宽限期后的强杀。
                state.prompt_id = Some(id);
                return Ok(());
            }
            if state.prompt_id.is_some() {
                return write_frame(
                    writer,
                    &RpcMessage::failure(id, RpcErrorObject::new(-32600, "已有回合在运行")),
                )
                .await;
            }

            state.steps.clear();
            for (method, params) in &state.behavior.reverse_calls {
                state.steps.push_back(Step::Reverse {
                    method: method.clone(),
                    params: params.clone(),
                });
            }
            for thought in &state.behavior.thoughts {
                state.steps.push_back(Step::Thought(thought.clone()));
            }
            for chunk in &state.behavior.chunks {
                state.steps.push_back(Step::Text(chunk.clone()));
            }
            for tool in &state.behavior.tool_calls {
                state.steps.push_back(Step::ToolCall(tool.clone()));
            }
            if state.behavior.ask_permission {
                state.steps.push_back(Step::Permission);
            }
            state.prompt_id = Some(id);
            drive(state, writer).await
        }
        // 其他方法：Mock 不该收到（客户端只会发上面这些）。
        _ => {
            write_frame(
                writer,
                &RpcMessage::failure(
                    id,
                    RpcErrorObject::new(METHOD_NOT_FOUND, format!("Mock 不支持 `{method}`")),
                ),
            )
            .await
        }
    }
}

/// 推进脚本：直到需要外部输入（权限）或脚本结束。
async fn drive(state: &mut MockState, writer: &mut LineWriter) -> AcpResult<()> {
    while let Some(step) = state.steps.pop_front() {
        if !state.behavior.chunk_delay.is_zero() {
            tokio::time::sleep(state.behavior.chunk_delay).await;
        }
        match step {
            Step::Text(text) => {
                write_frame(
                    writer,
                    &RpcMessage::notification(
                        "session/update",
                        Some(json!({
                            "sessionId": state.behavior.session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": text }
                            }
                        })),
                    ),
                )
                .await?;
            }
            Step::Thought(text) => {
                write_frame(
                    writer,
                    &RpcMessage::notification(
                        "session/update",
                        Some(json!({
                            "sessionId": state.behavior.session_id,
                            "update": {
                                "sessionUpdate": "agent_thought_chunk",
                                "content": { "type": "text", "text": text }
                            }
                        })),
                    ),
                )
                .await?;
            }
            Step::ToolCall(tool) => {
                write_frame(
                    writer,
                    &RpcMessage::notification(
                        "session/update",
                        Some(json!({
                            "sessionId": state.behavior.session_id,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": tool.id,
                                "title": tool.title,
                                "kind": tool.kind,
                                "status": tool.status,
                            }
                        })),
                    ),
                )
                .await?;
                if let Some(final_status) = tool.final_status {
                    write_frame(
                        writer,
                        &RpcMessage::notification(
                            "session/update",
                            Some(json!({
                                "sessionId": state.behavior.session_id,
                                "update": {
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": tool.id,
                                    "status": final_status,
                                }
                            })),
                        ),
                    )
                    .await?;
                }
            }
            Step::Reverse { method, params } => {
                // 任意反向请求：发出去后暂停脚本，等客户端的响应再继续。
                state.reverse_counter += 1;
                let request_id = RpcId::Text(format!("rev-{}", state.reverse_counter));
                state.pending.insert(
                    request_id.clone(),
                    PendingReverse::Call {
                        method: method.clone(),
                    },
                );
                write_frame(
                    writer,
                    &RpcMessage::request(request_id, method, Some(params)),
                )
                .await?;
                return Ok(());
            }
            Step::Permission => {
                // Mock 自己发反向请求，id 用字符串，顺便验证客户端对非数字 id 的处理。
                let request_id = RpcId::Text(format!("perm-{}", state.steer_count + 1));
                state
                    .pending
                    .insert(request_id.clone(), PendingReverse::Permission);
                write_frame(
                    writer,
                    &RpcMessage::request(
                        request_id,
                        "session/request_permission",
                        Some(json!({
                            "sessionId": state.behavior.session_id,
                            "toolCall": {
                                "toolCallId": "tool-perm-1",
                                "title": "写入 src/main.rs",
                                "kind": "edit",
                                "status": "pending",
                            },
                            "options": [
                                { "optionId": "allow-once", "name": "允许一次", "kind": "allow_once" },
                                { "optionId": "allow-always", "name": "总是允许", "kind": "allow_always" },
                                { "optionId": "reject-once", "name": "拒绝", "kind": "reject_once" }
                            ]
                        })),
                    ),
                )
                .await?;
                return Ok(());
            }
        }
    }

    // 脚本走完：回填 prompt 响应。
    if let Some(prompt) = state.prompt_id.take() {
        write_frame(
            writer,
            &RpcMessage::success(
                prompt,
                json!({
                    "stopReason": "end_turn",
                    "usage": { "inputTokens": 12, "outputTokens": 34 }
                }),
            ),
        )
        .await?;
    }
    Ok(())
}

async fn write_frame(writer: &mut LineWriter, frame: &RpcMessage) -> AcpResult<()> {
    writer.write_line(&frame.to_line()?).await
}
