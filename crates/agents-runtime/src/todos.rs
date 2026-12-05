//! 无人值守待办队列（Todo queue）状态机。
//!
//! 一条待办的完整生命周期：
//!
//! ```text
//! Queued ──claim──► Running ──► Review ──merge──► Merged
//!                      │
//!                      ├──失败/异常──► Failed
//!                      └──用户取消──► Cancelled
//! ```
//!
//! 本模块只做**编排**：领取、建 Worktree、调用 Agent、收集 Diff、合并/留审查、
//! 回收 Worktree。真正的外部动作分别由四个端口提供：
//!
//! - [`TodoStore`]：队列持久化（`agents-db` 以后实现）；
//! - [`WorktreeProvisioner`]：Worktree 生命周期（`agents-git` 以后实现）；
//! - [`AgentExecutor`]：无头 Agent 执行（`agents-acp` 以后实现）；
//! - [`TodoMerger`]：把分支合回目标分支（`agents-git`；单独成端口是刻意的接口裁决：
//!   `WorktreeProvisioner` 的职责是「建/删/看 Diff」，把合并塞进去会让它同时拥有
//!   写目标分支的权力，测试替身也会变得难以分辨）。
//!
//! 并发上限用 `tokio::sync::Semaphore` 实现：`pump()` 只领 `try_acquire` 得到的
//! 名额数，领不到就留在队列里等下一轮，绝不会出现「先标 Running 再排队」。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};

use crate::error::{RuntimeError, RuntimeResult};

/// 待办状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// 待处理。
    Queued,
    /// 执行中。
    Running,
    /// 已产出 Diff，等待人工审查。
    Review,
    /// 已合入目标分支。
    Merged,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl TodoStatus {
    /// 是否终态（终态任务不会再被调度）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Failed | Self::Cancelled)
    }

    /// 线上标识（与 serde 一致）。
    pub fn id(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Review => "review",
            Self::Merged => "merged",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一条待办任务。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoTask {
    /// 任务 id（`todos` 表主键）。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 交给 Agent 的提示词。
    pub prompt: String,
    /// 工作区根目录（Worktree 在这里创建）。
    pub workspace: PathBuf,
    /// 指定 Agent（`None` 用工作区默认）。
    pub agent: Option<String>,
    /// 指定模型。
    pub model: Option<String>,
    /// 来源 Issue/PR URL。
    pub source_ref: Option<String>,
    /// 成功后是否自动合并（默认关闭，见 docs/07 §3.10）。
    pub auto_merge: bool,
    /// 合并后是否删除 Worktree。
    pub delete_worktree_on_merge: bool,
    /// 失败/取消时是否保留 Worktree 现场。
    pub keep_worktree_on_failure: bool,
    /// 当前状态。
    pub status: TodoStatus,
    /// Worktree 路径（建好后由 runner 回写）。
    pub worktree_path: Option<PathBuf>,
    /// 分支名（建好后由 runner 回写）。
    pub branch_name: Option<String>,
    /// 执行该任务的会话 id。
    pub session_id: Option<String>,
    /// 创建时间（毫秒时间戳）。
    pub created_at_ms: i64,
    /// 更新时间（毫秒时间戳）。
    pub updated_at_ms: i64,
}

impl TodoTask {
    /// 新建一条 `Queued` 任务。
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        prompt: impl Into<String>,
        workspace: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            prompt: prompt.into(),
            workspace: workspace.into(),
            agent: None,
            model: None,
            source_ref: None,
            auto_merge: false,
            delete_worktree_on_merge: true,
            keep_worktree_on_failure: false,
            status: TodoStatus::Queued,
            worktree_path: None,
            branch_name: None,
            session_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    /// 指定 Agent / 模型。
    pub fn with_agent(mut self, agent: impl Into<String>, model: Option<String>) -> Self {
        self.agent = Some(agent.into());
        self.model = model;
        self
    }

    /// 打开自动合并。
    pub fn with_auto_merge(mut self, auto_merge: bool) -> Self {
        self.auto_merge = auto_merge;
        self
    }

    /// 失败时保留 Worktree。
    pub fn keep_on_failure(mut self, keep: bool) -> Self {
        self.keep_worktree_on_failure = keep;
        self
    }

    /// 本任务应使用的分支名。
    pub fn branch_name(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.id)
    }
}

