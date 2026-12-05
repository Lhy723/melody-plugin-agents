//! WebDAV 配置同步（Basic Auth）。
//!
//! 同步协议是「目录 + 一份清单」：
//!
//! 1. `GET <remote_dir>/sync.json` 拿远端清单（不存在视为空）；
//! 2. 按 `last_sync_at` 水位判断本地/远端各自是否变更：
//!    - 只有本地变更 → `PUT` 上传；
//!    - 只有远端变更 → `GET` 下载并覆盖本地；
//!    - 两边都变更 → 按 [`ConflictPolicy`] 裁决，并记录到 `conflicts`；
//! 3. 重新扫描本地目录，`PUT` 一份新的 `sync.json`（`last_sync_at = now`）。
//!
//! 远端目录用 `MKCOL` 尽力创建（已存在返回 405 视为成功）；嵌套目录逐级创建失败
//! 不阻断同步，最终由 `PUT` 的状态码暴露真实原因。
//!
//! 所有请求走 [`HttpTransport`]，测试替身可以直接断言「方法 / 路径 / 鉴权头 / body」。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{RuntimeError, RuntimeResult};
use crate::http::{basic_auth_header, HttpRequest, HttpTransport};

/// 远端清单文件名。
pub const SYNC_MANIFEST_NAME: &str = "sync.json";

/// 清单格式版本。
pub const SYNC_MANIFEST_VERSION: u32 = 1;

/// 冲突裁决策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// 本地覆盖远端。
    #[default]
    PreferLocal,
    /// 远端覆盖本地。
    PreferRemote,
    /// 两边都不动，留给用户处理。
    Skip,
}

/// WebDAV 连接配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebDavConfig {
    /// 服务器根地址（如 `https://dav.example.com/remote.php/dav/files/u`）。
    pub base_url: String,
    /// 用户名。
    pub username: String,
    /// 密码（应用密码）。
    pub password: String,
}

impl WebDavConfig {
    /// 构造配置。
    pub fn new(
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            username: username.into(),
            password: password.into(),
        }
    }

    /// 自检：url 必须是 http(s)，用户名不能为空。
    pub fn validate(&self) -> RuntimeResult<()> {
        let base = self.base_url.trim();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(RuntimeError::http(format!(
                "WebDAV 地址必须是 http(s)：`{}`",
                self.base_url
            )));
        }
        if self.username.trim().is_empty() {
            return Err(RuntimeError::http("WebDAV 用户名不能为空"));
        }
        Ok(())
    }
}

/// PROPFIND 返回的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEntry {
    /// 原始 href。
    pub href: String,
    /// 最后一段路径（展示用）。
    pub name: String,
}

/// 清单里的单文件元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFileMeta {
    /// 修改时间（毫秒时间戳）。
    pub mtime_ms: i64,
    /// 字节数。
    pub size: u64,
}

/// 远端清单。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncManifest {
    version: u32,
    last_sync_at: i64,
    files: BTreeMap<String, SyncFileMeta>,
}

/// 一次同步的报告。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    /// 上传的相对路径。
    pub uploaded: Vec<String>,
    /// 下载的相对路径。
    pub downloaded: Vec<String>,
    /// 跳过的相对路径。
    pub skipped: Vec<String>,
    /// 发生冲突的相对路径。
    pub conflicts: Vec<String>,
    /// 本次同步写入的 `last_sync_at`。
    pub last_sync_at: i64,
}

/// WebDAV 客户端。
pub struct WebDavClient {
    transport: Arc<dyn HttpTransport>,
    config: WebDavConfig,
}

impl WebDavClient {
    /// 构造客户端（会校验配置）。
    pub fn new(config: WebDavConfig, transport: Arc<dyn HttpTransport>) -> RuntimeResult<Self> {
        config.validate()?;
        Ok(Self { transport, config })
    }

    /// 配置。
    pub fn config(&self) -> &WebDavConfig {
        &self.config
    }

    /// `PUT` 一个文件。
    pub async fn put(&self, remote_path: &str, bytes: &[u8]) -> RuntimeResult<()> {
        let request = self
            .request("PUT", remote_path)
            .with_header("content-type", "application/octet-stream")
            .with_body(bytes.to_vec());
        let response = self.transport.send(request).await?;
        match response.status {
            200 | 201 | 204 => Ok(()),
            401 | 403 => Err(RuntimeError::http(
                "WebDAV 鉴权失败（用户名或密码错误）".to_string(),
            )),
            409 => Err(RuntimeError::http(format!(
                "WebDAV 目标目录不存在：`{remote_path}`（请先创建目录）"
            ))),
            status => Err(RuntimeError::http(format!(
                "WebDAV 上传 `{remote_path}` 失败（HTTP {status}）：{}",
                response.text()
            ))),
        }
    }

