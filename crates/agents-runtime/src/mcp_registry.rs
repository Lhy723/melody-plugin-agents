//! MCP Registry（官方注册表）搜索与安装预览。
//!
//! 三件事：
//!
//! 1. **搜索**：`GET https://registry.modelcontextprotocol.io/v0/servers`，
//!    支持关键词、分页 cursor 与条数上限；查询串严格按 RFC 3986 编码。
//! 2. **推导配置**：npm 包 → `npx -y <id>`，pypi 包 → `uvx <id>`，
//!    `remotes` 里的 `sse` / `streamable-http` → 远程 URL；推导不出来的条目标
//!    「需手动配置」并说明原因，绝不瞎猜命令。
//! 3. **安装预览**：写入哪个 `mcp.json`、服务器名、是否覆盖、要执行的完整命令
//!    或 URL、需要哪些环境变量、以及本地进程/网络风险提示。本机扫描导入
//!    （`mcp::scan_local_configs`）与在线安装共用同一份预览结构。
//!
//! 网络请求一律经 [`HttpTransport`]，测试注入只记录请求的替身，不回真网。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{RuntimeError, RuntimeResult};
use crate::http::{HttpRequest, HttpTransport};
use crate::mcp::{preview_permissions, FoundMcpServer, McpServerConfig, McpTransport};

/// 官方 MCP Registry 根地址。
pub const REGISTRY_BASE_URL: &str = "https://registry.modelcontextprotocol.io";

/// 单次搜索请求允许的最大条数。
pub const REGISTRY_MAX_LIMIT: usize = 100;

/// 默认搜索条数。
pub const REGISTRY_DEFAULT_LIMIT: usize = 20;

/// 注册表里的一个服务器（已推导成可执行配置）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryServerSummary {
    /// 注册表里的全名（常见 `io.github.user/server`）。
    pub name: String,
    /// 展示名。
    pub title: Option<String>,
    /// 说明。
    pub description: Option<String>,
    /// 版本。
    pub version: Option<String>,
    /// 传输方式：`stdio` / `sse` / `http` / `manual`。
    pub transport: String,
    /// stdio 启动命令（`npx` / `uvx`）。
    pub command: Option<String>,
    /// 启动参数。
    pub args: Vec<String>,
    /// 远程地址。
    pub url: Option<String>,
    /// 声明的环境变量**名**（含可选变量；只存名字，不取值）。
    pub env_keys: Vec<String>,
    /// 是否无法自动推导配置。
    pub needs_manual_config: bool,
    /// 无法推导的原因（中文）。
    pub manual_reason: Option<String>,
}

impl RegistryServerSummary {
    /// 把摘要转成 `mcp.json` 配置。
    ///
    /// 环境变量只保留键名，值必须由用户填写：这里返回的配置不会携带空值占位。
    pub fn to_config(&self) -> RuntimeResult<McpServerConfig> {
        if self.needs_manual_config {
            return Err(RuntimeError::mcp(format!(
                "`{}` 需要手动配置：{}",
                self.name,
                self.manual_reason
                    .as_deref()
                    .unwrap_or("注册表没有给出可执行信息")
            )));
        }
        if let Some(command) = &self.command {
            return Ok(McpServerConfig::stdio(command.clone()).with_args(self.args.clone()));
        }
        if let Some(url) = &self.url {
            let transport = match self.transport.as_str() {
                "sse" => McpTransport::Sse,
                _ => McpTransport::Http,
            };
            return Ok(McpServerConfig::remote(url.clone(), transport));
        }
        Err(RuntimeError::mcp(format!(
            "`{}` 既没有可执行命令也没有远程 URL",
            self.name
        )))
    }

    /// 一句话标题（UI 列表用）。
    pub fn label(&self) -> String {
        match &self.title {
            Some(title) if !title.trim().is_empty() => title.clone(),
            _ => self.name.clone(),
        }
    }
}

