//! `melody.agents` 的 Git 底座与仓库面板客户端。
//!
//! 本 crate 覆盖工作台里「Git 与变更」「仓库面板」两块的全部后端能力：
//!
//! | 能力 | 入口 |
//! | :--- | :--- |
//! | 定位仓库 | [`GitRepo::open`] / [`GitRepo::discover`] |
//! | 状态、暂存、提交 | [`GitRepo::status`] / [`GitRepo::stage`] / [`GitRepo::commit`] |
//! | 分支 | [`GitRepo::branches`] / [`GitRepo::create_branch`] / [`GitRepo::checkout_branch`] |
//! | 隔离 Worktree | [`GitRepo::create_worktree`] / [`GitRepo::remove_worktree`] |
//! | 实时 Diff | [`GitRepo::diff_worktree`] / [`GitRepo::diff_staged`] / [`GitRepo::diff_against`] |
//! | 并排视图 | [`FileDiff::to_side_by_side`] |
//! | 冲突块写回 | [`GitRepo::conflict_hunks`] / [`GitRepo::resolve_hunk`] |
//! | 四家托管平台 | [`forge::ForgeClient`] + `GitHubClient` / `GitLabClient` / `GiteaClient`（Issue、PR、PR 文件列表、CI、合并） |
//!
//! # 设计红线
//!
//! - **不引入 libgit2**：全部走系统 `git`。用户机器上的配置、hooks、`.gitattributes`
//!   过滤器与命令行完全一致；凭据交给系统 credential helper，插件从不接触私钥。
//! - **零 `unsafe`、零 `unwrap` / `expect`**（测试同样），错误一律 [`GitError`] + 中文文案。
//! - **命令执行可注入**：所有 git 调用都经过 [`CommandRunner`]，默认超时 30 秒。
//! - **令牌不落盘**：[`forge::ForgeConfig`] 里的 token 只驻留内存，`Debug` 打码。
//!
//! # 用法
//!
//! ```ignore
//! use agents_git::{GitRepo, ResolveChoice};
//! use std::path::Path;
//!
//! let repo = GitRepo::discover(Path::new("."))?;
//! let status = repo.status()?;
//! if let Some(file) = status.conflicted().first() {
//!     let hunks = repo.conflict_hunks(Path::new(&file.path))?;
//!     if !hunks.is_empty() {
//!         repo.resolve_hunk(Path::new(&file.path), 0, ResolveChoice::Theirs)?;
//!     }
//! }
//! ```
//!
//! # 锁定的 git 版本假设
//!
//! 开发与 CI 以 **git 2.54.0**（macOS，Apple Git-157）为准，最低要求 **git ≥ 2.23**：
//!
//! - `git status --porcelain=v2 --branch`（2.11+，v2 格式稳定）；
//! - `git worktree list --porcelain`（2.7+）、`git worktree remove`（2.17+）；
//! - `git switch` 未使用（改用兼容性更宽的 `git checkout`），但依赖 2.23 起的
//!   `git restore` 语义 —— 实际实现走 `git reset -q HEAD --`，因此 2.23 只是保守下限；
//! - `git check-ref-format`、`git for-each-ref --format`（1.x 即有）；
//! - `git -c core.quotePath=false`：避免含中文的路径在 diff 里被八进制转义。

#![forbid(unsafe_code)]

pub mod conflict;
pub mod diff;
pub mod error;
pub mod forge;
pub mod paths;
pub mod repo;
pub mod runner;
pub mod side;
pub mod status;
pub mod worktree;

pub use conflict::{parse_conflicts, ConflictHunk, ResolveChoice, ResolveOutcome};
pub use diff::{parse_unified_diff, DiffLine, DiffLineKind, DiffStatus, FileDiff, FileDiffs, Hunk};
pub use error::{GitError, GitErrorKind, GitResult};
pub use forge::{
    gitea::GiteaClient, github::GitHubClient, gitlab::GitLabClient, to_todo, CheckRun, CheckState,
    CheckSummary, FileChange, ForgeClient, ForgeConfig, ForgeKind, HttpMethod, HttpRequest,
    HttpResponse, HttpTransport, Issue, IssueDraft, IssueFilter, ItemState, MergeMethod,
    MergeResult, PullRequest, StateFilter, TodoDraft, UreqTransport, DEFAULT_PER_PAGE,
    FILE_PAGE_SIZE, MAX_PATCH_BYTES, MAX_PULL_REQUEST_FILES,
};
pub use repo::{Branch, CommitInfo, GitRepo};
pub use runner::{
    CommandInvocation, CommandOutput, CommandRunner, RealCommandRunner, SharedRunner,
    DEFAULT_TIMEOUT,
};
pub use side::{to_side_by_side, SideBySide, SideRow, SideRowKind};
pub use status::{FileStatus, RepoStatus};
pub use worktree::Worktree;
