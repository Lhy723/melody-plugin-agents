//! Diff 解析、并排对齐与 unified 还原。

mod common;

use agents_git::{DiffStatus, SideRowKind};
use common::{TempRepo, TestResult};

#[test]
fn diff_worktree_parses_hunks_and_line_numbers() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n改过的一行。\n")?;

    let diffs = repo.diff_worktree(None)?;
    assert_eq!(diffs.len(), 1);
    let file = diffs.find("README.md").ok_or("缺少 README 条目")?;
    assert_eq!(file.status, DiffStatus::Modified);
    assert!(!file.binary);
    assert_eq!(file.old_path, None);

    let hunk = file.hunks.first().ok_or("缺少 hunk")?;
    assert_eq!(hunk.old_start, 1);
    assert_eq!(hunk.new_start, 1);
    assert_eq!(file.added_lines(), 1);
    assert_eq!(file.removed_lines(), 1);
    assert_eq!(diffs.added_lines(), 1);
    assert_eq!(diffs.removed_lines(), 1);

    let edited = hunk
        .lines
        .iter()
        .find(|line| line.text == "改过的一行。")
        .ok_or("缺少新增行")?;
    assert_eq!(edited.kind, agents_git::DiffLineKind::Added);
    Ok(())
}

#[test]
fn diff_worktree_limits_to_the_given_path() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 改过\n")?;
    fixture.write("src/main.rs", "fn main() {}\n")?;

    let all = repo.diff_worktree(None)?;
    assert_eq!(all.len(), 2);

    let only = repo.diff_worktree(Some(std::path::Path::new("README.md")))?;
    assert_eq!(only.len(), 1);
    assert!(only.find("README.md").is_some());
    Ok(())
}

#[test]
fn diff_worktree_reports_deleted_files() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    std::fs::remove_file(fixture.path.join("README.md"))?;

    let diffs = repo.diff_worktree(None)?;
    let file = diffs.find("README.md").ok_or("缺少删除条目")?;
    assert_eq!(file.status, DiffStatus::Deleted);
    assert_eq!(file.removed_lines(), 3);
    assert_eq!(file.added_lines(), 0);
    Ok(())
}

#[test]
fn diff_staged_reports_added_and_renamed_files() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("新文件.txt", "第一行\n第二行\n")?;
    fixture.git(&["mv", "README.md", "说明.md"])?;
    repo.stage(&["新文件.txt".to_string()])?;

    let diffs = repo.diff_staged()?;
    let added = diffs.find("新文件.txt").ok_or("缺少新增条目")?;
    assert_eq!(added.status, DiffStatus::Added);
    assert_eq!(added.added_lines(), 2);

    let renamed = diffs.find("说明.md").ok_or("缺少重命名条目")?;
    assert_eq!(renamed.status, DiffStatus::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some("README.md"));
    assert_eq!(renamed.display_path(), "README.md → 说明.md");
    Ok(())
}

#[test]
fn diff_skips_binary_files() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    // 含 NUL 字节的内容会被 git 判定为二进制。
    fixture.write_bytes("图片.bin", &[0x00, 0x01, 0x02, 0xff, 0xfe, 0x00])?;
    fixture.git(&["add", "-A"])?;

    let diffs = repo.diff_staged()?;
    let file = diffs.find("图片.bin").ok_or("缺少二进制条目")?;
    assert!(file.binary);
    assert!(file.hunks.is_empty());
    assert_eq!(file.added_lines(), 0);
    Ok(())
}

#[test]
fn diff_against_compares_with_a_revision() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let previous = fixture.git(&["rev-parse", "HEAD"])?.trim().to_string();
    fixture.write("README.md", "# 示例项目\n\n新的第一行。\n")?;
    fixture.commit_all("改一行")?;

    let repo = fixture.open()?;
    let diffs = repo.diff_against(&previous)?;
    let file = diffs.find("README.md").ok_or("缺少 README 条目")?;
    assert_eq!(file.added_lines(), 1);
    assert_eq!(file.removed_lines(), 1);

    let bad_rev = repo
        .diff_against("--help")
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(bad_rev, Err(agents_git::GitErrorKind::InvalidArgument));
    Ok(())
}

#[test]
fn diff_handles_chinese_and_spaced_paths() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("文档/带 空格 的名字.md", "第一行\n")?;
    repo.stage(&["文档/带 空格 的名字.md".to_string()])?;

    let diffs = repo.diff_staged()?;
    assert!(
        diffs.find("文档/带 空格 的名字.md").is_some(),
        "实际路径：{:?}",
        diffs
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn side_by_side_aligns_replaced_lines_and_numbers_them() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n改过的一行。\n")?;
    let diffs = repo.diff_worktree(None)?;
    let file = diffs.find("README.md").ok_or("缺少 README 条目")?;

    let side = file.to_side_by_side();
    assert!(!side.is_empty());
    let changed = side
        .rows
        .iter()
        .find(|row| row.kind == SideRowKind::Changed)
        .ok_or("缺少变更行")?;
    assert_eq!(changed.left_text.as_deref(), Some("第一行。"));
    assert_eq!(changed.right_text.as_deref(), Some("改过的一行。"));
    assert_eq!(changed.left_no, Some(3));
    assert_eq!(changed.right_no, Some(3));
    assert_eq!(changed.hunk_index, 0);

    let context = side.rows.first().ok_or("缺少首行")?;
    assert_eq!(context.kind, SideRowKind::Context);
    assert_eq!(context.left_no, Some(1));
    Ok(())
}

#[test]
fn unified_text_round_trips_through_the_parser() -> TestResult {
    let fixture = TempRepo::seeded()?;
    let repo = fixture.open()?;
    fixture.write("README.md", "# 示例项目\n\n改过的一行。\n新增一行。\n")?;
    let first = repo.diff_worktree(None)?;

    let text = first.to_unified_text();
    assert!(text.contains("--- a/README.md"));
    assert!(text.contains("+++ b/README.md"));
    assert!(text.contains("@@ -1,3 +1,4 @@"));

    let second = agents_git::parse_unified_diff(&text);
    assert_eq!(first, second);
    Ok(())
}
