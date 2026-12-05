//! 统一错误类型。
//!
//! 设计约束（与整个插件的红线一致）：
//!
//! - **消息一律中文**：UI 会把 [`GitError`] 的 `Display` 直接贴到 Alert 上，错误信息里
//!   再出现英文堆栈就没法看了；只有 git 自己的原始输出（`stderr`）保留原文 —— 那是用户
//!   排查问题的唯一线索，翻译它等于销毁线索。
//! - **可分类**：[`GitError::kind`] 给出稳定的分类，UI 据此决定「是提示重试还是引导去
//!   配置令牌」，而不必对中文文案做字符串匹配。
//! - **不吞上下文**：命令失败时带上完整命令与截断后的输出；HTTP 失败时带上方法与 URL。

use std::fmt;
use std::io;

/// 错误分类。UI 只依赖这个枚举做分支，不解析文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitErrorKind {
    /// `git` 可执行文件启动失败（未安装、权限不足）。
    Spawn,
    /// 命令非零退出。
    Command,
    /// 命令超时（默认 30 秒）后被强制终止。
    Timeout,
    /// 目标路径不是 Git 仓库。
    NotARepository,
    /// 参数非法（空提交信息、相对路径、非法分支名等）。
    InvalidArgument,
    /// 路径越出授权根目录。
    PathOutsideRoot,
    /// 文件系统读写失败。
    Io,
    /// git 输出无法按预期格式解析。
    InvalidOutput,
    /// 分支已存在。
    BranchExists,
    /// 分支不存在。
    BranchNotFound,
    /// 目标 Worktree 路径已被占用。
    WorktreeExists,
    /// 找不到指定 Worktree。
    WorktreeNotFound,
    /// Worktree 有未提交改动，未加 `force` 不允许移除。
    WorktreeDirty,
    /// 文件里没有冲突标记。
    NoConflictMarkers,
    /// 冲突块索引越界。
    HunkOutOfRange,
    /// 冲突标记不成对（缺少 `=======` 或 `>>>>>>>`）。
    MalformedConflict,
    /// HTTP 401：令牌缺失、无效或过期。
    Unauthorized,
    /// HTTP 403：令牌有效但无权访问。
    Forbidden,
    /// HTTP 404：仓库、Issue 或 PR 不存在。
    NotFound,
    /// 网络层失败（DNS、连接、TLS、超时）。
    Network,
    /// 响应体不是预期的 JSON 结构。
    Decode,
    /// 其余非 2xx 状态码。
    HttpStatus,
    /// 该平台不支持当前能力（例如 GitLab 没有 rebase 合并）。
    Unsupported,
}

impl GitErrorKind {
    /// 是否为「需要用户先处理凭据/权限」的错误。
    pub fn is_auth_related(self) -> bool {
        matches!(self, Self::Unauthorized | Self::Forbidden)
    }

    /// 是否为「可以原样重试」的瞬时错误。
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Network | Self::Timeout)
    }
}