    /// `GET` 一个文件；404 返回 `None`。
    pub async fn get(&self, remote_path: &str) -> RuntimeResult<Option<Vec<u8>>> {
        let request = self.request("GET", remote_path);
        let response = self.transport.send(request).await?;
        match response.status {
            200 => Ok(Some(response.body)),
            404 => Ok(None),
            401 | 403 => Err(RuntimeError::http(
                "WebDAV 鉴权失败（用户名或密码错误）".to_string(),
            )),
            status => Err(RuntimeError::http(format!(
                "WebDAV 下载 `{remote_path}` 失败（HTTP {status}）：{}",
                response.text()
            ))),
        }
    }

    /// `MKCOL` 创建目录（已存在视为成功）。
    pub async fn mkcol(&self, remote_path: &str) -> RuntimeResult<()> {
        let request = self.request("MKCOL", remote_path);
        let response = self.transport.send(request).await?;
        match response.status {
            200 | 201 | 204 | 405 => Ok(()),
            401 | 403 => Err(RuntimeError::http(
                "WebDAV 鉴权失败（用户名或密码错误）".to_string(),
            )),
            status => Err(RuntimeError::http(format!(
                "WebDAV 创建目录 `{remote_path}` 失败（HTTP {status}）：{}",
                response.text()
            ))),
        }
    }

