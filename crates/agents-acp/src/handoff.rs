//! 跨 Agent 交接：把一个 Agent 的历史会话打包成另一个 Agent 的起始上下文。
//!
//! 目标（docs/07 §3.3）：「选目标 Agent，生成新会话与首条上下文消息并启动」。
//! 所以这里产出的是**一段可以直接作为 prompt 发送的 Markdown**，外加一组可挂到
//! `MentionInput` 上的附件路径 —— 不是「把整个 JSONL 塞过去」。
//!
//! 保留策略：
//! - **最近 N 轮**：一轮 = 一条用户消息 + 其后到下一轮之前的助手消息；
//!   更早的消息被丢弃并计数（UI 上显示「已省略 K 条」）；
//! - **工具调用摘要**：保留窗口内的工具调用按 `名字（状态）：参数` 列一行，
//!   避免把上千行工具输出塞进 prompt；
//! - **未完成待办**：保留窗口内的 `- [ ]` 项与仍处于 `pending` / `running`
//!   状态的工具调用；
//! - **字符预算**：`max_chars` 是硬上限，超了从最早的消息开始丢，并在文末
//!   注明省略了多少条 —— 宁可少给上下文，也不能让目标 Agent 一开始就爆窗口。

use std::path::PathBuf;

use crate::error::{AcpError, AcpResult};
use crate::parsers::{format_epoch_ms, tool_summary_line};
use crate::transcript::{truncate_chars, Transcript, TranscriptMessage, TranscriptRole};

/// 交接模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffMode {
    /// 让目标 Agent **继续执行**未完成的工作（默认）。
    Continue,
    /// 只把历史当参考资料，不要求继续执行。
    ContextOnly,
}

impl HandoffMode {
    /// 稳定字符串（写进 `sessions` / UI）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::ContextOnly => "context_only",
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Continue => "继续执行",
            Self::ContextOnly => "仅作上下文",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Continue => {
                "请在上述上下文的基础上继续完成尚未完成的待办；已经做过的事情不要重复。"
            }
            Self::ContextOnly => {
                "请把上述内容当作参考资料；如果当前任务需要，可以引用其中的结论与文件路径。"
            }
        }
    }
}

/// 交接参数。
#[derive(Clone, Debug)]
pub struct HandoffOptions {
    /// 保留最近多少轮（一轮 = 一条用户消息及其后的助手回复）。
    pub recent_turns: usize,
    /// 是否附上工具调用摘要。
    pub include_tool_summary: bool,
    /// 是否附上未完成待办。
    pub include_open_todos: bool,
    /// prompt 的字符上限（硬上限）。
    pub max_chars: usize,
}

impl Default for HandoffOptions {
    fn default() -> Self {
        Self {
            recent_turns: 8,
            include_tool_summary: true,
            include_open_todos: true,
            max_chars: 24_000,
        }
    }
}

/// 一个要挂到 Composer 上的附件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffAttachment {
    /// 文件路径。
    pub path: PathBuf,
    /// 展示名。
    pub label: String,
    /// 为什么带上它（「源会话」「工具引用」）。
    pub reason: String,
}

/// 交接结果。
#[derive(Clone, Debug)]
pub struct HandoffBundle {
    /// 目标 Agent id。
    pub target_agent: String,
    /// 源 Agent id。
    pub source_agent: String,
    /// 直接可发送的 Markdown prompt。
    pub prompt_md: String,
    /// 建议附带的文件。
    pub attachments: Vec<HandoffAttachment>,
    /// 保留的消息条数。
    pub retained_messages: usize,
    /// 因轮数/字符预算被丢弃的消息条数。
    pub dropped_messages: usize,
    /// 提取出的未完成待办。
    pub open_todos: Vec<String>,
}

impl HandoffBundle {
    /// prompt 的字符数（UI 上显示「将发送 N 字」）。
    pub fn prompt_chars(&self) -> usize {
        self.prompt_md.chars().count()
    }
}

