//! 本地桥接服务（`agents-mcp` / `agents-cli` 的契约）与后台任务表。
//!
//! 桥接是**独立于宿主管道**的一条 TCP NDJSON 通道：伴生二进制读
//! `$MELODY_CONFIG_DIR/bridge.json` 拿到端口，连 `127.0.0.1` 后逐行收发
//! [`BridgeFrame`]。本地 HTTP 服务（`/api/tasks`）复用同一张任务表：两个入口
//! 提交的任务共享 id、进度与终态。
//!
//! 关键约束：
//!
//! - 任务表上限 64：超出时**拒绝并回 Failed**，不是静默排队；
//! - `submit_task` 优先采用客户端给的 `task_id`（MCP 客户端靠它在第一条进度帧
//!   上把事件配回来）；
//! - 进度 ≤ 1 条/秒（工具调用/阶段变化才推），避免把连接刷爆；
//! - 所有帧都带 `request_id`；
//! - 连接断开不影响任务；任务结束帧写不出去只会让写线程退出。

use std::collections::BTreeMap;
use std::io::BufReader;
// `write_all` 只在 unix 分支里用（Windows 走 `std::fs::write`）。
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use agents_acp::{
    AcpClient, AuthorizedDirs, PermissionPolicy, PromptPart, SessionConfig, SessionEvent,
};
use agents_db::{Session, Workspace};
use agents_protocol::{
    BridgeEndpoint, BridgeFrame, FrameReader, FrameWriter, BRIDGE_BIND_ADDR,
    BRIDGE_PROTOCOL_VERSION,
};
use agents_runtime::server::{
    LocalServer, LocalServerConfig, ServerEvent, ServerState, ServerTask, SubmitTaskRequest,
};
use agents_runtime::{RuntimeError, RuntimeResult};
use agents_ui::ViewUpdate;
use tokio::sync::broadcast;

/// 访问 token 的环境变量名（Docker / headless 部署传入）。
pub const SERVER_TOKEN_ENV: &str = "AGENTS_SERVER_TOKEN";

/// 当前本地服务的绑定地址标签（通知 / 日志用）。
pub fn local_server_bind_label() -> &'static str {
    if std::env::var(SERVER_BIND_ENV)
        .map(|value| value.trim().eq_ignore_ascii_case("lan"))
        .unwrap_or(false)
    {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    }
}

/// 绑定范围的环境变量名（`lan` = 绑 `0.0.0.0`，其余一律回环）。
///
/// 默认只绑回环是安全默认值；容器里要让端口映射生效必须显式声明 `lan`，
/// 这时访问仍然需要 Bearer token。
pub const SERVER_BIND_ENV: &str = "AGENTS_SERVER_BIND";

use crate::bus::{Msg, ReloadWhat, Services};
use crate::settings::Settings;