/// 一页搜索结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrySearchPage {
    /// 本页条目。
    pub items: Vec<RegistryServerSummary>,
    /// 下一页 cursor（没有更多时为 `None`）。
    pub next_cursor: Option<String>,
    /// 总数提示（可能没有）。
    ///
    /// 只在响应显式给出 `total` / `totalCount`，或已经是最后一页（`metadata.count`
    /// 即全集）时才有值；分页中间页的 `count` 只是本页条数，不会冒充总数。
    pub total_hint: Option<u64>,
}

/// 安装预览（在线安装与本机导入共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpInstallPreview {
    /// 目标 `mcp.json` 路径。
    pub target_path: String,
    /// 服务器名。
    pub server_name: String,
    /// 目标配置里是否已有同名服务器。
    pub will_overwrite: bool,
    /// 传输方式。
    pub transport: String,
    /// 逐行权限/风险说明（中文，直接挂确认弹窗）。
    pub permission_lines: Vec<String>,
}

/// 注册表客户端。
pub struct RegistryClient {
    http: Arc<dyn HttpTransport>,
    base_url: String,
}

impl RegistryClient {
    /// 用官方地址构造。
    pub fn new(http: Arc<dyn HttpTransport>) -> Self {
        Self {
            http,
            base_url: REGISTRY_BASE_URL.to_string(),
        }
    }

    /// 指定根地址（测试 / 镜像）。
    pub fn with_base_url(http: Arc<dyn HttpTransport>, base_url: impl Into<String>) -> Self {
        Self {
            http,
            base_url: base_url.into(),
        }
    }

    /// 拼一次搜索请求的 URL（query 与 cursor 都做 RFC 3986 编码）。
    pub fn search_url(&self, query: &str, limit: usize, cursor: Option<&str>) -> String {
        let base = self.base_url.trim_end_matches('/');
        let limit = limit.clamp(1, REGISTRY_MAX_LIMIT);
        let mut url = format!(
            "{base}/v0/servers?search={}&limit={limit}",
            percent_encode(query)
        );
        if let Some(cursor) = cursor {
            if !cursor.is_empty() {
                url.push_str("&cursor=");
                url.push_str(&percent_encode(cursor));
            }
        }
        url
    }

    /// 搜索注册表。
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> RuntimeResult<RegistrySearchPage> {
        let url = self.search_url(query, limit, cursor);
        let request = HttpRequest::new("GET", url).with_header("accept", "application/json");
        let response = self.http.send(request).await?;
        if !response.is_success() {
            return Err(RuntimeError::mcp(format!(
                "MCP Registry 返回 HTTP {}：{}",
                response.status,
                truncate(response.text().trim(), 300)
            )));
        }
        let value: Value = serde_json::from_str(&response.text()).map_err(|error| {
            RuntimeError::mcp(format!("MCP Registry 响应不是合法 JSON：{error}"))
        })?;
        Ok(parse_search_page(&value))
    }
}

/// 解析一页搜索结果（兼容 `servers` / `items` / 裸数组三种形状）。
pub fn parse_search_page(value: &Value) -> RegistrySearchPage {
    let raw_items = value
        .get("servers")
        .and_then(Value::as_array)
        .or_else(|| value.get("items").and_then(Value::as_array))
        .or_else(|| value.as_array());
    let mut items = Vec::new();
    if let Some(raw_items) = raw_items {
        for raw in raw_items {
            if let Some(item) = parse_server_summary(raw) {
                items.push(item);
            }
        }
    }
    let metadata = value.get("metadata");
    let next_cursor = metadata
        .and_then(|metadata| metadata.get("nextCursor"))
        .and_then(Value::as_str)
        .or_else(|| value.get("next_cursor").and_then(Value::as_str))
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    // 官方注册表的 `metadata.count` 是**本页条数**，不是总数（实测 limit=2 时
    // count=2 且还有 nextCursor）。只有在没有下一页（本页即全集）或响应显式给出
    // total/totalCount 时才把它当作总数提示，避免 UI 显示成「共 2 个」。
    let explicit_total = value
        .get("total")
        .and_then(Value::as_u64)
        .or_else(|| {
            metadata
                .and_then(|metadata| metadata.get("totalCount"))
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            metadata
                .and_then(|metadata| metadata.get("total"))
                .and_then(Value::as_u64)
        });
    let page_count = metadata
        .and_then(|metadata| metadata.get("count"))
        .and_then(Value::as_u64);
    let total_hint = explicit_total.or_else(|| {
        if next_cursor.is_none() {
            page_count
        } else {
            None
        }
    });
    RegistrySearchPage {
        items,
        next_cursor,
        total_hint,
    }
}

