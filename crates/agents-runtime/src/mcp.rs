//! MCP 配置管理与 stdio 探测。
//!
//! `mcp.json` 采用 Claude Desktop 的形状（`mcpServers` 对象，键为服务器名），
//! 额外支持 `enabled` 字段做启停；未识别的字段一律保留在结构里（`env` / `args`），
//! 不会因为本插件读一遍就丢配置。
//!
//! [`probe`] 只做一件事：spawn 一个 stdio MCP 服务器，发 `initialize`，等一条
//! 带 `result` 的 JSON 响应。它不维护会话、不调用工具——那是 `agents-acp` 的活。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::error::{RuntimeError, RuntimeResult};

/// 默认探测超时。
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 本客户端在 MCP 握手时自报的协议版本。
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// 传输方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    /// 本地子进程 + stdin/stdout。
    #[default]
    Stdio,
    /// Server-Sent Events。
    Sse,
    /// Streamable HTTP。
    Http,
}

impl McpTransport {
    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::Http => "http",
        }
    }
}

/// 单个 MCP 服务器配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// stdio 启动命令。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// 命令参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 追加环境变量。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 远程服务器 URL（sse/http）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 传输方式。
    #[serde(default)]
    pub transport: McpTransport,
    /// 是否启用。
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl McpServerConfig {
    /// 构造一个 stdio 服务器。
    pub fn stdio(command: impl Into<String>) -> Self {
        Self {
            command: Some(command.into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            transport: McpTransport::Stdio,
            enabled: true,
        }
    }

    /// 构造一个远程服务器。
    pub fn remote(url: impl Into<String>, transport: McpTransport) -> Self {
        Self {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(url.into()),
            transport,
            enabled: true,
        }
    }

    /// 追加参数。
    pub fn with_args(mut self, args: impl IntoIterator<Item = String>) -> Self {
        self.args.extend(args);
        self
    }

    /// 追加环境变量。
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// 配置自检：stdio 必须有 command，远程必须有 url。
    pub fn validate(&self) -> RuntimeResult<()> {
        match self.transport {
            McpTransport::Stdio => {
                let Some(command) = self.command.as_deref() else {
                    return Err(RuntimeError::mcp("stdio 服务器缺少 command"));
                };
                if command.trim().is_empty() {
                    return Err(RuntimeError::mcp("stdio 服务器的 command 为空"));
                }
            }
            McpTransport::Sse | McpTransport::Http => {
                let Some(url) = self.url.as_deref() else {
                    return Err(RuntimeError::mcp(format!(
                        "{} 服务器缺少 url",
                        self.transport.id()
                    )));
                };
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(RuntimeError::mcp(format!(
                        "服务器 url 必须是 http(s)：`{url}`"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

/// `mcp.json` 文档。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpDocument {
    #[serde(default, rename = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
}

/// `mcp.json` 管理器。
pub struct McpRegistry {
    path: PathBuf,
    servers: BTreeMap<String, McpServerConfig>,
}

impl McpRegistry {
    /// 指向一个 `mcp.json` 路径（不读盘）。
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            servers: BTreeMap::new(),
        }
    }

    /// 配置文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取配置（文件不存在视为空）。
    pub fn load(&mut self) -> RuntimeResult<()> {
        if !self.path.exists() {
            self.servers.clear();
            return Ok(());
        }
        let text = std::fs::read_to_string(&self.path)?;
        let document: McpDocument = serde_json::from_str(&text).map_err(|error| {
            RuntimeError::mcp(format!("`{}` 解析失败：{error}", self.path.display()))
        })?;
        self.servers = document.servers;
        Ok(())
    }

    /// 写回配置（保留 Claude Desktop 的 `mcpServers` 形状）。
    pub fn save(&self) -> RuntimeResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let document = McpDocument {
            servers: self.servers.clone(),
        };
        let text = serde_json::to_string_pretty(&document)?;
        std::fs::write(&self.path, format!("{text}\n"))?;
        Ok(())
    }

    /// 新增服务器；同名已存在时报错（要替换请用 [`McpRegistry::upsert`]）。
    pub fn add(&mut self, name: &str, config: McpServerConfig) -> RuntimeResult<()> {
        validate_name(name)?;
        config.validate()?;
        if self.servers.contains_key(name) {
            return Err(RuntimeError::mcp(format!(
                "已存在同名 MCP 服务器 `{name}`，请先移除或改名"
            )));
        }
        self.servers.insert(name.to_string(), config);
        self.save()
    }

    /// 新增或替换。
    pub fn upsert(&mut self, name: &str, config: McpServerConfig) -> RuntimeResult<()> {
        validate_name(name)?;
        config.validate()?;
        self.servers.insert(name.to_string(), config);
        self.save()
    }

    /// 删除。
    pub fn remove(&mut self, name: &str) -> RuntimeResult<bool> {
        let removed = self.servers.remove(name).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    /// 启用/停用。
    pub fn toggle(&mut self, name: &str, enabled: bool) -> RuntimeResult<bool> {
        let Some(config) = self.servers.get_mut(name) else {
            return Ok(false);
        };
        config.enabled = enabled;
        self.save()?;
        Ok(true)
    }

    /// 全部服务器（按名称排序）。
    pub fn list(&self) -> Vec<McpServerEntry> {
        self.servers
            .iter()
            .map(|(name, config)| McpServerEntry {
                name: name.clone(),
                config: config.clone(),
            })
            .collect()
    }

    /// 取一个配置。
    pub fn get(&self, name: &str) -> Option<&McpServerConfig> {
        self.servers.get(name)
    }

    /// 探测指定服务器。
    pub async fn probe(&self, name: &str, timeout: Duration) -> RuntimeResult<McpProbeReport> {
        let config = self
            .servers
            .get(name)
            .ok_or_else(|| RuntimeError::mcp(format!("未配置 MCP 服务器 `{name}`")))?;
        probe_stdio(name, config, timeout).await
    }
}

/// 列表项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerEntry {
    /// 服务器名。
    pub name: String,
    /// 配置。
    pub config: McpServerConfig,
}

/// 探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpProbeReport {
    /// 服务器名（配置里的键）。
    pub server_name: String,
    /// 对端声明的协议版本。
    pub protocol_version: String,
    /// 对端自报名。
    pub peer_name: Option<String>,
    /// 对端版本。
    pub peer_version: Option<String>,
    /// 对端说明（可选）。
    pub instructions: Option<String>,
    /// 握手耗时（毫秒）。
    pub latency_ms: u64,
}

/// 探测一个 stdio MCP 服务器：发 `initialize`，等一条带 `result` 的响应。
pub async fn probe_stdio(
    name: &str,
    config: &McpServerConfig,
    timeout: Duration,
) -> RuntimeResult<McpProbeReport> {
    config.validate()?;
    if config.transport != McpTransport::Stdio {
        return Err(RuntimeError::Unsupported(format!(
            "`{name}` 是 {} 服务器，当前只支持 stdio 探测",
            config.transport.id()
        )));
    }
    let Some(command) = config.command.as_deref() else {
        return Err(RuntimeError::mcp(format!("`{name}` 缺少 command")));
    };

    let started = Instant::now();
    let mut child = tokio::process::Command::new(command)
        .args(&config.args)
        .envs(config.env.iter())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            RuntimeError::mcp(format!(
                "启动 MCP 服务器 `{name}`（{command}）失败：{error}"
            ))
        })?;

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "melody.agents", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    let mut line = serde_json::to_string(&request)?;
    line.push('\n');

    // stdin 必须活到读完响应之后：提前 drop 会让部分服务器直接退出。
    let mut stdin_handle = child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::mcp("无法获取 MCP 服务器的 stdin"))?;
    stdin_handle
        .write_all(line.as_bytes())
        .await
        .map_err(|error| RuntimeError::mcp(format!("写入 initialize 失败：{error}")))?;
    stdin_handle
        .flush()
        .await
        .map_err(|error| RuntimeError::mcp(format!("刷新 stdin 失败：{error}")))?;

    // stderr 必须并发抽干：只 pipe 不读，服务器日志一多就会把管道写满并卡死握手。
    let stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut collected = String::new();
        if let Some(mut stderr) = stderr_pipe {
            let _ = stderr.read_to_string(&mut collected).await;
        }
        collected
    });

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::mcp("无法获取 MCP 服务器的 stdout"))?;
    let mut lines = BufReader::new(stdout).lines();

    let read = async {
        // 最多看 200 行：跳过服务器自己的启动日志，只认 JSON。
        for _ in 0..200 {
            let Some(text) = lines
                .next_line()
                .await
                .map_err(|error| RuntimeError::mcp(format!("读取 stdout 失败：{error}")))?
            else {
                return Err(RuntimeError::mcp("MCP 服务器在响应前关闭了 stdout"));
            };
            let trimmed = text.trim();
            if trimmed.is_empty() || !trimmed.starts_with('{') {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            if let Some(error) = value.get("error") {
                return Err(RuntimeError::mcp(format!("MCP 服务器返回错误：{}", error)));
            }
            if let Some(result) = value.get("result") {
                let protocol_version = result
                    .get("protocolVersion")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let peer_name = result
                    .get("serverInfo")
                    .and_then(|info| info.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let peer_version = result
                    .get("serverInfo")
                    .and_then(|info| info.get("version"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let instructions = result
                    .get("instructions")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                return Ok(McpProbeReport {
                    server_name: name.to_string(),
                    protocol_version,
                    peer_name,
                    peer_version,
                    instructions,
                    latency_ms: started.elapsed().as_millis() as u64,
                });
            }
        }
        Err(RuntimeError::mcp(
            "MCP 服务器在 200 行内没有给出 initialize 响应",
        ))
    };

    let outcome = tokio::time::timeout(timeout, read).await;
    drop(stdin_handle);
    let mut child = child;
    // 无论成败都先关掉子进程，避免探测把服务器留在后台。
    let _ = child.kill().await;
    let stderr = stderr_task.await.unwrap_or_default();
    let hint = stderr_tail(&stderr, 500);

    match outcome {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(error)) => Err(RuntimeError::mcp(with_stderr_hint(
            error.to_string(),
            &hint,
        ))),
        Err(_) => Err(RuntimeError::mcp(with_stderr_hint(
            format!(
                "MCP 服务器 `{name}` 在 {} 毫秒内没有完成握手",
                timeout.as_millis()
            ),
            &hint,
        ))),
    }
}

/// 取 stderr 末尾 `limit` 个字符（保留最能说明问题的部分）。
fn stderr_tail(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(limit);
    chars[start..].iter().collect()
}

fn with_stderr_hint(message: String, hint: &str) -> String {
    if hint.is_empty() {
        message
    } else {
        format!("{message}；服务器 stderr：{hint}")
    }
}

fn validate_name(name: &str) -> RuntimeResult<()> {
    if name.trim().is_empty() {
        return Err(RuntimeError::mcp("MCP 服务器名不能为空"));
    }
    if name.len() > 64 {
        return Err(RuntimeError::mcp("MCP 服务器名不能超过 64 字节"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// 当被 `probe` 以子进程方式拉起时，扮演一个最小 MCP stdio 服务器。
    ///
    /// 判定依据是环境变量 `MELODY_AGENTS_FAKE_MCP`：正常跑测试时不设，函数直接返回。
    #[test]
    fn fake_stdio_server_entry() -> Result<(), Box<dyn std::error::Error>> {
        if std::env::var("MELODY_AGENTS_FAKE_MCP").is_err() {
            return Ok(());
        }
        use std::io::{BufRead, Write};
        let stdin = std::io::stdin();
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "serverInfo": {"name": "fake-mcp", "version": "9.9.9"}
            }
        });
        println!("{response}");
        std::io::stdout().flush()?;
        Ok(())
    }

    #[test]
    fn add_list_toggle_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let path = temp.path().join("mcp.json");
        let mut registry = McpRegistry::new(&path);
        registry.load()?;
        registry.add("filesystem", McpServerConfig::stdio("npx"))?;
        let duplicate = registry
            .add("filesystem", McpServerConfig::stdio("npx"))
            .err()
            .ok_or("重名必须报错")?;
        assert!(duplicate.to_string().contains("已存在同名"));

        registry.upsert(
            "remote",
            McpServerConfig::remote("https://example.com/mcp", McpTransport::Http),
        )?;
        assert_eq!(registry.list().len(), 2);
        assert!(registry.toggle("filesystem", false)?);
        assert!(!registry.toggle("missing", false)?);

        let text = std::fs::read_to_string(&path)?;
        assert!(
            text.contains("\"mcpServers\""),
            "必须写 Claude Desktop 形状"
        );
        assert!(text.contains("\"enabled\": false"));

        let mut reloaded = McpRegistry::new(&path);
        reloaded.load()?;
        let entry = reloaded.get("filesystem").ok_or("缺少 filesystem")?;
        assert!(!entry.enabled);
        assert_eq!(entry.command.as_deref(), Some("npx"));
        assert!(reloaded.remove("filesystem")?);
        assert!(!reloaded.remove("filesystem")?);
        assert_eq!(reloaded.list().len(), 1);
        Ok(())
    }

    #[test]
    fn invalid_configs_are_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let missing_command = McpServerConfig {
            command: None,
            ..McpServerConfig::stdio("x")
        };
        assert!(missing_command.validate().is_err());
        let bad_url = McpServerConfig::remote("ftp://example.com", McpTransport::Sse);
        let error = bad_url.validate().err().ok_or("ftp 必须被拒绝")?;
        assert!(error.to_string().contains("http(s)"));

        let temp = TempDir::new()?;
        let mut registry = McpRegistry::new(&temp.path().join("mcp.json"));
        assert!(registry.add("", McpServerConfig::stdio("npx")).is_err());
        assert!(registry.add("ok", missing_command).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn probe_reads_initialize_response_from_stdio_server(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let mut registry = McpRegistry::new(&temp.path().join("mcp.json"));
        let exe = std::env::current_exe()?;
        let config = McpServerConfig::stdio(exe.to_string_lossy().to_string())
            .with_args(vec![
                "--exact".to_string(),
                "mcp::tests::fake_stdio_server_entry".to_string(),
                "--nocapture".to_string(),
            ])
            .with_env("MELODY_AGENTS_FAKE_MCP", "1");
        registry.add("fake", config)?;
        let report = registry.probe("fake", DEFAULT_PROBE_TIMEOUT).await?;
        assert_eq!(report.server_name, "fake");
        assert_eq!(report.protocol_version, "2024-11-05");
        assert_eq!(report.peer_name.as_deref(), Some("fake-mcp"));
        assert_eq!(report.peer_version.as_deref(), Some("9.9.9"));
        Ok(())
    }

    #[tokio::test]
    async fn probe_reports_clear_errors_for_missing_binary_and_remote_servers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let mut registry = McpRegistry::new(&temp.path().join("mcp.json"));
        registry.add(
            "ghost",
            McpServerConfig::stdio("melody-agents-definitely-not-a-binary"),
        )?;
        let error = registry
            .probe("ghost", DEFAULT_PROBE_TIMEOUT)
            .await
            .err()
            .ok_or("不存在的二进制必须报错")?;
        assert!(
            error.to_string().contains("启动 MCP 服务器"),
            "实际：{error}"
        );

        registry.add(
            "remote",
            McpServerConfig::remote("https://example.com/mcp", McpTransport::Sse),
        )?;
        let error = registry
            .probe("remote", DEFAULT_PROBE_TIMEOUT)
            .await
            .err()
            .ok_or("远程服务器探测必须报错")?;
        assert!(error.to_string().contains("只支持 stdio"), "实际：{error}");

        let error = registry
            .probe("missing", DEFAULT_PROBE_TIMEOUT)
            .await
            .err()
            .ok_or("未配置服务器必须报错")?;
        assert!(error.to_string().contains("未配置"), "实际：{error}");
        Ok(())
    }
}