    /// `PROPFIND` 列目录。
    pub async fn propfind(&self, remote_path: &str) -> RuntimeResult<Vec<RemoteEntry>> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:getcontentlength/><d:getlastmodified/><d:resourcetype/></d:prop></d:propfind>"#;
        let request = self
            .request("PROPFIND", remote_path)
            .with_header("depth", "1")
            .with_header("content-type", "application/xml; charset=utf-8")
            .with_body(body.as_bytes().to_vec());
        let response = self.transport.send(request).await?;
        match response.status {
            207 | 200 => Ok(parse_hrefs(&response.text())
                .into_iter()
                .map(|href| {
                    let name = href
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    RemoteEntry { href, name }
                })
                .collect()),
            404 => Ok(Vec::new()),
            401 | 403 => Err(RuntimeError::http(
                "WebDAV 鉴权失败（用户名或密码错误）".to_string(),
            )),
            status => Err(RuntimeError::http(format!(
                "WebDAV 列目录 `{remote_path}` 失败（HTTP {status}）：{}",
                response.text()
            ))),
        }
    }

    /// 同步配置目录（用当前时间作为 `last_sync_at`）。
    pub async fn sync_config(
        &self,
        local_dir: &Path,
        remote_dir: &str,
        last_sync_at: Option<i64>,
    ) -> RuntimeResult<SyncReport> {
        let now = now_ms();
        self.sync_config_at(local_dir, remote_dir, last_sync_at, now)
            .await
    }

    /// 同步配置目录（显式指定 `now`，测试可复现；冲突默认本地优先）。
    pub async fn sync_config_at(
        &self,
        local_dir: &Path,
        remote_dir: &str,
        last_sync_at: Option<i64>,
        now_ms: i64,
    ) -> RuntimeResult<SyncReport> {
        self.sync_config_with_policy(
            local_dir,
            remote_dir,
            last_sync_at,
            ConflictPolicy::PreferLocal,
            now_ms,
        )
        .await
    }

    /// 带冲突策略的同步（显式 `now`，测试可复现）。
    pub async fn sync_config_with_policy(
        &self,
        local_dir: &Path,
        remote_dir: &str,
        last_sync_at: Option<i64>,
        policy: ConflictPolicy,
        now_ms: i64,
    ) -> RuntimeResult<SyncReport> {
        if !local_dir.is_dir() {
            return Err(RuntimeError::not_a_dir(local_dir));
        }
        let _ = self.mkcol(remote_dir).await;
        let manifest_path = join_remote(remote_dir, SYNC_MANIFEST_NAME);
        let remote_manifest = match self.get(&manifest_path).await? {
            Some(bytes) => Some(parse_manifest(&bytes, &manifest_path)?),
            None => None,
        };
        let remote_files = remote_manifest
            .as_ref()
            .map(|manifest| manifest.files.clone())
            .unwrap_or_default();
        let local_files = scan_local(local_dir)?;
        let mut report = SyncReport::default();
        let mut created_dirs: Vec<String> = Vec::new();

        for (relative, meta) in &local_files {
            let remote_meta = remote_files.get(relative);
            let (upload, download, conflict) = plan_local(last_sync_at, meta, remote_meta, policy);
            if conflict.is_some() {
                report.conflicts.push(relative.clone());
            }
            if upload {
                self.ensure_parent_dirs(remote_dir, relative, &mut created_dirs)
                    .await;
                let bytes = std::fs::read(local_dir.join(relative))?;
                self.put(&join_remote(remote_dir, relative), &bytes).await?;
                report.uploaded.push(relative.clone());
            } else if download {
                if remote_meta.is_some() {
                    self.download_to(local_dir, remote_dir, relative, &mut report)
                        .await?;
                } else {
                    report.skipped.push(relative.clone());
                }
            } else {
                report.skipped.push(relative.clone());
            }
        }

        for (relative, remote_meta) in &remote_files {
            if local_files.contains_key(relative) {
                continue;
            }
            let should_download = match last_sync_at {
                None => true,
                Some(watermark) => remote_meta.mtime_ms > watermark,
            };
            if should_download {
                self.download_to(local_dir, remote_dir, relative, &mut report)
                    .await?;
            } else {
                report.skipped.push(relative.clone());
            }
        }

        let final_files = scan_local(local_dir)?;
        let manifest = SyncManifest {
            version: SYNC_MANIFEST_VERSION,
            last_sync_at: now_ms,
            files: final_files,
        };
        let encoded = serde_json::to_vec_pretty(&manifest)?;
        self.put(&manifest_path, &encoded).await?;
        report.last_sync_at = now_ms;
        Ok(report)
    }

    async fn download_to(
        &self,
        local_dir: &Path,
        remote_dir: &str,
        relative: &str,
        report: &mut SyncReport,
    ) -> RuntimeResult<()> {
        let Some(bytes) = self.get(&join_remote(remote_dir, relative)).await? else {
            report.skipped.push(relative.to_string());
            return Ok(());
        };
        let target = local_dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, bytes)?;
        report.downloaded.push(relative.to_string());
        Ok(())
    }

    async fn ensure_parent_dirs(
        &self,
        remote_dir: &str,
        relative: &str,
        created: &mut Vec<String>,
    ) {
        let mut current = remote_dir.trim_matches('/').to_string();
        let parts: Vec<&str> = relative.split('/').collect();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if part.is_empty() {
                continue;
            }
            current = join_remote(&current, part);
            if created.iter().any(|path| path == &current) {
                continue;
            }
            let _ = self.mkcol(&current).await;
            created.push(current.clone());
        }
    }

    fn request(&self, method: &str, remote_path: &str) -> HttpRequest {
        HttpRequest::new(method, self.url_for(remote_path)).with_header(
            "authorization",
            basic_auth_header(&self.config.username, &self.config.password),
        )
    }

    /// `remote_path` → 完整 URL（逐段百分号编码）。
    pub fn url_for(&self, remote_path: &str) -> String {
        let mut path = String::new();
        for segment in remote_path.split('/').filter(|segment| !segment.is_empty()) {
            path.push('/');
            path.push_str(&percent_encode(segment));
        }
        format!("{}{}", self.config.base_url.trim_end_matches('/'), path)
    }
}

/// 决策结果：`(上传, 下载, 冲突说明)`。
fn plan_local(
    last_sync_at: Option<i64>,
    local: &SyncFileMeta,
    remote: Option<&SyncFileMeta>,
    policy: ConflictPolicy,
) -> (bool, bool, Option<String>) {
    let Some(watermark) = last_sync_at else {
        // 首次同步：远端没有就上传；有且完全一致就跳过；否则按策略。
        let Some(remote) = remote else {
            return (true, false, None);
        };
        if remote.mtime_ms == local.mtime_ms && remote.size == local.size {
            return (false, false, None);
        }
        return match policy {
            ConflictPolicy::PreferLocal => (
                true,
                false,
                Some("首次同步：两端不一致，按本地覆盖".to_string()),
            ),
            ConflictPolicy::PreferRemote => (
                false,
                true,
                Some("首次同步：两端不一致，按远端覆盖".to_string()),
            ),
            ConflictPolicy::Skip => (
                false,
                false,
                Some("首次同步：两端不一致，已跳过".to_string()),
            ),
        };
    };

    let local_changed = local.mtime_ms > watermark;
    let Some(remote) = remote else {
        // 远端没有：本地改过就上传，否则忽略（可能是被远端删掉了）。
        return (local_changed, false, None);
    };
    let remote_changed = remote.mtime_ms > watermark;
    match (local_changed, remote_changed) {
        (true, true) => match policy {
            ConflictPolicy::PreferLocal => (true, false, Some("两端都改过，本地优先".to_string())),
            ConflictPolicy::PreferRemote => (false, true, Some("两端都改过，远端优先".to_string())),
            ConflictPolicy::Skip => (false, false, Some("两端都改过，已跳过".to_string())),
        },
        (true, false) => (true, false, None),
        (false, true) => (false, true, None),
        (false, false) => (false, false, None),
    }
}

