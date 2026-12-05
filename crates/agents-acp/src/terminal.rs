//! `terminal/*` 反向请求的最小可用实现。
//!
//! ACP 允许 Agent 请求客户端代跑命令（`terminal/create` → `terminalId` →
//! `terminal/output` / `wait_for_exit` / `kill` / `release`）。宿主已经有原生
//! 终端槽（`alacritty_terminal`），但那是**用户可见的 pane**；Agent 需要的是
//! 一个后台、可轮询、可等待退出的进程。这里就用 `tokio::process` 直接实现。
//!
//! 与 PTY 的差别（明确声明，不假装）：
//! - 没有 TTY：`isatty` 为 false，需要交互的程序（`vim`、`top`）不适用；
//! - stdout 与 stderr 合并成一路输出（`output` 字段只有一个）；
//! - 不支持 stdin 写入（ACP 的 terminal 协议本身就没有 input 方法）。
//!
//! 每个终端进程都进独立进程组，`kill` / `release` / 句柄回收都杀整组，
//! 避免 `bash -c "sleep 999"` 这类命令留下孙进程。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, Notify};

use crate::error::{AcpError, AcpResult};
use crate::paths::AuthorizedDirs;
use crate::process::{kill_process_group, AgentProcess, LaunchCommand};

/// 单个终端的默认输出上限（超出后丢最早字节并置 `truncated`）。
pub const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;

/// `terminal/wait_for_exit` 的默认上限（防止 Agent 永久挂住一个反向请求）。
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// 退出信息。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExitInfo {
    /// 退出码（正常退出）。
    pub exit_code: Option<i32>,
    /// 终止信号（unix）。
    pub signal: Option<i32>,
}

impl ExitInfo {
    /// 转成 ACP 的 `exitStatus` 对象。
    pub fn to_value(self) -> Value {
        let mut object = Map::new();
        if let Some(code) = self.exit_code {
            object.insert("exitCode".to_string(), json!(code));
        }
        if let Some(signal) = self.signal {
            object.insert("signal".to_string(), json!(signal));
        }
        Value::Object(object)
    }
}

/// `terminal/output` 的结果。
#[derive(Clone, Debug)]
pub struct TerminalOutput {
    /// 累积输出（UTF-8 有损解码）。
    pub output: String,
    /// 是否因为超过上限被截断。
    pub truncated: bool,
    /// 若已退出，附上退出信息。
    pub exit_status: Option<ExitInfo>,
}

/// `terminal/create` 的参数（从 JSON 解析）。
#[derive(Clone, Debug, Default)]
pub struct TerminalCreateRequest {
    /// 命令。
    pub command: String,
    /// 参数。
    pub args: Vec<String>,
    /// 环境变量。
    pub env: Vec<(String, String)>,
    /// 工作目录（默认会话 cwd）。
    pub cwd: Option<PathBuf>,
    /// 输出上限。
    pub output_byte_limit: Option<usize>,
}

impl TerminalCreateRequest {
    /// 从 `terminal/create` 的 params 解析。
    pub fn from_params(params: &Value) -> AcpResult<Self> {
        let object = params
            .as_object()
            .ok_or_else(|| AcpError::protocol("`terminal/create` 的 params 必须是对象"))?;
        let command = object
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| AcpError::protocol("`terminal/create` 缺少 `command`"))?
            .to_string();
        let args = object
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let env = parse_env(object.get("env"));
        let cwd = object.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        let output_byte_limit = object
            .get("outputByteLimit")
            .or_else(|| object.get("output_byte_limit"))
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .filter(|value| *value > 0);
        Ok(Self {
            command,
            args,
            env,
            cwd,
            output_byte_limit,
        })
    }
}

