//! ACP 客户端的端到端测试（内存双工 Mock Agent，不依赖外部可执行文件）。

mod support;

use std::time::Duration;

use agents_acp::testing::{MockBehavior, MockSession, MockToolCall};
use agents_acp::{
    AcpClient, AcpError, ForkMethod, ForkOptions, PromptPart, SessionEvent, SessionHandle,
    SteerOutcome, StopReason,
};
use serde_json::json;

use support::{collect_turn, config, content_text, wait_until, TempDir};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn start(
    behavior: MockBehavior,
    dir: &TempDir,
) -> Result<(AcpClient, SessionHandle, MockSession), Box<dyn std::error::Error>> {
    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, handle) = AcpClient::spawn_with_stdio(config(dir.path()), reader, writer).await?;
    Ok((client, handle, mock))
}

#[tokio::test(flavor = "multi_thread")]
async fn initialize_and_session_new_reports_capabilities() -> TestResult {
    let dir = TempDir::new("init")?;
    let (client, handle, mock) = start(MockBehavior::default(), &dir).await?;

    assert_eq!(handle.session_id, "mock-session-1");
    assert_eq!(client.session_id(), "mock-session-1");
    let capabilities = client.agent_capabilities();
    assert!(capabilities.load_session);
    assert!(capabilities.prompt_capabilities.image);
    assert!(client.initialize_result().is_some());

    let requests = mock.requests_of("initialize");
    let params = requests.first().ok_or("没有收到 initialize")?;
    assert_eq!(
        params.params["clientCapabilities"]["fs"]["readTextFile"],
        true
    );
    assert_eq!(
        params.params["clientCapabilities"]["fs"]["writeTextFile"],
        true
    );
    assert_eq!(params.params["clientCapabilities"]["terminal"], true);

    let created = mock.requests_of("session/new");
    assert_eq!(created.len(), 1);
    assert!(created[0].params["cwd"].is_string());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn prompt_streams_chunks_in_order() -> TestResult {
    let dir = TempDir::new("stream")?;
    let behavior = MockBehavior {
        chunks: vec![
            "第一段".to_string(),
            "第二段".to_string(),
            "第三段".to_string(),
        ],
        thoughts: Vec::new(),
        ..MockBehavior::default()
    };
    let (client, mut handle, _mock) = start(behavior, &dir).await?;

    let outcome = client.prompt(vec![PromptPart::text("你好")]).await?;
    assert_eq!(outcome.stop_reason, StopReason::EndTurn);
    assert_eq!(outcome.usage.map(|usage| usage.output_tokens), Some(34));

    let events = collect_turn(&mut handle, Duration::from_secs(2)).await?;
    assert_eq!(content_text(&events), "第一段第二段第三段");
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::TurnFinished { .. })));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn thinking_and_tool_calls_flow_through() -> TestResult {
    let dir = TempDir::new("tools")?;
    let behavior = MockBehavior {
        thoughts: vec!["先读文件".to_string()],
        tool_calls: vec![MockToolCall::read("call-1", "src/main.rs")],
        ..MockBehavior::default()
    };
    let (client, mut handle, _mock) = start(behavior, &dir).await?;
    client.prompt(vec![PromptPart::text("读一下")]).await?;
    let events = collect_turn(&mut handle, Duration::from_secs(2)).await?;

    let thoughts: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ThoughtDelta { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(thoughts, vec!["先读文件".to_string()]);

    let tool_calls: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCall { tool_call } => Some(tool_call.tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls, vec!["call-1".to_string()]);

    let updates: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCallUpdate { update } => update
                .status
                .as_ref()
                .map(|status| status.as_str().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(updates, vec!["completed".to_string()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_roundtrip_continues_the_turn() -> TestResult {
    let dir = TempDir::new("permission")?;
    let behavior = MockBehavior {
        chunks: vec!["改之前".to_string(), "改之后".to_string()],
        ask_permission: true,
        ..MockBehavior::default()
    };
    let (client, mut handle, mut mock) = start(behavior, &dir).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("写文件")]).await });

    let request_id = loop {
        let event = tokio::time::timeout(Duration::from_secs(3), handle.events.recv())
            .await
            .map_err(|_| "等待权限请求超时")?
            .ok_or("事件通道关闭")?;
        if let SessionEvent::PermissionRequest {
            request_id: id,
            request,
        } = event
        {
            assert_eq!(request.options.len(), 3);
            assert_eq!(request.tool_call.tool_call_id, "tool-perm-1");
            break id;
        }
    };
    client
        .respond_permission(request_id, "allow-once".to_string())
        .await?;

    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "等待回合结束超时")?;
    let outcome = joined.map_err(|error| error.to_string())??;
    assert_eq!(outcome.stop_reason, StopReason::EndTurn);

    let reply = mock.take_permission_reply().ok_or("Mock 没收到审批结论")?;
    assert_eq!(reply["outcome"]["outcome"], "selected");
    assert_eq!(reply["outcome"]["optionId"], "allow-once");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_select_permission_policy_answers_without_the_user() -> TestResult {
    use agents_acp::{PermissionPolicy, SessionConfig};

    let dir = TempDir::new("permission-auto")?;
    let behavior = MockBehavior {
        ask_permission: true,
        ..MockBehavior::default()
    };
    let session_config = SessionConfig::new(support::mock_preset(), dir.path())
        .with_config_dir(dir.path().join("config"))
        .with_authorized_dirs(agents_acp::AuthorizedDirs::new([dir.path()]))
        .with_permission_policy(PermissionPolicy::AutoSelect("allow-always".to_string()));

    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, _handle) = AcpClient::spawn_with_stdio(session_config, reader, writer).await?;

    let outcome = client.prompt(vec![PromptPart::text("写文件")]).await?;
    assert_eq!(outcome.stop_reason, StopReason::EndTurn);
    let reply = mock.take_permission_reply().ok_or("Mock 没收到审批结论")?;
    assert_eq!(reply["outcome"]["optionId"], "allow-always");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_is_honored_within_the_grace_period() -> TestResult {
    let dir = TempDir::new("cancel-ok")?;
    let behavior = MockBehavior {
        hang_after_prompt: true,
        honor_cancel: true,
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("长任务")]).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.cancel().await?;

    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "取消后回合没有结束")?;
    let outcome = joined.map_err(|error| error.to_string())??;
    assert_eq!(outcome.stop_reason, StopReason::Cancelled);
    assert_eq!(mock.requests_of("session/cancel").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_escalates_when_agent_ignores_it() -> TestResult {
    let dir = TempDir::new("cancel-kill")?;
    let behavior = MockBehavior {
        hang_after_prompt: true,
        honor_cancel: false,
        ..MockBehavior::default()
    };
    let mut session_config = config(dir.path()).with_cancel_grace(Duration::from_millis(120));
    session_config.turn_timeout = None;
    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, mut handle) = AcpClient::spawn_with_stdio(session_config, reader, writer).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("不听话")]).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.cancel().await?;

    let mut fatal = false;
    let mut cancelled = false;
    for _ in 0..8 {
        let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), handle.events.recv()).await
        else {
            break;
        };
        match event {
            SessionEvent::Error { fatal: true, .. } => fatal = true,
            SessionEvent::TurnFinished { stop_reason, .. } if stop_reason.is_cancelled() => {
                cancelled = true;
            }
            _ => {}
        }
        if fatal && cancelled {
            break;
        }
    }
    assert!(fatal, "应该上报致命错误");
    assert!(cancelled, "应该补一个 cancelled 的回合结束事件");

    // 被强制结束的回合必须失败返回，不能永远挂着。
    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "prompt 在强杀后仍然悬挂")?;
    let outcome = joined.map_err(|error| error.to_string())?;
    assert!(outcome.is_err(), "强杀后 prompt 必须返回错误");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_uses_native_session_fork_when_supported() -> TestResult {
    let dir = TempDir::new("fork-native")?;
    let (client, _handle, mock) = start(MockBehavior::default().with_extensions(), &dir).await?;

    let outcome = client.fork(&ForkOptions::default()).await?;
    assert_eq!(outcome.method, ForkMethod::Native);
    assert_eq!(outcome.session_id, "mock-fork-1");
    assert_eq!(client.session_id(), "mock-fork-1");
    assert_eq!(mock.requests_of("session/fork").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_falls_back_to_loaded_transcript_copy() -> TestResult {
    let dir = TempDir::new("fork-copy")?;
    let source = dir.path().join("history.jsonl");
    std::fs::write(&source, "{\"role\":\"user\",\"content\":\"旧会话\"}\n")?;

    let (client, _handle, mock) = start(MockBehavior::default(), &dir).await?;
    let outcome = client
        .fork(&ForkOptions {
            external_path: Some(source),
            seed: None,
            auto_seed: false,
        })
        .await?;

    assert_eq!(outcome.method, ForkMethod::LoadedCopy);
    let copy = dir
        .path()
        .join("config")
        .join("sessions")
        .join(&outcome.session_id)
        .join("transcript.jsonl");
    assert!(copy.is_file(), "应该复制一份 transcript 到会话目录");
    assert_eq!(mock.requests_of("session/load").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_falls_back_to_new_session_with_seed() -> TestResult {
    let dir = TempDir::new("fork-seed")?;
    let source = dir.path().join("history.jsonl");
    std::fs::write(&source, "{\"role\":\"user\",\"content\":\"旧会话\"}\n")?;

    let behavior = MockBehavior {
        reject_external_load: true,
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;
    let outcome = client
        .fork(&ForkOptions {
            external_path: Some(source),
            seed: Some("# 会话交接\n\n请继续。".to_string()),
            auto_seed: false,
        })
        .await?;

    assert_eq!(outcome.method, ForkMethod::NewSessionWithSeed);
    assert!(outcome
        .seed_prompt
        .as_deref()
        .unwrap_or_default()
        .contains("会话交接"));
    assert_eq!(mock.requests_of("session/new").len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_is_delivered_when_agent_supports_concurrent_prompt() -> TestResult {
    let dir = TempDir::new("steer-live")?;
    let behavior = MockBehavior {
        chunks: vec!["一".to_string(), "二".to_string(), "三".to_string()],
        chunk_delay: Duration::from_millis(30),
        supports_steer: true,
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("开始")]).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let outcome = client.steer("插一句".to_string()).await?;
    assert!(
        matches!(outcome, SteerOutcome::Delivered { .. }),
        "支持并发 prompt 时应直接投递，实际 {outcome:?}"
    );
    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "回合没有结束")?;
    joined.map_err(|error| error.to_string())??;

    let prompts = mock.requests_of("session/prompt");
    assert_eq!(prompts.len(), 2, "应该收到主回合 + 插话各一条");
    let steer_request = prompts
        .iter()
        .find(|request| request.params["_meta"]["steer"] == true)
        .ok_or("插话请求缺少 _meta.steer")?;
    assert_eq!(steer_request.params["prompt"][0]["text"], "插一句");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_is_queued_and_sent_after_the_turn_when_unsupported() -> TestResult {
    let dir = TempDir::new("steer-queue")?;
    let behavior = MockBehavior {
        chunks: vec!["一".to_string(), "二".to_string(), "三".to_string()],
        chunk_delay: Duration::from_millis(30),
        supports_steer: false,
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("开始")]).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let outcome = client.steer("排队的话".to_string()).await?;
    assert_eq!(outcome, SteerOutcome::Queued { position: 1 });

    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "回合没有结束")?;
    joined.map_err(|error| error.to_string())??;

    // 排队的那条应该在回合结束后真的被发出去。
    let sent = wait_until(
        || mock.requests_of("session/prompt").len() >= 2,
        Duration::from_secs(3),
    )
    .await;
    assert!(sent, "排队消息没有在回合结束后发送");
    let prompts = mock.requests_of("session/prompt");
    let queued = prompts
        .iter()
        .find(|request| request.params["prompt"][0]["text"] == "排队的话")
        .ok_or("没有找到排队发送的 prompt")?;
    assert!(
        queued.params["_meta"].is_null(),
        "排队发送不应带 _meta.steer"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_crash_surfaces_a_fatal_error() -> TestResult {
    let dir = TempDir::new("crash")?;
    let behavior = MockBehavior {
        crash_on_prompt: true,
        ..MockBehavior::default()
    };
    let (client, mut handle, _mock) = start(behavior, &dir).await?;

    let outcome = client.prompt(vec![PromptPart::text("会崩")]).await;
    assert!(outcome.is_err(), "崩溃后 prompt 必须失败");

    let mut fatal = false;
    for _ in 0..4 {
        let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), handle.events.recv()).await
        else {
            break;
        };
        if matches!(event, SessionEvent::Error { fatal: true, .. }) {
            fatal = true;
            break;
        }
    }
    assert!(fatal, "崩溃应该上报 fatal 错误事件");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_error_response_maps_to_rpc_error() -> TestResult {
    let dir = TempDir::new("rpc-error")?;
    let behavior = MockBehavior {
        prompt_error: Some((-32000, "模型额度用尽".to_string())),
        ..MockBehavior::default()
    };
    let (client, _handle, _mock) = start(behavior, &dir).await?;

    let outcome = client.prompt(vec![PromptPart::text("你好")]).await;
    match outcome {
        Err(AcpError::Rpc { code, message, .. }) => {
            assert_eq!(code, -32000);
            assert!(message.contains("额度"));
        }
        other => return Err(format!("期望 Rpc 错误，实际 {other:?}").into()),
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_prompt_is_rejected_while_a_turn_is_running() -> TestResult {
    let dir = TempDir::new("busy")?;
    let behavior = MockBehavior {
        hang_after_prompt: true,
        ..MockBehavior::default()
    };
    let (client, _handle, _mock) = start(behavior, &dir).await?;

    let worker = client.clone();
    let task = tokio::spawn(async move { worker.prompt(vec![PromptPart::text("一")]).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let second = client.prompt(vec![PromptPart::text("二")]).await;
    assert!(matches!(second, Err(AcpError::TurnInProgress)));

    client.cancel().await?;
    let joined = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .map_err(|_| "取消后回合没有结束")?;
    joined.map_err(|error| error.to_string())??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_inside_authorized_dir_succeeds() -> TestResult {
    let dir = TempDir::new("fs-read")?;
    let target = dir.path().join("note.txt");
    std::fs::write(&target, "第一行\n第二行\n第三行\n")?;

    let behavior = MockBehavior {
        reverse_calls: vec![(
            "fs/read_text_file".to_string(),
            json!({ "sessionId": "mock-session-1", "path": target.to_string_lossy(), "line": 2, "limit": 2 }),
        )],
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;
    client.prompt(vec![PromptPart::text("读文件")]).await?;

    let response = mock
        .reverse_response_of("fs/read_text_file")
        .ok_or("Mock 没收到读取响应")?;
    assert_eq!(response["result"]["content"], "第二行\n第三行");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_outside_authorized_dir_is_rejected() -> TestResult {
    let dir = TempDir::new("fs-deny")?;
    // 用一个「确实存在、且绝对路径在授权目录之外」的文件：写死 `/etc/passwd`
    // 在 Windows 上不是绝对路径（没有盘符），会被当成「非绝对路径」拒绝，
    // 测不到「越权」这条分支。
    let outside = std::env::temp_dir().join(format!(
        "agents-acp-outside-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&outside, "越权探针")?;
    let behavior = MockBehavior {
        reverse_calls: vec![(
            "fs/read_text_file".to_string(),
            json!({ "sessionId": "mock-session-1", "path": outside.to_string_lossy() }),
        )],
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;
    client.prompt(vec![PromptPart::text("读系统文件")]).await?;

    let response = mock
        .reverse_response_of("fs/read_text_file")
        .ok_or("Mock 没收到读取响应")?;
    let message = response["error"]["message"]
        .as_str()
        .ok_or("应该返回错误响应")?;
    let _ = std::fs::remove_file(&outside);
    assert!(message.contains("越权"), "错误信息应说明越权：{message}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_write_inside_authorized_dir_succeeds() -> TestResult {
    let dir = TempDir::new("fs-write")?;
    let target = dir.path().join("generated").join("out.txt");
    std::fs::create_dir_all(dir.path().join("generated"))?;

    let behavior = MockBehavior {
        reverse_calls: vec![(
            "fs/write_text_file".to_string(),
            json!({ "sessionId": "mock-session-1", "path": target.to_string_lossy(), "content": "写入成功" }),
        )],
        ..MockBehavior::default()
    };
    let (client, _handle, mock) = start(behavior, &dir).await?;
    client.prompt(vec![PromptPart::text("写文件")]).await?;

    assert_eq!(std::fs::read_to_string(&target)?, "写入成功");
    let response = mock
        .reverse_response_of("fs/write_text_file")
        .ok_or("Mock 没收到写入响应")?;
    assert!(response["error"].is_null());
    Ok(())
}

// 只在 unix 跑：反向请求里执行的是 `sh -c "echo hi"`。Windows 上对应命令是
// `cmd /C echo hi`，Mock 的脚本与输出断言都要另写一份，暂不补。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn terminal_create_wait_output_release() -> TestResult {
    use support::mock_preset;

    let dir = TempDir::new("terminal")?;
    let session_config = agents_acp::SessionConfig::new(mock_preset(), dir.path())
        .with_config_dir(dir.path().join("config"))
        .with_authorized_dirs(agents_acp::AuthorizedDirs::new([dir.path()]));
    let behavior = MockBehavior {
        reverse_calls: vec![
            (
                "terminal/create".to_string(),
                json!({
                    "sessionId": "mock-session-1",
                    "command": "sh",
                    "args": ["-c", "echo hi"],
                    "cwd": dir.path().to_string_lossy(),
                }),
            ),
            (
                "terminal/wait_for_exit".to_string(),
                json!({ "sessionId": "mock-session-1", "terminalId": "term-1" }),
            ),
            (
                "terminal/output".to_string(),
                json!({ "sessionId": "mock-session-1", "terminalId": "term-1" }),
            ),
            (
                "terminal/release".to_string(),
                json!({ "sessionId": "mock-session-1", "terminalId": "term-1" }),
            ),
        ],
        ..MockBehavior::default()
    };
    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, _handle) = AcpClient::spawn_with_stdio(session_config, reader, writer).await?;
    client.prompt(vec![PromptPart::text("跑个命令")]).await?;

    let created = mock
        .reverse_response_of("terminal/create")
        .ok_or("没收到 terminal/create 的响应")?;
    assert_eq!(created["result"]["terminalId"], "term-1");

    let exit = mock
        .reverse_response_of("terminal/wait_for_exit")
        .ok_or("没收到 wait_for_exit 的响应")?;
    assert_eq!(exit["result"]["exitCode"], 0);

    let output = mock
        .reverse_response_of("terminal/output")
        .ok_or("没收到 output 的响应")?;
    assert!(
        output["result"]["output"]
            .as_str()
            .unwrap_or_default()
            .contains("hi"),
        "终端输出应该包含 hi：{output}"
    );
    assert!(mock.reverse_response_of("terminal/release").is_some());
    Ok(())
}

// 只在 unix 跑：用 `sh` 拉起一个永不握手的子进程，再用 `kill -0 -<pgid>` 验证整组被
// 回收。Windows 的对应行为是 `taskkill /F /T`，脚本与存活判定都要另写一份，暂不补。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn handshake_failure_kills_the_process_group() -> TestResult {
    use std::collections::BTreeMap;

    use agents_acp::{AgentPreset, Distribution, SessionConfig};

    let dir = TempDir::new("handshake-kill")?;
    let marker = dir.path().join("pid.txt");
    let script = format!("echo $$ > '{}'; sleep 30", marker.display());
    let preset = AgentPreset {
        id: "sleepy".to_string(),
        name: "Sleepy".to_string(),
        description: "握手永不返回".to_string(),
        command: "sh".to_string(),
        args: vec!["-c".to_string(), script],
        env: BTreeMap::new(),
        distribution: Distribution::binary("sh"),
        website: String::new(),
        docs_url: String::new(),
    };
    let session_config = SessionConfig::new(preset, dir.path())
        .with_config_dir(dir.path().join("config"))
        .with_handshake_timeout(Duration::from_millis(250));

    let result = AcpClient::spawn(session_config).await;
    assert!(result.is_err(), "握手超时必须失败");

    let pid: i32 = std::fs::read_to_string(&marker)?.trim().parse()?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let status = std::process::Command::new("kill")
        .args(["-0", &format!("-{pid}")])
        .stderr(std::process::Stdio::null())
        .status()?;
    assert!(
        !status.success(),
        "握手失败后进程组 {pid} 仍存活，说明回收没做"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_with_missing_command_reports_spawn_error() -> TestResult {
    use std::collections::BTreeMap;

    use agents_acp::{AgentPreset, Distribution, SessionConfig};

    let dir = TempDir::new("missing")?;
    let preset = AgentPreset {
        id: "missing".to_string(),
        name: "Missing".to_string(),
        description: String::new(),
        command: "/nonexistent/agents-acp-test-agent".to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        distribution: Distribution::binary("/nonexistent/agents-acp-test-agent"),
        website: String::new(),
        docs_url: String::new(),
    };
    let session_config =
        SessionConfig::new(preset, dir.path()).with_config_dir(dir.path().join("config"));
    let result = AcpClient::spawn(session_config).await;
    match result {
        Err(AcpError::Spawn { .. }) => Ok(()),
        other => Err(format!("期望 Spawn 错误，实际 {}", other.is_ok()).into()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn session_directory_isolation_overrides_cwd() -> TestResult {
    use agents_acp::SessionConfig;

    let dir = TempDir::new("isolate")?;
    let session_config = SessionConfig::new(support::mock_preset(), dir.path())
        .with_config_dir(dir.path().join("config"))
        .with_authorized_dirs(agents_acp::AuthorizedDirs::new([dir.path()]))
        .with_session_isolation(true);

    let mut mock = MockSession::start(MockBehavior::default());
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, _handle) = AcpClient::spawn_with_stdio(session_config, reader, writer).await?;

    let session_dir = client.session_dir().to_path_buf();
    assert!(session_dir.is_dir(), "会话目录必须真的建出来");
    assert_eq!(
        session_dir.parent().and_then(|path| path.file_name()),
        Some(std::ffi::OsStr::new("sessions"))
    );

    // 隔离开启时，session/new 收到的 cwd 必须是会话目录本身。
    let created = mock.requests_of("session/new");
    let cwd = created
        .first()
        .and_then(|request| request.params["cwd"].as_str())
        .ok_or("session/new 缺少 cwd")?;
    assert_eq!(std::path::Path::new(cwd), session_dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_is_idempotent_and_marks_session_closed() -> TestResult {
    let dir = TempDir::new("shutdown")?;
    let (client, _handle, _mock) = start(MockBehavior::default(), &dir).await?;
    client.shutdown().await?;
    client.shutdown().await?;
    assert!(client.is_closed());
    let outcome = client.prompt(vec![PromptPart::text("还能发吗")]).await;
    assert!(matches!(outcome, Err(AcpError::SessionClosed)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_loads_the_previous_session_when_supported() -> TestResult {
    let dir = TempDir::new("resume-ok")?;
    let mut mock = MockSession::start(MockBehavior::default());
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, handle) = AcpClient::spawn_with_stdio(
        config(dir.path()).with_load_session("previous-session"),
        reader,
        writer,
    )
    .await?;

    assert_eq!(handle.session_id, "previous-session");
    assert!(client.resumed(), "session/load 成功时必须标记为已续接");
    assert!(client.load_requested());
    assert_eq!(mock.requests_of("session/load").len(), 1);
    assert!(
        mock.requests_of("session/new").is_empty(),
        "续接成功时不能再开新会话"
    );
    let load = &mock.requests_of("session/load")[0].params;
    assert_eq!(load["sessionId"], "previous-session");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_falls_back_to_new_session_when_load_is_rejected() -> TestResult {
    let dir = TempDir::new("resume-reject")?;
    let behavior = MockBehavior {
        reject_load: true,
        ..MockBehavior::default()
    };
    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, handle) = AcpClient::spawn_with_stdio(
        config(dir.path()).with_load_session("stale-session"),
        reader,
        writer,
    )
    .await?;

    assert_eq!(handle.session_id, "mock-session-1", "应退回 session/new");
    assert!(!client.resumed());
    assert!(client.load_requested(), "要能区分「没续」与「想续没续上」");
    assert_eq!(mock.requests_of("session/load").len(), 1);
    assert_eq!(mock.requests_of("session/new").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_is_skipped_when_agent_does_not_declare_load_session() -> TestResult {
    let dir = TempDir::new("resume-unsupported")?;
    let behavior = MockBehavior {
        supports_load_session: false,
        ..MockBehavior::default()
    };
    let mut mock = MockSession::start(behavior);
    let (reader, writer) = mock.take_stdio().ok_or("Mock 的读写端已被取走")?;
    let (client, handle) = AcpClient::spawn_with_stdio(
        config(dir.path()).with_load_session("previous-session"),
        reader,
        writer,
    )
    .await?;

    assert_eq!(handle.session_id, "mock-session-1");
    assert!(!client.resumed());
    assert!(client.load_requested());
    assert!(
        mock.requests_of("session/load").is_empty(),
        "未声明 loadSession 时不该发 session/load"
    );
    assert_eq!(mock.requests_of("session/new").len(), 1);
    Ok(())
}
