//! 桥接客户端 ⇄ 假 daemon 的集成测试。
//!
//! 每个用例用 `TcpListener::bind("127.0.0.1:0")` 起一个真实回环监听，按脚本回帧，
//! 覆盖请求形状、流式进度、超时、拒绝连接、协议版本不符与连接中断。
//! 不依赖真实 daemon，也不占用固定端口。

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::Duration;

use agents_mcp::{BridgeConfig, BridgeError, DelegateRequest, Outcome, SocketBackend, TaskBackend};
use serde_json::{json, Value};

/// 假 daemon：接到一条请求后交给脚本。
struct FakeDaemon {
    port: u16,
    requests: Receiver<String>,
    handle: thread::JoinHandle<()>,
}

impl FakeDaemon {
    fn start<F>(script: F) -> Result<Self, String>
    where
        F: FnOnce(&mut TcpStream, &Value) -> io::Result<()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let (sender, requests) = channel();
        let handle = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let Ok(mut reader) = stream.try_clone() else {
                return;
            };
            let mut line = String::new();
            if BufReader::new(&mut reader).read_line(&mut line).is_err() {
                return;
            }
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                return;
            };
            if sender.send(line).is_err() {
                return;
            }
            let _ = script(&mut stream, &request);
        });
        Ok(Self {
            port,
            requests,
            handle,
        })
    }

    fn endpoint(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn request(&self) -> Result<Value, String> {
        let line = self
            .requests
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("没有收到请求：{error}"))?;
        serde_json::from_str(&line).map_err(|error| format!("请求不是合法 JSON：{error}"))
    }

    fn join(self) {
        let _ = self.handle.join();
    }
}

/// 往连接里写一帧。
fn send_frame(stream: &mut TcpStream, frame: Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&frame)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

/// 请求里的任务 id。
fn task_id_of(request: &Value) -> Result<&str, io::Error> {
    request
        .get("task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "请求缺少 task_id"))
}

/// 临时配置目录。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, io::Error> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "melody-agents-mcp-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 用 `--endpoint` 覆盖的配置。
fn endpoint_config(endpoint: &str) -> BridgeConfig {
    BridgeConfig {
        config_dir: None,
        endpoint: Some(endpoint.to_string()),
    }
}

#[test]
fn submit_frame_shape_and_completion() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"request_id":request["request_id"],"summary":"已更新 3 个文件","session_id":"sess-1"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let request = DelegateRequest {
        prompt: "修一个 bug".to_string(),
        agent: Some("claude-code".to_string()),
        workspace: Some("/tmp/ws".to_string()),
        model: Some("gpt-5".to_string()),
        parent_task_id: Some("parent-1".to_string()),
    };
    let report = backend.delegate(request, Duration::from_secs(5), &mut |_line| {})?;
    let received = daemon.request()?;
    daemon.join();

    assert_eq!(received["type"], "submit_task");
    assert_eq!(received["prompt"], "修一个 bug");
    assert_eq!(received["agent"], "claude-code");
    assert_eq!(received["workspace"], "/tmp/ws");
    assert_eq!(received["model"], "gpt-5");
    assert_eq!(
        received["parent_task_id"], "parent-1",
        "嵌套委托的父任务 id 必须出现在 submit_task 帧里"
    );
    assert!(received["request_id"].is_u64());
    assert!(received["task_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("mcp-")));

    assert_eq!(
        report.outcome,
        Outcome::Completed {
            summary: Some("已更新 3 个文件".to_string()),
            session_id: Some("sess-1".to_string()),
        }
    );
    Ok(())
}

#[test]
fn progress_frames_are_streamed_in_order() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":10,"message":"开始"}),
        )?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":55,"message":"读取文件"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"完成"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let mut streamed = Vec::new();
    let report = backend.delegate(
        DelegateRequest {
            prompt: "任务".to_string(),
            ..DelegateRequest::default()
        },
        Duration::from_secs(5),
        &mut |line| streamed.push((line.percent, line.message.clone())),
    )?;
    daemon.join();

    assert_eq!(streamed.len(), 2);
    assert_eq!(streamed[0], (Some(10), Some("开始".to_string())));
    assert_eq!(streamed[1], (Some(55), Some("读取文件".to_string())));
    assert_eq!(report.progress.len(), 2);
    Ok(())
}

