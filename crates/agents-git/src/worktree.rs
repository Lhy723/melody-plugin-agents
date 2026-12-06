//! Worktree 生命周期。
//!
//! Worktree 是「隔离执行」的唯一手段：To-do 队列给每个任务建一个独立检出，任务跑完
//! 由人审查 diff 再决定合并或丢弃。因此这里的语义必须精确，尤其是**分支已存在时怎么办**：
//!
//! | 调用 | 分支已存在 | 分支不存在 |
//! | :--- | :--- | :--- |
//! | `create_worktree(branch, path, None)` | **复用**：把该分支检出到新 Worktree | 从当前 HEAD 新建分支再检出 |
//! | `create_worktree(branch, path, Some(base))` | **报错** [`GitError::BranchExists`] | 在 `base` 上新建分支再检出 |
//!
//! 为什么要区分：`base = Some(..)` 表示调用方明确要求「从这个基点开一条新分支」。此时
//! 分支已存在意味着调用方对状态的判断已经错了（或者两个任务撞名），静默复用会让两个
//! Agent 往同一条分支里写，这才是真正危险的事；而 `base = None` 的场景是「给我一个能跑的
//! 检出」，已有分支直接复用即可。
//!
//! 路径安全：目标必须是**绝对路径**、不含 `..`、且落在 [`GitRepo::allowed_roots`] 之内。
//! 仓库根默认就是唯一授权根，跨目录建 Worktree 必须先显式 `with_allowed_roots`。

use std::path::{Path, PathBuf};

use crate::error::{GitError, GitResult};
use crate::paths::{canonicalize_loose, is_under, to_git_path};
use crate::repo::{reject_parent_components, GitArgs, GitRepo};

/// 一个 Worktree 的登记信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// 绝对路径。
    pub path: PathBuf,
    /// 检出的分支名（分离 HEAD 时为空）。
    pub branch: Option<String>,
    /// HEAD 提交 sha。
    pub head: Option<String>,
    /// 是否主工作区（`git worktree list` 的第一条）。
    pub is_main: bool,
    /// 是否裸仓库条目。
    pub bare: bool,
    /// 是否处于分离 HEAD。
    pub detached: bool,
    /// 被锁定的原因（`git worktree lock`）。
    pub locked: Option<String>,
    /// 可被 prune 的原因（目录已丢失等）。
    pub prunable: Option<String>,
}

impl Worktree {
    /// 这里是否已经有东西（非空目录）。
    pub fn exists_on_disk(&self) -> bool {
        self.path.exists()
    }
}

impl GitRepo {
    /// 列出全部 Worktree（主工作区在第一位，与 `git worktree list` 一致）。
    pub fn list_worktrees(&self) -> GitResult<Vec<Worktree>> {
        let text = self.run_stdout(GitArgs::new("worktree").arg("list").arg("--porcelain"))?;
        Ok(parse_worktree_list(&text))
    }

    /// 新建一个隔离 Worktree。语义见本模块文档的表格。
    pub fn create_worktree(
        &self,
        branch: &str,
        path: &Path,
        base: Option<&str>,
    ) -> GitResult<Worktree> {
        self.validate_branch_name(branch)?;
        let target = self.worktree_target(path)?;
        if target.exists() {
            let empty = std::fs::read_dir(&target)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if !empty {
                return Err(GitError::WorktreeExists {
                    path: target.display().to_string(),
                });
            }
        }
        if let Some(base) = base {
            if base.trim().is_empty() || base.starts_with('-') {
                return Err(GitError::invalid(format!("非法的起点修订：{base}")));
            }
        }
        let branch_already_exists = self.branch_exists(branch)?;
        if branch_already_exists {
            if base.is_some() {
                // 「从指定基点开新分支」与「分支已存在」是矛盾指令，不猜用户想要哪个。
                return Err(GitError::BranchExists {
                    branch: branch.to_string(),
                });
            }
            if let Some(owner) = self.worktree_holding_branch(branch)? {
                return Err(GitError::invalid(format!(
                    "分支 {branch} 已被 Worktree 检出：{}",
                    owner.display()
                )));
            }
        }

        let target_arg = to_git_path(&target);
        let args = if branch_already_exists {
            GitArgs::new("worktree")
                .arg("add")
                .arg(&target_arg)
                .arg(branch)
        } else {
            let start = base.unwrap_or("HEAD");
            GitArgs::new("worktree")
                .arg("add")
                .arg("-b")
                .arg(branch)
                .arg(&target_arg)
                .arg(start)
        };
        self.run_ok(args)?;

        // 回读登记信息：`git worktree add` 只打印进度，不给出结构化的结果。
        let entries = self.list_worktrees()?;
        entries
            .into_iter()
            .find(|entry| canonicalize_loose(&entry.path) == target)
            .ok_or_else(|| GitError::InvalidOutput {
                context: "worktree list --porcelain".to_string(),
                detail: format!("新建的 Worktree 未出现在列表里：{target_arg}"),
            })
    }

