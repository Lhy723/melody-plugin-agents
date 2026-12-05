//! Chrome DevTools Protocol（CDP）客户端。
//!
//! 只做三件事：DOM 快照、Console 日志、页面截图。不驱动导航、不注入脚本。
//!
//! # 连接模型
//!
//! [`CdpTransport`] 是一条「全双工文本管道」端口：生产实现 [`WsCdpTransport`]
//! 连浏览器自己开的 `ws://` 调试端点，测试实现是一条内存双工通道。
//! [`CdpClient`] 在后台跑一个**单所有者事件循环**：它同时拥有读和写两半，
//! 先把待发命令全部写出去，再阻塞等待下一条消息；收到的消息按有无 `id`
//! 分流成「命令响应」与「事件」，事件进 `broadcast` 与 Console 环形缓冲，
//! 不会阻塞正在等待响应的命令。
//!
//! 为什么用 10ms 轮询而不是 `select!`：`CdpTransport::send_text` 与
//! `recv_text` 都借 `&mut self`，无法并发借用同一个对象；轮询让传输始终只有
//! 一个所有者，读循环也不会被取消（WebSocket 的 `next()` 被取消时有丢帧风险）。
//! 代价是空闲时每 10ms 醒一次，对一个调试面板可以忽略。
//!
//! # SSRF 防护
//!
//! 连接前必须通过 [`validate_cdp_url`]：scheme 只能是 `ws://`，主机只能是
//! `127.0.0.1` / `localhost` / `::1`。浏览器调试端口绝不应该指向公网。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};

use crate::error::{RuntimeError, RuntimeResult};
use crate::office::{CommandRunner, HostPlatform};

/// 单条 CDP 命令的默认超时。
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// DOM 快照最多保留的节点数。
pub const MAX_DOM_NODES: usize = 1500;

/// 节点文本预览最长字符数。
pub const TEXT_PREVIEW_CHARS: usize = 80;

/// 单张截图的字节上限（15 MiB）。
pub const MAX_SCREENSHOT_BYTES: usize = 15 * 1024 * 1024;

/// 截图目录保留的张数。
pub const SCREENSHOT_KEEP: usize = 20;

/// Console 环形缓冲容量。
pub const CONSOLE_CAPACITY: usize = 200;

/// 事件广播通道容量。
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// 待发命令队列容量。
const OUTBOUND_CAPACITY: usize = 64;

/// 事件循环轮询间隔（见模块文档）。
const PUMP_INTERVAL: Duration = Duration::from_millis(10);

/// 截图目录相对配置根的子目录名。
pub const SCREENSHOT_DIR_NAME: &str = "browser-screenshots";

// ── 传输端口 ───────────────────────────────────────────────────────────────

/// CDP 文本传输端口（全双工）。
///
/// 生产实现是 [`WsCdpTransport`]；测试用内存双工通道。读取返回 `Ok(None)`
/// 表示对端已经关闭。
#[async_trait::async_trait]
pub trait CdpTransport: Send {
    /// 发送一条文本消息（整帧 JSON）。
    async fn send_text(&mut self, payload: String) -> RuntimeResult<()>;

    /// 接收下一条文本消息；`Ok(None)` 表示对端关闭。
    async fn recv_text(&mut self) -> RuntimeResult<Option<String>>;
}

/// 生产实现：`tokio-tungstenite`（rustls）。
pub struct WsCdpTransport {
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl WsCdpTransport {
    /// 连接一个 `ws://` 调试端点（先走环回校验）。
    pub async fn connect(url: &str) -> RuntimeResult<Self> {
        let endpoint = validate_cdp_url(url)?;
        let (stream, _response) = tokio_tungstenite::connect_async(endpoint.as_str())
            .await
            .map_err(|error| {
                RuntimeError::cdp(format!(
                    "连接 `{url}` 失败（浏览器是否带 `--remote-debugging-port` 启动？）：{error}"
                ))
            })?;
        Ok(Self { stream })
    }
}

#[async_trait::async_trait]
impl CdpTransport for WsCdpTransport {
    async fn send_text(&mut self, payload: String) -> RuntimeResult<()> {
        use futures_util::SinkExt;
        self.stream
            .send(tokio_tungstenite::tungstenite::Message::text(payload))
            .await
            .map_err(|error| RuntimeError::cdp(format!("发送 CDP 消息失败：{error}")))
    }

    async fn recv_text(&mut self) -> RuntimeResult<Option<String>> {
        use futures_util::StreamExt;
        loop {
            match self.stream.next().await {
                None => return Ok(None),
                Some(Err(error)) => {
                    return Err(RuntimeError::cdp(format!("接收 CDP 消息失败：{error}")))
                }
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                    return Ok(Some(text.as_str().to_string()));
                }
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return Ok(None),
                // ping/pong/binary：CDP 全局用文本 JSON，其余帧直接跳过。
                Some(Ok(_)) => continue,
            }
        }
    }
}

/// 校验并归一化一个 CDP 端点地址。
///
/// 只接受 `ws://` + 环回主机（`127.0.0.1` / `localhost` / `::1`）。这是 SSRF
/// 防护：调试端口可以执行任意脚本，绝不能指向公网或局域网其他机器。
pub fn validate_cdp_url(url: &str) -> RuntimeResult<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(RuntimeError::cdp("CDP 地址不能为空".to_string()));
    }
    if !trimmed.to_ascii_lowercase().starts_with("ws://") {
        return Err(RuntimeError::cdp(format!(
            "只允许 ws:// 调试地址（拒绝 `{url}`）"
        )));
    }
    let rest = &trimmed[5..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(RuntimeError::cdp(format!("CDP 地址缺少主机名：`{url}`")));
    }
    if authority.contains('@') {
        return Err(RuntimeError::cdp(format!(
            "CDP 地址不允许携带用户名/密码：`{url}`"
        )));
    }
    let (host, port) = split_host_port(authority)?;
    let host_lower = host.to_ascii_lowercase();
    let is_loopback = matches!(
        host_lower.as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    );
    if !is_loopback {
        return Err(RuntimeError::cdp(format!(
            "CDP 只允许连接本机（127.0.0.1 / localhost / ::1），拒绝 `{url}`"
        )));
    }
    if let Some(port) = port {
        if port == 0 {
            return Err(RuntimeError::cdp(format!("CDP 端口不能为 0：`{url}`")));
        }
    }
    Ok(trimmed.to_string())
}

fn split_host_port(authority: &str) -> RuntimeResult<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(RuntimeError::cdp(format!(
                "IPv6 地址缺少右方括号：`{authority}`"
            )));
        };
        let host = &rest[..end];
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Ok((host, None));
        }
        let Some(port_text) = after.strip_prefix(':') else {
            return Err(RuntimeError::cdp(format!(
                "IPv6 地址后只能跟端口：`{authority}`"
            )));
        };
        return Ok((host, Some(parse_port(port_text, authority)?)));
    }
    if let Some((host, port_text)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err(RuntimeError::cdp(format!(
                "IPv6 地址必须加方括号：`{authority}`"
            )));
        }
        return Ok((host, Some(parse_port(port_text, authority)?)));
    }
    Ok((authority, None))
}