#[test]
fn frames_for_other_tasks_are_ignored() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        // 先插一条别人的任务（daemon 是共享的，可能顺带推别人的事件）。
        send_frame(
            stream,
            json!({"type":"progress","task_id":"someone-else","percent":99,"message":"别人的进度"}),
        )?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":20,"message":"我们的进度"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"完成"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let report = backend.delegate(
        DelegateRequest {
            prompt: "任务".to_string(),
            ..DelegateRequest::default()
        },
        Duration::from_secs(5),
        &mut |_line| {},
    )?;
    daemon.join();

    assert_eq!(report.progress.len(), 1);
    assert_eq!(report.progress[0].message.as_deref(), Some("我们的进度"));
    Ok(())
}

#[test]
fn failed_frame_reports_failure_outcome() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"failed","task_id":task_id,"error":"工作区未授权"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let report = backend.delegate(
        DelegateRequest {
            prompt: "任务".to_string(),
            ..DelegateRequest::default()
        },
        Duration::from_secs(5),
        &mut |_line| {},
    )?;
    daemon.join();
    assert_eq!(
        report.outcome,
        Outcome::Failed {
            error: "工作区未授权".to_string()
        }
    );
    Ok(())
}

#[test]
fn silent_daemon_times_out() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|_stream, _request| {
        // 收下请求后什么都不回，保持连接直到客户端超时。
        thread::sleep(Duration::from_secs(2));
        Ok(())
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let started = std::time::Instant::now();
    let error = backend
        .delegate(
            DelegateRequest {
                prompt: "任务".to_string(),
                ..DelegateRequest::default()
            },
            Duration::from_millis(300),
            &mut |_line| {},
        )
        .err();
    assert!(
        matches!(error, Some(BridgeError::TaskTimeout { .. })),
        "应报任务超时，实际 {error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    Ok(())
}

#[test]
fn connection_refused_is_daemon_unavailable() -> Result<(), Box<dyn std::error::Error>> {
    // 先占一个端口再释放，保证连接会被拒绝。
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);

    let backend = SocketBackend::new(endpoint_config(&format!("127.0.0.1:{port}")));
    let error = backend.status(Some("task-1"), Duration::from_secs(1)).err();
    assert!(
        matches!(error, Some(BridgeError::Connect { .. })),
        "应报连接失败，实际 {error:?}"
    );
    if let Some(error) = error {
        assert!(error.is_daemon_unavailable());
        assert!(
            error
                .to_string()
                .contains("请先在 Melody Alpha 中打开智能体插件"),
            "错误文案要可执行：{error}"
        );
    }
    Ok(())
}

#[test]
fn missing_bridge_file_reports_daemon_not_running() -> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("missing")?;
    let backend = SocketBackend::new(BridgeConfig {
        config_dir: Some(temp.path().to_path_buf()),
        endpoint: None,
    });
    let error = backend.status(None, Duration::from_secs(1)).err();
    assert!(
        matches!(error, Some(BridgeError::EndpointMissing { .. })),
        "应报端口文件缺失，实际 {error:?}"
    );
    Ok(())
}

#[test]
fn protocol_mismatch_is_rejected_before_connecting() -> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("version")?;
    let bridge = json!({"port": 8790, "protocol": 99, "pid": 1}).to_string();
    std::fs::write(temp.path().join("bridge.json"), bridge)?;
    let backend = SocketBackend::new(BridgeConfig {
        config_dir: Some(temp.path().to_path_buf()),
        endpoint: None,
    });
    let error = backend.describe().err();
    assert!(
        matches!(
            error,
            Some(BridgeError::ProtocolMismatch {
                got: 99,
                expected: 1
            })
        ),
        "应报协议版本不符，实际 {error:?}"
    );
    Ok(())
}

