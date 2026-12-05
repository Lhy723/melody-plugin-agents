//! 冲突块解析与逐块写回：三种选择、多块、CRLF、diff3、越界。

mod common;

use std::fs;
use std::path::Path;

use agents_git::{GitErrorKind, ResolveChoice};
use common::{TempRepo, TestResult};

/// 制造一个真实的合并冲突（`README.md` 第 3 行两边都改过）。
fn conflicted_repo() -> TestResult<TempRepo> {
    let fixture = TempRepo::seeded()?;
    fixture.git(&["checkout", "-b", "feature"])?;
    fixture.write("README.md", "# 示例项目\n\n分支版本。\n")?;
    fixture.commit_all("分支改动")?;
    fixture.git(&["checkout", "main"])?;
    fixture.write("README.md", "# 示例项目\n\n主干版本。\n")?;
    fixture.commit_all("主干改动")?;
    let code = fixture.git_raw(&["merge", "feature"])?;
    if code == 0 {
        return Err("合并本应冲突".into());
    }
    Ok(fixture)
}

fn read(fixture: &TempRepo, relative: &str) -> TestResult<String> {
    Ok(fs::read_to_string(fixture.path.join(relative))?)
}

#[test]
fn conflict_hunks_describe_the_merge_conflict() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;
    let hunks = repo.conflict_hunks(Path::new("README.md"))?;
    assert_eq!(hunks.len(), 1);
    let hunk = hunks.first().ok_or("缺少冲突块")?;
    assert_eq!(hunk.index, 0);
    assert_eq!(hunk.ours_label, "HEAD");
    assert_eq!(hunk.theirs_label, "feature");
    assert_eq!(hunk.ours, "主干版本。");
    assert_eq!(hunk.theirs, "分支版本。");
    assert!(hunk.base.is_none());
    assert_eq!(hunk.start_line, 3);
    Ok(())
}

#[test]
fn resolve_hunk_writes_ours() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;
    let outcome = repo.resolve_hunk(Path::new("README.md"), 0, ResolveChoice::Ours)?;
    assert_eq!(outcome.choice, ResolveChoice::Ours);
    assert_eq!(outcome.remaining_conflicts, 0);
    assert!(outcome.is_fully_resolved());
    assert_eq!(read(&fixture, "README.md")?, "# 示例项目\n\n主干版本。\n");
    Ok(())
}

#[test]
fn resolve_hunk_writes_theirs() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;
    let outcome = repo.resolve_hunk(Path::new("README.md"), 0, ResolveChoice::Theirs)?;
    assert_eq!(outcome.remaining_conflicts, 0);
    assert_eq!(read(&fixture, "README.md")?, "# 示例项目\n\n分支版本。\n");
    Ok(())
}

#[test]
fn resolve_hunk_writes_both() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;
    let outcome = repo.resolve_hunk(Path::new("README.md"), 0, ResolveChoice::Both)?;
    assert_eq!(outcome.remaining_conflicts, 0);
    assert_eq!(
        read(&fixture, "README.md")?,
        "# 示例项目\n\n主干版本。\n分支版本。\n"
    );
    Ok(())
}

#[test]
fn resolve_hunk_keeps_the_other_hunks_intact() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let content = concat!(
        "头部\n",
        "<<<<<<< HEAD\n",
        "我们的甲\n",
        "=======\n",
        "对方的甲\n",
        ">>>>>>> 另一个分支\n",
        "中间\n",
        "<<<<<<< HEAD\n",
        "我们的乙\n",
        "=======\n",
        "对方的乙\n",
        ">>>>>>> 另一个分支\n",
        "尾部\n",
    );
    fixture.write("冲突.txt", content)?;
    let repo = fixture.open()?;

    let hunks = repo.conflict_hunks(Path::new("冲突.txt"))?;
    assert_eq!(hunks.len(), 2);

    let outcome = repo.resolve_hunk(Path::new("冲突.txt"), 1, ResolveChoice::Theirs)?;
    assert_eq!(outcome.total_conflicts, 2);
    assert_eq!(outcome.remaining_conflicts, 1);
    assert_eq!(
        read(&fixture, "冲突.txt")?,
        concat!(
            "头部\n",
            "<<<<<<< HEAD\n",
            "我们的甲\n",
            "=======\n",
            "对方的甲\n",
            ">>>>>>> 另一个分支\n",
            "中间\n",
            "对方的乙\n",
            "尾部\n",
        )
    );

    // 第二个块解决完之后就干净了。
    let outcome = repo.resolve_hunk(Path::new("冲突.txt"), 0, ResolveChoice::Ours)?;
    assert_eq!(outcome.remaining_conflicts, 0);
    assert!(read(&fixture, "冲突.txt")?.contains("我们的甲"));
    Ok(())
}

