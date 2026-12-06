//! 仓库句柄：定位、状态、暂存、提交、分支、Diff 与冲突写回。
//!
//! 所有操作都通过系统 `git` 完成（不引入 libgit2）：
//!
//! - 用户机器上的 git 配置、hooks、`.gitattributes` 过滤器全部照常生效，插件不会给出
//!   与命令行不一致的第二套行为；
//! - 凭据交给系统 git（credential helper / SSH agent），插件从不接触私钥；
//! - 代价是每条命令都要解析文本输出，因此这里所有解析都集中在 [`crate::status`] 与
//!   [`crate::diff`] 两个纯函数模块里，便于单测。
//!
//! 路径安全见 [`GitRepo::resolve_path`] 与 [`GitRepo::worktree_target`]：前者管「读写仓库内
//! 文件」，后者管「在授权目录里新建 Worktree」，两者都不允许 `..` 逃逸。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::conflict::{
    parse_conflicts, resolve_text, write_atomic, ConflictHunk, ResolveChoice, ResolveOutcome,
};
use crate::diff::{parse_unified_diff, FileDiffs};
use crate::error::{GitError, GitResult};
use crate::paths::{
    canonicalize_loose, contains_parent_dir, is_under, normalize_lexically, to_slash_string,
};
use crate::runner::{CommandInvocation, CommandOutput, RealCommandRunner, SharedRunner};
use crate::status::{parse_status, RepoStatus};

/// `git log` 解析用的字段分隔符（单元分隔符，正文里不会出现）。
const FIELD_SEP: char = '\u{1f}';

/// 一个已打开的仓库。
pub struct GitRepo {
    root: PathBuf,
    runner: SharedRunner,
    allowed_roots: Vec<PathBuf>,
}

impl fmt::Debug for GitRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitRepo")
            .field("root", &self.root)
            .field("allowed_roots", &self.allowed_roots)
            .finish_non_exhaustive()
    }
}

/// 一次提交的摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitInfo {
    /// 完整提交 sha。
    pub sha: String,
    /// 提交标题（单行）。
    pub summary: String,
    /// 作者名。
    pub author: String,
    /// 作者时间（ISO 8601 带时区，来自 `%aI`）。
    pub time: String,
}

impl CommitInfo {
    /// 短 sha（7 位）。
    pub fn short_sha(&self) -> &str {
        self.sha.get(..7).unwrap_or(&self.sha)
    }
}

/// 一个本地分支。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// 分支名（不含 `refs/heads/`）。
    pub name: String,
    /// 是否为当前检出的分支。
    pub is_current: bool,
    /// 上游分支（如 `origin/main`）。
    pub upstream: Option<String>,
    /// 分支头提交 sha。
    pub head: Option<String>,
}

impl GitRepo {
    /// 打开一个**本身就是工作树根**的目录（必须含 `.git`）。
    ///
    /// 想从子目录向上找仓库请用 [`GitRepo::discover`]。
    pub fn open(path: &Path) -> GitResult<Self> {
        Self::open_with_runner(path, Arc::new(RealCommandRunner::new()))
    }

    /// 用指定的命令执行器打开仓库（单测注入假 runner 用）。
    pub fn open_with_runner(path: &Path, runner: SharedRunner) -> GitResult<Self> {
        let candidate = absolute_path(path)?;
        if !candidate.join(".git").exists() {
            return Err(GitError::NotARepository {
                path: candidate.display().to_string(),
            });
        }
        let root = canonicalize_loose(&candidate);
        let mut repo = Self {
            allowed_roots: Vec::new(),
            root,
            runner,
        };
        // `--show-toplevel` 既验证「git 认得这个目录」，也把真实根（含符号链接解析）问出来。
        let toplevel = repo.run_stdout(GitArgs::new("rev-parse").arg("--show-toplevel"))?;
        let toplevel = toplevel.trim();
        if toplevel.is_empty() {
            return Err(GitError::NotARepository {
                path: repo.root.display().to_string(),
            });
        }
        let resolved = canonicalize_loose(Path::new(toplevel));
        repo.root = resolved.clone();
        repo.allowed_roots = vec![resolved];
        Ok(repo)
    }

    /// 从 `path` 开始向上查找 `.git`，找到即打开。
    pub fn discover(path: &Path) -> GitResult<Self> {
        Self::discover_with_runner(path, Arc::new(RealCommandRunner::new()))
    }

