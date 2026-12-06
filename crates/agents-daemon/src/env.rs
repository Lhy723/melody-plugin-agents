//! 宿主注入的环境变量与目录约定。
//!
//! 宿主拉起 sidecar 时会一次性注入五个变量（见 docs/03 §1.2）：
//!
//! | 变量 | 说明 |
//! | :--- | :--- |
//! | `MELODY_PLUGIN_ID` | 插件 id，必须是 `melody.agents` |
//! | `MELODY_CONFIG_DIR` | 插件私有配置根（SQLite、桥接端口文件、worktree 都在这里） |
//! | `MELODY_AUTHORIZED_DIRS` | 用户授权目录的 **JSON 字符串数组** |
//! | `MELODY_PLUGIN_DIR` | 插件包目录（随包分发的 skills / 伴生二进制） |
//! | `MELODY_PROTOCOL_VERSION` | 宿主插件协议版本，当前为 `1` |
//!
//! 这里有两条硬约束：
//!
//! 1. **授权目录是安全边界**：解析失败就按空集合处理（fail closed），绝不
//!    「猜一个默认放行」；
//! 2. **协议版本必须落在支持区间内**（[`agents_protocol::SIDECAR_PROTOCOL_MIN`]
//!    ..=[`agents_protocol::SIDECAR_PROTOCOL_VERSION`]）：v1 宿主按 v1 能力降级，
//!    超出区间的版本继续跑只会用错帧，宁可拒绝启动并打印中文原因。

use std::path::{Path, PathBuf};

use thiserror::Error;

/// 环境变量名（与 docs/03 逐字一致）。
pub const ENV_PLUGIN_ID: &str = "MELODY_PLUGIN_ID";
/// 配置根目录。
pub const ENV_CONFIG_DIR: &str = "MELODY_CONFIG_DIR";
/// 授权目录（JSON 字符串数组）。
pub const ENV_AUTHORIZED_DIRS: &str = "MELODY_AUTHORIZED_DIRS";
/// 插件包目录。
pub const ENV_PLUGIN_DIR: &str = "MELODY_PLUGIN_DIR";
/// 协议版本。
pub const ENV_PROTOCOL_VERSION: &str = "MELODY_PROTOCOL_VERSION";

/// 环境解析错误。每条都能直接打印给用户看。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvError {
    /// 缺少必填变量。
    #[error("缺少环境变量 {name}：请通过 Melody Alpha 启动本插件，而不是手工运行 sidecar")]
    Missing {
        /// 变量名。
        name: &'static str,
    },
    /// 插件 id 不符。
    #[error("插件 id 不符：期望 `{expected}`，实际 `{got}`")]
    PluginIdMismatch {
        /// 期望值。
        expected: String,
        /// 实际值。
        got: String,
    },
    /// 协议版本不符。
    #[error("协议版本不符：期望 {expected}，实际 `{got}`。请升级 Melody Alpha 与本插件到同一版本")]
    ProtocolMismatch {
        /// 期望值。
        expected: u32,
        /// 实际值。
        got: String,
    },
    /// 授权目录不是合法 JSON。
    #[error("环境变量 {name} 必须是 JSON 字符串数组（例如 [\"/Users/me/proj\"]）：{detail}")]
    AuthorizedDirsJson {
        /// 变量名。
        name: &'static str,
        /// 具体原因。
        detail: String,
    },
    /// 目录创建失败。
    #[error("无法创建目录 `{path}`：{detail}")]
    ConfigDir {
        /// 目录路径。
        path: String,
        /// 具体原因。
        detail: String,
    },
}

/// headless（Docker / 无宿主）模式的开关变量。
///
/// 置 `1` 时进程不读 stdin、不要求 `MELODY_PLUGIN_ID` / `MELODY_PROTOCOL_VERSION`，
/// 而是自己合成一次 `start` 并把主循环挂到 SIGINT/SIGTERM 上。这是**部署形态**
/// 的差异，不是业务差异：所有能力（委托、Cron、本地 HTTP 服务）都照常工作。
pub const ENV_HEADLESS: &str = "MELODY_AGENTS_HEADLESS";

