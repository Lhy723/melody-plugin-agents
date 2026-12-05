//! 20+ 本地会话历史解析器的共享引擎。
//!
//! 每个 Agent 的磁盘格式都不一样，但归纳下来只有 **9 种形态族**：
//!
//! | 形态 | 代表 | 关键特征 |
//! | :--- | :--- | :--- |
//! | `ClaudeCodeJsonl` | Claude Code | `projects/<slug>/<uuid>.jsonl`，`type` + `message.content` 块 |
//! | `CodexJsonl` | Codex CLI | `sessions/YYYY/MM/DD/rollout-*.jsonl`，`payload` 包裹 |
//! | `GeminiJson` | Gemini CLI / Qwen Code | `{messages:[{type,content,thoughts,toolCalls}]}` |
//! | `AnthropicJson` | Cline / Roo / Cursor | 消息数组，`content` 是 Anthropic content blocks |
//! | `OpenCodeParts` | OpenCode | 一条消息一个文件，正文在 `parts`（或相邻 part 目录） |
//! | `AiderMarkdown` | Aider | `#### ` 分隔用户输入 |
//! | `JsonlChat` | Goose / Kimi / 其余 CLI | 一行一条 `{role, content}` |
//! | `JsonEnvelope` | Crush / Amp / Kiro / Qoder / Grok | 顶层对象，消息在 `messages` / `requests` 等字段 |
//! | `GenericJson` | 兜底 | 上面都不匹配时，递归找「像消息」的对象 |
//!
//! 形态族是**解析策略**，不是「把 20 个 Agent 塞进一个函数」：每个 Agent 在
//! `src/parsers/<family>.rs` 里有自己的 `TranscriptParser` 实现、自己的根目录、
//! 扩展名与专属字段映射（例如 Codex 的 `reasoning.summary`、Gemini 的
//! `thoughts[].description`、OpenCode 的 `state.output`）。
//!
//! # 容错策略
//!
//! - 单行 JSON 坏 → `skipped_lines += 1`，继续解析下一行；
//! - 单条消息形态不认识 → 跳过该条，不整体失败；
//! - 整个文件不是合法 JSON → 返回 `AcpError::Transcript`（这是文件级错误，
//!   调用方记「源格式不兼容」并继续扫下一个文件）；
//! - 单文件读取上限 [`ParserConfig::max_bytes`]（默认 32 MiB），超限截断并把
//!   剩余部分按「跳过」计数，避免一个 10 GB 日志把 daemon 拖死。

mod aider;
mod anthropic;
mod claude_code;
mod codex;
mod gemini_family;
mod goose;
mod json_family;
mod jsonl_family;
mod opencode;

use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::{AcpError, AcpResult};
use crate::transcript::{
    compact_json, file_mtime_ms, scan_files, truncate_chars, Transcript, TranscriptMessage,
    TranscriptParser, TranscriptRole, TranscriptToolCall,
};

pub use aider::AiderParser;
pub use anthropic::{ClineParser, CursorParser, RooParser};
pub use claude_code::ClaudeCodeParser;
pub use codex::CodexParser;
pub use gemini_family::{GeminiParser, QwenParser};
pub use goose::GooseParser;
pub use json_family::{
    AmpParser, AntigravityParser, CrushParser, GrokParser, KiroParser, QoderParser,
};
pub use jsonl_family::{
    CommandCodeParser, CopilotParser, DroidParser, HermesParser, KimiParser, MinimaxParser,
    OpenClawParser, PiParser, TraeParser, ZcodeParser,
};
pub use opencode::OpenCodeParser;

/// 解析策略（形态族）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    /// Claude Code 的 `projects/*.jsonl`。
    ClaudeCodeJsonl,
    /// Codex 的 `sessions/**/rollout-*.jsonl`。
    CodexJsonl,
    /// Gemini CLI 系（`messages` + `thoughts` + `toolCalls`）。
    GeminiJson,
    /// Anthropic content blocks 数组（Cline / Roo / Cursor）。
    AnthropicJson,
    /// OpenCode 的「一条消息一个文件 + parts」。
    OpenCodeParts,
    /// Aider 的 Markdown 历史。
    AiderMarkdown,
    /// 通用 JSONL（一行一条消息）。
    JsonlChat,
    /// Goose 的 JSONL（`created` 秒级时间戳 + 跨消息工具结果）。
    GooseJsonl,
    /// 通用 JSON 信封（消息藏在 `messages` / `history` / `requests` 等字段）。
    JsonEnvelope,
}

