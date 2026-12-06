//! 本地桥接客户端：读 `bridge.json` → 连 `127.0.0.1` → 逐行 NDJSON。
//!
//! daemon 启动后把监听端口写进 `MELODY_CONFIG_DIR/bridge.json`
//! （[`BRIDGE_ENDPOINT_FILE`]），本模块按「读端口文件 → 建连 → 发一帧请求 →
//! 收 `Progress` / `Completed` / `Failed`」的顺序使用它。
//!
//! 设计取舍：
//! - **每次调用一条短连接**：daemon 随时可能重启，长连接只会换来重连与半死状态；
//! - **任务 id 由客户端生成**（`cli-<pid>-<序号>`）：`BridgeFrame::Progress` 的
//!   `request_id` 是可选的，只有自带任务 id 才能在第一条进度帧上把事件配回来；
//! - **错误全部带中文可执行提示**：最常见的失败是「daemon 没跑」，这条路径必须
//!   一眼看出该去 Melody Alpha 里打开智能体插件。
//!
//! 与 `agents-mcp` 的关系：两个伴生二进制各自持有一份实现（除任务 id 前缀外逐字
//! 一致）——它们必须能单独分发，不能靠互相依赖共享代码。改动本文件时请同步
//! `crates/agents-mcp/src/bridge.rs`。

use std::fs;
use std::io::{BufReader, ErrorKind};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agents_protocol::{
    BridgeEndpoint, BridgeFrame, FrameReader, FrameWriter, ProtocolError, BRIDGE_ENDPOINT_FILE,
    BRIDGE_PROTOCOL_VERSION,
};

/// 任务提交后的默认等待时长。
pub const DEFAULT_DELEGATE_TIMEOUT: Duration = Duration::from_secs(120);

/// 状态 / 取消这类一问一答的默认等待时长。
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// steer 的收集窗口：发完指令后最多看 5 秒该任务的进度。
///
/// steer 不是「再提交一个任务」，调用方要的是「指令已送达 + 当前进度」，
/// 而不是等任务跑完；5 秒足够覆盖 daemon 回显的第一批 progress 帧。
pub const DEFAULT_STEER_TIMEOUT: Duration = Duration::from_secs(5);

/// 建连超时：回环地址上 5 秒还没连上，基本可以判定 daemon 卡死。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 列任务快照的静默窗口：这么久没有新帧就认为快照结束。
///
/// 桥接协议 v1 没有「列表结束」帧（`QueryStatus` 的 `task_id` 为空只表示「全部任务」，
/// 没有规定应答的终止形式），所以只能用静默窗口收口；这一点在输出里会说明。
pub const SNAPSHOT_QUIET_WINDOW: Duration = Duration::from_millis(700);

/// 列任务快照的总时长上限。
pub const SNAPSHOT_LIMIT: Duration = Duration::from_secs(3);

/// 单次读的最小超时：`0` 会被系统解释成「非阻塞」，这里不允许出现。
const MIN_READ_TIMEOUT: Duration = Duration::from_millis(1);

/// 探活时等 daemon 回第一帧的时长。
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// 客户端生成的任务 id 前缀（`agents-mcp` 里是 `mcp`）。
const TASK_ID_PREFIX: &str = "cli";