/// 生成交接包。
///
/// 纯函数：不读盘（除附件存在性检查）、不联网，便于单测与回放。
pub fn handoff(
    transcript: &Transcript,
    target_agent: &str,
    mode: HandoffMode,
    options: &HandoffOptions,
) -> HandoffBundle {
    let total = transcript.messages.len();
    let start = retain_start(&transcript.messages, options.recent_turns);
    let retained = &transcript.messages[start..];

    let open_todos = if options.include_open_todos {
        collect_open_todos(retained)
    } else {
        Vec::new()
    };

    let tool_lines: Vec<String> = if options.include_tool_summary {
        retained
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .map(tool_summary_line)
            .collect()
    } else {
        Vec::new()
    };

    let header = build_header(
        transcript,
        target_agent,
        mode,
        retained.len(),
        total - retained.len(),
    );
    let tool_section = if tool_lines.is_empty() {
        String::new()
    } else {
        format!("## 工具调用摘要\n\n{}\n\n", tool_lines.join("\n"))
    };
    let todo_section = if open_todos.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = open_todos
            .iter()
            .map(|todo| format!("- [ ] {todo}"))
            .collect();
        format!("## 未完成的待办\n\n{}\n\n", items.join("\n"))
    };

    let mut prompt = String::new();
    prompt.push_str(&header);
    prompt.push_str(&tool_section);
    prompt.push_str(&todo_section);
    prompt.push_str(&format!(
        "## 最近 {} 轮对话\n\n",
        options.recent_turns.min(count_user_turns(retained).max(1))
    ));

    let mut rendered: Vec<String> = Vec::new();
    for message in retained {
        rendered.push(render_message(message));
    }
    // 超预算：从最早一条开始丢，直到装下（至少保留最后一条）。
    let mut dropped_by_budget = 0usize;
    while rendered.len() > 1 {
        let candidate = format!(
            "{prompt}{}\n\n{}",
            rendered.join("\n\n"),
            mode.instruction()
        );
        if candidate.chars().count() <= options.max_chars {
            break;
        }
        rendered.remove(0);
        dropped_by_budget += 1;
    }
    prompt.push_str(&rendered.join("\n\n"));
    prompt.push_str("\n\n");
    prompt.push_str("---\n\n");
    prompt.push_str(mode.instruction());
    if dropped_by_budget > 0 {
        prompt.push_str(&format!(
            "\n\n（为控制长度，已从最早的对话开始省略 {dropped_by_budget} 条消息。）"
        ));
    }
    prompt.push('\n');

    // 硬上限兜底：极端情况下（单条消息就超长）直接按字符截断。
    if prompt.chars().count() > options.max_chars {
        prompt = truncate_chars(&prompt, options.max_chars);
    }

    let attachments = collect_attachments(transcript, retained);

    HandoffBundle {
        target_agent: target_agent.to_string(),
        source_agent: transcript.agent_id.clone(),
        prompt_md: prompt,
        attachments,
        retained_messages: retained.len(),
        dropped_messages: (total - retained.len()) + dropped_by_budget,
        open_todos,
    }
}

/// 带前置校验的交接入口（daemon 面向用户的路径用它）。
///
/// [`handoff`] 本身是纯渲染函数：空 transcript 也能产出「一段空上下文」的
/// prompt，不会报错。但「把空会话交接给另一个 Agent」几乎总是调用方的 bug
/// （源会话选错、消息还没落库），继续生成只会让目标 Agent 收到一段无意义提示。
/// 所以这里显式拒绝，并给出可以直接展示的中文原因。
///
/// 成功时结果与 [`handoff`] 完全一致（同一个渲染实现）。
pub fn handoff_checked(
    transcript: &Transcript,
    target_agent: &str,
    mode: HandoffMode,
    options: &HandoffOptions,
) -> AcpResult<HandoffBundle> {
    if target_agent.trim().is_empty() {
        return Err(AcpError::config("交接目标 Agent 不能为空"));
    }
    if transcript.messages.is_empty() {
        let source = if transcript.agent_id.trim().is_empty() {
            "未知 Agent"
        } else {
            transcript.agent_id.trim()
        };
        return Err(AcpError::config(format!(
            "源会话（{source}）没有可交接的消息"
        )));
    }
    Ok(handoff(transcript, target_agent, mode, options))
}