/// 一个 Agent 解析器的静态配置。
#[derive(Clone, Debug)]
pub struct ParserConfig {
    /// Agent id。
    pub agent_id: &'static str,
    /// 展示名。
    pub display_name: &'static str,
    /// 扫描根目录。
    pub roots: Vec<PathBuf>,
    /// 文件扩展名（含点）。
    pub extensions: Vec<&'static str>,
    /// 形态族。
    pub flavor: Flavor,
    /// 扫描深度上限。
    pub max_depth: usize,
    /// 单文件读取字节上限。
    pub max_bytes: u64,
    /// 额外直接纳入的单个文件（例如 Aider 的 `~/.aider.chat.history.md`）。
    pub single_files: Vec<PathBuf>,
    /// 标题兜底是否用文件所在目录名（OpenCode 这类「一条消息一个文件」的用）。
    pub title_from_parent: bool,
}

impl ParserConfig {
    /// 用最小字段构造，其余取默认值。
    pub fn new(
        agent_id: &'static str,
        display_name: &'static str,
        roots: Vec<PathBuf>,
        extensions: Vec<&'static str>,
        flavor: Flavor,
    ) -> Self {
        Self {
            agent_id,
            display_name,
            roots,
            extensions,
            flavor,
            max_depth: 6,
            max_bytes: 32 * 1024 * 1024,
            single_files: Vec::new(),
            title_from_parent: false,
        }
    }
}

/// 由 [`ParserConfig`] 驱动的通用实现。
///
/// 每个 Agent 的公开类型（`ClaudeCodeParser` 等）都只是它的薄包装：配置不同、
/// `parse_reader` 里的专属字段映射不同。这样「加一个 Agent」= 加一份配置 +
/// 一个 fixture，而不是复制一份 300 行的读文件代码。
pub struct LayoutParser {
    config: ParserConfig,
}

impl LayoutParser {
    /// 构造。
    pub fn new(config: ParserConfig) -> Self {
        Self { config }
    }

    /// 配置（测试要断言根目录/扩展名）。
    pub fn config(&self) -> &ParserConfig {
        &self.config
    }
}

impl TranscriptParser for LayoutParser {
    fn agent_id(&self) -> &'static str {
        self.config.agent_id
    }

    fn display_name(&self) -> &'static str {
        self.config.display_name
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.config
            .roots
            .iter()
            .filter(|path| path.exists())
            .cloned()
            .collect()
    }

    fn raw_roots(&self) -> Vec<PathBuf> {
        self.config.roots.clone()
    }

    fn extensions(&self) -> Vec<&'static str> {
        self.config.extensions.clone()
    }

    fn max_depth(&self) -> usize {
        self.config.max_depth
    }

    fn discover(&self, roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut found = scan_files(roots, &self.config.extensions, self.config.max_depth);
        for path in &self.config.single_files {
            if path.is_file() && !found.contains(path) {
                found.push(path.clone());
            }
        }
        found.sort();
        found
    }

    fn parse_reader(&self, reader: &mut dyn BufRead, source: &Path) -> AcpResult<Transcript> {
        let mut transcript = Transcript::new(self.config.agent_id, source);
        match self.config.flavor {
            Flavor::ClaudeCodeJsonl => {
                claude_code::parse(reader, &mut transcript, self.config.max_bytes)?
            }
            Flavor::CodexJsonl => codex::parse(reader, &mut transcript, self.config.max_bytes)?,
            Flavor::GeminiJson => {
                gemini_family::parse(reader, &mut transcript, self.config.max_bytes)?
            }
            Flavor::AnthropicJson => {
                anthropic::parse(reader, &mut transcript, self.config.max_bytes)?
            }
            Flavor::OpenCodeParts => {
                opencode::parse(reader, &mut transcript, self.config.max_bytes)?
            }
            Flavor::AiderMarkdown => aider::parse(reader, &mut transcript)?,
            Flavor::JsonlChat => parse_jsonl_chat(reader, &mut transcript),
            Flavor::GooseJsonl => goose::parse(reader, &mut transcript, self.config.max_bytes)?,
            Flavor::JsonEnvelope => {
                parse_json_envelope(reader, &mut transcript, self.config.max_bytes)?
            }
        }
        if self.config.title_from_parent && transcript.title.trim().is_empty() {
            if let Some(parent) = source.parent().and_then(Path::file_name) {
                transcript.title = format!("会话 {}", parent.to_string_lossy());
            }
        }
        if transcript.updated_at.is_none() {
            transcript.updated_at = file_mtime_ms(source);
        }
        transcript.finish();
        Ok(transcript)
    }

    fn parse_file(&self, path: &Path) -> AcpResult<Transcript> {
        if self.config.flavor == Flavor::OpenCodeParts {
            return opencode::parse_file(path);
        }
        let file = std::fs::File::open(path).map_err(|error| AcpError::Transcript {
            source_path: path.to_path_buf(),
            detail: format!("无法打开文件：{error}"),
        })?;
        let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
        let mut transcript = self.parse_reader(&mut reader, path)?;
        transcript.updated_at = file_mtime_ms(path).or(transcript.updated_at);
        transcript.finish();
        Ok(transcript)
    }
}

