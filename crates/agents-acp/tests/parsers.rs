//! 26 个会话解析器的 fixture 测试。

use std::error::Error;
use std::path::{Path, PathBuf};

use agents_acp::parsers::all_parsers;
use agents_acp::parsers::{
    format_epoch_ms, parse_timestamp, AiderParser, ClaudeCodeParser, ClineParser, CodexParser,
    CursorParser, GeminiParser, GooseParser, OpenCodeParser, QwenParser, RooParser,
};
use agents_acp::registry::AgentRegistry;
use agents_acp::transcript::{TranscriptParser, TranscriptRole};

type TestResult = Result<(), Box<dyn Error>>;

fn fixture(agent: &str, relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(agent)
        .join(relative)
}

/// 每个 Agent 的 fixture 相对路径（缺一个，覆盖测试就会失败）。
fn fixture_for(agent_id: &str) -> Option<&'static str> {
    Some(match agent_id {
        "claude-code" => "projects/-tmp-demo/session.jsonl",
        "codex" => "sessions/2026/01/01/rollout-1.jsonl",
        "gemini" => "tmp/proj/chats/session-1.json",
        "qwen" => "tmp/proj/chats/session-1.json",
        "cursor" => "chatSessions/abc.json",
        "cline" => "tasks/t1/api_conversation_history.json",
        "roo" => "tasks/t1/api_conversation_history.json",
        "opencode" => "storage/message/ses_1/msg_2.json",
        "aider" => ".aider.chat.history.md",
        "goose" => "sessions/s1.jsonl",
        "copilot" | "droid" | "trae" | "zcode" | "minimax" | "hermes" | "pi" | "kimi"
        | "openclaw" | "command-code" => "sessions/s1.jsonl",
        "kiro" | "qoder" | "grok" | "crush" | "amp" | "antigravity" => "sessions/s1.json",
        _ => return None,
    })
}

#[test]
fn all_parsers_cover_twenty_agents_with_unique_ids() -> TestResult {
    let parsers = all_parsers();
    assert!(
        parsers.len() >= 20,
        "解析器必须 ≥20 个，实际 {}",
        parsers.len()
    );

    let mut ids = std::collections::HashSet::new();
    for parser in &parsers {
        assert!(
            ids.insert(parser.agent_id()),
            "解析器 id 重复：{}",
            parser.agent_id()
        );
        assert!(!parser.display_name().trim().is_empty());
        assert!(!parser.extensions().is_empty());
    }
    Ok(())
}

/// 只提供本地历史、没有 ACP 入口的 Agent：它们不注册预设（否则就是假预设）。
const HISTORY_ONLY_AGENTS: [&str; 1] = ["aider"];

#[test]
fn every_parser_has_a_preset_and_a_fixture() -> TestResult {
    let registry = AgentRegistry::builtin();
    for parser in all_parsers() {
        let id = parser.agent_id();
        if !HISTORY_ONLY_AGENTS.contains(&id) {
            assert!(
                registry.resolve(id).is_some(),
                "解析器 `{id}` 在注册表里没有同名预设（若确实没有 ACP 入口，请加入 HISTORY_ONLY_AGENTS）"
            );
        }
        let relative = fixture_for(id).ok_or_else(|| format!("解析器 `{id}` 缺少 fixture 映射"))?;
        let path = fixture(id, relative);
        assert!(path.exists(), "fixture 不存在：{}", path.display());
    }
    Ok(())
}

