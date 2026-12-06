//! 可选本地 / 局域网 HTTP + WebSocket 服务（Axum）。
//!
//! 默认**关闭**：`LocalServerConfig::default().enabled == false`，直接 `start` 会
//! 返回 [`RuntimeError::CapabilityDisabled`]。打开后：
//!
//! | 路由 | 方法 | 行为 |
//! | :--- | :--- | :--- |
//! | `/health` | GET | 返回插件 id / 版本 / 协议版本 |
//! | `/api/tasks` | GET | 当前任务列表（由 [`ServerState`] 提供） |
//! | `/api/tasks` | POST | 提交任务（JSON `{title, prompt}`） |
//! | `/ws` | GET | WebSocket：连上先推一条 `connected` 事件，之后转发广播事件 |
//!
//! **Token 认证**：除 `/health` 只回极简存活状态外，`/api/*` 与 `/ws` 一律要求
//! `Authorization: Bearer <token>`（WS 也接受 `?token=` 一次性查询参数，给浏览器
//! 的 `WebSocket` 构造器用 —— 它没法自定义请求头）。未授权一律 `401`。
//!
//! Token 来自 [`LocalServerConfig::token`]：可以是配置里固定的，也可以留空让
//! 启动时生成一个高熵随机值（[`LocalServer::token`] 返回实际值，只写进
//! 配置文件/日志的受保护位置，不回显给未授权方）。
//!
//! 绑定地址由配置决定，默认只绑 `127.0.0.1`；显式 [`BindScope::Lan`] 才绑
//! `0.0.0.0`。关闭是幂等的：第二次 `shutdown()` 直接返回 `Ok`，端口已释放。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot, Mutex};

use crate::error::{RuntimeError, RuntimeResult};

/// 本地服务的 API 版本（与插件协议版本解耦）。
pub const SERVER_API_VERSION: u32 = 1;

/// 绑定范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindScope {
    /// 仅本机（`127.0.0.1`）。
    #[default]
    Loopback,
    /// 局域网（`0.0.0.0`）。
    Lan,
}

impl BindScope {
    /// 对应的 IP。
    pub fn ip(self) -> IpAddr {
        match self {
            Self::Loopback => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Self::Lan => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }

    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Lan => "lan",
        }
    }
}

/// 服务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalServerConfig {
    /// 是否启用（默认关闭）。
    pub enabled: bool,
    /// 绑定范围。
    pub bind: BindScope,
    /// 端口（0 = 内核分配）。
    pub port: u16,
    /// 访问 token（空 = 启动时生成一个随机值）。
    ///
    /// 序列化时**不**跳过空串：配置文件里显式写着 `token = ""` 表示「每次启动
    /// 换一个新 token」，与「字段缺失」在语义上是同一件事，不必区分。
    #[serde(default)]
    pub token: String,
}

impl Default for LocalServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: BindScope::Loopback,
            port: 0,
            token: String::new(),
        }
    }
}

impl LocalServerConfig {
    /// 启用的本机服务（端口自动分配）。
    pub fn loopback() -> Self {
        Self {
            enabled: true,
            bind: BindScope::Loopback,
            port: 0,
            token: String::new(),
        }
    }

    /// 指定端口。
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// 指定访问 token（空串 = 启动时随机生成）。
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = token.into();
        self
    }

    /// 绑定到局域网。
    pub fn with_lan(mut self) -> Self {
        self.bind = BindScope::Lan;
        self
    }
}

/// `/api/tasks` 返回的任务摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTask {
    /// 任务 id。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 状态。
    pub status: String,
    /// 创建时间（毫秒时间戳）。
    pub created_at_ms: i64,
}

/// `POST /api/tasks` 的请求体。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitTaskRequest {
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 提示词。
    #[serde(default)]
    pub prompt: String,
    /// 指定 Agent。
    #[serde(default)]
    pub agent: Option<String>,
}

/// WebSocket 推送事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerEvent {
    /// 连接建立（连接后的第一条事件）。
    Connected {
        /// 插件 id。
        plugin: String,
        /// 时间戳。
        at_ms: i64,
    },
    /// 新任务。
    TaskSubmitted {
        /// 任务 id。
        id: String,
        /// 标题。
        title: String,
        /// 时间戳。
        at_ms: i64,
    },
    /// 任务进度。
    TaskProgress {
        /// 任务 id。
        id: String,
        /// 百分比。
        percent: u8,
        /// 说明。
        message: Option<String>,
        /// 时间戳。
        at_ms: i64,
    },
    /// 任务结束。
    TaskFinished {
        /// 任务 id。
        id: String,
        /// 终态。
        status: String,
        /// 时间戳。
        at_ms: i64,
    },
    /// 一条日志。
    Log {
        /// 内容。
        message: String,
        /// 时间戳。
        at_ms: i64,
    },
}

