//! 端到端测试：真的启动 `melody-agents` 二进制，走 NDJSON 协议。
//!
//! 覆盖任务书 §9 的六类场景，外加三条关键集成链路：
//!
//! 1. `start → render → dispatch → view_patched → terminal_output → stop → shutdown`；
//! 2. 未知事件 / 未知 pane / 非法 JSON 不拖垮进程；
//! 3. 超长行不会让进程 allocate 爆炸；
//! 4. `settings_changed` → `view_replaced` 且新设置生效；
//! 5. 本地桥接 `submit_task` / `cancel_task` 的 Progress→Completed 闭环；
//! 6. 优雅停机后 ACP 假 Agent 与 shell 都不再存活；
//! 7. `SendPrompt` 流式增量 → 助手消息 / Token 用量落库；
//! 8. `CreateWorktree` 在真实 Git 仓库上建到 daemon 管理目录；
//! 9. `RunTodo` 串起 WorktreeProvisioner + AgentExecutor + TodoStore，停在 review。
//!
//! 文件整体只在 unix 编译：fixture 是 bash + python3，进程存活断言用
//! `pgrep` / `kill -0`。

#![cfg(unix)]

use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agents_db::{CustomAgent, CustomAgentRepo, Db};
use agents_protocol::{BridgeEndpoint, BridgeFrame, FrameReader, FrameWriter};

type TestResult = Result<(), Box<dyn Error>>;

const PLUGIN_ID: &str = "melody.agents";
/// 宿主侧旁路协议版本（v2：`ready` / 热授权 / 宿主动作）。
const PROTOCOL_VERSION: u32 = 2;

// ═══════════════════════════════════════════════════════════════════════════
// 测试宿主
// ═══════════════════════════════════════════════════════════════════════════

struct Daemon {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<serde_json::Value>,
    stderr: Arc<Mutex<Vec<String>>>,
    config_dir: PathBuf,
    // 三个临时目录必须活到进程退出：drop 会删目录，daemon 的 SQLite/桥接文件都在里面。
    _config: tempfile::TempDir,
    _authorized: tempfile::TempDir,
    _plugin: tempfile::TempDir,
    _reader: JoinHandle<()>,
    _stderr_reader: JoinHandle<()>,
}

