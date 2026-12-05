//! 浏览器专项视图的进程内状态：DevTools 探测、CDP 连接、控制台 / DOM / 截图缓存、
//! Computer Use 开关、待确认动作与审计。
//!
//! 这几件事都放在这里，而不是散在 `effects.rs` 里：
//!
//! 1. **探测**：GET `http://127.0.0.1:9222/json`，按 `type == "page"` 过滤标签页，
//!    同时记下每页的 `webSocketDebuggerUrl`（只留在内存里，绝不写日志）。
//! 2. **CDP**：每个选中过的标签页最多一个 [`CdpClient`]；连接器可注入（生产是
//!    [`WsCdpConnector`]，测试用假连接器），runtime 侧已做环回地址校验。
//! 3. **缓存**：控制台环形缓冲（最多 200 条）、每个标签页最近一份 DOM、
//!    截图列表（文件仍以磁盘为准，这里只存展示用的元数据）。
//! 4. **Computer Use 门控**：开关状态 + 待确认动作表 + 注入的系统后端。
//! 5. **审计**：每次打开 URL / 确认动作 / 截图 / 复制选择器都追加一条，条数有上限。
//!
//! 所有方法都是「短临界区」：锁只保护内存字段，I/O 在锁外完成。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_runtime::browser::{ComputerAction, ComputerUseBackend, OsComputerUseBackend};
use agents_runtime::cdp::{
    CdpClient, ConsoleEntry, DomNode, ScreenshotStore, CONSOLE_CAPACITY, SCREENSHOT_DIR_NAME,
};
use agents_runtime::http::{HttpRequest, HttpTransport, ReqwestTransport};
use agents_runtime::office::{CommandRunner, HostPlatform, SystemCommandRunner};
use agents_runtime::RuntimeResult;
use agents_ui::{BrowserAuditVm, BrowserTabVm, ConsoleEntryVm, DomNodeVm, ScreenshotVm};

use crate::convert;

/// DevTools 探测地址。
pub const DEVTOOLS_ENDPOINT: &str = "http://127.0.0.1:9222/json";
/// 探测超时：本机端口，连不上应当立刻失败而不是让 UI 转圈。
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 审计日志保留条数（与 UI 表格行数同量级，超出后丢最旧）。
pub const MAX_AUDIT_ROWS: usize = 20;
/// 待确认动作上限：没人确认的旧动作不该无限堆积。
const MAX_PENDING: usize = 16;
/// DOM 展示深度上限（UI 渲染时也是这个数）。
pub const MAX_DOM_VM_DEPTH: usize = 8;
/// DOM 展示节点上限（UI 渲染时也是这个数）。
pub const MAX_DOM_VM_NODES: usize = 300;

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

/// CDP 连接器端口。
///
/// 生产实现直连 `ws://` 调试端点；测试注入一个返回 `CdpClient::attach(内存传输)`
/// 的替身，就能在没有真浏览器的情况下验证「选中标签 → 读 DOM / 收 Console」。
#[async_trait::async_trait]
pub trait CdpConnector: Send + Sync {
    /// 连接一个调试地址（调用方已做环回校验）。
    async fn connect(&self, websocket_url: &str) -> RuntimeResult<CdpClient>;
}

/// 生产连接器：`CdpClient::connect_ws`（含环回校验与 `enable_console`）。
pub struct WsCdpConnector;

#[async_trait::async_trait]
impl CdpConnector for WsCdpConnector {
    async fn connect(&self, websocket_url: &str) -> RuntimeResult<CdpClient> {
        CdpClient::connect_ws(websocket_url).await
    }
}

/// 一次 DevTools 探测的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DevToolsProbe {
    /// 用户可见的标签页。
    pub tabs: Vec<BrowserTabVm>,
    /// 标签页 id → `webSocketDebuggerUrl`（只在内存里用，不写日志）。
    pub debugger_urls: BTreeMap<String, String>,
}

/// 某个标签页最近一次 DOM 快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserDomState {
    /// 根节点列表（通常是单个 `html`）。
    pub nodes: Vec<DomNodeVm>,
    /// 补充说明（中文）。
    pub note: String,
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
    tabs: Vec<BrowserTabVm>,
    /// 用户选中的标签页 id。
    selected_tab: Option<String>,
    /// 标签页 id → 调试地址（不写日志）。
    debugger_urls: BTreeMap<String, String>,
    /// 标签页 id → 已连接的 CDP 客户端。
    clients: BTreeMap<String, Arc<CdpClient>>,
    /// 已经起过事件转发任务的标签页（避免重复订阅）。
    forwarding: BTreeSet<String>,
    /// 控制台环形缓冲（最多 [`CONSOLE_CAPACITY`] 条）。
    console: VecDeque<ConsoleEntryVm>,
    /// 标签页 id → 最近一份 DOM 快照。
    dom: BTreeMap<String, BrowserDomState>,
    /// 截图列表（最新在前；文件本身以磁盘为准）。
    screenshots: Vec<ScreenshotVm>,
    /// 待确认动作 id 的自增序号。
    next_action: u64,
}

