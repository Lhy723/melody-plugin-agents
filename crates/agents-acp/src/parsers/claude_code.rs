//! Claude Code 会话解析。
//!
//! 磁盘布局：`~/.claude/projects/<cwd-slug>/<session-uuid>.jsonl`，一行一条事件。
//! 关键字段：
//!
//! ```json
//! {"type":"user","message":{"role":"user","content":"帮我改一下"},"timestamp":"2025-01-01T00:00:00Z"}
//! {"type":"assistant","message":{"role":"assistant","content":[
//!    {"type":"thinking","thinking":"先看文件"},
//!    {"type":"text","text":"好的"},
//!    {"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/x"}}
//! ]},"timestamp":"…"}
//! {"type":"user","message":{"role":"user","content":[
//!    {"type":"tool_result","tool_use_id":"toolu_1","content":"文件内容"}
//! ]},"timestamp":"…"}
//! {"type":"summary","summary":"会话摘要","leafUuid":"…"}
//! ```
//!
//! 注意三件事：
//! 1. 工具结果在**下一条 user 消息**里，必须跨消息按 `tool_use_id` 配对；
//! 2. `type: "summary"` 是会话标题的真源，优先用它而不是首条用户消息；
//! 3. `isSidechain: true` 是子 Agent（Task 工具）的消息，仍然保留 —— 它属于
//!    真实历史，丢掉会让「交接」丢上下文。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, for_each_json_line, link_tool_results, parse_timestamp, scan_blocks,
    string_field, Flavor, ParserConfig,
};
use crate::error::AcpResult;
use crate::transcript::{
    home_dir, truncate_chars, Transcript, TranscriptMessage, TranscriptRole, TranscriptToolCall,
};

/// 默认扫描根目录。
pub(crate) fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".claude").join("projects"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("Claude")
                .join("projects"),
        );
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        roots.push(PathBuf::from(config).join("claude").join("projects"));
    }
    roots
}

/// 流式解析（一行一条事件，坏行只计数）。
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
        // 每一行都带同一个 `sessionId`：读第一次即可，后续行不覆盖。
        if transcript.native_session_id.is_none() {
            if let Some(session_id) =
                string_field(object, &["sessionId", "session_id"]).filter(|value| !value.is_empty())
            {
                transcript.native_session_id = Some(session_id);
            }
        }
        match kind.as_str() {
            "summary" => {
                if transcript.title.trim().is_empty() {
                    if let Some(summary) = string_field(object, &["summary"]) {
                        let summary = summary.trim();
                        if !summary.is_empty() {
                            transcript.title = truncate_chars(summary, 80);
                        }
                    }
                }
            }
            "user" | "assistant" => {
                let payload = object
                    .get("message")
                    .and_then(Value::as_object)
                    .unwrap_or(object);
                let role = match string_field(payload, &["role"]).as_deref() {
                    Some("assistant") => TranscriptRole::Assistant,
                    Some("system") => TranscriptRole::System,
                    _ => {
                        if kind == "assistant" {
                            TranscriptRole::Assistant
                        } else {
                            TranscriptRole::User
                        }
                    }
                };
                let scan = scan_blocks(payload.get("content").unwrap_or(&Value::Null));
                pending_results.extend(scan.tool_results.iter().cloned());

                let tools: Vec<TranscriptToolCall> = scan.tools;
                let mut message = TranscriptMessage {
                    role,
                    content: scan.text,
                    thinking: scan.thinking,
                    tool_calls: tools,
                    created_at: object
                        .get("timestamp")
                        .or_else(|| payload.get("timestamp"))
                        .and_then(parse_timestamp),
                };
                // 只有工具结果的 user 消息不产生可见消息（否则消息流里全是空壳）。
                if message.is_empty() {
                    return;
                }
                // 子 Agent 消息标记出来，UI 可以折叠。
                if object
                    .get("isSidechain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    message.thinking = if message.thinking.is_empty() {
                        "（子 Agent 会话）".to_string()
                    } else {
                        format!("（子 Agent 会话）\n{}", message.thinking)
                    };
                }
                transcript.messages.push(message);
            }
            // 元数据/队列操作/文件快照与对话无关，静默跳过。
            "system" | "queue-operation" | "file-history-snapshot" | "progress" | "result" => {}
            _ => {}
        }
    });

    link_tool_results(&mut transcript.messages, pending_results);
    Ok(())
}

define_parser!(
    ClaudeCodeParser,
    ParserConfig::new(
        "claude-code",
        "Claude Code",
        roots(),
        vec![".jsonl"],
        Flavor::ClaudeCodeJsonl,
    )
);