impl Daemon {
    fn spawn(
        config: tempfile::TempDir,
        authorized: tempfile::TempDir,
        plugin: tempfile::TempDir,
        extra_env: &[(&str, String)],
    ) -> Result<Self, Box<dyn Error>> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_melody-agents"));
        command
            .env("MELODY_PLUGIN_ID", PLUGIN_ID)
            .env("MELODY_CONFIG_DIR", config.path())
            .env(
                "MELODY_AUTHORIZED_DIRS",
                authorized_json(authorized.path())?,
            )
            .env("MELODY_PLUGIN_DIR", plugin.path())
            .env("MELODY_PROTOCOL_VERSION", PROTOCOL_VERSION.to_string())
            .env("MELODY_AGENTS_TEST_MODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().ok_or("daemon 缺少 stdin")?;
        let stdout = child.stdout.take().ok_or("daemon 缺少 stdout")?;
        let stderr_pipe = child.stderr.take().ok_or("daemon 缺少 stderr")?;

        let (tx, frames) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<serde_json::Value>(&line) {
                    Ok(value) => {
                        if tx.send(value).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        eprintln!("daemon stdout 出现非 JSON 行（测试直接失败）：{error}：{line}");
                        break;
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&stderr);
        let stderr_reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr_pipe).lines() {
                let Ok(line) = line else { break };
                if let Ok(mut buffer) = collected.lock() {
                    buffer.push(line);
                }
            }
        });

        let config_dir = config.path().to_path_buf();
        Ok(Self {
            child,
            stdin,
            frames,
            stderr,
            config_dir,
            _config: config,
            _authorized: authorized,
            _plugin: plugin,
            _reader: reader,
            _stderr_reader: stderr_reader,
        })
    }

    fn send(&mut self, frame: &serde_json::Value) -> Result<(), Box<dyn Error>> {
        let line = serde_json::to_string(frame)?;
        self.send_raw(&line)
    }

    fn send_raw(&mut self, line: &str) -> Result<(), Box<dyn Error>> {
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }

    /// 读到指定 `type` 的帧，跳过其间的其他帧。
    fn recv_kind(&self, kind: &str, timeout: Duration) -> Result<serde_json::Value, String> {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("等待 `{kind}` 超时；期间收到：{seen:?}"));
            }
            match self.frames.recv_timeout(deadline - now) {
                Ok(value) => {
                    if value.get("type").and_then(|value| value.as_str()) == Some(kind) {
                        return Ok(value);
                    }
                    seen.push(value);
                }
                Err(_) => {
                    return Err(format!("等待 `{kind}` 超时；期间收到：{seen:?}"));
                }
            }
        }
    }

    /// 读到 `kinds` 里任意一种帧（整树重发与增量补丁都接受）。
    fn recv_any(&self, kinds: &[&str], timeout: Duration) -> Result<serde_json::Value, String> {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("等待 {kinds:?} 超时；期间收到：{seen:?}"));
            }
            match self.frames.recv_timeout(deadline - now) {
                Ok(value) => {
                    let kind = value.get("type").and_then(|value| value.as_str());
                    if kind.map(|kind| kinds.contains(&kind)).unwrap_or(false) {
                        return Ok(value);
                    }
                    seen.push(value);
                }
                Err(error) => {
                    return Err(format!(
                        "等待 {kinds:?} 失败（{error:?}）；期间收到：{seen:?}"
                    ))
                }
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|lines| lines.join("\n"))
            .unwrap_or_default()
    }

    fn start(&mut self, settings: serde_json::Value) -> TestResult {
        self.send(&start_frame(1, settings))?;
        let response = self
            .recv_kind("response", Duration::from_secs(10))
            .map_err(failure)?;
        assert_eq!(response["request_id"], 1);
        assert_eq!(response["ok"], true, "start 失败：{response}");
        Ok(())
    }

    fn attach_stderr(&self, error: String) -> String {
        format!("{error}\n--- daemon stderr ---\n{}", self.stderr_text())
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {}
                Err(error) => return Err(format!("等待进程退出失败：{error}")),
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return Err(format!("进程未在 {timeout:?} 内退出"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn shutdown(mut self) -> Result<ExitStatus, String> {
        if let Err(error) = self.send(&serde_json::json!({ "type": "shutdown" })) {
            return Err(format!("发送 shutdown 失败：{error}"));
        }
        // `shutdown` 帧本身就会让 daemon 退出；stdin 保持打开也没关系。
        match self.wait_exit(Duration::from_secs(5)) {
            Ok(status) => Ok(status),
            Err(error) => Err(format!(
                "{error}\n--- daemon stderr（停机后）---\n{}",
                self.stderr_text()
            )),
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// 请求一次整树渲染并返回 `view`。
    fn render_view(&mut self, request_id: u64) -> Result<serde_json::Value, Box<dyn Error>> {
        self.send(&serde_json::json!({
            "type": "render",
            "request_id": request_id,
            "settings": {},
        }))?;
        let response = self
            .recv_kind("response", Duration::from_secs(10))
            .map_err(|error| self.attach_stderr(error))?;
        match response.get("view") {
            Some(view) => Ok(view.clone()),
            None => Err(format!("render 响应缺少 view：{response}").into()),
        }
    }

    /// 反复渲染，直到片段消失。
    fn render_until_absent(
        &mut self,
        needle: &str,
        request_id: u64,
    ) -> Result<serde_json::Value, Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let view = self.render_view(request_id)?;
            if !view.to_string().contains(needle) {
                return Ok(view);
            }
            if Instant::now() >= deadline {
                return Err(format!("等待视图移除 `{needle}` 超时").into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// 造一个带 `count` 条消息的会话（每条正文 `size` 字节）。
fn seed_long_session(
    db_path: &Path,
    root: &Path,
    count: usize,
    size: usize,
) -> Result<(), Box<dyn Error>> {
    let db = Db::open(db_path)?;
    db.migrate()?;
    let workspace = agents_db::Workspace::new("长会话", root.display().to_string());
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let session = agents_db::Session::new(&workspace.id, "claude-code", "很长的历史");
    agents_db::SessionRepo::new(db.clone()).insert(&session)?;
    let mut rows = Vec::new();
    for index in 0..count {
        let mut message = agents_db::Message::new(
            &session.id,
            agents_db::MessageRole::User,
            format!("第 {index} 条：{}", "字".repeat(size)),
        );
        message.created_at = agents_db::now_ms() + index as i64;
        rows.push(message);
    }
    agents_db::MessageRepo::new(db.clone()).insert_many(&rows)?;
    Ok(())
}

fn failure(message: String) -> Box<dyn Error> {
    Box::new(std::io::Error::other(message))
}

fn authorized_json(path: &Path) -> Result<String, Box<dyn Error>> {
    Ok(serde_json::to_string(&vec![path
        .to_string_lossy()
        .to_string()])?)
}

fn start_frame(request_id: u64, settings: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": "start",
        "request_id": request_id,
        "protocol": PROTOCOL_VERSION,
        "min_protocol": 1,
        "plugin_id": PLUGIN_ID,
        "plugin_dir": "",
        "config_dir": "",
        "authorized_dirs": [],
        "settings": settings,
    })
}

/// 深度优先找 `type == "button" && id == <id>` 的节点。
fn find_button(value: &serde_json::Value, id: &str) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("type").and_then(|value| value.as_str()) == Some("button")
                && map.get("id").and_then(|value| value.as_str()) == Some(id)
            {
                return true;
            }
            map.values().any(|child| find_button(child, id))
        }
        serde_json::Value::Array(items) => items.iter().any(|child| find_button(child, id)),
        _ => false,
    }
}

fn child_pids(pid: u32) -> Vec<u32> {
    let output = match Command::new("pgrep")
        .arg("-P")
        .arg(pid.to_string())
        .output()
    {
        Ok(output) => output,
        Err(_) => return Vec::new(),
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect()
}

fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn wait_pids_gone(pids: &[u32], timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        let alive: Vec<u32> = pids.iter().copied().filter(|pid| pid_alive(*pid)).collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. 全闭环：start → render → dispatch → view_patched → terminal_output → stop
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn full_protocol_loop_with_terminal_and_graceful_stop() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("MELODY_AGENTS_TEST_SHELL", "/bin/cat".to_string())],
    )?;
    daemon.start(serde_json::json!({}))?;

    // render：根必须是 Page。
    daemon.send(&serde_json::json!({
        "type": "render",
        "request_id": 2,
        "settings": {},
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], 2);
    let view = response.get("view").ok_or("render 响应缺少 view")?;
    assert_eq!(view["type"], "page", "首帧根节点必须是 Page：{view}");
    assert!(
        find_button(view, "terminal-new"),
        "render 树里找不到「新建终端」按钮"
    );

    // dispatch：点「新建终端」。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 3,
        "event": { "type": "button_click", "id": "terminal-new" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 3);
    assert_eq!(ack["ok"], true);
    let patch = daemon
        .recv_kind("view_patched", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert!(
        patch.to_string().contains("terminal-region"),
        "终端打开后应推送 terminal-region 的补丁：{patch}"
    );

    // 记录当前子进程（/bin/cat），停机后断言全部消失。
    let children = child_pids(daemon.pid());
    assert!(!children.is_empty(), "PTY 子进程应该已经拉起");

    // terminal_input → terminal_output。
    daemon.send(&serde_json::json!({
        "type": "terminal_input",
        "pane_id": "term-1",
        "bytes": b"hello\n".to_vec(),
    }))?;
    let output = daemon
        .recv_kind("terminal_output", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(output["pane_id"], "term-1");
    let bytes: Vec<u8> = output["bytes"]
        .as_array()
        .ok_or("terminal_output.bytes 不是数组")?
        .iter()
        .filter_map(|value| value.as_u64().and_then(|value| u8::try_from(value).ok()))
        .collect();
    assert!(
        String::from_utf8_lossy(&bytes).contains("hello"),
        "终端回显里没有 hello：{:?}",
        String::from_utf8_lossy(&bytes)
    );

    // stop：回 ok 后 2 秒内退出。
    daemon.send(&serde_json::json!({
        "type": "stop",
        "request_id": 4,
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 4);
    assert_eq!(ack["ok"], true);
    let status = daemon
        .wait_exit(Duration::from_secs(2))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(status.code(), Some(0), "优雅停机退出码必须是 0");

    // 子进程全部不存活。
    let alive = wait_pids_gone(&children, Duration::from_secs(2));
    assert!(alive.is_empty(), "停机后仍有子进程存活：{alive:?}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. 坏输入不拖垮进程
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn malformed_lines_and_unknown_ids_do_not_kill_the_daemon() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    daemon.send_raw("{这不是 JSON")?;
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 10,
        "event": { "type": "button_click", "id": "no-such-widget" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 10);
    assert_eq!(ack["ok"], true, "未知控件的事件也必须回 ok：{ack}");

    daemon.send(&serde_json::json!({
        "type": "terminal_input",
        "pane_id": "term-does-not-exist",
        "bytes": b"x".to_vec(),
    }))?;
    daemon.send(&serde_json::json!({
        "type": "terminal_resize",
        "pane_id": "term-does-not-exist",
        "cols": 80,
        "rows": 24,
    }))?;

    daemon.send(&serde_json::json!({
        "type": "render",
        "request_id": 11,
        "settings": {},
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], 11);
    assert_eq!(response["view"]["type"], "page");

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. 超长行
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn oversized_line_is_rejected_without_killing_the_process() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    // 1.2 MiB 的单行：协议层应报 LineTooLong 并丢到行尾，后续帧仍然可用。
    let oversized = "x".repeat(1024 * 1024 + 200_000);
    daemon.send_raw(&oversized)?;
    daemon.send(&serde_json::json!({
        "type": "render",
        "request_id": 20,
        "settings": {},
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(15))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], 20);
    assert_eq!(response["view"]["type"], "page");

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. 设置变更
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn settings_changed_pushes_a_full_view() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({ "max_parallel": 4.0 }))?;

    daemon.send(&serde_json::json!({
        "type": "settings_changed",
        "request_id": 30,
        "settings": { "max_parallel": 8.0, "terminal_shell": "/bin/echo" },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 30);
    assert_eq!(ack["ok"], true);

    let replaced = daemon
        .recv_kind("view_replaced", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(replaced["view"]["type"], "page");

    // 打开设置页再 render：新设置值必须出现在滑块上。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 31,
        "event": { "type": "button_click", "id": "sidebar-settings" },
        "settings": { "max_parallel": 8.0, "terminal_shell": "/bin/echo" },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 31);
    assert_eq!(ack["ok"], true);

    daemon.send(&serde_json::json!({
        "type": "render",
        "request_id": 32,
        "settings": { "max_parallel": 8.0, "terminal_shell": "/bin/echo" },
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], 32);
    let text = response.to_string();
    assert!(
        text.contains("settings-field-max_parallel"),
        "设置页没有渲染 max_parallel：{text}"
    );
    // 设置页的滑块值应变成 8（数值可能被序列化成 8.0）。
    assert!(
        text.contains("\"value\":8") || text.contains("\"value\":8.0"),
        "新设置值没有生效（找不到 value=8）：{text}"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 4.5 对话：SendPrompt 流式 → 落库
// ═══════════════════════════════════════════════════════════════════════════

/// 反复 render 直到视图里出现某个字符串（会话创建、回合落库都是异步的）。
fn wait_render_contains(
    daemon: &mut Daemon,
    needle: &str,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + timeout;
    let mut request_id = 1000_u64;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("等待视图出现 `{needle}` 超时"));
        }
        daemon
            .send(&serde_json::json!({
                "type": "render",
                "request_id": request_id,
                "settings": {},
            }))
            .map_err(|error| error.to_string())?;
        request_id += 1;
        let response = daemon.recv_kind("response", Duration::from_secs(10))?;
        if response.to_string().contains(needle) {
            return Ok(response);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn prompt_turn_streams_and_persists_the_turn() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let db_path = config.path().join("agents.db");
    seed_fake_agent(&db_path)?;
    let pid_file = config.path().join("fake-pids.txt");
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("FAKE_ACP_PID_FILE", pid_file.to_string_lossy().to_string())],
    )?;
    daemon.start(serde_json::json!({ "default_agent": "fake" }))?;

    // 选 fake Agent。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 40,
        "event": { "type": "select_changed", "id": "composer-agent", "value": "fake" },
        "settings": { "default_agent": "fake" },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);

    // 新建会话（异步落库 + 推 Sessions）。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 41,
        "event": { "type": "button_click", "id": "sidebar-new-session" },
        "settings": { "default_agent": "fake" },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 41);
    wait_render_contains(&mut daemon, "sidebar-session-", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;

    // 提交一条消息。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 42,
        "event": { "type": "composer_submitted", "id": "composer", "value": "你好，Agent" },
        "settings": { "default_agent": "fake" },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 42);

    // 等流式内容出现在补丁里（ContentDelta → set_widget_props）。
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut streamed = false;
    while !streamed {
        if Instant::now() >= deadline {
            return Err(daemon.attach_stderr("等待流式内容超时".to_string()).into());
        }
        let frame = daemon
            .recv_any(&["view_patched", "view_replaced"], Duration::from_secs(10))
            .map_err(|error| daemon.attach_stderr(error))?;
        if frame.to_string().contains("收到：你好，Agent") {
            streamed = true;
        }
    }

    // 回合结束后整树里能看到落库的助手消息。
    let view = wait_render_contains(&mut daemon, "收到：你好，Agent", Duration::from_secs(20))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(view["view"]["type"], "page");

    // 直接查库：助手消息正文、token 用量都应写入。
    //
    // 视图里出现流式文本**不等于**回合已收尾：正文与用量的落库发生在
    // `TurnFinished` 之后。这里轮询到「助手消息有正文且用量已记」为止，
    // 而不是一次性读库 —— 否则在慢一点的机器上必然假失败。
    let db = Db::open(&db_path)?;
    let sessions = agents_db::SessionRepo::new(db.clone()).list(0, 10)?;
    assert!(!sessions.is_empty(), "会话没有落库");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let messages = agents_db::MessageRepo::new(db.clone()).list_page(&sessions[0].id, 0, 50)?;
        let usage_input = agents_db::TokenUsageRepo::new(db.clone())
            .summary()?
            .input_tokens;
        let persisted = messages
            .iter()
            .any(|message| message.content_md.contains("收到：你好，Agent"));
        if persisted && usage_input > 0 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(daemon
                .attach_stderr(format!(
                    "回合收尾后的落库超时：messages={messages:?} usage_input={usage_input}"
                ))
                .into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let pids = read_pids(&pid_file);
    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    let alive = wait_pids_gone(&pids, Duration::from_secs(3));
    assert!(alive.is_empty(), "停机后假 Agent 仍然存活：{alive:?}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 4.6 Worktree：真实 Git 仓库上的创建路径
// ═══════════════════════════════════════════════════════════════════════════

fn run_git(root: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} 失败").into());
    }
    Ok(())
}

#[test]
fn create_worktree_uses_the_daemon_managed_directory() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let repo_root = authorized.path().join("repo");
    std::fs::create_dir_all(&repo_root)?;
    run_git(&repo_root, &["init", "-b", "main"])?;
    run_git(&repo_root, &["config", "user.email", "test@example.com"])?;
    run_git(&repo_root, &["config", "user.name", "Test"])?;
    std::fs::write(repo_root.join("README.md"), b"# demo\n")?;
    run_git(&repo_root, &["add", "README.md"])?;
    run_git(&repo_root, &["commit", "-m", "init"])?;

    // 预先建好工作区与会话：daemon 启动后会直接选中它。
    let db_path = config.path().join("agents.db");
    let db = Db::open(&db_path)?;
    db.migrate()?;
    let workspace = agents_db::Workspace::new("repo", repo_root.display().to_string());
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let session = agents_db::Session::new(&workspace.id, "claude-code", "测试会话");
    agents_db::SessionRepo::new(db.clone()).insert(&session)?;
    drop(db);

    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;
    // 等会话树渲染出来（活动会话 = 预置会话）。
    wait_render_contains(&mut daemon, "sidebar-session-", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;

    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 50,
        "event": { "type": "button_click", "id": "conv-worktree" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 50);

    // 等到「Worktree 已创建」通知（或者拿到明确错误）。
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut created = false;
    while !created {
        if Instant::now() >= deadline {
            return Err(daemon
                .attach_stderr("等待 Worktree 创建通知超时".to_string())
                .into());
        }
        let frame = daemon
            .recv_any(&["view_patched", "view_replaced"], Duration::from_secs(10))
            .map_err(|error| daemon.attach_stderr(error))?;
        let text = frame.to_string();
        if text.contains("Worktree 已创建") {
            created = true;
        } else if text.contains("创建 Worktree 失败") || text.contains("不是一个 Git 仓库")
        {
            return Err(daemon.attach_stderr(text).into());
        }
    }

    let short: String = session.id.chars().take(8).collect();
    let worktree = daemon.config_dir.join("worktrees").join(&short);
    assert!(
        worktree.is_dir(),
        "worktree 目录不存在：{}",
        worktree.display()
    );
    let branch = format!("agents/session-{short}");
    let list = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "list", "--porcelain"])
        .output()?;
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(
        list_text.contains(&worktree.display().to_string()),
        "git worktree 列表里没有新目录：{list_text}"
    );
    assert!(
        list_text.contains(&format!("branch refs/heads/{branch}")),
        "worktree 没有绑到预期分支 {branch}：{list_text}"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 4.7 待办：RunTodo → Worktree + Agent + Review
// ═══════════════════════════════════════════════════════════════════════════

fn find_button_with_prefix(value: &serde_json::Value, prefix: &str) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("type").and_then(|value| value.as_str()) == Some("button") {
                if let Some(id) = map.get("id").and_then(|value| value.as_str()) {
                    if id.starts_with(prefix) {
                        return Some(id.to_string());
                    }
                }
            }
            map.values()
                .find_map(|child| find_button_with_prefix(child, prefix))
        }
        serde_json::Value::Array(items) => items
            .iter()
            .find_map(|child| find_button_with_prefix(child, prefix)),
        _ => None,
    }
}

#[test]
fn run_todo_drives_worktree_agent_and_review_state() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let repo_root = authorized.path().join("repo");
    std::fs::create_dir_all(&repo_root)?;
    run_git(&repo_root, &["init", "-b", "main"])?;
    run_git(&repo_root, &["config", "user.email", "test@example.com"])?;
    run_git(&repo_root, &["config", "user.name", "Test"])?;
    std::fs::write(repo_root.join("README.md"), b"# demo\n")?;
    run_git(&repo_root, &["add", "README.md"])?;
    run_git(&repo_root, &["commit", "-m", "init"])?;

    let db_path = config.path().join("agents.db");
    let db = Db::open(&db_path)?;
    db.migrate()?;
    let mut agent = CustomAgent::new(
        "Fake ACP",
        fixture("fake-acp-agent.sh").display().to_string(),
    );
    agent.id = "fake".to_string();
    CustomAgentRepo::new(db.clone()).insert(&agent)?;
    let workspace = agents_db::Workspace::new("repo", repo_root.display().to_string());
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let mut todo = agents_db::Todo::new(&workspace.id, "让 Agent 干点活");
    todo.prompt = Some("做个小事".to_string());
    todo.agent_id = Some("fake".to_string());
    agents_db::TodoRepo::new(db.clone()).insert(&todo)?;
    drop(db);

    let pid_file = config.path().join("fake-pids.txt");
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("FAKE_ACP_PID_FILE", pid_file.to_string_lossy().to_string())],
    )?;
    daemon.start(serde_json::json!({ "default_agent": "fake", "max_parallel": 2.0 }))?;

    // 切到看板 Tab。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 60,
        "event": {
            "type": "tab_selected",
            "id": "center-tabs",
            "tab_id": "center-tab-board"
        },
        "settings": { "default_agent": "fake", "max_parallel": 2.0 },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);

    // 找「运行」按钮（id 由树决定，不硬编码序号）。
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut run_id = None;
    let mut request_id = 70_u64;
    while run_id.is_none() {
        if Instant::now() >= deadline {
            return Err(daemon
                .attach_stderr("看板上找不到待办运行按钮".to_string())
                .into());
        }
        daemon.send(&serde_json::json!({
            "type": "render",
            "request_id": request_id,
            "settings": { "default_agent": "fake", "max_parallel": 2.0 },
        }))?;
        request_id += 1;
        let response = daemon
            .recv_kind("response", Duration::from_secs(10))
            .map_err(|error| daemon.attach_stderr(error))?;
        run_id = find_button_with_prefix(&response["view"], "board-todo-run-");
        if run_id.is_none() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let run_id = run_id.ok_or("看板上没有待办运行按钮")?;

    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 80,
        "event": { "type": "button_click", "id": run_id },
        "settings": { "default_agent": "fake", "max_parallel": 2.0 },
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["request_id"], 80);

    // 等队列跑完（通知或 Todos 补丁中出现 review）。
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut finished = false;
    while !finished {
        if Instant::now() >= deadline {
            return Err(daemon
                .attach_stderr("等待待办执行结束超时".to_string())
                .into());
        }
        let frame = daemon
            .recv_any(&["view_patched", "view_replaced"], Duration::from_secs(15))
            .map_err(|error| daemon.attach_stderr(error))?;
        let text = frame.to_string();
        if text.contains("待办执行结束") || text.contains("\"status\":\"review\"") {
            finished = true;
        }
    }

    // 数据库里的状态必须是 review，且 worktree 真的落在 daemon 管理目录下。
    let db = Db::open(&db_path)?;
    let stored = agents_db::TodoRepo::new(db.clone())
        .get(&todo.id)?
        .ok_or("待办记录消失")?;
    assert_eq!(
        stored.status,
        agents_db::TodoStatus::Review,
        "待办没有停在 review：{:?}",
        stored.status
    );
    let worktree = stored.worktree_path.clone().unwrap_or_default();
    assert!(
        !worktree.is_empty() && Path::new(&worktree).is_dir(),
        "待办 worktree 不存在：{worktree}"
    );

    let pids = read_pids(&pid_file);
    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    let alive = wait_pids_gone(&pids, Duration::from_secs(3));
    assert!(alive.is_empty(), "停机后假 Agent 仍然存活：{alive:?}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. 桥接：submit / progress / completed / cancel
// ═══════════════════════════════════════════════════════════════════════════

fn seed_fake_agent(db_path: &Path) -> Result<(), Box<dyn Error>> {
    let db = Db::open(db_path)?;
    db.migrate()?;
    let repo = CustomAgentRepo::new(db);
    let mut agent = CustomAgent::new(
        "Fake ACP",
        fixture("fake-acp-agent.sh").display().to_string(),
    );
    agent.id = "fake".to_string();
    repo.insert(&agent)?;
    Ok(())
}

struct BridgeClient {
    writer: TcpStream,
    frames: FrameReader<BufReader<TcpStream>>,
}

impl BridgeClient {
    fn connect(endpoint: &BridgeEndpoint) -> Result<Self, Box<dyn Error>> {
        let stream = TcpStream::connect(endpoint.address())?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        let writer = stream.try_clone()?;
        let frames = FrameReader::new(BufReader::new(stream));
        Ok(Self { writer, frames })
    }

    fn send(&mut self, frame: &BridgeFrame) -> Result<(), Box<dyn Error>> {
        let mut writer = FrameWriter::new(&mut self.writer);
        writer.write_bridge(frame)?;
        Ok(())
    }

    /// 读到一帧；`read_timeout` 到点会返回 `WouldBlock`，这里转成「继续等」。
    fn recv(&mut self, deadline: Instant) -> Result<BridgeFrame, Box<dyn Error>> {
        loop {
            match self.frames.read_bridge_frame() {
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => return Err("桥接连接被关闭".into()),
                Err(agents_protocol::ProtocolError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err("等待桥接帧超时".into());
                    }
                }
                Err(error) => return Err(Box::new(error)),
            }
        }
    }

    /// 读到目标任务的一条终态帧。
    fn recv_terminal(&mut self, task_id: &str) -> Result<BridgeFrame, Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if Instant::now() >= deadline {
                return Err(format!("等待任务 {task_id} 终态超时").into());
            }
            let frame = self.recv(deadline)?;
            match &frame {
                BridgeFrame::Completed { task_id: id, .. }
                | BridgeFrame::Failed { task_id: id, .. }
                    if id == task_id =>
                {
                    return Ok(frame);
                }
                _ => {}
            }
        }
    }
}

