//! `MELODY_AUTHORIZED_DIRS` 白名单测试。

use std::error::Error;
use std::path::Path;

mod support;

use agents_acp::{AcpError, AuthorizedDirs};
use support::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

fn setup(tag: &str) -> Result<(TempDir, TempDir, AuthorizedDirs), Box<dyn Error>> {
    let allowed = TempDir::new(&format!("{tag}-allowed"))?;
    let outside = TempDir::new(&format!("{tag}-outside"))?;
    let dirs = AuthorizedDirs::new([allowed.path()]);
    Ok((allowed, outside, dirs))
}

#[test]
fn reads_inside_authorized_dir() -> TestResult {
    let (allowed, _outside, dirs) = setup("read-ok")?;
    let file = allowed.path().join("a.txt");
    std::fs::write(&file, "ok")?;
    let resolved = dirs.resolve_for_read(&file)?;
    assert_eq!(std::fs::read_to_string(resolved)?, "ok");
    Ok(())
}

#[test]
fn rejects_absolute_path_outside() -> TestResult {
    let (_allowed, outside, dirs) = setup("outside")?;
    let file = outside.path().join("secret.txt");
    std::fs::write(&file, "secret")?;
    match dirs.resolve_for_read(&file) {
        Err(AcpError::PathOutsideAuthorizedDirs { .. }) => Ok(()),
        other => Err(format!("期望越权错误，实际 {other:?}").into()),
    }
}

#[test]
fn rejects_parent_dir_escape_even_when_target_is_missing() -> TestResult {
    let (allowed, _outside, dirs) = setup("escape")?;
    let sneaky = allowed
        .path()
        .join("..")
        .join("..")
        .join("etc")
        .join("passwd");
    match dirs.resolve_for_read(&sneaky) {
        Err(AcpError::PathOutsideAuthorizedDirs { .. }) | Err(AcpError::PathInvalid { .. }) => {
            Ok(())
        }
        other => Err(format!("期望被拒，实际 {other:?}").into()),
    }
}

#[test]
fn rejects_relative_paths() -> TestResult {
    let (_allowed, _outside, dirs) = setup("relative")?;
    match dirs.resolve_for_read(Path::new("some/file.txt")) {
        Err(AcpError::PathInvalid { .. }) => Ok(()),
        other => Err(format!("期望路径非法，实际 {other:?}").into()),
    }
}

#[test]
fn empty_whitelist_denies_everything() -> TestResult {
    let allowed = TempDir::new("empty")?;
    let file = allowed.path().join("a.txt");
    std::fs::write(&file, "x")?;
    let dirs = AuthorizedDirs::default();
    assert!(dirs.is_empty());
    match dirs.resolve_for_read(&file) {
        Err(AcpError::Policy { .. }) => Ok(()),
        other => Err(format!("期望策略拒绝，实际 {other:?}").into()),
    }
}

#[test]
fn writes_are_allowed_inside_and_denied_outside() -> TestResult {
    let (allowed, outside, dirs) = setup("write")?;
    let inside = allowed.path().join("new.txt");
    let resolved = dirs.resolve_for_write(&inside)?;
    std::fs::write(&resolved, "内容")?;
    assert_eq!(std::fs::read_to_string(&inside)?, "内容");

    let blocked = outside.path().join("new.txt");
    match dirs.resolve_for_write(&blocked) {
        Err(AcpError::PathOutsideAuthorizedDirs { .. }) => Ok(()),
        other => Err(format!("期望越权错误，实际 {other:?}").into()),
    }
}

#[test]
fn write_into_new_subdirectory_inside_is_allowed() -> TestResult {
    let (allowed, _outside, dirs) = setup("write-subdir")?;
    let nested = allowed.path().join("a").join("b").join("c.txt");
    // 父目录还不存在：先建目录再写（客户端行为），路径仍必须在白名单内。
    std::fs::create_dir_all(allowed.path().join("a").join("b"))?;
    let resolved = dirs.resolve_for_write(&nested)?;
    std::fs::write(resolved, "ok")?;
    Ok(())
}

// 只在 unix 跑：`std::os::unix::fs::symlink` 在 Windows 没有等价 API（建符号链接要么
// 要开发者模式、要么要管理员权限），而目录 junction 的逃逸由生产代码里的
// `canonicalize` 兜底，没有可移植的等价用例。
#[cfg(unix)]
#[test]
fn rejects_symlink_that_escapes_the_whitelist() -> TestResult {
    let (allowed, outside, dirs) = setup("symlink")?;
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "secret")?;
    let link = allowed.path().join("link.txt");
    std::os::unix::fs::symlink(&secret, &link)?;
    match dirs.resolve_for_read(&link) {
        Err(AcpError::PathOutsideAuthorizedDirs { .. }) => Ok(()),
        other => Err(format!("符号链接逃逸应被拒绝，实际 {other:?}").into()),
    }
}

#[test]
fn contains_matches_only_real_boundaries() -> TestResult {
    let (allowed, _outside, dirs) = setup("contains")?;
    assert!(dirs.contains(allowed.path()));
    assert!(!dirs.contains(allowed.path().join("..").join("x")));
    // 同前缀但不是子目录（`/a/bc` vs `/a/b`）。
    let sibling = allowed.path().with_file_name(format!(
        "{}-sibling",
        allowed
            .path()
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default()
    ));
    assert!(!dirs.contains(&sibling));
    Ok(())
}

#[test]
fn parses_env_style_separated_paths() -> TestResult {
    let first = TempDir::new("env-a")?;
    let second = TempDir::new("env-b")?;
    let joined = std::env::join_paths([first.path(), second.path()])?;
    let dirs = AuthorizedDirs::new(std::env::split_paths(&joined).collect::<Vec<_>>());
    assert!(!dirs.is_empty());
    assert!(dirs.contains(first.path()));
    assert!(dirs.contains(second.path()));
    Ok(())
}
