//! `agents-runtime` 端口 → 真实 `agents-db` / `agents-git` / `agents-acp` 适配器。
//!
//! runtime 的待办队列只定义四个端口（`TodoStore` / `WorktreeProvisioner` /
//! `AgentExecutor` / `TodoMerger`），这一层把它们接到真实世界：
//!
//! | 端口 | 真实实现 |
//! | :--- | :--- |
//! | `TodoStore` | `agents-db::TodoRepo`（状态流转受 `can_transition_to` 保护） |
//! | `WorktreeProvisioner` | `agents-git::GitRepo`（worktree 落在 `$CONFIG_DIR/worktrees`） |
//! | `AgentExecutor` | `agents-acp::AcpClient`（一次性无人值守会话，`AutoDeny` 审批） |
//! | `TodoMerger` | 在 worktree 里提交 → 主仓库 `git merge --no-ff` → 删 worktree |
//!
//! 所有阻塞动作（Git、数据库）都走 `spawn_blocking`；ACP 是异步的。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use agents_acp::{
    AcpClient, AuthorizedDirs, PermissionPolicy, PromptPart, SessionConfig, SessionEvent,
};
use agents_db::{Todo, TodoStatus};
use agents_runtime::browser::{ComputerAction, ComputerUseBackend, ComputerUseReport};
use agents_runtime::error::{RuntimeError, RuntimeResult};
// 注意（audit C12）：`agents-git` 与 `agents-runtime` 各有一个 `CommandRunner`
// 与一个 `HttpTransport`。这里只导入 runtime 的、并显式起别名，避免以后同时
// 引入两者时拿到错误的 trait。
use agents_runtime::office::{
    CommandRunner as OfficeCommandRunner, SystemCommandRunner as OfficeCommandRunnerImpl,
};
use agents_runtime::todos::{
    AgentExecutor, AgentRunRequest, AgentRunResult, MergeReport, TodoMerger, TodoRunner,
    TodoRunnerConfig, TodoStatus as RuntimeTodoStatus, TodoStore, TodoTask, WorktreeInfo,
    WorktreeProvisioner,
};
use async_trait::async_trait;

use crate::bus::Services;
use crate::store::Repos;

/// 被用户取消的待办 id（进程内）。
///
/// runtime 的 `TodoRunner::cancel` 会同时通知执行器；daemon 的 `CancelTodo`
/// effect 只有数据库句柄，所以用一个进程级集合把「取消」传给可能正在跑的
/// `AcpAgentExecutor`。集合只在进程内有效，重启后自然清空（重启后任务已被
/// 标成 Cancelled，不会再被领取）。
static TODO_CANCELLED: LazyLock<Arc<Mutex<BTreeSet<String>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(BTreeSet::new())));

/// 标记一个待办为已取消。
pub fn mark_todo_cancelled(id: &str) {
    if let Ok(mut set) = TODO_CANCELLED.lock() {
        set.insert(id.to_string());
    }
}

fn is_todo_cancelled(id: &str) -> bool {
    TODO_CANCELLED
        .lock()
        .map(|set| set.contains(id))
        .unwrap_or(false)
}

/// 数据库行 → runtime 任务。
pub fn task_from_row(todo: &Todo, workspace_root: &Path) -> TodoTask {
    let mut task = TodoTask::new(
        todo.id.clone(),
        todo.title.clone(),
        todo.prompt.clone().unwrap_or_default(),
        workspace_root,
    );
    task.agent = todo.agent_id.clone();
    task.model = todo.model.clone();
    task.source_ref = todo.source_ref.clone();
    task.auto_merge = todo.auto_merge;
    task.delete_worktree_on_merge = todo.delete_worktree_on_merge;
    task.worktree_path = todo.worktree_path.clone().map(PathBuf::from);
    task.branch_name = todo.branch_name.clone();
    task.session_id = todo.session_id.clone();
    task.created_at_ms = todo.created_at;
    task.updated_at_ms = todo.updated_at;
    task.status = runtime_status(todo.status);
    task
}

