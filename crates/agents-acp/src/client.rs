//! ACP 客户端运行时。
//!
//! 一个 [`AcpClient`] 对应**一个 Agent 子进程 + 一个会话**。它做四件事：
//!
//! 1. **握手**：`initialize`（声明 `fs/*` 与 `terminal/*` 能力）→ `session/new`
//!    或 `session/load` → 可选的 `session/set_model` / `session/set_mode`；
//! 2. **发回合**：`session/prompt` 等响应，`session/cancel` 取消，`steer` 在
//!    回合运行中插话；
//! 3. **收流**：把 `session/update` 通知翻译成 [`SessionEvent`]，把
//!    `session/request_permission` 翻译成需要用户裁决的事件；
//! 4. **答反向请求**：`fs/read_text_file`、`fs/write_text_file`、`terminal/*`
//!    全部经 `MELODY_AUTHORIZED_DIRS` 白名单校验。
//!
//! # 并发模型
//!
//! - 一个读任务（独占 stdout）+ 一个写互斥量（共享 stdin）：不搞双缓冲，
//!   也不允许两个任务同时写半行；
//! - 请求/响应用 `id → oneshot` 表配对；Agent 崩溃时把所有等待者一起拒绝，
//!   不会有「prompt 永远挂着」；
//! - 反向请求在**派生任务**里处理：`terminal/wait_for_exit` 可能挂几分钟，
//!   不能把读循环卡住，否则 `session/cancel` 的响应也读不到；
//! - 客户端句柄计数：所有后台任务只持有 `Weak` 或显式 `AcpClient` 句柄，
//!   最后一个句柄 Drop 时立刻杀进程组 —— 零孤儿。
//!
//! # 取消的强杀
//!
//! `cancel()` 发 `session/cancel` 后启动一个宽限任务：`cancel_grace`（默认 5s）
//! 内回合没结束，就 `killpg` 整组并补一个 `TurnFinished(cancelled)`。这样既给
//! Agent 机会优雅收尾，也不会出现「点了停止但 Agent 继续烧 token」。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::error::{AcpError, AcpResult};
use crate::paths::AuthorizedDirs;
use crate::process::AgentProcess;
use crate::protocol::{
    AgentCapabilities, AvailableCommand, ContentBlock, InitializeParams, InitializeResult,
    LoadSessionParams, McpServerConfig, NewSessionParams, PermissionOutcome, PermissionRequest,
    PlanEntry, PromptPart, PromptResponse, SessionInfo, StopReason, ToolCall, ToolCallUpdate,
    Usage, ACP_PROTOCOL_VERSION,
};
use crate::registry::AgentPreset;
use crate::rpc::{RpcErrorObject, RpcId, RpcMessage, INTERNAL_ERROR, METHOD_NOT_FOUND};
use crate::terminal::{ExitInfo, TerminalCreateRequest, TerminalManager, DEFAULT_WAIT_TIMEOUT};
use crate::transport::{FrameLine, LineReader, LineWriter};

/// 默认取消宽限期（docs/05：5 秒内没收到 `stopReason=cancelled` 就强杀）。
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);
/// 默认握手超时。
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// 默认事件通道容量。
pub const DEFAULT_EVENT_BUFFER: usize = 1024;
/// 默认 stderr 尾巴行数。
pub const DEFAULT_STDERR_TAIL: usize = 200;

// ── 配置 ───────────────────────────────────────────────────────────────────

/// 审批策略。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PermissionPolicy {
    /// 交给用户裁决（默认）：发 [`SessionEvent::PermissionRequest`]，等
    /// `respond_permission`。
    #[default]
    Ask,
    /// 自动选中指定选项 id（常用于「总是允许」的无人值守任务）。
    AutoSelect(String),
    /// 自动拒绝（无人值守但保守）。
    AutoDeny,
}

/// 会话配置。
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// 要启动的 Agent 预设。
    pub preset: AgentPreset,
    /// 会话工作目录（会作为 `session/new` 的 `cwd`）。
    pub cwd: PathBuf,
    /// 追加/覆盖的子进程环境变量。
    pub env: BTreeMap<String, String>,
    /// 反向请求的路径白名单。
    pub authorized_dirs: AuthorizedDirs,
    /// 本插件的配置目录（会话目录建在 `<config_dir>/sessions/` 下）。
    pub config_dir: PathBuf,
    /// 传给 Agent 的 MCP server。
    pub mcp_servers: Vec<McpServerConfig>,
    /// 会话级模型（`session/set_model`）。
    pub model: Option<String>,
    /// 会话级模式（`session/set_mode`）。
    pub mode: Option<String>,
    /// 是否把 cwd 覆盖成 `config_dir/sessions/<id>/`（临时目录隔离）。
    pub isolate_session_dir: bool,
    /// 审批策略。
    pub permission_policy: PermissionPolicy,
    /// 取消宽限期。
    pub cancel_grace: Duration,
    /// 握手超时。
    pub handshake_timeout: Duration,
    /// 单回合超时（`None` = 不超时，靠 cancel 控制）。
    pub turn_timeout: Option<Duration>,
    /// 是否允许并发 prompt（覆盖 Agent 能力声明；`None` = 按声明）。
    pub concurrent_prompt: Option<bool>,
    /// 复用已有会话 id（走 `session/load` 而不是 `session/new`）。
    pub load_session_id: Option<String>,
    /// 事件通道容量。
    pub event_buffer: usize,
    /// stderr 保留行数。
    pub stderr_tail: usize,
    /// `terminal/wait_for_exit` 上限。
    pub terminal_wait_timeout: Duration,
}

impl SessionConfig {
    /// 用预设与工作目录构造。
    ///
    /// 默认白名单的优先级：
    /// 1. `MELODY_AUTHORIZED_DIRS`（宿主 `start` 帧下发的授权目录，serde 之外
    ///    唯一的安全边界真源）；
    /// 2. 没有该变量时退化成 `[cwd]` —— 用户打开的工作区就是他**已经授权**的
    ///    范围，比「默认放行 home」安全，也比「默认拒绝一切」可用。
    pub fn new(preset: AgentPreset, cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let config_dir = default_config_dir();
        let from_env = AuthorizedDirs::from_env();
        let authorized_dirs = if from_env.is_empty() {
            AuthorizedDirs::new([cwd.clone()])
        } else {
            from_env
        };
        Self {
            preset,
            authorized_dirs,
            cwd,
            env: BTreeMap::new(),
            config_dir,
            mcp_servers: Vec::new(),
            model: None,
            mode: None,
            isolate_session_dir: false,
            permission_policy: PermissionPolicy::Ask,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            turn_timeout: None,
            concurrent_prompt: None,
            load_session_id: None,
            event_buffer: DEFAULT_EVENT_BUFFER,
            stderr_tail: DEFAULT_STDERR_TAIL,
            terminal_wait_timeout: DEFAULT_WAIT_TIMEOUT,
        }
    }