/// 由一条到期的定时任务生成待办（Cron 与 Todo 的联动入口）。
pub fn task_from_automation(
    automation_id: &str,
    title: impl Into<String>,
    prompt: impl Into<String>,
    workspace: impl Into<PathBuf>,
) -> TodoTask {
    TodoTask::new(format!("auto-{automation_id}"), title, prompt, workspace)
}

/// 队列持久化端口。
#[async_trait]
pub trait TodoStore: Send + Sync {
    /// 取最多 `limit` 条 `Queued` 任务（不改变状态）。
    async fn list_ready(&self, limit: usize) -> RuntimeResult<Vec<TodoTask>>;

    /// 原子领取：只有 `Queued` 才能被领走，成功后状态变为 `Running`。
    async fn claim(&self, id: &str) -> RuntimeResult<Option<TodoTask>>;

    /// 写入终态（`Review` / `Merged` / `Failed` / `Cancelled`）并记录摘要。
    async fn finish(&self, id: &str, status: TodoStatus, summary: &str) -> RuntimeResult<()>;

    /// 记录失败原因，状态置 `Failed`。
    async fn fail(&self, id: &str, error: &str) -> RuntimeResult<()>;

    /// 回写 Worktree 路径。
    async fn set_worktree(&self, id: &str, path: &Path) -> RuntimeResult<()>;

    /// 回写分支名。
    async fn set_branch(&self, id: &str, branch: &str) -> RuntimeResult<()>;
}

/// 一个已建好的 Worktree。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    /// Worktree 绝对路径。
    pub path: PathBuf,
    /// 关联分支。
    pub branch: String,
}

/// Worktree 生命周期端口。
#[async_trait]
pub trait WorktreeProvisioner: Send + Sync {
    /// 在 `repo` 下创建绑到 `branch` 的 Worktree。
    async fn create(&self, repo: &Path, branch: &str) -> RuntimeResult<WorktreeInfo>;

    /// 删除 Worktree；`delete_branch` 为真时同时删除分支。
    async fn remove(&self, worktree: &Path, delete_branch: bool) -> RuntimeResult<()>;

    /// 相对 `base_branch` 的 Diff 摘要（供审查页展示）。
    async fn diff_summary(&self, worktree: &Path, base_branch: &str) -> RuntimeResult<String>;
}

/// 合并结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    /// 是否成功合入。
    pub merged: bool,
    /// 冲突说明（`merged == false` 时有值）。
    pub conflict: Option<String>,
}

/// 分支合并端口（auto_merge 用）。
#[async_trait]
pub trait TodoMerger: Send + Sync {
    /// 把 `branch` 合入 `base_branch`。
    async fn merge(
        &self,
        worktree: &Path,
        branch: &str,
        base_branch: &str,
    ) -> RuntimeResult<MergeReport>;
}

/// 一次 Agent 执行请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunRequest {
    /// 运行 id（本实现用待办 id，便于取消时一一对应）。
    pub run_id: String,
    /// 待办 id。
    pub todo_id: String,
    /// 提示词。
    pub prompt: String,
    /// Agent 标识。
    pub agent: Option<String>,
    /// 模型。
    pub model: Option<String>,
    /// 在哪个 Worktree 里执行。
    pub worktree: PathBuf,
    /// 分支名。
    pub branch: String,
    /// 超时（毫秒，`None` 表示不限制）。
    pub timeout_ms: Option<u64>,
}

/// 一次 Agent 执行结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunResult {
    /// 给用户看的一句话摘要。
    pub summary: String,
    /// 变更摘要（可与 `WorktreeProvisioner::diff_summary` 互相印证）。
    pub diff: String,
    /// 是否成功。
    pub success: bool,
    /// 会话 id（用于跳转日志）。
    pub session_id: Option<String>,
}

/// Agent 执行端口。
#[async_trait]
pub trait AgentExecutor: Send + Sync {
    /// 执行一次无头运行。
    async fn run(&self, request: AgentRunRequest) -> RuntimeResult<AgentRunResult>;

    /// 取消正在运行的 `run_id`（幂等：不存在时返回 `Ok`）。
    async fn cancel(&self, run_id: &str) -> RuntimeResult<()>;
}

