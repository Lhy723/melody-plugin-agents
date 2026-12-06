//! `melody-agents-cli` 的端到端测试。
//!
//! 全部走真实 TCP 回环：`FakeDaemon` 用系统分配的端口起一个监听线程，按脚本回
//! `progress` / `completed` / `failed` 帧，测试只通过 [`run_with`] 注入 stdio。
//! 不依赖真实 daemon，也不写死端口。

use std::cell::RefCell;
use std::io::{self, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

/// 共享的内存缓冲区：写进去的内容测试随时能读。
#[derive(Clone)]
struct SharedBuffer(Rc<RefCell<Vec<u8>>>);

impl SharedBuffer {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn text(&self) -> String {
        let bytes = self.0.borrow();
        String::from_utf8_lossy(bytes.as_slice()).to_string()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 假 daemon：监听一个临时端口，读到第一条请求后交给脚本回帧。
struct FakeDaemon {
    endpoint: String,
    requests: Receiver<String>,
    handle: thread::JoinHandle<()>,
}

impl FakeDaemon {
    fn start<F>(script: F) -> Result<Self, String>
    where
        F: FnOnce(&mut TcpStream, &Value) -> io::Result<()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        let (sender, requests) = channel();
        let handle = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                eprintln!("[fake-daemon] accept 失败");
                return;
            };
            let Ok(mut reader) = stream.try_clone() else {
                eprintln!("[fake-daemon] try_clone 失败，立刻关闭连接");
                return;
            };
            let mut line = String::new();
            match BufReader::new(&mut reader).read_line(&mut line) {
                Ok(0) => {
                    eprintln!("[fake-daemon] 客户端在我读到请求前就关闭了");
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("[fake-daemon] 读请求失败：{error}（{:?}）", error.kind());
                    return;
                }
            }
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                eprintln!("[fake-daemon] 请求不是合法 JSON：{line:?}");
                return;
            };
            if sender.send(line).is_err() {
                eprintln!("[fake-daemon] 请求通道已被丢弃");
                return;
            }
            let started = Instant::now();
            match script(&mut stream, &request) {
                Ok(()) => eprintln!("[fake-daemon] 脚本结束于 {:?}", started.elapsed()),
                Err(error) => eprintln!(
                    "[fake-daemon] 脚本报错（{:?}）：{error}，结束于 {:?}",
                    error.kind(),
                    started.elapsed()
                ),
            }
        });
        Ok(Self {
            endpoint: address.to_string(),
            requests,
            handle,
        })
    }

    /// daemon 实际监听的端口。
    fn port(&self) -> Result<u16, String> {
        self.endpoint
            .rsplit(':')
            .next()
            .and_then(|port| port.parse::<u16>().ok())
            .ok_or_else(|| format!("端点不是 HOST:PORT：{}", self.endpoint))
    }

    /// 收到的第一条请求（5 秒内）。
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