/// 所有内置解析器（顺序与 [`crate::registry`] 的预设顺序一致）。
///
/// 测试会断言：数量 ≥20、`agent_id` 唯一、每个 id 都能在注册表里找到同名预设。
pub fn all_parsers() -> Vec<Box<dyn TranscriptParser>> {
    vec![
        Box::new(ClaudeCodeParser::new()),
        Box::new(CodexParser::new()),
        Box::new(GeminiParser::new()),
        Box::new(QwenParser::new()),
        Box::new(AntigravityParser::new()),
        Box::new(ClineParser::new()),
        Box::new(RooParser::new()),
        Box::new(CursorParser::new()),
        Box::new(OpenCodeParser::new()),
        Box::new(AiderParser::new()),
        Box::new(GooseParser::new()),
        Box::new(CopilotParser::new()),
        Box::new(DroidParser::new()),
        Box::new(TraeParser::new()),
        Box::new(ZcodeParser::new()),
        Box::new(MinimaxParser::new()),
        Box::new(HermesParser::new()),
        Box::new(PiParser::new()),
        Box::new(KimiParser::new()),
        Box::new(OpenClawParser::new()),
        Box::new(CommandCodeParser::new()),
        Box::new(KiroParser::new()),
        Box::new(QoderParser::new()),
        Box::new(GrokParser::new()),
        Box::new(CrushParser::new()),
        Box::new(AmpParser::new()),
    ]
}

/// 按 agent id 找解析器。
pub fn parser_for(agent_id: &str) -> Option<Box<dyn TranscriptParser>> {
    all_parsers()
        .into_iter()
        .find(|parser| parser.agent_id().eq_ignore_ascii_case(agent_id))
}

// ── 通用形态族的实现 ───────────────────────────────────────────────────────

/// 通用 JSONL：一行一条消息。
fn parse_jsonl_chat(reader: &mut dyn BufRead, transcript: &mut Transcript) {
    let mut pending: Vec<(Option<String>, Value)> = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                transcript.skipped_lines += 1;
                break;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => match message_from_value(&value) {
                Some(extracted) => {
                    pending.extend(extracted.tool_results);
                    if !extracted.message.is_empty() {
                        transcript.messages.push(extracted.message);
                    }
                }
                None => transcript.skipped_lines += 1,
            },
            Err(_) => transcript.skipped_lines += 1,
        }
    }
    link_tool_results(&mut transcript.messages, pending);
}

/// 通用 JSON 信封：顶层对象里找消息数组，或顶层数组本身就是消息列表。
fn parse_json_envelope(
    reader: &mut dyn BufRead,
    transcript: &mut Transcript,
    max_bytes: u64,
) -> AcpResult<()> {
    let value = read_json_document(reader, transcript, max_bytes)?;
    let mut pending: Vec<(Option<String>, Value)> = Vec::new();
    absorb_envelope(&value, transcript, &mut pending);
    link_tool_results(&mut transcript.messages, pending);
    Ok(())
}

fn absorb_envelope(
    value: &Value,
    transcript: &mut Transcript,
    pending: &mut Vec<(Option<String>, Value)>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                absorb_envelope_item(item, transcript, pending);
            }
        }
        Value::Object(object) => {
            if let Some(title) = explicit_title(object) {
                transcript.title = title;
            }
            // 常见信封字段，按优先级尝试；全部缺失时把对象本身当一条消息。
            const FIELDS: [&str; 7] = [
                "messages",
                "messages_history",
                "history",
                "conversation",
                "requests",
                "turns",
                "items",
            ];
            let mut found = false;
            for field in FIELDS {
                if let Some(items) = object.get(field).and_then(Value::as_array) {
                    found = true;
                    for item in items {
                        absorb_envelope_item(item, transcript, pending);
                    }
                    break;
                }
            }
            if !found {
                if let Some(payload) = object.get("payload").and_then(Value::as_object) {
                    if let Some(items) = payload.get("messages").and_then(Value::as_array) {
                        for item in items {
                            absorb_envelope_item(item, transcript, pending);
                        }
                        return;
                    }
                }
                absorb_envelope_item(value, transcript, pending);
            }
        }
        _ => {}
    }
}

