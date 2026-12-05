//! Agent 子进程的启动与**进程组**回收。
//!
//! Agent 几乎都是「一次启动、再拉一堆子进程」的形态：`npx` 会拉起 node，
//! `claude-code-acp` 会拉起它自己的 bash 工具，`codex-acp` 还会再起 LSP/MCP。
//! 只 kill 直接子进程会把孙进程留成孤儿 —— 它们在后台继续烧 CPU、占端口，
//! 用户只能重启机器。
//!
//! 所以这里做两件事：
//!
//! 1. **spawn 时建独立进程组**：unix 用 `setpgid(0, 0)`（`process_group(0)`），
//!    Windows 用 `CREATE_NEW_PROCESS_GROUP`；
//! 2. **回收时杀整组**：unix `killpg(pgid, SIGKILL)`，Windows `taskkill /T /F`。
//!
//! 全程零 `unsafe`：`process_group` 与 `creation_flags` 都是 std 的安全封装，
//! `killpg` 走 nix 的安全 API。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::error::{AcpError, AcpResult};

/// 一条要执行的命令（程序 + 参数 + 环境变量）。
#[derive(Clone, Debug, Default)]
pub struct LaunchCommand {
    /// 程序名或绝对路径。
    pub program: String,
    /// 参数列表。
    pub args: Vec<String>,
    /// 追加/覆盖的环境变量。
    pub env: BTreeMap<String, String>,
}

impl LaunchCommand {
    /// 构造一条命令。
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            env: BTreeMap::new(),
        }
    }

    /// 用于日志/错误信息的命令行展示（环境变量只列名字，不泄漏值）。
    pub fn display(&self) -> String {
        let mut text = shell_quote(&self.program);
        for arg in &self.args {
            text.push(' ');
            text.push_str(&shell_quote(arg));
        }
        if !self.env.is_empty() {
            let names: Vec<&str> = self.env.keys().map(String::as_str).collect();
            text.push_str(&format!(" (+env: {})", names.join(",")));
        }
        text
    }
}

/// 最小 shell 引号处理：只用于展示，不用于真正执行。
fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "-_./:@+=,".contains(character))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// 一个已启动的 Agent 子进程（独立进程组）。
pub struct AgentProcess {
    child: Child,
    /// 进程组 id（== 子进程 pid，因为 spawn 时它就是组长）。
    group_id: u32,
    /// 是否已经杀过（避免重复 `killpg` 造成 pid 复用误杀）。
    terminated: bool,
}

impl AgentProcess {
    /// 启动子进程，并把它放进独立进程组。
    pub fn spawn(
        command: &LaunchCommand,
        cwd: Option<&Path>,
        extra_env: &BTreeMap<String, String>,
    ) -> AcpResult<Self> {
        if command.program.trim().is_empty() {
            return Err(AcpError::config("Agent 启动命令为空"));
        }

        let mut standard = std::process::Command::new(&command.program);
        standard.args(&command.args);
        if let Some(directory) = cwd {
            standard.current_dir(directory);
        }
        for (key, value) in &command.env {
            standard.env(key, value);
        }
        for (key, value) in extra_env {
            standard.env(key, value);
        }
        standard
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut standard);

        let child = Command::from(standard)
            .spawn()
            .map_err(|error| AcpError::Spawn {
                command: command.display(),
                source: error,
            })?;
        let Some(pid) = child.id() else {
            return Err(AcpError::Spawn {
                command: command.display(),
                source: std::io::Error::other("子进程启动后没有 pid"),
            });
        };

        Ok(Self {
            child,
            group_id: pid,
            terminated: false,
        })
    }

    /// 进程组 id（unix 上等于子进程 pid）。
    pub fn group_id(&self) -> u32 {
        self.group_id
    }

    /// 取出三个标准流（只能取一次）。
    pub fn take_stdio(&mut self) -> AcpResult<(ChildStdout, ChildStdin, ChildStderr)> {
        let stdin = self
            .child
            .stdin
            .take()
            .ok_or_else(|| AcpError::config("Agent 子进程的 stdin 已被取走"))?;
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| AcpError::config("Agent 子进程的 stdout 已被取走"))?;
        let stderr = self
            .child
            .stderr
            .take()
            .ok_or_else(|| AcpError::config("Agent 子进程的 stderr 已被取走"))?;
        Ok((stdout, stdin, stderr))
    }

    /// 是否已退出（不阻塞）。
    pub fn try_wait(&mut self) -> AcpResult<Option<std::process::ExitStatus>> {
        self.child.try_wait().map_err(AcpError::Io)
    }

    /// 杀掉整个进程组。返回是否真的发出了信号（已退出返回 `false`）。
    pub fn terminate_group(&mut self) -> bool {
        if self.terminated {
            return false;
        }
        self.terminated = true;
        let signalled = kill_process_group(self.group_id);
        // 兜底：组杀失败（例如 Windows 上 taskkill 不可用）时至少杀掉直接子进程。
        if !signalled {
            let _ = self.child.start_kill();
        }
        signalled
    }

    /// 等待进程退出（不杀）。
    pub async fn wait(&mut self) -> AcpResult<std::process::ExitStatus> {
        self.child.wait().await.map_err(AcpError::Io)
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        // Drop 里不能 await：用同步的组杀，保证「句柄一没，整组就死」。
        self.terminate_group();
    }
}

/// 给命令加上「独立进程组」属性。
#[cfg(unix)]
fn configure_process_group(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // pgid = 0 表示「以自己为组长新建进程组」。
    command.process_group(0);
}

/// 给命令加上「独立进程组」属性。
#[cfg(windows)]
fn configure_process_group(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    /// `CREATE_NEW_PROCESS_GROUP`。
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
}

/// 其他平台：不做进程组隔离（尽量编译通过）。
#[cfg(not(any(unix, windows)))]
fn configure_process_group(_command: &mut std::process::Command) {}

/// 杀掉一个进程组。返回是否发出了信号。
#[cfg(unix)]
pub fn kill_process_group(group_id: u32) -> bool {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;

    let Ok(raw) = i32::try_from(group_id) else {
        return false;
    };
    match killpg(Pid::from_raw(raw), Signal::SIGKILL) {
        Ok(()) => true,
        // ESRCH：整组已经没了，这是正常情况，不算失败。
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => false,
    }
}

/// 杀掉一个进程组。返回是否发出了信号。
#[cfg(windows)]
pub fn kill_process_group(group_id: u32) -> bool {
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &group_id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(status) if status.success())
}

/// 其他平台：退化成只杀直接子进程。
#[cfg(not(any(unix, windows)))]
pub fn kill_process_group(_group_id: u32) -> bool {
    false
}

/// 把相对路径解析成绝对路径（不要求目标存在）。
pub fn absolute_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}
