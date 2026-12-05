//! 运行时统一错误类型。
//!
//! 所有模块对外只抛 [`RuntimeError`]：daemon 拿到它就能直接转成 `PluginFrame::error`
//! 的中文消息，不需要逐个模块匹配各自的错误枚举。消息一律中文，且必须能被人读懂
//! （例如「Cron 表达式非法」要带上原表达式与段数）。

/// 运行时统一结果类型。
pub type RuntimeResult<T> = Result<T, RuntimeError>;

/// 运行时层统一错误。
///
/// 变体划分的原则是「调用方要不要用不同方式处理」：文件/JSON/协议这类通用错误
/// 直接 `From` 转换；业务错误带上足够定位的上下文（路径、ID、原始表达式）。
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// 文件系统或进程 IO 失败。
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    /// JSON 编解码失败。
    #[error("JSON 错误：{0}")]
    Json(#[from] serde_json::Error),

    /// 宿主协议帧错误（透传 `agents-protocol` 的分类）。
    #[error("协议错误：{0}")]
    Protocol(#[from] agents_protocol::ProtocolError),

    /// 终端（PTY）相关失败。
    #[error("终端错误：{0}")]
    Pty(String),

    /// 待办队列状态机违规。
    #[error("待办状态错误：{0}")]
    Todo(String),

    /// Cron 表达式或调度失败。
    #[error("Cron 错误：{0}")]
    Cron(String),

    /// Skills 索引/扫描/安装失败。
    #[error("技能错误：{0}")]
    Skill(String),

    /// MCP 配置或探测失败。
    #[error("MCP 错误：{0}")]
    Mcp(String),

    /// HTTP 传输失败（DNS、连接、超时、状态码异常等）。
    #[error("HTTP 错误：{0}")]
    Http(String),

    /// 浏览器调试协议（CDP）失败：连接、命令超时、响应错误、截图解码等。
    #[error("浏览器调试错误：{0}")]
    Cdp(String),

    /// 本地服务未启用或未运行。
    #[error("本地服务错误：{0}")]
    Server(String),

    /// 能力未开启（Computer Use 开关、可选服务等）。
    #[error("能力未开启：{0}")]
    CapabilityDisabled(String),

    /// 备份/恢复失败。
    #[error("备份错误：{0}")]
    Backup(String),

    /// 压缩包读写失败。
    #[error("压缩包错误：{0}")]
    Zip(#[from] zip::result::ZipError),

    /// 路径非法（越界、非空目录、命名不合法等）。
    #[error("路径非法：{0}")]
    InvalidPath(String),

    /// 明确不支持的操作（例如对 URL 型 MCP 服务器做 stdio 探测）。
    #[error("不支持的操作：{0}")]
    Unsupported(String),
}

impl RuntimeError {
    /// 用一句中文消息构造终端错误。
    pub fn pty(message: impl Into<String>) -> Self {
        Self::Pty(message.into())
    }

    /// 用一句中文消息构造待办错误。
    pub fn todo(message: impl Into<String>) -> Self {
        Self::Todo(message.into())
    }

    /// 用一句中文消息构造技能错误。
    pub fn skill(message: impl Into<String>) -> Self {
        Self::Skill(message.into())
    }

    /// 用一句中文消息构造 MCP 错误。
    pub fn mcp(message: impl Into<String>) -> Self {
        Self::Mcp(message.into())
    }

    /// 用一句中文消息构造 HTTP 错误。
    pub fn http(message: impl Into<String>) -> Self {
        Self::Http(message.into())
    }

    /// 用一句中文消息构造浏览器调试（CDP）错误。
    pub fn cdp(message: impl Into<String>) -> Self {
        Self::Cdp(message.into())
    }

    /// 路径越界时的统一错误消息。
    pub fn path_outside(root: &std::path::Path, candidate: &std::path::Path) -> Self {
        Self::InvalidPath(format!(
            "路径 `{}` 不在允许的根目录 `{}` 内",
            candidate.display(),
            root.display()
        ))
    }

    /// 需要的文件不存在。
    pub fn missing(path: &std::path::Path) -> Self {
        Self::InvalidPath(format!("路径不存在：{}", path.display()))
    }

    /// 期望目录却拿到文件（或相反）。
    pub fn not_a_dir(path: &std::path::Path) -> Self {
        Self::InvalidPath(format!("不是目录：{}", path.display()))
    }

    /// 展示用路径（错误里不丢上下文）。
    pub fn path_context(path: &std::path::Path) -> String {
        path.display().to_string()
    }
}
