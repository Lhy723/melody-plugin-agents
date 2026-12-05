//! MCP 注册表搜索缓存与安装准备。
//!
//! 三件事：
//!
//! 1. **搜索缓存**：`McpSearch` 的结果按 `server_key`（注册表全名）留在内存里，
//!    后续的「预览 / 安装」只凭这个键就能找回完整条目 —— UI 不需要把整条 JSON
//!    往返一遍。
//! 2. **安装预览**：注册表条目走 `preview_registry_install`，本机扫描条目走
//!    `preview_local_import`；两者都提前算好「写哪个文件、会不会覆盖、要什么
//!    权限」，并把「确认时要写的配置」一起放进待办表。
//! 3. **可注入**：HTTP 传输层可替换，本机扫描的 `home` 也可替换；
//!    daemon 单测因此不需要真网、也不需要碰真实用户目录。
//!
//! 写盘动作不在这里做：`McpRegistry`（runtime）负责原子写 + 备份，daemon 只在
//! 确认安装时调一次 `upsert`（它内部已经写盘，**不要**再 `save` 造成双写）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agents_runtime::http::{HttpRequest, HttpTransport, ReqwestTransport};
use agents_runtime::mcp::{scan_local_configs, FoundMcpServer, McpServerConfig, McpTransport};
use agents_runtime::mcp_registry::{
    preview_local_import, preview_registry_install, McpInstallPreview, RegistryClient,
    RegistrySearchPage, RegistryServerSummary,
};
use agents_runtime::{RuntimeError, RuntimeResult};

/// 默认每页条数（与注册表默认值一致）。
pub const DEFAULT_SEARCH_LIMIT: usize = 20;

/// 一次安装的完整准备结果（确认时直接用它写盘与登记）。
#[derive(Debug, Clone)]
pub struct PendingInstall {
    /// 写入 `mcp.json` 时用的服务器名。
    pub key: String,
    /// 确认安装时要写的配置。
    pub config: McpServerConfig,
    /// 预览（目标路径 / 覆盖提示 / 权限行）。
    pub preview: McpInstallPreview,
    /// 来源（注册表条目或本机配置），用于补数据库行。
    pub origin: InstallOrigin,
}

/// 安装来源。
#[derive(Debug, Clone)]
pub enum InstallOrigin {
    /// 注册表条目。
    Registry(RegistryServerSummary),
    /// 本机已有配置。
    Local(FoundMcpServer),
}

/// 搜索缓存 + 待安装表。
struct McpCache {
    /// `server_key` → 注册表条目。
    results: BTreeMap<String, RegistryServerSummary>,
    /// `server_key` → 已预览、等待确认的安装。
    pending: BTreeMap<String, PendingInstall>,
    /// 本机扫描的根目录（`None` 表示用 `HOME`）。
    home: Option<PathBuf>,
}

/// MCP 注册表会话（可克隆，克隆体共享同一份缓存）。
#[derive(Clone)]
pub struct McpSession {
    inner: Arc<Mutex<McpCache>>,
    http: Arc<dyn HttpTransport>,
    config_path: PathBuf,
}