/// 保留窗口的起始下标。
fn retain_start(messages: &[TranscriptMessage], turns: usize) -> usize {
    let turns = turns.max(1);
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == TranscriptRole::User)
        .map(|(index, _)| index)
        .collect();
    if user_indices.is_empty() {
        // 没有用户消息（例如只导入了助手片段）：按条数保留最近 2×turns 条。
        return messages.len().saturating_sub(turns.saturating_mul(2));
    }
    if user_indices.len() <= turns {
        return 0;
    }
    user_indices[user_indices.len() - turns]
}

fn count_user_turns(messages: &[TranscriptMessage]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == TranscriptRole::User)
        .count()
}

fn build_header(
    transcript: &Transcript,
    target_agent: &str,
    mode: HandoffMode,
    retained: usize,
    dropped: usize,
) -> String {
    let updated = transcript
        .updated_at
        .map(format_epoch_ms)
        .unwrap_or_else(|| "未知".to_string());
    let mut header = String::new();
    header.push_str(&format!(
        "# 会话交接：{} → {}\n\n",
        transcript.agent_id, target_agent
    ));
    header.push_str("## 来源\n\n");
    header.push_str(&format!("- 源 Agent：`{}`\n", transcript.agent_id));
    header.push_str(&format!(
        "- 会话标题：{}\n",
        if transcript.title.trim().is_empty() {
            "（未命名）"
        } else {
            transcript.title.trim()
        }
    ));
    header.push_str(&format!(
        "- 源文件：`{}`\n",
        transcript.source_path.display()
    ));
    header.push_str(&format!("- 最后更新：{updated}\n"));
    header.push_str(&format!("- 交接模式：{}\n", mode.label()));
    header.push_str(&format!("- 保留最近 {retained} 条消息"));
    if dropped > 0 {
        header.push_str(&format!("（更早的 {dropped} 条已省略）"));
    }
    header.push_str("\n\n");
    header
}

fn render_message(message: &TranscriptMessage) -> String {
    let label = match message.role {
        TranscriptRole::User => "用户",
        TranscriptRole::Assistant => "助手",
        TranscriptRole::System => "系统",
        TranscriptRole::Tool => "工具",
    };
    let mut text = format!("### {label}\n\n");
    if let Some(created_at) = message.created_at {
        text.push_str(&format!("> {}\n\n", format_epoch_ms(created_at)));
    }
    let content = message.content.trim();
    if content.is_empty() {
        text.push_str("（无正文）\n");
    } else {
        text.push_str(content);
        text.push('\n');
    }
    if !message.tool_calls.is_empty() {
        let names: Vec<&str> = message
            .tool_calls
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        text.push_str(&format!("\n工具调用：{}\n", names.join("、")));
    }
    if !message.thinking.trim().is_empty() {
        text.push_str(&format!(
            "\n<details><summary>思考过程（{} 字）</summary>\n\n{}\n\n</details>\n",
            message.thinking.chars().count(),
            truncate_chars(message.thinking.trim(), 1200)
        ));
    }
    text
}

