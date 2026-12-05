//! 委托任务（把一段提示词交给另一个 Agent，在指定工作区里一次性执行）。
//!
//! 与 `bridge_server` 的 MCP 任务共享同一张任务表：委托登记时会把
//! `task_id` / 取消标记 / ACP 客户端槽位挂进 [`crate::bridge_server::TaskService`]，
//! 因此 `query_status` 能看到委托、`cancel_task` 能取消委托，桥接客户端看到的
//! 进度帧也来自同一处。
//!
//! 设计要点：
//!
//! - **一次性**：`cwd` 就是工作区根目录，不复用会话、不留 worktree；
//! - **进度 ≤ 1 条/秒**：只有内容增量/工具调用/阶段变化才推，避免把宿主刷爆；
//! - **终态唯一**：完成 / 失败 / 取消都会落一次终态，之后的迟到事件不再改状态；
//! - 取消标记与 ACP 客户端都存在 [`Record`] 里，`TaskService` 只拿克隆。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use agents_acp::{
    AcpClient, AuthorizedDirs, PermissionPolicy, PromptPart, SessionConfig, SessionEvent,
    SteerOutcome,
};
use agents_db::{Message, MessageRole, Session};
use agents_ui::DelegationVm;

use crate::bus::{Msg, ReloadWhat, Services};
use crate::convert;

/// 进度最短间隔。
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// 同时存在的委托上限（与桥接任务表同量级）。
pub const MAX_DELEGATIONS: usize = 64;

/// 一条委托任务的进程内记录。
pub struct Record {
    /// 任务 id（`delegation-<n>`）。
    pub task_id: String,
    /// 目标 Agent 展示名。
    pub agent: String,
    /// 目标 Agent id。
    pub agent_id: String,
    /// 提示词（VM 里会截断）。
    pub prompt: String,
    /// 进度 0..=100。
    pub percent: u8,
    /// 最新一条回执。
    pub message: String,
    /// `queued` / `running` / `done` / `failed` / `cancelled`。
    pub status: String,
    /// 取消标记（与 `TaskService` 共享）。
    pub cancel: Arc<AtomicBool>,
    /// ACP 客户端槽位（与 `TaskService` 共享）。
    pub client: Arc<Mutex<Option<AcpClient>>>,
    /// 创建时间（排序用）。
    pub created_at: i64,
}

impl Record {
    fn vm(&self) -> DelegationVm {
        DelegationVm {
            task_id: self.task_id.clone(),
            agent: self.agent.clone(),
            prompt: convert::truncate_chars(&self.prompt, 200),
            percent: self.percent,
            message: self.message.clone(),
            status: self.status.clone(),
        }
    }

    fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }
}

/// 委托任务表（可克隆，克隆体共享同一张表）。
#[derive(Clone)]
pub struct Delegations {
    inner: Arc<Mutex<Vec<Record>>>,
    next: Arc<AtomicU64>,
}

impl Default for Delegations {
    fn default() -> Self {
        Self::new()
    }
}

impl Delegations {
    /// 空表。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Vec::new())),
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    /// 分配任务 id。
    pub fn allocate_id(&self) -> String {
        let value = self.next.fetch_add(1, Ordering::SeqCst);
        format!("delegation-{value}")
    }