fn runtime_status(status: TodoStatus) -> RuntimeTodoStatus {
    match status {
        // `paused` 是调度层状态：runtime 的队列只认「跑不跑」，暂停项不会被
        // `list_ready` 领走（它只查 `queued`），所以映射成 `queued` 不会误跑。
        TodoStatus::Queued | TodoStatus::Paused => RuntimeTodoStatus::Queued,
        TodoStatus::Running => RuntimeTodoStatus::Running,
        TodoStatus::Review => RuntimeTodoStatus::Review,
        TodoStatus::Merged => RuntimeTodoStatus::Merged,
        TodoStatus::Failed => RuntimeTodoStatus::Failed,
        TodoStatus::Cancelled => RuntimeTodoStatus::Cancelled,
    }
}

fn db_status(status: RuntimeTodoStatus) -> TodoStatus {
    match status {
        RuntimeTodoStatus::Queued => TodoStatus::Queued,
        RuntimeTodoStatus::Running => TodoStatus::Running,
        RuntimeTodoStatus::Review => TodoStatus::Review,
        RuntimeTodoStatus::Merged => TodoStatus::Merged,
        RuntimeTodoStatus::Failed => TodoStatus::Failed,
        RuntimeTodoStatus::Cancelled => TodoStatus::Cancelled,
    }
}

/// [`TodoStore`] 的数据库实现。
pub struct DbTodoStore {
    repos: Repos,
}

impl DbTodoStore {
    /// 用仓储集合构造。
    pub fn new(repos: Repos) -> Self {
        Self { repos }
    }
}

#[async_trait]
impl TodoStore for DbTodoStore {
    async fn list_ready(&self, limit: usize) -> RuntimeResult<Vec<TodoTask>> {
        let repos = self.repos.clone();
        let limit = limit.max(1) as i64;
        crate::blocking_rt(move || {
            let mut tasks = Vec::new();
            let workspaces = repos
                .workspaces
                .list(0, 200)
                .map_err(|error| RuntimeError::todo(error.to_string()))?;
            for workspace in workspaces {
                let rows = repos
                    .todos
                    .list_by_workspace(&workspace.id, Some(TodoStatus::Queued), 0, limit)
                    .map_err(|error| RuntimeError::todo(error.to_string()))?;
                for row in rows {
                    tasks.push(task_from_row(&row, Path::new(&workspace.root_path)));
                }
            }
            tasks.sort_by_key(|task| task.created_at_ms);
            tasks.truncate(limit as usize);
            Ok(tasks)
        })
        .await
    }

    async fn claim(&self, id: &str) -> RuntimeResult<Option<TodoTask>> {
        let repos = self.repos.clone();
        let target = id.to_string();
        crate::blocking_rt(move || {
            let changed = repos
                .todos
                .transition(&target, TodoStatus::Running)
                .map_err(|error| RuntimeError::todo(error.to_string()))?;
            if !changed {
                return Ok(None);
            }
            let Some(row) = repos
                .todos
                .get(&target)
                .map_err(|error| RuntimeError::todo(error.to_string()))?
            else {
                return Ok(None);
            };
            let workspace = repos
                .workspaces
                .get(&row.workspace_id)
                .map_err(|error| RuntimeError::todo(error.to_string()))?
                .ok_or_else(|| RuntimeError::todo("待办所属工作区不存在"))?;
            Ok(Some(task_from_row(&row, Path::new(&workspace.root_path))))
        })
        .await
    }

    async fn finish(
        &self,
        id: &str,
        status: RuntimeTodoStatus,
        summary: &str,
    ) -> RuntimeResult<()> {
        let repos = self.repos.clone();
        let target = id.to_string();
        // 摘要没有单独列：写进 stderr 日志，供排障；状态本身落库。
        eprintln!("melody.agents：待办 {target} → {}：{summary}", status.id());
        crate::blocking_rt(move || {
            if let Err(error) = repos.todos.transition(&target, db_status(status)) {
                eprintln!("melody.agents：待办 {target} 状态流转失败：{error}");
            }
            Ok(())
        })
        .await
    }