#[test]
fn parsers_extract_messages_from_each_fixture() -> TestResult {
    for parser in all_parsers() {
        let relative = fixture_for(parser.agent_id())
            .ok_or_else(|| format!("解析器 `{}` 缺少 fixture", parser.agent_id()))?;
        let transcript = parser.parse_file(&fixture(parser.agent_id(), relative))?;
        assert_eq!(transcript.agent_id, parser.agent_id());
        assert!(
            !transcript.messages.is_empty(),
            "解析器 `{}` 没有解析出任何消息",
            parser.agent_id()
        );
        assert!(
            !transcript.title.trim().is_empty(),
            "解析器 `{}` 没有产出标题",
            parser.agent_id()
        );
        let mut previous: Option<i64> = None;
        for message in &transcript.messages {
            if let (Some(previous), Some(current)) = (previous, message.created_at) {
                assert!(
                    previous <= current,
                    "解析器 `{}` 的消息没有按时间升序：{previous} > {current}",
                    parser.agent_id()
                );
            }
            previous = message.created_at.or(previous);
        }
    }
    Ok(())
}

#[test]
fn claude_code_parses_summary_thinking_tools_and_bad_lines() -> TestResult {
    let transcript = ClaudeCodeParser::new()
        .parse_file(&fixture("claude-code", "projects/-tmp-demo/session.jsonl"))?;
    assert_eq!(transcript.title, "给解析器补测试");
    assert_eq!(transcript.messages.len(), 3);
    assert_eq!(transcript.skipped_lines, 1, "坏行必须被计数而不是整体失败");

    let assistant = transcript
        .messages
        .iter()
        .find(|message| message.role == TranscriptRole::Assistant)
        .ok_or("缺少助手消息")?;
    assert!(assistant.content.contains("先读一下测试文件"));
    assert!(assistant.thinking.contains("先看看现有测试"));
    let tool = assistant.tool_calls.first().ok_or("缺少工具调用")?;
    assert_eq!(tool.name, "Read");
    assert_eq!(tool.status.as_deref(), Some("completed"));
    assert!(tool.output.is_some(), "tool_result 应该回填到 tool_use");
    Ok(())
}

#[test]
fn codex_parses_reasoning_and_function_calls() -> TestResult {
    let transcript =
        CodexParser::new().parse_file(&fixture("codex", "sessions/2026/01/01/rollout-1.jsonl"))?;
    assert_eq!(transcript.messages.len(), 3, "event_msg 不能重复计数");
    assert_eq!(transcript.messages[0].role, TranscriptRole::User);
    assert!(transcript.messages[1].thinking.contains("先 cargo test"));
    let tool = transcript.messages[1]
        .tool_calls
        .first()
        .ok_or("缺少 shell 工具调用")?;
    assert_eq!(tool.name, "shell");
    assert!(
        tool.input
            .as_ref()
            .and_then(|input| input.get("command"))
            .is_some(),
        "arguments 字符串应该被解析成 JSON"
    );
    assert!(tool.output.is_some());
    Ok(())
}

#[test]
fn gemini_and_qwen_parse_thoughts_and_tool_calls() -> TestResult {
    let gemini =
        GeminiParser::new().parse_file(&fixture("gemini", "tmp/proj/chats/session-1.json"))?;
    assert_eq!(gemini.messages.len(), 3);
    assert!(gemini.messages[1].thinking.contains("分析：先看签名"));
    assert_eq!(gemini.messages[2].tool_calls[0].name, "read_file");
    assert!(gemini.messages[2].tool_calls[0].output.is_some());

    let qwen = QwenParser::new().parse_file(&fixture("qwen", "tmp/proj/chats/session-1.json"))?;
    assert_eq!(qwen.messages.len(), 2);
    assert_eq!(qwen.messages[1].role, TranscriptRole::Assistant);
    assert_eq!(qwen.messages[1].tool_calls[0].name, "edit_file");
    Ok(())
}

#[test]
fn cline_and_roo_parse_anthropic_blocks() -> TestResult {
    let cline = ClineParser::new()
        .parse_file(&fixture("cline", "tasks/t1/api_conversation_history.json"))?;
    assert_eq!(
        cline.messages.len(),
        3,
        "只有 tool_result 的 user 消息不应产生空壳"
    );
    assert_eq!(cline.messages[1].tool_calls[0].name, "str_replace_editor");
    assert_eq!(
        cline.messages[1].tool_calls[0].status.as_deref(),
        Some("completed")
    );

    let roo =
        RooParser::new().parse_file(&fixture("roo", "tasks/t1/api_conversation_history.json"))?;
    assert_eq!(roo.messages.len(), 2);
    assert!(roo.messages[1].thinking.contains("先看循环"));
    Ok(())
}

