//! Anthropic content blocks 系解析（Cline / Roo Code / Cursor）。
//!
//! Cline 与 Roo 的任务目录里有两份历史：
//!
//! - `api_conversation_history.json` —— 真正发给模型的 Anthropic 消息数组
//!   （`role` + `content: [text|thinking|tool_use|tool_result]`），首选；
//! - `ui_messages.json` —— UI 自己的事件流（`type: say|ask` + `say`/`ask` 子类型），
//!   内容更碎，作为没有前一份时的兜底。
//!
//! Cursor 把会话存在 VS Code 的 `workspaceStorage/<hash>/chatSessions/*.json` 里，
//! 形状是 `{ requests: [{ message: { text }, response: [{ value }] }] }`，由
//! [`super::parse_json_envelope`] 的「问答对」分支处理。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, link_tool_results, parse_timestamp, read_json_document, scan_blocks,
    string_field, tool_from_object, Flavor, ParserConfig,
};
use crate::error::AcpResult;
use crate::transcript::{
    home_dir, xdg_data_dir, Transcript, TranscriptMessage, TranscriptRole, TranscriptToolCall,
};

/// 某个应用在 macOS / Linux / Windows 上的 task 目录。
fn task_roots(app: &str, mac_name: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(format!(".{app}")).join("tasks"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join(mac_name)
                .join("tasks"),
        );
    }
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join(app).join("tasks"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join(mac_name).join("tasks"));
    }
    roots
}

/// Cline 的根目录。
pub(crate) fn cline_roots() -> Vec<PathBuf> {
    task_roots("cline", "Cline")
}

/// Roo Code 的根目录。
pub(crate) fn roo_roots() -> Vec<PathBuf> {
    task_roots("roo", "Roo Code")
}

/// Cursor 的根目录。
pub(crate) fn cursor_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".cursor").join("chats"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("Cursor")
                .join("User")
                .join("workspaceStorage"),
        );
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        roots.push(
            PathBuf::from(config)
                .join("Cursor")
                .join("User")
                .join("workspaceStorage"),
        );
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(app_data)
                .join("Cursor")
                .join("User")
                .join("workspaceStorage"),
        );
    }
    roots
}

/// 解析 Anthropic 风格的消息数组（或包着数组的信封）。
pub(crate) fn parse(
    reader: &mut dyn std::io::BufRead,
    transcript: &mut Transcript,
    max_bytes: u64,
) -> AcpResult<()> {
    let value = read_json_document(reader, transcript, max_bytes)?;
    let items: Vec<Value> = match &value {
        Value::Array(items) => items.clone(),
        Value::Object(object) => ["messages", "history", "messages_history", "conversation"]
            .iter()
            .find_map(|field| object.get(*field).and_then(Value::as_array).cloned())
            .unwrap_or_else(|| vec![value.clone()]),
        _ => {
            transcript.skipped_lines += 1;
            return Ok(());
        }
    };

    let mut pending_results: Vec<(Option<String>, Value)> = Vec::new();
    for item in &items {
        let Some(object) = item.as_object() else {
            transcript.skipped_lines += 1;
            continue;
        };

        // ui_messages.json：`type: say|ask` 的事件流。
        if object.contains_key("say") || object.contains_key("ask") {
            if let Some(message) = ui_message(object) {
                if !message.is_empty() {
                    transcript.messages.push(message);
                }
            }
            continue;
        }

        let Some(role) = super::role_of(object) else {
            transcript.skipped_lines += 1;
            continue;
        };
        let scan = scan_blocks(object.get("content").unwrap_or(&Value::Null));
        pending_results.extend(scan.tool_results.iter().cloned());
        let message = TranscriptMessage {
            role,
            content: scan.text,
            thinking: scan.thinking,
            tool_calls: scan.tools,
            created_at: object
                .get("ts")
                .or_else(|| object.get("timestamp"))
                .or_else(|| object.get("created_at"))
                .and_then(parse_timestamp),
        };
        if !message.is_empty() {
            transcript.messages.push(message);
        }
    }

    link_tool_results(&mut transcript.messages, pending_results);
    Ok(())
}

/// 把 Cline/Roo 的 `ui_messages.json` 一条事件转成消息。
///
/// 这些事件里既有真正对话，也有 `api_req_started`（一整段请求 JSON）与
/// `checkpoint_created` 之类的内部事件，只映射有语义的几种。
fn ui_message(object: &serde_json::Map<String, Value>) -> Option<TranscriptMessage> {
    let kind = string_field(object, &["type"]).unwrap_or_default();
    let text = string_field(object, &["text"]).unwrap_or_default();
    let created_at = object.get("ts").and_then(parse_timestamp);

    let (role, content) = match kind.as_str() {
        "say" => {
            let subtype = string_field(object, &["say"]).unwrap_or_default();
            match subtype.as_str() {
                "text" | "completion_result" | "reasoning" | "error" => {
                    (TranscriptRole::Assistant, text)
                }
                "user_feedback" => (TranscriptRole::User, text),
                "tool" => {
                    // `text` 是 `{"tool":"readFile","path":"…"}` 或带 `tool` 的 JSON。
                    let parsed = serde_json::from_str::<Value>(&text).ok();
                    let mut scan = super::BlockScan::default();
                    if let Some(Value::Object(tool)) = &parsed {
                        let mut tool_call: TranscriptToolCall = tool_from_object(tool);
                        if tool_call.name == "unknown" {
                            tool_call.name = string_field(tool, &["tool"]).unwrap_or_default();
                        }
                        scan.tools.push(tool_call);
                    }
                    let message = TranscriptMessage {
                        role: TranscriptRole::Assistant,
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: scan.tools,
                        created_at,
                    };
                    if message.is_empty() {
                        return None;
                    }
                    return Some(message);
                }
                _ => return None,
            }
        }
        "ask" => {
            let subtype = string_field(object, &["ask"]).unwrap_or_default();
            match subtype.as_str() {
                "followup" | "question" | "plan_mode_respond" => (TranscriptRole::User, text),
                // `ask: tool` 是等待审批的工具调用，`text` 是工具 JSON。
                "tool" => {
                    let parsed = serde_json::from_str::<Value>(&text).ok();
                    let mut tool_call = TranscriptToolCall::default();
                    if let Some(Value::Object(tool)) = &parsed {
                        tool_call = tool_from_object(tool);
                        if tool_call.name == "unknown" {
                            tool_call.name = string_field(tool, &["tool"]).unwrap_or_default();
                        }
                    }
                    let message = TranscriptMessage {
                        role: TranscriptRole::Assistant,
                        tool_calls: vec![tool_call],
                        created_at,
                        ..TranscriptMessage::default()
                    };
                    if message.is_empty() {
                        return None;
                    }
                    return Some(message);
                }
                _ => return None,
            }
        }
        _ => return None,
    };

    let content = content.trim().to_string();
    if content.is_empty() {
        return None;
    }
    Some(TranscriptMessage {
        role,
        content,
        thinking: String::new(),
        tool_calls: Vec::new(),
        created_at,
    })
}

define_parser!(
    ClineParser,
    ParserConfig::new(
        "cline",
        "Cline",
        cline_roots(),
        vec![".json"],
        Flavor::AnthropicJson,
    )
);

define_parser!(
    RooParser,
    ParserConfig::new(
        "roo",
        "Roo Code",
        roo_roots(),
        vec![".json"],
        Flavor::AnthropicJson,
    )
);

define_parser!(
    CursorParser,
    ParserConfig::new(
        "cursor",
        "Cursor",
        cursor_roots(),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);
