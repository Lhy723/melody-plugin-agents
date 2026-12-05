//! `git status --porcelain=v2` 的解析结果。
//!
//! 选 porcelain **v2** 而不是 v1 的原因：v1 的两列状态与路径挤在一起，重命名要靠
//! `->` 猜，路径含空格或中文时还要额外剥引号；v2 是逐字段固定的记录格式，重命名有
//! 独立的原路径字段，未合并条目还有三个阶段号。代价是格式更啰嗦 —— 但这层解析只写一次。

use crate::error::{GitError, GitResult};
use crate::paths::unquote_path;

/// 一个工作区的整体状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoStatus {
    /// 当前分支名。分离 HEAD（detached）或尚未产生首个提交时为 `None`。
    pub branch: Option<String>,
    /// 是否处于分离 HEAD 状态。
    pub detached: bool,
    /// 当前提交 sha。空仓库（还没有首个提交）时为 `None`。
    pub head: Option<String>,
    /// 上游分支（如 `origin/main`）。
    pub upstream: Option<String>,
    /// 相对上游领先的提交数（无上游时为 0）。
    pub ahead: u32,
    /// 相对上游落后的提交数（无上游时为 0）。
    pub behind: u32,
    /// 变更条目，按 git 输出顺序（即路径字典序）。
    pub files: Vec<FileStatus>,
}

impl RepoStatus {
    /// 工作区完全干净（无任何变更）。
    pub fn is_clean(&self) -> bool {
        self.files.is_empty()
    }

    /// 已暂存（索引里有改动）的条目。
    pub fn staged(&self) -> Vec<&FileStatus> {
        self.files.iter().filter(|file| file.staged).collect()
    }

    /// 未暂存（工作区里改过但没进索引）的条目。
    pub fn unstaged(&self) -> Vec<&FileStatus> {
        self.files
            .iter()
            .filter(|file| !file.staged && !file.untracked && !file.conflicted)
            .collect()
    }

    /// 未跟踪的条目。
    pub fn untracked(&self) -> Vec<&FileStatus> {
        self.files.iter().filter(|file| file.untracked).collect()
    }

    /// 冲突（未合并）条目。
    pub fn conflicted(&self) -> Vec<&FileStatus> {
        self.files.iter().filter(|file| file.conflicted).collect()
    }

    /// 用一条路径找条目（`path` 与 porcelain 输出的路径逐字比较）。
    pub fn find(&self, path: &str) -> Option<&FileStatus> {
        self.files.iter().find(|file| file.path == path)
    }
}

/// 单个文件的变更状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    /// 相对仓库根的路径（斜杠分隔）。
    pub path: String,
    /// 重命名/复制前的原路径。
    pub old_path: Option<String>,
    /// 索引侧状态字母（`.` 表示无改动，`?` 表示未跟踪，冲突条目为 `U`/`A`/`D`）。
    pub index_status: char,
    /// 工作区侧状态字母。
    pub worktree_status: char,
    /// 索引里有改动（已暂存）。
    pub staged: bool,
    /// 未被 git 跟踪。
    pub untracked: bool,
    /// 存在未解决的合并冲突。
    pub conflicted: bool,
}

impl FileStatus {
    /// 两字母状态摘要，例如 `M ` / ` M` / `??` / `UU` —— 与 `git status --short` 一致。
    pub fn summary(&self) -> String {
        format!("{}{}", self.index_status, self.worktree_status)
    }

    /// 是否重命名或复制条目。
    pub fn is_rename(&self) -> bool {
        self.old_path.is_some()
    }
}