#[test]
fn cursor_parses_request_response_pairs() -> TestResult {
    let transcript = CursorParser::new().parse_file(&fixture("cursor", "chatSessions/abc.json"))?;
    assert_eq!(transcript.messages.len(), 4);
    assert_eq!(transcript.messages[0].content, "帮我改个 bug");
    assert!(transcript.messages[1].content.contains("改好了"));
    Ok(())
}

#[test]
fn opencode_joins_adjacent_part_files() -> TestResult {
    let transcript = OpenCodeParser::new()
        .parse_file(&fixture("opencode", "storage/message/ses_1/msg_2.json"))?;
    assert_eq!(transcript.messages.len(), 1);
    let message = &transcript.messages[0];
    assert_eq!(message.role, TranscriptRole::Assistant);
    assert!(message.content.contains("我看了下代码"));
    assert!(message.thinking.contains("先看 src 目录"));
    assert_eq!(message.tool_calls[0].name, "bash");
    assert_eq!(message.tool_calls[0].status.as_deref(), Some("completed"));
    Ok(())
}

#[test]
fn aider_parses_markdown_history() -> TestResult {
    let transcript = AiderParser::new().parse_file(&fixture("aider", ".aider.chat.history.md"))?;
    assert_eq!(transcript.messages.len(), 4);
    assert_eq!(transcript.messages[0].role, TranscriptRole::User);
    assert_eq!(transcript.messages[0].content, "帮我重命名这个函数");
    assert!(transcript.messages[1].content.contains("parse_session"));
    // `> Tokens:` 统计行不能混进正文。
    assert!(!transcript.messages[1].content.contains("Tokens"));
    Ok(())
}

#[test]
fn goose_links_tool_results_across_messages() -> TestResult {
    let transcript = GooseParser::new().parse_file(&fixture("goose", "sessions/s1.jsonl"))?;
    assert_eq!(transcript.messages.len(), 2);
    let tool = transcript.messages[1]
        .tool_calls
        .first()
        .ok_or("缺少 shell 工具调用")?;
    assert_eq!(tool.name, "shell");
    assert!(tool.output.is_some(), "tool_result 应该配对到 tool_use");
    Ok(())
}

#[test]
fn generic_jsonl_family_parses_openai_style_tool_calls() -> TestResult {
    // 形态族是共享引擎：工具解析用带完整 OpenAI tool_calls 的两个 fixture 验证。
    for agent in ["copilot", "droid"] {
        let parser = agents_acp::parser_for(agent).ok_or_else(|| format!("缺少解析器 {agent}"))?;
        let transcript = parser.parse_file(&fixture(agent, "sessions/s1.jsonl"))?;
        assert!(!transcript.messages.is_empty(), "{agent} 没有消息");
        let tool = transcript
            .messages
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .next()
            .cloned()
            .ok_or_else(|| format!("{agent} 没有解析出工具调用"))?;
        assert_eq!(tool.name, "read_file", "{agent} 的工具名解析错了");
        assert!(
            tool.input
                .as_ref()
                .and_then(|input| input.get("path"))
                .is_some(),
            "{agent} 的 function.arguments 没有被解析"
        );
    }

    // 其余同族 Agent：确认各自的根目录/配置能解析出自己的 fixture。
    for agent in [
        "trae",
        "zcode",
        "minimax",
        "hermes",
        "pi",
        "kimi",
        "openclaw",
        "command-code",
    ] {
        let parser = agents_acp::parser_for(agent).ok_or_else(|| format!("缺少解析器 {agent}"))?;
        let transcript = parser.parse_file(&fixture(agent, "sessions/s1.jsonl"))?;
        assert!(
            transcript.messages.len() >= 2,
            "{agent} 消息太少：{}",
            transcript.messages.len()
        );
        assert_eq!(transcript.messages[0].role, TranscriptRole::User, "{agent}");
    }
    Ok(())
}