#[test]
fn resolve_hunk_preserves_crlf_line_endings() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let content = concat!(
        "头部\r\n",
        "<<<<<<< HEAD\r\n",
        "我们的甲\r\n",
        "我们的乙\r\n",
        "=======\r\n",
        "对方的甲\r\n",
        ">>>>>>> 另一个分支\r\n",
        "尾部\r\n",
    );
    fixture.write("crlf.txt", content)?;
    let repo = fixture.open()?;

    repo.resolve_hunk(Path::new("crlf.txt"), 0, ResolveChoice::Both)?;
    let text = read(&fixture, "crlf.txt")?;
    assert_eq!(text, "头部\r\n我们的甲\r\n我们的乙\r\n对方的甲\r\n尾部\r\n");
    assert!(!text.contains("\n\n"), "不应出现 LF 混入");
    Ok(())
}

#[test]
fn resolve_hunk_handles_diff3_base_sections() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let content = concat!(
        "<<<<<<< HEAD\n",
        "我方\n",
        "||||||| merged common ancestors\n",
        "公共祖先\n",
        "=======\n",
        "他方\n",
        ">>>>>>> feature\n",
    );
    fixture.write("diff3.txt", content)?;
    let repo = fixture.open()?;

    let hunks = repo.conflict_hunks(Path::new("diff3.txt"))?;
    let hunk = hunks.first().ok_or("缺少冲突块")?;
    assert_eq!(hunk.base.as_deref(), Some("公共祖先"));
    assert_eq!(hunk.base_label.as_deref(), Some("merged common ancestors"));

    repo.resolve_hunk(Path::new("diff3.txt"), 0, ResolveChoice::Ours)?;
    assert_eq!(read(&fixture, "diff3.txt")?, "我方\n");
    Ok(())
}

#[test]
fn resolve_hunk_rejects_out_of_range_and_plain_files() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;

    let out_of_range = repo
        .resolve_hunk(Path::new("README.md"), 5, ResolveChoice::Ours)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(out_of_range, Err(GitErrorKind::HunkOutOfRange));

    let plain = repo
        .resolve_hunk(Path::new("src/main.rs"), 0, ResolveChoice::Ours)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(plain, Err(GitErrorKind::NoConflictMarkers));

    let missing = repo
        .resolve_hunk(Path::new("没有这个文件.txt"), 0, ResolveChoice::Ours)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(missing, Err(GitErrorKind::InvalidArgument));

    let outside = repo
        .resolve_hunk(Path::new("../外面.txt"), 0, ResolveChoice::Ours)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(outside, Err(GitErrorKind::PathOutsideRoot));
    Ok(())
}

#[test]
fn resolving_all_hunks_allows_the_merge_to_continue() -> TestResult {
    let fixture = conflicted_repo()?;
    let repo = fixture.open()?;
    assert_eq!(repo.conflicted_files()?.len(), 1);

    repo.resolve_hunk(Path::new("README.md"), 0, ResolveChoice::Both)?;
    // 冲突标记消失后 `git add` 就能继续合并。
    repo.stage(&["README.md".to_string()])?;
    assert!(repo.conflicted_files()?.is_empty());
    assert!(repo.has_staged_changes()?);
    Ok(())
}