    async fn fail(&self, id: &str, error: &str) -> RuntimeResult<()> {
        let repos = self.repos.clone();
        let target = id.to_string();
        eprintln!("melody.agents：待办 {target} 失败：{error}");
        crate::blocking_rt(move || {
            if let Err(error) = repos.todos.transition(&target, TodoStatus::Failed) {
                eprintln!("melody.agents：待办 {target} 标记失败态出错：{error}");
            }
            Ok(())
        })
        .await
    }

    async fn set_worktree(&self, id: &str, path: &Path) -> RuntimeResult<()> {
        let repos = self.repos.clone();
        let target = id.to_string();
        let value = path.to_string_lossy().to_string();
        crate::blocking_rt(move || {
            if let Some(mut row) = repos
                .todos
                .get(&target)
                .map_err(|error| RuntimeError::todo(error.to_string()))?
            {
                row.worktree_path = Some(value);
                row.updated_at = agents_db::now_ms();
                let _ = repos.todos.update(&row);
            }
            Ok(())
        })
        .await
    }

    async fn set_branch(&self, id: &str, branch: &str) -> RuntimeResult<()> {
        let repos = self.repos.clone();
        let target = id.to_string();
        let value = branch.to_string();
        crate::blocking_rt(move || {
            if let Some(mut row) = repos
                .todos
                .get(&target)
                .map_err(|error| RuntimeError::todo(error.to_string()))?
            {
                row.branch_name = Some(value);
                row.updated_at = agents_db::now_ms();
                let _ = repos.todos.update(&row);
            }
            Ok(())
        })
        .await
    }
}

/// [`WorktreeProvisioner`] 的 Git 实现。
pub struct GitWorktreeProvisioner {
    worktree_root: PathBuf,
}

impl GitWorktreeProvisioner {
    /// 用 worktree 根目录构造。
    pub fn new(worktree_root: PathBuf) -> Self {
        Self { worktree_root }
    }
}

#[async_trait]
impl WorktreeProvisioner for GitWorktreeProvisioner {
    async fn create(&self, repo: &Path, branch: &str) -> RuntimeResult<WorktreeInfo> {
        let repo_root = repo.to_path_buf();
        let root = self.worktree_root.clone();
        let branch = branch.to_string();
        crate::blocking_rt(move || {
            std::fs::create_dir_all(&root)?;
            // 分支名里的 `/` 不能直接进目录名。
            let dir_name = branch.replace(['/', '\\'], "-");
            let path = root.join(dir_name);
            let git = agents_git::GitRepo::open(&repo_root)
                .map_err(|error| RuntimeError::todo(format!("打开仓库失败：{error}")))?
                .with_allowed_root(repo_root.clone())
                .with_allowed_root(root.clone());
            let worktree = git
                .create_worktree(&branch, &path, None)
                .map_err(|error| RuntimeError::todo(format!("创建 Worktree 失败：{error}")))?;
            Ok(WorktreeInfo {
                path: worktree.path,
                branch,
            })
        })
        .await
    }

    async fn remove(&self, worktree: &Path, delete_branch: bool) -> RuntimeResult<()> {
        let target = worktree.to_path_buf();
        let root = self.worktree_root.clone();
        crate::blocking_rt(move || {
            let main_root = main_worktree_root(&target).unwrap_or_else(|| target.clone());
            // 分支名要在删除 worktree **之前**读出来（删掉后就读不到了）。
            let branch = if delete_branch {
                branch_of_worktree(&target)
            } else {
                None
            };
            let git = agents_git::GitRepo::open(&main_root)
                .map_err(|error| RuntimeError::todo(format!("打开仓库失败：{error}")))?
                .with_allowed_root(main_root.clone())
                .with_allowed_root(root);
            git.remove_worktree(&target, true)
                .map_err(|error| RuntimeError::todo(format!("删除 Worktree 失败：{error}")))?;
            if let Some(branch) = branch {
                if let Ok(git) = agents_git::GitRepo::open(&main_root) {
                    let _ = git.delete_branch(&branch, true);
                }
            }
            Ok(())
        })
        .await
    }

