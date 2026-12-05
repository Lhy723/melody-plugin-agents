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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use agents_acp::{
    AcpClient, AgentPreset, AuthorizedDirs, PermissionPolicy, PromptPart, SessionConfig,
    SessionEvent, SteerOutcome,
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
    /// 嵌套深度（UI 直发的委托恒为 0；桥接入口的深度由 `TaskService` 计算）。
    pub depth: u8,
    /// 取消标记（与 `TaskService` 共享）。
    pub cancel: Arc<AtomicBool>,
    /// ACP 客户端槽位（与 `TaskService` 共享）。
    pub client: Arc<Mutex<Option<AcpClient>>>,
    /// 创建时间（排序用）。
    pub created_at: i64,
}

impl Record {
    fn vm(&self, queue_position: Option<u32>) -> DelegationVm {
        DelegationVm {
            task_id: self.task_id.clone(),
            agent: self.agent.clone(),
            prompt: convert::truncate_chars(&self.prompt, 200),
            percent: self.percent,
            message: self.message.clone(),
            status: self.status.clone(),
            depth: self.depth,
            queue_position,
        }
    }

    fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }
}

/// 一条已受理、正在等空闲并发名额的委托。
///
/// 预设与根目录在**入队前**就解析好：排队期间工作区被删、Agent 被卸载这类
/// 变化不该等到真正启动时才发现；入队后 daemon 只需要按次序拉起来。
#[derive(Debug, Clone)]
pub struct QueuedTask {
    /// 任务 id（与 [`Record`] 对应）。
    pub task_id: String,
    /// 目标 Agent id（落 `sessions.agent_id`）。
    pub agent_id: String,
    /// 目标工作区 id（落 `sessions.workspace_id`）。
    pub workspace_id: String,
    /// 提示词。
    pub prompt: String,
    /// 已解析的 Agent 预设。
    pub preset: AgentPreset,
    /// 已校验的工作区根目录。
    pub root: PathBuf,
}

/// 并发门（FIFO 队列）。
///
/// - `active` 是**已占用并发名额**的任务 id 集合；它不是「运行中」，而是
///   「已允许启动、还没走完执行体」（包含正在建会话的窗口）。
/// - `queue` 是超出并发上限后按到达顺序排队的任务；位次 1 起。
/// - 只有执行体真正结束（完成 / 失败 / 取消）才 `release` 释放名额并弹出
///   下一个；排队中的任务被取消走 `withdraw`，不影响名额。
#[derive(Clone, Default)]
pub struct DelegationScheduler {
    state: Arc<Mutex<SchedulerState>>,
}

#[derive(Default)]
struct SchedulerState {
    active: BTreeSet<String>,
    queue: VecDeque<QueuedTask>,
}

/// 一次入队的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// 有空位，立刻启动。
    Started,
    /// 已入队，值是 1 起的排队位次。
    Queued(u32),
}

impl DelegationScheduler {
    /// 空队列。
    pub fn new() -> Self {
        Self::default()
    }

