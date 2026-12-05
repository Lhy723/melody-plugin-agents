//! 多终端托管（`portable-pty`）。
//!
//! 一个 [`PtyManager`] 持有若干 pane；每个 pane 是一个独立 PTY + 子进程，输出通过
//! `mpsc<Vec<u8>>` 交给 daemon（单块 ≤ [`MAX_OUTPUT_CHUNK`]，与协议层
//! `MAX_TERMINAL_CHUNK` 对齐），进程退出通过单独的退出通道上报一次。
//!
//! 生命周期约定：
//! - [`PtyManager::spawn`] 返回 [`PaneHandle`]，里面已经拿走读端与退出通道；
//! - [`PtyManager::close`] 杀进程并把 pane 从列表里移除，读端会随后收到 `Exit`；
//! - [`PtyManager`] 的 `Drop` 会对所有 pane 逐个 `kill`，不留孤儿进程。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{native_pty_system, Child, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::error::{RuntimeError, RuntimeResult};

/// 单块终端输出的上限，与 `agents_protocol::MAX_TERMINAL_CHUNK` 保持一致。
pub const MAX_OUTPUT_CHUNK: usize = agents_protocol::MAX_TERMINAL_CHUNK;

/// 每次 `read` 的缓冲区大小（远小于单块上限，天然满足分块要求）。
const READ_BUFFER: usize = 16 * 1024;

/// 输出通道容量（块）。慢消费者会反压到读线程，而不是无限吃内存。
const OUTPUT_QUEUE: usize = 256;

/// 新建终端所需参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtySpec {
    /// 工作目录。
    pub cwd: PathBuf,
    /// 启动的程序（通常是 shell 的绝对路径）。
    pub shell: String,
    /// 列数。
    pub cols: u16,
    /// 行数。
    pub rows: u16,
    /// 追加的环境变量（在继承进程环境的基础上覆盖）。
    pub env: Vec<(String, String)>,
}

impl PtySpec {
    /// 以 80×24 的默认尺寸构造。
    pub fn new(cwd: impl Into<PathBuf>, shell: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            shell: shell.into(),
            cols: 80,
            rows: 24,
            env: Vec::new(),
        }
    }

    /// 指定初始尺寸。
    pub fn with_size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }

    /// 追加一个环境变量。
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// 参数自检：shell 非空、尺寸在合理范围、工作目录存在。
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.shell.trim().is_empty() {
            return Err(RuntimeError::pty("shell 不能为空"));
        }
        if self.cols == 0 || self.rows == 0 {
            return Err(RuntimeError::pty(format!(
                "终端尺寸非法：{}×{}（宽高都必须大于 0）",
                self.cols, self.rows
            )));
        }
        if self.cols > 1000 || self.rows > 1000 {
            return Err(RuntimeError::pty(format!(
                "终端尺寸过大：{}×{}（上限 1000×1000）",
                self.cols, self.rows
            )));
        }
        if !self.cwd.is_dir() {
            return Err(RuntimeError::not_a_dir(&self.cwd));
        }
        Ok(())
    }
}

/// 进程退出信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyExit {
    /// 退出码（被信号杀死时平台给出非 0，具体语义由 shell 决定）。
    pub code: u32,
    /// 是否按成功退出。
    pub success: bool,
}

/// 一个 pane 的读端与退出通道。
pub struct PaneReader {
    /// 终端输出块（每块 ≤ [`MAX_OUTPUT_CHUNK`]）。
    pub output: mpsc::Receiver<Vec<u8>>,
    /// 进程退出（只会收到一次）。
    pub exit: mpsc::Receiver<PtyExit>,
}

impl PaneReader {
    /// 读出全部输出直到进程退出（daemon 的测试与诊断用）。
    pub async fn drain(&mut self) -> (Vec<u8>, Option<PtyExit>) {
        let mut collected = Vec::new();
        loop {
            tokio::select! {
                chunk = self.output.recv() => {
                    match chunk {
                        Some(bytes) => collected.extend_from_slice(&bytes),
                        None => break,
                    }
                }
                exit = self.exit.recv() => {
                    return (collected, exit);
                }
            }
        }
        let exit = self.exit.recv().await;
        (collected, exit)
    }
}

/// pane 的共享控制块：manager 与 handle 各持一份 [`Arc`]。
struct PaneShared {
    id: String,
    pid: Option<u32>,
    size: Mutex<(u16, u16)>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    alive: Arc<AtomicBool>,
}