fn parse_port(text: &str, authority: &str) -> RuntimeResult<u16> {
    text.parse::<u16>()
        .map_err(|_| RuntimeError::cdp(format!("端口不是 0-65535 的整数：`{authority}`")))
}

// ── 事件与 Console ─────────────────────────────────────────────────────────

/// 一条 CDP 事件（带 `method` 的消息）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdpEvent {
    /// 协议方法名，如 `Runtime.consoleAPICalled`。
    pub method: String,
    /// 原始参数。
    pub params: Value,
}

/// Console 级别（协议里还有 `debug` / `verbose` 等，统一折到 `Log`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleLevel {
    /// `log` / `debug` / `verbose`。
    Log,
    /// `info`。
    Info,
    /// `warning`。
    Warning,
    /// `error` / `assert` / 未捕获异常。
    Error,
}

impl ConsoleLevel {
    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    /// 把 CDP 的级别字符串折成四档。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "info" => Self::Info,
            "warning" | "warn" => Self::Warning,
            "error" | "assert" | "fatal" => Self::Error,
            _ => Self::Log,
        }
    }
}

/// 一条 Console 记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    /// 时间戳（毫秒；优先用协议给的，缺省用本机时钟）。
    pub timestamp_ms: i64,
    /// 级别。
    pub level: ConsoleLevel,
    /// 来源：`console` / `exception` / `network` / `javascript` 等。
    pub source: String,
    /// 文本内容。
    pub message: String,
    /// 来源 URL（有就带）。
    pub url: Option<String>,
    /// 行号（1 起；协议是 0 起，已加一）。
    pub line: Option<i64>,
}

/// Console 过滤条件（空字段表示不限）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleFilter {
    /// 只保留这些级别；空表示全部。
    #[serde(default)]
    pub levels: Vec<ConsoleLevel>,
    /// 来源精确匹配。
    #[serde(default)]
    pub source: Option<String>,
    /// 只保留这个时间点之后的记录。
    #[serde(default)]
    pub since_ms: Option<i64>,
    /// 消息包含该子串（大小写不敏感）。
    #[serde(default)]
    pub contains: Option<String>,
}

impl ConsoleFilter {
    fn matches(&self, entry: &ConsoleEntry) -> bool {
        if !self.levels.is_empty() && !self.levels.contains(&entry.level) {
            return false;
        }
        if let Some(source) = &self.source {
            if &entry.source != source {
                return false;
            }
        }
        if let Some(since) = self.since_ms {
            if entry.timestamp_ms < since {
                return false;
            }
        }
        if let Some(needle) = &self.contains {
            if !entry
                .message
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase())
            {
                return false;
            }
        }
        true
    }
}

// ── DOM ────────────────────────────────────────────────────────────────────

/// DOM 快照里的一个节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomNode {
    /// CDP 节点 id（用于后续 `DOM.*` 调用）。
    pub node_id: i64,
    /// 标签名（元素是小写标签；文本/文档节点是 `#text` / `#document`）。
    pub tag: String,
    /// `id` 属性。
    pub id_attr: Option<String>,
    /// class 列表。
    pub classes: Vec<String>,
    /// 直接文本子节点的预览（已压缩空白，最多 80 字符）。
    pub text_preview: String,
    /// 尽力还原的 CSS 选择器（有 id 用 `#id`，否则父链 + `:nth-of-type(n)`）。
    pub css_selector: String,
    /// 子节点。
    pub children: Vec<DomNode>,
}

/// 一次 DOM 快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomSnapshot {
    /// 文档 URL。
    pub document_url: String,
    /// 根节点（页面还没 DOM 时为 `None`）。
    pub root: Option<DomNode>,
    /// 实际解析进快照的节点数。
    pub node_count: usize,
    /// 是否因为节点上限被截断。
    pub truncated: bool,
    /// 人话说明。
    pub note: String,
}

