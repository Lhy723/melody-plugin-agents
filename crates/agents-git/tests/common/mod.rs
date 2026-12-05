//! 集成测试的公共脚手架。
//!
//! 三件东西：
//!
//! 1. [`TempRepo`]：临时 Git 仓库（`git init` + 本地 user 配置 + 若干提交）。
//!    测试里对本 crate **之外**的临时仓库跑 `git` 是允许且必须的 —— 这条红线禁止的是
//!    对插件仓库本身动 git；
//! 2. [`FailingRunner`]：只让某一条子命令失败的命令执行器，用来验证错误包装；
//! 3. [`FakeServer`]：`std TcpListener` 手写的假 HTTP 服务，四家 Forge 客户端的请求头、
//!    URL 编码与响应解析全部对着它验，**不打真实网络**。
//!
//! 红线同样适用于测试：没有 `unwrap` / `expect`，所有失败都用 `?` 或显式 `Err` 返回。

#![allow(dead_code)]

use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agents_git::{
    CommandInvocation, CommandOutput, CommandRunner, GitError, GitRepo, RealCommandRunner,
};
use tempfile::TempDir;

/// 测试用的统一错误类型。
pub type TestResult<T = ()> = Result<T, Box<dyn Error>>;

// ── 临时仓库 ────────────────────────────────────────────────────────────────

/// 一个已经 `git init` 的临时仓库。
pub struct TempRepo {
    /// 持有临时目录，drop 时自动删除。
    temp: TempDir,
    /// 仓库根（`<temp>/repo`）。
    pub path: PathBuf,
}

impl TempRepo {
    /// 建一个空仓库（分支 `main`，无提交）。
    pub fn init() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("repo");
        fs::create_dir(&path)?;
        let repo = Self { temp, path };
        repo.git(&["init", "-b", "main"])?;
        repo.git(&["config", "user.name", "melody 测试"])?;
        repo.git(&["config", "user.email", "test@melody.invalid"])?;
        // 用户全局配置可能开着 gpg 签名或 autocrlf，这里全部按测试需要覆盖。
        repo.git(&["config", "commit.gpgsign", "false"])?;
        repo.git(&["config", "core.autocrlf", "false"])?;
        repo.git(&["config", "core.safecrlf", "false"])?;
        // 用户全局配置可能开着 diff3 / zdiff3 冲突风格，会让「冲突块里有没有 base 段」
        // 变成一个随机器而变的断言。测试里固定成标准 merge 风格。
        repo.git(&["config", "merge.conflictStyle", "merge"])?;
        Ok(repo)
    }

    /// 建仓库并写入两个文件、做一次提交。
    pub fn seeded() -> TestResult<Self> {
        let repo = Self::init()?;
        repo.write("README.md", "# 示例项目\n\n第一行。\n")?;
        repo.write("src/main.rs", "fn main() {\n    println!(\"你好\");\n}\n")?;
        repo.commit_all("初始提交")?;
        Ok(repo)
    }

    /// 临时根目录（Worktree 常放在这里）。
    pub fn temp_root(&self) -> &Path {
        self.temp.path()
    }

    /// 跑一条 git 命令，返回 stdout。
    pub fn git(&self, args: &[&str]) -> TestResult<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {:?} 失败（退出码 {:?}）：{}",
                args,
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// 跑一条 git 命令，允许失败（制造冲突等场景）。输出被捕获而不是打到测试日志里。
    pub fn git_raw(&self, args: &[&str]) -> TestResult<i32> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .output()?;
        output.status.code().ok_or_else(|| "git 被信号终止".into())
    }

    /// 写文件（自动建父目录）。
    pub fn write(&self, relative: &str, content: &str) -> TestResult<()> {
        let target = self.path.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, content)?;
        Ok(())
    }

    /// 写原始字节（造 CRLF、二进制用）。
    pub fn write_bytes(&self, relative: &str, content: &[u8]) -> TestResult<()> {
        let target = self.path.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, content)?;
        Ok(())
    }

    /// `git add -A` + `git commit`，返回提交 sha。
    pub fn commit_all(&self, message: &str) -> TestResult<String> {
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-m", message])?;
        Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_string())
    }

    /// 打开本仓库的 [`GitRepo`]。
    pub fn open(&self) -> TestResult<GitRepo> {
        Ok(GitRepo::open(&self.path)?)
    }

    /// 打开本仓库，并把它所在临时目录加成 Worktree 授权根。
    pub fn open_with_worktree_root(&self) -> TestResult<GitRepo> {
        Ok(GitRepo::open(&self.path)?.with_allowed_root(self.temp.path()))
    }
}

// ── 只让指定子命令失败的 runner ─────────────────────────────────────────────