fn parse_manifest(bytes: &[u8], path: &str) -> RuntimeResult<SyncManifest> {
    let manifest: SyncManifest = serde_json::from_slice(bytes)
        .map_err(|error| RuntimeError::http(format!("远端 `{path}` 无法解析：{error}")))?;
    if manifest.version != SYNC_MANIFEST_VERSION {
        return Err(RuntimeError::http(format!(
            "远端 `{path}` 版本 {} 不受支持（当前 {SYNC_MANIFEST_VERSION}）",
            manifest.version
        )));
    }
    Ok(manifest)
}

fn scan_local(root: &Path) -> RuntimeResult<BTreeMap<String, SyncFileMeta>> {
    let mut files = BTreeMap::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| {
            RuntimeError::InvalidPath(format!("遍历 `{}` 失败：{error}", root.display()))
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name() == SYNC_MANIFEST_NAME {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let key = relative.to_string_lossy().replace('\\', "/");
        let metadata = entry.metadata().map_err(|error| {
            RuntimeError::InvalidPath(format!(
                "读取 `{}` 元信息失败：{error}",
                entry.path().display()
            ))
        })?;
        let mtime_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        files.insert(
            key,
            SyncFileMeta {
                mtime_ms,
                size: metadata.len(),
            },
        );
    }
    Ok(files)
}

fn join_remote(remote_dir: &str, relative: &str) -> String {
    let left = remote_dir.trim_matches('/');
    let right = relative.trim_matches('/');
    if left.is_empty() {
        right.to_string()
    } else if right.is_empty() {
        left.to_string()
    } else {
        format!("{left}/{right}")
    }
}

fn parse_hrefs(xml: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("href>") {
        let after = &rest[start + "href>".len()..];
        let Some(end) = after.find('<') else {
            break;
        };
        let href = after[..end].trim();
        if !href.is_empty() {
            hrefs.push(href.to_string());
        }
        rest = &after[end..];
    }
    hrefs
}

/// RFC 3986 unreserved 之外的字节一律百分号编码（保留 `/` 由调用方按段处理）。
fn percent_encode(segment: &str) -> String {
    let mut output = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            output.push(ch);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct FakeDav {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        calls: Mutex<Vec<(String, String, Option<String>)>>,
    }

    impl FakeDav {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                files: Mutex::new(BTreeMap::new()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn put_file(&self, path: &str, body: &[u8]) {
            if let Ok(mut guard) = self.files.lock() {
                guard.insert(path.to_string(), body.to_vec());
            }
        }

        fn files(&self) -> BTreeMap<String, Vec<u8>> {
            self.files
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        fn calls(&self) -> Vec<(String, String, Option<String>)> {
            self.calls
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        fn path_of(url: &str) -> String {
            url.trim_start_matches("https://dav.example.com/remote")
                .trim_start_matches('/')
                .to_string()
        }
    }

    #[async_trait]
    impl HttpTransport for FakeDav {
        async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((
                    request.method.clone(),
                    request.url.clone(),
                    request.header("authorization").map(str::to_string),
                ));
            }
            let path = Self::path_of(&request.url);
            match request.method.as_str() {
                "PUT" => {
                    self.put_file(&path, request.body.as_deref().unwrap_or_default());
                    Ok(HttpResponse::new(201, Vec::new()))
                }
                "GET" => {
                    let files = self.files();
                    match files.get(&path) {
                        Some(body) => Ok(HttpResponse::new(200, body.clone())),
                        None => Ok(HttpResponse::new(404, Vec::new())),
                    }
                }
                "MKCOL" => Ok(HttpResponse::new(201, Vec::new())),
                "PROPFIND" => Ok(HttpResponse::new(
                    207,
                    br#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/remote/</d:href></d:response><d:response><d:href>/remote/sync.json</d:href></d:response></d:multistatus>"#.to_vec(),
                )),
                other => Err(RuntimeError::http(format!("未预期的方法 {other}"))),
            }
        }
    }

    fn make_client(dav: Arc<FakeDav>) -> Result<WebDavClient, Box<dyn std::error::Error>> {
        Ok(WebDavClient::new(
            WebDavConfig::new("https://dav.example.com/remote/", "alice", "s3cret"),
            dav,
        )?)
    }

    #[tokio::test]
    async fn put_get_mkcol_propfind_use_expected_methods_and_auth(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dav = FakeDav::new();
        let client = make_client(dav.clone())?;
        client.mkcol("agents").await?;
        client.put("agents/sync.json", b"{}").await?;
        let fetched = client
            .get("agents/sync.json")
            .await?
            .ok_or("必须读到刚上传的文件")?;
        assert_eq!(fetched, b"{}");
        assert!(client.get("agents/missing.json").await?.is_none());

        let entries = client.propfind("agents").await?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "remote");
        assert_eq!(entries[1].name, "sync.json");

        let calls = dav.calls();
        assert_eq!(calls[0].0, "MKCOL");
        assert_eq!(calls[0].1, "https://dav.example.com/remote/agents");
        assert_eq!(calls[1].0, "PUT");
        assert_eq!(
            calls[1].2.as_deref(),
            Some("Basic YWxpY2U6czNjcmV0"),
            "每个请求都必须带 Basic 鉴权"
        );
        Ok(())
    }

    #[test]
    fn url_encoding_handles_spaces_and_chinese() -> Result<(), Box<dyn std::error::Error>> {
        let dav = FakeDav::new();
        let client = make_client(dav)?;
        assert_eq!(
            client.url_for("配置/备份 文件.json"),
            "https://dav.example.com/remote/%E9%85%8D%E7%BD%AE/%E5%A4%87%E4%BB%BD%20%E6%96%87%E4%BB%B6.json"
        );
        Ok(())
    }

    #[tokio::test]
    async fn first_sync_uploads_everything_and_writes_manifest(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("a.toml"), "a = 1")?;
        std::fs::create_dir_all(temp.path().join("nested"))?;
        std::fs::write(temp.path().join("nested/b.json"), "{\"b\":2}")?;

        let dav = FakeDav::new();
        let client = make_client(dav.clone())?;
        let t0 = now_ms();
        let report = client
            .sync_config_at(temp.path(), "agents", None, t0)
            .await?;
        assert_eq!(report.uploaded.len(), 2);
        assert_eq!(report.last_sync_at, t0);
        let files = dav.files();
        assert_eq!(
            files.get("agents/a.toml").map(Vec::as_slice),
            Some(&b"a = 1"[..])
        );
        assert!(files.contains_key("agents/sync.json"));
        let manifest: serde_json::Value = serde_json::from_slice(&files["agents/sync.json"])?;
        assert_eq!(manifest["last_sync_at"], t0);
        assert_eq!(manifest["version"], SYNC_MANIFEST_VERSION);
        Ok(())
    }

    #[tokio::test]
    async fn second_sync_uploads_only_changed_files() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("a.toml"), "a = 1")?;
        std::fs::write(temp.path().join("b.toml"), "b = 1")?;
        let dav = FakeDav::new();
        let client = make_client(dav.clone())?;
        let first = client
            .sync_config_at(temp.path(), "agents", None, now_ms())
            .await?;
        assert_eq!(first.uploaded.len(), 2);

        // 水位取「首次同步结束时间 + 1ms」：两个既有文件都算「没变」。
        let watermark = first.last_sync_at + 1;
        let second = client
            .sync_config_at(temp.path(), "agents", Some(watermark), 2_000)
            .await?;
        assert!(
            second.uploaded.is_empty(),
            "无变更不应上传：{:?}",
            second.uploaded
        );
        assert_eq!(second.skipped.len(), 2);

        // 新建文件（mtime 严格大于水位）：只应上传它。
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        std::fs::write(temp.path().join("c.toml"), "c = 1")?;
        let third = client
            .sync_config_at(temp.path(), "agents", Some(watermark), 3_000)
            .await?;
        assert_eq!(third.uploaded, vec!["c.toml".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn remote_updates_are_downloaded() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("local.txt"), "旧内容")?;
        let dav = FakeDav::new();
        // 水位放在未来：本地文件都算「没变」，只有远端比水位新才会下载。
        let watermark = now_ms() + 60_000;
        let manifest = serde_json::json!({
            "version": 1,
            "last_sync_at": watermark - 1_000,
            "files": {"local.txt": {"mtime_ms": watermark + 1_000, "size": 12}}
        });
        dav.put_file("agents/sync.json", &serde_json::to_vec(&manifest)?);
        dav.put_file("agents/local.txt", "远端新内容".as_bytes());

        let client = make_client(dav.clone())?;
        let report = client
            .sync_config_at(temp.path(), "agents", Some(watermark), watermark + 2_000)
            .await?;
        assert_eq!(report.downloaded, vec!["local.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("local.txt"))?,
            "远端新内容"
        );
        Ok(())
    }

    #[tokio::test]
    async fn conflict_policy_controls_both_sides_changed() -> Result<(), Box<dyn std::error::Error>>
    {
        let manifest = serde_json::json!({
            "version": 1,
            "last_sync_at": 50,
            "files": {"file.txt": {"mtime_ms": 200, "size": 3}}
        });

        // PreferLocal：本地覆盖远端。
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("file.txt"), "本地")?;
        let dav = FakeDav::new();
        dav.put_file("agents/sync.json", &serde_json::to_vec(&manifest)?);
        dav.put_file("agents/file.txt", "远端".as_bytes());
        let client = make_client(dav.clone())?;
        let report = client
            .sync_config_with_policy(
                temp.path(),
                "agents",
                Some(100),
                ConflictPolicy::PreferLocal,
                5_000,
            )
            .await?;
        assert_eq!(report.conflicts, vec!["file.txt".to_string()]);
        assert_eq!(report.uploaded, vec!["file.txt".to_string()]);
        assert!(report.downloaded.is_empty());

        // PreferRemote：远端覆盖本地。
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("file.txt"), "本地")?;
        let dav = FakeDav::new();
        dav.put_file("agents/sync.json", &serde_json::to_vec(&manifest)?);
        dav.put_file("agents/file.txt", "远端".as_bytes());
        let client = make_client(dav.clone())?;
        let report = client
            .sync_config_with_policy(
                temp.path(),
                "agents",
                Some(100),
                ConflictPolicy::PreferRemote,
                5_000,
            )
            .await?;
        assert_eq!(report.conflicts, vec!["file.txt".to_string()]);
        assert_eq!(report.downloaded, vec!["file.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("file.txt"))?,
            "远端"
        );

        // Skip：两边都不动。
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("file.txt"), "本地")?;
        let dav = FakeDav::new();
        dav.put_file("agents/sync.json", &serde_json::to_vec(&manifest)?);
        let client = make_client(dav.clone())?;
        let report = client
            .sync_config_with_policy(
                temp.path(),
                "agents",
                Some(100),
                ConflictPolicy::Skip,
                5_000,
            )
            .await?;
        assert_eq!(report.skipped, vec!["file.txt".to_string()]);
        assert!(report.uploaded.is_empty());
        assert!(report.downloaded.is_empty());
        Ok(())
    }

    #[test]
    fn plan_local_covers_all_branches() {
        let local = SyncFileMeta {
            mtime_ms: 2_000,
            size: 10,
        };
        // 首次同步、远端不存在 → 上传。
        assert_eq!(
            plan_local(None, &local, None, ConflictPolicy::PreferLocal),
            (true, false, None)
        );
        // 只有本地改动 → 上传。
        let remote = SyncFileMeta {
            mtime_ms: 100,
            size: 10,
        };
        assert_eq!(
            plan_local(
                Some(1_000),
                &local,
                Some(&remote),
                ConflictPolicy::PreferLocal
            ),
            (true, false, None)
        );
        // 远端更新 → 下载。
        let remote_new = SyncFileMeta {
            mtime_ms: 3_000,
            size: 10,
        };
        assert_eq!(
            plan_local(
                Some(1_000),
                &SyncFileMeta {
                    mtime_ms: 100,
                    size: 10
                },
                Some(&remote_new),
                ConflictPolicy::PreferLocal
            ),
            (false, true, None)
        );
        // 都没变 → 什么都不做。
        assert_eq!(
            plan_local(
                Some(5_000),
                &local,
                Some(&remote),
                ConflictPolicy::PreferLocal
            ),
            (false, false, None)
        );
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(WebDavConfig::new("ftp://x", "u", "p").validate().is_err());
        assert!(WebDavConfig::new("https://x", " ", "p").validate().is_err());
        let dav = FakeDav::new();
        assert!(WebDavClient::new(WebDavConfig::new("ftp://x", "u", "p"), dav).is_err());
    }
}