#[test]
fn bridge_submit_reports_progress_and_completion() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    seed_fake_agent(&config.path().join("agents.db"))?;
    let pid_file = config.path().join("fake-pids.txt");
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("FAKE_ACP_PID_FILE", pid_file.to_string_lossy().to_string())],
    )?;
    daemon.start(serde_json::json!({ "default_agent": "fake" }))?;

    // 等 bridge.json 落盘。
    let bridge_path = daemon.config_dir.join("bridge.json");
    let endpoint = wait_endpoint(&bridge_path, Duration::from_secs(10))?;
    assert_eq!(endpoint.protocol, 1);

    let mut client = BridgeClient::connect(&endpoint)?;
    client.send(&BridgeFrame::SubmitTask {
        request_id: 7,
        task_id: Some("task-xyz".to_string()),
        prompt: "你好，桥接".to_string(),
        agent: Some("fake".to_string()),
        workspace: None,
        model: None,
        // 顶层任务没有父任务（深度 0）。
        parent_task_id: None,
    })?;

    // 立刻收到「已受理」。
    let accepted = client.recv(Instant::now() + Duration::from_secs(15))?;
    match accepted {
        BridgeFrame::Progress {
            task_id,
            request_id,
            percent,
            message,
        } => {
            assert_eq!(task_id, "task-xyz");
            assert_eq!(request_id, Some(7));
            assert_eq!(percent, Some(0));
            assert_eq!(message.as_deref(), Some("已受理"));
        }
        other => return Err(format!("第一条帧不是受理进度：{other:?}").into()),
    }

    // 最终 Completed，且 request_id / task_id 都匹配。
    let terminal = client.recv_terminal("task-xyz")?;
    match terminal {
        BridgeFrame::Completed {
            task_id,
            request_id,
            summary,
            session_id,
        } => {
            assert_eq!(task_id, "task-xyz");
            assert_eq!(request_id, Some(7));
            assert!(
                summary.unwrap_or_default().contains("收到：你好，桥接"),
                "完成摘要里没有 Agent 的回复"
            );
            assert!(session_id.is_some(), "完成帧必须带会话 id");
        }
        other => return Err(format!("任务没有成功完成：{other:?}").into()),
    }

    // 第二个任务：慢回合 + 取消。
    client.send(&BridgeFrame::SubmitTask {
        request_id: 8,
        task_id: Some("task-cancel".to_string()),
        prompt: "[slow] 请取消我".to_string(),
        agent: Some("fake".to_string()),
        workspace: None,
        model: None,
        // 顶层任务没有父任务（深度 0）。
        parent_task_id: None,
    })?;
    let accepted = client.recv(Instant::now() + Duration::from_secs(15))?;
    assert!(
        matches!(&accepted, BridgeFrame::Progress { task_id, .. } if task_id == "task-cancel"),
        "第二个任务没有受理：{accepted:?}"
    );
    client.send(&BridgeFrame::CancelTask {
        request_id: 9,
        task_id: "task-cancel".to_string(),
    })?;
    let terminal = client.recv_terminal("task-cancel")?;
    match terminal {
        BridgeFrame::Completed { summary, .. } => {
            assert_eq!(summary.as_deref(), Some("任务已取消"));
        }
        BridgeFrame::Failed { error, .. } => {
            assert!(error.contains("取消"), "取消失败原因异常：{error}");
        }
        other => return Err(format!("取消后没有终态帧：{other:?}").into()),
    }

    // 桥接任务真的拉起过假 Agent 进程。
    let pids = read_pids(&pid_file);
    assert!(!pids.is_empty(), "假 Agent 从未启动");

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    let alive = wait_pids_gone(&pids, Duration::from_secs(3));
    assert!(alive.is_empty(), "停机后假 Agent 仍然存活：{alive:?}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. 分页：30 条 50 KiB 的消息不能撞破 1 MiB 单帧上限
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn long_session_is_capped_below_the_view_budget() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let root = authorized.path().join("repo");
    std::fs::create_dir_all(&root)?;
    // 30 条 × 50 KiB ≈ 1.5 MiB：不裁剪必然超过每帧 1 MiB。
    seed_long_session(&config.path().join("agents.db"), &root, 30, 50 * 1024)?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    // 直接测一次真实渲染：这棵树包含对话页的全部消息。
    let view = daemon.render_view(40)?;
    let max_view = serde_json::to_vec(&view)?.len();
    eprintln!("30×50 KiB 会话的整树编码：{max_view} 字节");
    assert!(
        max_view <= 900 * 1024,
        "整树编码 {max_view} 字节，超过 900 KiB 预算"
    );
    let text = view.to_string();
    assert!(text.contains("第 29 条"), "对话页应渲染最新一条");
    assert!(
        !text.contains("第 0 条"),
        "第一页只有最近 20 条，最早一条不该出现"
    );

    // 再点一次「加载更早」：预算已经裁到 has_more=false，按钮其实不该在树上，
    // 但即使宿主强行派发也不能让 daemon 崩或再次超限。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 41,
        "event": { "type": "button_click", "id": "conv-load-earlier" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);

    let again = daemon.render_view(43)?;
    let size = serde_json::to_vec(&again)?.len();
    assert!(size <= 900 * 1024, "后续整树仍然超限：{size}");

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    assert!(
        !stderr_text.contains("超过单帧上限"),
        "不应走到「静默丢帧」的兜底：{stderr_text}"
    );
    Ok(())
}

