//! Codex CLI 会话解析。
//!
//! 磁盘布局：`~/.codex/sessions/YYYY/MM/DD/rollout-<时间戳>-<uuid>.jsonl`，一行一条
//! 事件，真正的数据在 `payload` 里：
//!
//! ```json
//! {"timestamp":"…","type":"session_meta","payload":{"id":"…","cwd":"/x","cli_version":"0.20.0"}}
//! {"timestamp":"…","type":"response_item","payload":{"type":"message","role":"user",
//!    "content":[{"type":"input_text","text":"帮我加个测试"}]}}
//! {"timestamp":"…","type":"response_item","payload":{"type":"reasoning",
//!    "summary":[{"type":"summary_text","text":"先看现有测试"}]}}
//! {"timestamp":"…","type":"response_item","payload":{"type":"function_call",
//!    "name":"shell","arguments":"{\"command\":[\"cargo\",\"test\"]}","call_id":"call_1"}}
//! {"timestamp":"…","type":"response_item","payload":{"type":"function_call_output",
//!    "call_id":"call_1","output":"ok"}}
//! {"timestamp":"…","type":"event_msg","payload":{"type":"agent_message","message":"…"}}
//! ```
//!
//! `event_msg` 里的 `agent_message` 与 `response_item.message` 是同一段内容的两种
//! 视图；只取 `response_item`，否则助手回复会出现两遍。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, for_each_json_line, link_tool_results, parse_timestamp, scan_blocks,
    string_field, tool_from_object, Flavor, ParserConfig,
};
use crate::error::AcpResult;
use crate::transcript::{
    home_dir, Transcript, TranscriptMessage, TranscriptRole, TranscriptToolCall,
};

/// 默认扫描根目录。
pub(crate) fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".codex").join("sessions"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("Codex")
                .join("sessions"),
        );
    }
    roots
}

/// 流式解析 `rollout-*.jsonl`。
pub(crate) fn parse(
    reader: &mut dyn std::io::BufRead,
    transcript: &mut Transcript,
    _max_bytes: u64,
) -> AcpResult<()> {
    let mut pending_results: Vec<(Option<String>, Value)> = Vec::new();
    for_each_json_line(reader, transcript, |value, transcript| {
        let Some(object) = value.as_object() else {
            transcript.skipped_lines += 1;
            return;
        };
        let kind = string_field(object, &["type"]).unwrap_or_default();
        let timestamp = object.get("timestamp").and_then(parse_timestamp);
        let Some(payload) = object.get("payload").and_then(Value::as_object) else {
            // `session_meta` 之外的顶层事件都带 payload；没有就只当元数据跳过。
            return;
        };
        match kind.as_str() {
            "session_meta" => {
                // cwd / cli_version 对回放有用，但统一模型里没有字段；标题仍取首条用户消息。
                // `payload.id` 是 Codex 自己的会话 id（rollout 文件名里那个 uuid），
                // 导入后可以拿它做 `session/load` 原地续接。
                transcript.native_session_id =
                    string_field(payload, &["id", "sessionId", "session_id"])
                        .filter(|value| !value.trim().is_empty());
            }
            "response_item" => {
                let item_kind = string_field(payload, &["type"]).unwrap_or_default();
                match item_kind.as_str() {
                    "message" => {
                        let role = match string_field(payload, &["role"]).as_deref() {
                            Some("user") => TranscriptRole::User,
                            Some("assistant") => TranscriptRole::Assistant,
                            Some("system") | Some("developer") => TranscriptRole::System,
                            _ => return,
                        };
                        let scan = scan_blocks(payload.get("content").unwrap_or(&Value::Null));
                        if scan.is_empty() {
                            return;
                        }
                        let message = TranscriptMessage {
                            role,
                            content: scan.text,
                            thinking: scan.thinking,
                            tool_calls: scan.tools,
                            created_at: timestamp,
                        };
                        if message.is_empty() {
                            return;
                        }
                        // 同一条消息里如果混进工具结果（少见），先记账再配。
                        pending_results.extend(scan.tool_results);
                        transcript.messages.push(message);
                    }
                    "reasoning" => {
                        // 思考单独成条没有意义：挂到上一条助手消息上。
                        let scan = scan_blocks(payload.get("summary").unwrap_or(&Value::Null));
                        if scan.thinking.trim().is_empty() {
                            return;
                        }
                        match transcript
                            .messages
                            .iter_mut()
                            .rev()
                            .find(|message| message.role == TranscriptRole::Assistant)
                        {
                            Some(message) => {
                                if !message.thinking.is_empty() {
                                    message.thinking.push('\n');
                                }
                                message.thinking.push_str(&scan.thinking);
                            }
                            None => {
                                let mut message =
                                    TranscriptMessage::text(TranscriptRole::Assistant, "");
                                message.thinking = scan.thinking;
                                message.created_at = timestamp;
                                transcript.messages.push(message);
                            }
                        }
                    }
                    "function_call" | "custom_tool_call" | "local_shell_call" => {
                        let tool: TranscriptToolCall = tool_from_object(payload);
                        let mut message = TranscriptMessage {
                            role: TranscriptRole::Assistant,
                            tool_calls: vec![tool],
                            created_at: timestamp,
                            ..TranscriptMessage::default()
                        };
                        message.content = String::new();
                        // 工具调用单独成条会让消息流很碎：并到最后一条助手消息里。
                        if let Some(last) = transcript.messages.last_mut() {
                            if last.role == TranscriptRole::Assistant {
                                last.tool_calls.extend(message.tool_calls);
                                return;
                            }
                        }
                        transcript.messages.push(message);
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let call_id = string_field(payload, &["call_id", "callId"]);
                        let output = payload
                            .get("output")
                            .or_else(|| payload.get("content"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        pending_results.push((call_id, output));
                    }
                    // web_search_call / ghost_snapshot 等与回放无关。
                    _ => {}
                }
            }
            // event_msg 与 response_item 重复；turn_context / compacted 是元数据。
            "event_msg" | "turn_context" | "compacted" | "world_state" => {}
            _ => {}
        }
    });

    link_tool_results(&mut transcript.messages, pending_results);
    Ok(())
}

define_parser!(
    CodexParser,
    ParserConfig::new(
        "codex",
        "Codex CLI",
        roots(),
        vec![".jsonl"],
        Flavor::CodexJsonl,
    )
);
