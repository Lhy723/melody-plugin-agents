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

// ── 本机 MCP 配置扫描 ─────────────────────────────────────────────────────

/// 扫描到的一个 MCP 服务器（跨配置文件的扁平视图）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundMcpServer {
    /// 声明它的配置文件（绝对路径字符串，UI 直接显示）。
    pub source: String,
    /// 服务器名（配置里的键）。
    pub name: String,
    /// 传输方式：`stdio` / `sse` / `http`（配置没写时按 command/url 推断）。
    pub transport: String,
    /// stdio 的启动命令。
    pub command: Option<String>,
    /// stdio 的命令参数（原文保留，不做 shell 转义）。
    pub args: Vec<String>,
    /// 远程服务器地址。
    pub url: Option<String>,
    /// 环境变量**名**（按名字排序）。
    ///
    /// 故意不保存值：`env` 里通常是 API token，扫一遍配置不该把密钥读进内存、
    /// 更不该出现在 UI 或日志里。权限预览只需要数量与名字。
    pub env_keys: Vec<String>,
}

/// 本机 MCP 配置扫描结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpScanReport {
    /// 扫到的服务器（按 `source`、`name` 排序）。
    pub found: Vec<FoundMcpServer>,
    /// 实际存在并读取过的配置文件（含解析失败的，便于用户核对）。
    pub files: Vec<String>,
    /// 人话说明：扫了几个位置、命中几个文件、哪个文件坏了。
    pub note: String,
}

/// 常见 MCP 配置文件相对 `home` 的位置（按顺序扫描，存在才读）。
const MCP_CONFIG_CANDIDATES: &[&str] = &[
    ".claude/mcp.json",
    ".claude.json",
    // Claude Desktop（macOS）
    "Library/Application Support/Claude/claude_desktop_config.json",
    ".codex/mcp.json",
    ".cursor/mcp.json",
    // Claude Desktop（Windows）
    "AppData/Roaming/Claude/claude_desktop_config.json",
];