/// 保持连接直到客户端主动关闭（读到 0 字节），最多等 [`HOLD_LIMIT`]。
///
/// 用它替代 `thread::sleep(固定时长)`：客户端有 `--timeout 1`，服务端睡 1.5s
/// 关连接 —— 在慢一档的机器上（尤其是 Windows），服务端会先关，客户端于是读到
/// 「连接被关闭」而不是「读超时」，测试失败且与产品行为无关。读直到 EOF 让
/// 「谁先结束」变成确定的一件事：客户端一定先结束。
///
/// 但「一直读」没有上限就会在客户端异常时把 CI 拖到 job 超时：读超时
/// （`set_read_timeout`）把等待切成可检查的小段，累计超过 `HOLD_LIMIT` 就
/// 主动收尾 —— 测试最坏只是失败，不会挂住整条流水线。
fn hold_until_client_closes(stream: &mut TcpStream) -> io::Result<()> {
    const HOLD_LIMIT: Duration = Duration::from_secs(15);
    const POLL: Duration = Duration::from_secs(1);
    stream.set_read_timeout(Some(POLL))?;
    let started = Instant::now();
    let mut scratch = [0u8; 256];
    loop {
        match stream.read(&mut scratch) {
            Ok(0) => {
                eprintln!("[hold] 客户端关闭（{:?}）", started.elapsed());
                return Ok(());
            }
            // 客户端还在说话（正常路径不会发生）：继续等它关。
            Ok(count) => {
                eprintln!("[hold] 又读到 {count} 字节");
                continue;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if started.elapsed() >= HOLD_LIMIT {
                    eprintln!("[hold] 到达上限（{:?}）主动收尾", started.elapsed());
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                eprintln!("[hold] 读被中断，继续");
                continue;
            }
            Err(error) => {
                eprintln!("[hold] 读失败（{:?}）：{error}", error.kind());
                return Err(error);
            }
        }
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

/// 取请求里的任务 id（client 自己生成，假 daemon 必须原样回显）。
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
            "melody-agents-cli-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn write_bridge(&self, port: u16, protocol: u32) -> Result<(), io::Error> {
        let json = json!({"port": port, "protocol": protocol, "pid": 4321}).to_string();
        std::fs::write(self.path.join("bridge.json"), json)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 一次调用的注入式 stdio。
fn cli_io(stdin: &str) -> (CliIo, SharedBuffer, SharedBuffer) {
    let stdout = SharedBuffer::new();
    let stderr = SharedBuffer::new();
    let io = CliIo {
        stdin: Box::new(Cursor::new(stdin.as_bytes().to_vec())),
        stdout: Box::new(stdout.clone()),
        stderr: Box::new(stderr.clone()),
    };
    (io, stdout, stderr)
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

/// 把 `--endpoint` 塞到参数尾部。
fn with_endpoint(items: &[&str], endpoint: &str) -> Vec<String> {
    let mut all = args(items);
    all.push("--endpoint".to_string());
    all.push(endpoint.to_string());
    all
}

#[test]
fn run_prints_progress_then_summary() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":10,"message":"开始分析"}),
        )?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":60,"message":"已读取 12 个文件"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"已更新 3 个文件","session_id":"sess-1"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["run", "写一个测试"], &daemon.endpoint),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();

    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(output.contains("[ 10%] 开始分析"), "输出：{output}");
    assert!(output.contains("[ 60%] 已读取 12 个文件"), "输出：{output}");
    assert!(output.contains("[完成]"), "输出：{output}");
    assert!(output.contains("摘要：已更新 3 个文件"), "输出：{output}");
    assert!(output.contains("会话：sess-1"), "输出：{output}");
    assert_eq!(request["type"], "submit_task");
    assert_eq!(request["prompt"], "写一个测试");
    Ok(())
}

#[test]
fn run_forwards_agent_workspace_and_model() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"完成"}),
        )
    })?;

    let (mut io, _stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(
            &[
                "run",
                "任务",
                "--agent",
                "claude-code",
                "--workspace",
                "/tmp/ws",
                "--model",
                "gpt-5",
            ],
            &daemon.endpoint,
        ),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert_eq!(request["agent"], "claude-code");
    assert_eq!(request["workspace"], "/tmp/ws");
    assert_eq!(request["model"], "gpt-5");
    Ok(())
}

#[test]
fn run_json_emits_events_in_order() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":10,"message":"开始"}),
        )?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":90,"message":"收尾"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"做完","session_id":"sess-9"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["run", "任务", "--json"], &daemon.endpoint),
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert_eq!(stderr.text(), "", "--json 模式 stderr 不应有内容");

    let text = stdout.text();
    let events: Vec<Value> = text
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 3, "输出：{text}");
    assert_eq!(events[0]["event"], "progress");
    assert_eq!(events[0]["percent"], 10);
    assert_eq!(events[1]["percent"], 90);
    assert_eq!(events[2]["event"], "completed");
    assert_eq!(events[2]["summary"], "做完");
    assert_eq!(events[2]["session_id"], "sess-9");
    // 同一任务：三行事件的任务 id 必须一致。
    assert_eq!(events[0]["task_id"], events[2]["task_id"]);
    Ok(())
}

#[test]
fn run_failure_exits_1_and_prints_reason() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"failed","task_id":task_id,"error":"工作区未授权"}),
        )
    })?;

    let (mut io, stdout, _stderr) = cli_io("");
    let code = run_with(&with_endpoint(&["run", "任务"], &daemon.endpoint), &mut io);
    daemon.join();
    assert_eq!(code, EXIT_FAILURE);
    let output = stdout.text();
    assert!(output.contains("[失败]"), "输出：{output}");
    assert!(output.contains("工作区未授权"), "输出：{output}");
    Ok(())
}

#[test]
fn run_json_failure_emits_failed_event() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":30,"message":"试运行"}),
        )?;
        send_frame(
            stream,
            json!({"type":"failed","task_id":task_id,"error":"工作区未授权"}),
        )
    })?;

    let (mut io, stdout, _stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["run", "任务", "--json"], &daemon.endpoint),
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_FAILURE);
    let events: Vec<Value> = stdout
        .text()
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["event"], "progress");
    assert_eq!(events[1]["event"], "failed");
    assert_eq!(events[1]["error"], "工作区未授权");
    Ok(())
}