/// 队列配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoRunnerConfig {
    /// 并发上限（≥ 1）。
    pub max_parallel: usize,
    /// 合并目标分支。
    pub base_branch: String,
    /// 分支名前缀，默认 `agents/todo-`。
    pub branch_prefix: String,
    /// 全局兜底：失败/取消时是否保留 Worktree。
    pub keep_worktree_on_failure: bool,
    /// 单次执行超时（毫秒）。
    pub run_timeout_ms: Option<u64>,
}

impl Default for TodoRunnerConfig {
    fn default() -> Self {
        Self {
            max_parallel: 2,
            base_branch: "main".to_string(),
            branch_prefix: "agents/todo-".to_string(),
            keep_worktree_on_failure: false,
            run_timeout_ms: None,
        }
    }
}

/// 单条待办的执行报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoRunReport {
    /// 待办 id。
    pub todo_id: String,
    /// 最终状态。
    pub status: TodoStatus,
    /// Agent 摘要。
    pub summary: String,
    /// Diff 摘要。
    pub diff: String,
    /// 过程中的非致命错误（例如回收 Worktree 失败）。
    pub error: Option<String>,
}

impl TodoRunReport {
    fn new(todo_id: &str) -> Self {
        Self {
            todo_id: todo_id.to_string(),
            status: TodoStatus::Running,
            summary: String::new(),
            diff: String::new(),
            error: None,
        }
    }
}

/// 待办运行器：把四个端口编排成一条无人值守流水线。
pub struct TodoRunner {
    store: Arc<dyn TodoStore>,
    provisioner: Arc<dyn WorktreeProvisioner>,
    executor: Arc<dyn AgentExecutor>,
    merger: Arc<dyn TodoMerger>,
    config: TodoRunnerConfig,
    permits: Arc<Semaphore>,
    cancelled: Mutex<BTreeSet<String>>,
}

impl TodoRunner {
    /// 构造运行器；`max_parallel` 为 0 会被拒绝。
    pub fn new(
        store: Arc<dyn TodoStore>,
        provisioner: Arc<dyn WorktreeProvisioner>,
        executor: Arc<dyn AgentExecutor>,
        merger: Arc<dyn TodoMerger>,
        config: TodoRunnerConfig,
    ) -> RuntimeResult<Self> {
        if config.max_parallel == 0 {
            return Err(RuntimeError::todo("并发上限必须大于 0"));
        }
        if config.base_branch.trim().is_empty() {
            return Err(RuntimeError::todo("合并目标分支不能为空"));
        }
        Ok(Self {
            store,
            provisioner,
            executor,
            merger,
            permits: Arc::new(Semaphore::new(config.max_parallel)),
            config,
            cancelled: Mutex::new(BTreeSet::new()),
        })
    }

    /// 当前配置。
    pub fn config(&self) -> &TodoRunnerConfig {
        &self.config
    }

    /// 空闲名额数。
    pub fn available_slots(&self) -> usize {
        self.permits.available_permits()
    }

    /// 标记取消并通知执行器。任务若还在排队，`pump` 会直接把它置为 `Cancelled`。
    pub async fn cancel(&self, todo_id: &str) -> RuntimeResult<()> {
        {
            let mut cancelled = self.cancelled.lock().await;
            cancelled.insert(todo_id.to_string());
        }
        self.executor.cancel(todo_id).await
    }

    /// 领取一个名额后执行单条任务（并发满时会等待）。
    pub async fn run_task(&self, task: TodoTask) -> TodoRunReport {
        let permit = Arc::clone(&self.permits).acquire_owned().await;
        let report = self.execute(task).await;
        drop(permit);
        report
    }

