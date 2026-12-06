//! 仓库句柄：定位、状态、暂存、提交、分支、错误包装。

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
// 超时测试只在 unix 跑（见 `real_runner_enforces_the_timeout` 的说明），
// Windows 上这个导入会是未使用的。
#[cfg(unix)]
use std::time::Duration;

use agents_git::{CommandInvocation, CommandRunner, GitErrorKind, GitRepo, RealCommandRunner};
use common::{FailingRunner, TempRepo, TestResult};

fn paths(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn open_and_discover_find_the_repository_root() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    assert_eq!(repo.root(), fixture.path.canonicalize()?);

    // 子目录上 `open` 必须失败（它不是工作树根），`discover` 必须成功。
    let nested = fixture.path.join("src");
    assert!(GitRepo::open(&nested).is_err());
    let discovered = GitRepo::discover(&nested)?;
    assert_eq!(discovered.root(), repo.root());

    let missing = fixture.temp_root().join("没有这个目录");
    assert_eq!(
        GitRepo::discover(&missing)
            .map(|_| ())
            .map_err(|e| e.kind()),
        Err(GitErrorKind::NotARepository)
    );
    Ok(())
}

#[test]
fn status_reports_branch_and_clean_tree() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let status = fixture.open()?.status()?;
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(!status.detached);
    assert!(status.is_clean());
    assert_eq!(status.ahead, 0);
    assert_eq!(status.behind, 0);
    assert!(status.head.is_some());
    Ok(())
}

#[test]
fn status_groups_staged_unstaged_and_untracked_changes() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;

    fixture.write("README.md", "# 示例项目\n\n改过的第一行。\n")?;
    fixture.write("新文件.txt", "内容\n")?;
    repo.stage(&paths(&["README.md"]))?;

    let status = repo.status()?;
    assert_eq!(status.staged().len(), 1);
    assert_eq!(status.untracked().len(), 1);
    let staged = status.staged().first().map(|file| file.path.clone());
    assert_eq!(staged.as_deref(), Some("README.md"));
    assert_eq!(
        status.staged().first().map(|file| file.summary()),
        Some("M.".to_string())
    );
    Ok(())
}

#[test]
fn status_reports_conflicts_after_a_failed_merge() -> TestResult {
    let fixture = TempRepo::seeded()?;
    fixture.git(&["checkout", "-b", "feature"])?;
    fixture.write("README.md", "# 示例项目\n\n分支版本。\n")?;
    fixture.commit_all("分支改动")?;
    fixture.git(&["checkout", "main"])?;
    fixture.write("README.md", "# 示例项目\n\n主干版本。\n")?;
    fixture.commit_all("主干改动")?;

    let code = fixture.git_raw(&["merge", "feature"])?;
    assert_ne!(code, 0, "两条分支改了同一行，合并必须失败");

    let repo = fixture.open()?;
    let status = repo.status()?;
    assert_eq!(status.conflicted().len(), 1);
    assert_eq!(repo.conflicted_files()?, vec!["README.md".to_string()]);
    Ok(())
}

#[test]
fn status_reports_ahead_and_behind_against_upstream() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let bare = fixture.temp_root().join("origin.git");
    let status = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()?;
    assert!(status.success(), "创建裸仓库失败");

    fixture.git(&["remote", "add", "origin", &bare.display().to_string()])?;
    fixture.git(&["push", "-u", "origin", "main"])?;
    fixture.write("README.md", "# 示例项目\n\n本地领先一次。\n")?;
    fixture.commit_all("本地提交")?;

    let repo = fixture.open()?;
    let status = repo.status()?;
    assert_eq!(status.ahead, 1);
    assert_eq!(status.behind, 0);
    assert_eq!(status.upstream.as_deref(), Some("origin/main"));
    Ok(())
}

#[test]
fn stage_and_commit_returns_commit_info() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    let first = repo.last_commit()?.sha;
    assert_eq!(first.len(), 40);
    assert_eq!(repo.last_commit()?.summary, "初始提交");

    fixture.write("src/main.rs", "fn main() {\n    println!(\"改过\");\n}\n")?;
    repo.stage(&paths(&["src/main.rs"]))?;
    let info = repo.commit("修改问候语", false)?;
    assert_ne!(info.sha, first, "提交后 sha 必须变化");
    assert_eq!(info.summary, "修改问候语");
    assert_eq!(info.short_sha().len(), 7);
    assert_eq!(repo.last_commit()?.sha, info.sha);

    // 历史按新到旧。
    let history = repo.log(10)?;
    assert_eq!(history.len(), 2);
    assert_eq!(
        history.first().map(|c| c.summary.clone()),
        Some("修改问候语".to_string())
    );
    Ok(())
}

#[test]
fn commit_with_sign_off_adds_the_trailer() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("说明.txt", "内容\n")?;
    repo.stage(&paths(&["说明.txt"]))?;
    repo.commit("带签署的提交", true)?;
    let body = fixture.git(&["log", "-1", "--format=%B"])?;
    assert!(body.contains("Signed-off-by:"), "实际提交信息：{body}");
    Ok(())
}