/// 解析 `git status --porcelain=v2 --branch` 的输出。
///
/// 未知记录类型直接报错而不是跳过：漏掉一种记录意味着 UI 会**静默**地少显示一个文件，
/// 那比一条明确的解析错误难查得多。
pub fn parse_status(text: &str) -> GitResult<RepoStatus> {
    let mut status = RepoStatus::default();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix("# ") {
            apply_header(&mut status, header);
            continue;
        }
        let kind = line.chars().next().unwrap_or(' ');
        match kind {
            '1' => status.files.push(parse_ordinary(line)?),
            '2' => status.files.push(parse_renamed(line)?),
            'u' => status.files.push(parse_unmerged(line)?),
            '?' => status.files.push(parse_untracked(line)),
            // `!` 是被忽略文件（仅在 --ignored 时出现），本 crate 不请求该信息。
            '!' => {}
            _ => {
                return Err(GitError::InvalidOutput {
                    context: "status --porcelain=v2".to_string(),
                    detail: format!("无法识别的记录：`{line}`"),
                });
            }
        }
    }
    Ok(status)
}

fn apply_header(status: &mut RepoStatus, header: &str) {
    if let Some(value) = header.strip_prefix("branch.oid ") {
        status.head = match value.trim() {
            "(initial)" | "" => None,
            oid => Some(oid.to_string()),
        };
        return;
    }
    if let Some(value) = header.strip_prefix("branch.head ") {
        let value = value.trim();
        if value == "(detached)" {
            status.detached = true;
            status.branch = None;
        } else {
            status.detached = false;
            status.branch = Some(value.to_string());
        }
        return;
    }
    if let Some(value) = header.strip_prefix("branch.upstream ") {
        status.upstream = Some(value.trim().to_string());
        return;
    }
    if let Some(value) = header.strip_prefix("branch.ab ") {
        for part in value.split_whitespace() {
            if let Some(count) = part.strip_prefix('+') {
                status.ahead = count.parse().unwrap_or(0);
            } else if let Some(count) = part.strip_prefix('-') {
                status.behind = count.parse().unwrap_or(0);
            }
        }
    }
}

fn split_xy(field: &str) -> (char, char) {
    let mut chars = field.chars();
    let index = chars.next().unwrap_or('.');
    let worktree = chars.next().unwrap_or('.');
    (index, worktree)
}

fn parse_ordinary(line: &str) -> GitResult<FileStatus> {
    // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
    let fields: Vec<&str> = line.splitn(9, ' ').collect();
    let (index_status, worktree_status) = split_xy(fields.get(1).copied().unwrap_or(".."));
    let path = fields.get(8).copied().unwrap_or_default();
    if path.is_empty() {
        return Err(GitError::InvalidOutput {
            context: "status --porcelain=v2".to_string(),
            detail: format!("普通条目缺少路径：`{line}`"),
        });
    }
    Ok(FileStatus {
        path: unquote_path(path),
        old_path: None,
        index_status,
        worktree_status,
        staged: index_status != '.',
        untracked: false,
        conflicted: false,
    })
}

fn parse_renamed(line: &str) -> GitResult<FileStatus> {
    // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\t<origPath>
    let fields: Vec<&str> = line.splitn(10, ' ').collect();
    let (index_status, worktree_status) = split_xy(fields.get(1).copied().unwrap_or(".."));
    let tail = fields.get(9).copied().unwrap_or_default();
    // 引号里的路径不会包含裸制表符（制表符会被转义成 `\t`），所以第一个裸 `\t` 就是分隔符。
    let (new_path, old_path) = match tail.split_once('\t') {
        Some((new_path, old_path)) => (new_path, Some(unquote_path(old_path))),
        None => (tail, None),
    };
    if new_path.is_empty() {
        return Err(GitError::InvalidOutput {
            context: "status --porcelain=v2".to_string(),
            detail: format!("重命名条目缺少路径：`{line}`"),
        });
    }
    Ok(FileStatus {
        path: unquote_path(new_path),
        old_path,
        index_status,
        worktree_status,
        staged: index_status != '.',
        untracked: false,
        conflicted: false,
    })
}