/// 信封里的一条：既可能是单条消息，也可能是 VS Code/Cursor 的
/// `{ message: { text }, response: [{ value }] }` 问答对。
fn absorb_envelope_item(
    item: &Value,
    transcript: &mut Transcript,
    pending: &mut Vec<(Option<String>, Value)>,
) {
    let Some(object) = item.as_object() else {
        return;
    };
    // Cursor / VS Code chatSession：requests[i] = { message:{text, timestamp}, response:[{value}] }
    let is_request_pair = object.contains_key("response") && object.contains_key("message");
    if is_request_pair {
        let timestamp = object
            .get("timestamp")
            .or_else(|| {
                object
                    .get("message")
                    .and_then(|message| message.get("timestamp"))
            })
            .and_then(parse_timestamp);
        let user_text = object
            .get("message")
            .and_then(|message| message.get("text").or_else(|| message.get("content")))
            .map(text_of)
            .unwrap_or_default();
        if !user_text.trim().is_empty() {
            let mut message = TranscriptMessage::text(TranscriptRole::User, user_text);
            message.created_at = timestamp;
            transcript.messages.push(message);
        }
        if let Some(responses) = object.get("response").and_then(Value::as_array) {
            let mut parts = Parts::default();
            for response in responses {
                match response {
                    Value::Object(response) => {
                        if let Some(value) = response.get("value") {
                            absorb_content(value, &mut parts);
                        }
                    }
                    other => absorb_content(other, &mut parts),
                }
            }
            let (mut message, results) = parts.into_message(TranscriptRole::Assistant);
            pending.extend(results);
            message.created_at = timestamp.map(|value| value.saturating_add(1));
            if !message.is_empty() {
                transcript.messages.push(message);
            }
        }
        return;
    }
    if let Some(extracted) = message_from_value(item) {
        pending.extend(extracted.tool_results);
        if !extracted.message.is_empty() {
            transcript.messages.push(extracted.message);
        }
    }
}

fn explicit_title(object: &Map<String, Value>) -> Option<String> {
    for field in ["title", "name", "summary", "session_name"] {
        if let Some(text) = object.get(field).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() && trimmed.len() <= 200 {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

// ── 通用抽取 ───────────────────────────────────────────────────────────────

/// 解析过程中的中间状态：正文 / 思考 / 工具调用 / **未配对**的工具结果。
#[derive(Default)]
pub(crate) struct Parts {
    text: String,
    thinking: String,
    tools: Vec<TranscriptToolCall>,
    tool_results: Vec<(Option<String>, Value)>,
}

impl Parts {
    /// 转成消息，并把「本消息里找不到对应工具调用」的结果交回调用方，
    /// 由它跨消息配对（Claude / Cline 的工具结果都在下一条用户消息里）。
    pub(crate) fn into_message(
        self,
        role: TranscriptRole,
    ) -> (TranscriptMessage, Vec<(Option<String>, Value)>) {
        (
            TranscriptMessage {
                role,
                content: self.text,
                thinking: self.thinking,
                tool_calls: self.tools,
                created_at: None,
            },
            self.tool_results,
        )
    }
}

impl Parts {
    pub(crate) fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(text);
    }

    pub(crate) fn push_thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.thinking.is_empty() {
            self.thinking.push('\n');
        }
        self.thinking.push_str(text);
    }

    pub(crate) fn push_tool(&mut self, tool: TranscriptToolCall) {
        self.tools.push(tool);
    }

    pub(crate) fn attach_output(&mut self, call_id: Option<&str>, output: Value) {
        let target = match call_id {
            Some(call_id) => self
                .tools
                .iter_mut()
                .rev()
                .find(|tool| tool.call_id.as_deref() == Some(call_id)),
            None => self.tools.last_mut(),
        };
        match target {
            Some(target) => {
                target.status = Some("completed".to_string());
                target.output = Some(output);
            }
            // 本消息里没有对应的 tool_use：交给调用方跨消息配对。
            None => self
                .tool_results
                .push((call_id.map(str::to_string), output)),
        }
    }
}

/// 从任意 JSON 值抽取「正文 / 思考 / 工具调用」。
pub(crate) fn absorb_content(value: &Value, parts: &mut Parts) {
    match value {
        Value::Null => {}
        Value::String(text) => parts.push_text(text),
        Value::Array(items) => {
            for item in items {
                absorb_content(item, parts);
            }
        }
        Value::Object(object) => absorb_object(object, parts),
        Value::Bool(_) | Value::Number(_) => {}
    }
}

fn absorb_object(object: &Map<String, Value>, parts: &mut Parts) {
    let kind = string_field(object, &["type", "kind", "role"]).unwrap_or_default();
    match kind.as_str() {
        "text" | "input_text" | "output_text" | "markdown" | "message" => {
            if let Some(text) = string_field(object, &["text", "content", "value"]) {
                parts.push_text(&text);
            }
        }
        "thinking" | "reasoning" | "thought" | "analysis" | "summary" | "summary_text" => {
            let text = string_field(object, &["thinking", "text", "reasoning", "content"])
                .or_else(|| {
                    object
                        .get("summary")
                        .and_then(Value::as_array)
                        .map(|items| join_text_items(items))
                })
                .unwrap_or_default();
            parts.push_thinking(&text);
        }
        "tool_use" | "tool_call" | "function_call" | "tool" | "custom_tool_call" => {
            parts.push_tool(tool_from_object(object));
        }
        "tool_result" | "function_call_output" | "tool_response" | "custom_tool_call_output" => {
            let output = object
                .get("content")
                .or_else(|| object.get("output"))
                .or_else(|| object.get("result"))
                .cloned()
                .unwrap_or(Value::Null);
            let call_id = string_field(object, &["tool_use_id", "toolUseId", "call_id", "callId"]);
            parts.attach_output(call_id.as_deref(), output);
        }
        "image" | "image_url" | "step-start" | "step-finish" | "snapshot" | "patch" | "file" => {}
        "" => {
            // 无 type：先看 text / thinking，再递归 content。
            if let Some(thinking) =
                string_field(object, &["thinking", "reasoning"]).filter(|text| !text.is_empty())
            {
                parts.push_thinking(&thinking);
            } else if let Some(text) =
                string_field(object, &["text"]).filter(|text| !text.is_empty())
            {
                parts.push_text(&text);
            } else if let Some(content) = object.get("content") {
                absorb_content(content, parts);
            }
        }
        _ => {
            // 未知 type：尽量从 text/content 里捞正文（未知块不能拖垮整条消息）。
            if let Some(text) = string_field(object, &["text"]).filter(|text| !text.is_empty()) {
                parts.push_text(&text);
            } else if let Some(content) = object.get("content") {
                absorb_content(content, parts);
            }
        }
    }
}

fn join_text_items(items: &[Value]) -> String {
    let mut text = String::new();
    for item in items {
        let piece = match item {
            Value::String(value) => value.clone(),
            Value::Object(object) => string_field(object, &["text", "value"]).unwrap_or_default(),
            _ => String::new(),
        };
        if piece.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&piece);
    }
    text
}