impl ServerEvent {
    /// 序列化成一行 JSON（失败时退化为一个最小对象，绝不 panic）。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            "{\"kind\":\"log\",\"message\":\"事件序列化失败\",\"at_ms\":0}".to_string()
        })
    }
}

/// 服务状态端口：由 daemon 注入，HTTP 处理器只读它。
pub trait ServerState: Send + Sync {
    /// 当前任务列表。
    fn tasks(&self) -> Vec<ServerTask>;

    /// 提交任务。
    fn submit_task(&self, request: SubmitTaskRequest) -> RuntimeResult<ServerTask>;

    /// 订阅事件广播。
    fn subscribe(&self) -> broadcast::Receiver<ServerEvent>;

    /// 插件 id（`/health` 与 `connected` 事件用）。
    fn plugin_id(&self) -> &str {
        agents_protocol::PLUGIN_ID
    }
}

/// Axum 的应用状态：业务端口 + 本次启动的实例 id + 访问 token。
#[derive(Clone)]
struct AppState {
    server: Arc<dyn ServerState>,
    token: Arc<str>,
}

impl AppState {
    /// 校验一个候选 token 是否匹配（常量时间比较，避免按字节提前返回泄漏长度前缀）。
    fn token_matches(&self, candidate: &str) -> bool {
        let expected = self.token.as_bytes();
        let actual = candidate.as_bytes();
        if expected.len() != actual.len() {
            return false;
        }
        let mut diff = 0u8;
        for (left, right) in expected.iter().zip(actual.iter()) {
            diff |= left ^ right;
        }
        diff == 0
    }
}

/// 运行中的本地服务。
pub struct LocalServer {
    addr: SocketAddr,
    instance_id: String,
    /// 实际生效的访问 token（配置留空时这里是随机生成的那个）。
    token: String,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LocalServer {
    /// 启动服务。配置未启用时直接拒绝。
    pub async fn start(
        config: LocalServerConfig,
        state: Arc<dyn ServerState>,
    ) -> RuntimeResult<Self> {
        if !config.enabled {
            return Err(RuntimeError::CapabilityDisabled(
                "本地服务默认关闭：请先在设置页启用后再启动".to_string(),
            ));
        }
        let bind_ip = config.bind.ip();
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(bind_ip, config.port))
            .await
            .map_err(|error| {
                RuntimeError::Server(format!("绑定 {bind_ip}:{} 失败：{error}", config.port))
            })?;
        let addr = listener
            .local_addr()
            .map_err(|error| RuntimeError::Server(format!("读取实际端口失败：{error}")))?;

        let instance_id = uuid::Uuid::new_v4().to_string();
        // 空 token = 每次启动换一个：32 字节随机数，base64 后 43 个字符。
        let token = if config.token.trim().is_empty() {
            generate_token()
        } else {
            config.token.trim().to_string()
        };
        let app = build_router(state, token.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let served = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            if let Err(error) = served {
                eprintln!("melody.agents 本地服务退出：{error}");
            }
        });

