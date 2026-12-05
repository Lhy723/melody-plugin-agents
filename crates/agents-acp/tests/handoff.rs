//! 跨 Agent 交接测试。

use std::error::Error;

mod support;

use agents_acp::handoff::{handoff, HandoffMode, HandoffOptions};
use agents_acp::transcript::{Transcript, TranscriptMessage, TranscriptRole, TranscriptToolCall};
use support::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

fn sample_transcript(dir: &TempDir) -> Result<Transcript, Box<dyn Error>> {
    let source = dir.path().join("session.jsonl");
    std::fs::write(&source, "{}\n")?;
    let referenced = dir.path().join("src").join("lib.rs");
    std::fs::create_dir_all(dir.path().join("src"))?;
    std::fs::write(&referenced, "fn main() {}")?;

    let mut transcript = Transcript::new("claude-code", source);
    transcript.title = "重构 ACP 客户端".to_string();
    for turn in 0..6 {
        let mut user = TranscriptMessage::text(TranscriptRole::User, format!("第 {turn} 轮需求"));
        user.created_at = Some(1_767_261_600_000 + turn as i64 * 1000);
        transcript.messages.push(user);

        let mut assistant =
            TranscriptMessage::text(TranscriptRole::Assistant, format!("第 {turn} 轮回复"));
        assistant.thinking = "（思考）".to_string();
        assistant.created_at = Some(1_767_261_600_500 + turn as i64 * 1000);
        if turn == 5 {
            assistant
                .content
                .push_str("\n- [ ] 给 fork 补一个测试\n- [ ] 更新 docs/06");
            assistant.tool_calls.push(TranscriptToolCall {
                call_id: Some("call-1".to_string()),
                name: "Read".to_string(),
                input: Some(serde_json::json!({ "path": referenced.to_string_lossy() })),
                output: Some(serde_json::json!("fn main() {}")),
                status: Some("completed".to_string()),
            });
            assistant.tool_calls.push(TranscriptToolCall {
                call_id: Some("call-2".to_string()),
                name: "Bash".to_string(),
                input: Some(serde_json::json!({ "command": "cargo test" })),
                output: None,
                status: Some("in_progress".to_string()),
            });
        }
        transcript.messages.push(assistant);
    }
    transcript.updated_at = Some(1_767_261_700_000);
    Ok(transcript)
}

#[test]
fn handoff_keeps_only_the_last_n_turns() -> TestResult {
    let dir = TempDir::new("handoff-turns")?;
    let transcript = sample_transcript(&dir)?;
    let bundle = handoff(
        &transcript,
        "codex",
        HandoffMode::Continue,
        &HandoffOptions {
            recent_turns: 2,
            ..HandoffOptions::default()
        },
    );

    assert_eq!(bundle.source_agent, "claude-code");
    assert_eq!(bundle.target_agent, "codex");
    // 2 轮 = 4 条消息。
    assert_eq!(bundle.retained_messages, 4);
    assert_eq!(bundle.dropped_messages, 8);
    assert!(bundle.prompt_md.contains("第 5 轮需求"));
    assert!(!bundle.prompt_md.contains("第 0 轮需求"));
    assert!(
        bundle.prompt_md.contains("codex"),
        "目标 Agent 必须出现在提示词里"
    );
    assert!(bundle.prompt_md.contains("claude-code"));
    Ok(())
}

#[test]
fn handoff_includes_tool_summary_and_open_todos() -> TestResult {
    let dir = TempDir::new("handoff-tools")?;
    let transcript = sample_transcript(&dir)?;
    let bundle = handoff(
        &transcript,
        "codex",
        HandoffMode::Continue,
        &HandoffOptions {
            recent_turns: 1,
            ..HandoffOptions::default()
        },
    );

    assert!(bundle.prompt_md.contains("工具调用摘要"));
    assert!(bundle.prompt_md.contains("`Read`"));
    assert!(
        bundle.prompt_md.contains("cargo test"),
        "工具参数应该进摘要"
    );
    assert!(bundle.prompt_md.contains("未完成的待办"));
    assert!(bundle
        .open_todos
        .iter()
        .any(|todo| todo.contains("给 fork 补一个测试")));
    assert!(
        bundle
            .open_todos
            .iter()
            .any(|todo| todo.contains("完成工具调用")),
        "运行中的工具应算作未完成"
    );
    Ok(())
}

#[test]
fn handoff_respects_the_character_budget() -> TestResult {
    let dir = TempDir::new("handoff-budget")?;
    let transcript = sample_transcript(&dir)?;
    let bundle = handoff(
        &transcript,
        "codex",
        HandoffMode::ContextOnly,
        &HandoffOptions {
            recent_turns: 6,
            max_chars: 600,
            ..HandoffOptions::default()
        },
    );
    assert!(
        bundle.prompt_chars() <= 620,
        "prompt 超预算：{}",
        bundle.prompt_chars()
    );
    assert!(bundle.dropped_messages > 0, "超预算时必须丢弃更早的消息");
    Ok(())
}

#[test]
fn handoff_attaches_existing_referenced_files_only() -> TestResult {
    let dir = TempDir::new("handoff-files")?;
    let transcript = sample_transcript(&dir)?;
    let mut transcript = transcript;
    transcript.messages[11].tool_calls.push(TranscriptToolCall {
        call_id: None,
        name: "Read".to_string(),
        input: Some(serde_json::json!({ "path": "/definitely/not/here.txt" })),
        output: None,
        status: None,
    });

    let bundle = handoff(
        &transcript,
        "codex",
        HandoffMode::Continue,
        &HandoffOptions {
            recent_turns: 2,
            ..HandoffOptions::default()
        },
    );
    assert!(bundle
        .attachments
        .iter()
        .any(|attachment| attachment.reason == "源会话"));
    assert!(bundle
        .attachments
        .iter()
        .any(|attachment| attachment.label == "lib.rs"));
    assert!(
        !bundle
            .attachments
            .iter()
            .any(|attachment| attachment.path == std::path::Path::new("/definitely/not/here.txt")),
        "不存在的文件不能作为附件"
    );
    Ok(())
}

#[test]
fn context_only_mode_says_not_to_continue_work() -> TestResult {
    let dir = TempDir::new("handoff-mode")?;
    let transcript = sample_transcript(&dir)?;
    let bundle = handoff(
        &transcript,
        "gemini",
        HandoffMode::ContextOnly,
        &HandoffOptions::default(),
    );
    assert!(bundle.prompt_md.contains("参考资料"));
    assert!(!bundle.prompt_md.contains("继续完成尚未完成"));
    assert_eq!(HandoffMode::ContextOnly.as_str(), "context_only");
    Ok(())
}