    async fn diff_summary(&self, worktree: &Path, base_branch: &str) -> RuntimeResult<String> {
        let target = worktree.to_path_buf();
        let base = base_branch.to_string();
        crate::blocking_rt(move || {
            let git = agents_git::GitRepo::open(&target)
                .map_err(|error| RuntimeError::todo(format!("打开 Worktree 失败：{error}")))?;
            let diffs = git
                .diff_against(&base)
                .map_err(|error| RuntimeError::todo(format!("读取 Diff 失败：{error}")))?;
            let mut text = diffs.to_unified_text();
            if text.chars().count() > 20_000 {
                text = text.chars().take(20_000).collect::<String>();
                text.push_str("\n…（Diff 已截断）");
            }
            Ok(text)
        })
        .await
    }
}

/// 读取某个 worktree 所属的主工作区根。
fn main_worktree_root(worktree: &Path) -> Option<PathBuf> {
    let git = agents_git::GitRepo::open(worktree).ok()?;
    let entries = git.list_worktrees().ok()?;
    entries
        .into_iter()
        .find(|entry| entry.is_main)
        .map(|entry| entry.path)
}

fn branch_of_worktree(worktree: &Path) -> Option<String> {
    let git = agents_git::GitRepo::open(worktree).ok()?;
    git.current_branch().ok().flatten()
}

/// [`AgentExecutor`] 的 ACP 实现。
///
/// 无人值守任务使用 `PermissionPolicy::AutoDeny`：没有 UI 可以点「允许」，
/// 让审批请求挂起会把整个队列拖死；被拒绝的工具调用会体现在结果摘要里。
pub struct AcpAgentExecutor {
    services: Services,
}

impl AcpAgentExecutor {
    /// 用 daemon 服务句柄构造。
    pub fn new(services: Services) -> Self {
        Self { services }
    }
}

#[async_trait]
impl AgentExecutor for AcpAgentExecutor {
    async fn run(&self, request: AgentRunRequest) -> RuntimeResult<AgentRunResult> {
        if is_todo_cancelled(&request.todo_id) {
            return Ok(AgentRunResult {
                summary: "任务已取消".to_string(),
                diff: String::new(),
                success: false,
                session_id: None,
            });
        }
        let agent = request
            .agent
            .clone()
            .unwrap_or_else(|| "claude-code".to_string());
        let preset = self
            .services
            .registry
            .require(&agent)
            .map_err(|error| RuntimeError::todo(format!("Agent `{agent}` 不可用：{error}")))?
            .clone();
        if !request.worktree.is_dir() {
            return Err(RuntimeError::not_a_dir(&request.worktree));
        }
        let mut config = SessionConfig::new(preset, &request.worktree)
            .with_authorized_dirs(AuthorizedDirs::new(self.services.authorized_dirs()))
            .with_config_dir(self.services.env.config_dir())
            .with_permission_policy(PermissionPolicy::AutoDeny)
            .with_session_isolation(false);
        if let Some(model) = &request.model {
            config = config.with_model(model.clone());
        }
        let (client, mut handle) = AcpClient::spawn(config)
            .await
            .map_err(|error| RuntimeError::todo(format!("启动 Agent 失败：{error}")))?;
        let content = Arc::new(Mutex::new(String::new()));
        let content_for_task = Arc::clone(&content);
        let mut events = tokio::spawn(async move {
            while let Some(event) = handle.events.recv().await {
                if let SessionEvent::ContentDelta { text, .. } = event {
                    if let Ok(mut buffer) = content_for_task.lock() {
                        buffer.push_str(&text);
                    }
                }
            }
        });
        let outcome = client
            .prompt(vec![PromptPart::text(request.prompt.clone())])
            .await;
        let _ = client.shutdown().await;
        // 事件通道由 `Inner` 持有 sender，客户端还在作用域里时不会自己关闭；
        // 等它会让一次性任务永远挂住。回合已经结束，直接中止消费任务。
        match tokio::time::timeout(std::time::Duration::from_secs(2), &mut events).await {
            Ok(_) => {}
            Err(_) => events.abort(),
        }
        let text = content
            .lock()
            .map(|buffer| buffer.clone())
            .unwrap_or_default();
        match outcome {
            Ok(_) => {
                let summary = if text.trim().is_empty() {
                    "Agent 未返回文本内容".to_string()
                } else {
                    text.chars()
                        .rev()
                        .take(400)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect()
                };
                Ok(AgentRunResult {
                    summary,
                    diff: String::new(),
                    success: !is_todo_cancelled(&request.todo_id),
                    session_id: None,
                })
            }
            Err(error) => Err(RuntimeError::todo(format!("Agent 执行失败：{error}"))),
        }
    }