    /// 设置白名单。
    pub fn with_authorized_dirs(mut self, dirs: AuthorizedDirs) -> Self {
        self.authorized_dirs = dirs;
        self
    }

    /// 设置配置目录。
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = dir.into();
        self
    }

    /// 追加环境变量。
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// 设置 MCP server。
    pub fn with_mcp_servers(mut self, servers: Vec<McpServerConfig>) -> Self {
        self.mcp_servers = servers;
        self
    }

    /// 设置模型。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// 设置模式。
    pub fn with_mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = Some(mode.into());
        self
    }

    /// 开启/关闭临时目录隔离。
    pub fn with_session_isolation(mut self, enabled: bool) -> Self {
        self.isolate_session_dir = enabled;
        self
    }

    /// 设置审批策略。
    pub fn with_permission_policy(mut self, policy: PermissionPolicy) -> Self {
        self.permission_policy = policy;
        self
    }

    /// 设置取消宽限期。
    pub fn with_cancel_grace(mut self, grace: Duration) -> Self {
        self.cancel_grace = grace;
        self
    }

    /// 设置握手超时。
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// 设置单回合超时。
    pub fn with_turn_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.turn_timeout = timeout;
        self
    }

    /// 强制允许/禁止并发 prompt（覆盖 Agent 能力声明）。
    pub fn with_concurrent_prompt(mut self, allowed: Option<bool>) -> Self {
        self.concurrent_prompt = allowed;
        self
    }

    /// 复用已有会话（走 `session/load`）。
    pub fn with_load_session(mut self, session_id: impl Into<String>) -> Self {
        self.load_session_id = Some(session_id.into());
        self
    }

    /// 设置 `terminal/wait_for_exit` 上限。
    pub fn with_terminal_wait_timeout(mut self, timeout: Duration) -> Self {
        self.terminal_wait_timeout = timeout;
        self
    }
}

fn default_config_dir() -> PathBuf {
    if let Some(value) = std::env::var_os("MELODY_CONFIG_DIR") {
        return PathBuf::from(value);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".config").join("melody-agents");
    }
    std::env::temp_dir().join("melody-agents")
}

// ── 事件与结果 ─────────────────────────────────────────────────────────────

/// 会话事件（daemon 把它们翻译成 `ViewPatchOp`）。
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// 助手正文增量。
    ContentDelta {
        /// 纯文本。
        text: String,
        /// 原始内容块（图片/资源链接要原样给 UI）。
        raw: ContentBlock,
    },
    /// 助手思考增量。
    ThoughtDelta {
        /// 纯文本。
        text: String,
        /// 原始内容块。
        raw: ContentBlock,
    },
    /// 新的工具调用。
    ToolCall {
        /// 工具调用。
        tool_call: ToolCall,
    },
    /// 工具调用增量。
    ToolCallUpdate {
        /// 增量。
        update: ToolCallUpdate,
    },
    /// 计划更新。
    Plan {
        /// 全部条目。
        entries: Vec<PlanEntry>,
    },
    /// 需要用户审批（用 `respond_permission` 回传）。
    PermissionRequest {
        /// 反向请求 id。
        request_id: RpcId,
        /// 归一化请求。
        request: PermissionRequest,
    },
    /// 模式变化。
    ModeChanged {
        /// 新模式 id。
        mode_id: String,
    },
    /// 可用命令更新。
    CommandsUpdated {
        /// 命令列表。
        commands: Vec<AvailableCommand>,
    },
    /// 回合结束。
    TurnFinished {
        /// 结束原因。
        stop_reason: StopReason,
        /// 用量。
        usage: Option<Usage>,
    },
    /// 独立用量事件（部分 Agent 会在流里推）。
    Usage {
        /// 用量。
        usage: Usage,
    },
    /// 错误（`fatal = true` 表示会话已不可用）。
    Error {
        /// 人话描述。
        message: String,
        /// 是否致命。
        fatal: bool,
    },
}

/// 一个回合的结果。
#[derive(Clone, Debug)]
pub struct PromptOutcome {
    /// 结束原因。
    pub stop_reason: StopReason,
    /// 用量。
    pub usage: Option<Usage>,
    /// 本回合耗时（毫秒）。
    pub duration_ms: u64,
    /// 原始响应。
    pub response: PromptResponse,
}

/// `steer` 的结果。
///
/// **不允许「假装成功」**：Agent 不支持并发 prompt 时返回 `Queued`，调用方
/// 能明确知道这句话还没送到模型；空闲时返回 `NotRunning`，调用方应改用
/// `prompt`。
#[derive(Clone, Debug, PartialEq)]
pub enum SteerOutcome {
    /// 已作为并发 prompt 发出。
    Delivered {
        /// 该请求的 JSON-RPC id。
        request_id: RpcId,
    },
    /// 已排队，当前回合结束后自动发送。
    Queued {
        /// 队列位置（1 = 下一个发送）。
        position: usize,
    },
    /// 当前没有运行中的回合。
    NotRunning,
}

/// Fork 的实际路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkMethod {
    /// Agent 原生支持 `session/fork`。
    Native,
    /// 复制外部 transcript 后用 `session/load` 恢复。
    LoadedCopy,
    /// 新建会话 + 历史摘要种子（降级）。
    NewSessionWithSeed,
}

impl ForkMethod {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::LoadedCopy => "loaded_copy",
            Self::NewSessionWithSeed => "new_session_with_seed",
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "原生 Fork",
            Self::LoadedCopy => "复制历史后加载",
            Self::NewSessionWithSeed => "新会话 + 摘要种子",
        }
    }
}

/// Fork 参数。
#[derive(Clone, Debug, Default)]
pub struct ForkOptions {
    /// 外部 transcript 路径（降级路径要复制的源文件）。
    pub external_path: Option<PathBuf>,
    /// 新会话的种子提示词（降级路径用）。
    pub seed: Option<String>,
    /// 是否立刻把种子发出去（默认 `false`：把决定权留给调用方）。
    pub auto_seed: bool,
}

/// Fork 结果。
#[derive(Clone, Debug)]
pub struct ForkOutcome {
    /// 新会话 id。
    pub session_id: String,
    /// 实际走的路径。
    pub method: ForkMethod,
    /// 降级路径产出的种子提示词（`LoadedCopy` / `Native` 为 `None`）。
    pub seed_prompt: Option<String>,
}

/// 会话句柄。
///
/// `events` 是**有界**通道（默认 1024）：调用方必须持续消费，否则读循环会在
/// 事件塞满时被背压住，`session/prompt` 的响应也读不出来（表现为回合一直不
/// 结束）。这比「默默丢掉流式内容」更安全 —— 宁可慢，不可少。
pub struct SessionHandle {
    /// 事件流。
    pub events: mpsc::Receiver<SessionEvent>,
    /// 会话 id（握手完成时的快照）。
    pub session_id: String,
}