fn parse_unmerged(line: &str) -> GitResult<FileStatus> {
    // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
    let fields: Vec<&str> = line.splitn(11, ' ').collect();
    let (index_status, worktree_status) = split_xy(fields.get(1).copied().unwrap_or("UU"));
    let path = fields.get(10).copied().unwrap_or_default();
    if path.is_empty() {
        return Err(GitError::InvalidOutput {
            context: "status --porcelain=v2".to_string(),
            detail: format!("冲突条目缺少路径：`{line}`"),
        });
    }
    Ok(FileStatus {
        path: unquote_path(path),
        old_path: None,
        index_status,
        worktree_status,
        // 冲突条目单独成组：索引里躺着三个阶段，说它「已暂存」只会误导用户。
        staged: false,
        untracked: false,
        conflicted: true,
    })
}

fn parse_untracked(line: &str) -> FileStatus {
    let path = line.strip_prefix("? ").unwrap_or(line);
    FileStatus {
        path: unquote_path(path),
        old_path: None,
        index_status: '?',
        worktree_status: '?',
        staged: false,
        untracked: true,
        conflicted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试内的统一结果类型：红线同样禁止测试里的 `unwrap` / `expect`，
    /// 因此所有取值都走 `?`，失败信息由 `&str` → `Box<dyn Error>` 的转换承载。
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const SAMPLE: &str = concat!(
        "# branch.oid 6d05572a1b2c3d4e5f\n",
        "# branch.head main\n",
        "# branch.upstream origin/main\n",
        "# branch.ab +2 -3\n",
        "1 M. N... 100644 100644 100644 aaa bbb src/main.rs\n",
        "1 .M N... 100644 100644 100644 aaa bbb 文档/说明.md\n",
        "2 R. N... 100644 100644 100644 aaa bbb R100 新名字.txt\t旧名字.txt\n",
        "u UU N... 100644 100644 100644 100644 aaa bbb ccc 冲突.txt\n",
        "? 未跟踪.txt\n",
    );

    #[test]
    fn parses_branch_headers_and_ab_counts() -> TestResult {
        let status = parse_status(SAMPLE)?;
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.upstream.as_deref(), Some("origin/main"));
        assert_eq!(status.ahead, 2);
        assert_eq!(status.behind, 3);
        assert!(!status.detached);
        assert_eq!(status.files.len(), 5);
        Ok(())
    }

    #[test]
    fn groups_staged_unstaged_untracked_and_conflicted() -> TestResult {
        let status = parse_status(SAMPLE)?;
        assert_eq!(status.staged().len(), 2);
        assert_eq!(status.unstaged().len(), 1);
        assert_eq!(status.untracked().len(), 1);
        assert_eq!(status.conflicted().len(), 1);
        let conflicted = status.conflicted().first().map(|file| file.path.clone());
        assert_eq!(conflicted.as_deref(), Some("冲突.txt"));
        Ok(())
    }

    #[test]
    fn keeps_rename_source_path() -> TestResult {
        let status = parse_status(SAMPLE)?;
        let renamed = status.find("新名字.txt").ok_or("应存在重命名条目")?;
        assert_eq!(renamed.old_path.as_deref(), Some("旧名字.txt"));
        assert!(renamed.is_rename());
        assert_eq!(renamed.summary(), "R.");
        Ok(())
    }

    #[test]
    fn detached_head_has_no_branch_name() -> TestResult {
        let text = "# branch.oid abc123\n# branch.head (detached)\n";
        let status = parse_status(text)?;
        assert!(status.detached);
        assert!(status.branch.is_none());
        assert_eq!(status.head.as_deref(), Some("abc123"));
        Ok(())
    }

    #[test]
    fn unborn_head_has_no_oid() -> TestResult {
        let text = "# branch.oid (initial)\n# branch.head main\n";
        let status = parse_status(text)?;
        assert!(status.head.is_none());
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert!(status.is_clean());
        Ok(())
    }

    #[test]
    fn unknown_record_is_an_error_not_a_silent_skip() -> TestResult {
        let Err(error) = parse_status("X 未知记录\n") else {
            return Err("未知记录必须报错".into());
        };
        assert_eq!(error.kind(), crate::error::GitErrorKind::InvalidOutput);
        Ok(())
    }
}
