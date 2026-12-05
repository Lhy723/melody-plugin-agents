//! 命令执行层。
//!
//! 所有 git 调用都必须经过 [`CommandRunner`]，理由有三条：
//!
//! 1. **可测**：注入假 runner 就能断言「调用了哪条命令、参数是什么」，不必真的建仓库；
//! 2. **统一超时**：[`DEFAULT_TIMEOUT`] 兜住 `git` 卡在 hooks、网络远端或巨大的
//!    `diff` 上的情况 —— sidecar 是单进程多线程，一条挂死的 git 会拖住整个工作台；
//! 3. **统一错误**：失败时把完整命令与截断输出一起带回，UI 才有东西可展示。
//!
//! 这里刻意不用 `std::process::Command::output()`：它在 `wait` 期间不读管道，
//! `git log` / `git diff` 这类输出超过管道缓冲（macOS 64 KiB）的命令会与子进程互相
//! 等死。因此 stdout/stderr 各起一个读线程，主线程只做「带超时的 `try_wait` 轮询」。

use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{GitError, GitResult};

/// 默认超时：30 秒。大仓库的 `git status` 或 `git diff` 偶尔会到秒级，
/// 但 30 秒还没结束一定是出了问题（hooks、网络远端、凭据提示）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// 错误信息里保留的输出字节上限。超出部分截断，避免一条错误把日志撑爆。
pub const MAX_ERROR_OUTPUT_BYTES: usize = 2048;

/// 一次命令调用的完整描述。
///
/// 假 runner 就是按这个结构做断言的：`program` + `args` + `cwd` 三元组能唯一确定
/// 「这次调用到底做了什么」，因此不需要额外的调用序号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInvocation {
    /// 可执行文件名（默认 `git`）。
    pub program: String,
    /// 参数列表（不含程序名）。
    pub args: Vec<String>,
    /// 工作目录。
    pub cwd: PathBuf,
    /// 需要写入 stdin 的内容；`None` 表示关闭 stdin。
    pub stdin: Option<String>,
}

impl CommandInvocation {
    /// 新建一次调用。
    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            stdin: None,
        }
    }

    /// 追加一个参数。
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// 批量追加参数。
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// 设置 stdin。
    #[must_use]
    pub fn stdin(mut self, data: impl Into<String>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    /// 人类可读的命令行：含空格的参数会加引号，方便直接贴进终端复现。
    pub fn describe(&self) -> String {
        let mut out = String::new();
        out.push_str(&quote_for_display(&self.program));
        for arg in &self.args {
            out.push(' ');
            out.push_str(&quote_for_display(arg));
        }
        out
    }
}

/// 命令执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// 退出码。被信号杀死时为 `-1`。
    pub code: i32,
    /// 标准输出（已按 UTF-8 宽松解码）。
    pub stdout: String,
    /// 标准错误（已按 UTF-8 宽松解码）。
    pub stderr: String,
}

impl CommandOutput {
    /// 是否成功退出。
    pub fn success(&self) -> bool {
        self.code == 0
    }

    /// 失败时用于报错的输出：优先 stderr，为空时退回 stdout，并做截断。
    pub fn error_excerpt(&self) -> String {
        let raw = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        let mut excerpt = String::from("；输出：");
        if trimmed.len() <= MAX_ERROR_OUTPUT_BYTES {
            excerpt.push_str(trimmed);
        } else {
            let mut cut = MAX_ERROR_OUTPUT_BYTES;
            while cut > 0 && !trimmed.is_char_boundary(cut) {
                cut -= 1;
            }
            excerpt.push_str(trimmed.get(..cut).unwrap_or(trimmed));
            excerpt.push_str("…（已截断）");
        }
        excerpt
    }
}

/// 命令执行器。实现者负责真正的进程创建；`GitRepo` 只依赖这个接口。
pub trait CommandRunner: Send + Sync {
    /// 执行一次命令。非零退出属于**正常返回**（`CommandOutput::code != 0`），
    /// 只有「起不来 / 超时 / 读输出失败」才是 `Err`。
    fn run(&self, invocation: &CommandInvocation) -> GitResult<CommandOutput>;
}

/// 走系统 `git` 的真实执行器。
#[derive(Debug, Clone)]
pub struct RealCommandRunner {
    timeout: Duration,
}

impl Default for RealCommandRunner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl RealCommandRunner {
    /// 使用默认 30 秒超时。
    pub fn new() -> Self {
        Self::default()
    }

    /// 自定义超时（测试与「大仓库模式」用）。
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// 当前超时设置。
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl CommandRunner for RealCommandRunner {
    fn run(&self, invocation: &CommandInvocation) -> GitResult<CommandOutput> {
        let describe = invocation.describe();
        let mut command = Command::new(&invocation.program);
        command
            .args(&invocation.args)
            .current_dir(&invocation.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if invocation.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        // GUI 进程在 Windows 上没有控制台：不设这个标志，每次 git 调用都会闪一个黑框。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command.spawn().map_err(|source| GitError::Spawn {
            command: describe.clone(),
            detail: source.to_string(),
        })?;

        let stdin_handle = match (child.stdin.take(), invocation.stdin.clone()) {
            (Some(mut pipe), Some(data)) => Some(thread::spawn(move || {
                // 写入失败（例如 git 提前退出）不影响结果判定，退出码才是真源。
                let _ = pipe.write_all(data.as_bytes());
                let _ = pipe.flush();
            })),
            _ => None,
        };
        let stdout_handle = child
            .stdout
            .take()
            .map(|pipe| thread::spawn(move || read_all(pipe)));
        let stderr_handle = child
            .stderr
            .take()
            .map(|pipe| thread::spawn(move || read_all(pipe)));

        let deadline = Instant::now() + self.timeout;
        let mut backoff = Duration::from_millis(1);
        let exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_millis(20));
                }
                Err(source) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitError::Spawn {
                        command: describe,
                        detail: format!("等待子进程失败：{source}"),
                    });
                }
            }
        };

        // 进程已退出（或已被杀），读线程会在管道 EOF 后结束。
        if let Some(handle) = stdin_handle {
            let _ = handle.join();
        }
        let stdout = join_reader(stdout_handle);
        let stderr = join_reader(stderr_handle);

        let Some(status) = exit else {
            return Err(GitError::Timeout {
                command: describe,
                seconds: self.timeout.as_secs(),
            });
        };

        Ok(CommandOutput {
            code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

/// 便捷别名：`Arc<dyn CommandRunner>`。`GitRepo` 内部就这么存。
pub type SharedRunner = Arc<dyn CommandRunner>;

fn read_all(mut pipe: impl Read) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = pipe.read_to_end(&mut buffer);
    buffer
}

fn join_reader(handle: Option<thread::JoinHandle<Vec<u8>>>) -> String {
    let Some(handle) = handle else {
        return String::new();
    };
    match handle.join() {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        // 读线程 panic 只可能是 OOM 级别的灾难，这里退化成空串而不是再炸一次。
        Err(_) => String::new(),
    }
}

fn quote_for_display(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '`'))
    {
        format!("'{}'", value.replace('\'', "'\\''"))
    } else {
        value.to_string()
    }
}

impl fmt::Display for CommandInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}