impl PaneShared {
    fn write(&self, bytes: &[u8]) -> RuntimeResult<()> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(RuntimeError::pty(format!("终端 `{}` 已结束", self.id)));
        }
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| RuntimeError::pty("终端写端锁已被污染"))?;
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> RuntimeResult<()> {
        if cols == 0 || rows == 0 {
            return Err(RuntimeError::pty(format!(
                "终端尺寸非法：{cols}×{rows}（宽高都必须大于 0）"
            )));
        }
        let master = self
            .master
            .lock()
            .map_err(|_| RuntimeError::pty("终端主端锁已被污染"))?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| RuntimeError::pty(format!("调整终端尺寸失败：{error}")))?;
        drop(master);
        let mut size = self
            .size
            .lock()
            .map_err(|_| RuntimeError::pty("终端尺寸锁已被污染"))?;
        *size = (cols, rows);
        Ok(())
    }

    fn kill(&self) -> RuntimeResult<()> {
        let mut killer = self
            .killer
            .lock()
            .map_err(|_| RuntimeError::pty("终端进程句柄锁已被污染"))?;
        killer
            .kill()
            .map_err(|error| RuntimeError::pty(format!("结束终端进程失败：{error}")))
    }

    fn info(&self) -> PaneInfo {
        let (cols, rows) = self.size.lock().map(|size| *size).unwrap_or((0, 0));
        PaneInfo {
            pane_id: self.id.clone(),
            pid: self.pid,
            cols,
            rows,
            alive: self.alive.load(Ordering::SeqCst),
        }
    }
}

/// pane 列表项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    /// 局部 pane id（`term-<n>`）。
    pub pane_id: String,
    /// 子进程 pid（平台不支持时为 `None`）。
    pub pid: Option<u32>,
    /// 当前列数。
    pub cols: u16,
    /// 当前行数。
    pub rows: u16,
    /// 子进程是否仍在运行。
    pub alive: bool,
}

/// 一个新建终端句柄。
pub struct PaneHandle {
    /// 局部 pane id（可直接用于协议帧）。
    pub pane_id: String,
    /// 读端与退出通道。
    pub reader: PaneReader,
    shared: Arc<PaneShared>,
}

impl PaneHandle {
    /// 写入用户输入（原样透传，不做行编辑）。
    pub fn write(&self, bytes: &[u8]) -> RuntimeResult<()> {
        self.shared.write(bytes)
    }

    /// 调整终端尺寸（随后由 daemon 转成 `TerminalResize` 帧）。
    pub fn resize(&self, cols: u16, rows: u16) -> RuntimeResult<()> {
        self.shared.resize(cols, rows)
    }

    /// 结束该 pane 的进程（不等待退出）。
    pub fn close(&self) -> RuntimeResult<()> {
        self.shared.kill()
    }

    /// 子进程 pid。
    pub fn pid(&self) -> Option<u32> {
        self.shared.pid
    }

    /// 子进程是否仍在运行。
    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }
}

/// 多终端管理器。
pub struct PtyManager {
    panes: Mutex<BTreeMap<String, Arc<PaneShared>>>,
    next: AtomicU64,
}

impl PtyManager {
    /// 新建空管理器。
    pub fn new() -> Self {
        Self {
            panes: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(0),
        }
    }

    /// 默认 shell：`$SHELL`（Windows 用 `%COMSPEC%`）。
    pub fn default_shell() -> String {
        if cfg!(windows) {
            std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
        } else {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
        }
    }

    /// 启动一个终端。
    pub fn spawn(&self, spec: PtySpec) -> RuntimeResult<PaneHandle> {
        spec.validate()?;
        // 复用协议层的最小局部 id 规则：`term-<n>` 必须能通过 pane 校验，
        // 避免「本地 id 合法、协议帧却被拒」这种漂移。
        let sequence = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let pane_id = format!("term-{sequence}");
        agents_protocol::pane::validate_local_pane_id(&pane_id)?;

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| RuntimeError::pty(format!("创建 PTY 失败：{error}")))?;