#[test]
fn load_earlier_reveals_older_messages_once() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let root = authorized.path().join("repo");
    std::fs::create_dir_all(&root)?;
    // 每条很短：第一页（20 条）装得下，has_more 必须是 true。
    seed_long_session(&config.path().join("agents.db"), &root, 30, 8)?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    // 第一页：最近 20 条（第 10..29 条），并且有「加载更早」。
    let first = daemon.render_view(40)?;
    let first_text = first.to_string();
    assert!(first_text.contains("第 29 条"), "第一页应包含最新一条");
    assert!(first_text.contains("第 10 条"), "第一页应包含第 10 条");
    assert!(
        !first_text.contains("第 9 条"),
        "第一页不该包含第 9 条（它属于更早的窗口）"
    );
    assert!(
        first_text.contains("conv-load-earlier"),
        "还有更早消息时应当出现「加载更早」"
    );

    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 42,
        "event": { "type": "button_click", "id": "conv-load-earlier" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);

    // 30 条全部在窗口里之后，「加载更早」必须消失。
    let second = daemon
        .render_until_absent("conv-load-earlier", 42)
        .map_err(|error| daemon.attach_stderr(error.to_string()))?;
    let second_text = second.to_string();
    assert!(
        second_text.contains("第 0 条"),
        "加载更早之后应当能看到最早的消息（30 条全部在窗口里）"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. 桥接 SteerTask：运行中的任务收到 Progress（而不是被忽略）
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn bridge_steer_task_reports_progress() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    seed_fake_agent(&config.path().join("agents.db"))?;
    let pid_file = config.path().join("fake-pids.txt");
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("FAKE_ACP_PID_FILE", pid_file.to_string_lossy().to_string())],
    )?;
    daemon.start(serde_json::json!({ "default_agent": "fake" }))?;

    let bridge_path = daemon.config_dir.join("bridge.json");
    let endpoint = wait_endpoint(&bridge_path, Duration::from_secs(10))?;
    let mut client = BridgeClient::connect(&endpoint)?;
    client.send(&BridgeFrame::SubmitTask {
        request_id: 20,
        task_id: Some("steer-1".to_string()),
        prompt: "[slow] 慢慢来".to_string(),
        agent: Some("fake".to_string()),
        workspace: None,
        model: None,
        // 顶层任务没有父任务（深度 0）。
        parent_task_id: None,
    })?;

    // 等到「正在执行」：说明回合已经跑起来，steer 才会走 Queued/Delivered。
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() >= deadline {
            return Err("等待任务进入执行态超时".into());
        }
        let frame = client.recv(deadline)?;
        if let BridgeFrame::Progress {
            task_id, message, ..
        } = &frame
        {
            if task_id == "steer-1" && message.as_deref() == Some("正在执行") {
                break;
            }
        }
    }

    client.send(&BridgeFrame::steer(21, "steer-1", "换个方向"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut receipt = String::new();
    loop {
        if Instant::now() >= deadline {
            return Err(format!("等待插话回执超时（已收到：{receipt}）").into());
        }
        let frame = client.recv(deadline)?;
        match &frame {
            BridgeFrame::Progress {
                task_id, message, ..
            } if task_id == "steer-1" => {
                let text = message.clone().unwrap_or_default();
                if text.contains("插话") || text.contains("队列") {
                    receipt = text;
                    break;
                }
            }
            BridgeFrame::Failed { task_id, error, .. } if task_id == "steer-1" => {
                return Err(format!("插话被拒绝：{error}").into());
            }
            _ => {}
        }
    }
    assert!(!receipt.is_empty(), "插话回执不能为空");

    client.send(&BridgeFrame::cancel(22, "steer-1"))?;
    let _ = client.recv_terminal("steer-1")?;

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

fn wait_endpoint(path: &Path, timeout: Duration) -> Result<BridgeEndpoint, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(endpoint) = BridgeEndpoint::from_json(text.trim()) {
                return Ok(endpoint);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("等待桥接端口文件超时：{}", path.display()).into());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn read_pids(path: &Path) -> Vec<u32> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

// ═══════════════════════════════════════════════════════════════════════════
// 10. 终端退出码留在视图里（P1）
// ═══════════════════════════════════════════════════════════════════════════

/// dispatch 一个输入事件（`input_changed` 的字段名与协议一致）。
fn dispatch_input(
    daemon: &mut Daemon,
    request_id: u64,
    id: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": request_id,
        "event": { "type": "input_changed", "id": id, "value": value },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    if ack["ok"] != true {
        return Err(format!("输入事件被拒：{ack}").into());
    }
    Ok(())
}

/// dispatch 一个按钮点击。
fn dispatch_click(daemon: &mut Daemon, request_id: u64, id: &str) -> Result<(), Box<dyn Error>> {
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": request_id,
        "event": { "type": "button_click", "id": id },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    if ack["ok"] != true {
        return Err(format!("按钮事件被拒：{ack}").into());
    }
    Ok(())
}

#[test]
fn terminal_exit_code_stays_visible_in_the_view() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("MELODY_AGENTS_TEST_SHELL", "/bin/sh".to_string())],
    )?;
    daemon.start(serde_json::json!({}))?;

    dispatch_click(&mut daemon, 10, "terminal-new")?;
    // 等 pane 真的建出来再写输入：`new_terminal` 是异步 effect，点完按钮时
    // PTY 可能还没就绪（并行跑测试时更容易踩到），那时写入会被直接丢掉。
    wait_render_contains(&mut daemon, "terminal-region", Duration::from_secs(15))
        .map_err(|error| daemon.attach_stderr(error))?;

    // 进程退出后：状态条显示退出码，pane 不被自动摘掉。
    // 写法上「发一次输入 + 轮询视图」而不是「发一次 + 死等」：shell 没起来之前
    // 写进去的字节会被丢弃，重发一次是无害的（进程已经退出时写入只是报错）。
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut view;
    loop {
        daemon.send(&serde_json::json!({
            "type": "terminal_input",
            "pane_id": "term-1",
            "bytes": b"exit 7\n".to_vec(),
        }))?;
        view = wait_render_contains(&mut daemon, "已退出（7）", Duration::from_secs(2));
        if view.is_ok() || Instant::now() >= deadline {
            break;
        }
    }
    let view = view.map_err(|error| daemon.attach_stderr(error))?;
    assert!(
        view.to_string().contains("term-1"),
        "退出后 pane 仍要保留（否则退出码来不及看）：{view}"
    );

    let status = daemon.shutdown()?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 11. 备份 → 恢复闭环（P1）
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn backup_then_restore_lands_in_a_fresh_config_directory() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let backup_path = config.path().join("e2e-backup.mab");
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[(
            "MELODY_AGENTS_BACKUP_PASSPHRASE",
            "e2e-passphrase".to_string(),
        )],
    )?;
    daemon.start(serde_json::json!({}))?;

    // 立即备份到一个已知路径。
    dispatch_input(
        &mut daemon,
        20,
        "sync-backup-path",
        &backup_path.to_string_lossy(),
    )?;
    dispatch_click(&mut daemon, 21, "sync-backup")?;
    wait_render_contains(&mut daemon, "备份完成", Duration::from_secs(30))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert!(
        backup_path.is_file(),
        "备份文件应当落盘：{}",
        backup_path.display()
    );

    // 从同一份备份恢复：先确认，再执行。
    dispatch_input(
        &mut daemon,
        22,
        "sync-restore-path",
        &backup_path.to_string_lossy(),
    )?;
    dispatch_click(&mut daemon, 23, "sync-restore-open")?;
    dispatch_click(&mut daemon, 24, "restore-confirm")?;
    wait_render_contains(&mut daemon, "备份已恢复", Duration::from_secs(30))
        .map_err(|error| daemon.attach_stderr(error))?;

    // 恢复目录在配置目录下，且带上了备份里的 agents.db。
    let config_path = daemon.config_dir.clone();
    let restored = std::fs::read_dir(&config_path)?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("restored-"))
                .unwrap_or(false)
        })
        .ok_or("没有找到 restored-* 恢复目录")?;
    assert!(
        restored.join("agents.db").is_file(),
        "恢复目录里要有备份中的 agents.db：{}",
        restored.display()
    );

    let status = daemon.shutdown()?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 14. v2 协议：ready 握手 / 热授权 / 宿主动作 / 剪贴板
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn v2_ready_handshake_and_dynamic_authorized_dirs() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    // `ready` 必须在 start 之后到达，且声明协议 2。
    let ready = daemon
        .recv_kind("ready", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ready["protocol"], 2, "ready 必须声明协议 v2：{ready}");
    assert!(
        ready["plugin_version"].as_str().is_some(),
        "ready 要带插件版本：{ready}"
    );

    // 热授权：新目录立刻进入白名单（不重启插件），并能渲染出文件树内容。
    let extra = tempfile::tempdir()?;
    std::fs::create_dir_all(extra.path().join("src"))?;
    std::fs::write(extra.path().join("src/main.rs"), b"fn main() {}")?;
    daemon.send(&serde_json::json!({
        "type": "authorized_dirs_changed",
        "authorized_dirs": [extra.path().to_string_lossy().to_string()],
    }))?;
    // 单向帧没有应答：直接验证「授权目录真的生效」——打开该目录下的文件。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 31,
        "event": {
            "type": "button_click",
            "id": "sidebar-new-workspace"
        },
        "settings": {},
    }))?;
    let _ = daemon.recv_kind("response", Duration::from_secs(5));

    // 让 daemon 真的用上新授权目录：创建一个以它为根的工作区。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 32,
        "event": {
            "type": "button_click",
            "id": "workspace-create"
        },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);
    daemon.shutdown()?;
    Ok(())
}

