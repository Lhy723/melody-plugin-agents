//! Agent 接入层的统一错误类型。
//!
//! 这一层同时面对三个不可信来源：Agent 子进程写出来的字节、Agent 通过反向请求
//! 要求我们读写的路径、以及用户在注册表里填的命令行。所以每个错误变体都要能
//! 回答三件事：**谁**（哪一步/哪个会话/哪个终端）、**期望什么**、**实际得到什么**。
//!
//! 约定：所有错误信息一律中文，且可以直接贴进 `stderr` 日志或 UI 的 `Alert`
//! 里给用户看 —— 不出现内部指针、不出现英文堆栈。

use std::path::PathBuf;

/// Agent 接入层的结果别名。
pub type AcpResult<T> = Result<T, AcpError>;

/// ACP 客户端、注册表、会话解析器共用的错误。
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    /// 本地 IO 失败（会话目录、transcript 复制、stdout/stdin 管道）。
    #[error("本地读写失败：{0}")]
    Io(#[from] std::io::Error),

    /// JSON 解析或序列化失败。
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),

    /// 帧结构合法 JSON，但不符合 JSON-RPC 2.0 / ACP 的形状要求。
    #[error("协议错误：{detail}")]
    Protocol {
        /// 人话描述（哪一帧、缺哪个字段）。
        detail: String,
    },

    /// Agent 的 stdout 已关闭（进程退出或主动断开），不会再有任何响应。
    #[error("Agent 连接已关闭")]
    TransportClosed,

    /// 等待响应超时。
    #[error("等待 {operation} 超时（{seconds} 秒）")]
    Timeout {
        /// 在等什么（`initialize` / `session/prompt` / `fork` …）。
        operation: &'static str,
        /// 超时秒数。
        seconds: u64,
    },

    /// Agent 进程已退出。
    #[error("Agent 进程已退出（退出码 {code:?}，信号 {signal:?}）")]
    ProcessExited {
        /// 退出码（正常退出时存在）。
        code: Option<i32>,
        /// 终止信号（被信号杀死时存在）。
        signal: Option<i32>,
    },

    /// 启动 Agent 子进程失败（命令不存在、没有执行权限、工作目录不存在）。
    #[error("无法启动 Agent 命令 `{command}`：{source}")]
    Spawn {
        /// 完整命令行（已脱敏环境变量）。
        command: String,
        /// 底层原因。
        source: std::io::Error,
    },

    /// Agent 返回了 JSON-RPC 错误响应。
    #[error("Agent 返回错误（{method}）：[{code}] {message}")]
    Rpc {
        /// 触发错误的请求方法名。
        method: String,
        /// JSON-RPC 错误码。
        code: i64,
        /// 错误消息。
        message: String,
        /// 附加数据（多数 Agent 会放堆栈或结构化的 `data`）。
        data: Option<serde_json::Value>,
    },

    /// Agent 不认识某个方法（用于能力探测与降级判断）。
    #[error("Agent 不支持方法 `{method}`")]
    MethodNotFound {
        /// 方法名。
        method: String,
    },

    /// 反向请求要求读写的路径不在 `MELODY_AUTHORIZED_DIRS` 白名单内。
    #[error("路径越权：`{path}` 不在已授权目录内（已授权：{dirs:?}）")]
    PathOutsideAuthorizedDirs {
        /// 原始（未规范化）路径。
        path: PathBuf,
        /// 已授权目录。
        dirs: Vec<PathBuf>,
    },

    /// 路径本身非法（为空、含 NUL、无法规范化等）。
    #[error("路径非法：`{path}`（{reason}）")]
    PathInvalid {
        /// 原始路径。
        path: PathBuf,
        /// 原因。
        reason: String,
    },

    /// 上一个回合还在运行，不能同时发第二个主回合。
    #[error("当前回合仍在运行，请等待结束或先调用 steer/cancel")]
    TurnInProgress,

    /// 需要运行中的回合，但当前空闲（例如空闲时调用 `steer`）。
    #[error("当前没有运行中的回合")]
    NotRunning,

    /// 会话已关闭（调用过 `shutdown`，或 Agent 已崩溃）。
    #[error("会话已关闭，无法继续发送请求")]
    SessionClosed,

    /// 协议或 Agent 不支持该能力。
    #[error("不支持的能力：{feature}")]
    Unsupported {
        /// 能力描述。
        feature: String,
    },

    /// 安全策略拒绝（越权写盘、禁止的终端命令等）。
    #[error("操作被安全策略拒绝：{detail}")]
    Policy {
        /// 人话描述。
        detail: String,
    },

    /// 注册表操作失败（自定义 Agent 校验不通过、id 重复等）。
    #[error("Agent 注册表错误：{detail}")]
    Registry {
        /// 人话描述。
        detail: String,
    },

    /// 会话历史解析失败（单个文件级错误；行级坏数据只会被计数，不会走到这里）。
    #[error("解析会话文件 `{source_path}` 失败：{detail}")]
    Transcript {
        /// 源文件路径。
        source_path: PathBuf,
        /// 人话描述。
        detail: String,
    },

    /// 终端反向请求失败（id 不存在、进程已退出等）。
    #[error("终端 `{terminal_id}` 操作失败：{detail}")]
    Terminal {
        /// 终端 id（由 `terminal/create` 分配）。
        terminal_id: String,
        /// 人话描述。
        detail: String,
    },

    /// 配置不完整（缺命令、缺 config_dir、环境变量非法等）。
    #[error("配置错误：{detail}")]
    Config {
        /// 人话描述。
        detail: String,
    },
}

impl AcpError {
    /// 构造一个 `Protocol` 错误（省掉到处写 `detail: ...to_string()`）。
    pub fn protocol(detail: impl Into<String>) -> Self {
        Self::Protocol {
            detail: detail.into(),
        }
    }

    /// 构造一个 `Config` 错误。
    pub fn config(detail: impl Into<String>) -> Self {
        Self::Config {
            detail: detail.into(),
        }
    }

    /// 构造一个 `Registry` 错误。
    pub fn registry(detail: impl Into<String>) -> Self {
        Self::Registry {
            detail: detail.into(),
        }
    }

    /// 构造一个 `Transcript` 错误。
    pub fn transcript(source_path: impl Into<PathBuf>, detail: impl Into<String>) -> Self {
        Self::Transcript {
            source_path: source_path.into(),
            detail: detail.into(),
        }
    }

    /// 这个错误是否意味着「会话已经不能再用」。
    ///
    /// 调用方（daemon / UI）据此决定是重试、提示重开会话，还是静默降级。
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::TransportClosed | Self::ProcessExited { .. } | Self::SessionClosed
        )
    }

    /// 这个错误是否属于「Agent 不认识这个方法」，可用于能力降级。
    pub fn is_method_not_found(&self) -> bool {
        matches!(self, Self::MethodNotFound { .. })
    }
}