        Ok(Self {
            addr,
            instance_id,
            token,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            join: Mutex::new(Some(join)),
        })
    }

    /// 实际监听地址。
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 实际端口（配置写 0 时尤其有用）。
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// 本次启动的实例 id（`/health` 里也有一份，便于区分多开）。
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// 实际生效的访问 token。
    ///
    /// 只在插件内部（设置页 / 本地配置文件）使用：调用方负责不把它写进日志或
    /// 回显给未授权的客户端。
    pub fn token(&self) -> &str {
        &self.token
    }

    /// 关闭服务（幂等）。
    pub async fn shutdown(&self) -> RuntimeResult<()> {
        if let Some(sender) = self.shutdown_tx.lock().await.take() {
            let _ = sender.send(());
        }
        if let Some(handle) = self.join.lock().await.take() {
            handle
                .await
                .map_err(|error| RuntimeError::Server(format!("等待服务退出失败：{error}")))?;
        }
        Ok(())
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        // 非 async 上下文：能拿到锁就发信号，拿不到就直接 abort，绝不留下监听端口。
        if let Ok(mut guard) = self.shutdown_tx.try_lock() {
            if let Some(sender) = guard.take() {
                let _ = sender.send(());
            }
        }
        if let Ok(mut guard) = self.join.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

fn build_router(state: Arc<dyn ServerState>, token: String) -> Router {
    let app = AppState {
        server: state,
        token: token.into(),
    };
    // `/health` 故意不鉴权：它只回极简存活状态，是给容器探针 / 负载均衡用的，
    // 带认证的探针在很多部署里根本配不出来。它不泄漏任务、会话、token。
    Router::new()
        .route("/health", get(health))
        .route(
            "/api/tasks",
            get(list_tasks)
                .post(create_task)
                .route_layer(middleware::from_fn_with_state(app.clone(), require_token)),
        )
        .route("/ws", get(ws_upgrade))
        .with_state(app)
}

/// `/api/*` 的鉴权中间件：`Authorization: Bearer <token>`。
async fn require_token(
    State(app): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let authorized = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .map(|candidate| app.token_matches(candidate))
        .unwrap_or(false);
    if authorized {
        next.run(request).await
    } else {
        unauthorized("缺少或错误的访问 token")
    }
}

/// 从 `Authorization` 头里取 Bearer 值（大小写不敏感的前缀）。
fn bearer_token(value: &str) -> Option<&str> {
    let value = value.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn unauthorized(reason: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
        Json(serde_json::json!({ "error": reason })),
    )
        .into_response()
}

/// 生成一个高熵访问 token（32 字节随机数，URL-safe base64，无填充）。
fn generate_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 存活探针：只回「我活着」，不碰业务状态（不列任务、不碰数据库）。
async fn health(State(app): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "plugin": app.server.plugin_id(),
        "version": env!("CARGO_PKG_VERSION"),
        "api_version": SERVER_API_VERSION,
    }))
}

async fn list_tasks(State(app): State<AppState>) -> Json<serde_json::Value> {
    let tasks = app.server.tasks();
    Json(serde_json::json!({ "tasks": tasks }))
}

async fn create_task(
    State(app): State<AppState>,
    Json(request): Json<SubmitTaskRequest>,
) -> Response {
    if request.title.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "标题不能为空"})),
        )
            .into_response();
    }
    match app.server.submit_task(request) {
        Ok(task) => (StatusCode::CREATED, Json(serde_json::json!(task))).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}

/// `/ws` 的查询参数。
#[derive(Debug, Default, Deserialize)]
struct WsQuery {
    /// 一次性 token（浏览器的 `WebSocket` 构造器不能自定义请求头）。
    #[serde(default)]
    token: String,
}