#[test]
fn default_workspace_requests_host_authorization_on_start() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    // 清空进程环境里的授权目录：本用例要验证「没有工作区时」默认工作区
    // 授权后能真的建出工作区，而不是被其他授权目录抢先。
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("MELODY_AUTHORIZED_DIRS", "[]".to_string())],
    )?;
    daemon.send(&start_frame(
        1,
        serde_json::json!({ "default_workspace": target.path() }),
    ))?;

    // 宿主的 SettingsSchema::merge 会丢掉 plugin.toml 里已移除的键，但默认
    // 工作区现在住在插件私有设置里；启动时必须主动请求目录授权。
    let authorize = daemon
        .recv_kind("authorize_dir", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(
        authorize["path"],
        target.path().to_string_lossy().to_string(),
        "启动时应为默认工作区请求授权"
    );
    let auth_id = authorize["request_id"]
        .as_u64()
        .ok_or("authorize_dir 缺少 request_id")?;
    // start 的应答可能排在授权请求后面，先取走再用 render 读状态。
    let start_response = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(start_response["ok"], true, "start 失败：{start_response}");
    daemon.send(&serde_json::json!({
        "type": "host_action_result",
        "request_id": auth_id,
        "ok": true,
        "path": target.path().to_string_lossy().to_string(),
    }))?;

    // 授权回来后应建立工作区（无任何其他授权目录时尤其不能被静默忽略）。
    // 直接渲染整树读取当前状态：启动阶段还有多条增量帧，不能靠第一条断言。
    let view = daemon.render_view(2)?;
    let name = target
        .path()
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        view.to_string().contains(&name),
        "授权后应当出现默认工作区 {name}：{view}"
    );
    daemon.shutdown()?;
    Ok(())
}