/// 是否以 headless 模式启动。
pub fn headless_requested() -> bool {
    std::env::var(ENV_HEADLESS)
        .map(|value| matches!(value.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// 解析后的运行环境。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonEnv {
    plugin_id: String,
    protocol_version: u32,
    config_dir: PathBuf,
    plugin_dir: PathBuf,
    authorized_dirs: Vec<PathBuf>,
}

impl DaemonEnv {
    /// 从进程环境读取并校验。
    pub fn from_process() -> Result<Self, EnvError> {
        let plugin_id = std::env::var(ENV_PLUGIN_ID).map_err(|_| EnvError::Missing {
            name: ENV_PLUGIN_ID,
        })?;
        if plugin_id != agents_protocol::PLUGIN_ID {
            return Err(EnvError::PluginIdMismatch {
                expected: agents_protocol::PLUGIN_ID.to_string(),
                got: plugin_id,
            });
        }

        let protocol_raw = std::env::var(ENV_PROTOCOL_VERSION).map_err(|_| EnvError::Missing {
            name: ENV_PROTOCOL_VERSION,
        })?;
        let protocol_version = parse_protocol(&protocol_raw)?;

        let config_raw = std::env::var(ENV_CONFIG_DIR).map_err(|_| EnvError::Missing {
            name: ENV_CONFIG_DIR,
        })?;
        if config_raw.trim().is_empty() {
            return Err(EnvError::Missing {
                name: ENV_CONFIG_DIR,
            });
        }
        let config_dir = PathBuf::from(config_raw);

        let plugin_dir = std::env::var(ENV_PLUGIN_DIR)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_default();

        let authorized_raw = std::env::var(ENV_AUTHORIZED_DIRS).unwrap_or_default();
        let authorized_dirs = parse_authorized_dirs(&authorized_raw)?;

        std::fs::create_dir_all(&config_dir).map_err(|error| EnvError::ConfigDir {
            path: config_dir.display().to_string(),
            detail: error.to_string(),
        })?;

        Ok(Self {
            plugin_id,
            protocol_version,
            config_dir,
            plugin_dir,
            authorized_dirs,
        })
    }

    /// headless 模式（Docker / 无宿主）：只读目录类变量，身份字段用内置常量。
    ///
    /// `MELODY_CONFIG_DIR` 缺省为 `/data`（镜像里的挂载点）；授权目录照常从
    /// `MELODY_AUTHORIZED_DIRS` 解析，解析失败按空集合处理（fail closed）。
    pub fn from_headless() -> Result<Self, EnvError> {
        let config_raw = std::env::var(ENV_CONFIG_DIR)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "/data".to_string());
        let config_dir = PathBuf::from(config_raw);
        let plugin_dir = std::env::var(ENV_PLUGIN_DIR)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_default();
        let authorized_raw = std::env::var(ENV_AUTHORIZED_DIRS).unwrap_or_default();
        let authorized_dirs = parse_authorized_dirs(&authorized_raw)?;
        std::fs::create_dir_all(&config_dir).map_err(|error| EnvError::ConfigDir {
            path: config_dir.display().to_string(),
            detail: error.to_string(),
        })?;
        Ok(Self {
            plugin_id: agents_protocol::PLUGIN_ID.to_string(),
            protocol_version: agents_protocol::SIDECAR_PROTOCOL_VERSION,
            config_dir,
            plugin_dir,
            authorized_dirs,
        })
    }

    /// 只用于测试与内嵌场景：显式给值。
    pub fn new(
        config_dir: impl Into<PathBuf>,
        plugin_dir: impl Into<PathBuf>,
        authorized_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            plugin_id: agents_protocol::PLUGIN_ID.to_string(),
            protocol_version: agents_protocol::PROTOCOL_VERSION,
            config_dir: config_dir.into(),
            plugin_dir: plugin_dir.into(),
            authorized_dirs,
        }
    }

    /// 插件 id。
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// 协议版本。
    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    /// 配置根目录。
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// 插件包目录。
    pub fn plugin_dir(&self) -> &Path {
        &self.plugin_dir
    }

    /// 授权目录。
    pub fn authorized_dirs(&self) -> &[PathBuf] {
        &self.authorized_dirs
    }

    /// SQLite 文件路径。
    pub fn db_path(&self) -> PathBuf {
        self.config_dir.join("agents.db")
    }

    /// 桥接端口文件。
    pub fn bridge_path(&self) -> PathBuf {
        self.config_dir.join(agents_protocol::BRIDGE_ENDPOINT_FILE)
    }

    /// Worktree 根目录（所有会话/待办的 worktree 都放在这里）。
    pub fn worktree_root(&self) -> PathBuf {
        self.config_dir.join("worktrees")
    }

    /// 备份目录。
    pub fn backups_dir(&self) -> PathBuf {
        self.config_dir.join("backups")
    }

    /// 随包分发的技能根目录。
    pub fn bundled_skills_dir(&self) -> Option<PathBuf> {
        if self.plugin_dir.as_os_str().is_empty() {
            None
        } else {
            Some(self.plugin_dir.join("skills"))
        }
    }

    /// 会话/待办 worktree 的幂等创建。
    pub fn ensure_worktree_root(&self) -> std::io::Result<PathBuf> {
        let root = self.worktree_root();
        std::fs::create_dir_all(&root)?;
        Ok(root)
    }

    /// 校验 `start` 帧里的身份字段与进程环境一致。
    pub fn verify_start_frame(&self, protocol: u32, plugin_id: &str) -> Result<(), EnvError> {
        if plugin_id != self.plugin_id {
            return Err(EnvError::PluginIdMismatch {
                expected: self.plugin_id.clone(),
                got: plugin_id.to_string(),
            });
        }
        // v2 宿主声明 2、旧宿主声明 1：都接受（能力按协商结果降级）。
        if !(agents_protocol::SIDECAR_PROTOCOL_MIN..=agents_protocol::SIDECAR_PROTOCOL_VERSION)
            .contains(&protocol)
        {
            return Err(EnvError::ProtocolMismatch {
                expected: self.protocol_version,
                got: protocol.to_string(),
            });
        }
        Ok(())
    }
}