    async fn cancel(&self, run_id: &str) -> RuntimeResult<()> {
        mark_todo_cancelled(run_id);
        Ok(())
    }
}

/// [`TodoMerger`] 的 Git 实现。
pub struct GitTodoMerger;

#[async_trait]
impl TodoMerger for GitTodoMerger {
    async fn merge(
        &self,
        worktree: &Path,
        branch: &str,
        base_branch: &str,
    ) -> RuntimeResult<MergeReport> {
        let target = worktree.to_path_buf();
        let branch = branch.to_string();
        let base = base_branch.to_string();
        crate::blocking_rt(move || {
            let main_root = main_worktree_root(&target).ok_or_else(|| {
                RuntimeError::todo(format!("无法定位 Worktree 的主仓库：{}", target.display()))
            })?;
            // 0. 主仓库必须停在目标分支上，否则「合并进 base」就是一句空话。
            let main_repo = agents_git::GitRepo::open(&main_root)
                .map_err(|error| RuntimeError::todo(format!("打开主仓库失败：{error}")))?;
            if let Ok(Some(current)) = main_repo.current_branch() {
                if current != base {
                    return Err(RuntimeError::todo(format!(
                        "主仓库当前在分支 `{current}`，与合并目标 `{base}` 不一致：请先切回目标分支"
                    )));
                }
            }
            // 1. 在 worktree 里把所有改动提交（有改动才提交）。
            let worktree_repo = agents_git::GitRepo::open(&target)
                .map_err(|error| RuntimeError::todo(format!("打开 Worktree 失败：{error}")))?;
            let clean = worktree_repo
                .is_clean()
                .map_err(|error| RuntimeError::todo(format!("读取 Worktree 状态失败：{error}")))?;
            if !clean {
                worktree_repo
                    .stage_all()
                    .map_err(|error| RuntimeError::todo(format!("暂存失败：{error}")))?;
                let message = format!("agents: 合并待办分支 {branch}");
                worktree_repo
                    .commit(&message, false)
                    .map_err(|error| RuntimeError::todo(format!("提交失败：{error}")))?;
            }
            // 2. 回到主仓库合并（--no-ff 保留任务分支的边界）。
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&main_root)
                .arg("merge")
                .arg("--no-ff")
                .arg("-m")
                .arg(format!("agents: 合并 {branch}"))
                .arg(&branch)
                .output()
                .map_err(|error| RuntimeError::todo(format!("执行 git merge 失败：{error}")))?;
            if output.status.success() {
                return Ok(MergeReport {
                    merged: true,
                    conflict: None,
                });
            }
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            // 失败时把主仓库恢复到干净状态，避免留下半合并的索引。
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&main_root)
                .arg("merge")
                .arg("--abort")
                .output();
            Ok(MergeReport {
                merged: false,
                conflict: Some(if stderr.is_empty() { stdout } else { stderr }),
            })
        })
        .await
    }
}

/// 当前分支（读不到时回落 `main`）。
pub fn current_branch(root: &Path) -> Option<String> {
    agents_git::GitRepo::open(root)
        .ok()
        .and_then(|repo| repo.current_branch().ok().flatten())
}