impl McpSession {
    /// 指定 `mcp.json` 路径与 HTTP 传输层。
    pub fn new(config_path: PathBuf, http: Arc<dyn HttpTransport>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(McpCache {
                results: BTreeMap::new(),
                pending: BTreeMap::new(),
                home: None,
            })),
            http,
            config_path,
        }
    }

    /// 用生产传输层构造（初始化失败时退化成「永远失败」，让命令给出中文错误）。
    pub fn with_default_transport(config_path: PathBuf) -> Self {
        match ReqwestTransport::new() {
            Ok(transport) => Self::new(config_path, Arc::new(transport)),
            Err(error) => {
                eprintln!("melody.agents：初始化 MCP 注册表 HTTP 客户端失败：{error}");
                Self::new(config_path, Arc::new(UnavailableTransport))
            }
        }
    }

    /// 所有请求都失败的传输层（测试 / 初始化失败兜底）。
    pub fn offline(config_path: PathBuf) -> Self {
        Self::new(config_path, Arc::new(UnavailableTransport))
    }

    /// 目标 `mcp.json` 路径。
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// 覆盖本机扫描的根目录（测试用）。
    pub fn set_local_home(&self, home: impl Into<PathBuf>) -> bool {
        match self.inner.lock() {
            Ok(mut cache) => {
                cache.home = Some(home.into());
                true
            }
            Err(_) => false,
        }
    }

    /// 搜索注册表；成功时把本页条目记进缓存（后一页覆盖同名条目）。
    pub async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<RegistrySearchPage, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("搜索关键字不能为空".to_string());
        }
        let client = RegistryClient::new(Arc::clone(&self.http));
        let page = client
            .search(trimmed, limit, cursor)
            .await
            .map_err(|error| format!("搜索 MCP 注册表失败：{error}"))?;
        let mut cache = self
            .inner
            .lock()
            .map_err(|_| "MCP 搜索缓存锁已损坏".to_string())?;
        for summary in &page.items {
            cache.results.insert(summary.name.clone(), summary.clone());
        }
        Ok(page)
    }

    /// 最近一次搜索结果里的条目。
    pub fn summary(&self, server_key: &str) -> Option<RegistryServerSummary> {
        self.inner
            .lock()
            .ok()
            .and_then(|cache| cache.results.get(server_key).cloned())
    }

    /// 生成（并记住）一次安装预览。
    ///
    /// `existing` 是目标 `mcp.json` 里现有的服务器（用于算「是否覆盖」）。
    /// 先查注册表缓存，再退化到本机扫描；两处都找不到就返回中文错误。
    pub fn prepare_install(
        &self,
        server_key: &str,
        target: &Path,
        existing: &BTreeMap<String, McpServerConfig>,
    ) -> Result<PendingInstall, String> {
        let key = server_key.trim();
        if key.is_empty() {
            return Err("注册表键不能为空".to_string());
        }
        let cached = self
            .inner
            .lock()
            .map_err(|_| "MCP 搜索缓存锁已损坏".to_string())?
            .results
            .get(key)
            .cloned();
        let pending = match cached {
            Some(summary) => {
                if summary.needs_manual_config {
                    return Err(format!(
                        "`{}` 需要在 `mcp.json` 里手动配置：{}",
                        summary.label(),
                        summary
                            .manual_reason
                            .as_deref()
                            .unwrap_or("注册表没有给出可执行信息")
                    ));
                }
                let config = summary
                    .to_config()
                    .map_err(|error| format!("生成 MCP 配置失败：{error}"))?;
                let preview = preview_registry_install(target, &summary, existing);
                PendingInstall {
                    key: summary.name.clone(),
                    config,
                    preview,
                    origin: InstallOrigin::Registry(summary),
                }
            }
            None => {
                let found = self.find_local(key)?;
                let config = config_from_found(&found)?;
                let preview = preview_local_import(target, &found, existing);
                PendingInstall {
                    key: found.name.clone(),
                    config,
                    preview,
                    origin: InstallOrigin::Local(found),
                }
            }
        };
        let mut cache = self
            .inner
            .lock()
            .map_err(|_| "MCP 搜索缓存锁已损坏".to_string())?;
        cache.pending.insert(key.to_string(), pending.clone());
        Ok(pending)
    }

    /// 取出一次已预览的安装（确认时用）。
    pub fn pending(&self, server_key: &str) -> Option<PendingInstall> {
        self.inner
            .lock()
            .ok()
            .and_then(|cache| cache.pending.get(server_key).cloned())
    }

    /// 扫描本机常见配置，按名字找一条。
    fn find_local(&self, name: &str) -> Result<FoundMcpServer, String> {
        let home = {
            let cache = self
                .inner
                .lock()
                .map_err(|_| "MCP 搜索缓存锁已损坏".to_string())?;
            cache
                .home
                .clone()
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        };
        let Some(home) = home else {
            return Err(format!(
                "注册表里没有 `{name}` 的缓存结果（请先搜索），也拿不到用户主目录，无法扫描本机配置"
            ));
        };
        let report = scan_local_configs(&home);
        report
            .found
            .iter()
            .find(|server| server.name == name)
            .cloned()
            .ok_or_else(|| {
                format!("注册表里没有 `{name}` 的缓存结果（请先搜索），本机配置里也没有同名服务器")
            })
    }
}

/// 本机扫描条目 → `mcp.json` 配置。
pub fn config_from_found(found: &FoundMcpServer) -> Result<McpServerConfig, String> {
    if let Some(command) = &found.command {
        return Ok(McpServerConfig::stdio(command.clone()).with_args(found.args.clone()));
    }
    if let Some(url) = &found.url {
        let transport = if found.transport.eq_ignore_ascii_case("sse") {
            McpTransport::Sse
        } else {
            McpTransport::Http
        };
        return Ok(McpServerConfig::remote(url.clone(), transport));
    }
    Err(format!(
        "本机配置 `{}` 既没有启动命令也没有 URL，无法导入",
        found.name
    ))
}

/// 初始化失败的传输层：所有请求都以明确错误失败。
struct UnavailableTransport;