/// 浏览器专项视图的共享状态（可克隆，克隆体共享同一份内存）。
#[derive(Clone)]
pub struct BrowserSession {
    inner: Arc<Mutex<BrowserInner>>,
    transport: Arc<dyn HttpTransport>,
    connector: Arc<dyn CdpConnector>,
    runner: Arc<dyn CommandRunner>,
    cua_backend: Arc<dyn ComputerUseBackend>,
    config_dir: PathBuf,
    platform: HostPlatform,
}

impl BrowserSession {
    /// 用生产传输层 / 连接器 / 系统命令执行器构造。
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        let platform = HostPlatform::current();
        let runner: Arc<dyn CommandRunner> = Arc::new(SystemCommandRunner);
        Self {
            inner: Arc::new(Mutex::new(BrowserInner {
                cua_enabled: false,
                audit: Vec::new(),
                pending: BTreeMap::new(),
                available: false,
                tabs: Vec::new(),
                selected_tab: None,
                debugger_urls: BTreeMap::new(),
                clients: BTreeMap::new(),
                forwarding: BTreeSet::new(),
                console: VecDeque::new(),
                dom: BTreeMap::new(),
                screenshots: Vec::new(),
                next_action: 0,
            })),
            transport,
            connector: Arc::new(WsCdpConnector),
            cua_backend: Arc::new(OsComputerUseBackend::new(Arc::clone(&runner), platform)),
            runner,
            config_dir: default_config_dir(),
            platform,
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

    /// 指定配置目录（截图落在 `<配置目录>/browser-screenshots`）。
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = dir.into();
        self
    }

    /// 注入 CDP 连接器（测试用）。
    pub fn with_cdp_connector(mut self, connector: Arc<dyn CdpConnector>) -> Self {
        self.connector = connector;
        self
    }

    /// 注入系统命令执行器（截图打开 / 剪贴板）。
    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// 注入 Computer Use 后端（测试用假后端）。
    pub fn with_cua_backend(mut self, backend: Arc<dyn ComputerUseBackend>) -> Self {
        self.cua_backend = backend;
        self
    }

    /// 指定平台（剪贴板命令选择；测试用）。
    pub fn with_platform(mut self, platform: HostPlatform) -> Self {
        self.platform = platform;
        self
    }

    /// 探测本机 DevTools，返回标签页列表与调试地址。
    ///
    /// 连接失败/超时都转成「怎么解决」的中文说明，由调用方塞进
    /// `BrowserState.note`。
    pub async fn probe(&self) -> Result<DevToolsProbe, String> {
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
        parse_devtools(&response.text())
    }

    /// 当前配置目录。
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// 截图目录的管理器（目录不存在时由 `save` 创建）。
    pub fn screenshot_store(&self) -> ScreenshotStore {
        ScreenshotStore::new(self.config_dir.join(SCREENSHOT_DIR_NAME))
    }

    /// 系统命令执行器。
    pub fn runner(&self) -> Arc<dyn CommandRunner> {
        Arc::clone(&self.runner)
    }

    /// 注入的 Computer Use 后端。
    pub fn cua_backend(&self) -> Arc<dyn ComputerUseBackend> {
        Arc::clone(&self.cua_backend)
    }