#[test]
fn closed_connection_is_reported() -> Result<(), Box<dyn std::error::Error>> {
    // 读完请求就把连接关掉（drop stream），客户端应看到 EOF 而不是一直等。
    let daemon = FakeDaemon::start(|_stream, _request| Ok(()))?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let error = backend
        .delegate(
            DelegateRequest {
                prompt: "任务".to_string(),
                ..DelegateRequest::default()
            },
            Duration::from_secs(5),
            &mut |_line| {},
        )
        .err();
    daemon.join();
    assert!(
        matches!(error, Some(BridgeError::ConnectionClosed)),
        "应报连接被关闭，实际 {error:?}"
    );
    Ok(())
}

#[test]
fn empty_prompt_is_rejected_without_connecting() -> Result<(), Box<dyn std::error::Error>> {
    // 配置指向一个根本不存在的端口：如果客户端先连再校验，这里会变成 Connect 错误。
    let backend = SocketBackend::new(endpoint_config("127.0.0.1:1"));
    let error = backend
        .delegate(
            DelegateRequest {
                prompt: "   ".to_string(),
                ..DelegateRequest::default()
            },
            Duration::from_secs(1),
            &mut |_line| {},
        )
        .err();
    assert!(
        matches!(error, Some(BridgeError::EmptyPrompt)),
        "应先在本地拒绝空提示词，实际 {error:?}"
    );
    Ok(())
}

#[test]
fn status_returns_latest_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        assert_eq!(request["type"], "query_status");
        let task_id = request["task_id"].as_str().unwrap_or("task-1");
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":40,"message":"已读取 12 个文件"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));

    let entries = backend.status(Some("task-1"), Duration::from_secs(5))?;
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(request["task_id"], "task-1");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].task_id, "task-1");
    assert_eq!(entries[0].percent, Some(40));
    assert_eq!(entries[0].message.as_deref(), Some("已读取 12 个文件"));
    assert!(entries[0].outcome.is_none());
    Ok(())
}

#[test]
fn describe_reports_listener_details() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = request["task_id"].as_str().unwrap_or("probe");
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":0,"message":"在"}),
        )
    })?;
    let endpoint = daemon.endpoint();
    let backend = SocketBackend::new(endpoint_config(&endpoint));

    let info = backend.describe()?;
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(request["type"], "query_status");
    assert_eq!(info.address, endpoint);
    assert!(info.responded);
    assert!(info.protocol.is_none(), "--endpoint 覆盖时没有版本信息");
    Ok(())
}

#[test]
fn non_loopback_endpoint_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let backend = SocketBackend::new(endpoint_config("192.168.1.10:8790"));
    let error = backend.describe().err();
    assert!(
        matches!(error, Some(BridgeError::EndpointNotLoopback { .. })),
        "应拒绝非回环地址，实际 {error:?}"
    );
    Ok(())
}

#[test]
fn multiline_prompt_stays_on_one_frame() -> Result<(), Box<dyn std::error::Error>> {
    // 提示词里的换行必须被 JSON 转义：协议要求一行一帧，客户端与 daemon 都按行切。
    let daemon = FakeDaemon::start(|stream, request| {
        let line = serde_json::to_string(request)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        assert!(!line.contains('\n'));
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"ok"}),
        )
    })?;
    let backend = SocketBackend::new(endpoint_config(&daemon.endpoint()));
    let report = backend.delegate(
        DelegateRequest {
            prompt: "带换行的提示词\n第二行".to_string(),
            ..DelegateRequest::default()
        },
        Duration::from_secs(5),
        &mut |_line| {},
    )?;
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(request["prompt"], "带换行的提示词\n第二行");
    assert!(matches!(report.outcome, Outcome::Completed { .. }));
    Ok(())
}