/// 构造待办运行器。
pub fn build_todo_runner(
    services: &Services,
    max_parallel: usize,
    base_branch: String,
) -> Result<TodoRunner, String> {
    let worktree_root = services
        .env
        .ensure_worktree_root()
        .map_err(|error| format!("无法创建 worktree 根目录：{error}"))?;
    let config = TodoRunnerConfig {
        max_parallel: max_parallel.max(1),
        base_branch,
        branch_prefix: "agents/todo-".to_string(),
        keep_worktree_on_failure: false,
        run_timeout_ms: None,
    };
    TodoRunner::new(
        Arc::new(DbTodoStore::new(services.repos.clone())),
        Arc::new(GitWorktreeProvisioner::new(worktree_root)),
        Arc::new(AcpAgentExecutor::new(services.clone())),
        Arc::new(GitTodoMerger),
        config,
    )
    .map_err(|error| error.to_string())
}

/// [`ComputerUseBackend`] 的 macOS 实现（AppleScript / System Events）。
///
/// 这是真正的键鼠注入，不是占位：`click` / `type_text` / `key` 三条路径都走
/// `osascript`。边界情况（Windows、AppleScript 权限未授予）会返回
/// `CapabilityDisabled` / `Unsupported` 并带中文原因，而不是假装成功。
///
/// 安全约束：调用方（`BrowserController`）只在插件显式打开 Computer Use 时
/// 才会用到它；daemon 侧的 `OpenInBrowser` 不启用。
pub struct SystemComputerUseBackend {
    runner: Arc<dyn OfficeCommandRunner>,
}

impl Default for SystemComputerUseBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemComputerUseBackend {
    /// 用真实的系统命令执行器构造。
    pub fn new() -> Self {
        Self {
            runner: Arc::new(OfficeCommandRunnerImpl::new()),
        }
    }

    /// 用注入的执行器构造（测试用）。
    pub fn with_runner(runner: Arc<dyn OfficeCommandRunner>) -> Self {
        Self { runner }
    }

    fn script(action: &ComputerAction) -> RuntimeResult<String> {
        match action {
            ComputerAction::Click { x, y } => Ok(format!(
                "tell application \"System Events\" to click at {{{}, {}}}",
                x.round(),
                y.round()
            )),
            ComputerAction::TypeText { text } => Ok(format!(
                "tell application \"System Events\" to keystroke \"{}\"",
                escape_applescript(text)
            )),
            ComputerAction::Key { key } => {
                let (code, modifiers) = parse_key(key)?;
                let mut script = String::from("tell application \"System Events\" to key code ");
                script.push_str(&code.to_string());
                if !modifiers.is_empty() {
                    script.push_str(" using {");
                    script.push_str(&modifiers.join(", "));
                    script.push('}');
                }
                Ok(script)
            }
            ComputerAction::Scroll { .. } => Err(RuntimeError::Unsupported(
                "当前 Computer Use 后端不支持滚动：请改用 page_down 按键".to_string(),
            )),
        }
    }
}

fn escape_applescript(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 把 `Cmd+Shift+K` 这类组合键拆成 AppleScript 的 key code + 修饰键。
fn parse_key(key: &str) -> RuntimeResult<(u16, Vec<&'static str>)> {
    let mut modifiers = Vec::new();
    let mut main = key.trim();
    while let Some((head, rest)) = main.split_once('+') {
        match head.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" => modifiers.push("command down"),
            "shift" => modifiers.push("shift down"),
            "alt" | "option" => modifiers.push("option down"),
            "ctrl" | "control" => modifiers.push("control down"),
            other => {
                return Err(RuntimeError::Unsupported(format!(
                    "无法识别的修饰键 `{other}`（支持 Cmd/Shift/Alt/Ctrl）"
                )));
            }
        }
        main = rest;
    }
    let code = match main.trim().to_ascii_lowercase().as_str() {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" => 49,
        "escape" | "esc" => 53,
        "backspace" | "delete" => 51,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "page_down" | "pagedown" => 121,
        "page_up" | "pageup" => 116,
        "home" => 115,
        "end" => 119,
        other => {
            return Err(RuntimeError::Unsupported(format!(
                "无法识别的按键 `{other}`（支持方向键/回车/Tab/空格/Esc 等）"
            )));
        }
    };
    Ok((code, modifiers))
}