    /// [`GitRepo::discover`] 的注入版。
    pub fn discover_with_runner(path: &Path, runner: SharedRunner) -> GitResult<Self> {
        let start = absolute_path(path)?;
        let mut cursor = canonicalize_loose(&start);
        loop {
            if cursor.join(".git").exists() {
                return Self::open_with_runner(&cursor, runner);
            }
            match cursor.parent() {
                Some(parent) => cursor = parent.to_path_buf(),
                None => {
                    return Err(GitError::NotARepository {
                        path: start.display().to_string(),
                    });
                }
            }
        }
    }

    /// 追加授权根目录（Worktree 允许落在哪些目录下）。
    #[must_use]
    pub fn with_allowed_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        for root in roots {
            let resolved = canonicalize_loose(root.as_ref());
            if !self.allowed_roots.contains(&resolved) {
                self.allowed_roots.push(resolved);
            }
        }
        self
    }

    /// 追加单个授权根。
    #[must_use]
    pub fn with_allowed_root(mut self, root: impl AsRef<Path>) -> Self {
        let resolved = canonicalize_loose(root.as_ref());
        if !self.allowed_roots.contains(&resolved) {
            self.allowed_roots.push(resolved);
        }
        self
    }

    /// 仓库根（绝对路径、已解析符号链接）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 当前授权根列表。
    pub fn allowed_roots(&self) -> &[PathBuf] {
        &self.allowed_roots
    }

    /// 复制一份命令执行器句柄（要拿到别的线程跑时用）。
    pub fn runner(&self) -> SharedRunner {
        Arc::clone(&self.runner)
    }

    // ── 状态 ────────────────────────────────────────────────────────────────

    /// 工作区状态（分支、领先/落后、逐文件变更）。
    pub fn status(&self) -> GitResult<RepoStatus> {
        let text = self.run_stdout(
            GitArgs::new("status")
                .arg("--porcelain=v2")
                .arg("--branch")
                .arg("--untracked-files=all"),
        )?;
        parse_status(&text)
    }

    /// 是否干净。
    pub fn is_clean(&self) -> GitResult<bool> {
        Ok(self.status()?.is_clean())
    }

    /// 当前分支名。分离 HEAD 时为 `None`。
    pub fn current_branch(&self) -> GitResult<Option<String>> {
        let output = self.run_raw(
            GitArgs::new("symbolic-ref")
                .arg("--short")
                .arg("-q")
                .arg("HEAD"),
        )?;
        if !output.success() {
            return Ok(None);
        }
        let name = output.stdout.trim();
        if name.is_empty() {
            Ok(None)
        } else {
            Ok(Some(name.to_string()))
        }
    }

    /// 当前 HEAD 提交 sha。空仓库（还没有首个提交）为 `None`。
    pub fn head_oid(&self) -> GitResult<Option<String>> {
        let output = self.run_raw(
            GitArgs::new("rev-parse")
                .arg("--verify")
                .arg("--quiet")
                .arg("HEAD"),
        )?;
        if !output.success() {
            return Ok(None);
        }
        let oid = output.stdout.trim();
        Ok((!oid.is_empty()).then(|| oid.to_string()))
    }

    // ── 暂存 / 提交 ─────────────────────────────────────────────────────────

    /// 暂存指定路径。
    pub fn stage(&self, paths: &[String]) -> GitResult<()> {
        let paths = validate_paths(paths, "暂存")?;
        self.run_ok(GitArgs::new("add").arg("--").args(paths))?;
        Ok(())
    }

    /// 暂存全部改动（含新增、修改、删除）。
    pub fn stage_all(&self) -> GitResult<()> {
        self.run_ok(GitArgs::new("add").arg("--all").arg("--").arg("."))?;
        Ok(())
    }

    /// 取消暂存指定路径。
    ///
    /// 空仓库（`HEAD` 还不存在）不能用 `git reset`，因此退回 `git rm --cached`：
    /// 两者在语义上都只是「把路径从索引里摘出来」。
    pub fn unstage(&self, paths: &[String]) -> GitResult<()> {
        let paths = validate_paths(paths, "取消暂存")?;
        if self.head_oid()?.is_some() {
            self.run_ok(
                GitArgs::new("reset")
                    .arg("-q")
                    .arg("HEAD")
                    .arg("--")
                    .args(paths),
            )?;
        } else {
            self.run_ok(
                GitArgs::new("rm")
                    .arg("--cached")
                    .arg("-r")
                    .arg("-q")
                    .arg("--")
                    .args(paths),
            )?;
        }
        Ok(())
    }

    /// 取消暂存全部改动（空仓库同样可用）。
    pub fn unstage_all(&self) -> GitResult<()> {
        if self.head_oid()?.is_some() {
            self.run_ok(
                GitArgs::new("reset")
                    .arg("-q")
                    .arg("HEAD")
                    .arg("--")
                    .arg("."),
            )?;
        } else {
            self.run_ok(
                GitArgs::new("rm")
                    .arg("--cached")
                    .arg("-r")
                    .arg("-q")
                    .arg("--")
                    .arg("."),
            )?;
        }
        Ok(())
    }

    /// 丢弃指定路径的**未暂存**改动：已跟踪文件恢复到索引版本，未跟踪文件直接删除。
    ///
    /// 已暂存的内容不受影响（`git checkout -- <path>` 从索引恢复工作区），
    /// 因此不会误丢用户已经 `git add` 的代码。删除未跟踪文件不可逆，调用方
    /// 必须先做二次确认。
    pub fn discard(&self, paths: &[String]) -> GitResult<()> {
        let paths = validate_paths(paths, "丢弃改动")?;
        let status = self.status()?;
        for path in paths {
            let Some(file) = status.find(path) else {
                continue;
            };
            if file.conflicted {
                return Err(GitError::invalid(format!(
                    "`{path}` 仍有合并冲突，请先解决冲突再丢弃改动"
                )));
            }
            if file.untracked {
                let absolute = self.resolve_path(Path::new(path))?;
                if absolute.is_file() || absolute.is_symlink() {
                    std::fs::remove_file(&absolute).map_err(|error| {
                        GitError::invalid(format!("删除未跟踪文件失败：{error}"))
                    })?;
                }
            } else {
                self.run_ok(GitArgs::new("checkout").arg("--").arg(path))?;
            }
        }
        Ok(())
    }

    /// 提交已暂存内容。
    ///
    /// `sign_off` 为真时追加 `--signoff`（DCO 签署）。
    pub fn commit(&self, message: &str, sign_off: bool) -> GitResult<CommitInfo> {
        let message = message.trim();
        if message.is_empty() {
            return Err(GitError::invalid("提交信息不能为空"));
        }
        if message.contains('\0') {
            return Err(GitError::invalid("提交信息不能包含空字符"));
        }
        if !self.has_staged_changes()? {
            return Err(GitError::invalid("没有已暂存的改动，无法提交"));
        }
        let mut args = GitArgs::new("commit").arg("-m").arg(message);
        if sign_off {
            args = args.arg("--signoff");
        }
        self.run_ok(args)?;
        self.last_commit()
    }

    /// 最近一次提交。
    pub fn last_commit(&self) -> GitResult<CommitInfo> {
        let text = self.run_stdout(
            GitArgs::new("log")
                .arg("-1")
                .arg("--no-show-signature")
                .arg(format!("--format={LOG_FORMAT}")),
        )?;
        parse_commit_line(text.split('\n').next().unwrap_or_default()).ok_or_else(|| {
            GitError::InvalidOutput {
                context: "log -1".to_string(),
                detail: "提交记录格式不符合预期".to_string(),
            }
        })
    }

    /// 最近 `limit` 条提交（新到旧）。空仓库返回空列表。
    pub fn log(&self, limit: usize) -> GitResult<Vec<CommitInfo>> {
        if self.head_oid()?.is_none() || limit == 0 {
            return Ok(Vec::new());
        }
        let text = self.run_stdout(
            GitArgs::new("log")
                .arg(format!("-n{limit}"))
                .arg("--no-show-signature")
                .arg(format!("--format={LOG_FORMAT}")),
        )?;
        Ok(text.split('\n').filter_map(parse_commit_line).collect())
    }

    /// 索引里是否有改动（`git diff --cached --quiet` 的非零退出码表示「有」）。
    pub fn has_staged_changes(&self) -> GitResult<bool> {
        let output = self.run_raw(GitArgs::new("diff").arg("--cached").arg("--quiet"))?;
        Ok(match output.code {
            0 => false,
            1 => true,
            _ => {
                return Err(GitError::Command {
                    command: "git diff --cached --quiet".to_string(),
                    code: output.code,
                    output: output.error_excerpt(),
                });
            }
        })
    }

    // ── 分支 ────────────────────────────────────────────────────────────────

    /// 本地分支列表（按名字字典序，与 `git branch` 一致）。
    pub fn branches(&self) -> GitResult<Vec<Branch>> {
        let text = self.run_stdout(
            GitArgs::new("for-each-ref")
                .arg(format!(
                    "--format=%(refname:short){FIELD_SEP}%(HEAD){FIELD_SEP}%(upstream:short){FIELD_SEP}%(objectname)"
                ))
                .arg("refs/heads"),
        )?;
        let mut branches = Vec::new();
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split(FIELD_SEP);
            let name = parts.next().unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let is_current = parts.next().unwrap_or_default() == "*";
            let upstream = parts.next().unwrap_or_default();
            let head = parts.next().unwrap_or_default();
            branches.push(Branch {
                name: name.to_string(),
                is_current,
                upstream: (!upstream.is_empty()).then(|| upstream.to_string()),
                head: (!head.is_empty()).then(|| head.to_string()),
            });
        }
        Ok(branches)
    }

    /// 某个本地分支是否存在。
    pub fn branch_exists(&self, name: &str) -> GitResult<bool> {
        self.validate_branch_name(name)?;
        let output = self.run_raw(
            GitArgs::new("rev-parse")
                .arg("--verify")
                .arg("--quiet")
                .arg(format!("refs/heads/{name}")),
        )?;
        Ok(output.success())
    }

    /// 新建分支（不切换）。分支已存在时报 [`GitError::BranchExists`]。
    pub fn create_branch(&self, name: &str) -> GitResult<()> {
        self.validate_branch_name(name)?;
        if self.branch_exists(name)? {
            return Err(GitError::BranchExists {
                branch: name.to_string(),
            });
        }
        self.run_ok(GitArgs::new("branch").arg(name))?;
        Ok(())
    }

    /// 切换到已有分支。
    pub fn checkout_branch(&self, name: &str) -> GitResult<()> {
        self.validate_branch_name(name)?;
        if !self.branch_exists(name)? {
            return Err(GitError::BranchNotFound {
                branch: name.to_string(),
            });
        }
        self.run_ok(GitArgs::new("checkout").arg(name))?;
        Ok(())
    }

    /// 删除分支。`force` 对应 `git branch -D`；当前分支会被拒绝。
    pub fn delete_branch(&self, name: &str, force: bool) -> GitResult<()> {
        self.validate_branch_name(name)?;
        if self.current_branch()?.as_deref() == Some(name) {
            return Err(GitError::invalid(format!("不能删除当前分支：{name}")));
        }
        if !self.branch_exists(name)? {
            return Err(GitError::BranchNotFound {
                branch: name.to_string(),
            });
        }
        let flag = if force { "-D" } else { "-d" };
        self.run_ok(GitArgs::new("branch").arg(flag).arg(name))?;
        Ok(())
    }

    /// 用 `git check-ref-format` 校验分支名（顺带挡住以 `-` 开头的注入面）。
    pub fn validate_branch_name(&self, name: &str) -> GitResult<()> {
        if name.trim().is_empty() {
            return Err(GitError::invalid("分支名不能为空"));
        }
        if name.starts_with('-') {
            return Err(GitError::invalid(format!("分支名不能以 `-` 开头：{name}")));
        }
        let output =
            self.run_raw(GitArgs::new("check-ref-format").arg(format!("refs/heads/{name}")))?;
        if !output.success() {
            return Err(GitError::invalid(format!("非法分支名：{name}")));
        }
        Ok(())
    }

    // ── Diff ────────────────────────────────────────────────────────────────

    /// 工作区相对索引的差异（未暂存改动）。`path` 限定单文件/目录。
    pub fn diff_worktree(&self, path: Option<&Path>) -> GitResult<FileDiffs> {
        let mut args = GitArgs::new("diff")
            .arg("--no-color")
            .arg("--no-ext-diff")
            .arg("-U3")
            .arg("--");
        if let Some(path) = path {
            args = args.arg(self.repo_relative(path)?);
        }
        Ok(parse_unified_diff(&self.run_stdout(args)?))
    }

    /// 已暂存内容的差异（索引相对 HEAD）。
    pub fn diff_staged(&self) -> GitResult<FileDiffs> {
        let text = self.run_stdout(
            GitArgs::new("diff")
                .arg("--cached")
                .arg("--no-color")
                .arg("--no-ext-diff")
                .arg("-U3"),
        )?;
        Ok(parse_unified_diff(&text))
    }

    /// 工作区相对指定修订的差异。
    pub fn diff_against(&self, rev: &str) -> GitResult<FileDiffs> {
        if rev.trim().is_empty() || rev.starts_with('-') {
            return Err(GitError::invalid(format!("非法的修订号：{rev}")));
        }
        let text = self.run_stdout(
            GitArgs::new("diff")
                .arg("--no-color")
                .arg("--no-ext-diff")
                .arg("-U3")
                .arg(rev)
                .arg("--"),
        )?;
        Ok(parse_unified_diff(&text))
    }

    // ── 冲突 ────────────────────────────────────────────────────────────────

    /// 列出文件里的全部冲突块。
    pub fn conflict_hunks(&self, file: &Path) -> GitResult<Vec<ConflictHunk>> {
        let absolute = self.resolve_path(file)?;
        let text = read_utf8(&absolute)?;
        parse_conflicts(&text)
    }

    /// 解决第 `hunk_index` 个冲突块并原子写回文件。
    pub fn resolve_hunk(
        &self,
        file: &Path,
        hunk_index: usize,
        choice: ResolveChoice,
    ) -> GitResult<ResolveOutcome> {
        let absolute = self.resolve_path(file)?;
        if !absolute.is_file() {
            return Err(GitError::invalid(format!(
                "文件不存在或不是普通文件：{}",
                absolute.display()
            )));
        }
        let text = read_utf8(&absolute)?;
        let display = self.repo_relative(&absolute)?;
        let resolved = resolve_text(&text, hunk_index, choice, &display)?;
        let bytes_written = write_atomic(&absolute, &resolved.text)?;
        Ok(ResolveOutcome {
            path: absolute,
            choice,
            resolved_index: hunk_index,
            remaining_conflicts: resolved.remaining_conflicts,
            total_conflicts: resolved.total_conflicts,
            bytes_written,
        })
    }

    /// 当前处于冲突状态的文件路径列表。
    pub fn conflicted_files(&self) -> GitResult<Vec<String>> {
        Ok(self
            .status()?
            .conflicted()
            .into_iter()
            .map(|file| file.path.clone())
            .collect())
    }

    // ── 路径 ────────────────────────────────────────────────────────────────

    /// 把「相对仓库根」或「根内绝对」路径解析成绝对路径，并挡住越界。
    pub fn resolve_path(&self, path: &Path) -> GitResult<PathBuf> {
        let candidate = if path.is_absolute() {
            normalize_lexically(path)
        } else {
            normalize_lexically(&self.root.join(path))
        };
        let resolved = canonicalize_loose(&candidate);
        if !is_under(&resolved, &self.root) {
            return Err(GitError::PathOutsideRoot {
                path: path.display().to_string(),
                roots: self.root.display().to_string(),
            });
        }
        Ok(resolved)
    }

    /// 转成相对仓库根的斜杠路径（git 参数与 UI 都用这个形式）。
    pub fn repo_relative(&self, path: &Path) -> GitResult<String> {
        let absolute = self.resolve_path(path)?;
        let relative =
            absolute
                .strip_prefix(&self.root)
                .map_err(|_| GitError::PathOutsideRoot {
                    path: path.display().to_string(),
                    roots: self.root.display().to_string(),
                })?;
        let text = to_slash_string(relative);
        if text.is_empty() {
            Ok(".".to_string())
        } else {
            Ok(text)
        }
    }

    // ── 命令执行 ────────────────────────────────────────────────────────────

    pub(crate) fn invoke(&self, args: GitArgs) -> CommandInvocation {
        CommandInvocation::new("git", self.root.clone()).args(args.into_vec())
    }

    /// 执行但允许非零退出（用于 `rev-parse --verify` 这类探测）。
    pub(crate) fn run_raw(&self, args: GitArgs) -> GitResult<CommandOutput> {
        let invocation = self.invoke(args);
        self.runner.run(&invocation)
    }

    /// 执行，非零退出转成 [`GitError::Command`]。
    pub(crate) fn run_ok(&self, args: GitArgs) -> GitResult<()> {
        let invocation = self.invoke(args);
        let describe = invocation.describe();
        let output = self.runner.run(&invocation)?;
        if output.success() {
            Ok(())
        } else {
            Err(GitError::Command {
                command: describe,
                code: output.code,
                output: output.error_excerpt(),
            })
        }
    }

    /// 执行并返回 stdout。错误里带完整命令行。
    pub(crate) fn run_stdout(&self, args: GitArgs) -> GitResult<String> {
        let invocation = self.invoke(args);
        let describe = invocation.describe();
        let output = self.runner.run(&invocation)?;
        if !output.success() {
            return Err(GitError::Command {
                command: describe,
                code: output.code,
                output: output.error_excerpt(),
            });
        }
        Ok(output.stdout)
    }
}

