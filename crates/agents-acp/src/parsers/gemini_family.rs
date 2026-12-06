//! Gemini CLI 系会话解析（Gemini CLI / Qwen Code）。
//!
//! 磁盘布局：`~/.gemini/tmp/<project-hash>/chats/session-<时间>-<id>.json`，
//! Qwen Code 作为 Gemini CLI 的分支，布局一致、根目录换成 `~/.qwen`。
//!
//! ```json
//! {
//!   "sessionId": "…",
//!   "projectHash": "…",
//!   "startTime": "2025-01-01T00:00:00.000Z",
//!   "lastUpdated": "…",
//!   "messages": [
//!     {"type":"user","content":"帮我写个测试","timestamp":"…"},
//!     {"type":"gemini","content":"","thoughts":[{"subject":"思路","description":"先看代码"}],
//!      "toolCalls":[{"id":"…","name":"read_file","args":{"path":"/x"},
//!                    "result":[{"functionResponse":{"response":{"output":"…"}}}],"status":"success"}],
//!      "timestamp":"…"}
//!   ]
//! }
//! ```
//!
//! 两个细节：Gemini 的助手角色叫 `gemini`（Qwen 叫 `model`）；思考在
//! `thoughts[].description` 而不是 `content` 里。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, parse_timestamp, read_json_document, scan_blocks, string_field, Flavor,
    ParserConfig,
};
use crate::error::AcpResult;
use crate::transcript::{
    home_dir, Transcript, TranscriptMessage, TranscriptRole, TranscriptToolCall,
};

/// Gemini CLI 的根目录。
pub(crate) fn gemini_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".gemini").join("tmp"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("Gemini")
                .join("tmp"),
        );
    }
    roots
}

/// Qwen Code 的根目录。
pub(crate) fn qwen_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".qwen").join("tmp"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("Qwen")
                .join("tmp"),
        );
    }
    roots
}

/// 解析一份 Gemini 风格 JSON。
pub(crate) fn parse(
    reader: &mut dyn std::io::BufRead,
    transcript: &mut Transcript,
    max_bytes: u64,
) -> AcpResult<()> {
    let value = read_json_document(reader, transcript, max_bytes)?;
    let (messages, start_time) = match &value {
        Value::Array(items) => (items.as_slice(), None),
        Value::Object(object) => {
            // 根上的 `sessionId` 就是 Agent 自己的会话 id：导入后可以原地续接。
            transcript.native_session_id = string_field(object, &["sessionId", "session_id"])
                .filter(|value| !value.trim().is_empty());
            let start = object
                .get("startTime")
                .or_else(|| object.get("start_time"))
                .and_then(parse_timestamp);
            let items = object
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            (items, start)
        }
        _ => {
            transcript.skipped_lines += 1;
            return Ok(());
        }
    };

    for item in messages {
        let Some(object) = item.as_object() else {
            transcript.skipped_lines += 1;
            continue;
        };
        let kind = string_field(object, &["type", "role"]).unwrap_or_default();
        let role = match kind.as_str() {
            "user" | "human" => TranscriptRole::User,
            "gemini" | "model" | "assistant" => TranscriptRole::Assistant,
            "system" | "info" => continue,
            _ => {
                transcript.skipped_lines += 1;
                continue;
            }
        };

        let mut scan = scan_blocks(object.get("content").unwrap_or(&Value::Null));
        if let Some(thoughts) = object.get("thoughts") {
            append_thoughts(&mut scan.thinking, thoughts);
        }
        if let Some(tool_calls) = object.get("toolCalls").and_then(Value::as_array) {
            for tool in tool_calls {
                if let Some(tool) = tool.as_object() {
                    scan.tools.push(tool_call_from_gemini(tool));
                }
            }
        }

        let message = TranscriptMessage {
            role,
            content: scan.text,
            thinking: scan.thinking,
            tool_calls: scan.tools,
            created_at: object
                .get("timestamp")
                .and_then(parse_timestamp)
                .or(start_time),
        };
        if message.is_empty() {
            continue;
        }
        transcript.messages.push(message);
    }
    Ok(())
}

/// 把 `thoughts: [{subject, description}]` 拼进思考文本。
fn append_thoughts(thinking: &mut String, value: &Value) {
    let mut pieces: Vec<String> = Vec::new();
    collect_thoughts(value, &mut pieces);
    for piece in pieces {
        if piece.trim().is_empty() {
            continue;
        }
        if !thinking.is_empty() {
            thinking.push('\n');
        }
        thinking.push_str(&piece);
    }
}

fn collect_thoughts(value: &Value, pieces: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_thoughts(item, pieces);
            }
        }
        Value::Object(object) => {
            let subject = string_field(object, &["subject"]).unwrap_or_default();
            let description =
                string_field(object, &["description", "text", "content"]).unwrap_or_default();
            if description.trim().is_empty() {
                return;
            }
            if subject.trim().is_empty() {
                pieces.push(description);
            } else {
                pieces.push(format!("{subject}：{description}"));
            }
        }
        Value::String(text) => pieces.push(text.clone()),
        _ => {}
    }
}

fn tool_call_from_gemini(object: &serde_json::Map<String, Value>) -> TranscriptToolCall {
    let name = string_field(object, &["name", "toolName"]).unwrap_or_else(|| "unknown".to_string());
    let status = string_field(object, &["status"]).map(|status| status.to_ascii_lowercase());
    let input = object
        .get("args")
        .or_else(|| object.get("arguments"))
        .cloned()
        .filter(|value| !value.is_null());
    let output = object
        .get("result")
        .or_else(|| object.get("output"))
        .cloned()
        .filter(|value| !value.is_null());
    TranscriptToolCall {
        call_id: string_field(object, &["id", "callId"]),
        name,
        input,
        output,
        status,
    }
}

define_parser!(
    GeminiParser,
    ParserConfig::new(
        "gemini",
        "Gemini CLI",
        gemini_roots(),
        vec![".json"],
        Flavor::GeminiJson,
    )
);

define_parser!(
    QwenParser,
    ParserConfig::new(
        "qwen",
        "Qwen Code",
        qwen_roots(),
        vec![".json"],
        Flavor::GeminiJson,
    )
);