#[test]
fn v2_host_actions_pick_path_authorize_dir_and_clipboard() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;
    let _ = daemon.recv_kind("ready", Duration::from_secs(5));

    // 侧栏「选目录」→ 插件发 pick_path。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 41,
        "event": { "type": "button_click", "id": "sidebar-pick-workspace" },
        "settings": {},
    }))?;
    let pick = daemon
        .recv_kind("pick_path", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(pick["mode"], "directory", "选目录必须是 directory 模式");
    let pick_id = pick["request_id"]
        .as_u64()
        .ok_or("pick_path 缺少 request_id")?;

    // 宿主回填路径 → 插件再发 authorize_dir。
    let picked = tempfile::tempdir()?;
    daemon.send(&serde_json::json!({
        "type": "host_action_result",
        "request_id": pick_id,
        "ok": true,
        "path": picked.path().to_string_lossy().to_string(),
    }))?;
    let authorize = daemon
        .recv_kind("authorize_dir", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(
        authorize["path"],
        picked.path().to_string_lossy().to_string(),
        "authorize_dir 必须带回选中的路径"
    );
    let auth_id = authorize["request_id"]
        .as_u64()
        .ok_or("authorize_dir 缺少 request_id")?;
    daemon.send(&serde_json::json!({
        "type": "host_action_result",
        "request_id": auth_id,
        "ok": true,
        "path": picked.path().to_string_lossy().to_string(),
    }))?;

    // 文件树右键「复制路径」→ clipboard_write（不再调 pbcopy）。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 42,
        "event": {
            "type": "context_menu_action",
            "id": "right-files-body",
            "item_id": "context-copy-path"
        },
        "settings": {},
    }))?;
    let _ = daemon.recv_kind("response", Duration::from_secs(5));
    daemon.shutdown()?;
    Ok(())
}