    /// 当前平台。
    pub fn platform(&self) -> HostPlatform {
        self.platform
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

    /// 生成一个待确认动作 id（进程内自增，重启后从 1 开始）。
    pub fn next_action_id(&self, prefix: &str) -> String {
        match self.inner.lock() {
            Ok(mut inner) => {
                inner.next_action += 1;
                format!("{prefix}-{}", inner.next_action)
            }
            Err(_) => format!("{prefix}-{}", agents_db::now_ms()),
        }
    }

    /// 记下一次探测结果（成功/失败都要记：失败时 `available=false`）。
    ///
    /// 同时清理已关闭标签页的连接与转发登记；选中的标签页不在了就清空选择。
    pub fn set_probe(
        &self,
        available: bool,
        mut tabs: Vec<BrowserTabVm>,
        debugger_urls: BTreeMap<String, String>,
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let live: BTreeSet<String> = tabs.iter().map(|tab| tab.id.clone()).collect();
        inner.clients.retain(|tab_id, _| live.contains(tab_id));
        inner.forwarding.retain(|tab_id| live.contains(tab_id));
        inner.debugger_urls = debugger_urls;
        if let Some(selected) = inner.selected_tab.clone() {
            if !live.contains(&selected) {
                inner.selected_tab = None;
            }
        }
        if let Some(selected) = inner.selected_tab.clone() {
            for tab in &mut tabs {
                tab.active = tab.id == selected;
            }
        }
        inner.available = available;
        inner.tabs = tabs;
    }

    /// 选中一个标签页（同时把 `active` 标记对齐）。不存在时返回 `false`。
    pub fn select_tab(&self, tab_id: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if !inner.tabs.iter().any(|tab| tab.id == tab_id) {
            return false;
        }
        inner.selected_tab = Some(tab_id.to_string());
        for tab in &mut inner.tabs {
            tab.active = tab.id == tab_id;
        }
        true
    }

    /// 当前选中的标签页。
    pub fn selected_tab(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.selected_tab.clone())
    }