#[test]
fn run_reads_prompt_from_stdin() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"ok"}),
        )
    })?;

    let (mut io, _stdout, stderr) = cli_io("来自管道的任务内容\n");
    let code = run_with(&with_endpoint(&["run"], &daemon.endpoint), &mut io);
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert_eq!(request["prompt"], "来自管道的任务内容\n");
    Ok(())
}

#[test]
fn run_dash_reads_prompt_from_stdin() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"ok"}),
        )
    })?;

    let (mut io, _stdout, stderr) = cli_io("管道任务\n");
    let code = run_with(&with_endpoint(&["run", "-"], &daemon.endpoint), &mut io);
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert_eq!(request["prompt"], "管道任务\n");
    Ok(())
}

#[test]
fn empty_prompt_is_a_usage_error() {
    let (mut io, _stdout, stderr) = cli_io("   \n");
    let code = run_with(&args(&["run"]), &mut io);
    assert_eq!(code, EXIT_USAGE);
    assert!(
        stderr.text().contains("提示词不能为空"),
        "stderr：{}",
        stderr.text()
    );
}

#[test]
fn run_times_out_when_daemon_is_silent() -> Result<(), Box<dyn std::error::Error>> {
    // 假 daemon 收下请求后什么都不回，客户端只能靠 --timeout 收场。
    let daemon = FakeDaemon::start(|stream, _request| hold_until_client_closes(stream))?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["run", "任务", "--timeout", "1"], &daemon.endpoint),
        &mut io,
    );
    assert_eq!(code, EXIT_FAILURE);
    let output = stdout.text();
    assert!(!output.contains("[完成]"), "超时不应产生完成行：{output}");
    let message = stderr.text();
    assert!(message.contains("没有完成"), "stderr：{message}");
    Ok(())
}

#[test]
fn missing_daemon_reports_actionable_hint() -> Result<(), Box<dyn std::error::Error>> {
    // 占一个端口再立刻释放：连接必然被拒绝，又不会长期占用系统端口。
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    drop(listener);

    let (mut io, _stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["run", "任务"], &address.to_string()),
        &mut io,
    );
    assert_eq!(code, EXIT_UNAVAILABLE);
    let message = stderr.text();
    assert!(
        message.contains("请先在 Melody Alpha 中打开智能体插件"),
        "stderr：{message}"
    );
    Ok(())
}

#[test]
fn config_dir_bridge_file_is_used() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"通过端口文件完成"}),
        )
    })?;
    let port = daemon.port()?;
    let temp = TempDir::new("bridge-file")?;
    temp.write_bridge(port, 1)?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &[
            "run".to_string(),
            "任务".to_string(),
            "--config-dir".to_string(),
            temp.path().display().to_string(),
        ],
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert!(stdout.text().contains("通过端口文件完成"));
    Ok(())
}

#[test]
fn non_loopback_endpoint_is_a_usage_error() {
    let (mut io, _stdout, stderr) = cli_io("");
    let code = run_with(&args(&["status", "--endpoint", "0.0.0.0:8790"]), &mut io);
    assert_eq!(code, EXIT_USAGE);
    assert!(
        stderr.text().contains("只接受回环地址"),
        "stderr：{}",
        stderr.text()
    );
}

#[test]
fn protocol_mismatch_is_reported() -> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("bridge-version")?;
    temp.write_bridge(8790, 99)?;

    let (mut io, _stdout, stderr) = cli_io("");
    let code = run_with(
        &[
            "status".to_string(),
            "--config-dir".to_string(),
            temp.path().display().to_string(),
        ],
        &mut io,
    );
    assert_eq!(code, EXIT_UNAVAILABLE);
    let message = stderr.text();
    assert!(message.contains("桥接协议版本不兼容"), "stderr：{message}");
    Ok(())
}

#[test]
fn missing_bridge_file_reports_daemon_not_running() -> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("bridge-missing")?;
    let (mut io, _stdout, stderr) = cli_io("");
    let code = run_with(
        &[
            "tasks".to_string(),
            "--config-dir".to_string(),
            temp.path().display().to_string(),
        ],
        &mut io,
    );
    assert_eq!(code, EXIT_UNAVAILABLE);
    assert!(
        stderr.text().contains("daemon 未运行"),
        "stderr：{}",
        stderr.text()
    );
    Ok(())
}

