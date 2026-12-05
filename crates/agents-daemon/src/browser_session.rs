//! 浏览器专项视图的进程内状态：DevTools 探测、Computer Use 开关、待确认动作与审计。
//!
//! 三件事都放在这里，而不是散在 `effects.rs` 里：
//!
//! 1. **探测**：GET `http://127.0.0.1:9222/json`，按 `type == "page"` 过滤标签页。
//!    传输层走 [`agents_runtime::http::HttpTransport`]（生产是 reqwest，单测注入
//!    假传输），因此不需要真的连本机 Chrome 也能验证解析与错误文案。
//! 2. **Computer Use 门控**：开关状态 + 待确认动作表。真正的动作执行仍由
//!    `agents_runtime::browser::BrowserController` 负责（它自己会在关闭时返回
//!    `CapabilityDisabled`），daemon 不做第二套门控。
//! 3. **审计**：每次打开 URL / 确认动作 / 切换开关都追加一条，条数有上限。
//!
//! 所有方法都是「短临界区」：锁只保护内存字段，I/O 在锁外完成。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_runtime::browser::ComputerAction;
use agents_runtime::http::{HttpRequest, HttpTransport, ReqwestTransport};
use agents_ui::BrowserAuditVm;

use crate::convert;

/// DevTools 探测地址。
pub const DEVTOOLS_ENDPOINT: &str = "http://127.0.0.1:9222/json";
/// 探测超时：本机端口，连不上应当立刻失败而不是让 UI 转圈。
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 审计日志保留条数（与 UI 表格行数同量级，超出后丢最旧）。
pub const MAX_AUDIT_ROWS: usize = 20;
/// 待确认动作上限：没人确认的旧动作不该无限堆积。
const MAX_PENDING: usize = 16;

/// 一个待用户确认的浏览器动作。
#[derive(Debug, Clone, PartialEq)]
pub enum PendingAction {
    /// 在新标签页里打开一个 URL。
    OpenUrl {
        /// 目标地址（已校验 http/https）。
        url: String,
    },
    /// 一个 Computer Use 原生动作（点击 / 输入 / 按键 / 滚动）。
    Computer(ComputerAction),
}

impl PendingAction {
    /// 给确认弹窗与审计日志看的一句话。
    pub fn describe(&self) -> String {
        match self {
            Self::OpenUrl { url } => format!("打开 {url}"),
            Self::Computer(action) => action.describe(),
        }
    }
}

/// 浏览器页需要的运行状态。
struct BrowserInner {
    /// Computer Use 是否开启。
    cua_enabled: bool,
    /// 审计日志（最新的在前）。
    audit: Vec<BrowserAuditVm>,
    /// 待确认动作：`action_id` → 动作。
    pending: BTreeMap<String, PendingAction>,
    /// 最近一次探测是否成功。
    available: bool,
    /// 最近一次探测到的标签页。
    tabs: Vec<agents_ui::BrowserTabVm>,
}

/// 浏览器专项视图的共享状态（可克隆，克隆体共享同一份内存）。
#[derive(Clone)]
pub struct BrowserSession {
    inner: Arc<Mutex<BrowserInner>>,
    transport: Arc<dyn HttpTransport>,
}

