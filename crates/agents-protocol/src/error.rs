//! 协议层的统一错误类型。
//!
//! 协议 crate 处在进程边界上：每一条错误都必须能回答「哪一帧、哪个字段、
//! 违反了哪条上限」，因为 daemon 的唯一补救手段就是把这句人话写进 `log` 帧
//! 或 `response.error` 里回给宿主。

/// 协议编解码、帧校验与 pane id 解析的错误。
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    /// 读写失败（管道断开、磁盘满等）。
    #[error("协议 IO 失败：{0}")]
    Io(#[from] std::io::Error),

    /// JSON 解析或序列化失败。
    #[error("协议帧不是合法 JSON：{0}")]
    Json(#[from] serde_json::Error),

    /// 顶层不是 JSON 对象，或缺少字符串 `type` 字段。
    #[error("协议帧顶层必须是 JSON 对象，且带字符串 `type` 字段")]
    MissingKind,

    /// 单行超过 [`crate::frame::MAX_LINE_BYTES`]。
    #[error("协议帧超过单行上限 {limit} 字节")]
    LineTooLong {
        /// 上限字节数。
        limit: usize,
    },

    /// 编码结果里出现了裸换行，会破坏「一行一帧」的约定。
    #[error("协议帧编码结果包含裸换行（协议要求单行 JSON）")]
    EmbeddedNewline,

    /// 终端输出块超过 [`crate::frame::MAX_TERMINAL_CHUNK`]。
    #[error("终端输出块 {size} 字节超过上限 {limit} 字节")]
    TerminalChunkTooLarge {
        /// 实际字节数。
        size: usize,
        /// 上限字节数。
        limit: usize,
    },

    /// 终端 pane id 为空。
    #[error("终端 pane id 不能为空")]
    EmptyPaneId,

    /// 终端 pane id 过长。
    #[error("终端 pane id 超过 {limit} 字节：`{value}`")]
    PaneIdTooLong {
        /// 原始 id。
        value: String,
        /// 上限字节数。
        limit: usize,
    },

    /// 终端局部 pane id 含非法字符（只允许小写字母、数字、`-`、`_`，且不带前缀）。
    #[error(
        "终端局部 pane id 非法（只允许小写字母、数字、`-`、`_`，且不要带插件前缀）：`{value}`"
    )]
    InvalidPaneId {
        /// 原始 id。
        value: String,
    },

    /// 宿主传来的 pane id 带了别的插件前缀。
    #[error("终端 pane id 缺少本插件前缀 `{prefix}`：`{value}`")]
    ForeignPaneId {
        /// 本插件前缀（`melody.agents:`）。
        prefix: &'static str,
        /// 原始 id。
        value: String,
    },

    /// 文本不是合法 UTF-8。
    #[error("协议帧不是合法 UTF-8：{0}")]
    Utf8(#[from] std::str::Utf8Error),

    /// 宿主下发的协议版本与本机编译期版本不一致。
    #[error("协议版本不兼容：收到 {got}，本机支持 {expected}")]
    IncompatibleProtocol {
        /// 宿主下发的版本。
        got: u32,
        /// 本机编译期版本。
        expected: u32,
    },

    /// 必填字段是空串。
    #[error("字段 `{field}` 不能为空")]
    EmptyField {
        /// 字段名。
        field: &'static str,
    },

    /// 字段超过字节上限。
    #[error("字段 `{field}` 的 {size} 字节超过上限 {limit} 字节")]
    FieldTooLong {
        /// 字段名。
        field: &'static str,
        /// 实际字节数。
        size: usize,
        /// 上限字节数。
        limit: usize,
    },

    /// 字段取值非法（枚举外 / 形状不符）。
    #[error("字段 `{field}` 非法：{detail}")]
    InvalidField {
        /// 字段名。
        field: &'static str,
        /// 人话原因。
        detail: String,
    },

    /// 子窗口请求不合法（id / 标题 / 尺寸 / 视图 / 空更新）。
    #[error("子窗口请求不合法：{0}")]
    Window(#[from] melody_plugin_api::WindowError),

    /// 数值越界。
    #[error("字段 `{field}` 的值 {value} 超出合法区间 {min}..={max}")]
    OutOfRange {
        /// 字段名。
        field: &'static str,
        /// 实际值。
        value: i64,
        /// 下限。
        min: i64,
        /// 上限。
        max: i64,
    },
}

/// 协议层统一结果类型。
pub type ProtocolResult<T> = Result<T, ProtocolError>;
