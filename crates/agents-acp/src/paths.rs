//! `MELODY_AUTHORIZED_DIRS` 路径白名单。
//!
//! Agent 通过 `fs/read_text_file`、`fs/write_text_file`、`terminal/create` 反向
//! 要求客户端读写磁盘。这是整条链路上**唯一的越权入口**：Agent 可能被提示词
//! 注入诱导去读 `~/.ssh/id_rsa` 或写 `~/.zshrc`，所以必须在客户端侧按宿主下发
//! 的授权目录做硬校验，而不是信任 Agent。
//!
//! 校验分两层，缺一不可：
//!
//! 1. **词法层**：先把 `.` / `..` 归一化。这样即使目标文件不存在（写新文件），
//!    `授权目录/../../etc/passwd` 也会在碰磁盘之前被拒；
//! 2. **物理层**：对已存在的路径做 `canonicalize`（解析符号链接），对不存在的
//!    路径则解析其父目录，再做前缀比对。否则 `授权目录/link -> /etc` 这样的
//!    符号链接可以绕过词法检查。
//!
//! 白名单为空时**拒绝一切**（fail closed）：宁可让用户显式授权一次，也不能在
//! 配置缺失时默认放行。

use std::path::{Component, Path, PathBuf};

use crate::error::{AcpError, AcpResult};

/// 宿主下发授权目录时使用的环境变量名。
pub const AUTHORIZED_DIRS_ENV: &str = "MELODY_AUTHORIZED_DIRS";

/// 一个已规范化、可用于前缀比对的授权目录集合。
#[derive(Clone, Debug, Default)]
pub struct AuthorizedDirs {
    /// 原始授权目录（用于错误信息展示）。
    raw: Vec<PathBuf>,
    /// 词法归一化后的绝对路径。
    lexical: Vec<PathBuf>,
    /// 物理路径（存在时 canonicalize，否则等同 lexical）。
    physical: Vec<PathBuf>,
}

impl AuthorizedDirs {
    /// 用一组目录构造。
    ///
    /// 相对路径会被拒绝（记一条警告并从集合里剔除）：白名单必须是绝对路径，
    /// 否则进程 cwd 一变，授权边界就漂移了。
    pub fn new(dirs: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        let raw: Vec<PathBuf> = dirs.into_iter().map(Into::into).collect();
        let mut lexical = Vec::with_capacity(raw.len());
        let mut physical = Vec::with_capacity(raw.len());
        for dir in &raw {
            let Some(normalized) = lexical_normalize(dir) else {
                continue;
            };
            if !normalized.is_absolute() {
                continue;
            }
            let resolved =
                std::fs::canonicalize(&normalized).unwrap_or_else(|_| normalized.clone());
            if !lexical.contains(&normalized) {
                lexical.push(normalized);
            }
            if !physical.contains(&resolved) {
                physical.push(resolved);
            }
        }
        Self {
            raw,
            lexical,
            physical,
        }
    }

    /// 从 `MELODY_AUTHORIZED_DIRS` 环境变量读取（`std::env::split_paths` 的规则：
    /// unix 用 `:`，Windows 用 `;`）。变量不存在时返回空集合（= 拒绝一切）。
    pub fn from_env() -> Self {
        match std::env::var_os(AUTHORIZED_DIRS_ENV) {
            Some(value) => Self::new(std::env::split_paths(&value).collect::<Vec<_>>()),
            None => Self::default(),
        }
    }

    /// 是否没有任何授权目录。
    pub fn is_empty(&self) -> bool {
        self.lexical.is_empty()
    }

    /// 授权目录的原始列表（错误信息用）。
    pub fn raw_dirs(&self) -> &[PathBuf] {
        &self.raw
    }

    /// 把一个 Agent 传来的路径解析成**可安全读**的物理路径。
    pub fn resolve_for_read(&self, path: impl AsRef<Path>) -> AcpResult<PathBuf> {
        let candidate = self.prepare(path.as_ref())?;
        let resolved =
            std::fs::canonicalize(&candidate).map_err(|error| AcpError::PathInvalid {
                path: candidate.clone(),
                reason: format!("文件不存在或无法解析：{error}"),
            })?;
        self.ensure_inside(&resolved)?;
        // 双保险：词法形态也必须在词法白名单内（防 canonicalize 之后才越界的花招）。
        self.ensure_inside(&candidate)?;
        Ok(resolved)
    }