#[test]
fn status_prints_task_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = request["task_id"].as_str().unwrap_or("task-1");
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":40,"message":"已读取 12 个文件"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["status", "task-1"], &daemon.endpoint),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(request["type"], "query_status");
    assert_eq!(request["task_id"], "task-1");
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(
        output.contains("任务 task-1：运行中（40%）"),
        "输出：{output}"
    );
    assert!(
        output.contains("最近进度：已读取 12 个文件"),
        "输出：{output}"
    );
    Ok(())
}

#[test]
fn tasks_lists_every_snapshot_entry() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, _request| {
        send_frame(
            stream,
            json!({"type":"progress","task_id":"task-a","percent":40,"message":"读文件中"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":"task-b","summary":"已完成"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(&with_endpoint(&["tasks"], &daemon.endpoint), &mut io);
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(output.contains("当前任务（2 个）"), "输出：{output}");
    assert!(output.contains("task-a：运行中（40%）"), "输出：{output}");
    assert!(output.contains("task-b：已完成"), "输出：{output}");
    Ok(())
}

#[test]
fn tasks_prints_hint_when_snapshot_is_empty() -> Result<(), Box<dyn std::error::Error>> {
    // 只接受连接、不回任何帧：快照走静默窗口收口。
    let daemon = FakeDaemon::start(|_stream, _request| {
        thread::sleep(Duration::from_secs(3));
        Ok(())
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(&with_endpoint(&["tasks"], &daemon.endpoint), &mut io);
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert!(
        stdout.text().contains("当前没有可读取的任务"),
        "输出：{}",
        stdout.text()
    );
    Ok(())
}

#[test]
fn cancel_reports_acknowledgement() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = request["task_id"].as_str().unwrap_or("task-1");
        send_frame(
            stream,
            json!({"type":"failed","task_id":task_id,"error":"已被用户取消"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["cancel", "task-1"], &daemon.endpoint),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(request["type"], "cancel_task");
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(
        output.contains("已向 daemon 发送取消请求"),
        "输出：{output}"
    );
    assert!(output.contains("已被用户取消"), "输出：{output}");
    Ok(())
}

#[test]
fn help_and_version_go_to_stdout() {
    let (mut io, stdout, _stderr) = cli_io("");
    assert_eq!(run_with(&args(&["--help"]), &mut io), EXIT_OK);
    assert!(stdout.text().contains("用法："));

    let (mut io, stdout, _stderr) = cli_io("");
    assert_eq!(run_with(&args(&["--version"]), &mut io), EXIT_OK);
    assert!(stdout.text().contains("melody-agents-cli"));
}

#[test]
fn unknown_option_is_a_usage_error() {
    let (mut io, _stdout, stderr) = cli_io("");
    assert_eq!(run_with(&args(&["run", "--nope"]), &mut io), EXIT_USAGE);
    assert!(
        stderr.text().contains("参数错误"),
        "stderr：{}",
        stderr.text()
    );
}

#[test]
fn oversized_stdin_is_rejected() {
    let huge = "x".repeat(MAX_PROMPT_BYTES + 1);
    let (mut io, _stdout, stderr) = cli_io(&huge);
    assert_eq!(run_with(&args(&["run"]), &mut io), EXIT_USAGE);
    assert!(stderr.text().contains("超过"), "stderr：{}", stderr.text());
}

#[test]
fn oversized_stdin_buffer_is_not_read_to_the_end() -> Result<(), Box<dyn std::error::Error>> {
    // 用 `Read` 计数确认：超限后不再继续把整条流读进内存。
    struct Counting {
        remaining: usize,
        consumed: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let take = buffer.len().min(self.remaining);
            for slot in buffer.iter_mut().take(take) {
                *slot = b'x';
            }
            self.remaining -= take;
            self.consumed += take;
            Ok(take)
        }
    }

    let mut source = Counting {
        remaining: MAX_PROMPT_BYTES * 4,
        consumed: 0,
    };
    let mut reader = BufReader::new(&mut source);
    let error = read_stdin(&mut reader).err();
    drop(reader);
    assert!(error.is_some());
    // 只多读了 BufReader 自己的缓冲区（8 KiB），没有把整条 2 MiB 的流读完。
    assert!(
        source.consumed <= MAX_PROMPT_BYTES + 8 * 1024,
        "读入字节数 {} 超过上限太多",
        source.consumed
    );
    Ok(())
}

// ── steer ─────────────────────────────────────────────────────────────────

#[test]
fn steer_sends_text_and_prints_completion() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":42,"message":"已读文件"}),
        )?;
        send_frame(
            stream,
            json!({"type":"completed","task_id":task_id,"summary":"按 steer 补了测试","session_id":"sess-2"}),
        )
    })?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["steer", "task-1", "补一个测试"], &daemon.endpoint),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();

    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(
        output.contains("已向任务 task-1 发送 steer 指令"),
        "{output}"
    );
    assert!(output.contains("[ 42%] 已读文件"), "{output}");
    assert!(output.contains("[完成]"), "{output}");
    assert!(output.contains("摘要：按 steer 补了测试"), "{output}");
    assert!(output.contains("会话：sess-2"), "{output}");
    assert_eq!(request["type"], "steer_task");
    assert_eq!(request["task_id"], "task-1");
    assert_eq!(request["text"], "补一个测试");
    Ok(())
}