impl BrowserSession {
    /// 用生产传输层构造。
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BrowserInner {
                cua_enabled: false,
                audit: Vec::new(),
                pending: BTreeMap::new(),
                available: false,
                tabs: Vec::new(),
            })),
            transport,
        }
    }

    /// 默认传输层：reqwest 初始化失败时退化成「永远失败」的实现，
    /// 这样探测会给出可操作的中文错误，而不是让进程启动失败。
    pub fn with_default_transport() -> Self {
        match ReqwestTransport::new() {
            Ok(transport) => Self::new(Arc::new(transport)),
            Err(error) => {
                eprintln!("melody.agents：初始化浏览器 HTTP 客户端失败：{error}");
                Self::new(Arc::new(UnavailableTransport))
            }
        }
    }

    /// 探测本机 DevTools，返回标签页列表。
    ///
    /// 连接失败/超时都转成「怎么解决」的中文说明，由调用方塞进
    /// `BrowserState.note`。
    pub async fn probe(&self) -> Result<Vec<agents_ui::BrowserTabVm>, String> {
        let request = HttpRequest::new("GET", DEVTOOLS_ENDPOINT);
        let response = match tokio::time::timeout(PROBE_TIMEOUT, self.transport.send(request)).await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(offline_note(&error.to_string())),
            Err(_) => return Err(offline_note("探测超时")),
        };
        if !response.is_success() {
            return Err(offline_note(&format!(
                "DevTools 返回 HTTP {}",
                response.status
            )));
        }
        parse_tabs(&response.text())
    }

    /// 开关 Computer Use。
    pub fn set_cua(&self, enabled: bool) -> bool {
        match self.inner.lock() {
            Ok(mut inner) => {
                inner.cua_enabled = enabled;
                enabled
            }
            Err(_) => enabled,
        }
    }

    /// 当前开关状态。
    pub fn cua_enabled(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.cua_enabled)
            .unwrap_or(false)
    }

    /// 记一条审计（最新的在前）。
    pub fn audit(&self, action: impl Into<String>, result: impl Into<String>) {
        let row = BrowserAuditVm {
            at: convert::format_time(agents_db::now_ms()),
            action: action.into(),
            result: result.into(),
        };
        if let Ok(mut inner) = self.inner.lock() {
            inner.audit.insert(0, row);
            inner.audit.truncate(MAX_AUDIT_ROWS);
        }
    }

    /// 审计快照。
    pub fn audit_rows(&self) -> Vec<BrowserAuditVm> {
        self.inner
            .lock()
            .map(|inner| inner.audit.clone())
            .unwrap_or_default()
    }

    /// 登记一个待确认动作（同 id 覆盖，超过上限丢最旧的）。返回是否登记成功。
    pub fn register_pending(&self, action_id: impl Into<String>, action: PendingAction) -> bool {
        let action_id = action_id.into();
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.pending.len() >= MAX_PENDING && !inner.pending.contains_key(&action_id) {
            // `BTreeMap` 的第一个键就是最旧的 id（id 里带递增序号）。
            let oldest = inner.pending.keys().next().cloned();
            if let Some(oldest) = oldest {
                inner.pending.remove(&oldest);
            }
        }
        inner.pending.insert(action_id, action);
        true
    }

    /// 取出并移除一个待确认动作。
    pub fn take_pending(&self, action_id: &str) -> Option<PendingAction> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut inner| inner.pending.remove(action_id))
    }

    /// 不取出，只看一眼（未知 id 的兜底解析用）。
    pub fn peek_pending(&self, action_id: &str) -> Option<PendingAction> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.pending.get(action_id).cloned())
    }

    /// 记下一次探测结果（成功/失败都要记：失败时 `available=false`）。
    pub fn set_probe(&self, available: bool, tabs: Vec<agents_ui::BrowserTabVm>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.available = available;
            inner.tabs = tabs;
        }
    }

    /// 状态快照（含最近一次探测结果）。
    pub fn snapshot(&self) -> BrowserSnapshot {
        self.inner
            .lock()
            .map(|inner| BrowserSnapshot {
                cua_enabled: inner.cua_enabled,
                audit: inner.audit.clone(),
                available: inner.available,
                tabs: inner.tabs.clone(),
            })
            .unwrap_or(BrowserSnapshot {
                cua_enabled: false,
                audit: Vec::new(),
                available: false,
                tabs: Vec::new(),
            })
    }
}

/// 浏览器页状态快照。
pub struct BrowserSnapshot {
    /// Computer Use 开关。
    pub cua_enabled: bool,
    /// 审计日志。
    pub audit: Vec<BrowserAuditVm>,
    /// 最近一次探测是否成功。
    pub available: bool,
    /// 最近一次探测到的标签页。
    pub tabs: Vec<agents_ui::BrowserTabVm>,
}

/// 初始化失败的传输层：所有请求都以明确错误失败。
struct UnavailableTransport;

#[async_trait::async_trait]
impl HttpTransport for UnavailableTransport {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> agents_runtime::RuntimeResult<agents_runtime::http::HttpResponse> {
        Err(agents_runtime::RuntimeError::http(format!(
            "HTTP 客户端不可用，无法请求 `{}`",
            request.url
        )))
    }
}