#[test]
fn generic_json_family_extracts_titles_and_tools() -> TestResult {
    for agent in ["kiro", "qoder", "grok", "crush", "amp", "antigravity"] {
        let parser = agents_acp::parser_for(agent).ok_or_else(|| format!("缺少解析器 {agent}"))?;
        let transcript = parser.parse_file(&fixture(agent, "sessions/s1.json"))?;
        assert_eq!(transcript.title, "重构 ACP 客户端", "{agent} 标题解析错了");
        assert!(transcript.messages.len() >= 2, "{agent} 消息太少");
        for message in &transcript.messages {
            for tool in &message.tool_calls {
                if tool.name == "edit_file" {
                    assert!(tool.output.is_some(), "{agent} 的工具结果没有配对");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn transcript_orders_messages_and_survives_bad_lines() -> TestResult {
    let input = concat!(
        "{\"role\":\"assistant\",\"content\":\"第二句\",\"timestamp\":\"2026-01-01T10:00:02Z\"}\n",
        "not-json\n",
        "{\"role\":\"user\",\"content\":\"第一句\",\"timestamp\":\"2026-01-01T10:00:01Z\"}\n",
    );
    let parser = agents_acp::parser_for("copilot").ok_or("缺少 copilot 解析器")?;
    let mut reader = std::io::BufReader::new(input.as_bytes());
    let transcript = parser.parse_reader(&mut reader, Path::new("mem.jsonl"))?;
    assert_eq!(transcript.skipped_lines, 1);
    assert_eq!(transcript.messages.len(), 2);
    assert_eq!(transcript.messages[0].content, "第一句");
    assert_eq!(transcript.messages[1].content, "第二句");
    Ok(())
}

#[test]
fn timestamps_accept_seconds_millis_and_rfc3339() -> TestResult {
    let seconds = parse_timestamp(&serde_json::json!(1_767_261_600)).ok_or("秒级时间戳解析失败")?;
    let millis =
        parse_timestamp(&serde_json::json!(1_767_261_600_000_i64)).ok_or("毫秒时间戳解析失败")?;
    let rfc = parse_timestamp(&serde_json::json!("2026-01-01T10:00:00+08:00"))
        .ok_or("RFC3339 解析失败")?;
    assert_eq!(seconds, millis);
    // +08:00 的 10:00 == 02:00 UTC == 1767232800 秒。
    assert_eq!(rfc, 1_767_232_800_000);
    assert_eq!(format_epoch_ms(millis), "2026-01-01 10:00:00 UTC");
    Ok(())
}

/// 导入时要把源 Agent 的原生会话 id 读出来：这是「原地续接」的唯一凭据。
#[test]
fn parsers_capture_the_native_session_id() -> Result<(), Box<dyn std::error::Error>> {
    let cases = [
        ("claude-code", "projects/-tmp-demo/session.jsonl", "sess-1"),
        ("gemini", "tmp/proj/chats/session-1.json", "gemini-1"),
        ("qwen", "tmp/proj/chats/session-1.json", "qwen-1"),
    ];
    for (agent, relative, expected) in cases {
        let path = fixture(agent, relative);
        let parser =
            agents_acp::parser_for(agent).ok_or_else(|| format!("找不到 `{agent}` 的解析器"))?;
        let transcript = parser.parse_file(&path)?;
        assert_eq!(
            transcript.native_session_id.as_deref(),
            Some(expected),
            "`{agent}` 必须从文件里读出原生会话 id"
        );
    }
    Ok(())
}