/// 任务表上限。
pub const MAX_TASKS: usize = 64;
/// 进度最短间隔。
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// 任务终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// 执行中。
    Running,
    /// 已完成。
    Completed,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl TaskState {
    /// 稳定字符串（HTTP 接口与 `ServerTask.status` 用）。
    pub fn id(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一条任务记录。
struct TaskRecord {
    id: String,
    title: String,
    state: TaskState,
    percent: u8,
    message: String,
    request_id: Option<u64>,
    session_id: Option<String>,
    cancel: Arc<AtomicBool>,
    client: Arc<Mutex<Option<AcpClient>>>,
    sinks: Vec<std::sync::mpsc::SyncSender<BridgeFrame>>,
    created_at_ms: i64,
    /// 嵌套深度（0 = 用户直接发起；父任务链每层 +1）。
    depth: u8,
}

impl TaskRecord {
    fn summary(&self) -> ServerTask {
        ServerTask {
            id: self.id.clone(),
            title: self.title.clone(),
            status: self.state.id().to_string(),
            created_at_ms: self.created_at_ms,
        }
    }

    fn terminal_frame(&self, request_id: Option<u64>) -> Option<BridgeFrame> {
        match self.state {
            TaskState::Running => None,
            TaskState::Completed => Some(BridgeFrame::Completed {
                task_id: self.id.clone(),
                request_id,
                summary: Some(self.message.clone()),
                session_id: self.session_id.clone(),
            }),
            TaskState::Failed => Some(BridgeFrame::Failed {
                task_id: self.id.clone(),
                request_id,
                error: self.message.clone(),
            }),
            TaskState::Cancelled => Some(BridgeFrame::Completed {
                task_id: self.id.clone(),
                request_id,
                summary: Some("任务已取消".to_string()),
                session_id: self.session_id.clone(),
            }),
        }
    }
}

/// 任务表内核（可克隆：克隆体共享同一张表与同一个事件广播）。
#[derive(Clone)]
struct TaskCore {
    services: Services,
    tasks: Arc<Mutex<BTreeMap<String, TaskRecord>>>,
    events: broadcast::Sender<ServerEvent>,
}

impl TaskCore {
    fn now() -> i64 {
        agents_db::now_ms()
    }

    fn send(sinks: &[std::sync::mpsc::SyncSender<BridgeFrame>], frame: &BridgeFrame) {
        for sink in sinks {
            // 队列满时丢弃这一帧（进度会被下一帧覆盖），绝不阻塞任务线程。
            let _ = sink.try_send(frame.clone());
        }
    }

    /// 提交任务：登记 + 起后台任务。`task_id` 为空时由 daemon 生成。
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self,
        requested_id: Option<String>,
        prompt: String,
        agent: Option<String>,
        workspace: Option<String>,
        model: Option<String>,
        request_id: Option<u64>,
        sink: Option<std::sync::mpsc::SyncSender<BridgeFrame>>,
        parent_task_id: Option<String>,
    ) -> Result<String, String> {
        if prompt.trim().is_empty() {
            return Err("任务提示词不能为空".to_string());
        }
        let task_id = match requested_id {
            Some(id) if !id.trim().is_empty() => {
                let trimmed = id.trim().to_string();
                if trimmed.len() > 128
                    || !trimmed
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
                {
                    return Err(format!("非法的 task_id：`{trimmed}`"));
                }
                trimmed
            }
            _ => format!("mcp-{}-{}", std::process::id(), self.sequence_id()),
        };
        let mut sinks = Vec::new();
        if let Some(sink) = sink {
            sinks.push(sink);
        }
        let title = task_title(&prompt);
        {
            let mut tasks = self
                .tasks
                .lock()
                .map_err(|_| "任务表锁已损坏".to_string())?;
            if tasks.len() >= MAX_TASKS {
                // 先淘汰最老的终态任务（保留最近的结果一段时间），仍然没有
                // 空位就拒绝——绝不静默排队。
                let oldest_finished = tasks
                    .values()
                    .filter(|record| record.state != TaskState::Running)
                    .min_by_key(|record| record.created_at_ms)
                    .map(|record| record.id.clone());
                if let Some(id) = oldest_finished {
                    tasks.remove(&id);
                }
            }
            if tasks.len() >= MAX_TASKS {
                return Err(format!(
                    "任务表已满（上限 {MAX_TASKS}）：请等待现有任务结束后再提交"
                ));
            }
            if tasks.contains_key(&task_id) {
                return Err(format!("task_id `{task_id}` 已存在"));
            }
            // 深度 = 父任务深度 + 1；找不到父任务时按 0（调用方可能引用了
            // 一个已经过期/被淘汰的任务 id，不该因此拒绝它）。
            let depth = parent_task_id
                .as_deref()
                .and_then(|parent| {
                    tasks
                        .get(parent)
                        .map(|record| record.depth.saturating_add(1))
                })
                .unwrap_or(0);
            let limit = self.services.max_delegation_depth();
            if depth > limit {
                return Err(format!(
                    "委托深度超限（第 {depth} 层，设置「最大委托深度」为 {limit} 层）：请把任务拆小，或调高该设置"
                ));
            }
            tasks.insert(
                task_id.clone(),
                TaskRecord {
                    id: task_id.clone(),
                    title: title.clone(),
                    state: TaskState::Running,
                    percent: 0,
                    message: "已受理".to_string(),
                    request_id,
                    session_id: None,
                    cancel: Arc::new(AtomicBool::new(false)),
                    client: Arc::new(Mutex::new(None)),
                    sinks: sinks.clone(),
                    created_at_ms: Self::now(),
                    depth,
                },
            );
        }
        Self::send(
            &sinks,
            &BridgeFrame::Progress {
                task_id: task_id.clone(),
                request_id,
                percent: Some(0),
                message: Some("已受理".to_string()),
            },
        );
        let _ = self.events.send(ServerEvent::TaskSubmitted {
            id: task_id.clone(),
            title,
            at_ms: Self::now(),
        });

        let core = self.clone();
        let id = task_id.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    core.run(id, prompt, agent, workspace, model).await;
                });
                Ok(task_id)
            }
            Err(_) => Err("没有可用的异步运行时，无法启动任务".to_string()),
        }
    }

    fn sequence_id(&self) -> u64 {
        // 任务 id 的序号只需要进程内唯一；用纳秒时间戳避免再引入一个共享计数器。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        (nanos % 1_000_000) as u64
    }

    /// 任务执行体。
    async fn run(
        self,
        task_id: String,
        prompt: String,
        agent: Option<String>,
        workspace: Option<String>,
        model: Option<String>,
    ) {
        let services = self.services.clone();
        let outcome = self
            .run_inner(&task_id, &prompt, agent, workspace, model)
            .await;
        let cancelled = self.is_cancelled(&task_id);
        let (state, message) = match outcome {
            Ok((summary, session_id)) => {
                self.set_session(&task_id, session_id);
                if cancelled {
                    (TaskState::Cancelled, "任务已取消".to_string())
                } else {
                    (TaskState::Completed, summary)
                }
            }
            Err(error) => (TaskState::Failed, error),
        };
        let (sinks, request_id, session_id) = {
            let mut tasks = match self.tasks.lock() {
                Ok(tasks) => tasks,
                Err(_) => return,
            };
            let Some(record) = tasks.get_mut(&task_id) else {
                return;
            };
            record.state = state;
            record.message = message.clone();
            record.percent = 100;
            (
                record.sinks.clone(),
                record.request_id,
                record.session_id.clone(),
            )
        };
        match state {
            TaskState::Failed => Self::send(
                &sinks,
                &BridgeFrame::Failed {
                    task_id: task_id.clone(),
                    request_id,
                    error: message.clone(),
                },
            ),
            _ => Self::send(
                &sinks,
                &BridgeFrame::Completed {
                    task_id: task_id.clone(),
                    request_id,
                    summary: Some(message.clone()),
                    session_id,
                },
            ),
        }
        let _ = self.events.send(ServerEvent::TaskFinished {
            id: task_id.clone(),
            status: state.id().to_string(),
            at_ms: Self::now(),
        });
        let _ = services
            .send(Msg::TaskFinished {
                task_id: task_id.clone(),
                success: matches!(state, TaskState::Completed),
                message,
            })
            .await;
    }

    fn is_cancelled(&self, task_id: &str) -> bool {
        self.tasks
            .lock()
            .ok()
            .and_then(|tasks| {
                tasks
                    .get(task_id)
                    .map(|record| record.cancel.load(Ordering::SeqCst))
            })
            .unwrap_or(false)
    }

    fn set_session(&self, task_id: &str, session_id: String) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(record) = tasks.get_mut(task_id) {
                record.session_id = Some(session_id);
            }
        }
    }

    fn push_progress(&self, task_id: &str, percent: u8, message: String) {
        let (sinks, request_id, changed) = {
            let Ok(mut tasks) = self.tasks.lock() else {
                return;
            };
            let Some(record) = tasks.get_mut(task_id) else {
                return;
            };
            let changed = percent != record.percent || message != record.message;
            record.percent = percent;
            record.message = message.clone();
            (record.sinks.clone(), record.request_id, changed)
        };
        if !changed {
            return;
        }
        Self::send(
            &sinks,
            &BridgeFrame::Progress {
                task_id: task_id.to_string(),
                request_id,
                percent: Some(percent),
                message: Some(message.clone()),
            },
        );
        let _ = self.events.send(ServerEvent::TaskProgress {
            id: task_id.to_string(),
            percent,
            message: Some(message),
            at_ms: Self::now(),
        });
    }

    async fn run_inner(
        &self,
        task_id: &str,
        prompt: &str,
        agent: Option<String>,
        workspace: Option<String>,
        model: Option<String>,
    ) -> Result<(String, String), String> {
        let services = &self.services;
        let root = match workspace {
            Some(path) => {
                crate::paths::Guard::new(&services.authorized_dirs()).resolve_dir(&path)?
            }
            None => {
                let repos = services.repos.clone();
                crate::blocking(move || {
                    repos
                        .workspaces
                        .list(0, 1)
                        .map_err(|error| error.to_string())
                })
                .await?
                .into_iter()
                .next()
                .map(|workspace| PathBuf::from(workspace.root_path))
                .or_else(|| services.authorized_dirs().into_iter().next())
                .ok_or_else(|| "没有可用的工作区：请先在插件里添加工作区".to_string())?
            }
        };
        if !root.is_dir() {
            return Err(format!("工作区目录不存在：{}", root.display()));
        }

        let agent = agent.unwrap_or_else(|| services.default_agent());
        let preset = services
            .registry
            .require(&agent)
            .map_err(|error| format!("Agent `{agent}` 不可用：{error}"))?
            .clone();
        let repos = services.repos.clone();
        let root_text = root.to_string_lossy().to_string();
        let existing = crate::blocking(move || {
            repos
                .workspaces
                .get_by_root_path(&root_text)
                .map_err(|error| error.to_string())
        })
        .await?;
        // 工作区可能还没被 UI 添加（例如 daemon 刚启动就收到委托）：补一条记录，
        // 否则 `sessions.workspace_id` 会撞外键。
        let workspace_row = match existing {
            Some(workspace) => workspace,
            None => {
                let name = root
                    .file_name()
                    .and_then(|value| value.to_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| root.to_string_lossy().to_string());
                let workspace = Workspace::new(name, root.to_string_lossy().to_string());
                let repos = services.repos.clone();
                let row = workspace.clone();
                crate::blocking(move || {
                    repos
                        .workspaces
                        .insert(&row)
                        .map_err(|error| error.to_string())
                })
                .await?;
                workspace
            }
        };
        let session = Session::new(workspace_row.id.clone(), &agent, task_title(prompt));
        let session_row = session.clone();
        let repos = services.repos.clone();
        crate::blocking(move || {
            repos
                .sessions
                .insert(&session_row)
                .map_err(|error| error.to_string())
        })
        .await?;
        // 会话一建好就登记到任务记录：`cancel_by_session`（关闭会话）才能
        // 找到正在跑的任务，而不是等任务结束后才可见。
        self.set_session(task_id, session.id.clone());
        let _ = services.reload(ReloadWhat::Sessions).await;
        let _ = services
            .update(ViewUpdate::MessageAppended {
                session_id: session.id.clone(),
                message: agents_ui::MessageVm {
                    id: agents_db::new_id(),
                    role: agents_ui::MessageRole::User,
                    author: "委托".to_string(),
                    time_label: crate::convert::format_time(agents_db::now_ms()),
                    content: prompt.to_string(),
                    ..agents_ui::MessageVm::default()
                },
            })
            .await;

        let mut config = SessionConfig::new(preset, &root)
            .with_authorized_dirs(AuthorizedDirs::new(services.authorized_dirs()))
            .with_config_dir(services.env.config_dir())
            .with_permission_policy(PermissionPolicy::AutoDeny)
            .with_session_isolation(false);
        if let Some(model) = model {
            config = config.with_model(model);
        }
        self.push_progress(task_id, 10, "正在启动 Agent".to_string());
        let (client, mut handle) = AcpClient::spawn(config)
            .await
            .map_err(|error| format!("启动 Agent 失败：{error}"))?;
        if self.is_cancelled(task_id) {
            let _ = client.cancel().await;
        }
        if let Some(slot) = self
            .tasks
            .lock()
            .ok()
            .and_then(|tasks| tasks.get(task_id).map(|record| Arc::clone(&record.client)))
        {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(client.clone());
            }
        }

        let content = Arc::new(Mutex::new(String::new()));
        let task_id_for_events = task_id.to_string();
        let core = self.clone();
        let content_for_task = Arc::clone(&content);
        let mut events = tokio::spawn(async move {
            let mut last = Instant::now();
            while let Some(event) = handle.events.recv().await {
                match event {
                    SessionEvent::ContentDelta { text, .. } => {
                        if let Ok(mut buffer) = content_for_task.lock() {
                            buffer.push_str(&text);
                        }
                        if last.elapsed() >= PROGRESS_INTERVAL {
                            core.push_progress(&task_id_for_events, 60, "正在生成内容".to_string());
                            last = Instant::now();
                        }
                    }
                    SessionEvent::ToolCall { tool_call } => {
                        if last.elapsed() >= PROGRESS_INTERVAL {
                            core.push_progress(
                                &task_id_for_events,
                                40,
                                format!("工具调用：{}", tool_call.title),
                            );
                            last = Instant::now();
                        }
                    }
                    SessionEvent::PermissionRequest { .. } => {
                        core.push_progress(
                            &task_id_for_events,
                            50,
                            "Agent 请求了权限（无人值守任务自动拒绝）".to_string(),
                        );
                    }
                    SessionEvent::TurnFinished { .. } => break,
                    _ => {}
                }
            }
        });

        self.push_progress(task_id, 20, "正在执行".to_string());
        let outcome = client
            .prompt(vec![PromptPart::text(prompt.to_string())])
            .await;
        // 与一次性执行器同理：事件通道可能不会自己关闭，最多再等 2 秒。
        match tokio::time::timeout(std::time::Duration::from_secs(2), &mut events).await {
            Ok(_) => {}
            Err(_) => events.abort(),
        }
        let _ = client.shutdown().await;
        let text = content
            .lock()
            .map(|buffer| buffer.clone())
            .unwrap_or_default();
        match outcome {
            Ok(response) => {
                self.push_progress(task_id, 95, "正在收尾".to_string());
                // 后台委托同样要计入 Token 统计（不能只有 UI 会话有账）。
                if let Some(usage) = response.usage {
                    let repos = self.services.repos.clone();
                    let sid = session.id.clone();
                    let workspace_id = session.workspace_id.clone();
                    let agent_id = agent.clone();
                    let model_name = session.model.clone();
                    let now = agents_db::now_ms();
                    let _ = crate::blocking(move || {
                        let mut row = agents_db::TokenUsage::new(now);
                        row.session_id = Some(sid);
                        row.workspace_id = Some(workspace_id);
                        row.agent_id = Some(agent_id);
                        row.model = model_name;
                        row.input_tokens = i64::try_from(usage.input_tokens).unwrap_or(i64::MAX);
                        row.output_tokens = i64::try_from(usage.output_tokens).unwrap_or(i64::MAX);
                        row.cache_read = i64::try_from(usage.cache_read_tokens).unwrap_or(i64::MAX);
                        row.cache_write =
                            i64::try_from(usage.cache_write_tokens).unwrap_or(i64::MAX);
                        repos.tokens.insert(&row).map_err(|error| error.to_string())
                    })
                    .await;
                }
                let summary = if text.trim().is_empty() {
                    "任务完成（Agent 未返回文本）".to_string()
                } else {
                    let chars: Vec<char> = text.chars().collect();
                    let start = chars.len().saturating_sub(200);
                    chars[start..].iter().collect()
                };
                Ok((summary, session.id))
            }
            Err(error) => Err(format!("Agent 执行失败：{error}")),
        }
    }

    /// 取消任务：置标记 + 通知 ACP；没有客户端时任务会在启动后自行取消。
    fn cancel(&self, task_id: &str) -> Result<(), String> {
        let (cancel, client, sinks, request_id, terminal, running) = {
            let tasks = self
                .tasks
                .lock()
                .map_err(|_| "任务表锁已损坏".to_string())?;
            let record = tasks
                .get(task_id)
                .ok_or_else(|| format!("任务 `{task_id}` 不存在"))?;
            (
                Arc::clone(&record.cancel),
                Arc::clone(&record.client),
                record.sinks.clone(),
                record.request_id,
                record.terminal_frame(record.request_id),
                record.state == TaskState::Running,
            )
        };
        if !running {
            // 已经结束的任务：把终态帧重发一遍，别让客户端等一个永远不来的
            // 「已取消」。
            if let Some(frame) = terminal {
                Self::send(&sinks, &frame);
            }
            return Ok(());
        }
        cancel.store(true, Ordering::SeqCst);
        if let Some(client) = client.lock().ok().and_then(|guard| guard.clone()) {
            let core = self.clone();
            let id = task_id.to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(error) = client.cancel().await {
                        eprintln!("melody.agents：取消任务 {id} 失败：{error}");
                    }
                    core.push_progress(&id, 99, "正在取消".to_string());
                });
            }
        }
        Self::send(
            &sinks,
            &BridgeFrame::Progress {
                task_id: task_id.to_string(),
                request_id,
                percent: Some(99),
                message: Some("正在取消".to_string()),
            },
        );
        Ok(())
    }

    fn query(&self, task_id: &str, request_id: u64) -> BridgeFrame {
        let tasks = match self.tasks.lock() {
            Ok(tasks) => tasks,
            Err(_) => {
                return BridgeFrame::Failed {
                    task_id: task_id.to_string(),
                    request_id: Some(request_id),
                    error: "任务表锁已损坏".to_string(),
                };
            }
        };
        let Some(record) = tasks.get(task_id) else {
            return BridgeFrame::Failed {
                task_id: task_id.to_string(),
                request_id: Some(request_id),
                error: format!("任务 `{task_id}` 不存在"),
            };
        };
        if let Some(terminal) = record.terminal_frame(Some(request_id)) {
            return terminal;
        }
        BridgeFrame::Progress {
            task_id: task_id.to_string(),
            request_id: Some(request_id),
            percent: Some(record.percent),
            message: Some(record.message.clone()),
        }
    }

    fn query_all(&self, request_id: u64) -> Vec<BridgeFrame> {
        self.tasks
            .lock()
            .map(|tasks| {
                tasks
                    .values()
                    // 「全部任务」只回活动任务；终态任务用带 task_id 的精确查询。
                    .filter(|record| record.state == TaskState::Running)
                    .map(|record| BridgeFrame::Progress {
                        task_id: record.id.clone(),
                        request_id: Some(request_id),
                        percent: Some(record.percent),
                        message: Some(record.message.clone()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// 后台任务表 + 本地服务。
pub struct TaskService {
    core: TaskCore,
    server: tokio::sync::Mutex<Option<LocalServer>>,
    next_id: AtomicU64,
    /// 构造时捕获的运行时句柄：桥接连接线程要用它去跑异步的 `steer`。
    runtime: Option<tokio::runtime::Handle>,
}

impl TaskService {
    /// 新建（任务表为空）。
    pub fn new(services: Services) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            core: TaskCore {
                services,
                tasks: Arc::new(Mutex::new(BTreeMap::new())),
                events,
            },
            server: tokio::sync::Mutex::new(None),
            next_id: AtomicU64::new(1),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    /// 当前任务快照。
    pub fn snapshot(&self) -> Vec<ServerTask> {
        self.core
            .tasks
            .lock()
            .map(|tasks| tasks.values().map(TaskRecord::summary).collect())
            .unwrap_or_default()
    }

    /// 提交任务（桥接与本地服务共用）。
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        requested_id: Option<String>,
        prompt: String,
        agent: Option<String>,
        workspace: Option<String>,
        model: Option<String>,
        request_id: Option<u64>,
        sink: Option<std::sync::mpsc::SyncSender<BridgeFrame>>,
        parent_task_id: Option<String>,
    ) -> Result<String, String> {
        let _ = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.core.submit(
            requested_id,
            prompt,
            agent,
            workspace,
            model,
            request_id,
            sink,
            parent_task_id,
        )
    }

    /// 取消任务。
    pub fn cancel(&self, task_id: &str) -> Result<(), String> {
        self.core.cancel(task_id)
    }

    /// 取消某个会话关联的任务。
    pub async fn cancel_by_session(&self, session_id: &str) {
        let ids: Vec<String> = self
            .core
            .tasks
            .lock()
            .map(|tasks| {
                tasks
                    .values()
                    .filter(|record| record.session_id.as_deref() == Some(session_id))
                    .map(|record| record.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let _ = self.core.cancel(&id);
        }
    }

    /// 把一个委托任务挂进同一张任务表（不启动第二份执行体）。
    ///
    /// 委托自己有执行循环，这里只共享「id / 取消标记 / ACP 客户端槽位」：
    /// 桥接客户端的 `query_status` 能看到它，`cancel_task` 能取消它。
    pub fn track_delegation(
        &self,
        task_id: &str,
        prompt: &str,
        cancel: Arc<AtomicBool>,
        client: Arc<Mutex<Option<AcpClient>>>,
    ) -> Result<(), String> {
        let mut tasks = self
            .core
            .tasks
            .lock()
            .map_err(|_| "任务表锁已损坏".to_string())?;
        if tasks.contains_key(task_id) {
            return Err(format!("task_id `{task_id}` 已存在"));
        }
        if tasks.len() >= MAX_TASKS {
            let oldest_finished = tasks
                .values()
                .filter(|record| record.state != TaskState::Running)
                .min_by_key(|record| record.created_at_ms)
                .map(|record| record.id.clone());
            match oldest_finished {
                Some(id) => {
                    tasks.remove(&id);
                }
                None => {
                    return Err(format!(
                        "任务表已满（上限 {MAX_TASKS}）：请等待现有任务结束后再提交"
                    ));
                }
            }
        }
        tasks.insert(
            task_id.to_string(),
            TaskRecord {
                id: task_id.to_string(),
                title: task_title(prompt),
                state: TaskState::Running,
                percent: 0,
                message: "已受理（委托）".to_string(),
                request_id: None,
                session_id: None,
                cancel,
                client,
                sinks: Vec::new(),
                created_at_ms: TaskCore::now(),
                // UI 直发的委托没有父任务，深度恒为 0。
                depth: 0,
            },
        );
        Ok(())
    }

    /// 委托执行体上报进度（与桥接任务的进度帧共用同一条通路）。
    pub fn report_progress(&self, task_id: &str, percent: u8, message: &str) {
        self.core
            .push_progress(task_id, percent, message.to_string());
    }

    /// 委托执行体写终态：让桥接客户端看到 `completed` / `failed`，而不是
    /// 一条永远停在 running 的记录。
    pub fn finish_external(&self, task_id: &str, success: bool, message: &str) {
        let (sinks, terminal) = {
            let Ok(mut tasks) = self.core.tasks.lock() else {
                return;
            };
            let Some(record) = tasks.get_mut(task_id) else {
                return;
            };
            record.state = if success {
                TaskState::Completed
            } else {
                TaskState::Failed
            };
            record.message = message.to_string();
            record.percent = 100;
            (
                record.sinks.clone(),
                record.terminal_frame(record.request_id),
            )
        };
        if let Some(frame) = terminal {
            TaskCore::send(&sinks, &frame);
        }
        let _ = self.core.events.send(ServerEvent::TaskFinished {
            id: task_id.to_string(),
            status: if success { "completed" } else { "failed" }.to_string(),
            at_ms: TaskCore::now(),
        });
    }

    /// 给运行中的任务追加一段指令。
    ///
    /// `steer` 是异步的，但桥接连接的读循环在独立线程上；这里借用构造时捕获的
    /// 运行时句柄把动作扔回去，读循环本身不阻塞。
    pub fn steer(
        &self,
        task_id: &str,
        request_id: u64,
        text: &str,
        sink: &std::sync::mpsc::SyncSender<BridgeFrame>,
    ) {
        if text.trim().is_empty() {
            let _ = sink.try_send(BridgeFrame::Failed {
                task_id: task_id.to_string(),
                request_id: Some(request_id),
                error: "插话内容不能为空".to_string(),
            });
            return;
        }
        let (client, percent, message, running) = {
            let Ok(tasks) = self.core.tasks.lock() else {
                let _ = sink.try_send(BridgeFrame::Failed {
                    task_id: task_id.to_string(),
                    request_id: Some(request_id),
                    error: "任务表锁已损坏".to_string(),
                });
                return;
            };
            let Some(record) = tasks.get(task_id) else {
                let _ = sink.try_send(BridgeFrame::Failed {
                    task_id: task_id.to_string(),
                    request_id: Some(request_id),
                    error: format!("任务 `{task_id}` 不存在"),
                });
                return;
            };
            let client = record.client.lock().ok().and_then(|guard| guard.clone());
            (
                client,
                record.percent,
                record.message.clone(),
                record.state == TaskState::Running,
            )
        };
        if !running {
            let _ = sink.try_send(BridgeFrame::Failed {
                task_id: task_id.to_string(),
                request_id: Some(request_id),
                error: format!("任务 `{task_id}` 已结束，无法插话"),
            });
            return;
        }
        let Some(client) = client else {
            let _ = sink.try_send(BridgeFrame::Failed {
                task_id: task_id.to_string(),
                request_id: Some(request_id),
                error: format!("任务 `{task_id}` 还没有启动 Agent，无法插话"),
            });
            return;
        };
        let Some(runtime) = self.runtime.clone() else {
            let _ = sink.try_send(BridgeFrame::Failed {
                task_id: task_id.to_string(),
                request_id: Some(request_id),
                error: "没有可用的异步运行时，无法插话".to_string(),
            });
            return;
        };
        let task = task_id.to_string();
        let text = text.to_string();
        let sink = sink.clone();
        let core = self.core.clone();
        runtime.spawn(async move {
            let result = client.steer(text).await;
            match result {
                Ok(agents_acp::SteerOutcome::Delivered { .. }) => {
                    core.push_progress(&task, percent, "插话已送达当前回合".to_string());
                    let _ = sink.try_send(BridgeFrame::Progress {
                        task_id: task,
                        request_id: Some(request_id),
                        percent: Some(percent),
                        message: Some("插话已送达当前回合".to_string()),
                    });
                }
                Ok(agents_acp::SteerOutcome::Queued { position }) => {
                    let note = format!("当前回合结束后发送（队列第 {position} 位）");
                    core.push_progress(&task, percent, note.clone());
                    let _ = sink.try_send(BridgeFrame::Progress {
                        task_id: task,
                        request_id: Some(request_id),
                        percent: Some(percent),
                        message: Some(note),
                    });
                }
                Ok(agents_acp::SteerOutcome::NotRunning) => {
                    let _ = sink.try_send(BridgeFrame::Failed {
                        task_id: task,
                        request_id: Some(request_id),
                        error: format!("任务没有运行中的回合（最近回执：{message}）"),
                    });
                }
                Err(error) => {
                    let _ = sink.try_send(BridgeFrame::Failed {
                        task_id: task,
                        request_id: Some(request_id),
                        error: format!("插话失败：{error}"),
                    });
                }
            }
        });
    }

    /// 查询一个任务。
    pub fn query(&self, task_id: &str, request_id: u64) -> BridgeFrame {
        self.core.query(task_id, request_id)
    }

    /// 全部活动任务各一条进度摘要。
    pub fn query_all(&self, request_id: u64) -> Vec<BridgeFrame> {
        self.core.query_all(request_id)
    }

    /// 按设置启动 / 关闭本地 HTTP 服务。
    pub async fn apply_local_server(&self, settings: &Settings) -> Result<Option<u16>, String> {
        let mut guard = self.server.lock().await;
        if !settings.enable_local_server() {
            if let Some(server) = guard.take() {
                server
                    .shutdown()
                    .await
                    .map_err(|error| format!("关闭本地服务失败：{error}"))?;
            }
            return Ok(None);
        }
        let port = settings.local_server_port();
        if let Some(server) = guard.as_ref() {
            if server.port() == port {
                return Ok(Some(port));
            }
        }
        if let Some(server) = guard.take() {
            let _ = server.shutdown().await;
        }
        let state: Arc<dyn ServerState> = Arc::new(TaskServerState {
            core: self.core.clone(),
        });
        // Token 来自环境变量（Docker / headless 部署用），没有就每次启动随机生成。
        // 生成的那个会通过 `local_server_token()` 交给设置页展示，方便用户复制。
        let token = std::env::var(SERVER_TOKEN_ENV).unwrap_or_default();
        let mut config = LocalServerConfig::loopback()
            .with_port(port)
            .with_token(token);
        // 只有显式声明 `lan` 才绑 0.0.0.0；拼错 / 缺失一律回环（fail closed）。
        if std::env::var(SERVER_BIND_ENV)
            .map(|value| value.trim().eq_ignore_ascii_case("lan"))
            .unwrap_or(false)
        {
            config = config.with_lan();
        }
        let server = LocalServer::start(config, state)
            .await
            .map_err(|error| format!("启动本地服务失败：{error}"))?;
        let actual = server.port();
        *guard = Some(server);
        Ok(Some(actual))
    }

    /// 当前本地服务的访问 token（服务未启动时为 `None`）。
    ///
    /// 只给设置页 / 日志用：调用方负责不把它写进任何可被外部读到的位置。
    pub async fn local_server_token(&self) -> Option<String> {
        self.server
            .lock()
            .await
            .as_ref()
            .map(|server| server.token().to_string())
    }

    /// 事件广播订阅。
    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.core.events.subscribe()
    }

    /// 停止本地 HTTP 服务（停机路径，幂等）。
    pub async fn shutdown_server(&self) {
        let mut guard = self.server.lock().await;
        if let Some(server) = guard.take() {
            if let Err(error) = server.shutdown().await {
                eprintln!("melody.agents：关闭本地服务失败：{error}");
            }
        }
    }
}

/// 本地 HTTP 服务的 `ServerState` 实现：提交走同一条委托路径。
struct TaskServerState {
    core: TaskCore,
}

impl ServerState for TaskServerState {
    fn tasks(&self) -> Vec<ServerTask> {
        self.core
            .tasks
            .lock()
            .map(|tasks| tasks.values().map(TaskRecord::summary).collect())
            .unwrap_or_default()
    }

    fn submit_task(&self, request: SubmitTaskRequest) -> RuntimeResult<ServerTask> {
        let title = task_title(&request.prompt);
        let id = self
            .core
            .submit(
                None,
                request.prompt,
                request.agent,
                None,
                None,
                None,
                None,
                // 本地 HTTP `/api/tasks` 没有嵌套委托语义，深度按 0。
                None,
            )
            .map_err(RuntimeError::Server)?;
        Ok(ServerTask {
            id,
            title,
            status: TaskState::Running.id().to_string(),
            created_at_ms: TaskCore::now(),
        })
    }

    fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.core.events.subscribe()
    }
}

fn task_title(prompt: &str) -> String {
    let first = prompt.lines().next().unwrap_or_default().trim();
    crate::convert::truncate_chars(
        if first.is_empty() {
            "后台任务"
        } else {
            first
        },
        40,
    )
}

// ═══════════════════════════════════════════════════════════════════════════
// 桥接监听
// ═══════════════════════════════════════════════════════════════════════════

/// 一条活动连接的登记表：停机时主动 `shutdown`，让阻塞读线程立刻退出。
type ConnectionTable = Arc<Mutex<std::collections::HashMap<u64, std::net::TcpStream>>>;

/// 桥接监听句柄。
pub struct BridgeHandle {
    /// 实际端口。
    pub port: u16,
    shutdown: tokio::sync::watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
    endpoint_path: PathBuf,
    connections: ConnectionTable,
}

impl BridgeHandle {
    /// 关停监听、断开活动连接并删除端口文件。
    ///
    /// 必须主动断开连接：每条连接由一个 `spawn_blocking` 线程阻塞读着，
    /// 只停 accept 循环的话，这些线程会让 Tokio 运行时退出时一直等下去。
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        {
            let table = match self.connections.lock() {
                Ok(table) => table,
                Err(_) => return,
            };
            for stream in table.values() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        let _ = self.join.await;
        if let Err(error) = std::fs::remove_file(&self.endpoint_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "melody.agents：删除桥接端口文件失败（{}）：{error}",
                    self.endpoint_path.display()
                );
            }
        }
    }
}

/// 启动桥接监听并写 `bridge.json`（unix 权限 0600）。
pub async fn start(services: &Services, tasks: Arc<TaskService>) -> Result<BridgeHandle, String> {
    let listener = tokio::net::TcpListener::bind((BRIDGE_BIND_ADDR, 0))
        .await
        .map_err(|error| format!("绑定本地桥接端口失败：{error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("读取桥接端口失败：{error}"))?
        .port();
    let endpoint_path = services.env.bridge_path();
    write_endpoint(&endpoint_path, port)?;

    let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let connections: ConnectionTable = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let connections_for_loop = Arc::clone(&connections);
    let join = tokio::spawn(async move {
        let mut next_connection: u64 = 1;
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let task_core = Arc::clone(&tasks);
                            match stream.into_std() {
                                Ok(std_stream) => {
                                    // 关键：tokio 的 socket 是 **非阻塞** 的，转成
                                    // std 之后必须切回阻塞模式，否则 `read_line`
                                    // 会一直返回 `WouldBlock`（EAGAIN），连接看起来
                                    // 像「永远没有数据」，帧全部解码失败。
                                    if let Err(error) = std_stream.set_nonblocking(false) {
                                        eprintln!(
                                            "melody.agents：桥接连接切回阻塞模式失败：{error}"
                                        );
                                        continue;
                                    }
                                    let id = next_connection;
                                    next_connection = next_connection.wrapping_add(1);
                                    if let (Ok(control), Ok(mut table)) =
                                        (std_stream.try_clone(), connections_for_loop.lock())
                                    {
                                        table.insert(id, control);
                                    }
                                    let table = Arc::clone(&connections_for_loop);
                                    tokio::task::spawn_blocking(move || {
                                        handle_connection(std_stream, task_core);
                                        if let Ok(mut table) = table.lock() {
                                            table.remove(&id);
                                        }
                                    });
                                }
                                Err(error) => {
                                    eprintln!("melody.agents：桥接连接转换失败：{error}");
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!("melody.agents：桥接 accept 失败：{error}");
                        }
                    }
                }
            }
        }
        eprintln!("melody.agents：桥接监听已停止");
    });

    Ok(BridgeHandle {
        port,
        shutdown,
        join,
        endpoint_path,
        connections,
    })
}

fn write_endpoint(path: &Path, port: u16) -> Result<(), String> {
    let endpoint = BridgeEndpoint::new(port, std::process::id());
    let json = endpoint
        .to_json()
        .map_err(|error| format!("序列化桥接端口文件失败：{error}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建配置目录失败：{error}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("写入桥接端口文件失败：{error}"))?;
        file.write_all(json.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|error| format!("写入桥接端口文件失败：{error}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{json}\n"))
            .map_err(|error| format!("写入桥接端口文件失败：{error}"))?;
    }
    Ok(())
}

fn handle_connection(stream: std::net::TcpStream, tasks: Arc<TaskService>) {
    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let (sink, rx) = std::sync::mpsc::sync_channel::<BridgeFrame>(256);
    let writer = std::thread::spawn(move || writer_loop(write_stream, rx));

    let reader = BufReader::new(stream);
    let mut frames = FrameReader::new(reader);
    loop {
        match frames.read_bridge_frame() {
            Ok(Some(frame)) => handle_frame(frame, &tasks, &sink),
            Ok(None) => break,
            Err(error) => {
                // 一行脏 JSON 不影响后续帧：协议层已经消费到行尾。
                eprintln!("melody.agents：桥接帧解码失败（继续读下一行）：{error}");
            }
        }
    }
    drop(sink);
    let _ = writer.join();
}

fn writer_loop(stream: std::net::TcpStream, rx: std::sync::mpsc::Receiver<BridgeFrame>) {
    let mut writer = FrameWriter::new(stream);
    for frame in rx {
        if writer.write_bridge(&frame).is_err() {
            break;
        }
    }
}

fn handle_frame(
    frame: BridgeFrame,
    tasks: &Arc<TaskService>,
    sink: &std::sync::mpsc::SyncSender<BridgeFrame>,
) {
    match frame {
        BridgeFrame::SubmitTask {
            request_id,
            task_id,
            prompt,
            agent,
            workspace,
            model,
            parent_task_id,
        } => {
            let fallback_id = task_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| format!("rejected-{request_id}"));
            match tasks.submit(
                task_id,
                prompt,
                agent,
                workspace,
                model,
                Some(request_id),
                Some(sink.clone()),
                parent_task_id,
            ) {
                Ok(_) => {}
                Err(error) => {
                    let _ = sink.try_send(BridgeFrame::Failed {
                        task_id: fallback_id,
                        request_id: Some(request_id),
                        error,
                    });
                }
            }
        }
        BridgeFrame::QueryStatus {
            request_id,
            task_id,
        } => match task_id {
            Some(id) => {
                let _ = sink.try_send(tasks.query(&id, request_id));
            }
            None => {
                for frame in tasks.query_all(request_id) {
                    let _ = sink.try_send(frame);
                }
            }
        },
        BridgeFrame::CancelTask {
            request_id,
            task_id,
        } => {
            if let Err(error) = tasks.cancel(&task_id) {
                let _ = sink.try_send(BridgeFrame::Failed {
                    task_id,
                    request_id: Some(request_id),
                    error,
                });
            }
        }
        BridgeFrame::SteerTask {
            request_id,
            task_id,
            text,
        } => {
            // 找任务 → 插话 → 回该任务的 Progress 或 Failed（都在 `steer` 里）。
            tasks.steer(&task_id, request_id, &text, sink);
        }
        BridgeFrame::Progress { .. }
        | BridgeFrame::Completed { .. }
        | BridgeFrame::Failed { .. }
        | BridgeFrame::Unknown { .. } => {
            // 客户端不该发事件帧；忽略并记 stderr，别让一条脏帧断开连接。
            eprintln!("melody.agents：桥接客户端发来了非请求帧，已忽略");
        }
    }
}

/// 安装任务表到 [`Services`]。
pub fn install(services: &Services) -> Result<Arc<TaskService>, String> {
    let tasks = Arc::new(TaskService::new(services.clone()));
    if let Ok(mut slot) = services.tasks.write() {
        *slot = Some(Arc::clone(&tasks));
    }
    Ok(tasks)
}

/// 桥接协议版本（日志与测试用）。
pub const PROTOCOL: u32 = BRIDGE_PROTOCOL_VERSION;

// 让编译器守住「任务表上限」这个常量被真正使用。
const _: () = assert!(MAX_TASKS > 0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_titles_are_single_line_and_bounded() {
        let title = task_title("第一行\n第二行");
        assert_eq!(title, "第一行");
        let long = task_title(&"字".repeat(100));
        assert!(long.chars().count() <= 41);
    }

    #[test]
    fn task_state_ids_are_stable() {
        assert_eq!(TaskState::Running.id(), "running");
        assert_eq!(TaskState::Cancelled.id(), "cancelled");
    }

    #[tokio::test]
    async fn submit_rejects_tasks_beyond_the_delegation_depth_limit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rig = crate::test_support::TestRig::new()?;
        rig.services.set_max_delegation_depth(2);
        let tasks = TaskService::new(rig.services.clone());
        // 用不存在的 Agent 让后台执行体在拉起进程之前就失败，测试只关心准入。
        let agent = Some("missing-agent".to_string());
        let top = tasks.submit(
            Some("depth-0".to_string()),
            "顶层".to_string(),
            agent.clone(),
            None,
            None,
            None,
            None,
            None,
        )?;
        let child = tasks.submit(
            Some("depth-1".to_string()),
            "子任务".to_string(),
            agent.clone(),
            None,
            None,
            None,
            None,
            Some(top.clone()),
        )?;
        let grand = tasks.submit(
            Some("depth-2".to_string()),
            "孙任务".to_string(),
            agent.clone(),
            None,
            None,
            None,
            None,
            Some(child.clone()),
        )?;
        assert_eq!(child, "depth-1");
        assert_eq!(grand, "depth-2");

        // 第 3 层超过上限 2：必须拒绝且给出中文原因。
        let too_deep = tasks.submit(
            Some("depth-3".to_string()),
            "曾孙任务".to_string(),
            agent.clone(),
            None,
            None,
            None,
            None,
            Some(grand),
        );
        match too_deep {
            Err(error) => {
                assert!(error.contains("深度超限"), "{error}");
                assert!(error.contains("第 3 层"), "要说清是第几层：{error}");
            }
            Ok(_) => return Err("超过深度上限的任务不该被受理".into()),
        }
        assert!(
            !tasks.snapshot().iter().any(|task| task.id == "depth-3"),
            "被拒任务不能留在任务表里"
        );

        // 引用一个不存在的父任务：按 0 层处理，不拒绝。
        assert!(tasks
            .submit(
                Some("orphan".to_string()),
                "孤儿任务".to_string(),
                agent,
                None,
                None,
                None,
                None,
                Some("missing-parent".to_string()),
            )
            .is_ok());
        Ok(())
    }
}