pub(crate) fn tool_call_id(object: &Map<String, Value>) -> Option<String> {
    string_field(
        object,
        &["id", "tool_use_id", "toolCallId", "call_id", "callId"],
    )
    .filter(|value| !value.trim().is_empty())
}

pub(crate) fn tool_from_object(object: &Map<String, Value>) -> TranscriptToolCall {
    // `tool` 是 OpenCode part 的字段名；`function.name` 是 OpenAI tool_calls 的嵌套形态。
    let name = string_field(object, &["name", "tool_name", "toolName", "tool"])
        .or_else(|| {
            object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| string_field(function, &["name"]))
        })
        .unwrap_or_else(|| "unknown".to_string());

    let nested_function = object.get("function").and_then(Value::as_object);
    let input = object
        .get("input")
        .or_else(|| object.get("arguments"))
        .or_else(|| object.get("args"))
        .or_else(|| object.get("parameters"))
        // OpenAI 的 `tool_calls[i].function.arguments` 是 JSON 字符串。
        .or_else(|| nested_function.and_then(|function| function.get("arguments")))
        .map(|value| match value {
            // 有的格式把参数存成 JSON 字符串。
            Value::String(text) => {
                serde_json::from_str::<Value>(text).unwrap_or_else(|_| value.clone())
            }
            other => other.clone(),
        })
        .filter(|value| !value.is_null());

    let output = object
        .get("output")
        .or_else(|| object.get("result"))
        .or_else(|| object.get("state").and_then(|state| state.get("output")))
        .cloned()
        .filter(|value| !value.is_null());

    let status = string_field(object, &["status", "state"])
        .or_else(|| {
            object
                .get("state")
                .and_then(Value::as_object)
                .and_then(|state| string_field(state, &["status"]))
        })
        .map(|value| value.to_ascii_lowercase());

    TranscriptToolCall {
        call_id: tool_call_id(object),
        name,
        input,
        output,
        status,
    }
}

/// 从一条消息记录抽取统一消息。
pub(crate) fn message_from_value(value: &Value) -> Option<ExtractedMessage> {
    let object = value.as_object()?;
    let payload = object
        .get("message")
        .and_then(Value::as_object)
        .or_else(|| object.get("payload").and_then(Value::as_object))
        .or_else(|| object.get("info").and_then(Value::as_object))
        .unwrap_or(object);

    let role = role_of(object).or_else(|| role_of(payload)).or_else(|| {
        object
            .get("author")
            .and_then(Value::as_object)
            .and_then(role_of)
    })?;

    let mut parts = Parts::default();
    if let Some(content) = payload
        .get("content")
        .or_else(|| payload.get("parts"))
        .or_else(|| payload.get("text"))
    {
        absorb_content(content, &mut parts);
    }
    // 思考有时在消息顶层（Gemini 的 `thoughts`、Codex 的 `reasoning`）。
    if let Some(thoughts) = payload.get("thoughts") {
        absorb_thoughts(thoughts, &mut parts);
    }
    if let Some(reasoning) = payload.get("reasoning") {
        absorb_content(reasoning, &mut parts);
    }
    if let Some(tool_calls) = payload.get("tool_calls").and_then(Value::as_array) {
        for tool in tool_calls {
            if let Some(tool) = tool.as_object() {
                parts.push_tool(tool_from_object(tool));
            }
        }
    }

    let (mut message, tool_results) = parts.into_message(role);
    message.created_at = object
        .get("timestamp")
        .or_else(|| object.get("created_at"))
        .or_else(|| object.get("createdAt"))
        .or_else(|| object.get("created"))
        .or_else(|| object.get("ts"))
        .or_else(|| object.get("time"))
        .or_else(|| payload.get("timestamp"))
        .or_else(|| payload.get("created"))
        .and_then(parse_timestamp);
    Some(ExtractedMessage {
        message,
        tool_results,
    })
}