/// `env` 既可能是对象，也可能是 `[{name, value}]`。
fn parse_env(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(object)) => object
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_string())))
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_object())
            .filter_map(|item| {
                let name = item.get("name").and_then(Value::as_str)?;
                let value = item.get("value").and_then(Value::as_str)?;
                Some((name.to_string(), value.to_string()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 一个后台终端。
struct TerminalEntry {
    pid: u32,
    output: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<AtomicBool>,
    exit: Arc<Mutex<Option<ExitInfo>>>,
    notify: Arc<Notify>,
    /// 保持 stdin 打开：很多程序读到 EOF 就退出（`cat`、`read`）。
    _stdin: Option<tokio::process::ChildStdin>,
}

/// 终端管理器（挂在会话上）。
pub struct TerminalManager {
    entries: StdMutex<HashMap<String, TerminalEntry>>,
    next_id: AtomicU64,
    wait_timeout: Duration,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new(DEFAULT_WAIT_TIMEOUT)
    }
}

impl TerminalManager {
    /// 构造，指定 `wait_for_exit` 的上限。
    pub fn new(wait_timeout: Duration) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            wait_timeout,
        }
    }

    /// `terminal/create`：启动一个后台进程，返回终端 id。
    pub async fn create(
        &self,
        request: TerminalCreateRequest,
        default_cwd: &Path,
        authorized: &AuthorizedDirs,
    ) -> AcpResult<String> {
        // 工作目录也必须过白名单：Agent 不能借终端把 cwd 挪到授权目录之外。
        let cwd = match request.cwd {
            Some(cwd) => authorized.resolve_for_read(&cwd)?,
            None => default_cwd.to_path_buf(),
        };
        if !cwd.is_dir() {
            return Err(AcpError::Terminal {
                terminal_id: String::new(),
                detail: format!("工作目录不存在：{}", cwd.display()),
            });
        }

        let mut command = LaunchCommand::new(request.command.clone(), request.args.clone());
        for (key, value) in &request.env {
            command.env.insert(key.clone(), value.clone());
        }
        let mut process = AgentProcess::spawn(&command, Some(&cwd), &Default::default())?;
        let pid = process.group_id();
        let (stdout, stdin, stderr) = process.take_stdio()?;

        let limit = request.output_byte_limit.unwrap_or(DEFAULT_OUTPUT_LIMIT);
        let output = Arc::new(Mutex::new(Vec::<u8>::new()));
        let truncated = Arc::new(AtomicBool::new(false));
        let exit = Arc::new(Mutex::new(None::<ExitInfo>));
        let notify = Arc::new(Notify::new());

        // stdout / stderr 各一个读任务，写进同一个缓冲。
        spawn_reader(stdout, Arc::clone(&output), Arc::clone(&truncated), limit);
        spawn_reader(stderr, Arc::clone(&output), Arc::clone(&truncated), limit);

        // 等待任务：进程退出后记录退出信息并唤醒所有 wait_for_exit。
        let exit_slot = Arc::clone(&exit);
        let notify_slot = Arc::clone(&notify);
        tokio::spawn(async move {
            let status = process.wait().await;
            let info = match status {
                Ok(status) => exit_info_of(status),
                Err(_) => ExitInfo::default(),
            };
            *exit_slot.lock().await = Some(info);
            notify_slot.notify_waiters();
        });

        let id = format!("term-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let entry = TerminalEntry {
            pid,
            output,
            truncated,
            exit,
            notify,
            _stdin: Some(stdin),
        };
        self.lock_entries().insert(id.clone(), entry);
        Ok(id)
    }

    /// `terminal/output`。
    pub async fn output(&self, terminal_id: &str) -> AcpResult<TerminalOutput> {
        // 只在取句柄时持锁，读缓冲是 async 锁 —— 不把 std 锁跨 await 持有。
        let (output, exit, truncated) = {
            let entries = self.lock_entries();
            let entry = entries.get(terminal_id).ok_or_else(|| AcpError::Terminal {
                terminal_id: terminal_id.to_string(),
                detail: "终端不存在（可能已被 release）".to_string(),
            })?;
            (
                Arc::clone(&entry.output),
                Arc::clone(&entry.exit),
                entry.truncated.load(Ordering::SeqCst),
            )
        };
        let bytes = output.lock().await.clone();
        let exit_status = *exit.lock().await;
        Ok(TerminalOutput {
            output: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
            exit_status,
        })
    }

    /// `terminal/wait_for_exit`。
    pub async fn wait_for_exit(&self, terminal_id: &str) -> AcpResult<ExitInfo> {
        let (notify, exit) = {
            let entries = self.lock_entries();
            let entry = entries.get(terminal_id).ok_or_else(|| AcpError::Terminal {
                terminal_id: terminal_id.to_string(),
                detail: "终端不存在（可能已被 release）".to_string(),
            })?;
            (Arc::clone(&entry.notify), Arc::clone(&entry.exit))
        };
        let deadline = tokio::time::Instant::now() + self.wait_timeout;
        loop {
            // 先注册 waker 再检查状态：否则「检查完 → 进程退出 → notify_waiters」
            // 这段窗口里的通知会丢，wait_for_exit 只能等到超时。
            let notified = notify.notified();
            if let Some(info) = *exit.lock().await {
                return Ok(info);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(AcpError::Terminal {
                    terminal_id: terminal_id.to_string(),
                    detail: format!("等待退出超时（{} 秒）", self.wait_timeout.as_secs()),
                });
            }
        }
    }

    /// `terminal/kill`：杀进程组，但保留 output 可读。
    pub async fn kill(&self, terminal_id: &str) -> AcpResult<()> {
        let pid = {
            let entries = self.lock_entries();
            let entry = entries.get(terminal_id).ok_or_else(|| AcpError::Terminal {
                terminal_id: terminal_id.to_string(),
                detail: "终端不存在（可能已被 release）".to_string(),
            })?;
            entry.pid
        };
        kill_process_group(pid);
        Ok(())
    }

    /// `terminal/release`：杀进程组并移除条目。
    pub async fn release(&self, terminal_id: &str) -> AcpResult<()> {
        let removed = self.lock_entries().remove(terminal_id);
        let Some(entry) = removed else {
            // 已经释放过不算错误：Agent 可能会重试。
            return Ok(());
        };
        kill_process_group(entry.pid);
        Ok(())
    }

    /// 会话结束：杀掉全部终端。
    pub async fn shutdown(&self) {
        self.terminate_all_now();
    }

    /// 同步杀全部终端（`Drop` 路径用）。
    pub fn terminate_all_now(&self) {
        // 先把表清空再逐个杀：即使某个 killpg 阻塞（极少见），表也不会被挂住。
        let entries: Vec<TerminalEntry> = self
            .lock_entries()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            kill_process_group(entry.pid);
        }
    }

    /// 当前终端数量（测试/诊断用）。
    pub async fn len(&self) -> usize {
        self.lock_entries().len()
    }

    /// 是否没有任何终端。
    pub async fn is_empty(&self) -> bool {
        self.lock_entries().is_empty()
    }

    fn lock_entries(&self) -> MutexGuard<'_, HashMap<String, TerminalEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn spawn_reader(
    mut reader: impl AsyncRead + Unpin + Send + 'static,
    output: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<AtomicBool>,
    limit: usize,
) {
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    let mut target = output.lock().await;
                    target.extend_from_slice(&buffer[..read]);
                    if target.len() > limit {
                        let overflow = target.len() - limit;
                        target.drain(..overflow);
                        truncated.store(true, Ordering::SeqCst);
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn exit_info_of(status: std::process::ExitStatus) -> ExitInfo {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitInfo {
            exit_code: status.code(),
            signal: status.signal(),
        }
    }
    #[cfg(not(unix))]
    {
        ExitInfo {
            exit_code: status.code(),
            signal: None,
        }
    }
}
