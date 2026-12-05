//! Goose（Block）会话解析。
//!
//! 磁盘布局：`~/.local/share/goose/sessions/<name>.jsonl`，一行一条消息：
//!
//! ```json
//! {"role":"user","content":[{"type":"text","text":"帮我查一下"}],"created":1735689600}
//! {"role":"assistant","content":[
//!    {"type":"text","text":"我查一下"},
//!    {"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}}
//! ],"created":1735689601}
//! ```
//!
//! 与通用 JSONL 的区别只有两处：`created` 是**秒**（通用时间戳解析会自动按
//! 量级判断），工具结果出现在后续 `role: user` 的 `tool_result` 块里，需要跨
//! 消息配对。这两点都在本文件里显式处理，不走通用兜底。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, for_each_json_line, link_tool_results, parse_timestamp, role_of, scan_blocks,
    string_field, Flavor, ParserConfig,
};
use crate::error::AcpResult;
use crate::transcript::{home_dir, xdg_data_dir, Transcript, TranscriptMessage};

/// 默认扫描根目录。
pub(crate) fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join("goose").join("sessions"));
    }
    if let Some(home) = home_dir() {
        roots.push(home.join(".goose").join("sessions"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("goose")
                .join("sessions"),
        );
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join("goose").join("sessions"));
    }
    roots
}

/// 流式解析。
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
        let Some(role) = role_of(object) else {
            transcript.skipped_lines += 1;
            return;
        };
        let scan = scan_blocks(object.get("content").unwrap_or(&Value::Null));
        pending_results.extend(scan.tool_results.iter().cloned());
        let message = TranscriptMessage {
            role,
            content: scan.text,
            thinking: scan.thinking,
            tool_calls: scan.tools,
            created_at: object
                .get("created")
                .or_else(|| object.get("timestamp"))
                .or_else(|| object.get("ts"))
                .and_then(parse_timestamp),
        };
        if !message.is_empty() {
            transcript.messages.push(message);
        }
        // Goose 有时把标题放在会话元数据行里。
        if transcript.title.is_empty() {
            if let Some(title) = string_field(object, &["title"]) {
                if !title.trim().is_empty() {
                    transcript.title = title.trim().to_string();
                }
            }
        }
    });
    link_tool_results(&mut transcript.messages, pending_results);
    Ok(())
}

define_parser!(
    GooseParser,
    ParserConfig::new(
        "goose",
        "Goose",
        roots(),
        vec![".jsonl"],
        Flavor::GooseJsonl,
    )
);