/// WebSocket 升级：header 里的 Bearer 优先，其次 `?token=` 查询参数。
///
/// 查询参数里的 token 会进浏览器历史 / 访问日志，所以它只是「让浏览器能用」的
/// 退路；文档里明确要求用完后轮换。两者都错一律 401，绝不降级放行。
async fn ws_upgrade(
    State(app): State<AppState>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let from_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .map(str::to_string);
    let candidate = from_header.unwrap_or(query.token);
    if !app.token_matches(candidate.trim()) {
        return unauthorized("WebSocket 需要正确的访问 token");
    }
    let server = app.server.clone();
    ws.on_upgrade(move |socket| handle_socket(socket, server))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<dyn ServerState>) {
    let mut events = state.subscribe();
    let plugin = state.plugin_id().to_string();
    let connected = ServerEvent::Connected {
        plugin,
        at_ms: now_ms(),
    };
    if send_event(&mut socket, &connected).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if send_event(&mut socket, &event).await.is_err() {
                            break;
                        }
                    }
                    // 客户端太慢被广播追上：跳过丢失的事件，连接继续。
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn send_event(socket: &mut WebSocket, event: &ServerEvent) -> Result<(), ()> {
    let text = event.to_json();
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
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
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct TestState {
        tasks: StdMutex<Vec<ServerTask>>,
        events: broadcast::Sender<ServerEvent>,
    }

    impl TestState {
        fn new() -> Arc<Self> {
            let (events, _) = broadcast::channel(32);
            Arc::new(Self {
                tasks: StdMutex::new(Vec::new()),
                events,
            })
        }
    }

    impl ServerState for TestState {
        fn tasks(&self) -> Vec<ServerTask> {
            self.tasks
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        fn submit_task(&self, request: SubmitTaskRequest) -> RuntimeResult<ServerTask> {
            if request.prompt.trim().is_empty() {
                return Err(RuntimeError::Server("提示词不能为空".to_string()));
            }
            let task = ServerTask {
                id: format!("task-{}", now_ms()),
                title: request.title,
                status: "queued".to_string(),
                created_at_ms: now_ms(),
            };
            if let Ok(mut guard) = self.tasks.lock() {
                guard.push(task.clone());
            }
            let _ = self.events.send(ServerEvent::TaskSubmitted {
                id: task.id.clone(),
                title: task.title.clone(),
                at_ms: task.created_at_ms,
            });
            Ok(task)
        }

        fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
            self.events.subscribe()
        }
    }

    async fn start_test_server() -> Result<(Arc<TestState>, LocalServer), Box<dyn std::error::Error>>
    {
        let state = TestState::new();
        let server = LocalServer::start(LocalServerConfig::loopback(), state.clone()).await?;
        Ok((state, server))
    }

    /// 断言端口已经释放（可以重新 bind）。
    ///
    /// 断言窗口内做有限重试：`cargo test` 在同一个进程里并行跑本模块的多个 server
    /// 测试，刚释放的临时端口可能被同级测试的 `bind(0)`（或本机其它进程）立刻捡走，
    /// 单次 bind 会偶发 `AddrInUse` 假失败。真正的监听泄漏不会被重试掩盖——那种
    /// 情况下每次 bind 都会失败。
    async fn port_released(addr: std::net::SocketAddr) -> bool {
        for _ in 0..50 {
            if let Ok(listener) = std::net::TcpListener::bind(addr) {
                drop(listener);
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn disabled_by_default() -> Result<(), Box<dyn std::error::Error>> {
        let state = TestState::new();
        let error = LocalServer::start(LocalServerConfig::default(), state)
            .await
            .err()
            .ok_or("默认配置必须拒绝启动")?;
        assert!(error.to_string().contains("默认关闭"), "实际：{error}");
        Ok(())
    }

    #[tokio::test]
    async fn health_and_tasks_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let (_state, server) = start_test_server().await?;
        assert_ne!(server.port(), 0, "端口 0 必须换回真实端口");
        assert!(
            server.token().len() >= 32,
            "配置留空时必须生成高熵 token：{}",
            server.token()
        );
        let base = format!("http://{}", server.addr());
        let client = reqwest::Client::new();
        let token = server.token().to_string();

        // `/health` 不鉴权，但只回存活信息（不含任务数等业务数据）。
        let health = client.get(format!("{base}/health")).send().await?;
        assert_eq!(health.status(), 200);
        let body: serde_json::Value = health.json().await?;
        assert_eq!(body["ok"], true);
        assert_eq!(body["plugin"], agents_protocol::PLUGIN_ID);
        assert_eq!(body["api_version"], SERVER_API_VERSION);
        assert!(
            body.get("tasks").is_none(),
            "健康探针不该泄漏业务数据：{body}"
        );
        assert!(body.get("token").is_none(), "健康探针绝不能回 token");

        // 无 token / 错 token：401。
        let missing = client.get(format!("{base}/api/tasks")).send().await?;
        assert_eq!(missing.status(), 401);
        assert_eq!(
            missing
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer"),
            "401 要带 WWW-Authenticate: Bearer"
        );
        let wrong = client
            .get(format!("{base}/api/tasks"))
            .bearer_auth("not-the-token")
            .send()
            .await?;
        assert_eq!(wrong.status(), 401);

        let empty: serde_json::Value = client
            .get(format!("{base}/api/tasks"))
            .bearer_auth(&token)
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(empty["tasks"].as_array().map(Vec::len), Some(0));

        let created = client
            .post(format!("{base}/api/tasks"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"title": "修一个 bug", "prompt": "改一行"}))
            .send()
            .await?;
        assert_eq!(created.status(), 201);
        let task: serde_json::Value = created.json().await?;
        assert_eq!(task["title"], "修一个 bug");

        let listed: serde_json::Value = client
            .get(format!("{base}/api/tasks"))
            .bearer_auth(&token)
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(listed["tasks"].as_array().map(Vec::len), Some(1));

        let bad = client
            .post(format!("{base}/api/tasks"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"title": "", "prompt": ""}))
            .send()
            .await?;
        assert_eq!(bad.status(), 400);
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn configured_token_is_used_verbatim() -> Result<(), Box<dyn std::error::Error>> {
        let state = TestState::new();
        let config = LocalServerConfig::loopback().with_token("s3cret-token");
        let server = LocalServer::start(config, state).await?;
        assert_eq!(server.token(), "s3cret-token");
        let base = format!("http://{}", server.addr());
        let client = reqwest::Client::new();
        let wrong = client
            .get(format!("{base}/api/tasks"))
            .bearer_auth("s3cret")
            .send()
            .await?;
        assert_eq!(wrong.status(), 401, "前缀相同的短 token 不能放行");
        let ok = client
            .get(format!("{base}/api/tasks"))
            .bearer_auth("s3cret-token")
            .send()
            .await?;
        assert_eq!(ok.status(), 200);
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn websocket_pushes_connected_event() -> Result<(), Box<dyn std::error::Error>> {
        let (state, server) = start_test_server().await?;
        let addr = server.addr();
        let mut stream = TcpStream::connect(addr).await?;
        // 不带 token 的 WS 握手必须被拒。
        let unauthenticated = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(unauthenticated.as_bytes()).await?;
        let response = read_handshake(&mut stream).await?;
        assert!(
            response.contains("401"),
            "无 token 的 WS 握手必须 401：{response}"
        );
        drop(stream);

        // `?token=` 查询参数：浏览器 WebSocket 构造器没法加请求头。
        let mut stream = TcpStream::connect(addr).await?;
        let request = format!(
            "GET /ws?token={} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            server.token()
        );
        stream.write_all(request.as_bytes()).await?;
        let response = read_handshake(&mut stream).await?;
        assert!(response.contains("101"), "握手失败：{response}");

        let first = read_text_frame(&mut stream).await?;
        let event: serde_json::Value = serde_json::from_str(&first)?;
        assert_eq!(event["kind"], "connected");
        assert_eq!(event["plugin"], agents_protocol::PLUGIN_ID);

        // 广播一条事件：连接应当收到。
        let task = state.submit_task(SubmitTaskRequest {
            title: "推送".to_string(),
            prompt: "跑".to_string(),
            agent: None,
        })?;
        let second =
            tokio::time::timeout(Duration::from_secs(5), read_text_frame(&mut stream)).await??;
        let event: serde_json::Value = serde_json::from_str(&second)?;
        assert_eq!(event["kind"], "task_submitted");
        assert_eq!(event["id"], task.id);

        drop(stream);
        server.shutdown().await?;
        Ok(())
    }

    async fn read_handshake(stream: &mut TcpStream) -> Result<String, Box<dyn std::error::Error>> {
        let mut buffer = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream.read_exact(&mut byte).await?;
            buffer.push(byte[0]);
            if buffer.ends_with(b"\r\n\r\n") {
                break;
            }
            if buffer.len() > 16 * 1024 {
                return Err("握手响应过长".into());
            }
        }
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }

    async fn read_text_frame(stream: &mut TcpStream) -> Result<String, Box<dyn std::error::Error>> {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await?;
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let mut length = (head[1] & 0x7f) as usize;
        if length == 126 {
            let mut extended = [0u8; 2];
            stream.read_exact(&mut extended).await?;
            length = u16::from_be_bytes(extended) as usize;
        } else if length == 127 {
            let mut extended = [0u8; 8];
            stream.read_exact(&mut extended).await?;
            length = u64::from_be_bytes(extended) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).await?;
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        if opcode != 1 {
            return Err(format!("期望文本帧，收到 opcode {opcode}").into());
        }
        Ok(String::from_utf8(payload)?)
    }

    #[tokio::test]
    async fn shutdown_is_idempotent_and_releases_port() -> Result<(), Box<dyn std::error::Error>> {
        let (_state, server) = start_test_server().await?;
        let addr = server.addr();
        server.shutdown().await?;
        server.shutdown().await?;
        // 端口必须能重新绑定。
        assert!(port_released(addr).await, "端口 {addr} 未释放");
        Ok(())
    }

    #[tokio::test]
    async fn drop_without_shutdown_releases_port() -> Result<(), Box<dyn std::error::Error>> {
        let (_state, server) = start_test_server().await?;
        let addr = server.addr();
        drop(server);
        // Drop 会 abort 服务任务；给调度器一点时间收尾。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(port_released(addr).await, "Drop 后端口 {addr} 未释放");
        Ok(())
    }

    #[test]
    fn bind_scope_maps_to_ips() {
        assert_eq!(BindScope::Loopback.ip().to_string(), "127.0.0.1");
        assert_eq!(BindScope::Lan.ip().to_string(), "0.0.0.0");
        assert_eq!(BindScope::default(), BindScope::Loopback);
    }
}