/// 除了一条指定子命令外，其余全部转交真实 runner。
pub struct FailingRunner {
    /// 命中的子命令（在参数里出现即算命中）。
    pub subcommand: String,
    /// 返回的退出码。
    pub code: i32,
    /// 返回的 stderr。
    pub stderr: String,
}

impl CommandRunner for FailingRunner {
    fn run(&self, invocation: &CommandInvocation) -> Result<CommandOutput, GitError> {
        if invocation.args.iter().any(|arg| arg == &self.subcommand) {
            return Ok(CommandOutput {
                code: self.code,
                stdout: String::new(),
                stderr: self.stderr.clone(),
            });
        }
        RealCommandRunner::new().run(invocation)
    }
}

// ── 假 HTTP 服务 ────────────────────────────────────────────────────────────

/// 一条预置响应。
#[derive(Debug, Clone)]
pub struct FakeResponse {
    /// 状态码。
    pub status: u16,
    /// 响应体。
    pub body: String,
}

impl FakeResponse {
    /// 200 + JSON。
    pub fn json(body: &str) -> Self {
        Self {
            status: 200,
            body: body.to_string(),
        }
    }

    /// 指定状态码。
    pub fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_string(),
        }
    }
}

/// 服务端收到的请求。
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// 方法。
    pub method: String,
    /// 请求目标（含查询串）。
    pub target: String,
    /// 头部（名字保留原大小写）。
    pub headers: Vec<(String, String)>,
    /// 请求体。
    pub body: String,
}

impl RecordedRequest {
    /// 按名字取头部（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 取查询参数（已百分号解码）。
    pub fn query_value(&self, key: &str) -> Option<String> {
        let query = self.target.split_once('?')?.1;
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            if name == key {
                return urlencoding::decode(value)
                    .ok()
                    .map(|text| text.into_owned());
            }
        }
        None
    }

    /// 路径部分（不含查询串）。
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or(&self.target)
    }
}

/// 手写的假 HTTP 服务：按顺序回放预置响应，并记录收到的请求。
pub struct FakeServer {
    /// `http://127.0.0.1:<port>`。
    pub base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    /// 启动服务，回放 `responses`（按请求顺序）。
    pub fn start(responses: Vec<FakeResponse>) -> TestResult<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let shared_requests = Arc::clone(&requests);
        let shared_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut pending: VecDeque<FakeResponse> = responses.into_iter().collect();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !shared_stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                if pending.is_empty() {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let response = pending.pop_front();
                        serve(&mut stream, response, &shared_requests);
                        if pending.is_empty() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}"),
            requests,
            stop,
            handle: Some(handle),
        })
    }

    /// 取已记录的请求快照。
    pub fn requests(&self) -> TestResult<Vec<RecordedRequest>> {
        let guard = self.requests.lock().map_err(|_| "请求记录锁中毒")?;
        Ok(guard.clone())
    }

    /// 停止服务并返回全部请求。
    pub fn finish(mut self) -> TestResult<Vec<RecordedRequest>> {
        let requests = self.requests()?;
        self.stop();
        Ok(requests)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve(
    stream: &mut TcpStream,
    response: Option<FakeResponse>,
    sink: &Arc<Mutex<Vec<RecordedRequest>>>,
) {
    // macOS/BSD 上 `accept` 回来的是**非阻塞** socket（继承自 listener）。不显式切回
    // 阻塞，读请求头时会立刻拿到 `WouldBlock`，服务端于是不回包 —— 表现就是「偶发
    // 连接被重置」，且只在机器忙的时候复现。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(raw) = read_http_request(stream) else {
        return;
    };
    if let Some(request) = parse_request(&raw) {
        if let Ok(mut guard) = sink.lock() {
            guard.push(request);
        }
    }
    let response = response.unwrap_or(FakeResponse::json("{}"));
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let payload = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        reason,
        response.body.len(),
        response.body
    );
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

/// 读到一个完整的 HTTP 请求（头 + `Content-Length` 指定的体）。
fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(head_end) = find_head_end(&buffer) {
            let body_start = head_end + 4;
            let length = content_length(&buffer[..head_end]);
            while buffer.len() < body_start + length {
                let read = stream.read(&mut chunk)?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            return Ok(buffer);
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(buffer);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn content_length(head: &[u8]) -> usize {
    let text = String::from_utf8_lossy(head);
    for line in text.split("\r\n") {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                return value.trim().parse().unwrap_or(0);
            }
        }
    }
    0
}

fn parse_request(raw: &[u8]) -> Option<RecordedRequest> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some(RecordedRequest {
        method,
        target,
        headers,
        body: body.to_string(),
    })
}