    /// 领取并并发执行所有可用任务，等这一轮全部结束后返回报告。
    ///
    /// 只领取 `try_acquire` 成功的名额数；没有名额时直接返回空（任务留在队列里）。
    pub async fn pump(self: &Arc<Self>) -> RuntimeResult<Vec<TodoRunReport>> {
        let mut set = tokio::task::JoinSet::new();
        loop {
            let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                break;
            };
            let ready = self.store.list_ready(1).await?;
            let Some(candidate) = ready.into_iter().next() else {
                break;
            };
            let Some(task) = self.store.claim(&candidate.id).await? else {
                // 被别的调度器抢走了：名额还回去，继续看下一条。
                drop(permit);
                continue;
            };
            let runner = Arc::clone(self);
            set.spawn(async move {
                let _permit = permit;
                runner.execute(task).await
            });
        }
        if set.is_empty() {
            return Ok(Vec::new());
        }
        let mut reports = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(report) => reports.push(report),
                Err(error) => {
                    return Err(RuntimeError::todo(format!("任务执行线程异常退出：{error}")));
                }
            }
        }
        Ok(reports)
    }

    async fn is_cancelled(&self, todo_id: &str) -> bool {
        self.cancelled.lock().await.contains(todo_id)
    }

    /// 真正的执行流水线（不含并发限流）。
    async fn execute(&self, task: TodoTask) -> TodoRunReport {
        let mut report = TodoRunReport::new(&task.id);

        // 1. 排队期间就被取消：不建 Worktree，直接落终态。
        if self.is_cancelled(&task.id).await {
            report.status = TodoStatus::Cancelled;
            let summary = "任务在开始前被取消".to_string();
            report.summary = summary.clone();
            self.mark(&task.id, TodoStatus::Cancelled, &summary, &mut report)
                .await;
            return report;
        }

        // 2. 建独立 Worktree。
        let branch = task.branch_name(&self.config.branch_prefix);
        let worktree = match self.provisioner.create(&task.workspace, &branch).await {
            Ok(info) => info,
            Err(error) => {
                report.status = TodoStatus::Failed;
                report.error = Some(format!("创建 Worktree 失败：{error}"));
                self.fail(&task.id, &report).await;
                return report;
            }
        };
        if let Err(error) = self.store.set_branch(&task.id, &branch).await {
            report.error = Some(format!("回写分支名失败：{error}"));
        }
        if let Err(error) = self.store.set_worktree(&task.id, &worktree.path).await {
            report.error = Some(format!("回写 Worktree 路径失败：{error}"));
        }

        // 3. 执行 Agent（超时是可选项）。
        let request = AgentRunRequest {
            run_id: task.id.clone(),
            todo_id: task.id.clone(),
            prompt: task.prompt.clone(),
            agent: task.agent.clone(),
            model: task.model.clone(),
            worktree: worktree.path.clone(),
            branch: branch.clone(),
            timeout_ms: self.config.run_timeout_ms,
        };
        let run = match self.run_with_optional_timeout(request).await {
            Ok(result) => result,
            Err(error) => {
                let keep = self.should_keep(&task);
                self.cleanup(&worktree, keep, &mut report).await;
                report.status = TodoStatus::Failed;
                report.error = Some(format!("Agent 执行失败：{error}"));
                self.fail(&task.id, &report).await;
                return report;
            }
        };
        report.summary = run.summary.clone();
        report.diff = run.diff.clone();

        // 4. 执行过程中收到取消：先通知执行器，再回收现场。
        if self.is_cancelled(&task.id).await {
            // `TodoRunner::cancel` 已经通知过执行器，这里只需要回收现场。
            let keep = self.should_keep(&task);
            self.cleanup(&worktree, keep, &mut report).await;
            report.status = TodoStatus::Cancelled;
            let summary = "任务被取消".to_string();
            self.mark(&task.id, TodoStatus::Cancelled, &summary, &mut report)
                .await;
            return report;
        }

        // 5. 执行失败：保留 stderr 由调用方给出，现场按配置回收。
        if !run.success {
            let keep = self.should_keep(&task);
            self.cleanup(&worktree, keep, &mut report).await;
            report.status = TodoStatus::Failed;
            self.fail(&task.id, &report).await;
            return report;
        }

        // 6. 收集 Diff。
        match self
            .provisioner
            .diff_summary(&worktree.path, &self.config.base_branch)
            .await
        {
            Ok(diff) => {
                if !diff.trim().is_empty() {
                    report.diff = diff;
                }
            }
            Err(error) => {
                report.error = Some(format!("读取 Diff 失败：{error}"));
            }
        }

        // 7. auto_merge：成功才合并；冲突转人工审查。
        if task.auto_merge {
            match self
                .merger
                .merge(&worktree.path, &branch, &self.config.base_branch)
                .await
            {
                Ok(merge) if merge.merged => {
                    report.status = TodoStatus::Merged;
                    self.mark(&task.id, TodoStatus::Merged, &run.summary, &mut report)
                        .await;
                    if task.delete_worktree_on_merge {
                        self.cleanup(&worktree, false, &mut report).await;
                    }
                    return report;
                }
                Ok(merge) => {
                    report.error = merge
                        .conflict
                        .map(|conflict| format!("自动合并存在冲突：{conflict}"));
                }
                Err(error) => {
                    report.error = Some(format!("自动合并失败：{error}"));
                }
            }
        }

        // 8. 停在工作台审查。
        report.status = TodoStatus::Review;
        self.mark(&task.id, TodoStatus::Review, &run.summary, &mut report)
            .await;
        report
    }

    async fn run_with_optional_timeout(
        &self,
        request: AgentRunRequest,
    ) -> RuntimeResult<AgentRunResult> {
        match request.timeout_ms {
            Some(limit) => {
                let timeout = std::time::Duration::from_millis(limit);
                match tokio::time::timeout(timeout, self.executor.run(request)).await {
                    Ok(result) => result,
                    Err(_) => Err(RuntimeError::todo(format!("执行超时（{limit} 毫秒）"))),
                }
            }
            None => self.executor.run(request).await,
        }
    }

    fn should_keep(&self, task: &TodoTask) -> bool {
        task.keep_worktree_on_failure || self.config.keep_worktree_on_failure
    }

    async fn cleanup(&self, worktree: &WorktreeInfo, keep: bool, report: &mut TodoRunReport) {
        if keep {
            return;
        }
        if let Err(error) = self.provisioner.remove(&worktree.path, true).await {
            let message = format!("回收 Worktree 失败：{error}");
            report.error = Some(match report.error.take() {
                Some(existing) => format!("{existing}；{message}"),
                None => message,
            });
        }
    }

    async fn mark(&self, id: &str, status: TodoStatus, summary: &str, report: &mut TodoRunReport) {
        if let Err(error) = self.store.finish(id, status, summary).await {
            let message = format!("写入任务状态失败：{error}");
            report.error = Some(match report.error.take() {
                Some(existing) => format!("{existing}；{message}"),
                None => message,
            });
        }
    }

    async fn fail(&self, id: &str, report: &TodoRunReport) {
        let reason = report
            .error
            .clone()
            .unwrap_or_else(|| "未知错误".to_string());
        let _ = self.store.fail(id, &reason).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::Notify;

    // ── 内存替身 ────────────────────────────────────────────────────────────

    #[derive(Default)]
    struct MemoryStore {
        tasks: StdMutex<Vec<TodoTask>>,
        finished: StdMutex<Vec<(String, TodoStatus, String)>>,
        failures: StdMutex<Vec<(String, String)>>,
        worktrees: StdMutex<Vec<(String, PathBuf)>>,
        branches: StdMutex<Vec<(String, String)>>,
    }

    impl MemoryStore {
        fn with_tasks(tasks: Vec<TodoTask>) -> Arc<Self> {
            let store = Self::default();
            if let Ok(mut guard) = store.tasks.lock() {
                *guard = tasks;
            }
            Arc::new(store)
        }

        fn status_of(&self, id: &str) -> Option<TodoStatus> {
            self.tasks.lock().ok().and_then(|guard| {
                guard
                    .iter()
                    .find(|task| task.id == id)
                    .map(|task| task.status)
            })
        }

        fn queued_count(&self) -> usize {
            self.tasks
                .lock()
                .map(|guard| {
                    guard
                        .iter()
                        .filter(|task| task.status == TodoStatus::Queued)
                        .count()
                })
                .unwrap_or(0)
        }
    }

    #[async_trait]
    impl TodoStore for MemoryStore {
        async fn list_ready(&self, limit: usize) -> RuntimeResult<Vec<TodoTask>> {
            let guard = self
                .tasks
                .lock()
                .map_err(|_| RuntimeError::todo("内存队列锁被污染"))?;
            Ok(guard
                .iter()
                .filter(|task| task.status == TodoStatus::Queued)
                .take(limit)
                .cloned()
                .collect())
        }

        async fn claim(&self, id: &str) -> RuntimeResult<Option<TodoTask>> {
            let mut guard = self
                .tasks
                .lock()
                .map_err(|_| RuntimeError::todo("内存队列锁被污染"))?;
            let Some(task) = guard.iter_mut().find(|task| task.id == id) else {
                return Ok(None);
            };
            if task.status != TodoStatus::Queued {
                return Ok(None);
            }
            task.status = TodoStatus::Running;
            task.updated_at_ms += 1;
            Ok(Some(task.clone()))
        }

        async fn finish(&self, id: &str, status: TodoStatus, summary: &str) -> RuntimeResult<()> {
            if let Ok(mut guard) = self.tasks.lock() {
                if let Some(task) = guard.iter_mut().find(|task| task.id == id) {
                    task.status = status;
                }
            }
            self.finished
                .lock()
                .map_err(|_| RuntimeError::todo("内存记录锁被污染"))?
                .push((id.to_string(), status, summary.to_string()));
            Ok(())
        }

        async fn fail(&self, id: &str, error: &str) -> RuntimeResult<()> {
            if let Ok(mut guard) = self.tasks.lock() {
                if let Some(task) = guard.iter_mut().find(|task| task.id == id) {
                    task.status = TodoStatus::Failed;
                }
            }
            self.failures
                .lock()
                .map_err(|_| RuntimeError::todo("内存记录锁被污染"))?
                .push((id.to_string(), error.to_string()));
            Ok(())
        }

        async fn set_worktree(&self, id: &str, path: &Path) -> RuntimeResult<()> {
            self.worktrees
                .lock()
                .map_err(|_| RuntimeError::todo("内存记录锁被污染"))?
                .push((id.to_string(), path.to_path_buf()));
            Ok(())
        }

        async fn set_branch(&self, id: &str, branch: &str) -> RuntimeResult<()> {
            self.branches
                .lock()
                .map_err(|_| RuntimeError::todo("内存记录锁被污染"))?
                .push((id.to_string(), branch.to_string()));
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeProvisioner {
        created: StdMutex<Vec<(PathBuf, String)>>,
        removed: StdMutex<Vec<(PathBuf, bool)>>,
        fail_create: AtomicBool,
        diff: StdMutex<String>,
    }

    #[async_trait]
    impl WorktreeProvisioner for FakeProvisioner {
        async fn create(&self, repo: &Path, branch: &str) -> RuntimeResult<WorktreeInfo> {
            if self.fail_create.load(Ordering::SeqCst) {
                return Err(RuntimeError::todo("磁盘写满（模拟）"));
            }
            self.created
                .lock()
                .map_err(|_| RuntimeError::todo("模拟器锁被污染"))?
                .push((repo.to_path_buf(), branch.to_string()));
            Ok(WorktreeInfo {
                path: repo.join(".worktrees").join(branch.replace('/', "-")),
                branch: branch.to_string(),
            })
        }

        async fn remove(&self, worktree: &Path, delete_branch: bool) -> RuntimeResult<()> {
            self.removed
                .lock()
                .map_err(|_| RuntimeError::todo("模拟器锁被污染"))?
                .push((worktree.to_path_buf(), delete_branch));
            Ok(())
        }

        async fn diff_summary(&self, _worktree: &Path, _base: &str) -> RuntimeResult<String> {
            Ok(self
                .diff
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default())
        }
    }

    struct FakeMerger {
        merged: bool,
        calls: StdMutex<Vec<(String, String)>>,
    }

    impl FakeMerger {
        fn new(merged: bool) -> Arc<Self> {
            Arc::new(Self {
                merged,
                calls: StdMutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl TodoMerger for FakeMerger {
        async fn merge(
            &self,
            _worktree: &Path,
            branch: &str,
            base: &str,
        ) -> RuntimeResult<MergeReport> {
            self.calls
                .lock()
                .map_err(|_| RuntimeError::todo("模拟器锁被污染"))?
                .push((branch.to_string(), base.to_string()));
            if self.merged {
                Ok(MergeReport {
                    merged: true,
                    conflict: None,
                })
            } else {
                Ok(MergeReport {
                    merged: false,
                    conflict: Some("src/main.rs 冲突".to_string()),
                })
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ExecMode {
        Success,
        Fail,
        Block,
    }

    struct FakeExecutor {
        mode: ExecMode,
        running: AtomicUsize,
        max_running: AtomicUsize,
        cancelled: StdMutex<Vec<String>>,
        started: Notify,
        release: Notify,
    }

    impl FakeExecutor {
        fn new(mode: ExecMode) -> Arc<Self> {
            Arc::new(Self {
                mode,
                running: AtomicUsize::new(0),
                max_running: AtomicUsize::new(0),
                cancelled: StdMutex::new(Vec::new()),
                started: Notify::new(),
                release: Notify::new(),
            })
        }

        fn max_concurrency(&self) -> usize {
            self.max_running.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AgentExecutor for FakeExecutor {
        async fn run(&self, request: AgentRunRequest) -> RuntimeResult<AgentRunResult> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.max_running.fetch_max(now, Ordering::SeqCst);
            self.started.notify_one();
            match self.mode {
                ExecMode::Success => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                ExecMode::Fail => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                ExecMode::Block => {
                    self.release.notified().await;
                }
            }
            self.running.fetch_sub(1, Ordering::SeqCst);
            let cancelled = self
                .cancelled
                .lock()
                .map(|guard| guard.iter().any(|id| id == &request.run_id))
                .unwrap_or(false);
            Ok(AgentRunResult {
                summary: if cancelled {
                    "已取消".to_string()
                } else {
                    "改好了 1 个文件".to_string()
                },
                diff: "M src/main.rs".to_string(),
                success: !cancelled && self.mode != ExecMode::Fail,
                session_id: Some("session-1".to_string()),
            })
        }

        async fn cancel(&self, run_id: &str) -> RuntimeResult<()> {
            self.cancelled
                .lock()
                .map_err(|_| RuntimeError::todo("模拟器锁被污染"))?
                .push(run_id.to_string());
            self.release.notify_waiters();
            Ok(())
        }
    }

    fn runner<S, P, E, M>(
        store: Arc<S>,
        provisioner: Arc<P>,
        executor: Arc<E>,
        merger: Arc<M>,
        max_parallel: usize,
    ) -> Result<Arc<TodoRunner>, Box<dyn std::error::Error>>
    where
        S: TodoStore + 'static,
        P: WorktreeProvisioner + 'static,
        E: AgentExecutor + 'static,
        M: TodoMerger + 'static,
    {
        let store: Arc<dyn TodoStore> = store;
        let provisioner: Arc<dyn WorktreeProvisioner> = provisioner;
        let executor: Arc<dyn AgentExecutor> = executor;
        let merger: Arc<dyn TodoMerger> = merger;
        let runner = TodoRunner::new(
            store,
            provisioner,
            executor,
            merger,
            TodoRunnerConfig {
                max_parallel,
                ..TodoRunnerConfig::default()
            },
        )?;
        Ok(Arc::new(runner))
    }

    #[tokio::test]
    async fn success_without_auto_merge_stops_in_review() -> Result<(), Box<dyn std::error::Error>>
    {
        let store = MemoryStore::with_tasks(vec![TodoTask::new("t1", "修复", "改一行", "/tmp")]);
        let provisioner = Arc::new(FakeProvisioner::default());
        let executor = FakeExecutor::new(ExecMode::Success);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            Arc::clone(&executor),
            FakeMerger::new(false),
            2,
        )?;
        let reports = runner.pump().await?;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, TodoStatus::Review);
        assert_eq!(store.status_of("t1"), Some(TodoStatus::Review));
        // 建了 Worktree，但没有回收（等人工审查后决定）。
        assert_eq!(provisioner.created.lock().map_err(|_| "锁被污染")?.len(), 1);
        assert_eq!(
            provisioner.created.lock().map_err(|_| "锁被污染")?[0].1,
            "agents/todo-t1".to_string()
        );
        assert!(provisioner
            .removed
            .lock()
            .map_err(|_| "锁被污染")?
            .is_empty());
        assert!(reports[0].diff.contains("src/main.rs"));
        Ok(())
    }

    #[tokio::test]
    async fn auto_merge_merges_and_removes_worktree() -> Result<(), Box<dyn std::error::Error>> {
        let task = TodoTask::new("t2", "合并", "改两行", "/tmp").with_auto_merge(true);
        let store = MemoryStore::with_tasks(vec![task]);
        let provisioner = Arc::new(FakeProvisioner::default());
        let executor = FakeExecutor::new(ExecMode::Success);
        let merger = FakeMerger::new(true);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            Arc::clone(&executor),
            Arc::clone(&merger),
            1,
        )?;
        let reports = runner.pump().await?;
        assert_eq!(reports[0].status, TodoStatus::Merged);
        assert_eq!(store.status_of("t2"), Some(TodoStatus::Merged));
        let calls = merger.calls.lock().map_err(|_| "锁被污染")?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], ("agents/todo-t2".to_string(), "main".to_string()));
        let removed = provisioner.removed.lock().map_err(|_| "锁被污染")?;
        assert_eq!(removed.len(), 1);
        assert!(removed[0].1, "合并后必须同时删分支");
        Ok(())
    }

    #[tokio::test]
    async fn failure_recycles_worktree_unless_keep_flag() -> Result<(), Box<dyn std::error::Error>>
    {
        let store = MemoryStore::with_tasks(vec![
            TodoTask::new("t3", "失败", "会失败", "/tmp"),
            TodoTask::new("t4", "保留", "会失败但保留", "/tmp").keep_on_failure(true),
        ]);
        let provisioner = Arc::new(FakeProvisioner::default());
        let executor = FakeExecutor::new(ExecMode::Fail);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            executor,
            FakeMerger::new(false),
            2,
        )?;
        let reports = runner.pump().await?;
        assert_eq!(reports.len(), 2);
        assert_eq!(store.status_of("t3"), Some(TodoStatus::Failed));
        assert_eq!(store.status_of("t4"), Some(TodoStatus::Failed));
        let removed = provisioner.removed.lock().map_err(|_| "锁被污染")?;
        assert_eq!(removed.len(), 1, "只有 t3 应该被回收");
        assert!(removed[0].0.ends_with("agents-todo-t3"));
        Ok(())
    }

    #[tokio::test]
    async fn cancel_while_running_marks_cancelled_and_cleans_up(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let store = MemoryStore::with_tasks(vec![TodoTask::new("t5", "取消", "长任务", "/tmp")]);
        let provisioner = Arc::new(FakeProvisioner::default());
        let executor = FakeExecutor::new(ExecMode::Block);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            Arc::clone(&executor),
            FakeMerger::new(false),
            1,
        )?;
        let task = store.tasks.lock().map_err(|_| "锁被污染")?[0].clone();
        let spawned = {
            let runner = Arc::clone(&runner);
            tokio::spawn(async move { runner.run_task(task).await })
        };
        executor.started.notified().await;
        runner.cancel("t5").await?;
        let report = tokio::time::timeout(Duration::from_secs(5), spawned).await??;
        assert_eq!(report.status, TodoStatus::Cancelled);
        assert_eq!(store.status_of("t5"), Some(TodoStatus::Cancelled));
        assert_eq!(provisioner.removed.lock().map_err(|_| "锁被污染")?.len(), 1);
        assert_eq!(executor.cancelled.lock().map_err(|_| "锁被污染")?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn queue_respects_max_parallel() -> Result<(), Box<dyn std::error::Error>> {
        let tasks = (0..5)
            .map(|index| TodoTask::new(format!("p{index}"), "并发", "跑", "/tmp"))
            .collect();
        let store = MemoryStore::with_tasks(tasks);
        let provisioner = Arc::new(FakeProvisioner::default());
        let executor = FakeExecutor::new(ExecMode::Success);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            Arc::clone(&executor),
            FakeMerger::new(false),
            2,
        )?;
        let first = runner.pump().await?;
        assert_eq!(first.len(), 2, "第一轮只应启动 2 条");
        assert_eq!(store.queued_count(), 3, "剩余 3 条必须还在队列里");
        assert!(executor.max_concurrency() <= 2);
        let second = runner.pump().await?;
        assert_eq!(second.len(), 2);
        let third = runner.pump().await?;
        assert_eq!(third.len(), 1);
        assert_eq!(store.queued_count(), 0);
        assert!(executor.max_concurrency() <= 2);
        Ok(())
    }

    #[tokio::test]
    async fn worktree_create_failure_fails_task_without_retry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let store = MemoryStore::with_tasks(vec![TodoTask::new("t6", "建树失败", "跑", "/tmp")]);
        let provisioner = Arc::new(FakeProvisioner::default());
        provisioner.fail_create.store(true, Ordering::SeqCst);
        let executor = FakeExecutor::new(ExecMode::Success);
        let runner = runner(
            Arc::clone(&store),
            Arc::clone(&provisioner),
            executor,
            FakeMerger::new(false),
            1,
        )?;
        let reports = runner.pump().await?;
        assert_eq!(reports[0].status, TodoStatus::Failed);
        assert!(reports[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("创建 Worktree 失败"));
        let failures = store.failures.lock().map_err(|_| "锁被污染")?;
        assert_eq!(failures.len(), 1);
        Ok(())
    }
}