#[test]
fn steer_reads_text_from_stdin() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":10,"message":"收到"}),
        )?;
        // 保持连接直到客户端超时，模拟「任务仍在运行」。
        hold_until_client_closes(stream)
    })?;

    let (mut io, _stdout, stderr) = cli_io("从标准输入来的指令\n第二行");
    let code = run_with(
        &with_endpoint(&["steer", "task-9", "--timeout", "1"], &daemon.endpoint),
        &mut io,
    );
    let request = daemon.request()?;
    daemon.join();
    assert_eq!(code, EXIT_OK, "stderr：{}", stderr.text());
    assert_eq!(request["text"], "从标准输入来的指令\n第二行");
    Ok(())
}

#[test]
fn steer_timeout_is_a_success_with_running_hint() -> Result<(), Box<dyn std::error::Error>> {
    // daemon 收到请求后保持连接、只在超时之后才关闭。
    let daemon = FakeDaemon::start(|stream, _request| hold_until_client_closes(stream))?;

    let (mut io, stdout, stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(
            &["steer", "task-3", "继续", "--timeout", "1"],
            &daemon.endpoint,
        ),
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_OK, "steer 送达即成功，stderr：{}", stderr.text());
    let output = stdout.text();
    assert!(output.contains("仍在运行"), "{output}");
    assert!(output.contains("[已送达]"), "{output}");
    Ok(())
}

#[test]
fn steer_json_emits_progress_then_terminal_event() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":30,"message":"分析"}),
        )?;
        send_frame(
            stream,
            json!({"type":"failed","task_id":task_id,"error":"工作区未授权"}),
        )
    })?;

    let (mut io, stdout, _stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(&["steer", "task-1", "再试一次", "--json"], &daemon.endpoint),
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_FAILURE, "任务失败应退出 1");
    let events: Vec<Value> = stdout
        .text()
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["event"], "progress");
    assert_eq!(events[0]["percent"], 30);
    assert_eq!(events[1]["event"], "failed");
    assert_eq!(events[1]["error"], "工作区未授权");
    Ok(())
}

#[test]
fn steer_json_without_terminal_frame_emits_accepted() -> Result<(), Box<dyn std::error::Error>> {
    let daemon = FakeDaemon::start(|stream, request| {
        let task_id = task_id_of(request)?;
        send_frame(
            stream,
            json!({"type":"progress","task_id":task_id,"percent":20,"message":"继续跑"}),
        )?;
        hold_until_client_closes(stream)
    })?;

    let (mut io, stdout, _stderr) = cli_io("");
    let code = run_with(
        &with_endpoint(
            &["steer", "task-1", "继续", "--json", "--timeout", "1"],
            &daemon.endpoint,
        ),
        &mut io,
    );
    daemon.join();
    assert_eq!(code, EXIT_OK);
    let events: Vec<Value> = stdout
        .text()
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["event"], "progress");
    assert_eq!(events[1]["event"], "steer_accepted");
    assert_eq!(events[1]["task_id"], "task-1");
    assert!(events[1]["waited_seconds"].as_f64().is_some());
    Ok(())
}

#[test]
fn steer_rejects_blank_text_with_usage_exit() -> Result<(), Box<dyn std::error::Error>> {
    let (mut io, _stdout, stderr) = cli_io("   ");
    let code = run_with(&args(&["steer", "task-1"]), &mut io);
    assert_eq!(code, EXIT_USAGE);
    let message = stderr.text();
    assert!(message.contains("steer 指令不能为空"), "{message}");
    Ok(())
}