#[test]
fn stage_all_includes_deletions() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    std::fs::remove_file(fixture.path.join("README.md"))?;
    repo.stage_all()?;
    let status = repo.status()?;
    let deleted = status.find("README.md").ok_or("缺少删除条目")?;
    assert_eq!(deleted.index_status, 'D');
    assert!(deleted.staged);
    Ok(())
}

#[test]
fn unstage_restores_the_index_entry() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "改过了\n")?;
    repo.stage(&paths(&["README.md"]))?;
    assert_eq!(repo.status()?.staged().len(), 1);

    repo.unstage(&paths(&["README.md"]))?;
    let status = repo.status()?;
    assert_eq!(status.staged().len(), 0);
    assert_eq!(status.unstaged().len(), 1);
    Ok(())
}

#[test]
fn unstage_works_before_the_first_commit() -> TestResult {
    let fixture = TempRepo::init()?;
    let repo = fixture.open()?;
    fixture.write("a.txt", "内容\n")?;
    repo.stage(&paths(&["a.txt"]))?;
    assert_eq!(repo.status()?.staged().len(), 1);

    // 空仓库没有 HEAD，`git reset` 会失败，实现必须退回 `git rm --cached`。
    repo.unstage(&paths(&["a.txt"]))?;
    let status = repo.status()?;
    assert_eq!(status.staged().len(), 0);
    assert_eq!(status.untracked().len(), 1);
    Ok(())
}

#[test]
fn commit_rejects_empty_message_and_empty_index() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;

    let empty_message = repo.commit("   ", false).map(|_| ()).map_err(|e| e.kind());
    assert_eq!(empty_message, Err(GitErrorKind::InvalidArgument));

    // 没有任何暂存内容时也要给出明确错误，而不是让 `git commit` 的英文输出漏给用户。
    let nothing_staged = repo.commit("随便", false).map(|_| ()).map_err(|e| e.kind());
    assert_eq!(nothing_staged, Err(GitErrorKind::InvalidArgument));

    let empty_paths = repo.stage(&[]).map_err(|e| e.kind());
    assert_eq!(empty_paths, Err(GitErrorKind::InvalidArgument));
    Ok(())
}

#[test]
fn branches_list_marks_the_current_branch() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    let branches = repo.branches()?;
    assert_eq!(branches.len(), 1);
    let main = branches.first().ok_or("缺少 main 分支")?;
    assert_eq!(main.name, "main");
    assert!(main.is_current);
    assert!(main.head.is_some());
    assert_eq!(repo.current_branch()?.as_deref(), Some("main"));
    Ok(())
}

#[test]
fn create_checkout_and_delete_branch() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;

    repo.create_branch("feature/a")?;
    assert_eq!(repo.branches()?.len(), 2);
    let duplicate = repo.create_branch("feature/a").map_err(|e| e.kind());
    assert_eq!(duplicate, Err(GitErrorKind::BranchExists));

    repo.checkout_branch("feature/a")?;
    assert_eq!(repo.current_branch()?.as_deref(), Some("feature/a"));

    // 当前分支禁止删除。
    let current = repo.delete_branch("feature/a", false).map_err(|e| e.kind());
    assert_eq!(current, Err(GitErrorKind::InvalidArgument));

    repo.checkout_branch("main")?;
    repo.delete_branch("feature/a", false)?;
    assert_eq!(repo.branches()?.len(), 1);

    let missing = repo
        .delete_branch("没有这个分支", false)
        .map_err(|e| e.kind());
    assert_eq!(missing, Err(GitErrorKind::BranchNotFound));
    assert_eq!(
        repo.checkout_branch("没有这个分支").map_err(|e| e.kind()),
        Err(GitErrorKind::BranchNotFound)
    );
    Ok(())
}

#[test]
fn invalid_branch_names_are_rejected_before_touching_git() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    for name in ["", "  ", "-d", "带 空格", "a..b", "a~b"] {
        let result = repo.create_branch(name).map_err(|e| e.kind());
        assert_eq!(
            result,
            Err(GitErrorKind::InvalidArgument),
            "分支名 {name:?}"
        );
    }
    Ok(())
}

#[test]
fn command_failure_carries_the_command_and_output() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let runner = Arc::new(FailingRunner {
        subcommand: "status".to_string(),
        code: 128,
        stderr: "致命错误：索引损坏".to_string(),
    });
    let repo = GitRepo::open_with_runner(&fixture.path, runner)?;
    let Err(error) = repo.status() else {
        return Err("status 必须失败".into());
    };
    assert_eq!(error.kind(), GitErrorKind::Command);
    let message = error.to_string();
    assert!(message.contains("status"), "错误信息应包含命令：{message}");
    assert!(
        message.contains("索引损坏"),
        "错误信息应包含 stderr：{message}"
    );
    assert!(message.contains("128"), "错误信息应包含退出码：{message}");
    Ok(())
}

