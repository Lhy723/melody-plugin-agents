//! 多终端托管（`portable-pty`）。
//!
//! 一个 [`PtyManager`] 持有若干 pane；每个 pane 是一个独立 PTY + 子进程，输出通过
//! `mpsc<Vec<u8>>` 交给 daemon（单块 ≤ [`MAX_OUTPUT_CHUNK`]，与协议层
//! `MAX_TERMINAL_CHUNK` 对齐），进程退出通过单独的退出通道上报一次。
//!
//! 生命周期约定：
//! - [`PtyManager::spawn`] 返回 [`PaneHandle`]，里面已经拿走读端与退出通道；
//! - [`PtyManager::close`] 只**结束进程并保留回放缓冲**（pane 仍留在表里，
//!   `alive=false`、[`PtyManager::replay`] 仍可取到最后 256 KiB 输出）；
//! - [`PtyManager::remove`] 才把 pane 从表里删掉（缓冲随之释放）；
//! - [`PtyManager`] 的 `Drop` 会对所有 pane 逐个 `kill`，不留孤儿进程。
//!
//! # 回放缓冲
//!
//! 每个 pane 维护一个按字节的环形缓冲（[`REPLAY_LIMIT`] = 256 KiB）：读线程每读到
//! 一块就追加一次、超出上限从头部裁掉，[`PtyManager::replay`] 返回当前窗口的快照。
//! 追加只做一次 `memcpy`（不碰通道、不做 I/O），因此不会额外阻塞读线程；UI 重连或
//! 重新打开终端时先灌一次 `replay` 就能看到历史画面。

use std::collections::{BTreeMap, VecDeque};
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

/// 每个 pane 的回放缓冲上限（字节，按字节而不是按块裁）。
///
/// 256 KiB 大约相当于 80×24 终端 800 多屏的纯文本，足够 UI 重连时还原「刚才发生了什么」，
/// 又不会因为一个 `yes` 把内存吃穿。
pub const REPLAY_LIMIT: usize = 256 * 1024;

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

/// 一个 pane 的运行状态快照（UI 重连时用来判断「还要不要接着收输出」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitStatusInfo {
    /// 子进程是否仍在运行。
    pub running: bool,
    /// 退出码；仍在运行时为 `None`。
    pub code: Option<i32>,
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

/// pane 的动态状态：回放缓冲 + 运行标记。
///
/// 放在同一把锁里，保证「最后一块输出」与「退出码」不会出现逻辑上错位的中间态。
#[derive(Debug)]
struct PaneState {
    /// 最近 [`REPLAY_LIMIT`] 字节的输出。
    replay: VecDeque<u8>,
    /// 子进程是否仍在运行。
    running: bool,
    /// 退出码（进程结束前为 `None`）。
    exit_code: Option<i32>,
}

impl PaneState {
    fn new() -> Self {
        Self {
            replay: VecDeque::new(),
            running: true,
            exit_code: None,
        }
    }
}