fn parse_protocol(raw: &str) -> Result<u32, EnvError> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| EnvError::ProtocolMismatch {
            expected: agents_protocol::PROTOCOL_VERSION,
            got: raw.to_string(),
        })
        .and_then(|value| {
            if (agents_protocol::SIDECAR_PROTOCOL_MIN..=agents_protocol::SIDECAR_PROTOCOL_VERSION)
                .contains(&value)
            {
                Ok(value)
            } else {
                Err(EnvError::ProtocolMismatch {
                    expected: agents_protocol::SIDECAR_PROTOCOL_VERSION,
                    got: raw.to_string(),
                })
            }
        })
}

/// 解析 `MELODY_AUTHORIZED_DIRS`。
///
/// 规则：
/// - 空串 / 空数组 → 空集合（fail closed，任何路径访问都会被拒绝）；
/// - 必须是 JSON 字符串数组；
/// - 相对路径会被剔除（白名单必须是绝对路径，否则进程 cwd 一变边界就漂移）。
pub fn parse_authorized_dirs(raw: &str) -> Result<Vec<PathBuf>, EnvError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|error| EnvError::AuthorizedDirsJson {
            name: ENV_AUTHORIZED_DIRS,
            detail: error.to_string(),
        })?;
    let Some(items) = value.as_array() else {
        return Err(EnvError::AuthorizedDirsJson {
            name: ENV_AUTHORIZED_DIRS,
            detail: "顶层必须是数组".to_string(),
        });
    };
    let mut dirs = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(EnvError::AuthorizedDirsJson {
                name: ENV_AUTHORIZED_DIRS,
                detail: "数组元素必须是字符串".to_string(),
            });
        };
        let path = PathBuf::from(text);
        if path.as_os_str().is_empty() || !path.is_absolute() {
            // 剔除而不是报错：宿主可能把用户手填的相对路径原样带进来，
            // 拒绝整个进程启动比「忽略这一条」伤害更大。
            eprintln!("melody.agents：忽略非绝对授权目录 `{text}`");
            continue;
        }
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_authorized_dirs_means_fail_closed() {
        assert_eq!(parse_authorized_dirs(""), Ok(Vec::new()));
        assert_eq!(parse_authorized_dirs("[]"), Ok(Vec::new()));
    }

    #[test]
    fn authorized_dirs_accepts_json_string_array() -> Result<(), EnvError> {
        // 用真实的绝对路径：`/tmp/a` 在 Windows 上不是绝对路径，会被直接丢掉。
        let first = std::env::temp_dir().join("melody-auth-a");
        let second = std::env::temp_dir().join("melody-auth-b");
        let dirs = parse_authorized_dirs(
            &serde_json::json!([
                first.to_string_lossy(),
                first.to_string_lossy(),
                second.to_string_lossy()
            ])
            .to_string(),
        )?;
        assert_eq!(dirs, vec![first, second]);
        Ok(())
    }

    #[test]
    fn authorized_dirs_rejects_non_array_json() {
        assert!(parse_authorized_dirs("\"/tmp/a\"").is_err());
        assert!(parse_authorized_dirs("[1]").is_err());
        assert!(parse_authorized_dirs("not-json").is_err());
    }

    #[test]
    fn relative_authorized_dirs_are_dropped() -> Result<(), EnvError> {
        let absolute = std::env::temp_dir().join("melody-auth-abs");
        let dirs = parse_authorized_dirs(
            &serde_json::json!(["relative/path", absolute.to_string_lossy()]).to_string(),
        )?;
        assert_eq!(dirs, vec![absolute]);
        Ok(())
    }

    #[test]
    fn protocol_version_must_match_exactly() {
        let ok = parse_protocol(&agents_protocol::PROTOCOL_VERSION.to_string());
        assert!(ok.is_ok());
        assert!(parse_protocol("99").is_err());
        assert!(parse_protocol("abc").is_err());
    }
}