// 只在 unix 跑：靠 `/bin/sh -c "sleep 5"` 制造可控的超时。Windows 上要换成
// `cmd /C timeout /T 5`，但 `Runner` 把 stdin 接成 `Stdio::null()`，`timeout` 在输入
// 被重定向时会直接报错退出，测不出「超时」这条路径，所以不补 Windows 版本。
#[cfg(unix)]
#[test]
fn real_runner_enforces_the_timeout() -> TestResult {
    let runner = RealCommandRunner::with_timeout(Duration::from_millis(200));
    let invocation = CommandInvocation::new("/bin/sh", std::env::temp_dir())
        .arg("-c")
        .arg("sleep 5");
    let Err(error) = runner.run(&invocation) else {
        return Err("应当超时".into());
    };
    assert_eq!(error.kind(), GitErrorKind::Timeout);
    assert!(error.to_string().contains("超时"));
    Ok(())
}

#[test]
fn runner_captures_stdout_stderr_and_exit_code() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let runner = RealCommandRunner::new();
    let invocation = CommandInvocation::new("git", &fixture.path)
        .arg("rev-parse")
        .arg("--abbrev-ref")
        .arg("HEAD");
    let output = runner.run(&invocation)?;
    assert!(output.success());
    assert_eq!(output.stdout.trim(), "main");

    let missing = CommandInvocation::new("git", &fixture.path)
        .arg("worktree")
        .arg("remove")
        .arg("/绝对不存在的路径");
    let output = runner.run(&missing)?;
    assert!(!output.success());
    assert!(!output.stderr.trim().is_empty());
    Ok(())
}

#[test]
fn resolve_path_blocks_escapes_but_allows_repo_relative_ones() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    let inside = repo.resolve_path(Path::new("src/main.rs"))?;
    assert!(inside.ends_with("src/main.rs"));
    assert!(inside.starts_with(repo.root()));

    let escaped = repo
        .resolve_path(Path::new("../外面的文件.txt"))
        .map(|_| ())
        .map_err(|e| e.kind());
    assert_eq!(escaped, Err(GitErrorKind::PathOutsideRoot));

    let absolute_escape = repo
        .resolve_path(fixture.temp_root())
        .map(|_| ())
        .map_err(|e| e.kind());
    assert_eq!(absolute_escape, Err(GitErrorKind::PathOutsideRoot));

    assert_eq!(repo.repo_relative(Path::new("src/main.rs"))?, "src/main.rs");
    assert_eq!(repo.repo_relative(Path::new("."))?, ".");
    Ok(())
}

#[test]
fn discard_reverts_unstaged_files_and_deletes_untracked_ones() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n未暂存的改动。\n")?;
    fixture.write("草稿.txt", "还没被跟踪\n")?;

    repo.discard(&paths(&["README.md", "草稿.txt"]))?;
    assert_eq!(
        std::fs::read_to_string(fixture.path.join("README.md"))?,
        "# 示例项目\n\n第一行。\n"
    );
    assert!(!fixture.path.join("草稿.txt").exists());
    assert!(repo.status()?.is_clean());
    Ok(())
}

#[test]
fn discard_never_touches_staged_content() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n准备提交的改动。\n")?;
    repo.stage(&paths(&["README.md"]))?;

    // 暂存区内容与工作区一致时，discard 只能 checkout 已暂存版本，不能把它退回 HEAD。
    repo.discard(&paths(&["README.md"]))?;
    let status = repo.status()?;
    assert!(status
        .files
        .iter()
        .any(|file| file.path == "README.md" && file.staged));
    assert_eq!(
        std::fs::read_to_string(fixture.path.join("README.md"))?,
        "# 示例项目\n\n准备提交的改动。\n"
    );
    Ok(())
}

#[test]
fn discard_refuses_conflicted_paths() -> TestResult {
    let fixture = TempRepo::seeded()?;
    fixture.git(&["checkout", "-b", "feature"])?;
    fixture.write("README.md", "# 示例项目\n\n分支版本。\n")?;
    fixture.commit_all("分支改动")?;
    fixture.git(&["checkout", "main"])?;
    fixture.write("README.md", "# 示例项目\n\n主干版本。\n")?;
    fixture.commit_all("主干改动")?;
    let code = fixture.git_raw(&["merge", "feature"])?;
    assert_ne!(code, 0, "两条分支改了同一行，合并必须失败");

    let repo = fixture.open()?;
    let Err(error) = repo.discard(&paths(&["README.md"])) else {
        panic!("冲突文件不能丢弃");
    };
    assert!(
        error.to_string().contains("合并冲突"),
        "错误要说明冲突原因：{error}"
    );
    assert_eq!(
        repo.conflicted_files()?,
        vec!["README.md".to_string()],
        "拒绝后冲突现场必须保持原样"
    );
    Ok(())
}

#[test]
fn unstage_all_moves_everything_back_to_the_working_tree() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n改一下。\n")?;
    fixture.write("新增.txt", "新文件\n")?;
    repo.stage_all()?;
    assert!(repo.status()?.staged().len() >= 2);

    repo.unstage_all()?;
    let status = repo.status()?;
    assert_eq!(status.staged().len(), 0);
    assert!(status.files.iter().any(|file| file.path == "README.md"));
    assert!(status
        .files
        .iter()
        .any(|file| file.path == "新增.txt" && file.untracked));
    Ok(())
}