/// 解析单个服务器条目（`{"server": {...}}` 或裸对象）。
pub fn parse_server_summary(raw: &Value) -> Option<RegistryServerSummary> {
    let server = raw.get("server").unwrap_or(raw);
    let name = string_field(server, "name")?;
    let title = string_field(server, "title");
    let description = string_field(server, "description");
    let version = string_field(server, "version");

    let packages = server.get("packages").and_then(Value::as_array);
    let mut chosen: Option<(String, Vec<String>, Vec<String>)> = None;
    let mut saw_oci = false;
    if let Some(packages) = packages {
        for package in packages {
            let registry_type = string_field(package, "registryType")
                .or_else(|| string_field(package, "registry_type"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            let identifier = string_field(package, "identifier")
                .or_else(|| string_field(package, "name"))
                .unwrap_or_default();
            match registry_type.as_str() {
                "npm" if !identifier.is_empty() => {
                    chosen = Some((
                        "npx".to_string(),
                        vec!["-y".to_string(), identifier],
                        package_env_keys(package),
                    ));
                    break;
                }
                "pypi" if !identifier.is_empty() => {
                    chosen = Some((
                        "uvx".to_string(),
                        vec![identifier],
                        package_env_keys(package),
                    ));
                    break;
                }
                "oci" => saw_oci = true,
                _ => {}
            }
        }
    }

    let mut remote: Option<(String, String)> = None;
    if let Some(remotes) = server.get("remotes").and_then(Value::as_array) {
        for candidate in remotes {
            let Some(url) = string_field(candidate, "url") else {
                continue;
            };
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                continue;
            }
            let kind = string_field(candidate, "type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let transport = if kind.contains("sse") { "sse" } else { "http" };
            remote = Some((transport.to_string(), url));
            break;
        }
    }

    let (transport, command, args, url, env_keys, needs_manual_config, manual_reason) =
        if let Some((command, args, env_keys)) = chosen {
            (
                "stdio".to_string(),
                Some(command),
                args,
                None,
                env_keys,
                false,
                None,
            )
        } else if let Some((transport, url)) = remote {
            (
                transport,
                None,
                Vec::new(),
                Some(url),
                Vec::new(),
                false,
                None,
            )
        } else {
            let reason = if saw_oci {
                "仅提供容器（oci）包，需要手动配置容器运行方式"
            } else {
                "注册表没有提供可推导的 npm/pypi 包或远程地址，需要手动配置"
            };
            (
                "manual".to_string(),
                None,
                Vec::new(),
                None,
                Vec::new(),
                true,
                Some(reason.to_string()),
            )
        };

    Some(RegistryServerSummary {
        name,
        title,
        description,
        version,
        transport,
        command,
        args,
        url,
        env_keys,
        needs_manual_config,
        manual_reason,
    })
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn package_env_keys(package: &Value) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    if let Some(variables) = package
        .get("environmentVariables")
        .and_then(Value::as_array)
    {
        for variable in variables {
            if let Some(name) = string_field(variable, "name") {
                if !keys.iter().any(|existing| existing == &name) {
                    keys.push(name);
                }
            }
        }
    }
    keys.sort();
    keys
}

/// RFC 3986 百分号编码（保留 unreserved 字符）。
pub fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// 生成在线安装预览。
pub fn preview_registry_install(
    target_path: &Path,
    summary: &RegistryServerSummary,
    existing: &BTreeMap<String, McpServerConfig>,
) -> McpInstallPreview {
    let will_overwrite = existing.contains_key(&summary.name);
    let mut lines = Vec::new();
    if let Some(command) = &summary.command {
        let mut line = format!("执行命令：{command}");
        if !summary.args.is_empty() {
            line.push(' ');
            line.push_str(&summary.args.join(" "));
        }
        lines.push(truncate(&line, 200));
    }
    if let Some(url) = &summary.url {
        lines.push(format!("访问 URL：{url}（{}）", summary.transport));
    }
    if !summary.env_keys.is_empty() {
        lines.push(format!(
            "环境变量：{} 个（{}）",
            summary.env_keys.len(),
            summary.env_keys.join("、")
        ));
    }
    if summary.needs_manual_config {
        lines.push(format!(
            "需要手动配置：{}",
            summary
                .manual_reason
                .as_deref()
                .unwrap_or("注册表没有给出可执行信息")
        ));
    }
    push_risk_line(&mut lines, &summary.transport);
    lines.push(format!("将写入：{}", target_path.display()));
    if will_overwrite {
        lines.push(format!(
            "目标配置里已有同名服务器 `{}`，保存将覆盖原配置（写前会自动备份）",
            summary.name
        ));
    }
    McpInstallPreview {
        target_path: target_path.display().to_string(),
        server_name: summary.name.clone(),
        will_overwrite,
        transport: summary.transport.clone(),
        permission_lines: lines,
    }
}

/// 生成本机扫描导入的预览（权限说明复用 [`preview_permissions`]）。
pub fn preview_local_import(
    target_path: &Path,
    found: &FoundMcpServer,
    existing: &BTreeMap<String, McpServerConfig>,
) -> McpInstallPreview {
    let mut lines = preview_permissions(found);
    push_risk_line(&mut lines, &found.transport);
    lines.push(format!("将写入：{}", target_path.display()));
    if existing.contains_key(&found.name) {
        lines.push(format!(
            "目标配置里已有同名服务器 `{}`，保存将覆盖原配置（写前会自动备份）",
            found.name
        ));
    }
    McpInstallPreview {
        target_path: target_path.display().to_string(),
        server_name: found.name.clone(),
        will_overwrite: existing.contains_key(&found.name),
        transport: found.transport.clone(),
        permission_lines: lines,
    }
}

fn push_risk_line(lines: &mut Vec<String>, transport: &str) {
    match transport {
        "stdio" => lines.push(
            "风险提示：安装后会以当前用户身份在本机启动子进程，可读写本机文件并访问网络"
                .to_string(),
        ),
        "sse" | "http" => lines
            .push("风险提示：远程服务器会收到会话内容与工具调用参数，请确认该地址可信".to_string()),
        _ => {}
    }
}

fn truncate(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use std::sync::Mutex;

    struct FakeHttp {
        requests: Mutex<Vec<HttpRequest>>,
        response: HttpResponse,
    }

    impl FakeHttp {
        fn new(response: HttpResponse) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                response,
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for FakeHttp {
        async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse> {
            if let Ok(mut guard) = self.requests.lock() {
                guard.push(request);
            }
            Ok(self.response.clone())
        }
    }

    fn registry_json() -> Value {
        serde_json::json!({
            "servers": [
                {
                    "server": {
                        "name": "io.modelcontextprotocol/filesystem",
                        "title": "文件系统",
                        "description": "读写本地目录",
                        "version": "1.2.3",
                        "packages": [
                            {
                                "registryType": "npm",
                                "identifier": "@modelcontextprotocol/server-filesystem",
                                "environmentVariables": [
                                    {"name": "HOME_DIR"},
                                    {"name": "API_TOKEN"}
                                ]
                            }
                        ]
                    }
                },
                {
                    "server": {
                        "name": "io.example/pypi-memory",
                        "version": "0.4.0",
                        "packages": [
                            {"registryType": "pypi", "identifier": "mcp-server-memory"}
                        ]
                    }
                },
                {
                    "server": {
                        "name": "io.example/remote",
                        "remotes": [
                            {"type": "streamable-http", "url": "https://mcp.example.com/mcp"},
                            {"type": "sse", "url": "https://mcp.example.com/sse"}
                        ]
                    }
                },
                {
                    "server": {
                        "name": "io.example/container",
                        "packages": [{"registryType": "oci", "identifier": "ghcr.io/x/y"}]
                    }
                },
                {"server": {"name": ""}}
            ],
            "metadata": {"nextCursor": "page two", "count": 42}
        })
    }

    #[test]
    fn percent_encode_follows_rfc3986() {
        assert_eq!(percent_encode("abc-._~"), "abc-._~");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a/b"), "a%2Fb");
        assert_eq!(percent_encode("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn search_url_encodes_query_clamps_limit_and_passes_cursor() {
        let http = Arc::new(FakeHttp::new(HttpResponse::new(200, "{}")));
        let client = RegistryClient::new(http);
        let url = client.search_url("filesystem server/中文", 0, None);
        assert!(url.starts_with(REGISTRY_BASE_URL), "{url}");
        assert!(
            url.contains("search=filesystem%20server%2F%E4%B8%AD%E6%96%87"),
            "{url}"
        );
        assert!(url.contains("limit=1"), "limit 下限 1：{url}");
        assert!(!url.contains("cursor="), "{url}");

        let url = client.search_url("x", 9999, Some("page two/cursor"));
        assert!(url.contains("limit=100"), "limit 上限 100：{url}");
        assert!(url.contains("cursor=page%20two%2Fcursor"), "{url}");

        // 空 cursor 不附加参数。
        let url = client.search_url("x", 20, Some(""));
        assert!(!url.contains("cursor="), "{url}");
    }

    #[tokio::test]
    async fn search_sends_get_and_parses_page() -> Result<(), Box<dyn std::error::Error>> {
        let http = Arc::new(FakeHttp::new(HttpResponse::new(
            200,
            registry_json().to_string(),
        )));
        let client = RegistryClient::with_base_url(http.clone(), "https://mirror.example.com/");
        let page = client.search("filesystem", 5, Some("abc")).await?;

        let requests = http.requests.lock().map_err(|_| "锁被污染")?;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].url,
            "https://mirror.example.com/v0/servers?search=filesystem&limit=5&cursor=abc"
        );
        assert_eq!(requests[0].header("accept"), Some("application/json"));

        assert_eq!(page.items.len(), 4, "空名字条目要跳过");
        assert_eq!(page.next_cursor.as_deref(), Some("page two"));
        assert_eq!(
            page.total_hint, None,
            "有下一页时 metadata.count 只是本页条数，不能当总数"
        );
        Ok(())
    }

    #[test]
    fn parses_npm_pypi_remote_and_manual_entries() -> Result<(), Box<dyn std::error::Error>> {
        let page = parse_search_page(&registry_json());
        assert_eq!(page.items.len(), 4);

        let npm = &page.items[0];
        assert_eq!(npm.name, "io.modelcontextprotocol/filesystem");
        assert_eq!(npm.label(), "文件系统");
        assert_eq!(npm.version.as_deref(), Some("1.2.3"));
        assert_eq!(npm.transport, "stdio");
        assert_eq!(npm.command.as_deref(), Some("npx"));
        assert_eq!(
            npm.args,
            vec![
                "-y".to_string(),
                "@modelcontextprotocol/server-filesystem".to_string()
            ]
        );
        assert_eq!(
            npm.env_keys,
            vec!["API_TOKEN".to_string(), "HOME_DIR".to_string()]
        );
        assert!(!npm.needs_manual_config);

        let pypi = &page.items[1];
        assert_eq!(pypi.command.as_deref(), Some("uvx"));
        assert_eq!(pypi.args, vec!["mcp-server-memory".to_string()]);

        let remote = &page.items[2];
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.url.as_deref(), Some("https://mcp.example.com/mcp"));
        assert_eq!(remote.command, None);

        let manual = &page.items[3];
        assert!(manual.needs_manual_config);
        assert_eq!(manual.transport, "manual");
        assert!(
            manual
                .manual_reason
                .as_deref()
                .unwrap_or_default()
                .contains("容器"),
            "{:?}",
            manual.manual_reason
        );
        Ok(())
    }

    #[test]
    fn prefers_stdio_over_remotes_and_falls_back_to_sse() -> Result<(), Box<dyn std::error::Error>>
    {
        let raw = serde_json::json!({"server": {
            "name": "io.example/both",
            "packages": [{"registryType": "npm", "identifier": "pkg"}],
            "remotes": [{"type": "sse", "url": "https://x/sse"}]
        }});
        let summary = parse_server_summary(&raw).ok_or("summary 必须解析成功")?;
        assert_eq!(summary.transport, "stdio");
        assert_eq!(summary.command.as_deref(), Some("npx"));

        let raw = serde_json::json!({"server": {
            "name": "io.example/sse",
            "remotes": [{"type": "sse", "url": "https://x/sse"}]
        }});
        let summary = parse_server_summary(&raw).ok_or("summary 必须解析成功")?;
        assert_eq!(summary.transport, "sse");
        assert_eq!(summary.url.as_deref(), Some("https://x/sse"));

        // 非 http(s) 的 remote 直接忽略 → 手动配置。
        let raw = serde_json::json!({"server": {
            "name": "io.example/bad-remote",
            "remotes": [{"type": "sse", "url": "file:///etc/passwd"}]
        }});
        let summary = parse_server_summary(&raw).ok_or("summary 必须解析成功")?;
        assert!(summary.needs_manual_config);
        Ok(())
    }

    #[test]
    fn manual_entries_do_not_guess_commands() -> Result<(), Box<dyn std::error::Error>> {
        let raw = serde_json::json!({"server": {"name": "io.example/empty"}});
        let summary = parse_server_summary(&raw).ok_or("summary 必须解析成功")?;
        assert!(summary.needs_manual_config);
        assert_eq!(summary.command, None);
        assert!(summary.manual_reason.is_some());

        let error = summary.to_config().err().ok_or("手动条目不能生成配置")?;
        assert!(error.to_string().contains("需要手动配置"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn to_config_builds_stdio_and_remote() -> Result<(), Box<dyn std::error::Error>> {
        let page = parse_search_page(&registry_json());
        let npm = page.items[0].to_config()?;
        assert_eq!(npm.command.as_deref(), Some("npx"));
        assert_eq!(npm.args.len(), 2);
        assert!(npm.env.is_empty(), "环境变量值必须留给用户填");
        npm.validate()?;

        let remote = page.items[2].to_config()?;
        assert_eq!(remote.transport, McpTransport::Http);
        assert_eq!(remote.url.as_deref(), Some("https://mcp.example.com/mcp"));
        remote.validate()?;
        Ok(())
    }

    #[test]
    fn registry_preview_lists_command_env_risks_and_overwrite() {
        let page = parse_search_page(&registry_json());
        let summary = &page.items[0];
        let target = Path::new("/tmp/demo/mcp.json");
        let mut existing = BTreeMap::new();
        existing.insert(summary.name.clone(), McpServerConfig::stdio("npx"));
        let preview = preview_registry_install(target, summary, &existing);
        assert_eq!(preview.target_path, "/tmp/demo/mcp.json");
        assert_eq!(preview.server_name, summary.name);
        assert!(preview.will_overwrite);
        assert_eq!(preview.transport, "stdio");
        let lines = preview.permission_lines.join("\n");
        assert!(
            lines.contains("执行命令：npx -y @modelcontextprotocol/server-filesystem"),
            "{lines}"
        );
        assert!(
            lines.contains("环境变量：2 个（API_TOKEN、HOME_DIR）"),
            "{lines}"
        );
        assert!(lines.contains("在本机启动子进程"), "{lines}");
        assert!(lines.contains("将写入：/tmp/demo/mcp.json"), "{lines}");
        assert!(lines.contains("保存将覆盖原配置"), "{lines}");

        let empty = BTreeMap::new();
        let preview = preview_registry_install(target, &page.items[2], &empty);
        assert!(!preview.will_overwrite);
        let lines = preview.permission_lines.join("\n");
        assert!(
            lines.contains("访问 URL：https://mcp.example.com/mcp（http）"),
            "{lines}"
        );
        assert!(lines.contains("确认该地址可信"), "{lines}");
    }

    #[test]
    fn local_import_preview_reuses_permission_lines() {
        let found = FoundMcpServer {
            source: "/home/u/.claude/mcp.json".to_string(),
            name: "filesystem".to_string(),
            transport: "stdio".to_string(),
            command: Some("npx".to_string()),
            args: vec!["-y".to_string(), "server-filesystem".to_string()],
            url: None,
            env_keys: vec!["TOKEN".to_string()],
        };
        let existing = BTreeMap::new();
        let preview = preview_local_import(Path::new("/tmp/mcp.json"), &found, &existing);
        assert!(!preview.will_overwrite);
        assert_eq!(preview.server_name, "filesystem");
        let lines = preview.permission_lines.join("\n");
        assert!(
            lines.contains("执行命令：npx -y server-filesystem"),
            "{lines}"
        );
        assert!(lines.contains("环境变量：1 个（TOKEN）"), "{lines}");
        assert!(lines.contains("在本机启动子进程"), "{lines}");
        assert!(lines.contains("将写入：/tmp/mcp.json"), "{lines}");
    }

    #[tokio::test]
    async fn search_reports_http_errors_and_bad_json() -> Result<(), Box<dyn std::error::Error>> {
        let http = Arc::new(FakeHttp::new(HttpResponse::new(503, "服务维护中")));
        let client = RegistryClient::new(http);
        let error = client
            .search("x", 10, None)
            .await
            .err()
            .ok_or("HTTP 错误必须失败")?;
        let text = error.to_string();
        assert!(text.contains("HTTP 503"), "实际：{text}");
        assert!(text.contains("服务维护中"), "实际：{text}");

        let http = Arc::new(FakeHttp::new(HttpResponse::new(200, "{不是 JSON")));
        let client = RegistryClient::new(http);
        let error = client
            .search("x", 10, None)
            .await
            .err()
            .ok_or("坏 JSON 必须失败")?;
        assert!(error.to_string().contains("不是合法 JSON"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn parse_page_accepts_items_key_array_and_missing_metadata() {
        let page = parse_search_page(&serde_json::json!({
            "items": [{"name": "io.example/direct"}]
        }));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].name, "io.example/direct");
        assert!(page.next_cursor.is_none());
        assert!(page.total_hint.is_none());

        let page = parse_search_page(&serde_json::json!([
            {"name": "io.example/a"},
            {"server": {"name": "io.example/b"}}
        ]));
        assert_eq!(page.items.len(), 2);

        let page = parse_search_page(&serde_json::json!({}));
        assert!(page.items.is_empty());
        assert!(page.next_cursor.is_none());

        // 末页（没有 cursor）的 count 可以当总数；中间页不行；显式 total 优先。
        let page = parse_search_page(&serde_json::json!({
            "servers": [], "metadata": {"count": 3}
        }));
        assert_eq!(page.total_hint, Some(3));
        let page = parse_search_page(&serde_json::json!({
            "servers": [], "metadata": {"count": 2, "nextCursor": "x"}
        }));
        assert_eq!(page.total_hint, None);
        let page = parse_search_page(&serde_json::json!({
            "servers": [], "total": 77
        }));
        assert_eq!(page.total_hint, Some(77));
    }
}