/// 一条消息 + 它携带的、尚未配对的工具结果。
pub(crate) struct ExtractedMessage {
    pub message: TranscriptMessage,
    pub tool_results: Vec<(Option<String>, Value)>,
}

/// Gemini 的 `thoughts: [{ subject, description }]`。
pub(crate) fn absorb_thoughts(value: &Value, parts: &mut Parts) {
    match value {
        Value::Array(items) => {
            for item in items {
                absorb_thoughts(item, parts);
            }
        }
        Value::Object(object) => {
            let description =
                string_field(object, &["description", "text", "content"]).unwrap_or_default();
            parts.push_thinking(&description);
        }
        Value::String(text) => parts.push_thinking(text),
        _ => {}
    }
}

pub(crate) fn role_of(object: &Map<String, Value>) -> Option<TranscriptRole> {
    for field in ["role", "type", "sender", "author"] {
        if let Some(text) = object.get(field).and_then(Value::as_str) {
            if let Some(role) = TranscriptRole::parse(text) {
                return Some(role);
            }
        }
    }
    None
}

/// 取对象里的第一个字符串字段。
pub(crate) fn string_field(object: &Map<String, Value>, fields: &[&str]) -> Option<String> {
    for field in fields {
        if let Some(value) = object.get(*field) {
            if let Some(text) = value.as_str() {
                return Some(text.to_string());
            }
        }
    }
    None
}

/// 把一个 `content` 值转成纯文本（不保留思考/工具）。
pub(crate) fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(text_of)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(object) => string_field(object, &["text", "content"]).unwrap_or_default(),
        _ => String::new(),
    }
}

/// 读一个完整 JSON 文档（带字节上限）。
pub(crate) fn read_json_document(
    reader: &mut dyn BufRead,
    transcript: &mut Transcript,
    max_bytes: u64,
) -> AcpResult<Value> {
    let mut buffer = String::new();
    // `Read::by_ref` 要求 `Sized`，而这里是 trait object；重新借用一层即可。
    let mut limited = Read::take(&mut *reader, max_bytes.saturating_add(1));
    limited
        .read_to_string(&mut buffer)
        .map_err(|error| AcpError::Transcript {
            source_path: transcript.source_path.clone(),
            detail: format!("读取失败：{error}"),
        })?;
    if buffer.len() as u64 > max_bytes {
        // 截断：尽量在最后一个完整行处切开，避免报「JSON 语法错误」误导用户。
        if let Some(position) = buffer.rfind('\n') {
            buffer.truncate(position);
        }
        transcript.skipped_lines += 1;
    }
    serde_json::from_str(&buffer).map_err(|error| AcpError::Transcript {
        source_path: transcript.source_path.clone(),
        detail: format!("不是合法 JSON：{error}"),
    })
}

/// 逐行读 JSONL（带单行上限）。
pub(crate) fn for_each_json_line(
    reader: &mut dyn BufRead,
    transcript: &mut Transcript,
    mut handle: impl FnMut(&Value, &mut Transcript),
) {
    const MAX_LINE: usize = 8 * 1024 * 1024;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                transcript.skipped_lines += 1;
                break;
            }
        }
        if line.len() > MAX_LINE {
            transcript.skipped_lines += 1;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => handle(&value, transcript),
            Err(_) => transcript.skipped_lines += 1,
        }
    }
}

// ── 时间戳 ─────────────────────────────────────────────────────────────────

/// 把各家格式的时间戳统一成 epoch 毫秒。
///
/// 支持：
/// - 数字：`< 1e11` 视为秒，否则视为毫秒（1e11 秒 ≈ 5138 年，不会误判）；
/// - 浮点：带小数秒；
/// - 字符串：纯数字按数字处理；RFC3339（`2025-01-01T12:00:00Z` /
///   `+08:00` / 带小数秒）；`2025-01-01 12:00:00`（无时区按 UTC）。
pub fn parse_timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .map(normalize_epoch)
            .or_else(|| number.as_f64().map(normalize_epoch_float)),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(number) = trimmed.parse::<i64>() {
                return Some(normalize_epoch(number));
            }
            if let Ok(number) = trimmed.parse::<f64>() {
                return Some(normalize_epoch_float(number));
            }
            parse_rfc3339(trimmed)
        }
        _ => None,
    }
}

fn normalize_epoch(value: i64) -> i64 {
    if value.abs() < 100_000_000_000 {
        value.saturating_mul(1000)
    } else {
        value
    }
}

fn normalize_epoch_float(value: f64) -> i64 {
    let normalized = if value.abs() < 100_000_000_000.0 {
        value * 1000.0
    } else {
        value
    };
    if normalized.is_finite() {
        normalized as i64
    } else {
        0
    }
}

