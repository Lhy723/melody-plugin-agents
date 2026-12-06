//! 路径授权守卫。
//!
//! 所有由 UI / 桥接客户端 / Agent 带来的路径，在使用前必须过这道闸：
//!
//! - **词法层**先归一化 `.` / `..`，`授权目录/../../etc/passwd` 在碰磁盘前就被拒；
//! - **物理层**对已存在的路径 `canonicalize`（解析符号链接），对不存在的路径
//!   解析父目录，再做前缀比对；
//! - 白名单为空时**拒绝一切**（fail closed）。
//!
//! 具体实现在 `agents-acp::AuthorizedDirs`（它与 ACP 反向请求共用同一套规则），
//! 这里只做「错误 → 中文可操作提示」的翻译，避免 daemon 各处自己拼错误文案。

use std::path::{Path, PathBuf};

use agents_acp::AuthorizedDirs;

/// 一个不可绕过的路径守卫。
#[derive(Debug, Clone, Default)]
pub struct Guard {
    dirs: AuthorizedDirs,
}

impl Guard {
    /// 用授权目录构造。
    pub fn new(dirs: &[PathBuf]) -> Self {
        Self {
            dirs: AuthorizedDirs::new(dirs.iter().cloned()),
        }
    }

    /// 授权目录原始列表（用于提示）。
    pub fn roots(&self) -> &[PathBuf] {
        self.dirs.raw_dirs()
    }

    /// 解析一个「必须已存在的目录」，用于工作区根、仓库根。
    pub fn resolve_dir(&self, path: &str) -> Result<PathBuf, String> {
        let resolved = self
            .dirs
            .resolve_for_read(path)
            .map_err(|error| format!("目录不在授权范围内或不可访问：{error}"))?;
        if !resolved.is_dir() {
            return Err(format!("`{}` 不是目录", resolved.display()));
        }
        Ok(resolved)
    }

    /// 解析一个「已存在的文件或目录」，用于在访达里定位。
    pub fn resolve_existing(&self, path: &str) -> Result<PathBuf, String> {
        let resolved = self
            .dirs
            .resolve_for_read(path)
            .map_err(|error| format!("路径不在授权范围内或不可访问：{error}"))?;
        if !resolved.exists() {
            return Err(format!("`{}` 不存在", resolved.display()));
        }
        Ok(resolved)
    }

    /// 解析一个「可读文件」。
    pub fn read_file(&self, path: &str) -> Result<PathBuf, String> {
        let resolved = self
            .dirs
            .resolve_for_read(path)
            .map_err(|error| format!("拒绝读取：{error}"))?;
        if !resolved.is_file() {
            return Err(format!("`{}` 不是普通文件", resolved.display()));
        }
        Ok(resolved)
    }

    /// 解析一个「可写文件」（目标可以不存在）。
    pub fn write_file(&self, path: &str) -> Result<PathBuf, String> {
        self.dirs
            .resolve_for_write(path)
            .map_err(|error| format!("拒绝写入：{error}"))
    }

    /// 只做「在授权范围内」校验（路径可以不存在）。
    pub fn ensure_writable_path(&self, path: &Path) -> Result<PathBuf, String> {
        self.dirs
            .resolve_for_write(path)
            .map_err(|error| format!("拒绝写入：{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_guard() -> Result<(tempfile::TempDir, Guard), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let guard = Guard::new(&[dir.path().to_path_buf()]);
        Ok((dir, guard))
    }

    #[test]
    fn rejects_parent_traversal() -> Result<(), Box<dyn std::error::Error>> {
        let (dir, guard) = temp_guard()?;
        let escape = format!("{}/../escape.txt", dir.path().display());
        assert!(guard.read_file(&escape).is_err());
        assert!(guard.write_file(&escape).is_err());
        Ok(())
    }

    #[test]
    fn rejects_paths_outside_the_authorized_roots() -> Result<(), Box<dyn std::error::Error>> {
        let (dir, guard) = temp_guard()?;
        let outside = tempfile::tempdir()?;
        let path = outside.path().join("secret.txt");
        std::fs::write(&path, b"x")?;
        assert!(guard.read_file(&path.display().to_string()).is_err());
        assert!(guard
            .resolve_dir(&outside.path().display().to_string())
            .is_err());
        assert!(guard
            .write_file(&dir.path().join("new.txt").display().to_string())
            .is_ok());
        Ok(())
    }

    #[test]
    fn empty_allowlist_rejects_everything() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let guard = Guard::new(&[]);
        assert!(guard
            .resolve_dir(&dir.path().display().to_string())
            .is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() -> Result<(), Box<dyn std::error::Error>> {
        let (dir, guard) = temp_guard()?;
        let outside = tempfile::tempdir()?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link)?;
        let target = link.join("secret.txt");
        std::fs::write(outside.path().join("secret.txt"), b"x")?;
        assert!(guard.read_file(&target.display().to_string()).is_err());
        Ok(())
    }
}