/// 桥接调用的错误。
///
/// 每条消息都要能直接贴给用户看：说明「哪里不对」+「下一步做什么」。
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// 既没传 `--config-dir`，也没有 `MELODY_CONFIG_DIR`。
    #[error(
        "未指定配置目录：请用 --config-dir 指定，或设置 MELODY_CONFIG_DIR 环境变量\
         （daemon 的端口文件 bridge.json 在该目录下）"
    )]
    ConfigDirMissing,

    /// 端口文件不存在：daemon 没跑，或还没启动完。
    #[error("找不到桥接端口文件 {path}：daemon 未运行。请先在 Melody Alpha 中打开智能体插件")]
    EndpointMissing {
        /// 期望的端口文件路径。
        path: PathBuf,
    },

    /// 端口文件读不出来（权限、编码等）。
    #[error("桥接端口文件 {path} 读取失败：{source}")]
    EndpointRead {
        /// 端口文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        source: std::io::Error,
    },

    /// 端口文件内容非法（不是 JSON、端口为 0 等）。
    #[error(
        "桥接端口文件 {path} 内容非法：{detail}。请重启 Melody Alpha 的智能体插件以重写该文件"
    )]
    EndpointInvalid {
        /// 端口文件路径。
        path: PathBuf,
        /// 具体原因。
        detail: String,
    },

    /// 端口文件声明的协议版本与本工具不一致。
    #[error(
        "桥接协议版本不兼容：daemon 为 v{got}，本工具支持 v{expected}。\
         请升级 Melody Alpha 与本插件到同一版本"
    )]
    ProtocolMismatch {
        /// daemon 声明的版本。
        got: u32,
        /// 本工具支持的版本。
        expected: u32,
    },

    /// `--endpoint` 不是回环地址，或格式不对。
    #[error("`--endpoint` 只接受回环地址（127.0.0.1:PORT 或 localhost:PORT），收到 `{value}`")]
    EndpointNotLoopback {
        /// 原始输入。
        value: String,
    },

    /// 端口拒绝连接（daemon 已退出但端口文件还在）。
    #[error("daemon 未运行：连接 {addr} 失败（{source}）。请先在 Melody Alpha 中打开智能体插件")]
    Connect {
        /// 目标地址。
        addr: String,
        /// 底层 IO 错误。
        source: std::io::Error,
    },

    /// 一次性请求（状态 / 取消）等不到应答。
    #[error("daemon 在 {seconds} 秒内没有应答")]
    ReplyTimeout {
        /// 等待秒数。
        seconds: u64,
    },

    /// 任务在超时前没有结束。
    #[error(
        "任务 {task_id} 在 {seconds} 秒内没有完成\
         （可稍后用 `status {task_id}` 查询，或调大 --timeout）"
    )]
    TaskTimeout {
        /// 任务 id。
        task_id: String,
        /// 等待秒数。
        seconds: u64,
    },

    /// 连接在任务结束前被对端关闭。
    #[error("与 daemon 的连接被关闭（未收到任务结果）")]
    ConnectionClosed,

    /// 提示词为空。
    #[error("提示词不能为空")]
    EmptyPrompt,

    /// steer 文本为空。
    #[error("steer 指令文本不能为空")]
    EmptySteerText,

    /// 协议层错误（坏帧、超长行、写入失败等）。
    #[error("桥接帧错误：{0}")]
    Protocol(#[from] ProtocolError),
}

impl BridgeError {
    /// 是否属于「daemon 不可用」这一类（CLI 用退出码 3 表达）。
    pub fn is_daemon_unavailable(&self) -> bool {
        matches!(
            self,
            Self::EndpointMissing { .. }
                | Self::EndpointRead { .. }
                | Self::EndpointInvalid { .. }
                | Self::ProtocolMismatch { .. }
                | Self::Connect { .. }
        )
    }
}

/// 桥接配置：端口文件所在目录，或直接用 `--endpoint` 覆盖。
#[derive(Debug, Clone, Default)]
pub struct BridgeConfig {
    /// 覆盖 `MELODY_CONFIG_DIR`。
    pub config_dir: Option<PathBuf>,
    /// 直接指定 `HOST:PORT`（只接受回环地址），跳过 `bridge.json`。
    pub endpoint: Option<String>,
}

impl BridgeConfig {
    /// 从环境变量取默认值（`MELODY_CONFIG_DIR`）。
    pub fn from_env() -> Self {
        Self {
            config_dir: default_config_dir(),
            endpoint: None,
        }
    }

    /// 解析出真正的连接目标。
    pub fn resolve(&self) -> Result<ResolvedEndpoint, BridgeError> {
        if let Some(raw) = self.endpoint.as_deref() {
            let addr = parse_loopback_endpoint(raw)?;
            return Ok(ResolvedEndpoint {
                addr,
                protocol: None,
                pid: None,
                source: format!("--endpoint `{raw}`"),
            });
        }
        let path = self.endpoint_file()?;
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(BridgeError::EndpointMissing { path });
            }
            Err(source) => return Err(BridgeError::EndpointRead { path, source }),
        };
        let endpoint =
            BridgeEndpoint::from_json(&text).map_err(|error| BridgeError::EndpointInvalid {
                path: path.clone(),
                detail: error.to_string(),
            })?;
        if !endpoint.is_compatible() {
            return Err(BridgeError::ProtocolMismatch {
                got: endpoint.protocol,
                expected: BRIDGE_PROTOCOL_VERSION,
            });
        }
        let addr = endpoint.address().parse::<SocketAddr>().map_err(|error| {
            BridgeError::EndpointInvalid {
                path: path.clone(),
                detail: format!("监听地址不合法：{error}"),
            }
        })?;
        Ok(ResolvedEndpoint {
            addr,
            protocol: Some(endpoint.protocol),
            pid: Some(endpoint.pid),
            source: path.display().to_string(),
        })
    }

    /// 端口文件路径（只拼路径，不读文件）。
    pub fn endpoint_file(&self) -> Result<PathBuf, BridgeError> {
        let config_dir = self
            .config_dir
            .clone()
            .or_else(default_config_dir)
            .ok_or(BridgeError::ConfigDirMissing)?;
        Ok(config_dir.join(BRIDGE_ENDPOINT_FILE))
    }
}

