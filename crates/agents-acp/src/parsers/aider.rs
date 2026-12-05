//! Aider 会话解析（Markdown）。
//!
//! Aider 不写 JSON，它把对话追加到 `.aider.chat.history.md`：
//!
//! ```text
//! # aider chat started at 2025-01-01 12:00:00
//!
//! #### 帮我加一个测试
//!
//! 好的，我先看现有测试。
//! > Tokens: 1.2k sent, 300 received.
//! ```
//!
//! 规则：
//! - `#### ` 开头是**用户输入**（Aider 把整段 prompt 压在这一行）；
//! - `# aider chat started at …` 是会话开始时间；
//! - `> Tokens:` / `> Cost:` 是统计行，不是对话；
//! - 其余非空文本默认归属**助手**（`#### ` 之后的第一段起）。
//!
//! 这个格式没有工具调用与思考，解析结果只有正文与时间 —— 如实呈现，不编造。

use std::io::Read;
use std::path::PathBuf;

use super::{define_parser, parse_timestamp, Flavor, ParserConfig};
use crate::error::AcpResult;
use crate::transcript::{home_dir, Transcript, TranscriptMessage, TranscriptRole};

/// Aider 的历史文件既可能在 `$HOME`，也可能在项目根目录；
/// 后者无法全局发现（项目路径未知），由 daemon 传入 cwd 时再补。
pub(crate) fn single_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(home) = home_dir() {
        files.push(home.join(".aider.chat.history.md"));
    }
    files
}

/// 扫描根目录：`$HOME` 下极少数以 `.aider` 开头的目录（`--chat-history-file`
/// 指到自定义目录时会出现），深度只扫一层。
pub(crate) fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".aider"));
    }
    roots
}

/// 解析 Markdown 历史。
pub(crate) fn parse(
    reader: &mut dyn std::io::BufRead,
    transcript: &mut Transcript,
) -> AcpResult<()> {
    let mut buffer = String::new();
    let mut limited = reader.take(32 * 1024 * 1024);
    if let Err(error) = limited.read_to_string(&mut buffer) {
        return Err(crate::error::AcpError::transcript(
            transcript.source_path.clone(),
            format!("读取失败：{error}"),
        ));
    }

    let mut current: Option<TranscriptMessage> = None;
    let mut in_assistant = false;
    for line in buffer.lines() {
        let trimmed = line.trim_end();
        if let Some(header) = trimmed.strip_prefix("#### ") {
            flush(&mut current, transcript);
            let header = header.trim();
            let (created_at, prompt) = split_header(header);
            current = Some(TranscriptMessage {
                role: TranscriptRole::User,
                content: prompt,
                created_at,
                ..TranscriptMessage::default()
            });
            in_assistant = false;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# aider chat started at ") {
            if let Some(timestamp) =
                parse_timestamp(&serde_json::Value::String(rest.trim().to_string()))
            {
                transcript.updated_at = Some(timestamp);
            }
            continue;
        }
        if trimmed.starts_with("> Tokens:") || trimmed.starts_with("> Cost:") {
            continue;
        }
        if trimmed.trim().is_empty() {
            continue;
        }
        // 正文：第一次遇到非空文本时从用户消息切到助手消息。
        if !in_assistant {
            in_assistant = true;
            let created_at = current.as_ref().and_then(|message| message.created_at);
            flush(&mut current, transcript);
            current = Some(TranscriptMessage {
                role: TranscriptRole::Assistant,
                created_at,
                ..TranscriptMessage::default()
            });
        }
        if let Some(message) = current.as_mut() {
            if !message.content.is_empty() {
                message.content.push('\n');
            }
            message.content.push_str(trimmed);
        }
    }
    flush(&mut current, transcript);
    Ok(())
}

/// `#### 2025-01-01 12:00:00` 这类纯时间头不当作 prompt。
fn split_header(header: &str) -> (Option<i64>, String) {
    let looks_like_time = header.len() >= 16
        && header.as_bytes().get(4) == Some(&b'-')
        && header.as_bytes().get(10) == Some(&b' ');
    if looks_like_time {
        if let Some(timestamp) = parse_timestamp(&serde_json::Value::String(header.to_string())) {
            return (Some(timestamp), String::new());
        }
    }
    (None, header.to_string())
}

fn flush(message: &mut Option<TranscriptMessage>, transcript: &mut Transcript) {
    if let Some(message) = message.take() {
        if !message.is_empty() {
            transcript.messages.push(message);
        }
    }
}

define_parser!(
    AiderParser,
    ParserConfig {
        max_depth: 1,
        single_files: single_files(),
        ..ParserConfig::new(
            "aider",
            "Aider",
            roots(),
            vec![".md"],
            Flavor::AiderMarkdown,
        )
    }
);