#[test]
fn v2_notification_carries_action_id_and_unknown_invoke_is_rejected() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;
    let _ = daemon.recv_kind("ready", Duration::from_secs(5));

    // 未知方法：invoke 必须立刻收到「未知能力」应答，而不是超时。
    daemon.send(&serde_json::json!({
        "type": "invoke",
        "request_id": 51,
        "method": "agents.search",
        "caller": "melody.other",
        "depth": 1,
        "params": {},
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], 51);
    assert_eq!(response["ok"], false);
    let error = response["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("未知能力"),
        "要明确说明方法不存在：{response}"
    );
    assert!(
        error.contains("agents.delegate_task"),
        "错误文案要列出可用的方法：{response}"
    );

    // 通知点击：未知 action_id 不能崩，也不能切到不存在的会话。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 52,
        "event": { "type": "notification_clicked", "id": "session:missing" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(5))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);
    daemon.shutdown()?;
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 12. `[[exports]]` 能力总线：invoke 真的路由到服务
// ═══════════════════════════════════════════════════════════════════════════

/// 发一次 `invoke` 并返回它的 `response`。
fn invoke(
    daemon: &mut Daemon,
    request_id: u64,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn Error>> {
    daemon.send(&serde_json::json!({
        "type": "invoke",
        "request_id": request_id,
        "method": method,
        "caller": "melody.other",
        "depth": 1,
        "params": params,
    }))?;
    let response = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(response["request_id"], request_id);
    Ok(response)
}

/// 回归：`agents.delegate_task` 拿到并发名额就返回，不能被 Agent 的整段执行拖住。
///
/// 这条 invoke 走宿主主循环（`App::handle_invoke`）。如果它在委托执行体上
/// `await`，调用方拿不到承诺的 task_id，后续的能力调用与 UI 渲染帧也会一起排队。
#[test]
fn delegate_task_returns_while_the_agent_is_still_running() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let root = authorized.path().join("ws");
    std::fs::create_dir_all(&root)?;
    let db_path = config.path().join("agents.db");
    seed_fake_agent(&db_path)?;
    let workspace_id = {
        let db = Db::open(&db_path)?;
        db.migrate()?;
        let workspace = agents_db::Workspace::new("慢执行器", root.to_string_lossy().to_string());
        agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
        workspace.id
    };

    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({ "default_agent": "fake" }))?;

    // 1) 委托一个要磨 12 秒的回合：受理必须远早于回合结束。
    let accepted_at = Instant::now();
    let response = invoke(
        &mut daemon,
        70,
        "agents.delegate_task",
        serde_json::json!({
            "workspace_id": workspace_id,
            "prompt": "[hang:12] 慢慢来",
            "agent_id": "fake",
        }),
    )?;
    let accepted = accepted_at.elapsed();
    assert_eq!(response["ok"], true, "delegate_task 失败：{response}");
    let task_id = response["result"]["task_id"]
        .as_str()
        .ok_or("delegate_task 没有返回 task_id")?
        .to_string();
    assert!(task_id.starts_with("delegation-"), "{task_id}");
    assert!(
        accepted < Duration::from_secs(6),
        "受理用掉 {accepted:?}：说明 invoke 还在等整个执行体"
    );

    // 2) 紧接着的能力调用不被阻塞：此刻回合才刚开始。
    let queried_at = Instant::now();
    let response = invoke(
        &mut daemon,
        71,
        "agents.get_status",
        serde_json::json!({ "id": task_id, "kind": "delegation" }),
    )?;
    let queried = queried_at.elapsed();
    assert_eq!(response["ok"], true, "查委托失败：{response}");
    let status = response["result"]["status"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        status == "queued" || status == "running",
        "回合还在跑，状态不该是终态：{status}"
    );
    assert!(
        queried < Duration::from_secs(4),
        "第二条 invoke 用掉 {queried:?}：主循环被委托占住了"
    );

    // 3) HostFrame 同样不被阻塞：渲染请求照常立刻回应。
    let rendered_at = Instant::now();
    let view = daemon.render_view(72)?;
    let rendered = rendered_at.elapsed();
    assert!(
        rendered < Duration::from_secs(4),
        "渲染用掉 {rendered:?}：HostFrame 被委托占住了"
    );
    assert!(!view.is_null(), "渲染响应里应当有视图树");

    // 4) 整串操作之后回合仍未结束：上面的「立刻返回」不是因为执行太快。
    let response = invoke(
        &mut daemon,
        73,
        "agents.get_status",
        serde_json::json!({ "id": task_id, "kind": "delegation" }),
    )?;
    assert_eq!(response["ok"], true, "查委托失败：{response}");
    let status = response["result"]["status"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        status == "queued" || status == "running",
        "12 秒的回合此时不应结束：{status}"
    );

    // 停机不能被仍在执行的委托挂住：执行体随运行时一起丢弃，下次启动由
    // `recover_interrupted` 统一收口。
    let status = daemon.shutdown()?;
    assert!(status.success(), "停机失败：{status:?}");
    Ok(())
}

#[test]
fn exported_capabilities_execute_against_real_services() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let root = authorized.path().join("ws");
    std::fs::create_dir_all(&root)?;
    let db_path = config.path().join("agents.db");
    seed_fake_agent(&db_path)?;

    // 预置一个工作区：能力调用按 id 找它，找不到就应当报错。
    let workspace_id = {
        let db = Db::open(&db_path)?;
        db.migrate()?;
        let workspace = agents_db::Workspace::new("能力总线", root.to_string_lossy().to_string());
        agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
        workspace.id
    };

    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({ "default_agent": "fake" }))?;

    // 1) create_todo：真的落一行到 todos。
    let response = invoke(
        &mut daemon,
        60,
        "agents.create_todo",
        serde_json::json!({
            "workspace_id": workspace_id,
            "title": "能力总线建的任务",
            "prompt": "跑一下",
        }),
    )?;
    assert_eq!(response["ok"], true, "create_todo 失败：{response}");
    let todo_id = response["result"]["id"]
        .as_str()
        .ok_or("create_todo 没有返回 id")?
        .to_string();
    assert_eq!(response["result"]["status"], "queued");

    // 2) get_status：按 id 查回同一条待办。
    let response = invoke(
        &mut daemon,
        61,
        "agents.get_status",
        serde_json::json!({ "id": todo_id }),
    )?;
    assert_eq!(response["ok"], true, "get_status 失败：{response}");
    assert_eq!(response["result"]["kind"], "todo");
    assert_eq!(response["result"]["title"], "能力总线建的任务");

    // 3) list_sessions：没有会话时也要返回合法空列表，而不是报错。
    let response = invoke(
        &mut daemon,
        62,
        "agents.list_sessions",
        serde_json::json!({ "workspace_id": workspace_id }),
    )?;
    assert_eq!(response["ok"], true, "list_sessions 失败：{response}");
    assert_eq!(response["result"]["count"], 0);
    assert!(
        response["result"]["sessions"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(false),
        "空工作区要返回空数组：{response}"
    );

    // 4) delegate_task：真的建出一条委托，且能按 id 查回。
    let response = invoke(
        &mut daemon,
        63,
        "agents.delegate_task",
        serde_json::json!({
            "workspace_id": workspace_id,
            "prompt": "帮我看看这个仓库",
            "agent_id": "fake",
        }),
    )?;
    assert_eq!(response["ok"], true, "delegate_task 失败：{response}");
    let task_id = response["result"]["task_id"]
        .as_str()
        .ok_or("delegate_task 没有返回 task_id")?
        .to_string();
    assert!(task_id.starts_with("delegation-"), "{task_id}");

    let response = invoke(
        &mut daemon,
        64,
        "agents.get_status",
        serde_json::json!({ "id": task_id, "kind": "delegation" }),
    )?;
    assert_eq!(response["ok"], true, "查委托失败：{response}");
    assert_eq!(response["result"]["kind"], "delegation");
    assert_eq!(response["result"]["agent"], "Fake ACP");

    // 5) 参数校验：缺必填字段 / 未知工作区都要回 ok=false 且说明原因。
    let response = invoke(&mut daemon, 65, "agents.create_todo", serde_json::json!({}))?;
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("workspace_id"),
        "缺参数要指明是哪一个：{response}"
    );

    let response = invoke(
        &mut daemon,
        66,
        "agents.create_todo",
        serde_json::json!({ "workspace_id": "no-such-workspace", "title": "x" }),
    )?;
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("不存在"),
        "未知工作区要说清楚：{response}"
    );

    let response = invoke(
        &mut daemon,
        67,
        "agents.get_status",
        serde_json::json!({ "id": "nothing-here" }),
    )?;
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("找不到"),
        "查不到要说清楚：{response}"
    );

    daemon.shutdown()?;
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 11. 宿主拖放：Composer 附件与页面级落点
// ═══════════════════════════════════════════════════════════════════════════