    /// 当前条数。
    pub fn len(&self) -> usize {
        self.inner.lock().map(|rows| rows.len()).unwrap_or(0)
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 非终态（排队 / 运行中）的委托数 —— 并发上限看的是这个，不是历史总数。
    pub fn active_count(&self) -> usize {
        self.inner
            .lock()
            .map(|rows| rows.iter().filter(|row| !row.terminal()).count())
            .unwrap_or(0)
    }

    /// 登记一条任务；超出上限时拒绝。
    pub fn register(&self, record: Record) -> Result<(), String> {
        let mut rows = self
            .inner
            .lock()
            .map_err(|_| "委托任务表锁已损坏".to_string())?;
        if rows.len() >= MAX_DELEGATIONS {
            // 先淘汰最老的终态任务，仍然满就拒绝（不静默排队）。
            if let Some(index) = rows.iter().position(Record::terminal) {
                rows.remove(index);
            } else {
                return Err(format!(
                    "委托任务已达上限（{MAX_DELEGATIONS} 个）：请等待现有任务结束"
                ));
            }
        }
        rows.push(record);
        Ok(())
    }

    /// 更新进度（非终态才动）。
    pub fn set_progress(&self, task_id: &str, percent: u8, message: impl Into<String>) {
        if let Ok(mut rows) = self.inner.lock() {
            if let Some(record) = rows.iter_mut().find(|row| row.task_id == task_id) {
                if record.terminal() {
                    return;
                }
                record.percent = percent.min(100);
                record.message = message.into();
                record.status = "running".to_string();
            }
        }
    }

    /// 写终态（幂等：已经终态就不覆盖）。
    pub fn finish(&self, task_id: &str, status: &str, message: impl Into<String>) {
        if let Ok(mut rows) = self.inner.lock() {
            if let Some(record) = rows.iter_mut().find(|row| row.task_id == task_id) {
                if record.terminal() {
                    return;
                }
                record.status = status.to_string();
                record.message = message.into();
                if status == "done" {
                    record.percent = 100;
                }
            }
        }
    }

    /// 挂上 ACP 客户端（任务真正启动后）。
    pub fn attach_client(&self, task_id: &str, client: &AcpClient) {
        if let Ok(mut rows) = self.inner.lock() {
            if let Some(record) = rows.iter_mut().find(|row| row.task_id == task_id) {
                if let Ok(mut slot) = record.client.lock() {
                    *slot = Some(client.clone());
                }
            }
        }
    }

    /// 取消标记。
    pub fn cancel_flag(&self, task_id: &str) -> Option<Arc<AtomicBool>> {
        self.inner.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.task_id == task_id)
                .map(|row| Arc::clone(&row.cancel))
        })
    }

    /// 客户端槽位。
    pub fn client_slot(&self, task_id: &str) -> Option<Arc<Mutex<Option<AcpClient>>>> {
        self.inner.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.task_id == task_id)
                .map(|row| Arc::clone(&row.client))
        })
    }

    /// 覆盖最新回执（不校验终态：`SteerDelegation` 对已结束的任务也要给答复）。
    pub fn set_message(&self, task_id: &str, message: impl Into<String>) {
        if let Ok(mut rows) = self.inner.lock() {
            if let Some(record) = rows.iter_mut().find(|row| row.task_id == task_id) {
                record.message = message.into();
            }
        }
    }

    /// 当前状态（未知任务返回 `None`）。
    pub fn status_of(&self, task_id: &str) -> Option<String> {
        self.inner.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.task_id == task_id)
                .map(|row| row.status.clone())
        })
    }

    /// 最新回执（`SteerDelegation` 把结果写在这里）。
    pub fn message_of(&self, task_id: &str) -> Option<String> {
        self.inner.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.task_id == task_id)
                .map(|row| row.message.clone())
        })
    }

    /// 新→旧快照。
    pub fn snapshot(&self) -> Vec<DelegationVm> {
        self.inner
            .lock()
            .map(|rows| {
                let mut sorted: Vec<&Record> = rows.iter().collect();
                sorted.sort_by(|left, right| {
                    right
                        .created_at
                        .cmp(&left.created_at)
                        .then_with(|| right.task_id.cmp(&left.task_id))
                });
                sorted.into_iter().map(Record::vm).collect()
            })
            .unwrap_or_default()
    }
}

/// 推送整个委托列表。
async fn push(services: &Services, delegations: &Delegations) {
    services
        .update(agents_ui::ViewUpdate::Delegations {
            items: delegations.snapshot(),
        })
        .await;
}