/// `git log --format` 模板：sha、作者时间、作者名、标题。
const LOG_FORMAT: &str = "%H\u{1f}%aI\u{1f}%an\u{1f}%s";

fn parse_commit_line(line: &str) -> Option<CommitInfo> {
    let line = line.trim_end_matches('\r');
    if line.is_empty() {
        return None;
    }
    let mut parts = line.split(FIELD_SEP);
    let sha = parts.next().unwrap_or_default();
    if sha.is_empty() {
        return None;
    }
    Some(CommitInfo {
        sha: sha.to_string(),
        time: parts.next().unwrap_or_default().to_string(),
        author: parts.next().unwrap_or_default().to_string(),
        summary: parts.next().unwrap_or_default().to_string(),
    })
}

fn validate_paths<'a>(paths: &'a [String], action: &str) -> GitResult<&'a [String]> {
    if paths.is_empty() {
        return Err(GitError::invalid(format!("{action}路径不能为空")));
    }
    if paths.iter().any(|path| path.trim().is_empty()) {
        return Err(GitError::invalid(format!("{action}路径不能是空字符串")));
    }
    Ok(paths)
}

fn read_utf8(path: &Path) -> GitResult<String> {
    let bytes = fs::read(path).map_err(|source| GitError::io(path.display(), &source))?;
    String::from_utf8(bytes).map_err(|_| {
        GitError::invalid(format!(
            "文件不是 UTF-8 文本，无法按冲突块处理：{}",
            path.display()
        ))
    })
}

