//! 存储层的统一错误类型。
//!
//! 设计原则：每一条错误都要能回答「哪张表、哪个字段、哪个值」不合法。
//! daemon 拿到 [`DbError`] 后唯一的补救手段就是把这条中文信息写进 `log` 帧，
//! 因此这里不给「未知错误」留位置，也不把 SQLite 的错误码丢掉。

/// `agents-db` 的所有失败路径。
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// SQLite 自身的失败（约束冲突、SQL 语法、锁等待超时等）。
    #[error("SQLite 操作失败：{0}")]
    Sqlite(#[from] rusqlite::Error),

    /// 文件系统失败（建父目录、打开数据库文件、备份目标不可写等）。
    #[error("数据库文件操作失败：{0}")]
    Io(#[from] std::io::Error),

    /// JSON 列编解码失败（例如 `workspaces.open_tabs_json` 不是合法 JSON）。
    #[error("JSON 列不是合法 JSON：{0}")]
    Json(#[from] serde_json::Error),

    /// 连接锁被毒化：另一个线程在持锁期间 panic，连接状态不可信。
    #[error("数据库连接锁已被毒化（持锁线程 panic），请重建 Db")]
    LockPoisoned,

    /// 从库里的 TEXT 还原枚举时遇到未登记的字面量。
    #[error("字段 {field} 的值 `{value}` 非法，合法值：{allowed}")]
    InvalidEnum {
        /// 出问题的列（带表名，便于定位）。
        field: &'static str,
        /// 库里读到的原始值。
        value: String,
        /// 全部合法字面量，逗号分隔。
        allowed: &'static str,
    },

    /// 分页参数越界。
    #[error("分页参数非法：offset={offset}、limit={limit}（要求 offset>=0，1<=limit<={max}）")]
    InvalidPaging {
        /// 调用方给的 offset。
        offset: i64,
        /// 调用方给的 limit。
        limit: i64,
        /// 允许的最大 limit。
        max: i64,
    },

    /// 日期字符串不是 `YYYY-MM-DD`。
    #[error("日期 `{value}` 非法，要求 `YYYY-MM-DD`（例如 2026-12-05）")]
    InvalidDate {
        /// 调用方给的原始字符串。
        value: String,
    },

    /// Todo 状态机拒绝的流转。
    #[error("Todo 状态不能从 {from} 流转到 {to}")]
    InvalidTransition {
        /// 当前状态。
        from: &'static str,
        /// 目标状态。
        to: &'static str,
    },

    /// 备份流程失败（目标不可写、源库被长期占用等）。
    #[error("数据库备份失败：{0}")]
    Backup(String),

    /// 无法把日志模式切到 WAL（网络盘、只读目录等）。
    ///
    /// 这不是「可以忽略的小问题」：没有 WAL 就没有本 crate 承诺的读写并发，
    /// 与其静默降级，不如让调用方立刻知道。
    #[error("无法启用 WAL：当前 journal_mode = {mode}（可能位于不支持 WAL 的文件系统）")]
    WalUnavailable {
        /// PRAGMA 返回的实际模式。
        mode: String,
    },
}

/// 存储层的常用结果别名。
pub type DbResult<T> = Result<T, DbError>;