/// pane 的共享控制块：manager 与 handle 各持一份 [`Arc`]。
///
/// 三个系统句柄都是 `Option`：`close` 只结束进程并把句柄丢掉（释放 fd），
/// 但保留 [`PaneState`] 里的回放缓冲，直到 `remove` 把整个 pane 从表里删除。
struct PaneShared {
    id: String,
    pid: Option<u32>,
    size: Mutex<(u16, u16)>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    alive: Arc<AtomicBool>,
    state: Mutex<PaneState>,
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
        let Some(writer) = writer.as_mut() else {
            return Err(RuntimeError::pty(format!("终端 `{}` 已结束", self.id)));
        };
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
        let Some(handle) = master.as_ref() else {
            return Err(RuntimeError::pty(format!("终端 `{}` 已结束", self.id)));
        };
        handle
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| RuntimeError::pty(format!("调整终端尺寸失败：{error}")))?;
        // 先放锁再改记录尺寸，避免两把锁嵌套。
        drop(master);
        let mut size = self
            .size
            .lock()
            .map_err(|_| RuntimeError::pty("终端尺寸锁已被污染"))?;
        *size = (cols, rows);
        Ok(())
    }

    /// 进程是否仍在运行（读共享状态，不加别的锁）。
    fn is_running(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.running)
            .unwrap_or(false)
    }

    fn kill(&self) -> RuntimeResult<()> {
        // 进程已经退出（用户 `exit` 或自己崩了）时不再发信号：否则会拿到
        // ESRCH（No such process），把「关一个已经结束的终端」变成报错。
        if !self.is_running() {
            return Ok(());
        }
        let mut killer = self
            .killer
            .lock()
            .map_err(|_| RuntimeError::pty("终端进程句柄锁已被污染"))?;
        let Some(killer) = killer.as_mut() else {
            // 已经关过：句柄都释放了，重复关闭不算错误。
            return Ok(());
        };
        match killer.kill() {
            Ok(()) => Ok(()),
            // 发信号与进程退出之间的竞态：再确认一次状态，已经结束就不算失败。
            Err(_) if !self.is_running() => Ok(()),
            Err(error) => Err(RuntimeError::pty(format!("结束终端进程失败：{error}"))),
        }
    }

    /// 结束进程并释放系统句柄，但保留回放缓冲与退出状态。
    fn close_and_retain(&self) -> RuntimeResult<()> {
        let outcome = self.kill();
        // 句柄一律丢掉：关闭后的 pane 不该继续占着 pty fd。读端是独立的 dup，
        // 仍然能把子进程退出前的最后一块输出交给读线程。
        if let Ok(mut master) = self.master.lock() {
            master.take();
        }
        if let Ok(mut writer) = self.writer.lock() {
            writer.take();
        }
        if let Ok(mut killer) = self.killer.lock() {
            killer.take();
        }
        outcome
    }

    /// 追加一块输出到回放缓冲（只做一次 `memcpy` + 裁剪，不等待任何 I/O）。
    ///
    /// 读线程唯一的等待点是输出通道（有界，慢消费者反压）；这里不碰通道，
    /// 锁持有时间与块大小同阶（≤ [`MAX_OUTPUT_CHUNK`]），不会让读线程停下来等 UI。
    fn append_replay(&self, bytes: &[u8]) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.replay.extend(bytes.iter().copied());
        let overflow = state.replay.len().saturating_sub(REPLAY_LIMIT);
        if overflow > 0 {
            state.replay.drain(..overflow);
        }
    }

    /// 标记进程已退出，并记下退出码。
    fn mark_exited(&self, code: i32) {
        if let Ok(mut state) = self.state.lock() {
            state.running = false;
            state.exit_code = Some(code);
        }
    }

    /// 当前回放窗口的快照。
    fn replay_snapshot(&self) -> Vec<u8> {
        match self.state.lock() {
            Ok(state) => state.replay.iter().copied().collect(),
            // 锁被污染时返回空窗口，而不是 panic 拖垮整个运行时。
            Err(_) => Vec::new(),
        }
    }

    /// 运行状态快照。
    fn exit_status(&self) -> ExitStatusInfo {
        match self.state.lock() {
            Ok(state) => ExitStatusInfo {
                running: state.running,
                code: state.exit_code,
            },
            Err(_) => ExitStatusInfo {
                running: false,
                code: None,
            },
        }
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

    /// 结束该 pane 的进程（不等待退出；回放缓冲仍保留在管理器里）。
    pub fn close(&self) -> RuntimeResult<()> {
        self.shared.close_and_retain()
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
        let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_QUEUE);
        let (exit_tx, exit_rx) = mpsc::channel::<PtyExit>(1);

        // 先建共享块，再起读线程：读线程要往回放缓冲里写、要记退出码，都走这一份。
        let shared = Arc::new(PaneShared {
            id: pane_id.clone(),
            pid,
            size: Mutex::new((spec.cols, spec.rows)),
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            killer: Mutex::new(Some(killer)),
            alive: Arc::clone(&alive),
            state: Mutex::new(PaneState::new()),
        });

        let thread_name = format!("pty-{pane_id}");
        let shared_for_thread = Arc::clone(&shared);
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                pump_reader(reader, child, output_tx, exit_tx, shared_for_thread);
            })
            .map_err(|error| RuntimeError::pty(format!("启动终端读线程失败：{error}")))?;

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
    ///
    /// 已经 `close` 但还没 `remove` 的 pane 也会出现在列表里（`alive=false`），
    /// 这样 UI 重连后仍能按 pane id 取回最后的画面。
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

    /// 清屏：向运行中的 pane 写入 `0x0C`（Ctrl+L / form feed）。
    ///
    /// 返回是否真的写进去了：pane 不存在、进程已退出、写端已关闭都返回
    /// `false`（终端自己会忽略 Ctrl+L 还是重绘，这里只保证字节送达 pty）。
    pub fn clear(&self, pane_id: &str) -> bool {
        let Ok(panes) = self.panes.lock() else {
            return false;
        };
        let Some(pane) = panes.get(pane_id) else {
            return false;
        };
        // `write` 内部还会再查一次 alive/writer；这里先挡掉明显已退出的 pane，
        // 避免把「进程退出后的 EPIPE」当成写入成功。
        pane.is_running() && pane.write(&[0x0C]).is_ok()
    }

    /// 结束指定 pane 的进程，但**保留回放缓冲**（pane 仍在表里，`alive=false`）。
    ///
    /// 用户关掉终端后 UI 往往还要展示最后一屏；缓冲一直留到 [`Self::remove`]。
    /// 重复调用是幂等的（进程早就回收时直接返回成功）。
    pub fn close(&self, pane_id: &str) -> RuntimeResult<()> {
        self.get(pane_id)?.close_and_retain()
    }

    /// 彻底移除指定 pane（连同回放缓冲与退出状态）。
    pub fn remove(&self, pane_id: &str) -> RuntimeResult<()> {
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
        pane.close_and_retain()
    }

    /// 取一个 pane 的回放缓冲（最近 [`REPLAY_LIMIT`] 字节）；pane 不存在时返回 `None`。
    ///
    /// 进程结束后仍可读，直到 [`Self::remove`] 把它从表里删掉。
    pub fn replay(&self, pane_id: &str) -> Option<Vec<u8>> {
        self.panes
            .lock()
            .ok()
            .and_then(|panes| panes.get(pane_id).map(|pane| pane.replay_snapshot()))
    }

    /// 取一个 pane 的运行状态；pane 不存在时返回 `None`。
    pub fn exit_status(&self, pane_id: &str) -> Option<ExitStatusInfo> {
        self.panes
            .lock()
            .ok()
            .and_then(|panes| panes.get(pane_id).map(|pane| pane.exit_status()))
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

/// 读线程主体：阻塞读 → 进回放缓冲 + 分块转发 → 等退出 → 标记状态并上报一次 `Exit`。
fn pump_reader(
    mut reader: Box<dyn Read + Send>,
    mut child: Box<dyn Child + Send + Sync>,
    output: mpsc::Sender<Vec<u8>>,
    exit: mpsc::Sender<PtyExit>,
    shared: Arc<PaneShared>,
) {
    let mut buffer = [0u8; READ_BUFFER];
    let mut forwarding = true;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                // 先写回放缓冲：即使 UI 不在（通道已关），缓冲也是完整的。
                shared.append_replay(&buffer[..read]);
                if !forwarding {
                    continue;
                }
                for chunk in buffer[..read].chunks(MAX_OUTPUT_CHUNK) {
                    if output.blocking_send(chunk.to_vec()).is_err() {
                        // 消费端已关闭：继续读但不再转发，避免子进程被满缓冲区卡死。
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
    shared.mark_exited(i32::try_from(code).unwrap_or(-1));
    shared.alive.store(false, Ordering::SeqCst);
    let _ = exit.blocking_send(PtyExit { code, success });
}

#[cfg(test)]
mod tests {
    use super::*;
    // 只有靠 shell 回显的用例要设超时，它们都是 Unix 的。
    #[cfg(unix)]
    use std::time::Duration;

    /// 在限定时间内读到包含 `needle` 的输出。只有靠 shell 回显的用例才用得上，
    /// Windows 上那些用例都被 cfg 掉了，这里跟着收窄，否则 `-D dead-code` 会报错。
    #[cfg(unix)]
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

    fn test_shell() -> String {
        if cfg!(windows) {
            // 只给 `cmd.exe` 这个名字时 ConPTY 里的 CreateProcess 有时解析不到，
            // 拿 `COMSPEC` 的绝对路径最稳。
            std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
        } else {
            "/bin/sh".to_string()
        }
    }

    fn test_dir() -> PathBuf {
        std::env::temp_dir()
    }

    /// 交互回显（写进 PTY → shell 执行 → 读回输出）在 Windows 的 ConPTY 上还没打通：
    /// 起进程后只能拿到 `ESC[6n` 握手帧，写进去的命令不会被 `cmd.exe` 执行。这是既有
    /// 平台缺口，不是本轮功能的一部分，所以回显用例只在 Unix 跑；Windows 另有用例覆盖
    /// 创建 / 关闭生命周期。
    #[cfg(unix)]
    #[tokio::test]
    async fn echo_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), test_shell());
        let mut handle = manager.spawn(spec)?;
        assert_eq!(handle.pane_id, "term-1");
        assert!(handle.is_alive());
        let input = "echo agents-echo\n";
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

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_and_close_keeps_the_pane_until_remove() -> Result<(), Box<dyn std::error::Error>>
    {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), test_shell()).with_size(120, 30);
        let handle = manager.spawn(spec)?;
        assert_eq!(handle.pane_id, "term-1");
        assert!(handle.is_alive());

        manager.close(&handle.pane_id)?;
        assert_eq!(
            manager.list()?.len(),
            1,
            "close 只结束进程，pane 仍在表里等到 remove"
        );
        assert!(!manager.clear(&handle.pane_id), "已退出的 pane 不能再写入");
        manager.remove(&handle.pane_id)?;
        assert!(manager.list()?.is_empty());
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
    async fn close_reaps_child_process_and_keeps_it_until_remove(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh");
        let mut handle = manager.spawn(spec)?;
        handle.write(b"echo AGENTS-CLOSE\n")?;
        read_until(
            &mut handle.reader.output,
            "AGENTS-CLOSE",
            Duration::from_secs(10),
        )
        .await?;
        let pid = handle.pid().ok_or("没有拿到子进程 pid")?;
        manager.close(&handle.pane_id)?;
        // close 只结束进程：pane 与回放缓冲都还在，UI 还能显示最后一屏。
        assert_eq!(manager.list()?.len(), 1, "close 后 pane 仍应保留到 remove");
        // 重复关闭幂等（进程早已回收）。
        manager.close(&handle.pane_id)?;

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
        // `kill -0` 失败说明进程已被回收，但读线程把 alive 置 false 是紧随其后的
        // 一次写入（同一线程里），这里再等一小会儿，避免踩在这条缝上。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let panes = manager.list()?;
            assert_eq!(panes.len(), 1, "close 后 pane 仍应保留到 remove");
            if !panes[0].alive {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("close 后 alive 一直为 true".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let replay = manager
            .replay(&handle.pane_id)
            .ok_or("关闭后回放必须还在")?;
        assert!(
            String::from_utf8_lossy(&replay).contains("AGENTS-CLOSE"),
            "关闭后回放内容不对：{:?}",
            String::from_utf8_lossy(&replay)
        );

        manager.remove(&handle.pane_id)?;
        assert!(manager.list()?.is_empty(), "remove 后列表必须为空");
        assert!(manager.replay(&handle.pane_id).is_none());
        assert!(manager.exit_status(&handle.pane_id).is_none());
        let again = manager
            .remove(&handle.pane_id)
            .err()
            .ok_or("重复移除必须报错")?;
        assert!(again.to_string().contains("不存在"), "实际错误：{again}");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replay_keeps_only_the_last_256_kib() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh");
        let handle = manager.spawn(spec)?;
        let pane_id = handle.pane_id.clone();

        // 400 000 字节（≈390 KiB）远超 256 KiB 窗口，末尾再打一个哨兵。
        // 哨兵在命令行里写成 `AGENTS-REP""LAY-END`：tty 回显的输入行因此不含完整
        // 哨兵，只有 `echo` 真正打印出来的那一行才有，避免「命令回显」被误判成输出。
        // 结尾的 `exit` 让 shell 自己退出：既关掉输出通道，也免得提示符混进窗口尾巴。
        handle.write(
            b"head -c 400000 /dev/zero | tr '\\0' 'y'; echo AGENTS-REP\"\"LAY-END; exit\n",
        )?;

        // 另起一个消费者抽干输出通道（daemon 的常态）：有界通道满了两边都会停，
        // 这条用例要验证的是「回放窗口」，不是反压。
        let mut output = handle.reader.output;
        let drain = tokio::spawn(async move {
            let mut total = 0usize;
            while let Some(chunk) = output.recv().await {
                total += chunk.len();
            }
            total
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut replay: Vec<u8> = Vec::new();
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("等待回放缓冲超时（当前 {} 字节）", replay.len()).into());
            }
            replay = manager.replay(&pane_id).unwrap_or_default();
            let needle = b"AGENTS-REPLAY-END";
            if replay.windows(needle.len()).any(|window| window == needle) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // 关掉 shell：读线程退出、输出通道关闭，消费者才能收尾。
        manager.close_all()?;
        let forwarded = tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .map_err(|_| "等待输出通道关闭超时")??;
        assert!(
            forwarded >= 400_000,
            "转发出去的字节少于命令输出：{forwarded}"
        );

        assert_eq!(
            replay.len(),
            REPLAY_LIMIT,
            "回放窗口必须正好裁到 {REPLAY_LIMIT} 字节"
        );
        assert!(replay.len() <= REPLAY_LIMIT);
        let text = String::from_utf8_lossy(&replay);
        // 尾巴上除了命令自己打印的哨兵，只剩 tty 对 `exit` 那一行的回显。
        let tail = &text[text.len().saturating_sub(80)..];
        assert!(
            tail.contains("AGENTS-REPLAY-END"),
            "窗口末尾必须是最后写出的内容：{tail:?}"
        );
        // 头部应当是仍留在窗口里的 'y'（最早的那部分已被裁掉）。
        assert_eq!(replay[0], b'y', "窗口头部应是中段的输出");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_status_reports_running_then_code() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/sh");
        let mut handle = manager.spawn(spec)?;

        let status = manager
            .exit_status(&handle.pane_id)
            .ok_or("运行中的 pane 必须有状态")?;
        assert!(status.running);
        assert_eq!(status.code, None);

        handle.write(b"echo AGENTS-EXIT; exit 7\n")?;
        let exit = tokio::time::timeout(Duration::from_secs(10), handle.reader.exit.recv())
            .await
            .map_err(|_| "等待退出超时")?
            .ok_or("退出通道提前关闭")?;
        assert_eq!(exit.code, 7);
        assert!(!exit.success);

        // 等读线程把状态写进共享块（退出通道与状态更新之间有一瞬）。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = manager
                .exit_status(&handle.pane_id)
                .ok_or("pane 不应被自动移除")?;
            if !status.running {
                assert_eq!(status.code, Some(7), "退出码必须是 7");
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("进程退出后 running 仍为 true".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let replay = manager.replay(&handle.pane_id).ok_or("回放应保留")?;
        assert!(String::from_utf8_lossy(&replay).contains("AGENTS-EXIT"));
        manager.close_all()?;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_writes_ctrl_l_only_to_running_panes() -> Result<(), Box<dyn std::error::Error>> {
        let manager = PtyManager::new();
        let spec = PtySpec::new(test_dir(), "/bin/cat");
        let handle = manager.spawn(spec)?;

        // cat 不一定会响应 Ctrl+L，但写入 pty 本身必须成功。
        assert!(
            manager.clear(&handle.pane_id),
            "运行中的 pane 必须能写入清屏字节"
        );
        assert!(!manager.clear("term-999"), "未知 pane 必须返回 false");

        manager.close(&handle.pane_id)?;
        // 已关闭的 pane 写端已被释放，清屏必须是 false。
        assert!(!manager.clear(&handle.pane_id), "已退出的 pane 不能再清屏");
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