// ── 内部状态 ───────────────────────────────────────────────────────────────

struct TurnState {
    running: bool,
    epoch: u64,
}

struct Inner {
    writer: Mutex<Option<LineWriter>>,
    pending: StdMutex<HashMap<RpcId, oneshot::Sender<Result<Value, RpcErrorObject>>>>,
    permissions: StdMutex<HashMap<RpcId, oneshot::Sender<PermissionOutcome>>>,
    next_id: AtomicI64,
    session_id: StdRwLock<String>,
    /// 本次握手是否真的走成了 `session/load`（false = 新建会话）。
    resumed: AtomicBool,
    /// 配置里带了 `load_session_id`（用于区分「本来就没有」与「想续但没续上」）。
    load_requested: AtomicBool,
    capabilities: StdRwLock<AgentCapabilities>,
    initialize: StdRwLock<Option<InitializeResult>>,
    events: mpsc::Sender<SessionEvent>,
    authorized: AuthorizedDirs,
    terminals: TerminalManager,
    process: StdMutex<Option<AgentProcess>>,
    closed: AtomicBool,
    handles: AtomicUsize,
    turn: StdMutex<TurnState>,
    queued: StdMutex<VecDeque<String>>,
    config: SessionConfig,
    session_dir: PathBuf,
    cwd: PathBuf,
    stderr_tail: StdMutex<VecDeque<String>>,
    started_at: Instant,
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    // 唯一会让 std 锁中毒的情形是持锁线程 panic；本 crate 没有 panic 路径，
    // 但仍要给出确定行为：取回内部数据继续用，绝不 `unwrap`。
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read<T>(lock: &StdRwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write<T>(lock: &StdRwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── 客户端 ─────────────────────────────────────────────────────────────────

/// ACP 客户端（可克隆；所有克隆共享同一进程与会话）。
pub struct AcpClient {
    inner: Arc<Inner>,
}

impl AcpClient {
    /// 唯一的构造入口：句柄计数 +1（保证「还有人在用，进程就不能死」）。
    fn from_inner(inner: &Arc<Inner>) -> Self {
        inner.handles.fetch_add(1, Ordering::SeqCst);
        Self {
            inner: Arc::clone(inner),
        }
    }
}

impl Clone for AcpClient {
    fn clone(&self) -> Self {
        // 每个克隆都是一个「活句柄」：只要还有一个，进程就不能被回收。
        Self::from_inner(&self.inner)
    }
}

impl AcpClient {
    /// 启动 Agent 子进程并完成握手。
    ///
    /// 失败时（命令不存在、握手超时、`session/new` 报错）会杀掉刚拉起的进程组，
    /// 不会留下半启动的 Agent。
    pub async fn spawn(config: SessionConfig) -> AcpResult<(Self, SessionHandle)> {
        if config.preset.launch_command().program.trim().is_empty() {
            return Err(AcpError::config("Agent 启动命令为空，无法拉起进程"));
        }
        let (cwd, session_dir) = prepare_session_directory(&config)?;
        std::fs::create_dir_all(&cwd).map_err(|error| AcpError::Config {
            detail: format!("无法创建工作目录 `{}`：{error}", cwd.display()),
        })?;

        let mut command = config.preset.launch_command();
        for (key, value) in &config.env {
            command.env.insert(key.clone(), value.clone());
        }
        let mut process = AgentProcess::spawn(&command, Some(&cwd), &BTreeMap::new())?;
        let (stdout, stdin, stderr) = process.take_stdio()?;

        let reader: Box<dyn AsyncRead + Send + Unpin> = Box::new(stdout);
        let writer: Box<dyn AsyncWrite + Send + Unpin> = Box::new(stdin);
        Self::start(
            config,
            cwd,
            session_dir,
            Some(process),
            reader,
            writer,
            Some(stderr),
        )
        .await
    }

    /// 用给定的读写端启动（测试与嵌入式场景）。
    ///
    /// 不创建子进程，因此「杀进程组」相关逻辑自然禁用；其余行为与 [`spawn`]
    /// 完全一致 —— 单测就是靠这条路径跑内存双工 Mock，不依赖外部可执行文件。
    pub async fn spawn_with_stdio(
        config: SessionConfig,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> AcpResult<(Self, SessionHandle)> {
        let (cwd, session_dir) = prepare_session_directory(&config)?;
        Self::start(config, cwd, session_dir, None, reader, writer, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start(
        config: SessionConfig,
        cwd: PathBuf,
        session_dir: PathBuf,
        process: Option<AgentProcess>,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        stderr: Option<tokio::process::ChildStderr>,
    ) -> AcpResult<(Self, SessionHandle)> {
        let (events_tx, events_rx) = mpsc::channel(config.event_buffer.max(16));
        let terminal_timeout = config.terminal_wait_timeout;
        let stderr_tail = config.stderr_tail;

        let inner = Arc::new(Inner {
            writer: Mutex::new(Some(LineWriter::new(writer))),
            pending: StdMutex::new(HashMap::new()),
            permissions: StdMutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            session_id: StdRwLock::new(String::new()),
            resumed: AtomicBool::new(false),
            load_requested: AtomicBool::new(false),
            capabilities: StdRwLock::new(AgentCapabilities::default()),
            initialize: StdRwLock::new(None),
            events: events_tx,
            authorized: config.authorized_dirs.clone(),
            terminals: TerminalManager::new(terminal_timeout),
            process: StdMutex::new(process),
            closed: AtomicBool::new(false),
            // 句柄计数从 0 起，`AcpClient::from_inner` 负责 +1；这样任何一个
            // 构造路径都不会漏减。
            handles: AtomicUsize::new(0),
            turn: StdMutex::new(TurnState {
                running: false,
                epoch: 0,
            }),
            queued: StdMutex::new(VecDeque::new()),
            config,
            session_dir,
            cwd,
            stderr_tail: StdMutex::new(VecDeque::with_capacity(stderr_tail.max(1))),
            started_at: Instant::now(),
        });

        // stderr 单独抽干：Agent 的诊断信息都在这，不读会把管道写满导致它卡死。
        if let Some(stderr) = stderr {
            let tail = Arc::clone(&inner);
            tokio::spawn(async move {
                drain_stderr(tail, stderr, stderr_tail).await;
            });
        }

        // 读循环只持 Weak：客户端全没了，循环自然退出，Inner 也才能 Drop。
        let reader_task_inner = Arc::downgrade(&inner);
        tokio::spawn(async move {
            reader_loop(reader_task_inner, LineReader::new(reader)).await;
        });

        let client = Self::from_inner(&inner);

        if let Err(error) = client.handshake().await {
            client.inner.close("握手失败").await;
            return Err(error);
        }

        let session_id = read(&client.inner.session_id).clone();
        Ok((
            client,
            SessionHandle {
                events: events_rx,
                session_id,
            },
        ))
    }

    /// `initialize` → `session/new` / `session/load` → 模型/模式。
    async fn handshake(&self) -> AcpResult<()> {
        let params = InitializeParams {
            protocol_version: ACP_PROTOCOL_VERSION,
            client_capabilities: crate::protocol::ClientCapabilities::full(),
        };
        let value = serde_json::to_value(&params)?;
        let result = self
            .inner
            .request_value(
                "initialize",
                value,
                Some(self.inner.config.handshake_timeout),
            )
            .await?;
        let initialize = InitializeResult::from_value(&result)?;
        {
            *write(&self.inner.capabilities) = initialize.agent_capabilities.clone();
            *write(&self.inner.initialize) = Some(initialize);
        }

        let mcp_servers = self.inner.config.mcp_servers.clone();
        let cwd = self.inner.cwd.to_string_lossy().into_owned();
        let requested = self.inner.config.load_session_id.clone();
        self.inner
            .load_requested
            .store(requested.is_some(), Ordering::SeqCst);
        let can_load = read(&self.inner.capabilities).load_session;
        let (session, resumed) = match requested {
            // Agent 没有声明 `loadSession` 时连请求都不发：多数实现会直接回
            // -32601，白白多等一个握手超时。
            Some(session_id) if can_load => {
                match self
                    .load_session(&session_id, &cwd, mcp_servers.clone())
                    .await
                {
                    Ok(session) => (session, true),
                    Err(error) => {
                        // 会话过期 / Agent 重启 / 能力声明不准：退回新会话，
                        // 由 daemon 用 DB 历史做前置上下文（绝不静默丢上下文）。
                        eprintln!("melody.agents：session/load 失败，退回新会话：{error}");
                        (self.new_session(&cwd, mcp_servers.clone()).await?, false)
                    }
                }
            }
            Some(_) => {
                eprintln!("melody.agents：Agent 未声明 loadSession，改用 session/new + 历史种子");
                (self.new_session(&cwd, mcp_servers.clone()).await?, false)
            }
            None => (self.new_session(&cwd, mcp_servers.clone()).await?, false),
        };

        self.inner.resumed.store(resumed, Ordering::SeqCst);
        self.apply_session(&session).await;
        Ok(())
    }

    async fn new_session(
        &self,
        cwd: &str,
        mcp_servers: Vec<McpServerConfig>,
    ) -> AcpResult<SessionInfo> {
        let params = NewSessionParams {
            cwd: cwd.to_string(),
            mcp_servers,
        };
        let value = self
            .inner
            .request_value(
                "session/new",
                serde_json::to_value(&params)?,
                Some(self.inner.config.handshake_timeout),
            )
            .await?;
        SessionInfo::from_value(&value)
    }

    async fn load_session(
        &self,
        session_id: &str,
        cwd: &str,
        mcp_servers: Vec<McpServerConfig>,
    ) -> AcpResult<SessionInfo> {
        let params = LoadSessionParams {
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            mcp_servers,
            meta: None,
        };
        let value = self
            .inner
            .request_value(
                "session/load",
                serde_json::to_value(&params)?,
                Some(self.inner.config.handshake_timeout),
            )
            .await?;
        SessionInfo::from_value(&value)
    }

    async fn apply_session(&self, session: &SessionInfo) {
        *write(&self.inner.session_id) = session.session_id.clone();
        let session_id = session.session_id.clone();
        if let Some(model) = &self.inner.config.model {
            let params = json!({ "sessionId": session_id, "modelId": model });
            // 不支持的 Agent 会回 method_not_found；这不是错误，只是没有这个能力。
            let _ = self
                .inner
                .request_value("session/set_model", params, Some(Duration::from_secs(15)))
                .await;
        }
        if let Some(mode) = &self.inner.config.mode {
            let params = json!({ "sessionId": session_id, "modeId": mode });
            let _ = self
                .inner
                .request_value("session/set_mode", params, Some(Duration::from_secs(15)))
                .await;
        }
    }

    /// 当前会话 id。
    pub fn session_id(&self) -> String {
        read(&self.inner.session_id).clone()
    }

    /// 本次握手是否真的恢复了旧会话（`session/load` 成功）。
    pub fn resumed(&self) -> bool {
        self.inner.resumed.load(Ordering::SeqCst)
    }

    /// 配置里是否请求过恢复旧会话（用于区分「新会话」与「续接失败」）。
    pub fn load_requested(&self) -> bool {
        self.inner.load_requested.load(Ordering::SeqCst)
    }

    /// Agent 能力（握手后可用）。
    pub fn agent_capabilities(&self) -> AgentCapabilities {
        read(&self.inner.capabilities).clone()
    }

    /// 完整握手结果。
    pub fn initialize_result(&self) -> Option<InitializeResult> {
        read(&self.inner.initialize).clone()
    }

    /// 子进程 pid（内存双工模式下为 `None`）。
    pub fn pid(&self) -> Option<u32> {
        lock(&self.inner.process)
            .as_ref()
            .map(AgentProcess::group_id)
    }

    /// 会话是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Agent 的 stderr 尾巴（诊断用）。
    pub fn stderr_tail(&self) -> Vec<String> {
        lock(&self.inner.stderr_tail).iter().cloned().collect()
    }

    /// 会话目录（`<config_dir>/sessions/<id>/`）。
    pub fn session_dir(&self) -> &Path {
        &self.inner.session_dir
    }

    /// 会话已存活多久（诊断用）。
    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    /// 当前回合是否在运行。
    pub fn is_running(&self) -> bool {
        self.inner.turn_running()
    }

    /// 发一个回合，等它结束。
    ///
    /// 回合结束后会自动把排队的 steer 当作下一个 prompt 发出去（见
    /// [`Inner::schedule_queued_drain`]）。
    pub async fn prompt(&self, parts: Vec<PromptPart>) -> AcpResult<PromptOutcome> {
        if parts.is_empty() {
            return Err(AcpError::config("prompt 不能为空"));
        }
        let epoch = self.inner.begin_turn()?;
        let outcome = self.execute_turn(parts).await;
        self.inner.finish_turn(epoch);
        self.inner.schedule_queued_drain();
        outcome
    }

    /// 回合执行体（不含「占位/收尾/队列调度」，避免 async 递归把 Future 变成
    /// 无限类型 —— 排队的 steer 只能调用它，不能调用 `prompt`）。
    async fn execute_turn(&self, parts: Vec<PromptPart>) -> AcpResult<PromptOutcome> {
        let started = Instant::now();
        let result = self.inner.send_prompt(&parts, None).await;
        match result {
            Ok(response) => {
                let stop_reason = response.stop_reason.clone();
                let usage = response.usage;
                if let Some(usage) = usage {
                    self.inner.emit(SessionEvent::Usage { usage }).await;
                }
                self.inner
                    .emit(SessionEvent::TurnFinished {
                        stop_reason: stop_reason.clone(),
                        usage,
                    })
                    .await;
                Ok(PromptOutcome {
                    stop_reason,
                    usage,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    response,
                })
            }
            Err(error) => {
                self.inner
                    .emit(SessionEvent::Error {
                        message: error.to_string(),
                        fatal: error.is_fatal(),
                    })
                    .await;
                Err(error)
            }
        }
    }

    /// 运行中插话。
    pub async fn steer(&self, text: String) -> AcpResult<SteerOutcome> {
        if text.trim().is_empty() {
            return Err(AcpError::config("steer 文本不能为空"));
        }
        if !self.inner.turn_running() {
            return Ok(SteerOutcome::NotRunning);
        }
        if self.inner.allows_concurrent_prompt() {
            let request_id = self
                .inner
                .send_prompt_background(&[PromptPart::Text(text)], Some(json!({ "steer": true })))
                .await?;
            return Ok(SteerOutcome::Delivered { request_id });
        }
        let position = {
            let mut queued = lock(&self.inner.queued);
            queued.push_back(text);
            queued.len()
        };
        Ok(SteerOutcome::Queued { position })
    }

    /// 取消当前回合。宽限期内没结束就杀掉整个进程组。
    pub async fn cancel(&self) -> AcpResult<()> {
        let epoch = self.inner.current_turn_epoch()?;
        let session_id = self.session_id();
        self.inner
            .send_notification("session/cancel", json!({ "sessionId": session_id }))
            .await?;

        let inner = Arc::clone(&self.inner);
        let grace = inner.config.cancel_grace;
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            if inner.turn_still_running(epoch) {
                inner
                    .emit(SessionEvent::Error {
                        message: format!(
                            "Agent 在 {} 秒内没有响应取消，已强制结束进程组",
                            grace.as_secs()
                        ),
                        fatal: true,
                    })
                    .await;
                inner.terminate_process();
                // 进程都没了，不会再有响应：把所有等待者放掉，避免 prompt 永久悬挂。
                inner.fail_pending("Agent 已被强制结束，当前回合没有响应");
                inner.finish_turn(epoch);
                inner
                    .emit(SessionEvent::TurnFinished {
                        stop_reason: StopReason::Cancelled,
                        usage: None,
                    })
                    .await;
            }
        });
        Ok(())
    }

    /// 回传审批结果。
    pub async fn respond_permission(&self, request_id: RpcId, option_id: String) -> AcpResult<()> {
        self.respond_permission_outcome(request_id, PermissionOutcome::Selected { option_id })
            .await
    }

    /// 回传审批结论（允许/拒绝/取消）。
    pub async fn respond_permission_outcome(
        &self,
        request_id: RpcId,
        outcome: PermissionOutcome,
    ) -> AcpResult<()> {
        let sender = lock(&self.inner.permissions).remove(&request_id);
        let Some(sender) = sender else {
            return Err(AcpError::protocol(format!(
                "审批请求 {} 不存在（可能已超时或已回传）",
                request_id.display()
            )));
        };
        sender.send(outcome).map_err(|_| {
            AcpError::protocol(format!("审批请求 {} 的等待方已结束", request_id.display()))
        })
    }

    /// 分叉会话：优先 `session/fork`，不支持则复制 transcript + `session/load`，
    /// 再不行就新会话 + 摘要种子（并把用了哪条路径返回给调用方）。
    pub async fn fork(&self, options: &ForkOptions) -> AcpResult<ForkOutcome> {
        let session_id = self.session_id();
        let params = json!({
            "sessionId": session_id,
            "cwd": self.inner.cwd.to_string_lossy(),
            "mcpServers": self.inner.config.mcp_servers,
        });
        match self
            .inner
            .request_value(
                "session/fork",
                params,
                Some(self.inner.config.handshake_timeout),
            )
            .await
        {
            Ok(value) => {
                let session = SessionInfo::from_value(&value)?;
                self.apply_session(&session).await;
                Ok(ForkOutcome {
                    session_id: session.session_id,
                    method: ForkMethod::Native,
                    seed_prompt: None,
                })
            }
            Err(error) if error.is_method_not_found() => self.fork_fallback(options).await,
            Err(error) => Err(error),
        }
    }

    async fn fork_fallback(&self, options: &ForkOptions) -> AcpResult<ForkOutcome> {
        let new_id = generate_session_id();
        if let Some(source) = &options.external_path {
            if source.is_file() {
                let directory = self.inner.config.config_dir.join("sessions").join(&new_id);
                if let Err(error) = std::fs::create_dir_all(&directory) {
                    return Err(AcpError::Config {
                        detail: format!("无法创建分叉会话目录：{error}"),
                    });
                }
                let extension = source
                    .extension()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "jsonl".to_string());
                let copy = directory.join(format!("transcript.{extension}"));
                if let Err(error) = std::fs::copy(source, &copy) {
                    return Err(AcpError::Config {
                        detail: format!("无法复制会话记录：{error}"),
                    });
                }
                let params = LoadSessionParams {
                    session_id: new_id.clone(),
                    cwd: self.inner.cwd.to_string_lossy().into_owned(),
                    mcp_servers: self.inner.config.mcp_servers.clone(),
                    meta: Some(json!({ "externalPath": copy.to_string_lossy() })),
                };
                // 加载失败就继续降级：宁可给摘要，也不要让分叉整个失败。
                if let Ok(value) = self
                    .inner
                    .request_value(
                        "session/load",
                        serde_json::to_value(&params)?,
                        Some(self.inner.config.handshake_timeout),
                    )
                    .await
                {
                    let session = SessionInfo::from_value(&value).unwrap_or_default();
                    let session_id = if session.session_id.is_empty() {
                        new_id.clone()
                    } else {
                        session.session_id.clone()
                    };
                    *write(&self.inner.session_id) = session_id.clone();
                    return Ok(ForkOutcome {
                        session_id,
                        method: ForkMethod::LoadedCopy,
                        seed_prompt: None,
                    });
                }
            }
        }

        // 最后一档：新会话 + 摘要种子。
        let params = NewSessionParams {
            cwd: self.inner.cwd.to_string_lossy().into_owned(),
            mcp_servers: self.inner.config.mcp_servers.clone(),
        };
        let value = self
            .inner
            .request_value(
                "session/new",
                serde_json::to_value(&params)?,
                Some(self.inner.config.handshake_timeout),
            )
            .await?;
        let session = SessionInfo::from_value(&value)?;
        *write(&self.inner.session_id) = session.session_id.clone();
        let seed = options.seed.clone();
        if options.auto_seed {
            if let Some(seed) = &seed {
                let _ = self.prompt(vec![PromptPart::Text(seed.clone())]).await;
            }
        }
        Ok(ForkOutcome {
            session_id: session.session_id,
            method: ForkMethod::NewSessionWithSeed,
            seed_prompt: seed,
        })
    }

    /// 主动关闭会话：杀掉进程组、关闭终端、拒绝所有等待中的请求。
    pub async fn shutdown(&self) -> AcpResult<()> {
        if self.inner.turn_running() {
            let session_id = self.session_id();
            let _ = self
                .inner
                .send_notification("session/cancel", json!({ "sessionId": session_id }))
                .await;
        }
        self.inner.close("客户端关闭会话").await;
        Ok(())
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        // 最后一个句柄消失 → 立刻同步杀进程组（Drop 里不能 await）。
        if self.inner.handles.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.terminate_now();
        }
    }
}

// ── Inner 的实现 ───────────────────────────────────────────────────────────

impl Inner {
    fn next_request_id(&self) -> RpcId {
        RpcId::Number(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    async fn send_frame(&self, frame: &RpcMessage) -> AcpResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::SessionClosed);
        }
        let line = frame.to_line()?;
        let mut guard = self.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(AcpError::SessionClosed);
        };
        writer.write_line(&line).await
    }