/// 极简 RFC3339 解析（不引入 chrono：只需要「能排序」）。
fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    if !matches!(bytes.get(10), Some(b'T') | Some(b' ') | Some(b't')) {
        return None;
    }
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = text.get(19..)?;
    let mut millis: i64 = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return None;
        }
        let padded = format!("{digits:0<3}");
        millis = padded.get(0..3)?.parse().ok()?;
        rest = &fraction[digits.len()..];
    }

    let offset_seconds = match rest {
        "" | "Z" | "z" => 0,
        other => {
            let sign = match other.as_bytes().first() {
                Some(b'+') => 1,
                Some(b'-') => -1,
                _ => return None,
            };
            let (hours, minutes) = if other.len() >= 6 {
                (
                    other.get(1..3)?.parse::<i64>().ok()?,
                    other.get(4..6)?.parse::<i64>().ok()?,
                )
            } else if other.len() == 3 {
                (other.get(1..3)?.parse::<i64>().ok()?, 0)
            } else {
                return None;
            };
            sign * (hours * 3600 + minutes * 60)
        }
    };

    let days = days_from_civil(year, month, day);
    let seconds = days
        .saturating_mul(86_400)
        .saturating_add(hour * 3600 + minute * 60 + second)
        .saturating_sub(offset_seconds);
    Some(seconds.saturating_mul(1000).saturating_add(millis))
}

/// Howard Hinnant 的 `days_from_civil`（1970-01-01 为 0）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 把 epoch 毫秒格式化成 `YYYY-MM-DD HH:MM:SS`（UTC，交接文档用）。
pub fn format_epoch_ms(value: i64) -> String {
    let seconds = value.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Howard Hinnant 的 `civil_from_days`。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// 工具摘要（交接用）。
pub(crate) fn tool_summary_line(tool: &TranscriptToolCall) -> String {
    let status = tool.status.as_deref().unwrap_or("done");
    let input = tool.input.as_ref().unwrap_or(&Value::Null);
    format!(
        "- `{}`（{}）：{}",
        tool.name,
        status,
        truncate_chars(&compact_json(input), 100)
    )
}

// ── Anthropic content blocks 扫描 ─────────────────────────────────────────

/// 一次 content 扫描的结果。
///
/// 与 [`absorb_content`] 的区别：这里**不**把 `tool_result` 就地配给本消息里的
/// `tool_use`，而是原样收集起来。Claude Code / Cline / Roo 的工具结果在**下一条
/// 用户消息**里，必须跨消息配对，否则每个工具调用都会显示成「未完成」。
#[derive(Default)]
pub(crate) struct BlockScan {
    /// 正文。
    pub text: String,
    /// 思考。
    pub thinking: String,
    /// 工具调用。
    pub tools: Vec<TranscriptToolCall>,
    /// 工具结果（`(tool_use_id, 原始输出)`）。
    pub tool_results: Vec<(Option<String>, Value)>,
}

impl BlockScan {
    /// 扫描结果里是否有任何内容。
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
            && self.thinking.trim().is_empty()
            && self.tools.is_empty()
            && self.tool_results.is_empty()
    }
}

/// 扫描 Anthropic content blocks（也兼容 OpenAI 的 `tool_calls` 形态）。
pub(crate) fn scan_blocks(value: &Value) -> BlockScan {
    let mut scan = BlockScan::default();
    scan_into(value, &mut scan);
    scan
}