/// 未完成待办：勾选清单 + 仍在运行的工具调用。
fn collect_open_todos(messages: &[TranscriptMessage]) -> Vec<String> {
    let mut todos: Vec<String> = Vec::new();
    for message in messages {
        for line in message.content.lines() {
            let trimmed = line.trim();
            for prefix in ["- [ ]", "* [ ]", "+ [ ]", "[ ]"] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    push_unique(&mut todos, rest.trim());
                    break;
                }
            }
            for prefix in ["TODO:", "待办：", "待办:"] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    push_unique(&mut todos, rest.trim());
                    break;
                }
            }
        }
        for tool in &message.tool_calls {
            if tool.is_open() {
                push_unique(&mut todos, &format!("完成工具调用：{}", tool.summary()));
            }
        }
    }
    todos
}

fn push_unique(todos: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 200 {
        return;
    }
    if !todos.iter().any(|existing| existing == value) {
        todos.push(value.to_string());
    }
}

/// 附件：源 transcript + 工具调用里引用且真实存在的文件（最多 8 个）。
fn collect_attachments(
    transcript: &Transcript,
    messages: &[TranscriptMessage],
) -> Vec<HandoffAttachment> {
    let mut attachments = vec![HandoffAttachment {
        path: transcript.source_path.clone(),
        label: "源会话记录".to_string(),
        reason: "源会话".to_string(),
    }];
    if !transcript.source_path.exists() {
        attachments.clear();
    }

    const PATH_KEYS: [&str; 5] = ["path", "file_path", "filePath", "file", "filename"];
    let mut seen: Vec<PathBuf> = Vec::new();
    for message in messages {
        for tool in &message.tool_calls {
            let Some(input) = tool.input.as_ref().and_then(|value| value.as_object()) else {
                continue;
            };
            for key in PATH_KEYS {
                let Some(text) = input.get(key).and_then(|value| value.as_str()) else {
                    continue;
                };
                let path = PathBuf::from(text);
                if !path.is_absolute() || !path.exists() || seen.contains(&path) {
                    continue;
                }
                seen.push(path.clone());
                attachments.push(HandoffAttachment {
                    path: path.clone(),
                    label: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string()),
                    reason: format!("工具 `{}` 引用", tool.name),
                });
                if attachments.len() >= 9 {
                    return attachments;
                }
            }
        }
    }
    attachments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_transcript_is_rejected_with_a_clear_error() -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::new("claude-code", "/tmp/nonexistent-transcript.jsonl");
        let error = handoff_checked(
            &transcript,
            "codex",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        )
        .err()
        .ok_or("空 transcript 必须被拒绝")?;
        assert!(
            error.to_string().contains("没有可交接的消息"),
            "错误要说清原因：{error}"
        );
        assert!(
            error.to_string().contains("claude-code"),
            "错误要点名源 Agent：{error}"
        );

        // 纯渲染入口保持宽容（供预览/历史回放调用），但不产出任何消息。
        let bundle = handoff(
            &transcript,
            "codex",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        );
        assert_eq!(bundle.retained_messages, 0);
        assert_eq!(bundle.dropped_messages, 0);
        Ok(())
    }

    #[test]
    fn empty_target_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::from_messages(
            "claude-code",
            "交接",
            vec![("user", "继续修登录", Some(1_000i64))],
        );
        let error = handoff_checked(
            &transcript,
            "   ",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        )
        .err()
        .ok_or("空目标必须被拒绝")?;
        assert!(error.to_string().contains("目标 Agent 不能为空"));
        Ok(())
    }

    #[test]
    fn non_empty_transcript_hands_off_through_the_same_renderer(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::from_messages(
            "claude-code",
            "修登录",
            vec![
                ("user", "点提交没反应", Some(1_000i64)),
                ("assistant", "我先看日志", Some(2_000i64)),
            ],
        );
        let checked = handoff_checked(
            &transcript,
            "codex",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        )?;
        let plain = handoff(
            &transcript,
            "codex",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        );
        assert_eq!(checked.prompt_md, plain.prompt_md);
        assert_eq!(checked.retained_messages, 2);
        assert!(checked.prompt_md.contains("点提交没反应"));
        assert!(checked.prompt_md.contains("继续完成尚未完成的待办"));
        Ok(())
    }
}