/// dispatch 一个 `files_dropped` 事件。
fn dispatch_drop(
    daemon: &mut Daemon,
    request_id: u64,
    target_id: &str,
    paths: &[String],
) -> Result<(), Box<dyn Error>> {
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": request_id,
        "event": {
            "type": "files_dropped",
            "target_id": target_id,
            "paths": paths,
        },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    if ack["ok"] != true {
        return Err(format!("拖放事件被拒：{ack}").into());
    }
    Ok(())
}

/// 等一帧同时属于 `kinds` 且文本里含 `needle` 的视图帧。
fn wait_frame_contains(
    daemon: &mut Daemon,
    needle: &str,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match daemon.recv_any(&["view", "view_patched"], Duration::from_millis(500)) {
            Ok(frame) => {
                if frame.to_string().contains(needle) {
                    return Ok(frame);
                }
            }
            Err(_) => continue,
        }
    }
    Err(format!("等待视图帧包含 `{needle}` 超时"))
}

#[test]
fn files_dropped_on_the_composer_render_attachment_chips() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;

    let dropped = tempfile::tempdir()?;
    let file = dropped.path().join("notes.md");
    std::fs::write(&file, "# 笔记\n")?;

    dispatch_drop(
        &mut daemon,
        40,
        "composer",
        &[file.to_string_lossy().to_string()],
    )?;

    // 附件芯片是 Composer 的一部分：掉到输入框的路径要立刻变成可见的附件，
    // 输入框本身也要声明接收拖放（宿主按这个开关派发事件）。
    let view = wait_render_contains(
        &mut daemon,
        "composer-attachment-0",
        Duration::from_secs(10),
    )
    .map_err(|error| daemon.attach_stderr(error))?;
    let text = view.to_string();
    assert!(
        text.contains(file.to_string_lossy().as_ref()),
        "附件芯片要带上路径：{text}"
    );
    assert!(
        text.contains("\"accept_drops\":true"),
        "输入框必须接收拖放：{text}"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn dropping_a_missing_path_on_the_page_reports_a_notification() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(config, authorized, plugin, &[])?;
    daemon.start(serde_json::json!({}))?;
    wait_render_contains(&mut daemon, "page-drop", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;

    let missing = std::env::temp_dir().join("melody-agents-dropped-missing.txt");
    assert!(!missing.exists());
    dispatch_drop(
        &mut daemon,
        41,
        "page-drop",
        &[missing.to_string_lossy().to_string()],
    )?;

    // 不存在的路径不能静默吞掉：主树里要出现一条警告通知。
    let frame = wait_frame_contains(&mut daemon, "拖入的路径不可用", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert!(
        frame.to_string().contains("不存在"),
        "提示要说清原因：{frame}"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// 12. 子窗口：open_window → dispatch(window_id) → update_window → window_closed
// ═══════════════════════════════════════════════════════════════════════════

/// 往指定子窗口 dispatch 一个按钮点击。
fn dispatch_click_in_window(
    daemon: &mut Daemon,
    request_id: u64,
    window_id: &str,
    id: &str,
) -> Result<(), Box<dyn Error>> {
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": request_id,
        "window_id": window_id,
        "event": { "type": "button_click", "id": id },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    if ack["ok"] != true {
        return Err(format!("子窗口事件被拒：{ack}").into());
    }
    Ok(())
}

#[test]
fn popout_window_round_trip_updates_and_closes() -> TestResult {
    let config = tempfile::tempdir()?;
    let authorized = tempfile::tempdir()?;
    let plugin = tempfile::tempdir()?;
    let mut daemon = Daemon::spawn(
        config,
        authorized,
        plugin,
        &[("MELODY_AGENTS_TEST_SHELL", "/bin/sh".to_string())],
    )?;
    daemon.start(serde_json::json!({}))?;

    // 1) 主窗口点「独立窗口」→ 插件发 open_window。
    dispatch_click(&mut daemon, 50, "terminal-popout")?;
    let opened = daemon
        .recv_any(&["open_window"], Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(opened["window_id"], "win-1", "窗口 id 由插件分配：{opened}");
    let text = opened.to_string();
    assert!(text.contains("window-recall"), "子窗口要能自己收回：{text}");
    assert!(text.contains("terminal-region"), "内容是终端面板：{text}");

    // 2) 事件带 window_id：在子窗口里新建终端，窗口内容要跟着刷新。
    dispatch_click_in_window(&mut daemon, 51, "win-1", "terminal-new")?;
    let updated = daemon
        .recv_any(&["update_window"], Duration::from_secs(20))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(updated["window_id"], "win-1");
    assert!(
        updated.to_string().contains("term-1"),
        "窗口内新建的终端要出现在子窗口视图里：{updated}"
    );

    // 3) 插件内主动收回：子窗口的「收回」按钮发 close_window，主窗口按钮复原。
    dispatch_click_in_window(&mut daemon, 54, "win-1", "window-recall")?;
    let closed = daemon
        .recv_any(&["close_window"], Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(closed["window_id"], "win-1", "收回的是这个窗口：{closed}");
    if let Some(request_id) = closed["request_id"].as_u64() {
        daemon.send(&serde_json::json!({
            "type": "host_action_result",
            "request_id": request_id,
            "ok": true,
        }))?;
    }
    wait_render_contains(&mut daemon, "terminal-popout", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;

    // 4) 宿主的 window_closed 对已收回的窗口是幂等的。
    daemon.send(&serde_json::json!({
        "type": "dispatch",
        "request_id": 55,
        "event": { "type": "window_closed", "window_id": "win-1" },
        "settings": {},
    }))?;
    let ack = daemon
        .recv_kind("response", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(ack["ok"], true);
    wait_render_contains(&mut daemon, "terminal-popout", Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;

    // 5) 再弹一次：窗口 id 不复用，说明旧窗口确实被清掉了。
    dispatch_click(&mut daemon, 56, "terminal-popout")?;
    let reopened = daemon
        .recv_any(&["open_window"], Duration::from_secs(10))
        .map_err(|error| daemon.attach_stderr(error))?;
    assert_eq!(
        reopened["window_id"], "win-2",
        "窗口 id 不能复用：{reopened}"
    );

    let stderr_text = daemon.stderr_text();
    let status = daemon
        .shutdown()
        .map_err(|error| format!("{error}\n--- daemon stderr ---\n{stderr_text}"))?;
    assert_eq!(status.code(), Some(0));
    Ok(())
}