fn absolute_path(path: &Path) -> GitResult<PathBuf> {
    if path.is_absolute() {
        return Ok(normalize_lexically(path));
    }
    let cwd = std::env::current_dir().map_err(|source| GitError::io("<当前目录>", &source))?;
    Ok(normalize_lexically(&cwd.join(path)))
}

/// 一次 git 调用的参数表（已经带上全局 `-c` 前缀）。
#[derive(Debug, Clone)]
pub(crate) struct GitArgs {
    inner: Vec<String>,
}

impl GitArgs {
    /// 以子命令开头构造参数表。
    ///
    /// `-c core.quotePath=false` 对每条命令生效：默认设置下含中文的路径在 `diff` 输出里
    /// 会变成八进制转义，解析出来就是一堆 `\346\226\207`。
    pub(crate) fn new(subcommand: &str) -> Self {
        Self {
            inner: vec![
                "-c".to_string(),
                "core.quotePath=false".to_string(),
                subcommand.to_string(),
            ],
        }
    }

    /// 在另一个目录里执行（`git -C <dir> …`）：用于检查/操作别的 Worktree。
    pub(crate) fn new_in(dir: &Path, subcommand: &str) -> Self {
        Self {
            inner: vec![
                "-c".to_string(),
                "core.quotePath=false".to_string(),
                "-C".to_string(),
                dir.display().to_string(),
                subcommand.to_string(),
            ],
        }
    }

    pub(crate) fn arg(mut self, value: impl Into<String>) -> Self {
        self.inner.push(value.into());
        self
    }

    pub(crate) fn args<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.inner.extend(values.into_iter().map(Into::into));
        self
    }

    pub(crate) fn into_vec(self) -> Vec<String> {
        self.inner
    }
}

/// 判断一个路径是否可能是 Worktree 目标（供 worktree 模块复用的词法检查）。
pub(crate) fn reject_parent_components(path: &Path) -> GitResult<()> {
    if contains_parent_dir(path) {
        return Err(GitError::invalid(format!(
            "路径不允许包含 `..`：{}",
            path.display()
        )));
    }
    Ok(())
}