/// 本 crate 的统一错误类型。
///
/// 没有 `Clone`：`io::Error` 不可克隆。需要跨线程传递时用 `Arc<GitError>`。
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// 无法启动 `git` 进程。
    #[error("无法启动命令 `{command}`：{detail}")]
    Spawn {
        /// 被启动的完整命令（含参数）。
        command: String,
        /// 底层原因（通常是「找不到可执行文件」）。
        detail: String,
    },

    /// 命令以非零码退出。
    #[error("命令执行失败（退出码 {code}）：`{command}`{output}")]
    Command {
        /// 完整命令。
        command: String,
        /// 退出码。
        code: i32,
        /// stderr（失败为空时退回 stdout）的截断内容，已带换行前缀。
        output: String,
    },

    /// 命令超时。
    #[error("命令执行超时（{seconds} 秒），已强制终止：`{command}`")]
    Timeout {
        /// 完整命令。
        command: String,
        /// 超时秒数。
        seconds: u64,
    },

    /// 目标不是 Git 仓库。
    #[error("不是 Git 仓库：{path}")]
    NotARepository {
        /// 探测失败的目录。
        path: String,
    },

    /// 参数非法。
    #[error("{message}")]
    InvalidArgument {
        /// 中文说明。
        message: String,
    },

    /// 路径越界。
    #[error("路径越出授权目录：{path}（授权根：{roots}）")]
    PathOutsideRoot {
        /// 被拒绝的路径。
        path: String,
        /// 授权根列表的可读形式。
        roots: String,
    },

    /// 文件系统错误。
    #[error("读写失败：{path}：{detail}")]
    Io {
        /// 出错路径。
        path: String,
        /// 底层原因。
        detail: String,
    },

    /// git 输出解析失败。
    #[error("无法解析 git 输出（{context}）：{detail}")]
    InvalidOutput {
        /// 正在解析什么（例如 `status --porcelain=v2`）。
        context: String,
        /// 具体哪一行/哪个字段不对。
        detail: String,
    },

    /// 分支已存在。
    #[error("分支已存在：{branch}")]
    BranchExists {
        /// 分支名。
        branch: String,
    },

    /// 分支不存在。
    #[error("分支不存在：{branch}")]
    BranchNotFound {
        /// 分支名。
        branch: String,
    },

    /// Worktree 路径已被占用。
    #[error("Worktree 路径已存在或非空：{path}")]
    WorktreeExists {
        /// 冲突路径。
        path: String,
    },

    /// 找不到 Worktree。
    #[error("没有登记在册的 Worktree：{path}")]
    WorktreeNotFound {
        /// 查询路径。
        path: String,
    },

    /// Worktree 脏。
    #[error("Worktree 有未提交改动，拒绝移除：{path}（需要强制删除请显式确认）")]
    WorktreeDirty {
        /// Worktree 路径。
        path: String,
    },

    /// 文件没有冲突标记。
    #[error("文件不含冲突标记：{path}")]
    NoConflictMarkers {
        /// 文件路径。
        path: String,
    },

    /// 冲突块索引越界。
    #[error("冲突块索引越界：{path} 共有 {count} 个冲突块，请求的是第 {index} 个")]
    HunkOutOfRange {
        /// 文件路径。
        path: String,
        /// 请求的索引（0 基）。
        index: usize,
        /// 实际冲突块数量。
        count: usize,
    },

    /// 冲突标记不成对。
    #[error("冲突标记不成对：{path} 第 {line} 行的冲突块缺少结束标记")]
    MalformedConflict {
        /// 文件路径。
        path: String,
        /// 出问题的起始行号（1 基）。
        line: usize,
    },

    /// HTTP 401。
    #[error("令牌无效或已过期（401）：{context}")]
    Unauthorized {
        /// 请求描述（方法 + 路径）。
        context: String,
    },

    /// HTTP 403。
    #[error("无权访问（403）：{context}")]
    Forbidden {
        /// 请求描述。
        context: String,
    },

    /// HTTP 404。
    #[error("资源不存在（404）：{context}")]
    NotFound {
        /// 请求描述。
        context: String,
    },

    /// 网络错误。
    #[error("网络请求失败：{context}：{detail}")]
    Network {
        /// 请求描述。
        context: String,
        /// 底层原因。
        detail: String,
    },

    /// 响应解析失败。
    #[error("响应解析失败：{context}：{detail}")]
    Decode {
        /// 请求描述。
        context: String,
        /// 哪个字段/哪种结构不对。
        detail: String,
    },

    /// 其余 HTTP 错误。
    #[error("HTTP {status}：{context}：{body}")]
    HttpStatus {
        /// 状态码。
        status: u16,
        /// 请求描述。
        context: String,
        /// 响应体摘要。
        body: String,
    },

    /// 平台不支持。
    #[error("当前平台不支持该操作：{feature}")]
    Unsupported {
        /// 中文说明。
        feature: String,
    },
}

impl GitError {
    /// 分类。UI 用它决定引导路径，不必匹配文案。
    pub fn kind(&self) -> GitErrorKind {
        match self {
            Self::Spawn { .. } => GitErrorKind::Spawn,
            Self::Command { .. } => GitErrorKind::Command,
            Self::Timeout { .. } => GitErrorKind::Timeout,
            Self::NotARepository { .. } => GitErrorKind::NotARepository,
            Self::InvalidArgument { .. } => GitErrorKind::InvalidArgument,
            Self::PathOutsideRoot { .. } => GitErrorKind::PathOutsideRoot,
            Self::Io { .. } => GitErrorKind::Io,
            Self::InvalidOutput { .. } => GitErrorKind::InvalidOutput,
            Self::BranchExists { .. } => GitErrorKind::BranchExists,
            Self::BranchNotFound { .. } => GitErrorKind::BranchNotFound,
            Self::WorktreeExists { .. } => GitErrorKind::WorktreeExists,
            Self::WorktreeNotFound { .. } => GitErrorKind::WorktreeNotFound,
            Self::WorktreeDirty { .. } => GitErrorKind::WorktreeDirty,
            Self::NoConflictMarkers { .. } => GitErrorKind::NoConflictMarkers,
            Self::HunkOutOfRange { .. } => GitErrorKind::HunkOutOfRange,
            Self::MalformedConflict { .. } => GitErrorKind::MalformedConflict,
            Self::Unauthorized { .. } => GitErrorKind::Unauthorized,
            Self::Forbidden { .. } => GitErrorKind::Forbidden,
            Self::NotFound { .. } => GitErrorKind::NotFound,
            Self::Network { .. } => GitErrorKind::Network,
            Self::Decode { .. } => GitErrorKind::Decode,
            Self::HttpStatus { .. } => GitErrorKind::HttpStatus,
            Self::Unsupported { .. } => GitErrorKind::Unsupported,
        }
    }

    /// 构造一条参数错误（减少调用点的样板）。
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidArgument {
            message: message.into(),
        }
    }

    /// 构造一条 IO 错误。
    pub(crate) fn io(path: impl fmt::Display, source: &io::Error) -> Self {
        Self::Io {
            path: path.to_string(),
            detail: source.to_string(),
        }
    }
}

/// 本 crate 的 `Result` 别名。
pub type GitResult<T> = Result<T, GitError>;