    async fn send_notification(&self, method: &str, params: Value) -> AcpResult<()> {
        self.send_frame(&RpcMessage::notification(method, Some(params)))
            .await
    }

    async fn request_value(
        &self,
        method: &'static str,
        params: Value,
        timeout: Option<Duration>,
    ) -> AcpResult<Value> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::SessionClosed);
        }
        let id = self.next_request_id();
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id.clone(), sender);
        let frame = RpcMessage::request(id.clone(), method, Some(params));
        if let Err(error) = self.send_frame(&frame).await {
            lock(&self.pending).remove(&id);
            return Err(error);
        }

        let received = match timeout {
            Some(duration) => match tokio::time::timeout(duration, receiver).await {
                Ok(received) => received,
                Err(_) => {
                    lock(&self.pending).remove(&id);
                    return Err(AcpError::Timeout {
                        operation: static_operation(method),
                        seconds: duration.as_secs().max(1),
                    });
                }
            },
            None => receiver.await,
        };
        match received {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(map_rpc_error(method, error)),
            Err(_) => Err(AcpError::TransportClosed),
        }
    }

    /// 发一个后台请求（不等待响应，但消费它以免 pending 泄漏）。
    async fn send_prompt_background(
        self: &Arc<Self>,
        parts: &[PromptPart],
        meta: Option<Value>,
    ) -> AcpResult<RpcId> {
        let mut params = self.prompt_params(parts);
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let id = self.next_request_id();
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id.clone(), sender);
        let frame = RpcMessage::request(id.clone(), "session/prompt", Some(params));
        if let Err(error) = self.send_frame(&frame).await {
            lock(&self.pending).remove(&id);
            return Err(error);
        }
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            if let Ok(Err(error)) = receiver.await {
                inner
                    .emit(SessionEvent::Error {
                        message: format!(
                            "运行中插话（steer）失败：[{}] {}",
                            error.code, error.message
                        ),
                        fatal: false,
                    })
                    .await;
            }
        });
        Ok(id)
    }

    fn prompt_params(&self, parts: &[PromptPart]) -> Value {
        let blocks: Vec<Value> = parts
            .iter()
            .map(|part| serde_json::to_value(part.to_content_block()).unwrap_or(Value::Null))
            .collect();
        json!({
            "sessionId": self.session_id(),
            "prompt": blocks,
        })
    }

    fn session_id(&self) -> String {
        read(&self.session_id).clone()
    }

    async fn send_prompt(
        &self,
        parts: &[PromptPart],
        meta: Option<Value>,
    ) -> AcpResult<PromptResponse> {
        let mut params = self.prompt_params(parts);
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let value = self
            .request_value("session/prompt", params, self.config.turn_timeout)
            .await?;
        Ok(PromptResponse::from_value(&value))
    }

    fn begin_turn(&self) -> AcpResult<u64> {
        let mut turn = lock(&self.turn);
        if turn.running {
            return Err(AcpError::TurnInProgress);
        }
        turn.running = true;
        turn.epoch = turn.epoch.wrapping_add(1);
        Ok(turn.epoch)
    }

    fn finish_turn(&self, epoch: u64) {
        let mut turn = lock(&self.turn);
        if turn.epoch == epoch {
            turn.running = false;
        }
    }

    fn turn_running(&self) -> bool {
        lock(&self.turn).running
    }

    fn current_turn_epoch(&self) -> AcpResult<u64> {
        let turn = lock(&self.turn);
        if !turn.running {
            return Err(AcpError::NotRunning);
        }
        Ok(turn.epoch)
    }

    fn turn_still_running(&self, epoch: u64) -> bool {
        let turn = lock(&self.turn);
        turn.running && turn.epoch == epoch
    }

    fn allows_concurrent_prompt(&self) -> bool {
        self.config
            .concurrent_prompt
            .unwrap_or_else(|| read(&self.capabilities).steer)
    }

    /// 当前回合结束后，把排队的 steer 一条条当作新 prompt 发出去。
    ///
    /// 故意写成**同步**函数：它派生出的任务只调用 `execute_turn`（不调用
    /// `prompt`），从而避免 `prompt → 调度 → prompt` 的 async 递归把 Future
    /// 变成无限类型。
    fn schedule_queued_drain(self: &Arc<Self>) {
        let next = lock(&self.queued).pop_front();
        let Some(text) = next else {
            return;
        };
        let inner = Arc::clone(self);
        // 后台发送：调用方（原 prompt）已经返回，不该再被排队消息拖住。
        // `from_inner` 会把句柄计数 +1，因此这条排队消息发送期间进程不会被
        // 回收；任务结束 Drop 时计数自动减 1。
        tokio::spawn(async move {
            let handle = AcpClient::from_inner(&inner);
            if let Ok(epoch) = handle.inner.begin_turn() {
                let _ = handle.execute_turn(vec![PromptPart::Text(text)]).await;
                handle.inner.finish_turn(epoch);
            }
            // 队列里可能还有下一条。
            handle.inner.schedule_queued_drain();
        });
    }

    async fn emit(&self, event: SessionEvent) {
        // 接收端（daemon）如果已经退出，事件直接丢弃即可 —— 这是正常关闭路径。
        let _ = self.events.send(event).await;
    }

    async fn dispatch(self: &Arc<Self>, frame: RpcMessage) {
        match frame {
            RpcMessage::Response { id, result, error } => {
                let sender = lock(&self.pending).remove(&id);
                let Some(sender) = sender else {
                    // 无人等待的响应（重复响应或已超时）静默丢弃。
                    return;
                };
                let outcome = match (result, error) {
                    (_, Some(error)) => Err(error),
                    (Some(value), None) => Ok(value),
                    (None, None) => Ok(Value::Null),
                };
                let _ = sender.send(outcome);
            }
            RpcMessage::Notification { method, params } => {
                if method == "session/update" {
                    self.handle_session_update(params.unwrap_or(Value::Null))
                        .await;
                }
            }
            RpcMessage::Request { id, method, params } => {
                // 反向请求一律派生任务：terminal/wait_for_exit 可能挂几分钟，
                // 卡在读循环里会让同一时间到达的 cancel 响应读不出去。
                let inner = Arc::clone(self);
                let params = params.unwrap_or(Value::Null);
                tokio::spawn(async move {
                    inner.handle_reverse_request(id, method, params).await;
                });
            }
        }
    }

    async fn handle_session_update(&self, params: Value) {
        let update = params.get("update").cloned().unwrap_or(Value::Null);
        match crate::protocol::SessionUpdate::from_value(&update) {
            crate::protocol::SessionUpdate::AgentMessageChunk { content } => {
                let text = content.text().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.emit(SessionEvent::ContentDelta { text, raw: content })
                        .await;
                }
            }
            crate::protocol::SessionUpdate::AgentThoughtChunk { content } => {
                let text = content.text().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.emit(SessionEvent::ThoughtDelta { text, raw: content })
                        .await;
                }
            }
            // 用户输入的本地回显由 UI 自己负责，不重复推。
            crate::protocol::SessionUpdate::UserMessageChunk { .. } => {}
            crate::protocol::SessionUpdate::ToolCall { tool_call } => {
                self.emit(SessionEvent::ToolCall { tool_call }).await;
            }
            crate::protocol::SessionUpdate::ToolCallUpdate { update } => {
                self.emit(SessionEvent::ToolCallUpdate { update }).await;
            }
            crate::protocol::SessionUpdate::Plan { entries } => {
                self.emit(SessionEvent::Plan { entries }).await;
            }
            crate::protocol::SessionUpdate::AvailableCommandsUpdate { commands } => {
                self.emit(SessionEvent::CommandsUpdated { commands }).await;
            }
            crate::protocol::SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                self.emit(SessionEvent::ModeChanged {
                    mode_id: current_mode_id,
                })
                .await;
            }
            crate::protocol::SessionUpdate::ConfigOptionUpdate { raw } => {
                // 部分 Agent 用 config_option_update 传用量。
                if let Some(usage) = raw.get("usage") {
                    self.emit(SessionEvent::Usage {
                        usage: Usage::from_value(usage),
                    })
                    .await;
                }
            }
            crate::protocol::SessionUpdate::Unknown { .. } => {}
        }
    }

    async fn handle_reverse_request(self: &Arc<Self>, id: RpcId, method: String, params: Value) {
        let result = match method.as_str() {
            "session/request_permission" => {
                self.handle_permission_request(id.clone(), params).await
            }
            "fs/read_text_file" => self.handle_read_text_file(params).await,
            "fs/write_text_file" => self.handle_write_text_file(params).await,
            "terminal/create" => self.handle_terminal_create(params).await,
            "terminal/output" => self.handle_terminal_output(params).await,
            "terminal/wait_for_exit" => self.handle_terminal_wait(params).await,
            "terminal/kill" => self.handle_terminal_kill(params).await,
            "terminal/release" => self.handle_terminal_release(params).await,
            _ => Err(AcpError::MethodNotFound { method }),
        };

        let response = match result {
            Ok(value) => RpcMessage::success(id, value),
            Err(error) => {
                let code = if error.is_method_not_found() {
                    METHOD_NOT_FOUND
                } else {
                    INTERNAL_ERROR
                };
                RpcMessage::failure(id, RpcErrorObject::new(code, error.to_string()))
            }
        };
        let _ = self.send_frame(&response).await;
    }

    async fn handle_permission_request(
        &self,
        request_id: RpcId,
        params: Value,
    ) -> AcpResult<Value> {
        let request = PermissionRequest::from_params(&params);
        let outcome = match &self.config.permission_policy {
            PermissionPolicy::AutoSelect(option_id) => PermissionOutcome::Selected {
                option_id: option_id.clone(),
            },
            PermissionPolicy::AutoDeny => PermissionOutcome::Cancelled,
            PermissionPolicy::Ask => {
                let (sender, receiver) = oneshot::channel();
                lock(&self.permissions).insert(request_id.clone(), sender);
                self.emit(SessionEvent::PermissionRequest {
                    request_id: request_id.clone(),
                    request,
                })
                .await;
                match self.config.turn_timeout {
                    Some(duration) => match tokio::time::timeout(duration, receiver).await {
                        Ok(Ok(outcome)) => outcome,
                        // 超时或等待方消失：按取消处理，Agent 会自己决定是否中止。
                        _ => PermissionOutcome::Cancelled,
                    },
                    None => match receiver.await {
                        Ok(outcome) => outcome,
                        Err(_) => PermissionOutcome::Cancelled,
                    },
                }
            }
        };
        Ok(json!({ "outcome": outcome.to_value() }))
    }

    async fn handle_read_text_file(&self, params: Value) -> AcpResult<Value> {
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::protocol("`fs/read_text_file` 缺少 `path`"))?;
        let resolved = self.authorized.resolve_for_read(path)?;
        let content = tokio::fs::read_to_string(&resolved).await?;
        let line = params.get("line").and_then(Value::as_u64);
        let limit = params.get("limit").and_then(Value::as_u64);
        let content = slice_lines(&content, line, limit);
        Ok(json!({ "content": content }))
    }

    async fn handle_write_text_file(&self, params: Value) -> AcpResult<Value> {
        let path = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::protocol("`fs/write_text_file` 缺少 `path`"))?;
        let content = params
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::protocol("`fs/write_text_file` 缺少 `content`"))?;
        let resolved = self.authorized.resolve_for_write(path)?;
        if let Some(parent) = resolved.parent() {
            if !parent.exists() && self.authorized.contains(parent) {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        tokio::fs::write(&resolved, content).await?;
        Ok(Value::Null)
    }

    async fn handle_terminal_create(&self, params: Value) -> AcpResult<Value> {
        let request = TerminalCreateRequest::from_params(&params)?;
        let terminal_id = self
            .terminals
            .create(request, &self.cwd, &self.authorized)
            .await?;
        Ok(json!({ "terminalId": terminal_id }))
    }

    async fn handle_terminal_output(&self, params: Value) -> AcpResult<Value> {
        let terminal_id = terminal_id_of(&params)?;
        let output = self.terminals.output(&terminal_id).await?;
        let mut value = json!({
            "output": output.output,
            "truncated": output.truncated,
        });
        if let Some(exit) = output.exit_status {
            value["exitStatus"] = exit.to_value();
        }
        Ok(value)
    }

    async fn handle_terminal_wait(&self, params: Value) -> AcpResult<Value> {
        let terminal_id = terminal_id_of(&params)?;
        let exit: ExitInfo = self.terminals.wait_for_exit(&terminal_id).await?;
        Ok(exit.to_value())
    }

    async fn handle_terminal_kill(&self, params: Value) -> AcpResult<Value> {
        let terminal_id = terminal_id_of(&params)?;
        self.terminals.kill(&terminal_id).await?;
        Ok(Value::Null)
    }

    async fn handle_terminal_release(&self, params: Value) -> AcpResult<Value> {
        let terminal_id = terminal_id_of(&params)?;
        self.terminals.release(&terminal_id).await?;
        Ok(Value::Null)
    }

    /// 读端结束（进程退出或管道断开）。
    async fn on_eof(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let tail = {
            let tail = lock(&self.stderr_tail);
            tail.iter().cloned().collect::<Vec<_>>().join("\n")
        };
        let message = if tail.trim().is_empty() {
            reason.to_string()
        } else {
            format!("{reason}\nAgent stderr 末尾：\n{tail}")
        };

        // 1. 所有等待中的请求一起失败，避免 prompt 永远挂着。
        self.fail_pending(&message);
        // 2. 审批等待者也一起放掉（按取消处理）。
        lock(&self.permissions).clear();
        // 3. 结束回合。
        let was_running = {
            let mut turn = lock(&self.turn);
            let running = turn.running;
            turn.running = false;
            running
        };
        // 4. 终端与进程组。
        self.terminals.shutdown().await;
        self.terminate_process();
        // 5. 事件。
        if was_running {
            self.emit(SessionEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
                usage: None,
            })
            .await;
        }
        self.emit(SessionEvent::Error {
            message,
            fatal: true,
        })
        .await;
    }

    /// 把所有等待中的请求一起失败（进程已死/会话已关时的统一出口）。
    fn fail_pending(&self, reason: &str) {
        let pending: Vec<_> = lock(&self.pending)
            .drain()
            .map(|(_, sender)| sender)
            .collect();
        for sender in pending {
            let _ = sender.send(Err(RpcErrorObject::new(INTERNAL_ERROR, reason.to_string())));
        }
    }

    /// 关闭会话（幂等）。
    async fn close(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut guard = self.writer.lock().await;
            if let Some(mut writer) = guard.take() {
                let _ = writer.close().await;
            }
        }
        self.fail_pending(reason);
        lock(&self.permissions).clear();
        lock(&self.queued).clear();
        {
            let mut turn = lock(&self.turn);
            turn.running = false;
        }
        self.terminals.shutdown().await;
        self.terminate_process();
    }

    /// 立刻杀进程组（同步，可在 Drop 里调用）。
    fn terminate_now(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.terminate_process();
        // 终端进程也一起收掉：会话没了，它们没有存在的理由。
        self.terminals.terminate_all_now();
    }

    fn terminate_process(&self) {
        if let Some(mut process) = lock(&self.process).take() {
            process.terminate_group();
        }
    }
}