/// 起一个一次性委托。
pub async fn start(
    services: &Services,
    delegations: &Delegations,
    prompt: String,
    agent_id: String,
    workspace_id: String,
    max_parallel: usize,
) {
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        services.error("委托提示词不能为空").await;
        return;
    }
    // 并发上限与设置里的「最大并发任务数」一致：超了就明确拒绝（不静默排队，
    // 否则用户会以为任务已经开始，实际在队列里等到天荒地老）。
    let max_parallel = max_parallel.clamp(1, 16);
    if delegations.active_count() >= max_parallel {
        services
            .error(format!(
                "并发委托已达上限（{max_parallel} 个，来自设置「最大并发任务数」）：请等现有委托结束，或调高该设置"
            ))
            .await;
        return;
    }
    let preset = match services.registry.require(&agent_id) {
        Ok(preset) => preset.clone(),
        Err(error) => {
            services
                .error(format!("Agent `{agent_id}` 不可用：{error}"))
                .await;
            return;
        }
    };
    let workspace = match crate::effects::load_workspace(services, &workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let root = match services.workspace_root(&workspace.root_path) {
        Ok(root) => root,
        Err(error) => {
            services.error(format!("工作区目录不可用：{error}")).await;
            return;
        }
    };

    let task_id = delegations.allocate_id();
    let record = Record {
        task_id: task_id.clone(),
        agent: preset.name.clone(),
        agent_id: agent_id.clone(),
        prompt: prompt.clone(),
        percent: 0,
        message: "已受理".to_string(),
        status: "queued".to_string(),
        cancel: Arc::new(AtomicBool::new(false)),
        client: Arc::new(Mutex::new(None)),
        created_at: agents_db::now_ms(),
    };
    let cancel = Arc::clone(&record.cancel);
    let client_slot = Arc::clone(&record.client);
    if let Err(error) = delegations.register(record) {
        services.error(error).await;
        return;
    }
    // 与 MCP 桥接任务共用任务表：查询/取消都从同一处走。
    if let Some(tasks) = services.task_service() {
        if let Err(error) = tasks.track_delegation(
            &task_id,
            &prompt,
            Arc::clone(&cancel),
            Arc::clone(&client_slot),
        ) {
            eprintln!("melody.agents：委托任务登记到桥接任务表失败：{error}");
        }
    }

    // 会话行让委托在会话列表里可见，也让消息有归属。
    let session = Session::new(
        workspace.id.clone(),
        &agent_id,
        format!("委托：{}", convert::truncate_chars(&prompt, 40)),
    );
    let session_row = session.clone();
    let repos = services.repos.clone();
    let inserted = crate::blocking(move || {
        repos
            .sessions
            .insert(&session_row)
            .map_err(|error| error.to_string())?;
        let user = Message::new(
            &session_row.id,
            MessageRole::User,
            session_row.title.clone(),
        );
        repos
            .messages
            .insert_many(&[user])
            .map_err(|error| error.to_string())?;
        Ok(())
    })
    .await;
    if let Err(error) = inserted {
        let message = format!("创建会话失败：{error}");
        delegations.finish(&task_id, "failed", message.clone());
        push(services, delegations).await;
        if let Some(tasks) = services.task_service() {
            tasks.finish_external(&task_id, false, &message);
        }
        services.error(format!("委托创建会话失败：{error}")).await;
        return;
    }
    let _ = services.reload(ReloadWhat::Sessions).await;
    delegations.set_progress(&task_id, 5, format!("会话已创建：{}", session.id));
    push(services, delegations).await;

    let config = SessionConfig::new(preset, &root)
        .with_authorized_dirs(AuthorizedDirs::new(services.authorized_dirs()))
        .with_config_dir(services.env.config_dir())
        // 无人值守：权限请求一律拒绝，绝不把弹窗留给一个没人看的进程。
        .with_permission_policy(PermissionPolicy::AutoDeny)
        .with_session_isolation(false);
    delegations.set_progress(&task_id, 10, "正在启动 Agent");
    push(services, delegations).await;
    if let Some(tasks) = services.task_service() {
        tasks.report_progress(&task_id, 10, "正在启动 Agent");
    }
    let (client, mut handle) = match AcpClient::spawn(config).await {
        Ok(pair) => pair,
        Err(error) => {
            let message = format!("启动 Agent 失败：{error}");
            delegations.finish(&task_id, "failed", message.clone());
            push(services, delegations).await;
            if let Some(tasks) = services.task_service() {
                tasks.finish_external(&task_id, false, &message);
            }
            services.error(format!("委托失败：{message}")).await;
            return;
        }
    };
    delegations.attach_client(&task_id, &client);
    if cancel.load(Ordering::SeqCst) {
        let _ = client.cancel().await;
    }

    let content = Arc::new(Mutex::new(String::new()));
    let task_for_events = task_id.clone();
    let table = delegations.clone();
    let services_for_events = services.clone();
    let content_for_events = Arc::clone(&content);
    let mut events = tokio::spawn(async move {
        let mut last = Instant::now();
        while let Some(event) = handle.events.recv().await {
            match event {
                SessionEvent::ContentDelta { text, .. } => {
                    if let Ok(mut buffer) = content_for_events.lock() {
                        buffer.push_str(&text);
                    }
                    if last.elapsed() >= PROGRESS_INTERVAL {
                        table.set_progress(&task_for_events, 60, "正在生成内容");
                        push(&services_for_events, &table).await;
                        if let Some(tasks) = services_for_events.task_service() {
                            tasks.report_progress(&task_for_events, 60, "正在生成内容");
                        }
                        last = Instant::now();
                    }
                }
                SessionEvent::ToolCall { tool_call } => {
                    if last.elapsed() >= PROGRESS_INTERVAL {
                        let message = format!("工具调用：{}", tool_call.title);
                        table.set_progress(&task_for_events, 40, message.clone());
                        push(&services_for_events, &table).await;
                        if let Some(tasks) = services_for_events.task_service() {
                            tasks.report_progress(&task_for_events, 40, &message);
                        }
                        last = Instant::now();
                    }
                }
                SessionEvent::PermissionRequest { .. } => {
                    table.set_progress(&task_for_events, 50, "Agent 请求了权限（已自动拒绝）");
                    push(&services_for_events, &table).await;
                }
                SessionEvent::TurnFinished { .. } => break,
                _ => {}
            }
        }
    });

    delegations.set_progress(&task_id, 20, "正在执行");
    push(services, delegations).await;
    let outcome = client.prompt(vec![PromptPart::text(prompt.clone())]).await;
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut events).await {
        Ok(_) => {}
        Err(_) => events.abort(),
    }
    let _ = client.shutdown().await;
    let text = content
        .lock()
        .map(|buffer| buffer.clone())
        .unwrap_or_default();
    let cancelled = cancel.load(Ordering::SeqCst);
    let (status, message) = if cancelled {
        ("cancelled", "任务已取消".to_string())
    } else {
        match outcome {
            Ok(_) => (
                "done",
                if text.trim().is_empty() {
                    "任务完成（Agent 未返回文本）".to_string()
                } else {
                    format!("任务完成：{}", convert::truncate_chars(text.trim(), 160))
                },
            ),
            Err(error) => ("failed", format!("Agent 执行失败：{error}")),
        }
    };
    delegations.finish(&task_id, status, message.clone());
    push(services, delegations).await;
    if let Some(tasks) = services.task_service() {
        tasks.report_progress(&task_id, 100, &message);
        tasks.finish_external(&task_id, status == "done", &message);
    }
    // 助手回执落库：委托结果在会话里仍然可读，而不是只存在于内存。
    if !text.trim().is_empty() {
        let repos = services.repos.clone();
        let session_id = session.id.clone();
        let body = text;
        let _ = crate::blocking(move || {
            let message = Message::new(session_id, MessageRole::Assistant, body);
            repos
                .messages
                .insert_many(&[message])
                .map_err(|error| error.to_string())
        })
        .await;
    }
    let _ = services
        .send(Msg::TaskFinished {
            task_id: task_id.clone(),
            success: status == "done",
            message: message.clone(),
        })
        .await;
    let _ = services.reload(ReloadWhat::Sessions).await;
}