#[async_trait::async_trait]
impl HttpTransport for UnavailableTransport {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> RuntimeResult<agents_runtime::http::HttpResponse> {
        Err(RuntimeError::http(format!(
            "HTTP 客户端不可用，无法请求 `{}`",
            request.url
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_runtime::http::HttpResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeHttp {
        status: u16,
        body: String,
        urls: Arc<Mutex<Vec<String>>>,
        calls: AtomicUsize,
    }

    impl FakeHttp {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
                urls: Arc::new(Mutex::new(Vec::new())),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for FakeHttp {
        async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut urls) = self.urls.lock() {
                urls.push(request.url.clone());
            }
            Ok(HttpResponse::new(self.status, self.body.clone()))
        }
    }

    fn registry_body() -> String {
        serde_json::json!({
            "servers": [
                {
                    "server": {
                        "name": "io.modelcontextprotocol/filesystem",
                        "title": "文件系统",
                        "version": "1.2.3",
                        "packages": [
                            {
                                "registryType": "npm",
                                "identifier": "@modelcontextprotocol/server-filesystem",
                                "environmentVariables": [{"name": "HOME_DIR"}]
                            }
                        ]
                    }
                }
            ],
            "metadata": {"nextCursor": "page-2", "count": 1}
        })
        .to_string()
    }

    #[tokio::test]
    async fn search_caches_items_for_later_preview() -> Result<(), String> {
        let http = Arc::new(FakeHttp::new(200, registry_body()));
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let session = McpSession::new(dir.path().join("mcp.json"), http.clone());
        let page = session.search("filesystem", None, 20).await?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
        let urls = http.urls.lock().map_err(|_| "锁损坏".to_string())?;
        assert!(urls[0].contains("search=filesystem"), "{:?}", urls);
        assert!(urls[0].contains("limit=20"), "{:?}", urls);
        let summary = session
            .summary("io.modelcontextprotocol/filesystem")
            .ok_or_else(|| "没有缓存条目".to_string())?;
        assert_eq!(summary.transport, "stdio");
        Ok(())
    }

    #[tokio::test]
    async fn search_maps_http_failure_to_chinese_error() -> Result<(), String> {
        let http = Arc::new(FakeHttp::new(500, "boom"));
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let session = McpSession::new(dir.path().join("mcp.json"), http);
        let error = match session.search("fs", None, 20).await {
            Ok(_) => String::new(),
            Err(error) => error,
        };
        assert!(error.contains("搜索 MCP 注册表失败"), "{error}");
        assert!(error.contains("500"), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn prepare_install_builds_pending_with_preview() -> Result<(), String> {
        let http = Arc::new(FakeHttp::new(200, registry_body()));
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let target = dir.path().join("mcp.json");
        let session = McpSession::new(target.clone(), http);
        session.search("filesystem", None, 20).await?;
        let pending = session.prepare_install(
            "io.modelcontextprotocol/filesystem",
            &target,
            &BTreeMap::new(),
        )?;
        assert_eq!(pending.key, "io.modelcontextprotocol/filesystem");
        assert_eq!(pending.config.command.as_deref(), Some("npx"));
        assert!(pending
            .preview
            .permission_lines
            .iter()
            .any(|line| { line.contains("执行命令") || line.contains("npx") }));
        assert!(session
            .pending("io.modelcontextprotocol/filesystem")
            .is_some());
        Ok(())
    }

    #[test]
    fn prepare_install_unknown_key_scans_local_or_errors() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let home = tempfile::tempdir().map_err(|error| error.to_string())?;
        let session = McpSession::offline(dir.path().join("mcp.json"));
        session.set_local_home(home.path());
        let error =
            match session.prepare_install("nope", &dir.path().join("mcp.json"), &BTreeMap::new()) {
                Ok(_) => String::new(),
                Err(error) => error,
            };
        assert!(error.contains("注册表里没有"), "{error}");
        Ok(())
    }

    #[test]
    fn prepare_install_reads_local_config() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let home = tempfile::tempdir().map_err(|error| error.to_string())?;
        std::fs::create_dir_all(home.path().join(".cursor")).map_err(|error| error.to_string())?;
        std::fs::write(
            home.path().join(".cursor/mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "local-fs": {"command": "npx", "args": ["-y", "server-fs", "/tmp"]}
                }
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;
        let target = dir.path().join("mcp.json");
        let session = McpSession::offline(target.clone());
        session.set_local_home(home.path());
        let pending = session.prepare_install("local-fs", &target, &BTreeMap::new())?;
        assert_eq!(pending.key, "local-fs");
        assert_eq!(pending.config.command.as_deref(), Some("npx"));
        assert!(!pending.preview.will_overwrite);
        Ok(())
    }
}