// ── 读循环与 stderr ────────────────────────────────────────────────────────

async fn reader_loop(inner: Weak<Inner>, mut reader: LineReader) {
    loop {
        match reader.read_line().await {
            Ok(FrameLine::Line(line)) => {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                match RpcMessage::parse_line(&line) {
                    Ok(frame) => inner.dispatch(frame).await,
                    Err(error) => {
                        inner
                            .emit(SessionEvent::Error {
                                message: format!("收到非法 JSON-RPC 帧：{error}"),
                                fatal: false,
                            })
                            .await;
                    }
                }
            }
            Ok(FrameLine::Eof) => {
                if let Some(inner) = inner.upgrade() {
                    inner.on_eof("Agent 关闭了 stdout（进程已退出）").await;
                }
                return;
            }
            Err(error) => {
                if let Some(inner) = inner.upgrade() {
                    inner.on_eof(&format!("读取 Agent 输出失败：{error}")).await;
                }
                return;
            }
        }
    }
}

async fn drain_stderr(inner: Arc<Inner>, stderr: tokio::process::ChildStderr, limit: usize) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut tail = lock(&inner.stderr_tail);
        tail.push_back(line);
        while tail.len() > limit.max(1) {
            tail.pop_front();
        }
    }
}

// ── 辅助函数 ───────────────────────────────────────────────────────────────