    /// 把一个 Agent 传来的路径解析成**可安全写**的物理路径。
    ///
    /// 文件可以不存在：此时校验父目录（父目录必须在白名单内，且不能是符号链接
    /// 指到白名单外）。已存在的文件走与读一致的双层校验。
    pub fn resolve_for_write(&self, path: impl AsRef<Path>) -> AcpResult<PathBuf> {
        let candidate = self.prepare(path.as_ref())?;
        match std::fs::canonicalize(&candidate) {
            Ok(resolved) => {
                self.ensure_inside(&resolved)?;
                self.ensure_inside(&candidate)?;
                Ok(resolved)
            }
            Err(_) => {
                // 目标不存在：解析父目录（必须存在且在白名单内）。
                let parent = candidate.parent().ok_or_else(|| AcpError::PathInvalid {
                    path: candidate.clone(),
                    reason: "路径没有父目录".to_string(),
                })?;
                let parent_resolved =
                    std::fs::canonicalize(parent).map_err(|error| AcpError::PathInvalid {
                        path: candidate.clone(),
                        reason: format!("父目录不存在或无法解析：{error}"),
                    })?;
                self.ensure_inside(&parent_resolved)?;
                self.ensure_inside(parent)?;
                let name = candidate.file_name().ok_or_else(|| AcpError::PathInvalid {
                    path: candidate.clone(),
                    reason: "路径缺少文件名".to_string(),
                })?;
                let resolved = parent_resolved.join(name);
                self.ensure_inside(&resolved)?;
                Ok(resolved)
            }
        }
    }

    /// 词法预检：非空、绝对路径、无 NUL、无 `..` 逃逸。
    fn prepare(&self, path: &Path) -> AcpResult<PathBuf> {
        if path.as_os_str().is_empty() {
            return Err(AcpError::PathInvalid {
                path: path.to_path_buf(),
                reason: "路径为空".to_string(),
            });
        }
        if path.to_string_lossy().contains('\0') {
            return Err(AcpError::PathInvalid {
                path: path.to_path_buf(),
                reason: "路径包含 NUL 字节".to_string(),
            });
        }
        if !path.is_absolute() {
            return Err(AcpError::PathInvalid {
                path: path.to_path_buf(),
                reason: "必须是绝对路径（相对路径会随进程 cwd 漂移，无法做可靠授权校验）"
                    .to_string(),
            });
        }
        let normalized = lexical_normalize(path).ok_or_else(|| AcpError::PathInvalid {
            path: path.to_path_buf(),
            reason: "路径中的 `..` 越过了文件系统根".to_string(),
        })?;
        self.ensure_inside(&normalized)?;
        Ok(normalized)
    }

    /// 前缀比对（按 path 组件，`/a/bc` 不会匹配 `/a/b`）。
    fn ensure_inside(&self, candidate: &Path) -> AcpResult<()> {
        if self.lexical.is_empty() {
            return Err(AcpError::Policy {
                detail: format!(
                    "没有可用的授权目录（{} 为空），拒绝访问 `{}`",
                    AUTHORIZED_DIRS_ENV,
                    candidate.display()
                ),
            });
        }
        let inside_lexical = self.lexical.iter().any(|root| candidate.starts_with(root));
        let inside_physical = self.physical.iter().any(|root| candidate.starts_with(root));
        if inside_lexical || inside_physical {
            return Ok(());
        }
        Err(AcpError::PathOutsideAuthorizedDirs {
            path: candidate.to_path_buf(),
            dirs: self.raw.clone(),
        })
    }

    /// 判断一个路径是否在白名单内（不报错，只返回布尔）。
    pub fn contains(&self, path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        lexical_normalize(path)
            .map(|normalized| self.ensure_inside(&normalized).is_ok())
            .unwrap_or(false)
    }
}

/// 词法归一化：消掉 `.`、折叠 `..`、去掉重复分隔符。
///
/// 返回 `None` 表示 `..` 越过了根（例如 `/../etc`）。相对路径保持相对（由调用方
/// 决定是否接受），但同样会折叠 `..`。
pub fn lexical_normalize(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    let mut depth = 0i32;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    if path.is_absolute() {
                        return None;
                    }
                    normalized.push("..");
                    depth -= 1;
                } else {
                    normalized.pop();
                    depth -= 1;
                }
            }
            Component::Normal(part) => {
                normalized.push(part);
                depth += 1;
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    Some(normalized)
}

/// 把 `MELODY_AUTHORIZED_DIRS` 的原始字符串按平台规则拆开（供 daemon 在没拿到
/// 宿主 `start` 帧前做早期校验）。
pub fn parse_authorized_dirs(value: &str) -> Vec<PathBuf> {
    std::env::split_paths(value).collect()
}