/// 扫描本机常见的 MCP 配置文件（Claude Code / Claude Desktop / Codex / Cursor）。
///
/// 只读、不调用外部命令、不改任何配置；坏 JSON 只记进 [`McpScanReport::note`]，
/// 不影响其它文件。`home` 可注入，测试与「扫另一个账号的机器」都能用。
pub fn scan_local_configs(home: &Path) -> McpScanReport {
    let mut found: Vec<FoundMcpServer> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();

    for relative in MCP_CONFIG_CANDIDATES {
        let path = home.join(relative);
        if !path.is_file() {
            continue;
        }
        files.push(path.display().to_string());
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                problems.push(format!("`{}` 读取失败：{error}", path.display()));
                continue;
            }
        };
        let document: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                problems.push(format!(
                    "`{}` 不是合法 JSON（{error}），已跳过",
                    path.display()
                ));
                continue;
            }
        };
        let Some(servers) = document.get("mcpServers") else {
            problems.push(format!("`{}` 里没有 mcpServers", path.display()));
            continue;
        };
        let Some(servers) = servers.as_object() else {
            problems.push(format!("`{}` 的 mcpServers 不是对象", path.display()));
            continue;
        };
        for (name, config) in servers {
            found.push(found_server(&path, name, config));
        }
    }

    found.sort_by(|left, right| {
        left.source
            .cmp(&right.source)
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut note = if files.is_empty() {
        format!(
            "没有找到本机 MCP 配置（已检查 Claude / Claude Desktop / Codex / Cursor 的 {} 个常见位置）",
            MCP_CONFIG_CANDIDATES.len()
        )
    } else {
        format!(
            "扫描 {} 个常见位置，读取 {} 个配置文件，解析出 {} 个 MCP 服务器",
            MCP_CONFIG_CANDIDATES.len(),
            files.len(),
            found.len()
        )
    };
    if !problems.is_empty() {
        note.push('；');
        note.push_str(&problems.join("；"));
    }

    McpScanReport { found, files, note }
}

/// 把一条 `mcpServers` 条目摊平成 [`FoundMcpServer`]。
fn found_server(source: &Path, name: &str, config: &serde_json::Value) -> FoundMcpServer {
    let command = config
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let args = config
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let url = config
        .get("url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut env_keys: Vec<String> = config
        .get("env")
        .and_then(serde_json::Value::as_object)
        .map(|env| env.keys().cloned().collect())
        .unwrap_or_default();
    env_keys.sort();

    FoundMcpServer {
        source: source.display().to_string(),
        name: name.to_string(),
        transport: detect_transport(config, command.as_deref(), url.as_deref()),
        command,
        args,
        url,
        env_keys,
    }
}

/// 传输方式：先看配置里的 `transport` / `type`，再按 command/url 推断。
fn detect_transport(
    config: &serde_json::Value,
    command: Option<&str>,
    url: Option<&str>,
) -> String {
    for key in ["transport", "type"] {
        if let Some(value) = config.get(key).and_then(serde_json::Value::as_str) {
            let normalized = value.trim().to_ascii_lowercase();
            match normalized.as_str() {
                "stdio" | "sse" | "http" | "streamable-http" | "streamablehttp" => {
                    return if normalized.starts_with("streamable") {
                        "http".to_string()
                    } else {
                        normalized
                    };
                }
                _ => {}
            }
        }
    }
    if command.is_some() {
        return McpTransport::Stdio.id().to_string();
    }
    if let Some(url) = url {
        // 常见约定：以 `/sse` 结尾的是旧版 SSE 端点，其余按 Streamable HTTP 处理。
        return if url.trim_end_matches('/').ends_with("/sse") {
            McpTransport::Sse.id().to_string()
        } else {
            McpTransport::Http.id().to_string()
        };
    }
    "unknown".to_string()
}

/// 一条服务器「会拿到什么权限」的人类可读预览（中文，直接挂到确认弹窗里）。
///
/// 只描述配置本身表达了什么，不做安全判断：是否导入由用户决定。
pub fn preview_permissions(server: &FoundMcpServer) -> Vec<String> {
    const MAX_COMMAND_CHARS: usize = 200;
    let mut lines: Vec<String> = Vec::new();
    if let Some(command) = &server.command {
        let mut line = format!("执行命令：{command}");
        if !server.args.is_empty() {
            line.push(' ');
            line.push_str(&server.args.join(" "));
        }
        if line.chars().count() > MAX_COMMAND_CHARS {
            let truncated: String = line.chars().take(MAX_COMMAND_CHARS).collect();
            line = format!("{truncated}…");
        }
        lines.push(line);
    }
    if let Some(url) = &server.url {
        lines.push(format!("访问 URL：{url}（{}）", server.transport));
    }
    if !server.env_keys.is_empty() {
        lines.push(format!(
            "环境变量：{} 个（{}）",
            server.env_keys.len(),
            server.env_keys.join("、")
        ));
    }
    if lines.is_empty() {
        lines.push("配置里既没有命令也没有 URL，无法判断权限".to_string());
    }
    lines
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

    // ── 本机配置扫描 ───────────────────────────────────────────────────────

    fn write_config(path: &Path, body: &str) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, body)?;
        Ok(())
    }

    #[test]
    fn scan_local_configs_reads_every_known_location() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempDir::new()?;
        write_config(
            &home.path().join(".claude/mcp.json"),
            r#"{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
      "env": {"TOKEN": "不该被读进来", "HOME_DIR": "/Users/demo"}
    },
    "remote": {"url": "https://example.com/mcp", "transport": "sse"}
  }
}"#,
        )?;
        write_config(
            &home.path().join(".cursor/mcp.json"),
            r#"{"mcpServers": {"memory": {"command": "uvx", "args": ["mcp-server-memory"]}}}"#,
        )?;
        // 坏 JSON：只记 note，不能拖垮整次扫描。
        write_config(&home.path().join(".codex/mcp.json"), "{不是 JSON")?;
        write_config(
            &home
                .path()
                .join("Library/Application Support/Claude/claude_desktop_config.json"),
            r#"{"mcpServers": {"desktop": {"command": "node", "args": ["server.js"]}}}"#,
        )?;

        let report = scan_local_configs(home.path());
        assert_eq!(report.files.len(), 4, "files：{:?}", report.files);
        assert_eq!(report.found.len(), 4, "found：{:?}", report.found);

        let filesystem = report
            .found
            .iter()
            .find(|server| server.name == "filesystem")
            .ok_or("缺少 filesystem")?;
        assert!(
            filesystem.source.ends_with(".claude/mcp.json"),
            "{}",
            filesystem.source
        );
        assert_eq!(filesystem.transport, "stdio");
        assert_eq!(filesystem.command.as_deref(), Some("npx"));
        assert_eq!(
            filesystem.args,
            vec![
                "-y".to_string(),
                "@modelcontextprotocol/server-filesystem".to_string(),
                "/tmp".to_string()
            ]
        );
        assert_eq!(filesystem.url, None);
        assert_eq!(
            filesystem.env_keys,
            vec!["HOME_DIR".to_string(), "TOKEN".to_string()],
            "只保留变量名，且按名字排序"
        );
        assert!(
            !serde_json::to_string(filesystem)?.contains("不该被读进来"),
            "值不能被带出来"
        );

        let remote = report
            .found
            .iter()
            .find(|server| server.name == "remote")
            .ok_or("缺少 remote")?;
        assert_eq!(remote.transport, "sse");
        assert_eq!(remote.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(remote.command, None);

        let desktop = report
            .found
            .iter()
            .find(|server| server.name == "desktop")
            .ok_or("缺少 desktop")?;
        assert!(
            desktop
                .source
                .contains("Application Support/Claude/claude_desktop_config.json"),
            "{}",
            desktop.source
        );

        assert!(
            report.note.contains("不是合法 JSON"),
            "note 必须说明坏文件：{}",
            report.note
        );
        assert!(report.note.contains(".codex/mcp.json"), "{}", report.note);
        Ok(())
    }

    #[test]
    fn scan_local_configs_handles_empty_and_missing_home() -> Result<(), Box<dyn std::error::Error>>
    {
        let home = TempDir::new()?;
        let report = scan_local_configs(home.path());
        assert!(report.found.is_empty());
        assert!(report.files.is_empty());
        assert!(
            report.note.contains("没有找到本机 MCP 配置"),
            "{}",
            report.note
        );

        // home 根本不存在时同样安静返回空结果。
        let missing = home.path().join("does-not-exist");
        let report = scan_local_configs(&missing);
        assert!(report.found.is_empty());
        assert!(report.files.is_empty());
        Ok(())
    }

    #[test]
    fn preview_permissions_describes_command_url_and_env() {
        let stdio = FoundMcpServer {
            source: "/home/u/.claude/mcp.json".to_string(),
            name: "filesystem".to_string(),
            transport: "stdio".to_string(),
            command: Some("npx".to_string()),
            args: vec![
                "-y".to_string(),
                "server-filesystem".to_string(),
                "/tmp".to_string(),
            ],
            url: None,
            env_keys: vec!["HOME_DIR".to_string(), "TOKEN".to_string()],
        };
        let lines = preview_permissions(&stdio);
        assert_eq!(
            lines[0], "执行命令：npx -y server-filesystem /tmp",
            "命令与参数要拼成一行"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "环境变量：2 个（HOME_DIR、TOKEN）"),
            "{lines:?}"
        );

        let remote = FoundMcpServer {
            transport: "http".to_string(),
            command: None,
            args: Vec::new(),
            url: Some("https://example.com/mcp".to_string()),
            env_keys: Vec::new(),
            ..stdio.clone()
        };
        let lines = preview_permissions(&remote);
        assert_eq!(lines, vec!["访问 URL：https://example.com/mcp（http）"]);

        // 超长命令要截断，别把确认弹窗撑爆。
        let long = FoundMcpServer {
            args: (0..40).map(|_| "arg-value".to_string()).collect(),
            ..stdio
        };
        let lines = preview_permissions(&long);
        assert!(lines[0].ends_with('…'), "{}", lines[0]);
        assert!(lines[0].chars().count() <= 201, "{}", lines[0]);

        // 既没命令也没 URL：给一句明确说明，而不是空列表。
        let empty = FoundMcpServer {
            transport: "unknown".to_string(),
            command: None,
            args: Vec::new(),
            url: None,
            env_keys: Vec::new(),
            source: "x".to_string(),
            name: "x".to_string(),
        };
        assert_eq!(preview_permissions(&empty).len(), 1);
    }
}
