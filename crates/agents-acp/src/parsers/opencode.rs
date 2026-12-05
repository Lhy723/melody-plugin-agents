//! OpenCode 会话解析。
//!
//! OpenCode 把「一条消息一个文件」存成两层：
//!
//! ```text
//! ~/.local/share/opencode/storage/
//! ├── message/<sessionID>/<messageID>.json     # {id, sessionID, role, time:{created}}
//! └── part/<messageID>/<partID>.json           # {type:"text"|"reasoning"|"tool", …}
//! ```
//!
//! 所以单个文件只解析出半条消息：`parse_reader` 负责「消息文件 + 内联 parts」，
//! `parse_file` 额外把相邻的 `part/<messageID>/` 目录读进来拼成完整消息。
//!
//! part 的关键形状：
//! - `{"type":"text","text":"…"}`；
//! - `{"type":"reasoning","text":"…"}`；
//! - `{"type":"tool","tool":"bash","callID":"…","state":{"status":"completed",
//!    "input":{"command":"ls"},"output":"…"}}`。

use std::path::PathBuf;

use serde_json::Value;

use super::{
    define_parser, parse_timestamp, read_json_document, role_of, scan_blocks, BlockScan, Flavor,
    ParserConfig,
};
use crate::error::{AcpError, AcpResult};
use crate::transcript::{home_dir, xdg_data_dir, Transcript, TranscriptMessage, TranscriptRole};

/// 默认扫描根目录。
pub(crate) fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join("opencode").join("storage").join("message"));
    }
    if let Some(home) = home_dir() {
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("opencode")
                .join("storage")
                .join("message"),
        );
        roots.push(home.join(".opencode").join("storage").join("message"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(app_data)
                .join("opencode")
                .join("storage")
                .join("message"),
        );
    }
    roots
}

/// 解析单个消息文件（内联 `parts`，不含相邻 part 目录）。
pub(crate) fn parse(
    reader: &mut dyn std::io::BufRead,
    transcript: &mut Transcript,
    max_bytes: u64,
) -> AcpResult<()> {
    let value = read_json_document(reader, transcript, max_bytes)?;
    absorb(&value, transcript);
    Ok(())
}

/// 把一条消息 JSON 并入 transcript。
fn absorb(value: &Value, transcript: &mut Transcript) {
    let Some(object) = value.as_object() else {
        transcript.skipped_lines += 1;
        return;
    };
    let info = object
        .get("info")
        .and_then(Value::as_object)
        .unwrap_or(object);
    let role = role_of(info)
        .or_else(|| role_of(object))
        .unwrap_or(TranscriptRole::Assistant);
    let created_at = info
        .get("time")
        .and_then(|time| time.get("created"))
        .or_else(|| info.get("created"))
        .or_else(|| info.get("timestamp"))
        .and_then(parse_timestamp)
        // OpenCode 的 time.created 是毫秒数，直接放在 time 字段里。
        .or_else(|| info.get("time").and_then(parse_timestamp));

    let mut scan = BlockScan::default();
    for key in ["parts", "content"] {
        if let Some(parts) = object.get(key).or_else(|| info.get(key)) {
            let scanned = scan_blocks(parts);
            merge(&mut scan, scanned);
        }
    }

    let message = TranscriptMessage {
        role,
        content: scan.text,
        thinking: scan.thinking,
        tool_calls: scan.tools,
        created_at,
    };
    if !message.is_empty() {
        transcript.messages.push(message);
    }
}

fn merge(target: &mut BlockScan, source: BlockScan) {
    if !source.text.is_empty() {
        if !target.text.is_empty() {
            target.text.push('\n');
        }
        target.text.push_str(&source.text);
    }
    if !source.thinking.is_empty() {
        if !target.thinking.is_empty() {
            target.thinking.push('\n');
        }
        target.thinking.push_str(&source.thinking);
    }
    target.tools.extend(source.tools);
    target.tool_results.extend(source.tool_results);
}

/// 解析一条消息文件，并把 `storage/part/<messageID>/` 下的片段拼进来。
pub(crate) fn parse_file(path: &std::path::Path) -> AcpResult<Transcript> {
    let file = std::fs::File::open(path).map_err(|error| AcpError::Transcript {
        source_path: path.to_path_buf(),
        detail: format!("无法打开文件：{error}"),
    })?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let value: Value =
        serde_json::from_reader(&mut reader).map_err(|error| AcpError::Transcript {
            source_path: path.to_path_buf(),
            detail: format!("不是合法 JSON：{error}"),
        })?;

    let mut transcript = Transcript::new("opencode", path);
    // 先读消息本身（可能带内联 parts）。
    let message_id = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut parts: Vec<Value> = Vec::new();
    if let Some(object) = value.as_object() {
        for key in ["parts", "content"] {
            if let Some(inline) = object.get(key).and_then(Value::as_array) {
                parts.extend(inline.iter().cloned());
            }
        }
    }
    if let Some(part_directory) = part_directory_of(path, &message_id) {
        if let Ok(entries) = std::fs::read_dir(&part_directory) {
            let mut part_files: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|candidate| {
                    candidate
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| extension.eq_ignore_ascii_case("json"))
                        .unwrap_or(false)
                })
                .collect();
            part_files.sort();
            for part_file in part_files {
                match std::fs::read_to_string(&part_file)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                {
                    Some(part) => parts.push(part),
                    None => transcript.skipped_lines += 1,
                }
            }
        }
    }

    if parts.is_empty() {
        absorb(&value, &mut transcript);
    } else {
        let info = value
            .as_object()
            .and_then(|object| object.get("info"))
            .and_then(Value::as_object)
            .or_else(|| value.as_object());
        let role = info.and_then(role_of).unwrap_or(TranscriptRole::Assistant);
        let created_at = info
            .and_then(|info| {
                info.get("time")
                    .and_then(|time| time.get("created"))
                    .or_else(|| info.get("created"))
            })
            .and_then(parse_timestamp);
        let scan = scan_blocks(&Value::Array(parts));
        let message = TranscriptMessage {
            role,
            content: scan.text,
            thinking: scan.thinking,
            tool_calls: scan.tools,
            created_at,
        };
        if !message.is_empty() {
            transcript.messages.push(message);
        }
    }

    if transcript.title.trim().is_empty() {
        if let Some(session) = path.parent().and_then(std::path::Path::file_name) {
            transcript.title = format!("会话 {}", session.to_string_lossy());
        }
    }
    transcript.updated_at = crate::transcript::file_mtime_ms(path);
    transcript.finish();
    Ok(transcript)
}

/// `storage/message/<session>/<message>.json` → `storage/part/<message>/`。
fn part_directory_of(path: &std::path::Path, message_id: &str) -> Option<PathBuf> {
    let storage = path.parent()?.parent()?.parent()?;
    let candidate = storage.join("part").join(message_id);
    candidate.is_dir().then_some(candidate)
}

define_parser!(
    OpenCodeParser,
    ParserConfig {
        title_from_parent: true,
        ..ParserConfig::new(
            "opencode",
            "OpenCode",
            roots(),
            vec![".json"],
            Flavor::OpenCodeParts,
        )
    }
);