    /// 某个标签页的调试地址。
    pub fn debugger_url(&self, tab_id: &str) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.debugger_urls.get(tab_id).cloned())
    }

    /// 通过注入的连接器连上一个调试地址（连接 + `enable_console` 由连接器负责）。
    pub async fn connect_cdp(&self, websocket_url: &str) -> RuntimeResult<CdpClient> {
        self.connector.connect(websocket_url).await
    }

    /// 已连接的 CDP 客户端。
    pub fn client(&self, tab_id: &str) -> Option<Arc<CdpClient>> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.clients.get(tab_id).cloned())
    }

    /// 记录一个已经连上的 CDP 客户端。
    pub fn store_client(&self, tab_id: &str, client: Arc<CdpClient>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.clients.insert(tab_id.to_string(), client);
        }
    }

    /// 标记某个标签页已经起过事件转发（只有第一次返回 `true`）。
    pub fn begin_forwarding(&self, tab_id: &str) -> bool {
        match self.inner.lock() {
            Ok(mut inner) => inner.forwarding.insert(tab_id.to_string()),
            Err(_) => false,
        }
    }

    /// 控制台环形缓冲快照（按时间顺序）。
    pub fn console(&self) -> Vec<ConsoleEntryVm> {
        self.inner
            .lock()
            .map(|inner| inner.console.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 整体替换控制台环形缓冲（超过上限时丢最旧的）。
    pub fn set_console(&self, entries: Vec<ConsoleEntryVm>) {
        if let Ok(mut inner) = self.inner.lock() {
            let skip = entries.len().saturating_sub(CONSOLE_CAPACITY);
            inner.console = entries.into_iter().skip(skip).collect();
        }
    }

    /// 清空控制台环形缓冲。
    pub fn clear_console(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.console.clear();
        }
    }

    /// 记下某个标签页的 DOM 快照。
    pub fn set_dom(&self, tab_id: &str, state: BrowserDomState) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.dom.insert(tab_id.to_string(), state);
        }
    }

    /// 某个标签页的 DOM 快照。
    pub fn dom(&self, tab_id: &str) -> Option<BrowserDomState> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.dom.get(tab_id).cloned())
    }

    /// 整体替换截图列表。
    pub fn set_screenshots(&self, screenshots: Vec<ScreenshotVm>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.screenshots = screenshots;
        }
    }

    /// 截图列表。
    pub fn screenshots(&self) -> Vec<ScreenshotVm> {
        self.inner
            .lock()
            .map(|inner| inner.screenshots.clone())
            .unwrap_or_default()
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
                selected_tab: inner.selected_tab.clone(),
            })
            .unwrap_or(BrowserSnapshot {
                cua_enabled: false,
                audit: Vec::new(),
                available: false,
                tabs: Vec::new(),
                selected_tab: None,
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
    pub tabs: Vec<BrowserTabVm>,
    /// 当前选中的标签页。
    pub selected_tab: Option<String>,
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

fn default_config_dir() -> PathBuf {
    std::env::var_os("MELODY_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(std::env::temp_dir)
}

/// 连接失败时的中文可操作提示。
pub fn offline_note(reason: &str) -> String {
    format!(
        "未检测到可调试浏览器（{reason}）。请先退出 Chrome，再用 \
         `--remote-debugging-port=9222` 启动它，然后点「重新检测」。"
    )
}

/// 解析 `/json` 返回的标签页数组与调试地址。
pub fn parse_devtools(body: &str) -> Result<DevToolsProbe, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| format!("DevTools 响应不是合法 JSON：{error}"))?;
    let Some(items) = value.as_array() else {
        return Err("DevTools 响应不是数组：请确认 9222 端口是 Chrome 的调试端口".to_string());
    };
    let mut tabs = Vec::new();
    let mut debugger_urls = BTreeMap::new();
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
        if let Some(url) = item
            .get("webSocketDebuggerUrl")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            debugger_urls.insert(id.clone(), url.to_string());
        }
        tabs.push(BrowserTabVm {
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
    Ok(DevToolsProbe {
        tabs,
        debugger_urls,
    })
}

/// 解析 `/json` 返回的标签页数组（只关心标签页时用）。
///
/// DevTools 的响应里混着 `service_worker` / `background_page` 等条目，只有
/// `type == "page"` 才是用户能看见的标签页。`active` 字段 DevTools 不提供，
/// 这里一律给 `false` —— 宁可少显示一个「当前标签」，也不编造状态。
pub fn parse_tabs(body: &str) -> Result<Vec<BrowserTabVm>, String> {
    parse_devtools(body).map(|probe| probe.tabs)
}

/// runtime 的 DOM 节点 → UI 节点（深度 ≤ 8、节点 ≤ 300）。
///
/// 返回 `(根节点列表, 是否截断)`；截断时调用方负责在 note 里说明。
pub fn dom_nodes_vm(root: &Option<DomNode>) -> (Vec<DomNodeVm>, bool) {
    let Some(root) = root else {
        return (Vec::new(), false);
    };
    let mut count = 0usize;
    let mut truncated = false;
    let mut nodes = Vec::new();
    if let Some(node) = dom_node_vm(root, 1, &mut count, &mut truncated) {
        nodes.push(node);
    }
    (nodes, truncated)
}

fn dom_node_vm(
    node: &DomNode,
    depth: usize,
    count: &mut usize,
    truncated: &mut bool,
) -> Option<DomNodeVm> {
    if *count >= MAX_DOM_VM_NODES {
        *truncated = true;
        return None;
    }
    *count += 1;
    let children = if depth < MAX_DOM_VM_DEPTH {
        let mut out = Vec::new();
        for child in &node.children {
            if *count >= MAX_DOM_VM_NODES {
                *truncated = true;
                break;
            }
            if let Some(vm) = dom_node_vm(child, depth + 1, count, truncated) {
                out.push(vm);
            }
        }
        out
    } else {
        if !node.children.is_empty() {
            *truncated = true;
        }
        Vec::new()
    };
    Some(DomNodeVm {
        id: node.node_id.to_string(),
        label: dom_label(node),
        tag: node.tag.clone(),
        css_selector: node.css_selector.clone(),
        text_preview: node.text_preview.clone(),
        children,
    })
}

fn dom_label(node: &DomNode) -> String {
    let mut label = if node.tag.trim().is_empty() {
        "节点".to_string()
    } else {
        node.tag.clone()
    };
    if let Some(id) = &node.id_attr {
        label.push('#');
        label.push_str(id);
    }
    for class in node.classes.iter().take(2) {
        label.push('.');
        label.push_str(class);
    }
    if label.chars().count() > 80 {
        let head: String = label.chars().take(80).collect();
        format!("{head}…")
    } else {
        label
    }
}

/// runtime 的 Console 记录 → UI 记录。
pub fn console_entry_vm(entry: &ConsoleEntry) -> ConsoleEntryVm {
    ConsoleEntryVm {
        timestamp_ms: entry.timestamp_ms,
        level: entry.level.id().to_string(),
        source: entry.source.clone(),
        message: entry.message.clone(),
        url: entry.url.clone().unwrap_or_default(),
        line: entry.line.unwrap_or(0),
    }
}

/// 磁盘上的一张截图 → UI 元数据（时间从文件名前缀 `毫秒` 推出）。
pub fn screenshot_vm(path: &Path) -> ScreenshotVm {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    let bytes = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let taken_at = file_name
        .split('-')
        .next()
        .and_then(|prefix| prefix.parse::<i64>().ok())
        .map(|ms| ms.div_euclid(1000))
        .unwrap_or(0);
    ScreenshotVm {
        path: path.display().to_string(),
        file_name,
        bytes,
        taken_at,
    }
}

/// 各平台的剪贴板写入命令（程序与参数分开，绝不拼 shell 字符串）。
pub fn clipboard_command(platform: HostPlatform) -> (String, Vec<String>) {
    match platform {
        HostPlatform::Macos => ("pbcopy".to_string(), Vec::new()),
        HostPlatform::Windows => ("clip".to_string(), Vec::new()),
        HostPlatform::Linux => (
            "xclip".to_string(),
            vec!["-selection".to_string(), "clipboard".to_string()],
        ),
    }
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
            {
                "id": "a",
                "title": "甲",
                "url": "https://a.example",
                "type": "page",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/a"
            },
            {"id": "b", "title": "worker", "url": "https://b.example", "type": "service_worker"},
            {"id": "c", "title": "乙", "url": "about:blank", "type": "page"}
        ])
        .to_string();
        let probe = parse_devtools(&body)?;
        assert_eq!(probe.tabs.len(), 2);
        assert_eq!(probe.tabs[0].id, "a");
        assert_eq!(probe.tabs[1].url, "about:blank");
        assert_eq!(
            probe.debugger_urls.get("a").map(String::as_str),
            Some("ws://127.0.0.1:9222/devtools/page/a")
        );
        assert!(!probe.debugger_urls.contains_key("c"));
        assert_eq!(parse_tabs(&body)?.len(), 2);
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
        let probe = session.probe().await.unwrap_or_default();
        assert_eq!(probe.tabs.len(), 1);
        assert_eq!(probe.tabs[0].title, "标题");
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

    #[test]
    fn select_tab_marks_active_and_survives_probe() {
        let session = BrowserSession::new(Arc::new(FailingTransport));
        let tabs = vec![
            BrowserTabVm {
                id: "a".to_string(),
                ..BrowserTabVm::default()
            },
            BrowserTabVm {
                id: "b".to_string(),
                ..BrowserTabVm::default()
            },
        ];
        session.set_probe(true, tabs.clone(), BTreeMap::new());
        assert!(session.select_tab("b"));
        assert!(session.snapshot().tabs[1].active);
        assert_eq!(session.selected_tab().as_deref(), Some("b"));
        // 重新探测时选中项还在，`active` 标记要对齐。
        session.set_probe(true, tabs, BTreeMap::new());
        assert!(session.snapshot().tabs[1].active);
        // 选中项消失后清空。
        session.set_probe(true, Vec::new(), BTreeMap::new());
        assert!(session.selected_tab().is_none());
        assert!(!session.select_tab("a"));
    }

    #[test]
    fn dom_vm_is_capped_by_depth_and_nodes() {
        // 12 层深的链：截到第 8 层。
        let mut node = DomNode {
            node_id: 1,
            tag: "span".to_string(),
            id_attr: None,
            classes: Vec::new(),
            text_preview: String::new(),
            css_selector: "span".to_string(),
            children: Vec::new(),
        };
        for depth in 1..12 {
            node = DomNode {
                node_id: depth + 1,
                tag: "div".to_string(),
                id_attr: None,
                classes: vec!["item".to_string()],
                text_preview: String::new(),
                css_selector: format!("div:nth-of-type({depth})"),
                children: vec![node],
            };
        }
        let (nodes, truncated) = dom_nodes_vm(&Some(node));
        assert!(truncated);
        let mut depth = 0;
        let mut cursor = nodes.first();
        while let Some(current) = cursor {
            depth += 1;
            assert!(depth <= MAX_DOM_VM_DEPTH, "超过深度上限：{depth}");
            cursor = current.children.first();
        }
        assert_eq!(depth, MAX_DOM_VM_DEPTH);
    }

    #[test]
    fn clipboard_command_is_platform_specific() {
        assert_eq!(clipboard_command(HostPlatform::Macos).0, "pbcopy");
        assert_eq!(clipboard_command(HostPlatform::Windows).0, "clip");
        let (program, args) = clipboard_command(HostPlatform::Linux);
        assert_eq!(program, "xclip");
        assert_eq!(
            args,
            vec!["-selection".to_string(), "clipboard".to_string()]
        );
    }

    #[test]
    fn screenshot_vm_reads_time_from_file_name() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let path = dir.path().join("1764926400123-abc.png");
        std::fs::write(&path, b"png").map_err(|error| error.to_string())?;
        let vm = screenshot_vm(&path);
        assert_eq!(vm.taken_at, 1_764_926_400);
        assert_eq!(vm.bytes, 3);
        assert_eq!(vm.file_name, "1764926400123-abc.png");
        Ok(())
    }
}