        let mut command = CommandBuilder::new(&spec.shell);
        command.cwd(&spec.cwd);
        command.env("TERM", "xterm-256color");
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| RuntimeError::pty(format!("启动 `{}` 失败：{error}", spec.shell)))?;
        // 关掉从端句柄：否则读端永远等不到 EOF。
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| RuntimeError::pty(format!("克隆终端读端失败：{error}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| RuntimeError::pty(format!("获取终端写端失败：{error}")))?;
        let killer = child.clone_killer();
        let pid = child.process_id();

        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_thread = Arc::clone(&alive);
        let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_QUEUE);
        let (exit_tx, exit_rx) = mpsc::channel::<PtyExit>(1);

        let thread_name = format!("pty-{pane_id}");
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || pump_reader(reader, child, output_tx, exit_tx, alive_for_thread))
            .map_err(|error| RuntimeError::pty(format!("启动终端读线程失败：{error}")))?;

        let shared = Arc::new(PaneShared {
            id: pane_id.clone(),
            pid,
            size: Mutex::new((spec.cols, spec.rows)),
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            killer: Mutex::new(killer),
            alive: Arc::clone(&alive),
        });

        let mut panes = self
            .panes
            .lock()
            .map_err(|_| RuntimeError::pty("终端表锁已被污染"))?;
        panes.insert(pane_id.clone(), Arc::clone(&shared));
        drop(panes);

        Ok(PaneHandle {
            pane_id,
            reader: PaneReader {
                output: output_rx,
                exit: exit_rx,
            },
            shared,
        })
    }

    /// 当前 pane 列表（按 pane id 排序）。
    pub fn list(&self) -> RuntimeResult<Vec<PaneInfo>> {
        let panes = self
            .panes
            .lock()
            .map_err(|_| RuntimeError::pty("终端表锁已被污染"))?;
        Ok(panes.values().map(|pane| pane.info()).collect())
    }

    /// 向指定 pane 写入。
    pub fn write(&self, pane_id: &str, bytes: &[u8]) -> RuntimeResult<()> {
        self.get(pane_id)?.write(bytes)
    }

    /// 调整指定 pane 的尺寸。
    pub fn resize(&self, pane_id: &str, cols: u16, rows: u16) -> RuntimeResult<()> {
        self.get(pane_id)?.resize(cols, rows)
    }

    /// 结束并移除指定 pane。
    pub fn close(&self, pane_id: &str) -> RuntimeResult<()> {
        let pane = {
            let mut panes = self
                .panes
                .lock()
                .map_err(|_| RuntimeError::pty("终端表锁已被污染"))?;
            panes.remove(pane_id)
        };
        let Some(pane) = pane else {
            return Err(RuntimeError::pty(format!("终端 `{pane_id}` 不存在")));
        };
        pane.kill()
    }

    /// 结束所有 pane（daemon 停止时调用）。
    pub fn close_all(&self) -> RuntimeResult<()> {
        let panes = {
            let mut guard = self
                .panes
                .lock()
                .map_err(|_| RuntimeError::pty("终端表锁已被污染"))?;
            std::mem::take(&mut *guard)
        };
        let mut first_error = None;
        for pane in panes.values() {
            if let Err(error) = pane.kill() {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn get(&self, pane_id: &str) -> RuntimeResult<Arc<PaneShared>> {
        let panes = self
            .panes
            .lock()
            .map_err(|_| RuntimeError::pty("终端表锁已被污染"))?;
        panes
            .get(pane_id)
            .cloned()
            .ok_or_else(|| RuntimeError::pty(format!("终端 `{pane_id}` 不存在")))
    }
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PtyManager {
    fn drop(&mut self) {
        // Drop 里不能报错：逐个杀，失败的（进程早已退出）直接跳过。
        if let Ok(panes) = self.panes.get_mut() {
            for pane in panes.values() {
                let _ = pane.kill();
            }
            panes.clear();
        }
    }
}

/// 读线程主体：阻塞读 → 分块转发 → 等退出 → 上报一次 `Exit`。
fn pump_reader(
    mut reader: Box<dyn Read + Send>,
    mut child: Box<dyn Child + Send + Sync>,
    output: mpsc::Sender<Vec<u8>>,
    exit: mpsc::Sender<PtyExit>,
    alive: Arc<AtomicBool>,
) {
    let mut buffer = [0u8; READ_BUFFER];
    let mut forwarding = true;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if !forwarding {
                    continue;
                }
                for chunk in buffer[..read].chunks(MAX_OUTPUT_CHUNK) {
                    if output.blocking_send(chunk.to_vec()).is_err() {
                        // 消费端已关闭：继续读但丢弃，避免子进程被满缓冲区卡死。
                        forwarding = false;
                        break;
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let (code, success) = match child.wait() {
        Ok(status) => (status.exit_code(), status.success()),
        Err(_) => (0, false),
    };
    alive.store(false, Ordering::SeqCst);
    let _ = exit.blocking_send(PtyExit { code, success });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 在限定时间内读到包含 `needle` 的输出。
    async fn read_until(
        output: &mut mpsc::Receiver<Vec<u8>>,
        needle: &str,
        timeout: Duration,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("等待 `{needle}` 超时，已收到：{collected}").into());
            }
            match tokio::time::timeout(remaining, output.recv()).await {
                Ok(Some(chunk)) => {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains(needle) {
                        return Ok(collected);
                    }
                }
                Ok(None) => return Err(format!("输出通道提前关闭，已收到：{collected}").into()),
                Err(_) => {
                    return Err(format!("等待 `{needle}` 超时，已收到：{collected}").into());
                }
            }
        }
    }

    fn test_shell() -> &'static str {
        if cfg!(windows) {
            "cmd.exe"
        } else {
            "/bin/sh"
        }
    }

    fn test_dir() -> PathBuf {
        std::env::temp_dir()
    }

    #[tokio::test]
    async fn echo_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), test_shell());
        let mut handle = manager.spawn(spec)?;
        assert_eq!(handle.pane_id, "term-1");
        assert!(handle.is_alive());
        let input = if cfg!(windows) {
            "echo agents-echo\r\n"
        } else {
            "echo agents-echo\n"
        };
        handle.write(input.as_bytes())?;
        let text = read_until(
            &mut handle.reader.output,
            "agents-echo",
            Duration::from_secs(10),
        )
        .await?;
        assert!(text.contains("agents-echo"));
        manager.close_all()?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resize_propagates_to_the_child_tty() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh").with_size(80, 24);
        let mut handle = manager.spawn(spec)?;
        handle.resize(100, 40)?;
        // `stty size` 打印「行 列」，能直接验证内核里的 winsize。
        handle.write(b"stty size\n")?;
        let text = read_until(&mut handle.reader.output, "40 100", Duration::from_secs(10)).await?;
        assert!(text.contains("40 100"), "实际输出：{text}");
        let panes = manager.list()?;
        assert_eq!(panes.len(), 1);
        assert_eq!((panes[0].cols, panes[0].rows), (100, 40));
        manager.close_all()?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_reaps_child_process() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh");
        let handle = manager.spawn(spec)?;
        let pid = handle.pid().ok_or("没有拿到子进程 pid")?;
        manager.close(&handle.pane_id)?;
        assert!(manager.list()?.is_empty(), "close 后列表必须为空");

        // 等读线程 `wait()` 收尸：僵尸进程同样会被 `kill -0` 判为存活。
        let mut alive = true;
        for _ in 0..200 {
            if !process_alive(pid) {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive, "关闭后 pid {pid} 仍然存活（泄漏）");
        let again = manager
            .close(&handle.pane_id)
            .err()
            .ok_or("重复关闭必须报错")?;
        assert!(again.to_string().contains("不存在"), "实际错误：{again}");
        Ok(())
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_chunks_never_exceed_protocol_limit() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh");
        let mut handle = manager.spawn(spec)?;
        handle.write(b"head -c 100000 /dev/zero | tr '\\0' 'x'\n")?;
        let mut total = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("等待大块输出超时".into());
            }
            match tokio::time::timeout(remaining, handle.reader.output.recv()).await {
                Ok(Some(chunk)) => {
                    assert!(
                        chunk.len() <= MAX_OUTPUT_CHUNK,
                        "单块输出 {} 超过上限 {MAX_OUTPUT_CHUNK}",
                        chunk.len()
                    );
                    total += chunk.len();
                    if total >= 100_000 {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => return Err("等待大块输出超时".into()),
            }
        }
        assert!(total >= 100_000, "只收到 {total} 字节");
        manager.close_all()?;
        Ok(())
    }

    #[test]
    fn invalid_specs_are_rejected_with_chinese_messages() -> Result<(), Box<dyn std::error::Error>>
    {
        let spec = PtySpec::new(test_dir(), "").with_size(80, 24);
        let error = spec.validate().err().ok_or("空 shell 必须被拒绝")?;
        assert!(error.to_string().contains("shell 不能为空"));

        let spec = PtySpec::new(test_dir(), test_shell()).with_size(0, 24);
        let error = spec.validate().err().ok_or("0 列必须被拒绝")?;
        assert!(error.to_string().contains("终端尺寸非法"));

        let missing = PtySpec::new(test_dir().join("绝对不存在的目录-xyz"), test_shell());
        let error = missing.validate().err().ok_or("不存在的 cwd 必须被拒绝")?;
        assert!(error.to_string().contains("不是目录"));
        Ok(())
    }
}