#[async_trait]
impl ComputerUseBackend for SystemComputerUseBackend {
    async fn perform(&self, action: &ComputerAction) -> RuntimeResult<ComputerUseReport> {
        if !cfg!(target_os = "macos") {
            return Err(RuntimeError::CapabilityDisabled(
                "Computer Use 目前只在 macOS 上实现（AppleScript / System Events）".to_string(),
            ));
        }
        let script = Self::script(action)?;
        let runner = Arc::clone(&self.runner);
        let output =
            crate::blocking_rt(move || runner.run("osascript", &["-e".to_string(), script]))
                .await?;
        if !output.success() {
            return Err(RuntimeError::Unsupported(format!(
                "osascript 执行失败：{}",
                output.stderr.trim()
            )));
        }
        Ok(ComputerUseReport {
            action: action.kind().to_string(),
            performed: true,
            detail: action.describe(),
        })
    }
}

/// 构造 Agent 注册表：26 个内置预设 + 数据库里的自定义 Agent。
///
/// 自定义 Agent 是真实能力（不是测试脚手架）：用户在设置里配好命令后，新建会话
/// 的 Agent 下拉里就应该出现它。这里把 `custom_agents` 表的行翻译成
/// [`agents_acp::CustomAgentSpec`]，校验失败只跳过该条（并在 stderr 说明原因），
/// 不让一条坏配置拖垮整个注册表。
pub fn build_registry(db: &agents_db::Db) -> agents_acp::AgentRegistry {
    let mut registry = agents_acp::AgentRegistry::builtin();
    let repo = agents_db::CustomAgentRepo::new(db.clone());
    let rows = match repo.list(0, 200) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("melody.agents：读取自定义 Agent 失败：{error}");
            return registry;
        }
    };
    for row in rows {
        let spec = match custom_spec_from_row(&row) {
            Ok(spec) => spec,
            Err(error) => {
                eprintln!(
                    "melody.agents：自定义 Agent `{}` 读取失败，已跳过：{error}",
                    row.id
                );
                continue;
            }
        };
        if let Err(error) = registry.register_custom(spec) {
            eprintln!(
                "melody.agents：自定义 Agent `{}` 无效，已跳过：{error}",
                row.id
            );
        }
    }
    registry
}

/// 数据库行 → `CustomAgentSpec`（注册表与安装/升级探测共用同一套解析）。
fn custom_spec_from_row(
    row: &agents_db::CustomAgent,
) -> agents_acp::AcpResult<agents_acp::CustomAgentSpec> {
    let args: Vec<String> = row
        .args_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let env: std::collections::BTreeMap<String, String> = row
        .env_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let distribution = row
        .distribution_json
        .as_deref()
        .map(|text| {
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|error| agents_acp::AcpError::registry(format!("分发表无法解析：{error}")))
        })
        .transpose()?
        .map(|value| agents_acp::Distribution::from_json(&value))
        .transpose()?;
    Ok(agents_acp::CustomAgentSpec {
        id: row.id.clone(),
        name: row.name.clone(),
        description: String::new(),
        command: row.command.clone(),
        args,
        env,
        distribution,
        website: String::new(),
        docs_url: String::new(),
    })
}

/// 数据库行 → 已校验的 `AgentPreset`（新创建、还没进注册表的自定义 Agent 用）。
pub fn preset_from_custom_row(
    row: &agents_db::CustomAgent,
) -> agents_acp::AcpResult<agents_acp::AgentPreset> {
    custom_spec_from_row(row)?.into_preset()
}

/// 给 `Bridge` / `Server` 用的默认并发（与 settings 默认值一致）。
pub const DEFAULT_MAX_PARALLEL: usize = 4;