/// 把 `DOM.getDocument` 的 `result` 解析成 [`DomSnapshot`]。
pub fn parse_dom_snapshot(result: &Value) -> DomSnapshot {
    let document_url = result
        .get("root")
        .and_then(|root| root.get("documentURL"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let Some(root) = result.get("root") else {
        return DomSnapshot {
            document_url,
            root: None,
            node_count: 0,
            truncated: false,
            note: "页面还没有 DOM（未加载完成或还在导航）".to_string(),
        };
    };

    let mut count = 0usize;
    let mut truncated = false;
    let node = build_dom_node(root, "", 1, 1, &mut count, &mut truncated);
    let note = if truncated {
        format!("节点数达到上限 {MAX_DOM_NODES}，已截断；可用更精确的选择器缩小范围")
    } else {
        format!("已解析 {count} 个节点")
    };
    DomSnapshot {
        document_url,
        root: node,
        node_count: count,
        truncated,
        note,
    }
}

fn build_dom_node(
    raw: &Value,
    parent_selector: &str,
    same_tag_index: usize,
    same_tag_total: usize,
    count: &mut usize,
    truncated: &mut bool,
) -> Option<DomNode> {
    if *count >= MAX_DOM_NODES {
        *truncated = true;
        return None;
    }
    *count += 1;

    let node_id = raw.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
    let node_type = raw.get("nodeType").and_then(Value::as_i64).unwrap_or(0);
    let raw_name = raw.get("nodeName").and_then(Value::as_str).unwrap_or("");
    let tag = raw_name.to_ascii_lowercase();

    let id_attr = attribute(raw, "id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let classes: Vec<String> = attribute(raw, "class")
        .map(|value| value.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();

    let is_element = node_type == 1;
    let selector = if !is_element {
        // 文本/注释节点的伪元素写法：`#app > p::text`，而不是 `::#text`。
        let suffix = match node_type {
            3 => "text".to_string(),
            8 => "comment".to_string(),
            _ => tag.clone(),
        };
        if parent_selector.is_empty() {
            suffix
        } else {
            format!("{parent_selector}::{suffix}")
        }
    } else if let Some(id) = &id_attr {
        format!("#{id}")
    } else {
        let mut segment = if tag.is_empty() {
            "*".to_string()
        } else {
            tag.clone()
        };
        for class in &classes {
            segment.push('.');
            segment.push_str(class.as_str());
        }
        if same_tag_total > 1 && same_tag_index > 0 {
            segment.push_str(&format!(":nth-of-type({same_tag_index})"));
        }
        if parent_selector.is_empty() {
            segment
        } else {
            format!("{parent_selector} > {segment}")
        }
    };

    let mut children = Vec::new();
    if let Some(raw_children) = raw.get("children").and_then(Value::as_array) {
        let mut totals: HashMap<String, usize> = HashMap::new();
        for child in raw_children {
            let tag_of_child = child
                .get("nodeName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            *totals.entry(tag_of_child).or_insert(0) += 1;
        }
        let mut seen: HashMap<String, usize> = HashMap::new();
        for child in raw_children {
            if *count >= MAX_DOM_NODES {
                *truncated = true;
                break;
            }
            let child_tag = child
                .get("nodeName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let index = {
                let slot = seen.entry(child_tag.clone()).or_insert(0);
                *slot += 1;
                *slot
            };
            let total = totals.get(&child_tag).copied().unwrap_or(1);
            if let Some(node) = build_dom_node(child, &selector, index, total, count, truncated) {
                children.push(node);
            }
        }
    }

    let text_preview = if node_type == 3 {
        preview_text(raw.get("nodeValue").and_then(Value::as_str).unwrap_or(""))
    } else {
        preview_text(&direct_text(raw))
    };

    Some(DomNode {
        node_id,
        tag,
        id_attr,
        classes,
        text_preview,
        css_selector: selector,
        children,
    })
}

/// 取元素属性值（CDP 把属性摊平成 `[name, value, name, value, …]`）。
fn attribute<'a>(raw: &'a Value, name: &str) -> Option<&'a str> {
    let attributes = raw.get("attributes").and_then(Value::as_array)?;
    for pair in attributes.chunks(2) {
        if pair.len() == 2 && pair[0].as_str() == Some(name) {
            return pair[1].as_str();
        }
    }
    None
}

/// 直接文本子节点拼接（不含更深层的孙节点文本，避免预览串台）。
fn direct_text(raw: &Value) -> String {
    let mut text = String::new();
    if let Some(children) = raw.get("children").and_then(Value::as_array) {
        for child in children {
            if child.get("nodeType").and_then(Value::as_i64) == Some(3) {
                if let Some(value) = child.get("nodeValue").and_then(Value::as_str) {
                    text.push_str(value);
                }
            }
        }
    }
    text
}

fn preview_text(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let preview: String = chars.by_ref().take(TEXT_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

// ── 截图 ───────────────────────────────────────────────────────────────────

/// 一张已保存的截图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedScreenshot {
    /// 落盘路径。
    pub path: PathBuf,
    /// 字节数。
    pub bytes: usize,
    /// 目录里当前保留的张数。
    pub kept: usize,
    /// 本次轮转删掉的张数。
    pub removed: usize,
}

/// 截图目录：负责命名、落盘与「只保留最近 20 张」的轮转。
pub struct ScreenshotStore {
    dir: PathBuf,
}

impl ScreenshotStore {
    /// 指向一个目录（不创建）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 从 `MELODY_CONFIG_DIR` 推导（`<config>/browser-screenshots`）。
    pub fn from_env() -> RuntimeResult<Self> {
        let root = std::env::var("MELODY_CONFIG_DIR").map_err(|_| {
            RuntimeError::CapabilityDisabled(
                "未设置 MELODY_CONFIG_DIR，无法定位截图目录（需要宿主提供插件配置目录）"
                    .to_string(),
            )
        })?;
        if root.trim().is_empty() {
            return Err(RuntimeError::CapabilityDisabled(
                "MELODY_CONFIG_DIR 为空，无法定位截图目录".to_string(),
            ));
        }
        Ok(Self::new(PathBuf::from(root).join(SCREENSHOT_DIR_NAME)))
    }

    /// 目录路径。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 保存一张 PNG：空数据/超 15 MiB 拒绝；成功后轮转到最多 20 张。
    pub fn save(&self, png: &[u8], tab_id: &str) -> RuntimeResult<SavedScreenshot> {
        if png.is_empty() {
            return Err(RuntimeError::cdp("截图数据为空，未保存".to_string()));
        }
        if png.len() > MAX_SCREENSHOT_BYTES {
            return Err(RuntimeError::cdp(format!(
                "截图 {} 字节，超过 15 MiB 上限，未保存",
                png.len()
            )));
        }
        std::fs::create_dir_all(&self.dir)?;

        // 文件名固定 `<毫秒>-<tab 前 8 位>.png`。同一毫秒内重复截图时把时间戳
        // 顺延 1ms，既保住命名契约，也让「按文件名升序 = 从旧到新」始终成立。
        //
        // 起点必须大于**现有最大时间戳**：轮转可能刚删掉最旧的那张，如果直接
        // 复用 `now_ms()`，新文件会拿到比目录里所有文件都小的名字，下一次轮转
        // 就会把它当最旧的删掉。
        let stem = sanitize_stem(tab_id);
        let mut stamp = now_ms();
        if let Ok(existing) = self.list() {
            for path in &existing {
                if let Some(value) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.split('-').next())
                    .and_then(|prefix| prefix.parse::<i64>().ok())
                {
                    stamp = stamp.max(value.saturating_add(1));
                }
            }
        }
        let mut path = self.dir.join(format!("{stamp:013}-{stem}.png"));
        let mut bumps = 0u32;
        while path.exists() {
            bumps += 1;
            if bumps > 1000 {
                return Err(RuntimeError::cdp(
                    "同一毫秒内截图过多，无法生成不冲突的文件名".to_string(),
                ));
            }
            stamp += 1;
            path = self.dir.join(format!("{stamp:013}-{stem}.png"));
        }
        std::fs::write(&path, png)?;
        let removed = self.rotate()?;
        let kept = self.list()?.len();
        Ok(SavedScreenshot {
            path,
            bytes: png.len(),
            kept,
            removed,
        })
    }

    /// 目录里现有的截图（按文件名升序 = 从旧到新）。
    pub fn list(&self) -> RuntimeResult<Vec<PathBuf>> {
        if !self.dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            let is_png = path
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.eq_ignore_ascii_case("png"))
                .unwrap_or(false);
            if entry.file_type()?.is_file() && is_png {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    /// 只保留最近 [`SCREENSHOT_KEEP`] 张，返回删除数量。
    fn rotate(&self) -> RuntimeResult<usize> {
        let files = self.list()?;
        if files.len() <= SCREENSHOT_KEEP {
            return Ok(0);
        }
        let mut removed = 0usize;
        for path in &files[..files.len() - SCREENSHOT_KEEP] {
            match std::fs::remove_file(path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(RuntimeError::cdp(format!(
                        "清理旧截图 `{}` 失败：{error}",
                        path.display()
                    )))
                }
            }
        }
        Ok(removed)
    }
}

fn sanitize_stem(tab_id: &str) -> String {
    let filtered: String = tab_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if filtered.is_empty() {
        "tab".to_string()
    } else {
        filtered
    }
}

/// 系统打开截图的命令（第一项是程序）。
pub fn screenshot_open_command(platform: HostPlatform, path: &Path) -> Vec<String> {
    let text = path.display().to_string();
    match platform {
        HostPlatform::Macos => vec!["open".to_string(), text],
        HostPlatform::Windows => vec![
            "cmd".to_string(),
            "/C".to_string(),
            "start".to_string(),
            String::new(),
            text,
        ],
        HostPlatform::Linux => vec!["xdg-open".to_string(), text],
    }
}

/// 用系统默认应用打开一张截图。
///
/// 路径必须先 `canonicalize` 再校验：必须落在截图目录内、且扩展名是 `.png`，
/// 防止 `../../` 之类的路径逃逸把任意文件交给外部程序。
pub fn open_screenshot(
    runner: &dyn CommandRunner,
    platform: HostPlatform,
    store: &ScreenshotStore,
    path: &Path,
) -> RuntimeResult<()> {
    let dir = store.dir().canonicalize().map_err(|_| {
        RuntimeError::InvalidPath(format!("截图目录不存在：{}", store.dir().display()))
    })?;
    let canonical = path
        .canonicalize()
        .map_err(|_| RuntimeError::InvalidPath(format!("截图不存在：{}", path.display())))?;
    if !canonical.starts_with(&dir) {
        return Err(RuntimeError::path_outside(&dir, &canonical));
    }
    let is_png = canonical
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("png"))
        .unwrap_or(false);
    if !is_png {
        return Err(RuntimeError::InvalidPath(format!(
            "只能打开 .png 截图：{}",
            canonical.display()
        )));
    }
    let command = screenshot_open_command(platform, &canonical);
    let Some((program, args)) = command.split_first() else {
        return Err(RuntimeError::Unsupported("空的打开命令".to_string()));
    };
    let output = runner.run(program, args)?;
    if !output.success() {
        return Err(RuntimeError::Unsupported(format!(
            "打开截图失败（退出码 {}）：{}",
            output.status,
            output.stderr.trim()
        )));
    }
    Ok(())
}

// ── 客户端 ─────────────────────────────────────────────────────────────────

struct CdpShared {
    pending: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    events: broadcast::Sender<CdpEvent>,
    console: Mutex<VecDeque<ConsoleEntry>>,
    closed: Mutex<Option<String>>,
}

/// CDP 客户端：命令请求/响应 + 事件订阅 + Console 缓冲。
pub struct CdpClient {
    shared: Arc<CdpShared>,
    outbound: Mutex<Option<mpsc::Sender<String>>>,
    pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_id: AtomicI64,
    command_timeout: Duration,
}

impl CdpClient {
    /// 接管一条已经连好的传输（不主动发任何命令）。
    pub async fn attach(transport: Box<dyn CdpTransport>) -> RuntimeResult<Self> {
        Self::attach_with_timeout(transport, DEFAULT_COMMAND_TIMEOUT).await
    }

    /// 指定单命令超时（测试与「浏览器很慢」的场景用）。
    pub async fn attach_with_timeout(
        transport: Box<dyn CdpTransport>,
        command_timeout: Duration,
    ) -> RuntimeResult<Self> {
        let (events, _receiver) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(CdpShared {
            pending: Mutex::new(HashMap::new()),
            events,
            console: Mutex::new(VecDeque::with_capacity(CONSOLE_CAPACITY)),
            closed: Mutex::new(None),
        });
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let pump_shared = Arc::clone(&shared);
        let pump = tokio::spawn(run_pump(transport, outbound_rx, pump_shared));
        Ok(Self {
            shared,
            outbound: Mutex::new(Some(outbound)),
            pump: Mutex::new(Some(pump)),
            next_id: AtomicI64::new(1),
            command_timeout,
        })
    }

    /// 连接 `ws://` 调试端点，并开启 Console 需要的两个域。
    pub async fn connect_ws(url: &str) -> RuntimeResult<Self> {
        let transport = WsCdpTransport::connect(url).await?;
        let client = Self::attach(Box::new(transport)).await?;
        client.enable_console().await?;
        Ok(client)
    }

    /// `Runtime.enable` + `Log.enable`（重复调用幂等）。
    pub async fn enable_console(&self) -> RuntimeResult<()> {
        self.send_command("Runtime.enable", json!({})).await?;
        self.send_command("Log.enable", json!({})).await?;
        Ok(())
    }

    /// 订阅事件流。返回的 receiver 会收到所有带 `method` 的消息。
    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.shared.events.subscribe()
    }

    /// 连接关闭原因（未关闭返回 `None`）。
    pub async fn closed_reason(&self) -> Option<String> {
        self.shared.closed.lock().await.clone()
    }

    /// 发一条命令并等响应；`id` 自增，单命令超时后返回中文错误。
    pub async fn send_command(&self, method: &str, params: Value) -> RuntimeResult<Value> {
        {
            let guard = self.shared.closed.lock().await;
            if let Some(reason) = guard.as_ref() {
                return Err(RuntimeError::cdp(format!("CDP 连接已关闭：{reason}")));
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.shared.pending.lock().await.insert(id, sender);

        let payload = json!({"id": id, "method": method, "params": params});
        let text = serde_json::to_string(&payload)?;
        let send_result = {
            let guard = self.outbound.lock().await;
            match guard.as_ref() {
                Some(outbound) => outbound
                    .send(text)
                    .await
                    .map_err(|_| RuntimeError::cdp("CDP 连接已关闭，命令未发送".to_string())),
                None => Err(RuntimeError::cdp(
                    "CDP 连接已关闭（客户端已 shutdown）".to_string(),
                )),
            }
        };
        if let Err(error) = send_result {
            self.shared.pending.lock().await.remove(&id);
            return Err(error);
        }

        match tokio::time::timeout(self.command_timeout, receiver).await {
            Ok(Ok(message)) => {
                if let Some(error) = message.get("error") {
                    return Err(RuntimeError::cdp(format!(
                        "`{method}` 返回错误：{}",
                        describe_cdp_error(error)
                    )));
                }
                Ok(message.get("result").cloned().unwrap_or(Value::Null))
            }
            Ok(Err(_)) => Err(RuntimeError::cdp(format!(
                "CDP 连接在等待 `{method}` 响应时关闭"
            ))),
            Err(_) => {
                self.shared.pending.lock().await.remove(&id);
                Err(RuntimeError::cdp(format!(
                    "`{method}` 在 {} 毫秒内没有响应",
                    self.command_timeout.as_millis()
                )))
            }
        }
    }

    /// 拉一份 DOM 快照（`DOM.getDocument{depth:4,pierce:false}`）。
    pub async fn dom_snapshot(&self) -> RuntimeResult<DomSnapshot> {
        let result = self
            .send_command("DOM.getDocument", json!({"depth": 4, "pierce": false}))
            .await?;
        Ok(parse_dom_snapshot(&result))
    }

    /// Console 记录（环形缓冲，最多 200 条，按时间顺序）。
    pub async fn console_entries(&self, filter: &ConsoleFilter) -> Vec<ConsoleEntry> {
        let buffer = self.shared.console.lock().await;
        buffer
            .iter()
            .filter(|entry| filter.matches(entry))
            .cloned()
            .collect()
    }

    /// 清空 Console 缓冲。
    pub async fn clear_console(&self) {
        self.shared.console.lock().await.clear();
    }

    /// 截一张 PNG 并落盘（15 MiB 上限、保留最近 20 张）。
    pub async fn capture_screenshot(
        &self,
        store: &ScreenshotStore,
        tab_id: &str,
    ) -> RuntimeResult<SavedScreenshot> {
        let result = self
            .send_command(
                "Page.captureScreenshot",
                json!({"format": "png", "fromSurface": true}),
            )
            .await?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| RuntimeError::cdp("Page.captureScreenshot 没有返回 data".to_string()))?;
        let encoded = data.strip_prefix("data:image/png;base64,").unwrap_or(data);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| RuntimeError::cdp(format!("截图 base64 解码失败：{error}")))?;
        store.save(&bytes, tab_id)
    }

    /// 关闭：停止事件循环、清空待响应命令。
    pub async fn shutdown(&self) {
        close_shared(&self.shared, "客户端主动关闭").await;
        let sender = self.outbound.lock().await.take();
        drop(sender);
        if let Some(pump) = self.pump.lock().await.take() {
            pump.abort();
        }
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        // `tokio::sync::Mutex` 的 `try_lock` 在 Drop 里不用 await；拿不到就交给
        // 事件循环自己发现「命令通道已断开」后退出。
        if let Ok(mut guard) = self.outbound.try_lock() {
            guard.take();
        }
    }
}

async fn run_pump(
    mut transport: Box<dyn CdpTransport>,
    mut outbound: mpsc::Receiver<String>,
    shared: Arc<CdpShared>,
) {
    loop {
        let mut disconnected = false;
        loop {
            match outbound.try_recv() {
                Ok(text) => {
                    if let Err(error) = transport.send_text(text).await {
                        close_shared(&shared, error.to_string()).await;
                        return;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            close_shared(&shared, "命令通道已关闭").await;
            return;
        }
        match tokio::time::timeout(PUMP_INTERVAL, transport.recv_text()).await {
            Ok(Ok(Some(text))) => dispatch(&shared, &text).await,
            Ok(Ok(None)) => {
                close_shared(&shared, "对端关闭了连接").await;
                return;
            }
            Ok(Err(error)) => {
                close_shared(&shared, error.to_string()).await;
                return;
            }
            Err(_) => {}
        }
    }
}

async fn close_shared(shared: &CdpShared, reason: impl Into<String>) {
    let mut guard = shared.closed.lock().await;
    if guard.is_none() {
        *guard = Some(reason.into());
    }
    drop(guard);
    shared.pending.lock().await.clear();
}

async fn dispatch(shared: &CdpShared, text: &str) {
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        // 非 JSON 帧直接忽略：浏览器偶尔会发日志行，不能因此拖垮事件循环。
        return;
    };
    if let Some(id) = message.get("id").and_then(Value::as_i64) {
        if let Some(sender) = shared.pending.lock().await.remove(&id) {
            let _ = sender.send(message);
        }
        // 未知 id 的响应忽略：通常是超时后才到的迟到响应。
        return;
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    if let Some(entry) = console_entry_from_event(method, &params) {
        let mut buffer = shared.console.lock().await;
        while buffer.len() >= CONSOLE_CAPACITY {
            buffer.pop_front();
        }
        buffer.push_back(entry);
    }
    let _ = shared.events.send(CdpEvent {
        method: method.to_string(),
        params,
    });
}

fn describe_cdp_error(error: &Value) -> String {
    let text = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    truncate_chars(&text, 300)
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

// ── Console 事件解析 ───────────────────────────────────────────────────────

fn console_entry_from_event(method: &str, params: &Value) -> Option<ConsoleEntry> {
    match method {
        "Runtime.consoleAPICalled" => {
            let level =
                ConsoleLevel::parse(params.get("type").and_then(Value::as_str).unwrap_or("log"));
            let timestamp_ms = params
                .get("timestamp")
                .and_then(Value::as_f64)
                .map(|seconds| (seconds * 1000.0) as i64)
                .unwrap_or_else(now_ms);
            let message = format_console_args(params.get("args"));
            let frame = params
                .get("stackTrace")
                .and_then(|trace| trace.get("callFrames"))
                .and_then(Value::as_array)
                .and_then(|frames| frames.first());
            let url = frame
                .and_then(|frame| frame.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|value| !value.is_empty());
            let line = frame
                .and_then(|frame| frame.get("lineNumber"))
                .and_then(Value::as_i64)
                .map(|value| value + 1);
            Some(ConsoleEntry {
                timestamp_ms,
                level,
                source: "console".to_string(),
                message,
                url,
                line,
            })
        }
        "Runtime.exceptionThrown" => {
            let details = params.get("exceptionDetails")?;
            let timestamp_ms = details
                .get("timestamp")
                .and_then(Value::as_f64)
                .map(|seconds| (seconds * 1000.0) as i64)
                .unwrap_or_else(now_ms);
            let text = details
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("未捕获异常");
            let description = details
                .get("exception")
                .and_then(|exception| exception.get("description"))
                .and_then(Value::as_str);
            let message = match description {
                Some(description) => format!("{text}：{description}"),
                None => text.to_string(),
            };
            let url = details
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|value| !value.is_empty());
            let line = details
                .get("lineNumber")
                .and_then(Value::as_i64)
                .map(|value| value + 1);
            Some(ConsoleEntry {
                timestamp_ms,
                level: ConsoleLevel::Error,
                source: "exception".to_string(),
                message,
                url,
                line,
            })
        }
        "Log.entryAdded" => {
            let entry = params.get("entry")?;
            let level =
                ConsoleLevel::parse(entry.get("level").and_then(Value::as_str).unwrap_or("info"));
            let timestamp_ms = entry
                .get("timestamp")
                .and_then(Value::as_f64)
                .map(|ms| ms as i64)
                .unwrap_or_else(now_ms);
            let message = entry
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("log")
                .to_string();
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|value| !value.is_empty());
            let line = entry
                .get("lineNumber")
                .and_then(Value::as_i64)
                .map(|value| value + 1);
            Some(ConsoleEntry {
                timestamp_ms,
                level,
                source,
                message,
                url,
                line,
            })
        }
        _ => None,
    }
}

fn format_console_args(args: Option<&Value>) -> String {
    let Some(values) = args.and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::with_capacity(values.len());
    for value in values {
        parts.push(describe_remote_object(value));
    }
    parts.join(" ")
}

fn describe_remote_object(value: &Value) -> String {
    if let Some(text) = value.get("value").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(primitive) = value.get("value") {
        if !primitive.is_null() {
            return primitive.to_string();
        }
    }
    if let Some(description) = value.get("description").and_then(Value::as_str) {
        return description.to_string();
    }
    if let Some(raw) = value.get("unserializableValue").and_then(Value::as_str) {
        return raw.to_string();
    }
    value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
        .to_string()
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
    use crate::office::CommandOutput;
    use std::sync::Mutex as StdMutex;
    use tempfile::TempDir;

    // ── 内存双工传输 ───────────────────────────────────────────────────────

    struct MemoryTransport {
        incoming: mpsc::UnboundedReceiver<String>,
        outgoing: mpsc::UnboundedSender<String>,
    }

    #[async_trait::async_trait]
    impl CdpTransport for MemoryTransport {
        async fn send_text(&mut self, payload: String) -> RuntimeResult<()> {
            self.outgoing
                .send(payload)
                .map_err(|_| RuntimeError::cdp("测试传输已关闭"))?;
            Ok(())
        }

        async fn recv_text(&mut self) -> RuntimeResult<Option<String>> {
            Ok(self.incoming.recv().await)
        }
    }

    struct FakeServer {
        commands: mpsc::UnboundedReceiver<String>,
        replies: mpsc::UnboundedSender<String>,
    }

    fn memory_pair() -> (Box<dyn CdpTransport>, FakeServer) {
        let (to_server, commands) = mpsc::unbounded_channel();
        let (replies, to_client) = mpsc::unbounded_channel();
        (
            Box::new(MemoryTransport {
                incoming: to_client,
                outgoing: to_server,
            }),
            FakeServer { commands, replies },
        )
    }

    fn spawn_responder<F>(mut server: FakeServer, handler: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn(&Value) -> Option<Value> + Send + 'static,
    {
        tokio::spawn(async move {
            while let Some(text) = server.commands.recv().await {
                let Ok(request) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(response) = handler(&request) {
                    if server.replies.send(response.to_string()).is_err() {
                        break;
                    }
                }
            }
        })
    }

    fn echo_handler(request: &Value) -> Option<Value> {
        let id = request.get("id")?.clone();
        Some(json!({"id": id, "result": {}}))
    }

    fn attachment_error(error: RuntimeError) -> String {
        error.to_string()
    }

    // ── 环回校验 ───────────────────────────────────────────────────────────

    #[test]
    fn loopback_validation_rejects_public_and_non_ws_endpoints() {
        let rejected = [
            "",
            "ws://example.com:9222/devtools/page/1",
            "ws://0.0.0.0:9222/",
            "ws://192.168.1.5:9222/",
            "http://127.0.0.1:9222/",
            "wss://127.0.0.1:9222/",
            "ws://user:pass@127.0.0.1:9222/",
            "ws://",
            "ws://127.0.0.1:99999/",
            "ws://127.0.0.1:0/",
            "ws://[::1:9222/",
        ];
        for url in rejected {
            assert!(validate_cdp_url(url).is_err(), "`{url}` 必须被拒绝");
        }
        let public = validate_cdp_url("ws://example.com:9222/")
            .err()
            .map(attachment_error)
            .unwrap_or_default();
        assert!(public.contains("只允许连接本机"), "实际：{public}");
        let scheme = validate_cdp_url("http://127.0.0.1:9222/")
            .err()
            .map(attachment_error)
            .unwrap_or_default();
        assert!(scheme.contains("只允许 ws://"), "实际：{scheme}");
    }

    #[test]
    fn loopback_validation_accepts_local_hosts() -> RuntimeResult<()> {
        let accepted = [
            "ws://127.0.0.1:9222/devtools/page/ABC",
            "ws://localhost:9222/",
            "ws://[::1]:9222/devtools/page/ABC",
            "ws://127.0.0.1/",
            "  ws://LOCALHOST:9222/devtools/page/x  ",
        ];
        for url in accepted {
            let normalized = validate_cdp_url(url)?;
            assert!(!normalized.starts_with(' '), "两端空白要裁掉：{normalized}");
        }
        Ok(())
    }

    // ── 响应/事件分流 ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn routes_responses_and_events_without_blocking() -> Result<(), Box<dyn std::error::Error>>
    {
        let (transport, server) = memory_pair();
        let client = CdpClient::attach(transport).await?;
        // 先订阅再让服务端发事件：否则事件可能在被订阅前就广播掉了（测试竞态）。
        let mut events = client.subscribe();

        let FakeServer {
            mut commands,
            replies,
        } = server;
        tokio::spawn(async move {
            while let Some(text) = commands.recv().await {
                let Ok(request) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                // 每条命令先塞一条事件、再回响应：命令的响应不能被事件卡住。
                let event = json!({
                    "method": "Runtime.consoleAPICalled",
                    "params": {"type": "error", "args": [{"value": "boom"}], "timestamp": 1.0}
                });
                if replies.send(event.to_string()).is_err() {
                    break;
                }
                if let Some(response) = echo_handler(&request) {
                    if replies.send(response.to_string()).is_err() {
                        break;
                    }
                }
            }
        });

        let result = client
            .send_command("Runtime.evaluate", json!({"expression": "1+1"}))
            .await?;
        assert!(result.is_object(), "结果：{result}");

        let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await??;
        assert_eq!(event.method, "Runtime.consoleAPICalled");
        assert_eq!(
            event.params.get("type").and_then(Value::as_str),
            Some("error")
        );
        Ok(())
    }

    #[tokio::test]
    async fn protocol_errors_and_timeouts_are_chinese() -> Result<(), Box<dyn std::error::Error>> {
        let (transport, server) = memory_pair();
        spawn_responder(server, |request| {
            let id = request.get("id")?.clone();
            Some(json!({"id": id, "error": {"message": "No such target"}}))
        });
        let client = CdpClient::attach_with_timeout(transport, Duration::from_millis(80)).await?;
        let error = client
            .send_command("Page.enable", json!({}))
            .await
            .err()
            .ok_or("错误响应必须失败")?;
        let text = error.to_string();
        assert!(text.contains("No such target"), "实际：{text}");
        assert!(text.starts_with("浏览器调试错误："), "实际：{text}");

        // 换个对端：什么都不回。
        let (transport, _server) = memory_pair();
        let client = CdpClient::attach_with_timeout(transport, Duration::from_millis(60)).await?;
        let error = client
            .send_command("Page.captureScreenshot", json!({}))
            .await
            .err()
            .ok_or("必须超时")?;
        assert!(
            error.to_string().contains("毫秒内没有响应"),
            "实际：{error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn transport_close_fails_pending_commands() -> Result<(), Box<dyn std::error::Error>> {
        let (transport, server) = memory_pair();
        let client = CdpClient::attach(transport).await?;
        drop(server.replies);
        drop(server.commands);
        let error = client
            .send_command("Runtime.enable", json!({}))
            .await
            .err()
            .ok_or("连接关闭必须失败")?;
        assert!(error.to_string().contains("关闭"), "实际：{error}");
        Ok(())
    }

    // ── DOM ────────────────────────────────────────────────────────────────

    fn dom_fixture() -> Value {
        json!({
            "root": {
                "nodeId": 1,
                "nodeType": 9,
                "nodeName": "#document",
                "documentURL": "https://example.com/app",
                "children": [
                    {
                        "nodeId": 2,
                        "nodeType": 1,
                        "nodeName": "HTML",
                        "attributes": [],
                        "children": [
                            {
                                "nodeId": 3,
                                "nodeType": 1,
                                "nodeName": "BODY",
                                "attributes": ["id", "app", "class", "root dark"],
                                "children": [
                                    {
                                        "nodeId": 4,
                                        "nodeType": 1,
                                        "nodeName": "DIV",
                                        "attributes": ["class", "card"],
                                        "children": [
                                            {
                                                "nodeId": 5,
                                                "nodeType": 3,
                                                "nodeName": "#text",
                                                "nodeValue": "  你好   世界 "
                                            }
                                        ]
                                    },
                                    {
                                        "nodeId": 6,
                                        "nodeType": 1,
                                        "nodeName": "DIV",
                                        "attributes": ["class", "card"]
                                    }
                                ]
                            }
                        ]
                    }
                ]
            }
        })
    }

    #[test]
    fn dom_snapshot_builds_selectors_and_text_previews() -> Result<(), Box<dyn std::error::Error>> {
        let result = json!({"root": dom_fixture()["root"].clone()});
        let snapshot = parse_dom_snapshot(&result);
        assert_eq!(snapshot.document_url, "https://example.com/app");
        assert_eq!(snapshot.node_count, 6);
        assert!(!snapshot.truncated);
        let root = snapshot.root.ok_or("缺少根节点")?;
        assert_eq!(root.tag, "#document");
        assert_eq!(root.css_selector, "#document");

        let html = root.children.first().ok_or("缺少 html")?;
        assert_eq!(html.tag, "html");
        let body = html.children.first().ok_or("缺少 body")?;
        assert_eq!(body.css_selector, "#app");
        assert_eq!(body.classes, vec!["root".to_string(), "dark".to_string()]);

        let first_card = body.children.first().ok_or("缺少第一张卡片")?;
        assert_eq!(first_card.css_selector, "#app > div.card:nth-of-type(1)");
        let second_card = body.children.get(1).ok_or("缺少第二张卡片")?;
        assert_eq!(second_card.css_selector, "#app > div.card:nth-of-type(2)");

        let text = first_card.children.first().ok_or("缺少文本节点")?;
        assert_eq!(text.tag, "#text");
        assert_eq!(text.text_preview, "你好 世界");
        assert_eq!(text.css_selector, "#app > div.card:nth-of-type(1)::text");
        Ok(())
    }

    #[test]
    fn dom_snapshot_respects_node_limit_and_truncates_preview(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let long_text: String = "长".repeat(TEXT_PREVIEW_CHARS + 20);
        let children: Vec<Value> = (0..2000)
            .map(|index| {
                json!({
                    "nodeId": index + 2,
                    "nodeType": 1,
                    "nodeName": "DIV",
                    "attributes": ["class", "row"],
                    "children": []
                })
            })
            .collect();
        let result = json!({"root": {
            "nodeId": 1, "nodeType": 1, "nodeName": "BODY",
            "documentURL": "https://example.com/",
            "children": children
        }});
        let snapshot = parse_dom_snapshot(&result);
        assert_eq!(snapshot.node_count, MAX_DOM_NODES);
        assert!(snapshot.truncated);
        assert!(snapshot.note.contains("截断"), "{}", snapshot.note);

        let single = parse_dom_snapshot(&json!({"root": {
            "nodeId": 1, "nodeType": 9, "nodeName": "#document",
            "children": [{
                "nodeId": 2, "nodeType": 1, "nodeName": "P",
                "attributes": [], "children": [
                    {"nodeId": 3, "nodeType": 3, "nodeName": "#text", "nodeValue": long_text}
                ]
            }]
        }}));
        let root = single.root.ok_or("缺少根节点")?;
        let paragraph = root.children.first().ok_or("缺少 p")?;
        assert_eq!(
            paragraph.text_preview.chars().count(),
            TEXT_PREVIEW_CHARS + 1
        );
        assert!(paragraph.text_preview.ends_with('…'));
        Ok(())
    }

    #[tokio::test]
    async fn dom_snapshot_reads_from_cdp() -> Result<(), Box<dyn std::error::Error>> {
        let (transport, server) = memory_pair();
        spawn_responder(server, |request| {
            let id = request.get("id")?.clone();
            let method = request.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "DOM.getDocument" {
                return Some(json!({"id": id, "result": {"root": dom_fixture()["root"].clone()}}));
            }
            Some(json!({"id": id, "result": {}}))
        });
        let client = CdpClient::attach(transport).await?;
        let snapshot = client.dom_snapshot().await?;
        assert_eq!(snapshot.document_url, "https://example.com/app");
        assert_eq!(snapshot.node_count, 6);
        Ok(())
    }

    // ── Console ────────────────────────────────────────────────────────────

    async fn emit(client: &CdpClient, method: &str, params: Value) {
        // 事件不走 `send_command`；直接把一帧交给派发函数，等价于读循环收到它。
        let event = json!({"method": method, "params": params});
        dispatch(&client.shared, &event.to_string()).await;
    }

    #[tokio::test]
    async fn console_parses_three_event_kinds() -> Result<(), Box<dyn std::error::Error>> {
        let (transport, server) = memory_pair();
        spawn_responder(server, echo_handler);
        let client = CdpClient::attach(transport).await?;
        client.enable_console().await?;

        emit(
            &client,
            "Runtime.consoleAPICalled",
            json!({
                "type": "warning",
                "args": [{"value": "hi"}, {"type": "number", "value": 42}],
                "timestamp": 1.5,
                "stackTrace": {"callFrames": [{"url": "https://a/app.js", "lineNumber": 9}]}
            }),
        )
        .await;
        emit(
            &client,
            "Runtime.exceptionThrown",
            json!({"exceptionDetails": {
                "text": "Uncaught",
                "exception": {"description": "Error: boom"},
                "url": "https://a/app.js",
                "lineNumber": 3
            }}),
        )
        .await;
        emit(
            &client,
            "Log.entryAdded",
            json!({"entry": {
                "level": "error", "source": "network", "text": "404",
                "url": "https://a/missing", "lineNumber": 0, "timestamp": 1700.0
            }}),
        )
        .await;

        let entries = client.console_entries(&ConsoleFilter::default()).await;
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].level, ConsoleLevel::Warning);
        assert_eq!(entries[0].source, "console");
        assert_eq!(entries[0].message, "hi 42");
        assert_eq!(entries[0].timestamp_ms, 1500);
        assert_eq!(entries[0].url.as_deref(), Some("https://a/app.js"));
        assert_eq!(entries[0].line, Some(10));

        assert_eq!(entries[1].level, ConsoleLevel::Error);
        assert_eq!(entries[1].source, "exception");
        assert!(entries[1].message.contains("Uncaught"));
        assert!(entries[1].message.contains("Error: boom"));
        assert_eq!(entries[1].line, Some(4));

        assert_eq!(entries[2].level, ConsoleLevel::Error);
        assert_eq!(entries[2].source, "network");
        assert_eq!(entries[2].message, "404");
        assert_eq!(entries[2].timestamp_ms, 1700);
        assert_eq!(entries[2].line, Some(1));

        let errors = client
            .console_entries(&ConsoleFilter {
                levels: vec![ConsoleLevel::Error],
                ..ConsoleFilter::default()
            })
            .await;
        assert_eq!(errors.len(), 2);
        let network = client
            .console_entries(&ConsoleFilter {
                source: Some("network".to_string()),
                ..ConsoleFilter::default()
            })
            .await;
        assert_eq!(network.len(), 1);
        let contains = client
            .console_entries(&ConsoleFilter {
                contains: Some("BOOM".to_string()),
                ..ConsoleFilter::default()
            })
            .await;
        assert_eq!(contains.len(), 1);

        client.clear_console().await;
        assert!(client
            .console_entries(&ConsoleFilter::default())
            .await
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn console_ring_buffer_keeps_latest_two_hundred() -> Result<(), Box<dyn std::error::Error>>
    {
        let (transport, server) = memory_pair();
        spawn_responder(server, echo_handler);
        let client = CdpClient::attach(transport).await?;
        for index in 0..(CONSOLE_CAPACITY + 25) {
            emit(
                &client,
                "Runtime.consoleAPICalled",
                json!({
                    "type": "log",
                    "args": [{"value": format!("第 {index} 条")}],
                    "timestamp": index as f64 / 1000.0
                }),
            )
            .await;
        }
        let entries = client.console_entries(&ConsoleFilter::default()).await;
        assert_eq!(entries.len(), CONSOLE_CAPACITY);
        assert_eq!(entries[0].message, "第 25 条");
        assert_eq!(
            entries[CONSOLE_CAPACITY - 1].message,
            format!("第 {} 条", CONSOLE_CAPACITY + 24)
        );
        Ok(())
    }

    // ── 截图 ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn capture_screenshot_decodes_and_saves() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let store = ScreenshotStore::new(temp.path().join("shots"));
        let png = b"\x89PNG\r\n\x1a\n-hello";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);

        let (transport, server) = memory_pair();
        spawn_responder(server, move |request| {
            let id = request.get("id")?.clone();
            let method = request.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "Page.captureScreenshot" {
                return Some(json!({"id": id, "result": {"data": encoded}}));
            }
            Some(json!({"id": id, "result": {}}))
        });
        let client = CdpClient::attach(transport).await?;
        let saved = client.capture_screenshot(&store, "TAB1234567890").await?;
        assert_eq!(saved.bytes, png.len());
        assert_eq!(saved.kept, 1);
        assert!(saved.path.starts_with(store.dir()));
        let name = saved
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("缺少文件名")?;
        assert!(name.ends_with("-TAB12345.png"), "{name}");
        assert_eq!(std::fs::read(&saved.path)?, png);
        Ok(())
    }

    #[tokio::test]
    async fn capture_screenshot_rejects_bad_base64() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let store = ScreenshotStore::new(temp.path().join("shots"));
        let (transport, server) = memory_pair();
        spawn_responder(server, |request| {
            let id = request.get("id")?.clone();
            Some(json!({"id": id, "result": {"data": "%%% 不是 base64 %%%"}}))
        });
        let client = CdpClient::attach(transport).await?;
        let error = client
            .capture_screenshot(&store, "tab")
            .await
            .err()
            .ok_or("坏 base64 必须失败")?;
        assert!(error.to_string().contains("解码失败"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn screenshot_store_rejects_oversize_and_rotates() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let store = ScreenshotStore::new(temp.path().join("shots"));
        for index in 0..(SCREENSHOT_KEEP + 5) {
            let saved = store.save(&[index as u8; 8], "Tab-With-长名字")?;
            assert!(saved.path.exists());
        }
        let files = store.list()?;
        assert_eq!(files.len(), SCREENSHOT_KEEP);
        let last = store.save(b"tail", "tab")?;
        assert_eq!(last.kept, SCREENSHOT_KEEP);
        assert_eq!(last.removed, 1);

        let oversize = vec![0u8; MAX_SCREENSHOT_BYTES + 1];
        let error = store.save(&oversize, "tab").err().ok_or("超限必须失败")?;
        assert!(error.to_string().contains("15 MiB"), "实际：{error}");
        assert!(store.save(&[], "tab").is_err(), "空数据必须失败");
        Ok(())
    }

    #[test]
    fn open_screenshot_rejects_path_escape_and_non_png() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let store = ScreenshotStore::new(temp.path().join("shots"));
        std::fs::create_dir_all(store.dir())?;
        let inside = store.dir().join("ok.png");
        std::fs::write(&inside, b"png")?;
        let outside = temp.path().join("outside.png");
        std::fs::write(&outside, b"png")?;
        let text_file = store.dir().join("note.txt");
        std::fs::write(&text_file, b"txt")?;

        let runner = Arc::new(RecordingRunner::default());
        let error = open_screenshot(runner.as_ref(), HostPlatform::Macos, &store, &outside)
            .err()
            .ok_or("目录外截图必须被拒绝")?;
        assert!(
            error.to_string().contains("不在允许的根目录"),
            "实际：{error}"
        );
        assert!(open_screenshot(runner.as_ref(), HostPlatform::Macos, &store, &text_file).is_err());
        assert!(runner.calls.lock().map_err(|_| "锁被污染")?.is_empty());

        open_screenshot(runner.as_ref(), HostPlatform::Macos, &store, &inside)?;
        let calls = runner.calls.lock().map_err(|_| "锁被污染")?;
        assert_eq!(calls[0].0, "open");
        assert_eq!(
            calls[0].1,
            vec![inside.canonicalize()?.display().to_string()]
        );
        Ok(())
    }

    #[test]
    fn screenshot_open_command_is_platform_specific() {
        let path = Path::new("/tmp/shot.png");
        assert_eq!(
            screenshot_open_command(HostPlatform::Macos, path),
            vec!["open".to_string(), "/tmp/shot.png".to_string()]
        );
        assert_eq!(
            screenshot_open_command(HostPlatform::Windows, path),
            vec![
                "cmd".to_string(),
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                "/tmp/shot.png".to_string()
            ]
        );
        assert_eq!(
            screenshot_open_command(HostPlatform::Linux, path),
            vec!["xdg-open".to_string(), "/tmp/shot.png".to_string()]
        );
    }

    #[tokio::test]
    async fn shutdown_marks_client_closed() -> Result<(), Box<dyn std::error::Error>> {
        let (transport, server) = memory_pair();
        spawn_responder(server, echo_handler);
        let client = CdpClient::attach(transport).await?;
        assert!(client.closed_reason().await.is_none());
        client.shutdown().await;
        assert!(client.closed_reason().await.is_some());
        let error = client
            .send_command("Runtime.enable", json!({}))
            .await
            .err()
            .ok_or("关闭后必须失败")?;
        assert!(error.to_string().contains("已关闭"), "实际：{error}");
        Ok(())
    }

    // ── 测试替身 ───────────────────────────────────────────────────────────

    #[derive(Default)]
    struct RecordingRunner {
        calls: StdMutex<Vec<(String, Vec<String>)>>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((program.to_string(), args.to_vec()));
            }
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }
}