fn scan_into(value: &Value, scan: &mut BlockScan) {
    match value {
        Value::Null => {}
        Value::String(text) => push_block_text(scan, text),
        Value::Array(items) => {
            for item in items {
                scan_into(item, scan);
            }
        }
        Value::Object(object) => {
            let kind = string_field(object, &["type", "kind", "role"]).unwrap_or_default();
            match kind.as_str() {
                "text" | "input_text" | "output_text" | "markdown" | "message" => {
                    if let Some(text) = string_field(object, &["text", "content", "value"]) {
                        push_block_text(scan, &text);
                    }
                }
                "thinking" | "reasoning" | "thought" | "analysis" | "summary" | "summary_text" => {
                    let text = string_field(object, &["thinking", "text", "reasoning", "content"])
                        .or_else(|| {
                            object
                                .get("summary")
                                .and_then(Value::as_array)
                                .map(|items| join_text_items(items))
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        if !scan.thinking.is_empty() {
                            scan.thinking.push('\n');
                        }
                        scan.thinking.push_str(&text);
                    }
                }
                "tool_use" | "tool_call" | "function_call" | "tool" | "custom_tool_call" => {
                    scan.tools.push(tool_from_object(object));
                }
                "tool_result"
                | "function_call_output"
                | "tool_response"
                | "custom_tool_call_output" => {
                    let output = object
                        .get("content")
                        .or_else(|| object.get("output"))
                        .or_else(|| object.get("result"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let call_id = string_field(
                        object,
                        &["tool_use_id", "toolUseId", "call_id", "callId", "id"],
                    );
                    scan.tool_results.push((call_id, output));
                }
                "image" | "image_url" | "step-start" | "step-finish" | "snapshot" | "patch" => {}
                "" => {
                    if let Some(content) = object.get("content") {
                        scan_into(content, scan);
                    } else if let Some(text) = string_field(object, &["text"]) {
                        push_block_text(scan, &text);
                    } else if let Some(tools) = object.get("tool_calls").and_then(Value::as_array) {
                        for tool in tools {
                            if let Some(tool) = tool.as_object() {
                                scan.tools.push(tool_from_object(tool));
                            }
                        }
                    }
                }
                _ => {
                    if let Some(content) = object.get("content") {
                        scan_into(content, scan);
                    } else if let Some(text) = string_field(object, &["text"]) {
                        push_block_text(scan, &text);
                    }
                }
            }
        }
        Value::Bool(_) | Value::Number(_) => {}
    }
}

fn push_block_text(scan: &mut BlockScan, text: &str) {
    if text.is_empty() {
        return;
    }
    if !scan.text.is_empty() {
        scan.text.push('\n');
    }
    scan.text.push_str(text);
}

/// 把扫描到的工具结果按 `call_id` 回填到工具调用上（跨消息）。
///
/// 没有 `call_id` 的结果按「最近一个尚未完成的工具调用」配对 —— 这是 Claude
/// Code 的 `tool_result` 缺 id 时的兜底（老版本 transcript 里确实缺）。
pub(crate) fn link_tool_results(
    messages: &mut [TranscriptMessage],
    results: Vec<(Option<String>, Value)>,
) {
    for (call_id, output) in results {
        let mut matched = false;
        for message in messages.iter_mut().rev() {
            for tool in message.tool_calls.iter_mut().rev() {
                if tool.output.is_some() {
                    continue;
                }
                let same_id = match (&call_id, &tool.call_id) {
                    (Some(expected), Some(actual)) => expected == actual,
                    _ => false,
                };
                if same_id || call_id.is_none() {
                    tool.output = Some(output.clone());
                    tool.status = Some("completed".to_string());
                    matched = true;
                    break;
                }
            }
            if matched {
                break;
            }
        }
    }
}

// ── 解析器样板 ─────────────────────────────────────────────────────────────

/// 为「配置 + 形态族」型解析器生成结构体、`new`、`Default` 与 trait 实现。
///
/// 26 个解析器如果各写一遍 8 个委托方法就是 200 行纯噪音；但每个 Agent 仍然是
/// **独立类型 + 独立配置**，`all_parsers()` 里能一眼看出清单。
macro_rules! define_parser {
    ($name:ident, $config:expr) => {
        #[doc = concat!("`", stringify!($name), "`：由 [`ParserConfig`] 驱动的会话解析器。")]
        pub struct $name {
            inner: $crate::parsers::LayoutParser,
        }

        impl $name {
            /// 新建。
            pub fn new() -> Self {
                Self {
                    inner: $crate::parsers::LayoutParser::new($config),
                }
            }

            /// 静态配置（测试要断言根目录/扩展名/形态）。
            pub fn config(&self) -> &$crate::parsers::ParserConfig {
                self.inner.config()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl $crate::transcript::TranscriptParser for $name {
            fn agent_id(&self) -> &'static str {
                $crate::transcript::TranscriptParser::agent_id(&self.inner)
            }

            fn display_name(&self) -> &'static str {
                $crate::transcript::TranscriptParser::display_name(&self.inner)
            }

            fn roots(&self) -> Vec<std::path::PathBuf> {
                $crate::transcript::TranscriptParser::roots(&self.inner)
            }

            fn raw_roots(&self) -> Vec<std::path::PathBuf> {
                $crate::transcript::TranscriptParser::raw_roots(&self.inner)
            }

            fn extensions(&self) -> Vec<&'static str> {
                $crate::transcript::TranscriptParser::extensions(&self.inner)
            }

            fn max_depth(&self) -> usize {
                $crate::transcript::TranscriptParser::max_depth(&self.inner)
            }

            fn discover(&self, roots: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
                $crate::transcript::TranscriptParser::discover(&self.inner, roots)
            }

            fn parse_reader(
                &self,
                reader: &mut dyn std::io::BufRead,
                source: &std::path::Path,
            ) -> $crate::error::AcpResult<$crate::transcript::Transcript> {
                $crate::transcript::TranscriptParser::parse_reader(&self.inner, reader, source)
            }

            fn parse_file(
                &self,
                path: &std::path::Path,
            ) -> $crate::error::AcpResult<$crate::transcript::Transcript> {
                $crate::transcript::TranscriptParser::parse_file(&self.inner, path)
            }
        }
    };
}

pub(crate) use define_parser;