/// 解析后的连接目标。
#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    /// 实际连接的回环地址。
    pub addr: SocketAddr,
    /// 端口文件声明的协议版本（`--endpoint` 覆盖时为 `None`）。
    pub protocol: Option<u32>,
    /// daemon 进程 id（`--endpoint` 覆盖时为 `None`）。
    pub pid: Option<u32>,
    /// 来源描述（端口文件路径或 `--endpoint`），用于诊断信息。
    pub source: String,
}

/// 默认配置目录：宿主注入的 `MELODY_CONFIG_DIR`。
pub fn default_config_dir() -> Option<PathBuf> {
    std::env::var_os("MELODY_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 提交任务时的可选覆盖项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelegateRequest {
    /// 任务提示词。
    pub prompt: String,
    /// 目标 Agent 预设 id。
    pub agent: Option<String>,
    /// 工作区根目录。
    pub workspace: Option<String>,
    /// 覆盖默认模型。
    pub model: Option<String>,
    /// 父任务 id（CLI 直接发起的任务没有父任务，恒为 `None`）。
    pub parent_task_id: Option<String>,
}

/// 一条进度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressLine {
    /// 任务 id（daemon 回显；自定义 id 时与提交时一致）。
    pub task_id: String,
    /// 百分比（0..=100，可能缺省）。
    pub percent: Option<u8>,
    /// 进度描述。
    pub message: Option<String>,
}

/// 任务终态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 成功结束。
    Completed {
        /// 结果摘要。
        summary: Option<String>,
        /// 落库的会话 id。
        session_id: Option<String>,
    },
    /// 失败结束。
    Failed {
        /// 失败原因。
        error: String,
    },
}

/// 一次任务提交的完整结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskReport {
    /// 任务 id。
    pub task_id: String,
    /// 按时间顺序收到的进度。
    pub progress: Vec<ProgressLine>,
    /// 终态。
    pub outcome: Outcome,
    /// 从提交到结束的耗时。
    pub elapsed: Duration,
}

/// 一次 steer 的结果。
///
/// `outcome` 为 `None` 表示「指令已送达，但 5 秒窗口内任务还没结束」——这是正常
/// 结果，不是错误：steer 的意义在于把指令插进运行中的回合，而不是等它跑完。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerReport {
    /// 目标任务 id。
    pub task_id: String,
    /// 发送的指令文本（回显给调用方确认）。
    pub text: String,
    /// 窗口内收到的进度。
    pub progress: Vec<ProgressLine>,
    /// 窗口内收到的终态（没有就是仍在运行）。
    pub outcome: Option<Outcome>,
    /// 实际等待时长。
    pub waited: Duration,
}

/// 状态查询的一条结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// 任务 id。
    pub task_id: String,
    /// 最近一次进度百分比。
    pub percent: Option<u8>,
    /// 最近一条进度描述。
    pub message: Option<String>,
    /// 终态；`None` 表示仍在运行。
    pub outcome: Option<Outcome>,
}

/// 取消请求的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelReport {
    /// 任务 id。
    pub task_id: String,
    /// daemon 回的确认帧（可能没有：协议不要求取消必须有应答）。
    pub acknowledgement: Option<StatusReport>,
}

/// 桥接端点信息（排查「daemon 未运行」时用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeInfo {
    /// 监听地址。
    pub address: String,
    /// 协议版本（`--endpoint` 覆盖时为 `None`）。
    pub protocol: Option<u32>,
    /// daemon 进程 id（`--endpoint` 覆盖时为 `None`）。
    pub pid: Option<u32>,
    /// 连接后 500 毫秒内 daemon 是否回了一帧。
    pub responded: bool,
}

/// 任务后端：生产实现走本地桥接；测试实现直接回放脚本。
///
/// 把「怎么连 daemon」抽成 trait，MCP 协议层就能在没有任何 socket 的情况下单测
/// 成功 / 失败 / 进度截断这些分支。
pub trait TaskBackend {
    /// 提交任务并阻塞到终态；每条进度都会回调 `on_progress`。
    fn delegate(
        &self,
        request: DelegateRequest,
        timeout: Duration,
        on_progress: &mut dyn FnMut(&ProgressLine),
    ) -> Result<TaskReport, BridgeError>;