    /// 移除 Worktree。
    ///
    /// - 目录已被手工删除时走 `git worktree prune`（这是 git 自己的修法，而不是报错）；
    /// - 有未提交改动且 `force = false` 时报 [`GitError::WorktreeDirty`]；
    /// - **不会**删除分支本身：分支由调用方用 [`GitRepo::delete_branch`] 决定去留。
    pub fn remove_worktree(&self, path: &Path, force: bool) -> GitResult<()> {
        let target = self.worktree_target(path)?;
        let entries = self.list_worktrees()?;
        let entry = entries
            .iter()
            .find(|entry| canonicalize_loose(&entry.path) == target)
            .ok_or_else(|| GitError::WorktreeNotFound {
                path: target.display().to_string(),
            })?;
        if entry.is_main {
            return Err(GitError::invalid(format!(
                "不能移除主工作区：{}",
                target.display()
            )));
        }
        if !target.exists() {
            self.run_ok(GitArgs::new("worktree").arg("prune"))?;
            return Ok(());
        }
        if !force && self.worktree_is_dirty(&target)? {
            return Err(GitError::WorktreeDirty {
                path: target.display().to_string(),
            });
        }
        let mut args = GitArgs::new("worktree").arg("remove");
        if force {
            args = args.arg("--force");
        }
        args = args.arg(to_git_path(&target));
        self.run_ok(args)?;
        // 强制删除后登记目录可能残留，顺手清一次（失败不影响结果）。
        let _ = self.run_raw(GitArgs::new("worktree").arg("prune"));
        Ok(())
    }

    /// 某个路径是否是登记在册的 Worktree。
    pub fn is_worktree(&self, path: &Path) -> GitResult<bool> {
        let target = canonicalize_loose(path);
        Ok(self
            .list_worktrees()?
            .iter()
            .any(|entry| canonicalize_loose(&entry.path) == target))
    }

    /// 校验并归一化 Worktree 目标路径。
    pub fn worktree_target(&self, path: &Path) -> GitResult<PathBuf> {
        if !path.is_absolute() {
            return Err(GitError::invalid(format!(
                "Worktree 路径必须是绝对路径：{}",
                path.display()
            )));
        }
        reject_parent_components(path)?;
        let resolved = canonicalize_loose(path);
        if !self
            .allowed_roots()
            .iter()
            .any(|root| is_under(&resolved, root))
        {
            return Err(GitError::PathOutsideRoot {
                path: path.display().to_string(),
                roots: self
                    .allowed_roots()
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join("、"),
            });
        }
        if resolved == self.root() {
            return Err(GitError::invalid("Worktree 路径不能是仓库根"));
        }
        Ok(resolved)
    }

    fn worktree_holding_branch(&self, branch: &str) -> GitResult<Option<PathBuf>> {
        Ok(self
            .list_worktrees()?
            .into_iter()
            .find(|entry| entry.branch.as_deref() == Some(branch))
            .map(|entry| entry.path))
    }

    /// 某个 Worktree 是否有未提交改动（读不出来时按「干净」处理，交给
    /// `git worktree remove` 最终裁决，避免误报把删除入口全锁死）。
    pub fn worktree_dirty(&self, path: &Path) -> GitResult<bool> {
        self.worktree_is_dirty(path)
    }

    fn worktree_is_dirty(&self, path: &Path) -> GitResult<bool> {
        let output = self.run_raw(GitArgs::new_in(path, "status").arg("--porcelain"))?;
        if !output.success() {
            // 读不出来就交给 `git worktree remove` 去判断，别在这里臆断干净。
            return Ok(false);
        }
        Ok(!output.stdout.trim().is_empty())
    }
}

/// 解析 `git worktree list --porcelain`。
fn parse_worktree_list(text: &str) -> Vec<Worktree> {
    let mut entries: Vec<Worktree> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            entries.push(Worktree {
                path: PathBuf::from(rest),
                branch: None,
                head: None,
                is_main: false,
                bare: false,
                detached: false,
                locked: None,
                prunable: None,
            });
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("HEAD ") {
            entry.head = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("branch ") {
            entry.branch = Some(rest.trim_start_matches("refs/heads/").to_string());
        } else if line == "bare" {
            entry.bare = true;
        } else if line == "detached" {
            entry.detached = true;
        } else if let Some(rest) = line.strip_prefix("locked") {
            entry.locked = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("prunable") {
            entry.prunable = Some(rest.trim().to_string());
        }
    }
    // `git worktree list` 的文档保证「主工作区排第一，链接 Worktree 依次在后」，
    // 从链接 Worktree 里打开仓库也是这个顺序 —— 所以只认第一条，不按路径猜。
    if let Some(first) = entries.first_mut() {
        first.is_main = true;
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn parses_worktree_list_blocks() -> TestResult {
        let text = concat!(
            "worktree /repo\n",
            "HEAD 1111111111111111111111111111111111111111\n",
            "branch refs/heads/main\n",
            "\n",
            "worktree /tmp/wt-one\n",
            "HEAD 2222222222222222222222222222222222222222\n",
            "branch refs/heads/feature/a\n",
            "\n",
            "worktree /tmp/wt-two\n",
            "HEAD 3333333333333333333333333333333333333333\n",
            "detached\n",
            "locked 手工锁定\n",
        );
        let entries = parse_worktree_list(text);
        assert_eq!(entries.len(), 3);
        let main = entries.first().ok_or("缺少主工作区")?;
        assert!(main.is_main);
        assert_eq!(main.branch.as_deref(), Some("main"));
        let second = entries.get(1).ok_or("缺少第二个")?;
        assert_eq!(second.branch.as_deref(), Some("feature/a"));
        assert!(!second.is_main);
        let third = entries.get(2).ok_or("缺少第三个")?;
        assert!(third.detached);
        assert_eq!(third.locked.as_deref(), Some("手工锁定"));
        Ok(())
    }

    #[test]
    fn empty_list_is_empty() {
        assert!(parse_worktree_list("").is_empty());
    }
}