fn prepare_session_directory(config: &SessionConfig) -> AcpResult<(PathBuf, PathBuf)> {
    let session_id = generate_session_id();
    let session_dir = config.config_dir.join("sessions").join(&session_id);
    std::fs::create_dir_all(&session_dir).map_err(|error| AcpError::Config {
        detail: format!("无法创建会话目录 `{}`：{error}", session_dir.display()),
    })?;
    let cwd = if config.isolate_session_dir {
        session_dir.clone()
    } else {
        config.cwd.clone()
    };
    Ok((cwd, session_dir))
}

/// 生成会话目录名（不引入 uuid 依赖：时间 + 计数器已经足够避免碰撞）。
fn generate_session_id() -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("sess-{millis:x}-{counter:x}")
}

fn terminal_id_of(params: &Value) -> AcpResult<String> {
    params
        .get("terminalId")
        .or_else(|| params.get("terminal_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AcpError::protocol("终端反向请求缺少 `terminalId`"))
}

fn static_operation(method: &str) -> &'static str {
    match method {
        "initialize" => "initialize 握手",
        "session/new" => "session/new",
        "session/load" => "session/load",
        "session/fork" => "session/fork",
        "session/prompt" => "session/prompt",
        "session/set_model" => "session/set_model",
        "session/set_mode" => "session/set_mode",
        _ => "Agent 响应",
    }
}

fn map_rpc_error(method: &str, error: RpcErrorObject) -> AcpError {
    if error.is_method_not_found() {
        return AcpError::MethodNotFound {
            method: method.to_string(),
        };
    }
    AcpError::Rpc {
        method: method.to_string(),
        code: error.code,
        message: error.message,
        data: error.data,
    }
}

/// `line`（1-based）+ `limit` 行切片。
fn slice_lines(content: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_string();
    }
    let start = line.unwrap_or(1).max(1);
    let skip = usize::try_from(start - 1).unwrap_or(0);
    let take = limit
        .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX))
        .unwrap_or(usize::MAX);
    content
        .lines()
        .skip(skip)
        .take(take)
        .collect::<Vec<_>>()
        .join("\n")
}
