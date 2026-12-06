//! Worktree 生命周期：新建 / 复用 / 拒绝 / 移除 / 路径授权。

mod common;

use std::path::Path;

use agents_git::GitErrorKind;
use common::{TempRepo, TestResult};

#[test]
fn create_worktree_with_a_new_branch() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let target = fixture.temp_root().join("wt-新分支");

    let worktree = repo.create_worktree("feature/one", &target, None)?;
    assert_eq!(worktree.branch.as_deref(), Some("feature/one"));
    assert!(!worktree.is_main);
    assert_eq!(worktree.path.canonicalize()?, target.canonicalize()?);
    assert!(
        target.join("README.md").exists(),
        "新 Worktree 必须是真的检出"
    );
    assert_eq!(repo.list_worktrees()?.len(), 2);
    Ok(())
}

#[test]
fn create_worktree_reuses_an_existing_branch() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    repo.create_branch("feature/reuse")?;
    let target = fixture.temp_root().join("wt-复用");

    // base = None 且分支已存在 → 复用（把该分支检出到新 Worktree）。
    let worktree = repo.create_worktree("feature/reuse", &target, None)?;
    assert_eq!(worktree.branch.as_deref(), Some("feature/reuse"));
    assert!(target.exists());
    Ok(())
}

#[test]
fn create_worktree_rejects_existing_branch_when_base_is_given() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let target = fixture.temp_root().join("wt-冲突");

    // base = Some(..) 表示「从该基点开新分支」，分支已存在属于矛盾指令。
    let result = repo
        .create_worktree("main", &target, Some("HEAD"))
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(GitErrorKind::BranchExists));
    assert!(!target.exists());
    Ok(())
}

#[test]
fn create_worktree_creates_from_the_requested_base() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let first = repo.last_commit()?.sha;
    fixture.write("第二个.txt", "内容\n")?;
    fixture.commit_all("第二个提交")?;

    let target = fixture.temp_root().join("wt-基点");
    let worktree = repo.create_worktree("feature/from-base", &target, Some(&first))?;
    assert_eq!(worktree.head.as_deref(), Some(first.as_str()));
    assert!(
        !target.join("第二个.txt").exists(),
        "基点之后的文件不应出现"
    );
    Ok(())
}

#[test]
fn create_worktree_rejects_paths_outside_the_authorized_roots() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let outside = fixture
        .temp_root()
        .parent()
        .map(|parent| parent.join("越界-wt"));
    let Some(outside) = outside else {
        return Err("临时目录没有父目录".into());
    };
    let result = repo
        .create_worktree("feature/x", &outside, None)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(GitErrorKind::PathOutsideRoot));
    Ok(())
}

#[test]
fn worktree_paths_must_be_absolute_and_free_of_parent_components() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;

    let relative = repo
        .worktree_target(Path::new("相对/wt"))
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(relative, Err(GitErrorKind::InvalidArgument));

    let escaping = fixture.temp_root().join("a/../wt");
    let escaped = repo
        .worktree_target(&escaping)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(escaped, Err(GitErrorKind::InvalidArgument));

    // 仓库根本身不能当 Worktree 目标。
    let root = repo
        .worktree_target(repo.root())
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(root, Err(GitErrorKind::InvalidArgument));
    Ok(())
}

#[test]
fn remove_worktree_requires_force_when_dirty() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let target = fixture.temp_root().join("wt-脏");
    repo.create_worktree("feature/dirty", &target, None)?;
    std::fs::write(target.join("未提交.txt"), "内容\n")?;

    let refused = repo
        .remove_worktree(&target, false)
        .map_err(|error| error.kind());
    assert_eq!(refused, Err(GitErrorKind::WorktreeDirty));
    assert!(target.exists(), "拒绝后目录必须还在");

    repo.remove_worktree(&target, true)?;
    assert!(!target.exists());
    assert_eq!(repo.list_worktrees()?.len(), 1);
    // 分支不跟着 Worktree 一起消失：去留由调用方决定。
    assert!(repo.branch_exists("feature/dirty")?);
    Ok(())
}

#[test]
fn remove_worktree_reports_unknown_paths_and_protects_the_main_one() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;

    let missing = fixture.temp_root().join("没有这个-wt");
    let result = repo
        .remove_worktree(&missing, false)
        .map_err(|error| error.kind());
    assert_eq!(result, Err(GitErrorKind::WorktreeNotFound));

    let main = repo
        .remove_worktree(repo.root(), false)
        .map_err(|error| error.kind());
    assert_eq!(main, Err(GitErrorKind::InvalidArgument));
    Ok(())
}

#[test]
fn remove_worktree_prunes_a_directory_deleted_by_hand() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let target = fixture.temp_root().join("wt-被删");
    repo.create_worktree("feature/prune", &target, None)?;
    std::fs::remove_dir_all(&target)?;

    repo.remove_worktree(&target, false)?;
    assert_eq!(repo.list_worktrees()?.len(), 1);
    Ok(())
}

#[test]
fn list_worktrees_marks_the_main_worktree_first() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let entries = repo.list_worktrees()?;
    assert_eq!(entries.len(), 1);
    let main = entries.first().ok_or("缺少主工作区")?;
    assert!(main.is_main);
    assert_eq!(main.branch.as_deref(), Some("main"));
    assert!(main.exists_on_disk());
    assert!(!main.detached);
    Ok(())
}

#[test]
fn branch_already_checked_out_elsewhere_is_reported() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let first = fixture.temp_root().join("wt-一");
    repo.create_worktree("feature/shared", &first, None)?;

    let second = fixture.temp_root().join("wt-二");
    let result = repo
        .create_worktree("feature/shared", &second, None)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(GitErrorKind::InvalidArgument));
    Ok(())
}

#[test]
fn worktree_dirty_reports_uncommitted_changes() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open_with_worktree_root()?;
    let target = fixture.temp_root().join("dirty-check");
    repo.create_worktree("agents/dirty-check", &target, None)?;
    assert!(!repo.worktree_dirty(&target)?);

    std::fs::write(target.join("README.md"), "未提交的改动\n")?;
    assert!(repo.worktree_dirty(&target)?);
    assert!(repo.remove_worktree(&target, false).is_err());
    repo.remove_worktree(&target, true)?;
    Ok(())
}