/// 连接失败时的中文可操作提示。
pub fn offline_note(reason: &str) -> String {
    format!(
        "未检测到可调试浏览器（{reason}）。请先退出 Chrome，再用 \
         `--remote-debugging-port=9222` 启动它，然后点「重新检测」。"
    )
}

/// 解析 `/json` 返回的标签页数组。
///
/// DevTools 的响应里混着 `service_worker` / `background_page` 等条目，只有
/// `type == "page"` 才是用户能看见的标签页。`active` 字段 DevTools 不提供，
/// 这里一律给 `false` —— 宁可少显示一个「当前标签」，也不编造状态。
pub fn parse_tabs(body: &str) -> Result<Vec<agents_ui::BrowserTabVm>, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| format!("DevTools 响应不是合法 JSON：{error}"))?;
    let Some(items) = value.as_array() else {
        return Err("DevTools 响应不是数组：请确认 9222 端口是 Chrome 的调试端口".to_string());
    };
    let mut tabs = Vec::new();
    for item in items {
        if item.get("type").and_then(|value| value.as_str()) != Some("page") {
            continue;
        }
        let id = item
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            continue;
        }
        tabs.push(agents_ui::BrowserTabVm {
            id,
            title: item
                .get("title")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string(),
            url: item
                .get("url")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string(),
            active: false,
        });
    }
    Ok(tabs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_runtime::http::HttpResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeTransport {
        status: u16,
        body: String,
        calls: AtomicUsize,
    }

    impl FakeTransport {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for FakeTransport {
        async fn send(&self, _request: HttpRequest) -> agents_runtime::RuntimeResult<HttpResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse::new(self.status, self.body.clone()))
        }
    }

    struct FailingTransport;

    #[async_trait::async_trait]
    impl HttpTransport for FailingTransport {
        async fn send(&self, _request: HttpRequest) -> agents_runtime::RuntimeResult<HttpResponse> {
            Err(agents_runtime::RuntimeError::http("连接被拒绝"))
        }
    }

    #[test]
    fn parse_tabs_keeps_only_pages() -> Result<(), String> {
        let body = serde_json::json!([
            {"id": "a", "title": "甲", "url": "https://a.example", "type": "page"},
            {"id": "b", "title": "worker", "url": "https://b.example", "type": "service_worker"},
            {"id": "c", "title": "乙", "url": "about:blank", "type": "page"}
        ])
        .to_string();
        let tabs = parse_tabs(&body)?;
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].id, "a");
        assert_eq!(tabs[1].url, "about:blank");
        Ok(())
    }

    #[test]
    fn parse_tabs_rejects_non_arrays() {
        assert!(parse_tabs("{\"a\":1}").is_err());
        assert!(parse_tabs("不是 json").is_err());
    }

    #[tokio::test]
    async fn probe_maps_http_failure_to_actionable_note() {
        let session = BrowserSession::new(Arc::new(FailingTransport));
        let error = match session.probe().await {
            Ok(_) => String::new(),
            Err(error) => error,
        };
        assert!(error.contains("--remote-debugging-port=9222"), "{error}");
    }

    #[tokio::test]
    async fn probe_reads_tabs_from_the_transport() {
        let body = serde_json::json!([
            {"id": "t1", "title": "标题", "url": "https://example.com", "type": "page"}
        ])
        .to_string();
        let session = BrowserSession::new(Arc::new(FakeTransport::new(200, body)));
        let tabs = session.probe().await.unwrap_or_default();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].title, "标题");
    }

    #[test]
    fn audit_is_capped_and_newest_first() {
        let session = BrowserSession::new(Arc::new(FailingTransport));
        for index in 0..(MAX_AUDIT_ROWS + 5) {
            session.audit(format!("动作 {index}"), "ok");
        }
        let rows = session.audit_rows();
        assert_eq!(rows.len(), MAX_AUDIT_ROWS);
        assert!(rows[0].action.contains(&format!("{}", MAX_AUDIT_ROWS + 4)));
    }

    #[test]
    fn pending_actions_can_be_taken_once() {
        let session = BrowserSession::new(Arc::new(FailingTransport));
        assert!(session.register_pending(
            "a1",
            PendingAction::OpenUrl {
                url: "https://example.com".to_string()
            }
        ));
        assert!(session.peek_pending("a1").is_some());
        assert!(session.take_pending("a1").is_some());
        assert!(session.take_pending("a1").is_none());
    }
}
