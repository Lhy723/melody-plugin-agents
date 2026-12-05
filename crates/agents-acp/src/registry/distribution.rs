//! Agent 分发方式（`Distribution`）。
//!
//! 公开 ACP Registry 与 Codeg 的自定义 Agent 都用一个结构描述「这个 Agent 怎么
//! 装、怎么起」：
//!
//! ```json
//! {
//!   "distribution": {
//!     "type": "npx",
//!     "package": "@zed-industries/claude-code-acp",
//!     "args": [],
//!     "version": "0.3.1"
//!   }
//! }
//! ```
//!
//! 三种 `type`：
//! - `npx`：Node 包，启动命令是 `npx -y <package>[@version] <args…>`；
//! - `uvx`：Python 包，启动命令是 `uvx <package>[@version] <args…>`；
//! - `binary`：`package` 就是可执行文件名/路径。
//!
//! **字段容错**：未知字段忽略（不 `deny_unknown_fields`）；`type` 缺省时按
//! `binary` 处理；`args` 缺省为空；`version` 缺省表示「跟随最新」。
//! `type` 是非法值时报错 —— 这一条不能容错，否则会把一个 npx 包当二进制直接
//! 执行，错误信息会变成「命令不存在」，用户根本查不出原因。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{AcpError, AcpResult};
use crate::process::LaunchCommand;

/// 分发类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistributionKind {
    /// Node 包（`npx`）。
    Npx,
    /// Python 包（`uvx`）。
    Uvx,
    /// 原生二进制。
    Binary,
}

impl DistributionKind {
    /// 线上值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npx => "npx",
            Self::Uvx => "uvx",
            Self::Binary => "binary",
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Npx => "Node 包（npx）",
            Self::Uvx => "Python 包（uvx）",
            Self::Binary => "原生二进制",
        }
    }
}

/// 一个 Agent 的分发描述。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distribution {
    /// 分发类型。
    #[serde(rename = "type")]
    pub kind: DistributionKind,
    /// 包名或可执行文件名。
    pub package: String,
    /// 启动参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 版本锁定（`None` = 跟随最新）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 未知字段（Registry 里会带 `sha256`、`homepage` 等，保留不影响解析）。
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl Distribution {
    /// 构造一个 npx 分发。
    pub fn npx(package: impl Into<String>) -> Self {
        Self {
            kind: DistributionKind::Npx,
            package: package.into(),
            args: Vec::new(),
            version: None,
            extra: Map::new(),
        }
    }

    /// 构造一个 uvx 分发。
    pub fn uvx(package: impl Into<String>) -> Self {
        Self {
            kind: DistributionKind::Uvx,
            package: package.into(),
            args: Vec::new(),
            version: None,
            extra: Map::new(),
        }
    }

    /// 构造一个原生二进制分发。
    pub fn binary(program: impl Into<String>) -> Self {
        Self {
            kind: DistributionKind::Binary,
            package: program.into(),
            args: Vec::new(),
            version: None,
            extra: Map::new(),
        }
    }

    /// 追加启动参数。
    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// 锁定版本。
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// 从 JSON 解析。既接受 `{ "distribution": {…} }`，也接受裸 `{ "type": … }`。
    pub fn from_json(value: &Value) -> AcpResult<Self> {
        if value.is_null() {
            return Err(AcpError::registry("Distribution JSON 为空"));
        }
        let object = value
            .as_object()
            .ok_or_else(|| AcpError::registry("Distribution JSON 必须是对象"))?;
        let inner = object
            .get("distribution")
            .and_then(Value::as_object)
            .unwrap_or(object);
        Self::from_object(inner)
    }

    /// 从已经定位到 `distribution` 层的对象解析。
    pub fn from_object(object: &Map<String, Value>) -> AcpResult<Self> {
        let raw_kind = object
            .get("type")
            .or_else(|| object.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("binary");
        let kind = match raw_kind {
            "npx" | "npm" | "node" => DistributionKind::Npx,
            "uvx" | "uv" | "python" => DistributionKind::Uvx,
            "binary" | "bin" | "executable" => DistributionKind::Binary,
            other => {
                return Err(AcpError::registry(format!(
                    "Distribution 的 `type` 非法：`{other}`（只支持 npx / uvx / binary）"
                )))
            }
        };
        let package = object
            .get("package")
            .or_else(|| object.get("name"))
            .or_else(|| object.get("command"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| AcpError::registry("Distribution 缺少 `package`（包名或可执行文件）"))?
            .to_string();
        let args = object
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let version = object
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);

        Ok(Self {
            kind,
            package,
            args,
            version,
            extra: object.clone(),
        })
    }

    /// 拼出启动命令。
    pub fn launch_command(&self) -> LaunchCommand {
        let pinned = match &self.version {
            Some(version) => format!("{}@{version}", self.package),
            None => self.package.clone(),
        };
        match self.kind {
            DistributionKind::Npx => {
                let mut args = vec!["-y".to_string(), pinned];
                args.extend(self.args.iter().cloned());
                LaunchCommand::new("npx", args)
            }
            DistributionKind::Uvx => {
                let mut args = vec![pinned];
                args.extend(self.args.iter().cloned());
                LaunchCommand::new("uvx", args)
            }
            DistributionKind::Binary => LaunchCommand::new(self.package.clone(), self.args.clone()),
        }
    }

    /// 一行展示（设置页/日志用）。
    pub fn summary(&self) -> String {
        let suffix = match &self.version {
            Some(version) => format!("@{version}"),
            None => String::new(),
        };
        format!("{}: {}{}", self.kind.as_str(), self.package, suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wrapped_npx_distribution() -> AcpResult<()> {
        let value = serde_json::json!({
            "distribution": {
                "type": "npx",
                "package": "@zed-industries/claude-code-acp",
                "args": ["--verbose"],
                "sha256": "ignored",
                "unknown": { "nested": true }
            }
        });
        let distribution = Distribution::from_json(&value)?;
        assert_eq!(distribution.kind, DistributionKind::Npx);
        assert_eq!(distribution.package, "@zed-industries/claude-code-acp");
        assert_eq!(distribution.args, vec!["--verbose".to_string()]);
        let launch = distribution.launch_command();
        assert_eq!(launch.program, "npx");
        assert_eq!(
            launch.args,
            vec!["-y", "@zed-industries/claude-code-acp", "--verbose"]
        );
        Ok(())
    }

    #[test]
    fn parses_flat_uvx_distribution_with_version() -> AcpResult<()> {
        let value =
            serde_json::json!({ "type": "uvx", "package": "openhands-ai", "version": "0.9.0" });
        let distribution = Distribution::from_json(&value)?;
        assert_eq!(distribution.kind, DistributionKind::Uvx);
        assert_eq!(
            distribution.launch_command().args,
            vec!["openhands-ai@0.9.0".to_string()]
        );
        Ok(())
    }

    #[test]
    fn binary_distribution_is_the_program_itself() -> AcpResult<()> {
        let distribution = Distribution::binary("gemini").with_args(["--experimental-acp"]);
        let launch = distribution.launch_command();
        assert_eq!(launch.program, "gemini");
        assert_eq!(launch.args, vec!["--experimental-acp".to_string()]);
        Ok(())
    }

    #[test]
    fn rejects_unknown_type_and_missing_package() {
        let bad_type = serde_json::json!({ "distribution": { "type": "apt", "package": "x" } });
        assert!(Distribution::from_json(&bad_type).is_err());
        let missing = serde_json::json!({ "distribution": { "type": "npx" } });
        assert!(Distribution::from_json(&missing).is_err());
    }
}