/// 取消一条委托。
pub async fn cancel(services: &Services, delegations: &Delegations, task_id: &str) {
    let Some(flag) = delegations.cancel_flag(task_id) else {
        services.error(format!("委托任务 `{task_id}` 不存在")).await;
        return;
    };
    if matches!(
        delegations.status_of(task_id).as_deref(),
        Some("done") | Some("failed") | Some("cancelled")
    ) {
        services
            .notice("info", "委托已结束", format!("任务 {task_id} 不在运行中"))
            .await;
        return;
    }
    flag.store(true, Ordering::SeqCst);
    let client = delegations
        .client_slot(task_id)
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()));
    if let Some(client) = client {
        if let Err(error) = client.cancel().await {
            // 取消通知发不出去不代表任务能继续：标记已经置位，执行体在
            // prompt 返回后会自己落「已取消」终态。这里只记诊断。
            eprintln!("melody.agents：取消委托 {task_id} 时 ACP 报错：{error}");
        }
    }
    delegations.finish(task_id, "cancelled", "任务已取消");
    push(services, delegations).await;
    services
        .notice("info", "委托已取消", format!("任务 {task_id}"))
        .await;
}

/// 给运行中的委托补一句话。
pub async fn steer(services: &Services, delegations: &Delegations, task_id: &str, text: &str) {
    if text.trim().is_empty() {
        services.error("引导内容不能为空").await;
        return;
    }
    let Some(slot) = delegations.client_slot(task_id) else {
        services.error(format!("委托任务 `{task_id}` 不存在")).await;
        return;
    };
    let client = slot.lock().ok().and_then(|guard| guard.clone());
    let Some(client) = client else {
        services
            .error(format!("委托 `{task_id}` 还没有启动 Agent，无法引导"))
            .await;
        return;
    };
    let message = match client.steer(text.to_string()).await {
        Ok(SteerOutcome::Delivered { .. }) => "引导已送达当前回合".to_string(),
        Ok(SteerOutcome::Queued { position }) => {
            format!("当前回合结束后发送（队列第 {position} 位）")
        }
        Ok(SteerOutcome::NotRunning) => "委托没有运行中的回合，引导未送达".to_string(),
        Err(error) => format!("引导失败：{error}"),
    };
    // 运行中的任务顺带推进进度；已结束的任务也要把「未送达」写进回执。
    delegations.set_progress(task_id, 55, message.clone());
    delegations.set_message(task_id, message.clone());
    push(services, delegations).await;
    services.notice("info", "委托引导", message).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> Record {
        Record {
            task_id: id.to_string(),
            agent: "Claude".to_string(),
            agent_id: "claude-code".to_string(),
            prompt: "做点事".to_string(),
            percent: 0,
            message: "已受理".to_string(),
            status: "queued".to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
            client: Arc::new(Mutex::new(None)),
            created_at: agents_db::now_ms(),
        }
    }

    #[test]
    fn ids_are_sequential_and_prefixed() {
        let delegations = Delegations::new();
        assert_eq!(delegations.allocate_id(), "delegation-1");
        assert_eq!(delegations.allocate_id(), "delegation-2");
    }

    #[test]
    fn progress_and_terminal_states_are_ordered() {
        let delegations = Delegations::new();
        delegations.register(record("delegation-1")).ok();
        delegations.set_progress("delegation-1", 60, "正在生成内容");
        assert_eq!(delegations.snapshot()[0].percent, 60);
        delegations.finish("delegation-1", "done", "完成");
        delegations.set_progress("delegation-1", 20, "迟到的事件");
        let vm = delegations.snapshot().remove(0);
        assert_eq!(vm.status, "done");
        assert_eq!(vm.percent, 100);
    }

    #[test]
    fn table_full_rejects_new_tasks_when_nothing_is_terminal() {
        let delegations = Delegations::new();
        for index in 0..MAX_DELEGATIONS {
            delegations
                .register(record(&format!("delegation-{index}")))
                .ok();
        }
        assert!(delegations.register(record("delegation-x")).is_err());
        // 把一个任务收尾后就能再进一个。
        delegations.finish("delegation-0", "done", "完成");
        assert!(delegations.register(record("delegation-x")).is_ok());
    }
}