    /// 未满立即占位，满了按 FIFO 入队。
    fn admit(&self, task: QueuedTask, max_parallel: usize) -> Result<Admission, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "委托队列锁已损坏".to_string())?;
        let limit = max_parallel.max(1);
        if state.active.len() < limit {
            state.active.insert(task.task_id.clone());
            Ok(Admission::Started)
        } else {
            state.queue.push_back(task);
            let position = u32::try_from(state.queue.len()).unwrap_or(u32::MAX);
            Ok(Admission::Queued(position))
        }
    }

    /// 释放一个名额并弹出下一个；返回值已被**预留**名额（`active` 已插入）。
    fn release(&self, task_id: &str) -> Option<QueuedTask> {
        let mut state = self.state.lock().ok()?;
        if !state.active.remove(task_id) {
            return None;
        }
        let next = state.queue.pop_front();
        if let Some(task) = &next {
            state.active.insert(task.task_id.clone());
        }
        next
    }

    /// 从队列里移除一个还没启动的任务（取消）。
    fn withdraw(&self, task_id: &str) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let before = state.queue.len();
        state.queue.retain(|task| task.task_id != task_id);
        state.queue.len() != before
    }

    /// 当前 `task_id → 1 起位次` 的映射（推 `Delegations` 时用）。
    fn positions(&self) -> BTreeMap<String, u32> {
        self.state
            .lock()
            .map(|state| {
                state
                    .queue
                    .iter()
                    .enumerate()
                    .map(|(index, task)| {
                        let position = u32::try_from(index + 1).unwrap_or(u32::MAX);
                        (task.task_id.clone(), position)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 当前占用的并发名额。
    fn active_len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.active.len())
            .unwrap_or(0)
    }
}

/// 委托任务表（可克隆，克隆体共享同一张表）。
#[derive(Clone)]
pub struct Delegations {
    inner: Arc<Mutex<Vec<Record>>>,
    next: Arc<AtomicU64>,
    scheduler: DelegationScheduler,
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
            scheduler: DelegationScheduler::new(),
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

    /// 非终态（排队 / 运行中）的委托数 —— 展示与「它还在」的判断用，不是
    /// 并发名额数（名额只看 [`DelegationScheduler::active_len`]）。
    pub fn active_count(&self) -> usize {
        self.inner
            .lock()
            .map(|rows| rows.iter().filter(|row| !row.terminal()).count())
            .unwrap_or(0)
    }

    /// 当前已占用的并发名额。
    pub fn running_count(&self) -> usize {
        self.scheduler.active_len()
    }

    /// 登记一条任务并占用一个并发名额（调用方已经完成准入判断）。
    ///
    /// 只给「确定要立刻启动」的路径与测试用；正常入口走 [`Delegations::admit`]。
    pub fn register(&self, record: Record) -> Result<(), String> {
        let task_id = record.task_id.clone();
        self.insert(record)?;
        if let Ok(mut state) = self.scheduler.state.lock() {
            state.active.insert(task_id);
        }
        Ok(())
    }

    /// 准入一条委托：有名额立刻启动，没名额按 FIFO 排队。
    pub fn admit(
        &self,
        record: Record,
        task: QueuedTask,
        max_parallel: usize,
    ) -> Result<Admission, String> {
        let mut record = record;
        // 先做表容量检查（与 `register` 共用同一套淘汰规则），再做名额判断；
        // 两个锁的获取顺序固定为「表 → 队列」，避免与 snapshot 交叉死锁。
        let mut rows = self
            .inner
            .lock()
            .map_err(|_| "委托任务表锁已损坏".to_string())?;
        // 先腾表容量，再占并发名额：反过来会在「表满」时白白占掉一个名额。
        Self::reserve_capacity(&mut rows)?;
        let admission = self.scheduler.admit(task, max_parallel)?;
        if let Admission::Queued(position) = admission {
            record.message = format!("排队中（第 {position} 位）");
        }
        rows.push(record);
        Ok(admission)
    }

    /// 释放一个名额并返回下一个该启动的任务。
    ///
    /// 下一个任务的名额已经由调度器预留；这里顺手把记录从「排队中」翻成
    /// 「正在启动」，避免 UI 在一个已经出队、执行体还没跑起来的窗口里继续
    /// 显示排队位次。
    pub fn release(&self, task_id: &str) -> Option<QueuedTask> {
        let next = self.scheduler.release(task_id)?;
        if let Ok(mut rows) = self.inner.lock() {
            if let Some(record) = rows.iter_mut().find(|row| row.task_id == next.task_id) {
                record.status = "running".to_string();
                record.message = "正在启动".to_string();
            }
        }
        Some(next)
    }

    /// 把一个还在排队的任务移出队列（取消）。
    pub fn withdraw(&self, task_id: &str) -> bool {
        self.scheduler.withdraw(task_id)
    }

    /// 排队位次（1 起；不在队列里返回 `None`）。
    pub fn queue_position(&self, task_id: &str) -> Option<u32> {
        self.scheduler.positions().get(task_id).copied()
    }

    /// 表容量检查：满了先淘汰最老的终态任务，仍然满就拒绝（不静默排队）。
    fn reserve_capacity(rows: &mut Vec<Record>) -> Result<(), String> {
        if rows.len() >= MAX_DELEGATIONS {
            if let Some(index) = rows.iter().position(Record::terminal) {
                rows.remove(index);
            } else {
                return Err(format!(
                    "委托任务已达上限（{MAX_DELEGATIONS} 个）：请等待现有任务结束"
                ));
            }
        }
        Ok(())
    }

    /// 只入表，不碰并发名额。
    fn insert(&self, record: Record) -> Result<(), String> {
        let mut rows = self
            .inner
            .lock()
            .map_err(|_| "委托任务表锁已损坏".to_string())?;
        Self::reserve_capacity(&mut rows)?;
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
        // 锁顺序与 `admit` 一致：先表、后队列。位次每次现算，取消一个排队任务
        // 之后其余任务的位次自然前移，不需要额外的重排逻辑。
        self.inner
            .lock()
            .map(|rows| {
                let positions = self.scheduler.positions();
                let mut sorted: Vec<&Record> = rows.iter().collect();
                sorted.sort_by(|left, right| {
                    right
                        .created_at
                        .cmp(&left.created_at)
                        .then_with(|| right.task_id.cmp(&left.task_id))
                });
                sorted
                    .into_iter()
                    .map(|record| record.vm(positions.get(&record.task_id).copied()))
                    .collect()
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
///
/// 并发上限与设置里的「最大并发任务数」一致：有空位立刻启动，没空位按 FIFO
/// 排队（`queue_position` 从 1 起）。排队中的委托能被取消；名额释放时自动
/// 拉起下一个。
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
    let max_parallel = max_parallel.clamp(1, 16);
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
        depth: 0,
        cancel: Arc::new(AtomicBool::new(false)),
        client: Arc::new(Mutex::new(None)),
        created_at: agents_db::now_ms(),
    };
    let cancel = Arc::clone(&record.cancel);
    let client_slot = Arc::clone(&record.client);
    let task = QueuedTask {
        task_id: task_id.clone(),
        agent_id,
        workspace_id: workspace.id.clone(),
        prompt: prompt.clone(),
        preset,
        root,
    };
    let admission = match delegations.admit(record, task.clone(), max_parallel) {
        Ok(admission) => admission,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    // 与 MCP 桥接任务共用任务表：排队中也可见、可取消。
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
    push(services, delegations).await;
    match admission {
        Admission::Queued(position) => {
            services
                .notice(
                    "info",
                    "委托已排队",
                    format!("任务 {task_id} 排在第 {position} 位（并发上限 {max_parallel}）"),
                )
                .await;
        }
        Admission::Started => run_admitted(services, delegations, task).await,
    }
}

/// 已拿到并发名额的执行入口。
///
/// 一个任务走完就释放名额并**就地**接着跑下一个排队任务（而不是再 spawn 一个
/// 新任务）：队列长度有上限（64），就地循环不会随着排队数增长而堆栈/任务数
/// 爆炸，也让「同一时刻最多 `max_parallel` 个执行体」这件事一眼可证。
async fn run_admitted(services: &Services, delegations: &Delegations, mut task: QueuedTask) {
    loop {
        let task_id = task.task_id.clone();
        execute(services, delegations, task).await;
        let Some(next) = delegations.release(&task_id) else {
            return;
        };
        push(services, delegations).await;
        task = next;
    }
}

/// 取消一个**正在运行**的委托时，把名额让出来并启动下一个排队任务。
///
/// 执行体收尾时还会再调一次 `release`，但那时 `task_id` 已经不在 active 集合
/// 里，重复释放是 no-op。
async fn advance_after_cancel(services: &Services, delegations: &Delegations, task_id: &str) {
    let Some(next) = delegations.release(task_id) else {
        return;
    };
    push(services, delegations).await;
    let services = services.clone();
    let delegations = delegations.clone();
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                run_admitted(&services, &delegations, next).await;
            });
        }
        Err(_) => {
            eprintln!("melody.agents：没有可用的异步运行时，排队委托无法自动启动");
        }
    }
}

/// 委托执行体（已解析预设与根目录）。
async fn execute(services: &Services, delegations: &Delegations, task: QueuedTask) {
    let task_id = task.task_id;
    let agent_id = task.agent_id;
    let workspace_id = task.workspace_id;
    let prompt = task.prompt;
    let preset = task.preset;
    let root = task.root;
    // 排队期间被取消的任务仍会被 `release` 预留名额；这里再挡一次，避免
    // 取消后又真的拉起一个 Agent。
    if matches!(
        delegations.status_of(&task_id).as_deref(),
        Some("done") | Some("failed") | Some("cancelled")
    ) {
        return;
    }

    // 会话行让委托在会话列表里可见，也让消息有归属。
    let session = Session::new(
        workspace_id,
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
    // 取消标记可能来自「排队时被取消、名额刚释放」的窗口：挂上客户端后
    // 再查一次，避免把一个已经取消的任务真的跑起来。
    if delegations
        .cancel_flag(&task_id)
        .map(|flag| flag.load(Ordering::SeqCst))
        .unwrap_or(false)
    {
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
    let cancelled = delegations
        .cancel_flag(&task_id)
        .map(|flag| flag.load(Ordering::SeqCst))
        .unwrap_or(false);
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
///
/// 两种形态分开处理：还在排队的直接从队列移除（不占并发名额、也没有执行体
/// 会替它释放名额）；已经启动的置取消标记并通知 ACP。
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
    // 排队中的任务：出队 + 终态。位次由 snapshot 现算，后面的任务自动前移。
    if delegations.withdraw(task_id) {
        flag.store(true, Ordering::SeqCst);
        delegations.finish(task_id, "cancelled", "任务已取消（排队中）");
        push(services, delegations).await;
        if let Some(tasks) = services.task_service() {
            tasks.finish_external(task_id, false, "任务已取消（排队中）");
        }
        services
            .notice(
                "info",
                "委托已取消",
                format!("任务 {task_id} 还在排队，已直接移除"),
            )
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
    // 让出并发名额并拉起下一个排队任务（执行体稍后也会再调一次，幂等）。
    advance_after_cancel(services, delegations, task_id).await;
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
            depth: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            client: Arc::new(Mutex::new(None)),
            created_at: agents_db::now_ms(),
        }
    }

    fn preset() -> AgentPreset {
        AgentPreset {
            id: "fake".to_string(),
            name: "Fake".to_string(),
            description: String::new(),
            command: "true".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            distribution: agents_acp::Distribution::binary("true"),
            website: String::new(),
            docs_url: String::new(),
        }
    }

    fn task(id: &str) -> QueuedTask {
        QueuedTask {
            task_id: id.to_string(),
            agent_id: "fake".to_string(),
            workspace_id: "w".to_string(),
            prompt: "做点事".to_string(),
            preset: preset(),
            root: std::path::PathBuf::from("/tmp"),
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

    #[test]
    fn scheduler_queues_in_fifo_order_and_releases_in_order() {
        let delegations = Delegations::new();
        // 并发上限 1：第一条启动，后两条排队。
        assert_eq!(
            delegations
                .admit(record("delegation-1"), task("delegation-1"), 1)
                .ok(),
            Some(Admission::Started)
        );
        assert_eq!(
            delegations
                .admit(record("delegation-2"), task("delegation-2"), 1)
                .ok(),
            Some(Admission::Queued(1))
        );
        assert_eq!(
            delegations
                .admit(record("delegation-3"), task("delegation-3"), 1)
                .ok(),
            Some(Admission::Queued(2))
        );
        assert_eq!(delegations.queue_position("delegation-2"), Some(1));
        assert_eq!(delegations.queue_position("delegation-3"), Some(2));
        // VM 里也要带位次（UI 靠它显示「排队中 #N」）。
        let queued = delegations
            .snapshot()
            .into_iter()
            .find(|vm| vm.task_id == "delegation-3");
        assert_eq!(queued.and_then(|vm| vm.queue_position), Some(2));

        // 取消排队中的第二条：后面的位次自动前移，不占用名额。
        assert!(delegations.withdraw("delegation-2"));
        assert!(!delegations.withdraw("delegation-2"), "重复取消是 no-op");
        assert_eq!(delegations.queue_position("delegation-3"), Some(1));

        // 完成第一条：弹出第三条（FIFO，且名额已被预留）。
        delegations.finish("delegation-1", "done", "完成");
        let next = delegations.release("delegation-1");
        assert_eq!(
            next.map(|task| task.task_id),
            Some("delegation-3".to_string())
        );
        assert!(
            delegations.release("delegation-1").is_none(),
            "重复释放不能多送一个名额"
        );
        assert_eq!(delegations.queue_position("delegation-3"), None);
        assert_eq!(delegations.running_count(), 1, "释放后名额被下一条接管");
    }

    #[test]
    fn register_occupies_a_slot_for_directly_tracked_records() {
        let delegations = Delegations::new();
        delegations.register(record("delegation-1")).ok();
        assert_eq!(delegations.running_count(), 1);
        // 再准入一条：上限 1 时它只能排队，而不是无视已占用的名额。
        assert_eq!(
            delegations
                .admit(record("delegation-2"), task("delegation-2"), 1)
                .ok(),
            Some(Admission::Queued(1))
        );
    }
}