    /// 查询状态：`task_id` 为 `None` 时返回当前任务快照。
    fn status(
        &self,
        task_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<StatusReport>, BridgeError>;

    /// 取消任务。
    fn cancel(&self, task_id: &str, timeout: Duration) -> Result<CancelReport, BridgeError>;

    /// 给运行中的任务追加指令，并在窗口内收集该任务的进度/终态。
    fn steer(
        &self,
        task_id: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<SteerReport, BridgeError>;

    /// 探测桥接端点。
    fn describe(&self) -> Result<BridgeInfo, BridgeError>;
}

/// 真实实现：按 [`BridgeConfig`] 连 daemon。
#[derive(Debug, Clone, Default)]
pub struct SocketBackend {
    config: BridgeConfig,
}

impl SocketBackend {
    /// 用给定配置构造。
    pub fn new(config: BridgeConfig) -> Self {
        Self { config }
    }
}

impl TaskBackend for SocketBackend {
    fn delegate(
        &self,
        request: DelegateRequest,
        timeout: Duration,
        on_progress: &mut dyn FnMut(&ProgressLine),
    ) -> Result<TaskReport, BridgeError> {
        if request.prompt.trim().is_empty() {
            return Err(BridgeError::EmptyPrompt);
        }
        let endpoint = self.config.resolve()?;
        let mut connection = Connection::open(&endpoint)?;
        let request_id = connection.request_id();
        let requested_task_id = next_task_id();
        connection.send(&BridgeFrame::SubmitTask {
            request_id,
            task_id: Some(requested_task_id.clone()),
            prompt: request.prompt,
            agent: request.agent,
            workspace: request.workspace,
            model: request.model,
            parent_task_id: request.parent_task_id,
        })?;

        let deadline = Deadline::new(timeout);
        let mut progress: Vec<ProgressLine> = Vec::new();
        let mut task_id = requested_task_id.clone();
        loop {
            let Some(remaining) = deadline.remaining() else {
                return Err(BridgeError::TaskTimeout {
                    task_id,
                    seconds: deadline.seconds(),
                });
            };
            match connection.recv(remaining)? {
                Recv::Frame(frame) => {
                    if !belongs_to(&frame, &requested_task_id, request_id) {
                        continue;
                    }
                    if let Some(actual) = frame.task_id() {
                        task_id = actual.to_string();
                    }
                    match frame {
                        BridgeFrame::Progress {
                            percent, message, ..
                        } => {
                            let line = ProgressLine {
                                task_id: task_id.clone(),
                                percent,
                                message,
                            };
                            on_progress(&line);
                            progress.push(line);
                        }
                        BridgeFrame::Completed {
                            summary,
                            session_id,
                            ..
                        } => {
                            return Ok(TaskReport {
                                task_id,
                                progress,
                                outcome: Outcome::Completed {
                                    summary,
                                    session_id,
                                },
                                elapsed: deadline.elapsed(),
                            });
                        }
                        BridgeFrame::Failed { error, .. } => {
                            return Ok(TaskReport {
                                task_id,
                                progress,
                                outcome: Outcome::Failed { error },
                                elapsed: deadline.elapsed(),
                            });
                        }
                        _ => {}
                    }
                }
                Recv::Timeout => {
                    return Err(BridgeError::TaskTimeout {
                        task_id,
                        seconds: deadline.seconds(),
                    });
                }
                Recv::Closed => return Err(BridgeError::ConnectionClosed),
            }
        }
    }

    fn status(
        &self,
        task_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<StatusReport>, BridgeError> {
        let endpoint = self.config.resolve()?;
        let mut connection = Connection::open(&endpoint)?;
        let request_id = connection.request_id();
        connection.send(&BridgeFrame::QueryStatus {
            request_id,
            task_id: task_id.map(str::to_string),
        })?;

        match task_id {
            // 指定任务：等到该任务的第一条帧就够了（progress/completed/failed 都是状态）。
            Some(target) => {
                let deadline = Deadline::new(timeout);
                loop {
                    let Some(remaining) = deadline.remaining() else {
                        return Err(BridgeError::ReplyTimeout {
                            seconds: deadline.seconds(),
                        });
                    };
                    match connection.recv(remaining)? {
                        Recv::Frame(frame) => {
                            if frame.task_id() != Some(target) {
                                continue;
                            }
                            let mut entries = Vec::new();
                            merge_snapshot(&mut entries, &frame);
                            return Ok(entries);
                        }
                        Recv::Timeout => {
                            return Err(BridgeError::ReplyTimeout {
                                seconds: deadline.seconds(),
                            });
                        }
                        Recv::Closed => return Err(BridgeError::ConnectionClosed),
                    }
                }
            }
            // 全部任务：协议没有终止帧，按静默窗口收口。
            None => {
                let deadline = Deadline::new(timeout.min(SNAPSHOT_LIMIT));
                let mut entries = Vec::new();
                while let Some(remaining) = deadline.remaining() {
                    match connection.recv(remaining.min(SNAPSHOT_QUIET_WINDOW))? {
                        Recv::Frame(frame) => merge_snapshot(&mut entries, &frame),
                        Recv::Timeout | Recv::Closed => break,
                    }
                }
                Ok(entries)
            }
        }
    }

    fn cancel(&self, task_id: &str, timeout: Duration) -> Result<CancelReport, BridgeError> {
        let endpoint = self.config.resolve()?;
        let mut connection = Connection::open(&endpoint)?;
        let request_id = connection.request_id();
        connection.send(&BridgeFrame::cancel(request_id, task_id))?;

        let deadline = Deadline::new(timeout);
        let acknowledgement = loop {
            let Some(remaining) = deadline.remaining() else {
                break None;
            };
            match connection.recv(remaining)? {
                Recv::Frame(frame) => {
                    if frame.task_id() != Some(task_id) {
                        continue;
                    }
                    let mut entries = Vec::new();
                    merge_snapshot(&mut entries, &frame);
                    break entries.pop();
                }
                Recv::Timeout | Recv::Closed => break None,
            }
        };
        Ok(CancelReport {
            task_id: task_id.to_string(),
            acknowledgement,
        })
    }

    fn steer(
        &self,
        task_id: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<SteerReport, BridgeError> {
        if text.trim().is_empty() {
            return Err(BridgeError::EmptySteerText);
        }
        let endpoint = self.config.resolve()?;
        let mut connection = Connection::open(&endpoint)?;
        let request_id = connection.request_id();
        connection.send(&BridgeFrame::SteerTask {
            request_id,
            task_id: task_id.to_string(),
            text: text.to_string(),
        })?;

        let deadline = Deadline::new(timeout);
        let mut progress: Vec<ProgressLine> = Vec::new();
        while let Some(remaining) = deadline.remaining() {
            match connection.recv(remaining)? {
                Recv::Frame(frame) => {
                    // 只认目标任务：同一条连接上可能混着 daemon 的其它广播。
                    if frame.task_id() != Some(task_id) {
                        continue;
                    }
                    match frame {
                        BridgeFrame::Progress {
                            percent, message, ..
                        } => progress.push(ProgressLine {
                            task_id: task_id.to_string(),
                            percent,
                            message,
                        }),
                        BridgeFrame::Completed {
                            summary,
                            session_id,
                            ..
                        } => {
                            return Ok(SteerReport {
                                task_id: task_id.to_string(),
                                text: text.to_string(),
                                progress,
                                outcome: Some(Outcome::Completed {
                                    summary,
                                    session_id,
                                }),
                                waited: deadline.elapsed(),
                            });
                        }
                        BridgeFrame::Failed { error, .. } => {
                            return Ok(SteerReport {
                                task_id: task_id.to_string(),
                                text: text.to_string(),
                                progress,
                                outcome: Some(Outcome::Failed { error }),
                                waited: deadline.elapsed(),
                            });
                        }
                        _ => {}
                    }
                }
                Recv::Timeout => break,
                Recv::Closed => return Err(BridgeError::ConnectionClosed),
            }
        }
        Ok(SteerReport {
            task_id: task_id.to_string(),
            text: text.to_string(),
            progress,
            outcome: None,
            waited: deadline.elapsed(),
        })
    }

    fn describe(&self) -> Result<BridgeInfo, BridgeError> {
        let endpoint = self.config.resolve()?;
        let mut connection = Connection::open(&endpoint)?;
        let request_id = connection.request_id();
        connection.send(&BridgeFrame::QueryStatus {
            request_id,
            task_id: None,
        })?;
        // 探活只关心「端口后面是不是我们的 daemon」，收不到帧也算连接成功。
        let responded = match Deadline::new(PROBE_TIMEOUT).remaining() {
            Some(remaining) => matches!(connection.recv(remaining), Ok(Recv::Frame(_))),
            None => false,
        };
        Ok(BridgeInfo {
            address: endpoint.addr.to_string(),
            protocol: endpoint.protocol,
            pid: endpoint.pid,
            responded,
        })
    }
}

/// 一次读的结果。
enum Recv {
    /// 收到一帧。
    Frame(BridgeFrame),
    /// 读超时（对端还活着，只是没说话）。
    Timeout,
    /// 对端关闭了连接。
    Closed,
}

/// 一条已建立的桥接连接。
///
/// `writer` / `reader` 各管一个方向；读超时直接设在读取端自身上（见 [`Connection::recv`]）。
struct Connection {
    writer: FrameWriter<TcpStream>,
    reader: FrameReader<BufReader<TcpStream>>,
    next_request: u64,
}

impl Connection {
    fn open(endpoint: &ResolvedEndpoint) -> Result<Self, BridgeError> {
        let connect_error = |source: std::io::Error| BridgeError::Connect {
            addr: endpoint.addr.to_string(),
            source,
        };
        let stream =
            TcpStream::connect_timeout(&endpoint.addr, CONNECT_TIMEOUT).map_err(connect_error)?;
        // 帧都是小包，关掉 Nagle 让进度即时到达。
        let _ = stream.set_nodelay(true);
        let read_half = stream.try_clone().map_err(connect_error)?;
        Ok(Self {
            writer: FrameWriter::new(stream),
            reader: FrameReader::new(BufReader::new(read_half)),
            next_request: 1,
        })
    }

    fn request_id(&mut self) -> u64 {
        let id = self.next_request;
        self.next_request = self.next_request.saturating_add(1);
        id
    }

    fn send(&mut self, frame: &BridgeFrame) -> Result<(), BridgeError> {
        self.writer.write_bridge(frame)?;
        Ok(())
    }

    fn recv(&mut self, wait: Duration) -> Result<Recv, BridgeError> {
        // `Duration::ZERO` 在部分平台表示「非阻塞」，这里抬到 1 毫秒。
        let wait = wait.max(MIN_READ_TIMEOUT);
        // 必须设在读取端的那一个句柄上：Windows 的 `try_clone` 副本不共享
        // `SO_RCVTIMEO`，设在别的句柄上读端照样会一直阻塞。
        self.reader
            .get_ref()
            .get_ref()
            .set_read_timeout(Some(wait))
            .map_err(ProtocolError::Io)?;
        match self.reader.read_bridge_frame() {
            Ok(Some(frame)) => Ok(Recv::Frame(frame)),
            Ok(None) => Ok(Recv::Closed),
            Err(ProtocolError::Io(error)) if is_timeout(&error) => Ok(Recv::Timeout),
            Err(error) => Err(error.into()),
        }
    }
}

/// 是否是「读超时」这一类 IO 错误（不同平台报的 kind 不同）。
fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// 单调截止时间。
struct Deadline {
    start: Instant,
    total: Duration,
}

impl Deadline {
    fn new(total: Duration) -> Self {
        Self {
            start: Instant::now(),
            total: total.max(MIN_READ_TIMEOUT),
        }
    }

    /// 剩余预算；`None` 表示已到期。
    fn remaining(&self) -> Option<Duration> {
        let elapsed = self.start.elapsed();
        if elapsed >= self.total {
            None
        } else {
            Some(self.total - elapsed)
        }
    }

    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn seconds(&self) -> u64 {
        self.total.as_secs().max(1)
    }
}

/// 这一帧是否属于我们提交的那个任务。
///
/// 任务 id 由客户端生成，正常情况按 id 就能配上；`request_id` 也接受，是为了兼容
/// 「daemon 自己换了个任务 id 但在事件里回传 request_id」的实现。
fn belongs_to(frame: &BridgeFrame, task_id: &str, request_id: u64) -> bool {
    match frame {
        BridgeFrame::Progress {
            task_id: id,
            request_id: rid,
            ..
        }
        | BridgeFrame::Completed {
            task_id: id,
            request_id: rid,
            ..
        }
        | BridgeFrame::Failed {
            task_id: id,
            request_id: rid,
            ..
        } => id == task_id || *rid == Some(request_id),
        _ => false,
    }
}

/// 把一帧合并进任务快照（同一任务后到的帧覆盖先到的）。
fn merge_snapshot(entries: &mut Vec<StatusReport>, frame: &BridgeFrame) {
    let Some(task_id) = frame.task_id().map(str::to_string) else {
        return;
    };
    let update = match frame {
        BridgeFrame::Progress {
            percent, message, ..
        } => SnapshotUpdate {
            percent: *percent,
            message: message.clone(),
            outcome: None,
        },
        BridgeFrame::Completed {
            summary,
            session_id,
            ..
        } => SnapshotUpdate {
            percent: Some(100),
            message: None,
            outcome: Some(Outcome::Completed {
                summary: summary.clone(),
                session_id: session_id.clone(),
            }),
        },
        BridgeFrame::Failed { error, .. } => SnapshotUpdate {
            percent: None,
            message: None,
            outcome: Some(Outcome::Failed {
                error: error.clone(),
            }),
        },
        _ => return,
    };
    match entries.iter_mut().find(|entry| entry.task_id == task_id) {
        Some(entry) => {
            if update.percent.is_some() {
                entry.percent = update.percent;
            }
            if update.message.is_some() {
                entry.message = update.message;
            }
            if update.outcome.is_some() {
                entry.outcome = update.outcome;
            }
        }
        None => entries.push(StatusReport {
            task_id,
            percent: update.percent,
            message: update.message,
            outcome: update.outcome,
        }),
    }
}

/// 快照合并的中间量。
struct SnapshotUpdate {
    percent: Option<u8>,
    message: Option<String>,
    outcome: Option<Outcome>,
}

/// 生成一个客户端任务 id（`cli-<pid>-<序号>`）。
fn next_task_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{TASK_ID_PREFIX}-{}-{sequence}", std::process::id())
}

/// 解析 `HOST:PORT` 形式的 `--endpoint`，只接受回环地址。
fn parse_loopback_endpoint(raw: &str) -> Result<SocketAddr, BridgeError> {
    let trimmed = raw.trim();
    let invalid = || BridgeError::EndpointNotLoopback {
        value: raw.to_string(),
    };
    let (host, port) = trimmed.rsplit_once(':').ok_or_else(invalid)?;
    if host != "127.0.0.1" && host != "localhost" {
        return Err(invalid());
    }
    let port: u16 = port.parse().map_err(|_| invalid())?;
    if port == 0 {
        return Err(invalid());
    }
    Ok(SocketAddr::from(([127, 0, 0, 1], port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_endpoint_parsing() {
        assert_eq!(
            parse_loopback_endpoint("127.0.0.1:8790")
                .map(|addr| addr.to_string())
                .ok(),
            Some("127.0.0.1:8790".to_string())
        );
        // localhost 一律落到 127.0.0.1：daemon 只监听 IPv4 回环。
        assert_eq!(
            parse_loopback_endpoint("localhost:8790")
                .map(|addr| addr.to_string())
                .ok(),
            Some("127.0.0.1:8790".to_string())
        );
        for broken in [
            "0.0.0.0:8790",
            "192.168.1.5:8790",
            "127.0.0.1",
            "127.0.0.1:0",
            "127.0.0.1:abc",
            ":8790",
        ] {
            assert!(
                matches!(
                    parse_loopback_endpoint(broken),
                    Err(BridgeError::EndpointNotLoopback { .. })
                ),
                "`{broken}` 必须被拒绝"
            );
        }
    }

    #[test]
    fn config_dir_missing_is_reported() {
        let config = BridgeConfig {
            config_dir: None,
            endpoint: None,
        };
        // 只有当环境里确实没有 MELODY_CONFIG_DIR 时这条才有意义。
        if default_config_dir().is_none() {
            assert!(matches!(
                config.endpoint_file(),
                Err(BridgeError::ConfigDirMissing)
            ));
        }
        // 显式指定目录时一定能拼出路径。
        let config = BridgeConfig {
            config_dir: Some(PathBuf::from("/tmp/melody-agents-test")),
            endpoint: None,
        };
        assert_eq!(
            config
                .endpoint_file()
                .map(|path| path.ends_with(BRIDGE_ENDPOINT_FILE))
                .ok(),
            Some(true)
        );
    }

    #[test]
    fn task_ids_are_unique_and_prefixed() {
        let first = next_task_id();
        let second = next_task_id();
        assert_ne!(first, second);
        assert!(first.starts_with("cli-"), "任务 id 必须带前缀：{first}");
        assert!(second.starts_with("cli-"), "任务 id 必须带前缀：{second}");
    }

    #[test]
    fn belongs_to_matches_task_id_or_request_id() {
        let by_task = BridgeFrame::progress("cli-1-1", 10, "开始");
        assert!(belongs_to(&by_task, "cli-1-1", 7));

        let mut by_request = BridgeFrame::progress("daemon-side-id", 10, "开始");
        if let BridgeFrame::Progress { request_id, .. } = &mut by_request {
            *request_id = Some(7);
        }
        assert!(belongs_to(&by_request, "cli-1-1", 7));

        let stranger = BridgeFrame::progress("other-task", 10, "别人的进度");
        assert!(!belongs_to(&stranger, "cli-1-1", 7));
    }

    #[test]
    fn snapshot_merges_frames_of_the_same_task() {
        let mut entries = Vec::new();
        merge_snapshot(
            &mut entries,
            &BridgeFrame::progress("task-1", 30, "读取文件"),
        );
        merge_snapshot(&mut entries, &BridgeFrame::progress("task-2", 10, "分析"));
        merge_snapshot(&mut entries, &BridgeFrame::progress("task-1", 70, "写补丁"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].percent, Some(70));
        assert_eq!(entries[0].message.as_deref(), Some("写补丁"));

        merge_snapshot(&mut entries, &BridgeFrame::completed("task-1", "完成"));
        assert!(matches!(
            entries[0].outcome,
            Some(Outcome::Completed { .. })
        ));
        assert_eq!(entries[0].percent, Some(100));
    }

    // ── steer（真实回环连接）──────────────────────────────────────────────

    use std::io::{BufRead, Write as _};
    use std::sync::{Arc, Mutex};

    /// 假 daemon 的句柄：监听地址、收到的帧、线程句柄。
    type DaemonHandle = (
        String,
        Arc<Mutex<Vec<BridgeFrame>>>,
        std::thread::JoinHandle<()>,
    );

    /// 起一个只收一帧、然后按脚本回帧的假 daemon。
    fn start_daemon<F>(script: F) -> Result<DaemonHandle, std::io::Error>
    where
        F: FnOnce(&mut std::net::TcpStream, &BridgeFrame) + Send + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let seen: Arc<Mutex<Vec<BridgeFrame>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                eprintln!("[fake-daemon] accept 失败");
                return;
            };
            let Ok(read_half) = stream.try_clone() else {
                eprintln!("[fake-daemon] try_clone 失败，立刻关闭连接");
                return;
            };
            let mut reader = std::io::BufReader::new(read_half);
            let mut line = String::new();
            match reader.read_line(&mut line) {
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
            let Ok(frame) = BridgeFrame::decode(&line) else {
                eprintln!("[fake-daemon] 请求解码失败：{line:?}");
                return;
            };
            if let Ok(mut guard) = captured.lock() {
                guard.push(frame.clone());
            }
            script(&mut stream, &frame);
        });
        Ok((address.to_string(), seen, handle))
    }

    /// 往连接里写一帧。
    fn write_frame(stream: &mut std::net::TcpStream, frame: &BridgeFrame) -> std::io::Result<()> {
        let mut line = frame
            .encode()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        stream.flush()
    }

    fn endpoint_config(address: &str) -> BridgeConfig {
        BridgeConfig {
            config_dir: None,
            endpoint: Some(address.to_string()),
        }
    }

    #[test]
    fn steer_sends_frame_and_collects_until_completion() -> Result<(), Box<dyn std::error::Error>> {
        let (address, seen, handle) = start_daemon(|stream, frame| {
            let task_id = frame.task_id().unwrap_or_default().to_string();
            let _ = write_frame(stream, &BridgeFrame::progress(&task_id, 42, "已读文件"));
            let _ = write_frame(
                stream,
                &BridgeFrame::completed(&task_id, "按 steer 补了测试"),
            );
        })?;
        let backend = SocketBackend::new(endpoint_config(&address));
        let report = backend.steer("task-1", "补一个测试", Duration::from_secs(2))?;
        let _ = handle.join();

        let frames = seen.lock().map_err(|_| "锁中毒")?.clone();
        assert_eq!(frames.len(), 1, "daemon 应当只收到一帧 steer");
        match &frames[0] {
            BridgeFrame::SteerTask {
                request_id,
                task_id,
                text,
            } => {
                assert_eq!(*request_id, 1, "第一条请求的 request_id 从 1 开始");
                assert_eq!(task_id, "task-1");
                assert_eq!(text, "补一个测试");
            }
            other => return Err(format!("期望 steer_task，实际 {other:?}").into()),
        }

        assert_eq!(report.task_id, "task-1");
        assert_eq!(report.progress.len(), 1);
        assert_eq!(report.progress[0].percent, Some(42));
        assert!(matches!(
            report.outcome,
            Some(Outcome::Completed { ref summary, .. }) if summary.as_deref() == Some("按 steer 补了测试")
        ));
        Ok(())
    }

    #[test]
    fn steer_times_out_but_reports_the_running_task() -> Result<(), Box<dyn std::error::Error>> {
        // 连接必须一直开着：客户端 100ms 超时后应返回「仍在运行」，而不是断连错误。
        let (address, _seen, handle) = start_daemon(|_stream, _frame| {
            std::thread::sleep(Duration::from_millis(400));
        })?;
        let backend = SocketBackend::new(endpoint_config(&address));
        let report = backend.steer("task-9", "继续", Duration::from_millis(100))?;
        let _ = handle.join();
        assert_eq!(report.task_id, "task-9");
        assert!(report.outcome.is_none(), "超时窗口内没有终态");
        assert!(report.progress.is_empty());
        assert!(report.waited >= Duration::from_millis(90));
        Ok(())
    }

    #[test]
    fn steer_reports_unknown_task_as_failed_outcome() -> Result<(), Box<dyn std::error::Error>> {
        let (address, _seen, handle) = start_daemon(|stream, frame| {
            let task_id = frame.task_id().unwrap_or_default().to_string();
            let _ = write_frame(
                stream,
                &BridgeFrame::failed(&task_id, "没有找到任务，可能已经结束"),
            );
        })?;
        let backend = SocketBackend::new(endpoint_config(&address));
        let report = backend.steer("missing", "继续", Duration::from_secs(2))?;
        let _ = handle.join();
        assert!(matches!(
            report.outcome,
            Some(Outcome::Failed { ref error }) if error.contains("没有找到任务")
        ));
        Ok(())
    }

    #[test]
    fn steer_rejects_blank_text_before_connecting() {
        let backend = SocketBackend::default();
        assert!(matches!(
            backend.steer("task-1", "   ", Duration::from_secs(1)),
            Err(BridgeError::EmptySteerText)
        ));
    }
}
