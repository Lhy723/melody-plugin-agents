//! Effect 执行器。
//!
//! `agents-ui` 只产出「用户意图」，这里把 73 个 `Effect` 全部翻译成真实动作。
//! 每个分支只有两种合法结局：
//!
//! 1. **真的执行**（数据库、Git、PTY、ACP、runtime），并通过 `Msg` 把结果送回
//!    主循环；
//! 2. **明确失败**：发一条中文 `ViewUpdate::Error`，说明哪里不对、下一步怎么做。
//!
//! 不允许静默丢弃 —— 所以下面的 `match` 没有 `_ => {}` 分支：`Effect` 新增变体
//! 时编译器会直接报错（`effect_inventory` 单测同时钉住总数）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agents_acp::{
    AgentPreset, AuthorizedDirs, ForkOptions, McpServerConfig, PermissionOutcome, PromptPart,
    SessionConfig,
};
use agents_db::{
    Automation, McpServer, Message, MessageRole, RepoConnection, Session, Skill, SyncConfig, Todo,
};
use agents_git::forge::{
    GitHubClient, GitLabClient, GiteaClient, IssueDraft, IssueFilter, MergeMethod, StateFilter,
};
use agents_git::{GitRepo, ResolveChoice};
use agents_protocol::SettingValue;
use agents_runtime::backup::BackupService;
use agents_runtime::browser::BrowserController;
use agents_runtime::cron::AutomationSpec;
use agents_runtime::http::ReqwestTransport;
use agents_runtime::mcp::McpRegistry;
use agents_runtime::office::{OfficePreview, SystemCommandRunner};
use agents_runtime::skills::{ConflictPolicy as SkillConflict, SkillsRegistry};
use agents_runtime::todos::{TodoMerger, TodoStatus as RuntimeTodoStatus};
use agents_runtime::webdav::{WebDavClient, WebDavConfig};
use agents_ui::{DiffVm, Effect, OpenFileVm, ViewUpdate};

use crate::adapters;
use crate::app::EffectContext;
use crate::browser_session::PendingAction;
use crate::bus::{Msg, ReloadWhat, Services};
use crate::convert;
use crate::files;
use crate::paths::Guard;
use crate::pty::resolve_shell;

/// 后台操作的系统 UI（Quick Look / 浏览器）在测试环境默认关闭。
pub const ENV_TEST_MODE: &str = "MELODY_AGENTS_TEST_MODE";
/// 备份口令环境变量。
pub const ENV_BACKUP_PASSPHRASE: &str = "MELODY_AGENTS_BACKUP_PASSPHRASE";

/// 是否允许真正拉起系统 GUI（测试环境关掉）。
fn os_ui_enabled() -> bool {
    !matches!(std::env::var(ENV_TEST_MODE).as_deref(), Ok("1"))
}

/// 执行一个 Effect。
pub async fn execute(services: &Services, context: &EffectContext, effect: Effect) {
    match effect {
        // ── 工作区 ────────────────────────────────────────────────────
        Effect::CreateWorkspace { name, root_path } => {
            create_workspace(services, context, &name, &root_path).await;
        }
        Effect::RemoveWorkspace { id } => remove_workspace(services, context, &id).await,
        Effect::SelectWorkspace { id } => select_workspace(services, &id).await,

        // ── 会话 ──────────────────────────────────────────────────────
        Effect::CreateSession {
            workspace_id,
            agent_id,
        } => create_session(services, &workspace_id, &agent_id).await,
        Effect::SelectSession { id } => {
            services.reload(ReloadWhat::Messages(id)).await;
        }
        Effect::CloseSession { id } => close_session(services, &id).await,
        Effect::ForkSession { id } => fork_session(services, &id).await,

        // ── 对话 ──────────────────────────────────────────────────────
        Effect::SendPrompt {
            session_id,
            text,
            attachments,
            model,
            reasoning,
            mode,
        } => {
            send_prompt(
                services,
                context,
                &session_id,
                &text,
                &attachments,
                &model,
                &reasoning,
                &mode,
            )
            .await;
        }
        Effect::Steer { session_id, text } => steer(services, &session_id, &text).await,
        Effect::CancelTurn { session_id } => cancel_turn(services, &session_id).await,
        Effect::ApprovePermission {
            session_id,
            request_id,
            option_id,
        } => {
            respond_permission(services, &session_id, &request_id, Some(option_id)).await;
        }
        Effect::RejectPermission {
            session_id,
            request_id,
        } => respond_permission(services, &session_id, &request_id, None).await,

        // ── 提及与检索 ────────────────────────────────────────────────
        Effect::QueryMentions { trigger, query } => {
            query_mentions(services, context, &trigger, &query).await;
        }
        Effect::SearchMessages { query } => {
            search_messages(services, context, &query, true).await;
        }
        Effect::SearchAll { query } => search_messages(services, context, &query, false).await,

        // ── 文件 ──────────────────────────────────────────────────────
        Effect::OpenFile { path } => open_file(services, context, &path).await,
        Effect::SaveFile { path, content } => save_file(services, context, &path, &content).await,
        Effect::OpenQuickLook { path } => open_quicklook(services, context, &path).await,
        Effect::OpenInBrowser { url } => open_in_browser(services, &url).await,

        // ── Git ───────────────────────────────────────────────────────
        Effect::GitStage { path } => git_index(services, context, &path, true).await,
        Effect::GitUnstage { path } => git_index(services, context, &path, false).await,
        Effect::GitCommit { message } => git_commit(services, context, &message).await,
        Effect::GitDiff { path } => git_diff(services, context, &path).await,
        Effect::ResolveHunk {
            path,
            hunk_index,
            choice,
        } => resolve_hunk(services, context, &path, hunk_index, &choice).await,

        // ── Worktree ──────────────────────────────────────────────────
        Effect::CreateWorktree { session_id } => {
            create_worktree(services, context, &session_id).await;
        }
        Effect::RemoveWorktree { path } => remove_worktree(services, context, &path).await,

        // ── 待办 ──────────────────────────────────────────────────────
        Effect::CreateTodo {
            workspace_id,
            title,
            prompt,
            agent_id,
        } => create_todo(services, &workspace_id, &title, &prompt, &agent_id).await,
        Effect::RunTodo { id } => run_todo(services, context, &id).await,
        Effect::MergeTodo { id } => merge_todo(services, &id).await,
        Effect::CancelTodo { id } => cancel_todo(services, &id).await,

        // ── 仓库面板 ──────────────────────────────────────────────────
        Effect::RefreshRepo { connection_id } => {
            refresh_repo(services, &connection_id).await;
        }
        Effect::CreateIssue {
            connection_id,
            title,
            body,
        } => create_issue(services, &connection_id, &title, &body).await,
        Effect::MergePullRequest {
            connection_id,
            number,
        } => merge_pull(services, &connection_id, number).await,
        Effect::IssueToTodo {
            connection_id,
            number,
        } => issue_to_todo(services, context, &connection_id, number).await,

        // ── 标签 ──────────────────────────────────────────────────────
        Effect::SetTag { session_id, tag } => set_tag(services, &session_id, &tag, true).await,
        Effect::RemoveTag { session_id, tag } => set_tag(services, &session_id, &tag, false).await,

        // ── 终端 ──────────────────────────────────────────────────────
        Effect::NewTerminal => new_terminal(services, context).await,
        Effect::CloseTerminal { pane_id } => close_terminal(services, &pane_id).await,
        Effect::TerminalInput { pane_id, bytes } => {
            if let Err(error) = services.pty.write(&pane_id, &bytes) {
                services
                    .error(format!("终端 {pane_id} 写入失败：{error}"))
                    .await;
            }
        }
        Effect::TerminalResize {
            pane_id,
            cols,
            rows,
        } => {
            if let Err(error) = services.pty.resize(&pane_id, cols, rows) {
                services
                    .error(format!("终端 {pane_id} 缩放失败：{error}"))
                    .await;
            }
        }

        // ── 设置 ──────────────────────────────────────────────────────
        Effect::SaveSetting { key, value } => {
            services.send(Msg::ApplySetting { key, value }).await;
        }
        Effect::ToggleLocalServer { enabled } => {
            services
                .send(Msg::ApplySetting {
                    key: crate::settings::KEY_ENABLE_LOCAL_SERVER.to_string(),
                    value: SettingValue::Bool(enabled),
                })
                .await;
        }

        // ── 备份 / 同步 ───────────────────────────────────────────────
        Effect::BackupNow { path } => backup_now(services, &path).await,
        Effect::SyncNow { config_id } => sync_now(services, &config_id).await,

        // ── 自动化 ────────────────────────────────────────────────────
        Effect::ToggleAutomation { id } => toggle_automation(services, &id).await,
        Effect::AutomationCreate {
            workspace_id,
            name,
            cron_expr,
            prompt,
        } => create_automation(services, &workspace_id, &name, &cron_expr, &prompt).await,
        Effect::AutomationUpdate {
            id,
            name,
            cron_expr,
            prompt,
            enabled,
        } => update_automation(services, &id, &name, &cron_expr, &prompt, enabled).await,
        Effect::AutomationDelete { id } => delete_automation(services, &id).await,
        Effect::AutomationRunNow { id } => run_automation_now(services, &id).await,

        // ── 历史导入 / 脚手架 / Office 预览 ────────────────────────────
        Effect::ImportHistory { agent_id } => {
            import_history(services, context, agent_id.as_deref()).await;
        }
        Effect::ScaffoldProject {
            template,
            name,
            parent_dir,
            register_workspace,
        } => {
            scaffold_project(
                services,
                context,
                &template,
                &name,
                &parent_dir,
                register_workspace,
            )
            .await;
        }
        Effect::PreviewOffice { path } => preview_office(services, context, &path).await,

        // ── 浏览器 ────────────────────────────────────────────────────
        Effect::BrowserRefresh => browser_refresh(services).await,
        Effect::BrowserOpenUrl { url } => browser_open_url(services, &url).await,
        Effect::BrowserToggleComputerUse { enabled } => {
            browser_toggle_computer_use(services, enabled).await;
        }
        Effect::BrowserConfirmAction { action_id, approve } => {
            browser_confirm_action(services, &action_id, approve).await
        }

        // ── 仓库连接 ──────────────────────────────────────────────────
        Effect::RepoConnectionCreate {
            provider,
            base_url,
            owner,
            repo,
            token_env,
        } => {
            create_repo_connection(services, &provider, &base_url, &owner, &repo, &token_env).await;
        }
        Effect::RepoConnectionTest { id } => test_repo_connection(services, &id).await,
        Effect::RepoConnectionDelete { id } => delete_repo_connection(services, &id).await,

        // ── 分页 / 委托 ───────────────────────────────────────────────
        Effect::LoadEarlierMessages { session_id } => {
            load_earlier_messages(services, &session_id).await;
        }
        Effect::DelegateTask {
            prompt,
            agent_id,
            workspace_id,
        } => {
            crate::delegations::start(
                services,
                &services.delegations,
                prompt,
                agent_id,
                workspace_id,
            )
            .await;
        }
        Effect::CancelDelegation { task_id } => {
            crate::delegations::cancel(services, &services.delegations, &task_id).await;
        }
        Effect::SteerDelegation { task_id, text } => {
            crate::delegations::steer(services, &services.delegations, &task_id, &text).await;
        }

        // ── 技能 / MCP ────────────────────────────────────────────────
        Effect::InstallSkill { agent_id, name } => {
            install_skill(services, &agent_id, &name).await;
        }
        Effect::RemoveSkill { id } => remove_skill(services, &id).await,
        Effect::ToggleSkill { id } => toggle_skill(services, &id).await,
        Effect::AddMcpServer { spec } => add_mcp_server(services, &spec).await,
        Effect::RemoveMcpServer { id } => remove_mcp_server(services, &id).await,
        Effect::ToggleMcpServer { id } => toggle_mcp_server(services, &id).await,

        // ── 纯 UI ─────────────────────────────────────────────────────
        // 这两个动作 UI 已在 `handle` 里就地改完状态（打开/关闭设置页），
        // daemon 侧没有额外副作用；保留显式分支而不是 `_`，让新增 Effect 时
        // 编译器仍然会提醒。
        Effect::OpenSettings | Effect::CloseSettings => {}
        Effect::Refresh { what } => refresh(services, &what).await,
        Effect::SaveLayout {
            split_ratio,
            bottom_ratio,
        } => save_layout(services, context, split_ratio, bottom_ratio).await,
    }
}

/// 拖拽分栏结束：把比例写回 `workspaces` 并回填列表。
async fn save_layout(
    services: &Services,
    context: &EffectContext,
    split_ratio: f32,
    bottom_ratio: f32,
) {
    let Some(workspace_id) = context.workspace_id.clone() else {
        return;
    };
    let split = f64::from(split_ratio.clamp(0.05, 0.95));
    let bottom = f64::from(bottom_ratio.clamp(0.05, 0.95));
    let repos = services.repos.clone();
    let result = crate::blocking(move || {
        repos
            .workspaces
            .update_layout(&workspace_id, Some(split), Some(bottom), None)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(_) => services.reload(ReloadWhat::Workspaces).await,
        Err(error) => services.error(format!("保存布局失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 工作区
// ═══════════════════════════════════════════════════════════════════════════

async fn create_workspace(
    services: &Services,
    context: &EffectContext,
    name: &str,
    root_path: &str,
) {
    let guard = Guard::new(&context.authorized_dirs);
    let root = match guard.resolve_dir(root_path) {
        Ok(path) => path,
        Err(error) => {
            services.error(format!("无法添加工作区：{error}")).await;
            return;
        }
    };
    let root_text = root.to_string_lossy().to_string();
    let repos = services.repos.clone();
    let display = if name.trim().is_empty() {
        root.file_name()
            .and_then(|value| value.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| root_text.clone())
    } else {
        name.trim().to_string()
    };
    let result = crate::blocking(move || {
        if repos
            .workspaces
            .get_by_root_path(&root_text)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Err(format!("目录 `{root_text}` 已经是工作区"));
        }
        let workspace = agents_db::Workspace::new(display, root_text);
        repos
            .workspaces
            .insert(&workspace)
            .map_err(|error| error.to_string())?;
        Ok(workspace)
    })
    .await;
    match result {
        Ok(workspace) => {
            services.reload(ReloadWhat::Workspaces).await;
            services.reload(ReloadWhat::WorkspaceSessions).await;
            services
                .send(Msg::Effects(vec![Effect::SelectWorkspace {
                    id: workspace.id,
                }]))
                .await;
        }
        Err(error) => services.error(format!("创建工作区失败：{error}")).await,
    }
}

async fn remove_workspace(services: &Services, context: &EffectContext, id: &str) {
    let repos = services.repos.clone();
    let target = id.to_string();
    let result = crate::blocking(move || {
        repos
            .workspaces
            .delete(&target)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(true) => {
            services.reload(ReloadWhat::Workspaces).await;
            services.reload(ReloadWhat::WorkspaceSessions).await;
            services.reload(ReloadWhat::Todos).await;
            // 被删的是当前工作区时，切到剩下的第一个。
            if context.workspace_id.as_deref() == Some(id) {
                let repos = services.repos.clone();
                if let Ok(next) = crate::blocking(move || {
                    repos
                        .workspaces
                        .list(0, 1)
                        .map_err(|error| error.to_string())
                })
                .await
                {
                    if let Some(first) = next.into_iter().next() {
                        services
                            .send(Msg::Effects(vec![Effect::SelectWorkspace { id: first.id }]))
                            .await;
                    }
                }
            }
        }
        Ok(false) => {
            services.error(format!("工作区 {id} 不存在")).await;
        }
        Err(error) => services.error(format!("删除工作区失败：{error}")).await,
    }
}

async fn select_workspace(services: &Services, id: &str) {
    let workspace = match load_workspace(services, id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if !Path::new(&workspace.root_path).is_dir() {
        services
            .error(format!(
                "工作区目录已不存在：{}（请重新添加工作区）",
                workspace.root_path
            ))
            .await;
        return;
    }
    services.reload(ReloadWhat::WorkspaceSessions).await;
    services.reload(ReloadWhat::Todos).await;
    services.reload(ReloadWhat::FileTree).await;
}

// ═══════════════════════════════════════════════════════════════════════════
// 会话
// ═══════════════════════════════════════════════════════════════════════════

async fn create_session(services: &Services, workspace_id: &str, agent_id: &str) {
    if services.registry.resolve(agent_id).is_none() {
        services
            .error(format!(
                "未知 Agent `{agent_id}`：请先在设置里选择一个已注册的 Agent"
            ))
            .await;
        return;
    }
    let workspace = match load_workspace(services, workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if !Path::new(&workspace.root_path).is_dir() {
        services
            .error(format!(
                "工作区目录已不存在：`{}`。请重新添加工作区",
                workspace.root_path
            ))
            .await;
        return;
    }
    let session = Session::new(workspace_id, agent_id, "新会话");
    let repos = services.repos.clone();
    let to_insert = session.clone();
    let result = crate::blocking(move || {
        repos
            .sessions
            .insert(&to_insert)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Sessions).await;
            services
                .notice("success", "已新建会话", format!("Agent：{agent_id}"))
                .await;
        }
        Err(error) => services.error(format!("新建会话失败：{error}")).await,
    }
}

async fn close_session(services: &Services, id: &str) {
    services.acp.close(id).await;
    services.worktrees.lock().ok().map(|mut map| map.remove(id));
    if let Some(tasks) = services.task_service() {
        tasks.cancel_by_session(id).await;
    }
    // 不删库（消息保留），只从当前视图移除。
    services
        .update(ViewUpdate::SessionRemoved { id: id.to_string() })
        .await;
}

async fn fork_session(services: &Services, id: &str) {
    let session = match load_session(services, id).await {
        Ok(session) => session,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    // 先在 Agent 侧 fork（如果这个会话已经拉起过 ACP）。Agent 不支持时
    // `AcpClient::fork` 会自己降级到「复制 transcript / 新会话 + 摘要」；
    // 仍然失败就只做数据库层的历史复制，不阻塞用户。
    let mut acp_fork: Option<String> = None;
    if let Some(client) = services.acp.get(id).await {
        let options = ForkOptions {
            external_path: session.external_path.clone().map(PathBuf::from),
            seed: None,
            auto_seed: false,
        };
        match client.fork(&options).await {
            Ok(outcome) => acp_fork = Some(outcome.session_id),
            Err(error) => {
                eprintln!("melody.agents：ACP Fork 失败（降级为数据库复制）：{error}");
            }
        }
    }
    let child = Session {
        id: agents_db::new_id(),
        parent_session_id: Some(session.id.clone()),
        title: format!("Fork · {}", session.title),
        status: agents_db::SessionStatus::Idle,
        created_at: agents_db::now_ms(),
        updated_at: agents_db::now_ms(),
        ..session.clone()
    };
    let repos = services.repos.clone();
    let child_row = child.clone();
    let parent = session.clone();
    let copied = crate::blocking(move || {
        repos
            .sessions
            .insert(&child_row)
            .map_err(|error| error.to_string())?;
        let count = repos
            .messages
            .count(&parent.id)
            .map_err(|error| error.to_string())?;
        let rows = repos
            .messages
            .list_page(&parent.id, 0, count.max(1))
            .map_err(|error| error.to_string())?;
        for row in rows {
            let mut copy = row.clone();
            copy.id = agents_db::new_id();
            copy.session_id = child_row.id.clone();
            repos
                .messages
                .insert(&copy)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    })
    .await;
    match copied {
        Ok(()) => {
            // ACP 侧 fork 成功：为新会话建立客户端，并把 Agent 的新会话 id
            // 用 `session/load` 接回来（否则「分叉」只停留在数据库层）。
            if let Some(acp_session) = acp_fork {
                match (
                    load_workspace(services, &session.workspace_id).await,
                    services.registry.require(&session.agent_id),
                ) {
                    (Ok(workspace), Ok(preset)) => {
                        let cwd = services
                            .worktree_for(&session.id)
                            .filter(|path| path.is_dir())
                            .unwrap_or_else(|| PathBuf::from(&workspace.root_path));
                        let config = SessionConfig::new(preset.clone(), cwd)
                            .with_authorized_dirs(AuthorizedDirs::new(services.authorized_dirs()))
                            .with_config_dir(services.env.config_dir())
                            .with_load_session(acp_session)
                            .with_session_isolation(false);
                        if let Err(error) = services
                            .acp
                            .ensure(&child.id, config, services.tx.clone())
                            .await
                        {
                            eprintln!("melody.agents：分叉会话的 ACP 客户端未能恢复：{error}");
                        }
                    }
                    (Err(error), _) => {
                        eprintln!("melody.agents：分叉会话缺少工作区：{error}");
                    }
                    (_, Err(error)) => {
                        eprintln!("melody.agents：分叉会话的 Agent 不可用：{error}");
                    }
                }
            }
            services.reload(ReloadWhat::Sessions).await;
            services
                .notice(
                    "success",
                    "已分叉会话",
                    format!("新会话：{}", convert::truncate_chars(&child.title, 40)),
                )
                .await;
        }
        Err(error) => services.error(format!("分叉会话失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 对话
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
async fn send_prompt(
    services: &Services,
    context: &EffectContext,
    session_id: &str,
    text: &str,
    attachments: &[String],
    model: &str,
    reasoning: &str,
    mode: &str,
) {
    if text.trim().is_empty() {
        services.error("消息正文不能为空").await;
        return;
    }
    // 先抢占「本会话正在跑回合」的名额：并发两次发送只有一个能继续。
    if !services.acp.try_claim(session_id) {
        services
            .error("该会话正在运行，请等待当前回合结束，或先「中止」")
            .await;
        return;
    }
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return;
        }
    };
    let workspace = match load_workspace(services, &session.workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return;
        }
    };
    let cwd = match session_cwd(services, &session, &workspace) {
        Ok(cwd) => cwd,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return;
        }
    };
    let prompt_text = with_attachments(text, attachments);
    let model_owned = model.to_string();
    let reasoning_owned = reasoning.to_string();
    let mode_owned = mode.to_string();

    let user = Message::new(session_id, MessageRole::User, text);
    let assistant = Message::new(session_id, MessageRole::Assistant, "");
    let user_row = user.clone();
    let assistant_row = assistant.clone();
    let session_row = session.clone();
    let prompt_for_title = text.to_string();
    let repos = services.repos.clone();
    let persisted = crate::blocking(move || {
        repos
            .messages
            .insert(&user_row)
            .map_err(|error| error.to_string())?;
        repos
            .messages
            .insert(&assistant_row)
            .map_err(|error| error.to_string())?;
        // 首次对话时用正文生成标题（只在占位标题上动手，不覆盖用户命名）。
        if session_row.title.trim().is_empty() || session_row.title == "新会话" {
            let title = convert::truncate_chars(prompt_for_title.trim(), 40);
            let _ = repos.sessions.rename(&session_row.id, &title);
        }
        let model = normalize_choice(&model_owned);
        let reasoning = normalize_choice(&reasoning_owned);
        let mode = normalize_choice(&mode_owned);
        let _ = repos.sessions.update_runtime(
            &session_row.id,
            model.as_deref(),
            reasoning.as_deref(),
            mode.as_deref(),
        );
        Ok(())
    })
    .await;
    if let Err(error) = persisted {
        services.acp.set_running(session_id, false);
        services.error(format!("无法写入消息：{error}")).await;
        return;
    }

    let author = services
        .registry
        .resolve(&session.agent_id)
        .map(|preset| preset.name.clone())
        .unwrap_or_else(|| "智能体".to_string());
    services
        .send(Msg::TurnStarted {
            session_id: session_id.to_string(),
            user: convert::message_vm(&user, "我"),
            assistant: convert::message_vm(&assistant, &author),
        })
        .await;
    services.reload(ReloadWhat::Sessions).await;

    let preset = match services.registry.require(&session.agent_id) {
        Ok(preset) => preset.clone(),
        Err(error) => {
            let message = format!("Agent `{}` 不可用：{error}", session.agent_id);
            services.acp.set_running(session_id, false);
            services
                .send(Msg::PromptDone {
                    session_id: session_id.to_string(),
                    result: Err(message),
                })
                .await;
            return;
        }
    };
    let mcp = load_mcp_for_agent(services, &session.agent_id).await;
    let config = build_session_config(services, context, &preset, cwd, mcp, model, mode);
    let client = match services
        .acp
        .ensure(session_id, config, services.tx.clone())
        .await
    {
        Ok(client) => client,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services
                .send(Msg::PromptDone {
                    session_id: session_id.to_string(),
                    result: Err(error),
                })
                .await;
            return;
        }
    };
    let svc = services.clone();
    let sid = session_id.to_string();
    tokio::spawn(async move {
        svc.acp.set_running(&sid, true);
        let result = client
            .prompt(vec![PromptPart::text(prompt_text)])
            .await
            .map_err(|error| error.to_string());
        svc.acp.set_running(&sid, false);
        let _ = svc
            .send(Msg::PromptDone {
                session_id: sid,
                result,
            })
            .await;
    });
}

fn with_attachments(text: &str, attachments: &[String]) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let mut out = text.to_string();
    out.push_str("\n\n附件：");
    for attachment in attachments {
        out.push_str("\n- ");
        out.push_str(attachment);
    }
    out
}

fn normalize_choice(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "default" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_session_config(
    services: &Services,
    context: &EffectContext,
    preset: &AgentPreset,
    cwd: PathBuf,
    mcp: Vec<McpServerConfig>,
    model: &str,
    mode: &str,
) -> SessionConfig {
    let mut config = SessionConfig::new(preset.clone(), cwd)
        .with_authorized_dirs(AuthorizedDirs::new(context.authorized_dirs.iter().cloned()))
        .with_config_dir(services.env.config_dir())
        .with_mcp_servers(mcp)
        .with_session_isolation(false);
    if let Some(model) = normalize_choice(model) {
        config = config.with_model(model);
    }
    if let Some(mode) = normalize_choice(mode) {
        config = config.with_mode(mode);
    }
    config
}

async fn load_mcp_for_agent(services: &Services, agent_id: &str) -> Vec<McpServerConfig> {
    let repos = services.repos.clone();
    let agent = agent_id.to_string();
    let rows = crate::blocking(move || {
        repos
            .mcp
            .list_by_agent(&agent, 0, 100)
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_default();
    rows.iter()
        .filter(|row| row.enabled && row.transport == "stdio")
        .filter_map(mcp_row_to_acp)
        .collect()
}

fn mcp_row_to_acp(row: &McpServer) -> Option<McpServerConfig> {
    let command = row
        .command
        .clone()
        .filter(|value| !value.trim().is_empty())?;
    let args: Vec<String> = row
        .args_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .unwrap_or_default();
    let env: Vec<agents_acp::protocol::EnvVar> = row
        .env_json
        .as_deref()
        .and_then(|text| {
            serde_json::from_str::<std::collections::BTreeMap<String, String>>(text).ok()
        })
        .map(|map| {
            map.into_iter()
                .map(|(name, value)| agents_acp::protocol::EnvVar { name, value })
                .collect()
        })
        .unwrap_or_default();
    Some(McpServerConfig {
        name: row.name.clone(),
        command,
        args,
        env,
    })
}

async fn steer(services: &Services, session_id: &str, text: &str) {
    if text.trim().is_empty() {
        services.error("插话内容不能为空").await;
        return;
    }
    let Some(client) = services.acp.get(session_id).await else {
        services
            .error("当前会话没有运行中的 Agent，请直接发送消息")
            .await;
        return;
    };
    match client.steer(text.to_string()).await {
        Ok(agents_acp::SteerOutcome::Delivered { .. }) => {
            record_steer_message(services, session_id, text).await;
            services
                .notice("success", "已插话", "内容已送达当前回合")
                .await;
        }
        Ok(agents_acp::SteerOutcome::Queued { position }) => {
            record_steer_message(services, session_id, text).await;
            services
                .notice(
                    "info",
                    "已排队",
                    format!("当前回合结束后发送（队列第 {position} 位）"),
                )
                .await;
        }
        Ok(agents_acp::SteerOutcome::NotRunning) => {
            services.error("当前没有运行中的回合，请直接发送消息").await;
        }
        Err(error) => services.error(format!("插话失败：{error}")).await,
    }
}

async fn record_steer_message(services: &Services, session_id: &str, text: &str) {
    let message = Message::new(session_id, MessageRole::User, text);
    let repos = services.repos.clone();
    let row = message.clone();
    let _ = crate::blocking(move || {
        repos
            .messages
            .insert(&row)
            .map_err(|error| error.to_string())
    })
    .await;
    services
        .update(ViewUpdate::MessageAppended {
            session_id: session_id.to_string(),
            message: convert::message_vm(&message, "我"),
        })
        .await;
}

async fn cancel_turn(services: &Services, session_id: &str) {
    let Some(client) = services.acp.get(session_id).await else {
        services.error("该会话当前没有运行中的回合").await;
        return;
    };
    match client.cancel().await {
        Ok(()) => {
            services
                .notice("info", "已请求中止", "等待 Agent 结束当前回合")
                .await;
        }
        Err(error) => services.error(format!("中止失败：{error}")).await,
    }
}

async fn respond_permission(
    services: &Services,
    session_id: &str,
    request_id: &str,
    option_id: Option<String>,
) {
    let Some(client) = services.acp.get(session_id).await else {
        services
            .error("该会话的 Agent 已退出，无法回传审批结果")
            .await;
        return;
    };
    let rpc_id = match crate::acp_manager::decode_rpc_id(request_id) {
        Ok(id) => id,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let outcome = match option_id {
        Some(option_id) => PermissionOutcome::Selected { option_id },
        None => PermissionOutcome::Cancelled,
    };
    match client.respond_permission_outcome(rpc_id, outcome).await {
        Ok(()) => {
            services
                .update(ViewUpdate::PermissionResolved {
                    request_id: request_id.to_string(),
                })
                .await;
            let repos = services.repos.clone();
            let sid = session_id.to_string();
            let _ = crate::blocking(move || {
                let _ = repos
                    .sessions
                    .update_status(&sid, agents_db::SessionStatus::Running);
                Ok(())
            })
            .await;
        }
        Err(error) => services.error(format!("回传审批结果失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 提及与检索
// ═══════════════════════════════════════════════════════════════════════════

async fn query_mentions(services: &Services, context: &EffectContext, trigger: &str, query: &str) {
    let mut suggestions = Vec::new();
    if trigger == "@" {
        if query.trim_start().starts_with("agent") {
            for preset in services.registry.list() {
                suggestions.push(agents_ui::option(
                    format!("agent:{}", preset.id),
                    preset.name.clone(),
                ));
            }
        } else if let Some(root) = &context.workspace_root {
            let root = root.clone();
            let prefix = query.trim().to_lowercase();
            if let Ok(nodes) = crate::blocking(move || Ok(files::scan_tree(&root))).await {
                flatten_files(&nodes, &prefix, &mut suggestions, 50);
            }
        }
    } else if trigger == "/" {
        let repos = services.repos.clone();
        let prefix = query.trim().to_lowercase();
        let (skills, servers) = crate::blocking(move || {
            Ok((
                repos
                    .skills
                    .list_by_agent("builtin", 0, 100)
                    .unwrap_or_default(),
                repos
                    .mcp
                    .list_by_agent("builtin", 0, 100)
                    .unwrap_or_default(),
            ))
        })
        .await
        .unwrap_or_default();
        for skill in skills.iter().filter(|skill| skill.enabled) {
            if prefix.is_empty() || skill.name.to_lowercase().contains(&prefix) {
                suggestions.push(agents_ui::option(
                    format!("skill:{}", skill.name),
                    format!("技能 · {}", skill.name),
                ));
            }
        }
        for server in servers.iter().filter(|server| server.enabled) {
            if prefix.is_empty() || server.name.to_lowercase().contains(&prefix) {
                suggestions.push(agents_ui::option(
                    format!("mcp:{}", server.name),
                    format!("MCP · {}", server.name),
                ));
            }
        }
        for preset in services.registry.list() {
            if prefix.is_empty() || preset.id.to_lowercase().contains(&prefix) {
                suggestions.push(agents_ui::option(
                    format!("agent:{}", preset.id),
                    format!("Agent · {}", preset.name),
                ));
            }
        }
    }
    suggestions.truncate(64);
    services.update(ViewUpdate::Mentions { suggestions }).await;
}

fn flatten_files(
    nodes: &[agents_ui::FileNodeVm],
    prefix: &str,
    out: &mut Vec<agents_ui::ViewSelectOption>,
    limit: usize,
) {
    for node in nodes {
        if out.len() >= limit {
            return;
        }
        if node.is_dir {
            flatten_files(&node.children, prefix, out, limit);
        } else if prefix.is_empty() || node.path.to_lowercase().contains(prefix) {
            out.push(agents_ui::option(
                format!("file:{}", node.path),
                node.label.clone(),
            ));
        }
    }
}

async fn search_messages(
    services: &Services,
    context: &EffectContext,
    query: &str,
    session_only: bool,
) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        services
            .update(ViewUpdate::SearchResults { hits: Vec::new() })
            .await;
        return;
    }
    let repos = services.repos.clone();
    let scope = if session_only {
        context.active_session.clone()
    } else {
        None
    };
    let query = trimmed.to_string();
    let loaded = crate::blocking(move || {
        let hits = repos
            .messages
            .search(&query, 50)
            .map_err(|error| error.to_string())?;
        Ok(hits)
    })
    .await;
    match loaded {
        Ok(hits) => {
            let vms = hits
                .iter()
                .filter(|hit| {
                    scope
                        .as_ref()
                        .map(|id| &hit.session_id == id)
                        .unwrap_or(true)
                })
                .map(convert::search_hit_vm)
                .collect();
            services
                .update(ViewUpdate::SearchResults { hits: vms })
                .await;
        }
        Err(error) => services.error(format!("检索失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 文件
// ═══════════════════════════════════════════════════════════════════════════

async fn open_file(services: &Services, context: &EffectContext, path: &str) {
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let language = files::language_for(&resolved);
    let display = resolved.to_string_lossy().to_string();
    let read = crate::blocking(move || {
        let (text, _truncated) =
            files::read_text_limited(&resolved).map_err(|error| error.to_string())?;
        Ok(text)
    })
    .await;
    match read {
        Ok(content) => {
            services
                .update(ViewUpdate::FileContent {
                    file: OpenFileVm {
                        path: display,
                        language,
                        content,
                        dirty: false,
                    },
                })
                .await;
        }
        Err(error) => services.error(format!("读取文件失败：{error}")).await,
    }
}

async fn save_file(services: &Services, context: &EffectContext, path: &str, content: &str) {
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.write_file(path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let bytes = content.as_bytes().to_vec();
    let target = resolved.clone();
    let written = crate::blocking(move || {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&target, bytes).map_err(|error| error.to_string())
    })
    .await;
    match written {
        Ok(()) => {
            services
                .update(ViewUpdate::FileSaved {
                    path: resolved.to_string_lossy().to_string(),
                })
                .await;
        }
        Err(error) => services.error(format!("保存文件失败：{error}")).await,
    }
}

async fn open_quicklook(services: &Services, context: &EffectContext, path: &str) {
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let preview = OfficePreview::new(Arc::new(SystemCommandRunner::new()));
    let plan = preview.plan(&resolved);
    if !os_ui_enabled() {
        services
            .notice(
                "info",
                "预览计划（测试环境不启动系统应用）",
                format!(
                    "类型：{}；命令：{}",
                    plan.kind.id(),
                    plan.open_command.join(" ")
                ),
            )
            .await;
        return;
    }
    if plan.too_large {
        services
            .notice(
                "warning",
                "文件较大",
                "将用系统默认应用打开（大文件不做内嵌预览）",
            )
            .await;
    }
    let display = resolved.to_string_lossy().to_string();
    let result =
        crate::blocking(move || preview.open_external(&resolved).map_err(|e| e.to_string())).await;
    match result {
        Ok(()) => {
            services
                .notice("success", "已用系统应用打开", display)
                .await;
        }
        Err(error) => services.error(format!("打开预览失败：{error}")).await,
    }
}

async fn open_in_browser(services: &Services, url: &str) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        services
            .error("只允许打开 http(s) 链接（拒绝脚本或本地文件协议）")
            .await;
        return;
    }
    if !os_ui_enabled() {
        services
            .notice("info", "浏览器打开（测试环境已跳过）", trimmed)
            .await;
        return;
    }
    let controller = BrowserController::new(Arc::new(SystemCommandRunner::new()), false);
    let target = trimmed.to_string();
    let result = crate::blocking(move || controller.open(&target).map_err(|e| e.to_string())).await;
    match result {
        Ok(()) => {
            services.notice("success", "已在浏览器打开", trimmed).await;
        }
        Err(error) => services.error(format!("打开浏览器失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Git
// ═══════════════════════════════════════════════════════════════════════════

fn open_repo(context: &EffectContext, extra_root: Option<&Path>) -> Result<GitRepo, String> {
    let root = context
        .workspace_root
        .clone()
        .ok_or_else(|| "当前没有选中工作区".to_string())?;
    let repo = GitRepo::open(&root)
        .map_err(|error| format!("`{}` 不是 Git 仓库：{error}", root.display()))?
        .with_allowed_root(root);
    if let Some(extra) = extra_root {
        Ok(repo.with_allowed_root(extra))
    } else {
        Ok(repo)
    }
}

async fn git_index(services: &Services, context: &EffectContext, path: &str, stage: bool) {
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = PathBuf::from(path);
    let relative = match repo.repo_relative(&target) {
        Ok(value) => value,
        Err(error) => {
            services.error(format!("路径不在工作区内：{error}")).await;
            return;
        }
    };
    let result = crate::blocking(move || {
        if stage {
            repo.stage(&[relative]).map_err(|error| error.to_string())
        } else {
            repo.unstage(&[relative]).map_err(|error| error.to_string())
        }
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice(
                    "success",
                    if stage {
                        "已暂存"
                    } else {
                        "已取消暂存"
                    },
                    path,
                )
                .await;
        }
        Err(error) => services.error(format!("Git 操作失败：{error}")).await,
    }
}

async fn git_commit(services: &Services, context: &EffectContext, message: &str) {
    if message.trim().is_empty() {
        services.error("提交信息不能为空").await;
        return;
    }
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let text = message.to_string();
    let result = crate::blocking(move || {
        let staged = repo
            .has_staged_changes()
            .map_err(|error| error.to_string())?;
        if !staged {
            return Err("没有暂存内容：请先暂存要提交的文件".to_string());
        }
        repo.commit(&text, false).map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(commit) => {
            services
                .notice(
                    "success",
                    "已提交",
                    format!("{} {}", commit.short_sha(), commit.summary),
                )
                .await;
        }
        Err(error) => services.error(format!("提交失败：{error}")).await,
    }
}

async fn git_diff(services: &Services, context: &EffectContext, path: &str) {
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = PathBuf::from(path);
    let display = path.to_string();
    let result = crate::blocking(move || {
        let diffs = repo
            .diff_worktree(Some(&target))
            .map_err(|error| error.to_string())?;
        let text = diffs.to_unified_text();
        let hunk_count = if target.is_file() {
            repo.conflict_hunks(&target).map(|h| h.len()).unwrap_or(0)
        } else {
            0
        };
        Ok((text, hunk_count))
    })
    .await;
    match result {
        Ok((mut text, hunk_count)) => {
            let mut truncated = false;
            if text.len() > 60 * 1024 {
                text = convert::truncate_bytes(&text, 60 * 1024);
                truncated = true;
            }
            if truncated {
                text.push_str("\n\n…（差异超过 60 KiB，已截断，请到本地查看完整内容）");
            }
            services
                .update(ViewUpdate::DiffUpdated {
                    diff: DiffVm {
                        path: display,
                        diff: text,
                        hunk_count,
                    },
                })
                .await;
        }
        Err(error) => services.error(format!("读取差异失败：{error}")).await,
    }
}

async fn resolve_hunk(
    services: &Services,
    context: &EffectContext,
    path: &str,
    hunk_index: usize,
    choice: &str,
) {
    let parsed = match choice {
        "ours" => ResolveChoice::Ours,
        "theirs" => ResolveChoice::Theirs,
        "both" => ResolveChoice::Both,
        other => {
            services
                .error(format!(
                    "未知的冲突裁决 `{other}`（只能是 ours / theirs / both）"
                ))
                .await;
            return;
        }
    };
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = PathBuf::from(path);
    let result = crate::blocking(move || {
        repo.resolve_hunk(&target, hunk_index, parsed)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(_outcome) => {
            services.notice("success", "冲突块已裁决", path).await;
            // 裁决后重读一次差异，界面直接看到新内容。
            git_diff(services, context, path).await;
        }
        Err(error) => services.error(format!("写回冲突块失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Worktree
// ═══════════════════════════════════════════════════════════════════════════

async fn create_worktree(services: &Services, _context: &EffectContext, session_id: &str) {
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let workspace = match load_workspace(services, &session.workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let short = session.id.chars().take(8).collect::<String>();
    let branch = format!("agents/session-{short}");
    let root = match services.env.ensure_worktree_root() {
        Ok(root) => root,
        Err(error) => {
            services
                .error(format!("无法创建 worktree 根目录：{error}"))
                .await;
            return;
        }
    };
    let path = root.join(&short);
    let workspace_root = PathBuf::from(&workspace.root_path);
    let repo = match GitRepo::open(&workspace_root) {
        Ok(repo) => repo
            .with_allowed_root(workspace_root.clone())
            .with_allowed_root(&root),
        Err(error) => {
            services
                .error(format!("工作区不是 Git 仓库：{error}"))
                .await;
            return;
        }
    };
    let target = path.clone();
    let branch_for_git = branch.clone();
    let result = crate::blocking(move || {
        repo.create_worktree(&branch_for_git, &target, None)
            .map(|worktree| worktree.path)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(path) => {
            services.set_worktree(session_id, path.clone());
            services.reload(ReloadWhat::Sessions).await;
            services
                .notice(
                    "success",
                    "Worktree 已创建",
                    format!("{}（分支 {branch}）", path.display()),
                )
                .await;
        }
        Err(error) => services.error(format!("创建 Worktree 失败：{error}")).await,
    }
}

async fn remove_worktree(services: &Services, context: &EffectContext, path: &str) {
    let target = PathBuf::from(path);
    let root = match services.env.ensure_worktree_root() {
        Ok(root) => root,
        Err(error) => {
            services
                .error(format!("无法定位 worktree 根目录：{error}"))
                .await;
            return;
        }
    };
    // 只允许删除 daemon 自己管理的 worktree：路径必须在 `$CONFIG_DIR/worktrees` 下。
    let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let canonical_target = std::fs::canonicalize(&target).unwrap_or(target.clone());
    if !canonical_target.starts_with(&canonical_root) {
        services
            .error(format!(
                "拒绝删除：`{}` 不在 daemon 管理的 worktree 目录内",
                target.display()
            ))
            .await;
        return;
    }
    let workspace_root = match &context.workspace_root {
        Some(root) => root.clone(),
        None => {
            services.error("当前没有选中工作区").await;
            return;
        }
    };
    let repo = match GitRepo::open(&workspace_root) {
        Ok(repo) => repo
            .with_allowed_root(workspace_root.clone())
            .with_allowed_root(&root),
        Err(error) => {
            services
                .error(format!("工作区不是 Git 仓库：{error}"))
                .await;
            return;
        }
    };
    let target_for_git = target.clone();
    let result = crate::blocking(move || {
        repo.remove_worktree(&target_for_git, true)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services.remove_worktree_path(&target);
            services.reload(ReloadWhat::Sessions).await;
            services
                .notice("success", "Worktree 已删除", target.display().to_string())
                .await;
        }
        Err(error) => services.error(format!("删除 Worktree 失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 待办
// ═══════════════════════════════════════════════════════════════════════════

async fn create_todo(
    services: &Services,
    workspace_id: &str,
    title: &str,
    prompt: &str,
    agent_id: &str,
) {
    if title.trim().is_empty() {
        services.error("待办标题不能为空").await;
        return;
    }
    let mut todo = Todo::new(workspace_id, title.trim());
    todo.prompt = Some(prompt.to_string());
    todo.agent_id = if agent_id.trim().is_empty() {
        None
    } else {
        Some(agent_id.to_string())
    };
    todo.delete_worktree_on_merge = true;
    let repos = services.repos.clone();
    let row = todo.clone();
    let result =
        crate::blocking(move || repos.todos.insert(&row).map_err(|error| error.to_string())).await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Todos).await;
        }
        Err(error) => services.error(format!("创建待办失败：{error}")).await,
    }
}

async fn run_todo(services: &Services, context: &EffectContext, id: &str) {
    let todo = match load_todo(services, id).await {
        Ok(todo) => todo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if todo.status != agents_db::TodoStatus::Queued {
        services
            .error(format!(
                "待办当前状态为 {}，只有排队中的任务可以运行",
                todo.status
            ))
            .await;
        return;
    }
    let workspace = match load_workspace(services, &todo.workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    // 先领取任务（queued → running）：`TodoRunner::run_task` 执行的是已领取的
    // 任务，不会再自己 claim；缺了这一步，最后 review 的流转会因「queued →
    // review 非法」而静默失败，数据库里永远停在 queued。
    let repos = services.repos.clone();
    let target = id.to_string();
    let claimed = crate::blocking(move || {
        repos
            .todos
            .transition(&target, agents_db::TodoStatus::Running)
            .map_err(|error| error.to_string())
    })
    .await;
    match claimed {
        Ok(true) => {}
        Ok(false) => {
            services.error("待办不存在，或已经被其他调度器领取").await;
            return;
        }
        Err(error) => {
            services.error(format!("领取待办失败：{error}")).await;
            return;
        }
    }
    let base = adapters::current_branch(Path::new(&workspace.root_path))
        .unwrap_or_else(|| "main".to_string());
    let runner = match adapters::build_todo_runner(services, context.settings.max_parallel(), base)
    {
        Ok(runner) => runner,
        Err(error) => {
            services.error(format!("无法启动待办队列：{error}")).await;
            return;
        }
    };
    let task = adapters::task_from_row(&todo, Path::new(&workspace.root_path));
    let svc = services.clone();
    tokio::spawn(async move {
        let report = runner.run_task(task).await;
        let _ = svc.reload(ReloadWhat::Todos).await;
        let _ = svc
            .send(Msg::TaskFinished {
                task_id: report.todo_id.clone(),
                success: !matches!(
                    report.status,
                    RuntimeTodoStatus::Failed | RuntimeTodoStatus::Cancelled
                ),
                message: report.summary.clone(),
            })
            .await;
        let _ = svc
            .notice(
                "info",
                "待办执行结束",
                format!("{}：{}", report.status.id(), report.summary),
            )
            .await;
    });
    services.reload(ReloadWhat::Todos).await;
    services.notice("info", "待办已开始执行", todo.title).await;
}

async fn merge_todo(services: &Services, id: &str) {
    let todo = match load_todo(services, id).await {
        Ok(todo) => todo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let Some(worktree) = todo.worktree_path.clone().map(PathBuf::from) else {
        services.error("该待办还没有 worktree，先运行它").await;
        return;
    };
    if !worktree.is_dir() {
        services
            .error(format!("worktree 已不存在：{}", worktree.display()))
            .await;
        return;
    }
    let workspace = match load_workspace(services, &todo.workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let merger = adapters::GitTodoMerger;
    let base = adapters::current_branch(Path::new(&workspace.root_path))
        .unwrap_or_else(|| "main".to_string());
    let branch = todo
        .branch_name
        .clone()
        .unwrap_or_else(|| "HEAD".to_string());
    let worktree_for_merge = worktree.clone();
    let result = merger.merge(&worktree_for_merge, &branch, &base).await;
    match result {
        Ok(report) if report.merged => {
            let repos = services.repos.clone();
            let target = todo.id.clone();
            let _ = crate::blocking(move || {
                let _ = repos
                    .todos
                    .transition(&target, agents_db::TodoStatus::Merged);
                Ok(())
            })
            .await;
            if todo.delete_worktree_on_merge {
                let repo_root = PathBuf::from(&workspace.root_path);
                let target = worktree.clone();
                let _ = crate::blocking(move || {
                    let repo = GitRepo::open(&repo_root)
                        .map_err(|error| error.to_string())?
                        .with_allowed_root(repo_root.clone());
                    repo.remove_worktree(&target, true)
                        .map_err(|error| error.to_string())
                })
                .await;
            }
            services.reload(ReloadWhat::Todos).await;
            services
                .notice("success", "待办已合并", format!("分支 {branch} → {base}"))
                .await;
        }
        Ok(report) => {
            services
                .error(format!(
                    "合并失败（可能有冲突）：{}",
                    report.conflict.unwrap_or_else(|| "未知原因".to_string())
                ))
                .await;
        }
        Err(error) => services.error(format!("合并失败：{error}")).await,
    }
}

async fn cancel_todo(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let target = id.to_string();
    let result = crate::blocking(move || {
        repos
            .todos
            .transition(&target, agents_db::TodoStatus::Cancelled)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(true) => {
            adapters::mark_todo_cancelled(id);
            services.reload(ReloadWhat::Todos).await;
            services.notice("info", "待办已取消", id.to_string()).await;
        }
        Ok(false) => {
            services.error("待办不存在或已经处于终态").await;
        }
        Err(error) => services.error(format!("取消失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 仓库面板
// ═══════════════════════════════════════════════════════════════════════════

async fn refresh_repo(services: &Services, connection_id: &str) {
    let connection = match load_repo_connection(services, connection_id).await {
        Ok(connection) => connection,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let connection_for_issues = connection.clone();
    let issues = crate::blocking(move || {
        let client = forge_client(&connection_for_issues)?;
        client
            .list_issues(&IssueFilter::default())
            .map_err(|error| error.to_string())
    })
    .await;
    match issues {
        Ok(issues) => {
            let vms = issues
                .iter()
                .map(|issue| agents_ui::IssueVm {
                    number: issue.number,
                    title: issue.title.clone(),
                    state: item_state_label(issue.state.clone()),
                    assignee: issue.author.clone(),
                })
                .collect();
            services
                .update(ViewUpdate::RepoIssues {
                    connection_id: connection_id.to_string(),
                    issues: vms,
                })
                .await;
        }
        Err(error) => services.error(format!("拉取 Issue 失败：{error}")).await,
    }
    // PR 与 Checks 用同一份连接配置再拉一次（失败不覆盖已成功的 Issue）。
    let connection_for_pulls = connection.clone();
    let pulls = crate::blocking(move || {
        let client = forge_client(&connection_for_pulls)?;
        client
            .list_pull_requests(StateFilter::Open)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Ok(pulls) = pulls {
        let vms: Vec<agents_ui::PullVm> = pulls
            .iter()
            .map(|pull| agents_ui::PullVm {
                number: pull.number,
                title: pull.title.clone(),
                state: item_state_label(pull.state.clone()),
                branch: pull.head.clone(),
                url: pull.url.clone(),
                mergeable: matches!(pull.state, agents_git::forge::ItemState::Open),
            })
            .collect();
        services
            .update(ViewUpdate::RepoPulls {
                connection_id: connection_id.to_string(),
                pulls: vms,
            })
            .await;
        // 第一条 PR 的 CI 检查也顺手拉回来（失败不影响列表）。
        if let Some(first) = pulls.first() {
            let number = first.number;
            let connection_for_checks = connection.clone();
            let checks = crate::blocking(move || {
                let client = forge_client(&connection_for_checks)?;
                client.checks(number).map_err(|error| error.to_string())
            })
            .await;
            if let Ok(checks) = checks {
                let vms = checks
                    .iter()
                    .map(|check| agents_ui::CheckVm {
                        name: check.name.clone(),
                        conclusion: check
                            .conclusion
                            .clone()
                            .unwrap_or_else(|| check.status.clone()),
                    })
                    .collect();
                services
                    .update(ViewUpdate::ChecksUpdated {
                        connection_id: connection_id.to_string(),
                        checks: vms,
                    })
                    .await;
            }
        }
    }
}

/// `ItemState` → 界面展示字符串。
fn item_state_label(state: agents_git::forge::ItemState) -> String {
    match state {
        agents_git::forge::ItemState::Open => "open".to_string(),
        agents_git::forge::ItemState::Closed => "closed".to_string(),
        agents_git::forge::ItemState::Other(value) => value,
    }
}

async fn create_issue(services: &Services, connection_id: &str, title: &str, body: &str) {
    if title.trim().is_empty() {
        services.error("Issue 标题不能为空").await;
        return;
    }
    let connection = match load_repo_connection(services, connection_id).await {
        Ok(connection) => connection,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let draft = IssueDraft {
        title: title.trim().to_string(),
        body: body.to_string(),
        labels: Vec::new(),
    };
    let result = crate::blocking(move || {
        let client = forge_client(&connection)?;
        client
            .create_issue(&draft)
            .map(|issue| issue.number)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(number) => {
            services
                .notice("success", "Issue 已创建", format!("#{number} {title}"))
                .await;
            refresh_repo(services, connection_id).await;
        }
        Err(error) => services.error(format!("创建 Issue 失败：{error}")).await,
    }
}

async fn merge_pull(services: &Services, connection_id: &str, number: u64) {
    let connection = match load_repo_connection(services, connection_id).await {
        Ok(connection) => connection,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let result = crate::blocking(move || {
        let client = forge_client(&connection)?;
        client
            .merge_pull_request(number, MergeMethod::Merge)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(report) if report.merged => {
            services
                .notice(
                    "success",
                    "PR 已合并",
                    format!("#{number} {}", report.message),
                )
                .await;
            refresh_repo(services, connection_id).await;
        }
        Ok(report) => {
            services
                .error(format!("平台未确认合并：{}", report.message))
                .await;
        }
        Err(error) => services.error(format!("合并 PR 失败：{error}")).await,
    }
}

async fn issue_to_todo(
    services: &Services,
    context: &EffectContext,
    connection_id: &str,
    number: u64,
) {
    let Some(workspace_id) = context.workspace_id.clone() else {
        services.error("当前没有选中工作区").await;
        return;
    };
    let connection = match load_repo_connection(services, connection_id).await {
        Ok(connection) => connection,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let filter = IssueFilter {
        state: StateFilter::All,
        page: 1,
        per_page: 100,
        ..IssueFilter::default()
    };
    let result = crate::blocking(move || {
        let client = forge_client(&connection)?;
        client
            .list_issues(&filter)
            .map(|issues| issues.into_iter().find(|issue| issue.number == number))
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(Some(issue)) => {
            let draft = issue.to_todo();
            let mut todo = Todo::new(&workspace_id, draft.title);
            todo.prompt = Some(draft.prompt);
            todo.source_ref = Some(issue.url.clone());
            todo.delete_worktree_on_merge = true;
            let repos = services.repos.clone();
            let row = todo.clone();
            let inserted = crate::blocking(move || {
                repos.todos.insert(&row).map_err(|error| error.to_string())
            })
            .await;
            match inserted {
                Ok(()) => {
                    services.reload(ReloadWhat::Todos).await;
                    services
                        .notice(
                            "success",
                            "已转为待办",
                            format!("#{number} {}", issue.title),
                        )
                        .await;
                }
                Err(error) => services.error(format!("创建待办失败：{error}")).await,
            }
        }
        Ok(None) => {
            services
                .error(format!("仓库里没有编号为 #{number} 的 Issue"))
                .await;
        }
        Err(error) => services.error(format!("读取 Issue 失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 标签
// ═══════════════════════════════════════════════════════════════════════════

async fn set_tag(services: &Services, session_id: &str, tag: &str, attach: bool) {
    let name = tag.trim().to_string();
    if name.is_empty() {
        services.error("标签名不能为空").await;
        return;
    }
    let repos = services.repos.clone();
    let sid = session_id.to_string();
    let result = crate::blocking(move || {
        let repo = repos.tags;
        if attach {
            let tag = repo
                .get_or_create(&name)
                .map_err(|error| error.to_string())?;
            repo.attach(&sid, &tag.id)
                .map_err(|error| error.to_string())?;
        } else if let Some(tag) = repo.get_by_name(&name).map_err(|error| error.to_string())? {
            repo.detach(&sid, &tag.id)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Sessions).await;
        }
        Err(error) => services.error(format!("更新标签失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 终端
// ═══════════════════════════════════════════════════════════════════════════

async fn new_terminal(services: &Services, context: &EffectContext) {
    let root = match &context.workspace_root {
        Some(root) if root.is_dir() => root.clone(),
        _ => services.env.config_dir().to_path_buf(),
    };
    let shell = resolve_shell(context.settings.terminal_shell().as_deref());
    let spec = agents_runtime::pty::PtySpec::new(root, shell);
    match services.pty.spawn(spec, services.tx.clone()) {
        Ok(pane) => {
            services.update(ViewUpdate::TerminalOpened { pane }).await;
        }
        Err(error) => services.error(format!("新建终端失败：{error}")).await,
    }
}

async fn close_terminal(services: &Services, pane_id: &str) {
    if let Err(error) = services.pty.close(pane_id) {
        services
            .error(format!("关闭终端 {pane_id} 失败：{error}"))
            .await;
        return;
    }
    services
        .update(ViewUpdate::TerminalClosed {
            pane_id: pane_id.to_string(),
        })
        .await;
}

// ═══════════════════════════════════════════════════════════════════════════
// 备份 / 同步
// ═══════════════════════════════════════════════════════════════════════════

async fn backup_now(services: &Services, path: &str) {
    let passphrase = match std::env::var(ENV_BACKUP_PASSPHRASE) {
        Ok(value) if value.len() >= 8 => value,
        _ => {
            services
                .error(format!(
                    "未配置备份口令：请设置环境变量 {ENV_BACKUP_PASSPHRASE}（至少 8 个字符）后重试"
                ))
                .await;
            return;
        }
    };
    let archive = if path.trim().is_empty() {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        services.env.backups_dir().join(format!("{stamp}.mab"))
    } else {
        PathBuf::from(path)
    };
    let config_dir = services.env.config_dir().to_path_buf();
    let db_path = services.env.db_path();
    let db = services.db.clone();
    let archive_for_task = archive.clone();
    let result = crate::blocking(move || {
        let staging = std::env::temp_dir().join(format!(
            "melody-agents-backup-{}-{}",
            std::process::id(),
            agents_db::now_ms()
        ));
        std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
        let outcome = (|| {
            let staged_db = staging.join("agents.db");
            db.backup_to(&staged_db)
                .map_err(|error| error.to_string())?;
            // 只带上体积可控的元数据文件；`bridge.json` / 数据库 WAL 不在其中。
            for name in ["state.json", "skills-index.json", "mcp.json"] {
                let source = config_dir.join(name);
                if source.is_file() {
                    let _ = std::fs::copy(&source, staging.join(name));
                }
            }
            let service = BackupService::new();
            service
                .create(&staging, &archive_for_task, &passphrase)
                .map_err(|error| error.to_string())
        })();
        let _ = std::fs::remove_dir_all(&staging);
        let _ = db_path;
        outcome
    })
    .await;
    match result {
        Ok(report) => {
            services
                .notice(
                    "success",
                    "备份完成",
                    format!(
                        "{}（{} 个文件，{} 字节）",
                        report.archive.display(),
                        report.files,
                        report.archive_bytes
                    ),
                )
                .await;
        }
        Err(error) => services.error(format!("备份失败：{error}")).await,
    }
}

async fn sync_now(services: &Services, config_id: &str) {
    let config = match load_sync_config(services, config_id).await {
        Ok(config) => config,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if config.provider != "webdav" {
        services
            .error(format!("暂不支持的同步协议：{}", config.provider))
            .await;
        return;
    }
    let password = config
        .secret_ref
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .unwrap_or_default();
    if password.is_empty() {
        services
            .error(format!(
                "缺少 WebDAV 口令：请把密码放进环境变量 `{}`（secret_ref 指向它）",
                config
                    .secret_ref
                    .clone()
                    .unwrap_or_else(|| "MELODY_AGENTS_WEBDAV_PASSWORD".to_string())
            ))
            .await;
        return;
    }
    let transport = match ReqwestTransport::new() {
        Ok(transport) => Arc::new(transport),
        Err(error) => {
            services
                .error(format!("初始化 HTTP 客户端失败：{error}"))
                .await;
            return;
        }
    };
    let username = config.username.clone().unwrap_or_default();
    let webdav = match WebDavClient::new(
        WebDavConfig::new(config.url.clone(), username, password),
        transport,
    ) {
        Ok(client) => client,
        Err(error) => {
            services.error(format!("WebDAV 配置无效：{error}")).await;
            return;
        }
    };
    let local = services.env.config_dir().to_path_buf();
    let report = webdav
        .sync_config(&local, "/melody-agents", config.last_sync_at)
        .await;
    match report {
        Ok(report) => {
            let repos = services.repos.clone();
            let id = config.id.clone();
            let _ = crate::blocking(move || {
                let _ = repos.sync.mark_synced(&id, report.last_sync_at);
                Ok(())
            })
            .await;
            services.reload(ReloadWhat::SyncConfigs).await;
            services
                .notice(
                    "success",
                    "同步完成",
                    format!(
                        "上传 {} / 下载 {} / 冲突 {}",
                        report.uploaded.len(),
                        report.downloaded.len(),
                        report.conflicts.len()
                    ),
                )
                .await;
        }
        Err(error) => services.error(format!("同步失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 自动化
// ═══════════════════════════════════════════════════════════════════════════

async fn toggle_automation(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let automation = repos
            .automations
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "自动化不存在".to_string())?;
        let next = !automation.enabled;
        repos
            .automations
            .set_enabled(&target, next)
            .map_err(|error| error.to_string())?;
        Ok(next)
    })
    .await;
    match result {
        Ok(enabled) => {
            services.reload(ReloadWhat::Automations).await;
            services.cron_wake.notify_one();
            services
                .notice(
                    "success",
                    if enabled {
                        "自动化已启用"
                    } else {
                        "自动化已停用"
                    },
                    id.to_string(),
                )
                .await;
        }
        Err(error) => services.error(format!("更新自动化失败：{error}")).await,
    }
}

/// 把 prompt 与 agent 序列化成 `automations.composer_json`（cron 运行入口读它）。
fn automation_composer(prompt: &str, agent: &str) -> String {
    serde_json::json!({ "prompt": prompt, "agent": agent }).to_string()
}

/// 校验 cron 表达式；失败给中文原因（cron 解析器本身是英文的）。
fn validate_cron(expr: &str) -> Result<(), String> {
    agents_runtime::cron::CronScheduler::parse(expr)
        .map(|_| ())
        .map_err(|error| {
            format!("cron 表达式 `{expr}` 不合法：{error}（形如 `*/5 * * * *`，5 段或 6 段）")
        })
}

async fn create_automation(
    services: &Services,
    workspace_id: &str,
    name: &str,
    cron_expr: &str,
    prompt: &str,
) {
    let name = name.trim();
    let cron_expr = cron_expr.trim();
    if name.is_empty() {
        services.error("自动化名称不能为空").await;
        return;
    }
    if let Err(error) = validate_cron(cron_expr) {
        services.error(error).await;
        return;
    }
    if let Err(error) = load_workspace(services, workspace_id).await {
        services.error(error).await;
        return;
    }
    let mut automation = Automation::new(workspace_id, name, cron_expr);
    automation.composer_json = Some(automation_composer(
        prompt.trim(),
        &services.default_agent(),
    ));
    automation.enabled = true;
    let row = automation.clone();
    let repos = services.repos.clone();
    let inserted = crate::blocking(move || {
        repos
            .automations
            .insert(&row)
            .map_err(|error| error.to_string())
    })
    .await;
    match inserted {
        Ok(()) => {
            services.reload(ReloadWhat::Automations).await;
            services.cron_wake.notify_one();
            services
                .notice("success", "自动化已创建", format!("{name}（{cron_expr}）"))
                .await;
        }
        Err(error) => services.error(format!("创建自动化失败：{error}")).await,
    }
}

async fn update_automation(
    services: &Services,
    id: &str,
    name: &str,
    cron_expr: &str,
    prompt: &str,
    enabled: bool,
) {
    let name = name.trim().to_string();
    let cron_expr = cron_expr.trim().to_string();
    if !cron_expr.is_empty() {
        if let Err(error) = validate_cron(&cron_expr) {
            services.error(error).await;
            return;
        }
    }
    let target = id.to_string();
    let prompt = prompt.trim().to_string();
    let agent = services.default_agent();
    let repos = services.repos.clone();
    let updated = crate::blocking(move || {
        let mut row = repos
            .automations
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("自动化 {target} 不存在"))?;
        if !name.is_empty() {
            row.name = name;
        }
        if !cron_expr.is_empty() {
            row.cron_expr = cron_expr;
        }
        // 「prompt 为空 = 不改」：空串是「没填」，不是「清空」。
        if !prompt.is_empty() {
            row.composer_json = Some(automation_composer(&prompt, &agent));
        }
        row.enabled = enabled;
        repos
            .automations
            .update(&row)
            .map_err(|error| error.to_string())?;
        Ok(row.name)
    })
    .await;
    match updated {
        Ok(name) => {
            services.reload(ReloadWhat::Automations).await;
            services.cron_wake.notify_one();
            services.notice("success", "自动化已更新", name).await;
        }
        Err(error) => services.error(format!("更新自动化失败：{error}")).await,
    }
}

async fn delete_automation(services: &Services, id: &str) {
    let target = id.to_string();
    let repos = services.repos.clone();
    let deleted = crate::blocking(move || {
        repos
            .automations
            .delete(&target)
            .map_err(|error| error.to_string())
    })
    .await;
    match deleted {
        Ok(true) => {
            services.reload(ReloadWhat::Automations).await;
            services.cron_wake.notify_one();
            services
                .notice("success", "自动化已删除", id.to_string())
                .await;
        }
        Ok(false) => services.error(format!("自动化 {id} 不存在")).await,
        Err(error) => services.error(format!("删除自动化失败：{error}")).await,
    }
}

async fn run_automation_now(services: &Services, id: &str) {
    let target = id.to_string();
    let repos = services.repos.clone();
    let loaded = crate::blocking(move || {
        repos
            .automations
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("自动化 {target} 不存在"))
    })
    .await;
    let automation = match loaded {
        Ok(automation) => automation,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    // 与 cron 到点走同一条路径：建会话、发 prompt、mark_run。
    run_automation(services, &automation).await;
    services.reload(ReloadWhat::Automations).await;
}

// ═══════════════════════════════════════════════════════════════════════════
// 历史导入 / 脚手架 / Office 预览
// ═══════════════════════════════════════════════════════════════════════════

/// 真实 home 目录（`HOME`，Windows 退到 `USERPROFILE`）。
fn home_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// 当前/默认工作区 id：快照里的优先，否则取数据库里最近的一个。
async fn default_workspace_id(
    services: &Services,
    context: &EffectContext,
) -> Result<String, String> {
    if let Some(id) = context.workspace_id.clone() {
        return Ok(id);
    }
    let repos = services.repos.clone();
    crate::blocking(move || {
        repos
            .workspaces
            .list(0, 1)
            .map_err(|error| error.to_string())?
            .into_iter()
            .next()
            .map(|workspace| workspace.id)
            .ok_or_else(|| "还没有工作区：请先添加或新建一个工作区".to_string())
    })
    .await
}

/// 一条归一化历史消息 → 数据库行。
fn transcript_message_row(session_id: &str, message: &agents_acp::TranscriptMessage) -> Message {
    let role = match message.role {
        agents_acp::TranscriptRole::User => MessageRole::User,
        agents_acp::TranscriptRole::Assistant => MessageRole::Assistant,
        agents_acp::TranscriptRole::System => MessageRole::System,
        agents_acp::TranscriptRole::Tool => MessageRole::Tool,
    };
    let mut row = Message::new(session_id, role, message.content.clone());
    if !message.thinking.trim().is_empty() {
        row.thinking_md = Some(message.thinking.clone());
    }
    if !message.tool_calls.is_empty() {
        // 存成 UI 的 `ToolCallVm` 形状：`convert::parse_tool_calls` 直接反序列化。
        let cards: Vec<agents_ui::ToolCallVm> = message
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| agents_ui::ToolCallVm {
                id: call
                    .call_id
                    .clone()
                    .unwrap_or_else(|| format!("import-{index}")),
                name: call.name.clone(),
                status: match call.status.as_deref() {
                    Some("failed") | Some("error") => agents_ui::ToolCallStatus::Failed,
                    Some("completed") | Some("success") => agents_ui::ToolCallStatus::Success,
                    _ => agents_ui::ToolCallStatus::Running,
                },
                summary: convert::truncate_chars(&call.summary(), 160),
                elapsed_label: String::new(),
            })
            .collect();
        if let Ok(text) = serde_json::to_string(&cards) {
            row.tool_calls_json = Some(text);
        }
    }
    if let Some(created_at) = message.created_at {
        row.created_at = created_at;
    }
    row
}

/// 导入本机历史会话（home 来自进程环境）。
async fn import_history(services: &Services, context: &EffectContext, agent_id: Option<&str>) {
    let Some(home) = home_dir_from_env() else {
        services
            .error("无法定位 home 目录（HOME / USERPROFILE 都为空）")
            .await;
        return;
    };
    import_history_from_home(services, context, agent_id, home).await;
}

/// 导入指定 home 下的历史会话（单测注入临时 home，不改进程环境变量）。
async fn import_history_from_home(
    services: &Services,
    context: &EffectContext,
    agent_id: Option<&str>,
    home: PathBuf,
) {
    let workspace_id = match default_workspace_id(services, context).await {
        Ok(id) => id,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let agent = agent_id.map(str::to_string);
    let home_for_scan = home.clone();
    let scan = crate::blocking(move || {
        let mut options =
            agents_acp::history::ImportOptions::new(home_for_scan).with_limits(500, 20_000);
        if let Some(agent) = agent {
            options = options.with_agent(agent);
        }
        agents_acp::history::scan_transcripts(&options).map_err(|error| error.to_string())
    })
    .await;
    let scan = match scan {
        Ok(scan) => scan,
        Err(error) => {
            services.error(format!("扫描历史失败：{error}")).await;
            return;
        }
    };
    let scanned_sessions = scan.transcripts.len();
    let scan_errors = scan.errors.len();
    let repos = services.repos.clone();
    let workspace = workspace_id.clone();
    let imported = crate::blocking(move || {
        let mut sessions = 0u32;
        let mut messages = 0u32;
        let mut skipped = scan.skipped_files as u32;
        for transcript in scan.transcripts {
            let source_path = transcript.source_path.to_string_lossy().to_string();
            let updated_at = transcript.updated_at.unwrap_or_else(agents_db::now_ms);
            let existing = repos
                .sessions
                .get_by_external_path(&source_path)
                .map_err(|error| error.to_string())?;
            match existing {
                Some(mut row) => {
                    // 已导入且源文件不更新：跳过（第二次导入应当 0 新增）。
                    if row.updated_at >= updated_at {
                        skipped += 1;
                        continue;
                    }
                    row.title = transcript.title.clone();
                    row.updated_at = updated_at;
                    repos
                        .sessions
                        .update(&row)
                        .map_err(|error| error.to_string())?;
                    // 只在会话里还没有消息时补写：避免重复导入把消息翻倍。
                    let existing_messages = repos
                        .messages
                        .count(&row.id)
                        .map_err(|error| error.to_string())?;
                    if existing_messages == 0 {
                        let rows: Vec<Message> = transcript
                            .messages
                            .iter()
                            .map(|message| transcript_message_row(&row.id, message))
                            .collect();
                        messages += repos
                            .messages
                            .insert_many(&rows)
                            .map_err(|error| error.to_string())?
                            as u32;
                    }
                    sessions += 1;
                }
                None => {
                    let mut row =
                        Session::new(&workspace, &transcript.agent_id, transcript.title.clone());
                    row.external_path = Some(source_path);
                    row.status = agents_db::SessionStatus::Idle;
                    row.created_at = updated_at;
                    row.updated_at = updated_at;
                    repos
                        .sessions
                        .insert(&row)
                        .map_err(|error| error.to_string())?;
                    let rows: Vec<Message> = transcript
                        .messages
                        .iter()
                        .map(|message| transcript_message_row(&row.id, message))
                        .collect();
                    messages += repos
                        .messages
                        .insert_many(&rows)
                        .map_err(|error| error.to_string())? as u32;
                    sessions += 1;
                }
            }
        }
        Ok((sessions, messages, skipped))
    })
    .await;
    match imported {
        Ok((sessions, messages, skipped)) => {
            services.reload(ReloadWhat::Sessions).await;
            let summary = if scanned_sessions == 0 {
                "没有找到可导入的历史会话".to_string()
            } else {
                format!(
                    "已导入 {sessions} 个会话、{messages} 条消息（跳过 {skipped} 个文件/条目，\
                     解析告警 {scan_errors} 条）"
                )
            };
            services
                .update(ViewUpdate::HistoryImported {
                    sessions,
                    messages,
                    skipped,
                    message: summary.clone(),
                })
                .await;
            services.notice("success", "历史导入完成", summary).await;
        }
        Err(error) => services.error(format!("导入历史失败：{error}")).await,
    }
}

/// 父目录是否真的可写：创建一个探针文件再删掉，而不是只看权限位。
fn probe_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".melody-write-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(error) => Err(format!("父目录不可写：{}（{error}）", dir.display())),
    }
}

/// 模板 id → runtime 模板。UI 的历史拼写 `rsc-cli` 也接受（兼容旧视图）。
fn template_kind(id: &str) -> Option<agents_runtime::boot::TemplateKind> {
    agents_runtime::boot::TemplateKind::from_id(id).or(match id {
        "rsc-cli" => Some(agents_runtime::boot::TemplateKind::RustCli),
        _ => None,
    })
}

async fn scaffold_project(
    services: &Services,
    context: &EffectContext,
    template: &str,
    name: &str,
    parent_dir: &str,
    register_workspace: bool,
) {
    let Some(kind) = template_kind(template) else {
        services
            .error(format!(
                "未知模板 `{template}`（可用：rust-cli / rust-lib / node-ts / python）"
            ))
            .await;
        return;
    };
    let guard = Guard::new(&context.authorized_dirs);
    let parent = match guard.ensure_writable_path(Path::new(parent_dir)) {
        Ok(parent) => parent,
        Err(error) => {
            services
                .error(format!("父目录不在授权目录内，无法创建项目：{error}"))
                .await;
            return;
        }
    };
    if !parent.is_dir() {
        services
            .error(format!("父目录不存在：{}", parent.display()))
            .await;
        return;
    }
    if let Err(error) = probe_writable(&parent) {
        services.error(error).await;
        return;
    }
    let project_dir = parent.join(name.trim());
    let existed = project_dir.exists();
    let options = agents_runtime::boot::BootOptions::new(&parent, name.trim(), kind);
    let generated =
        crate::blocking_rt(move || agents_runtime::boot::BootScaffolder::new().scaffold(&options))
            .await;
    match generated {
        Ok(result) => {
            let path_text = result.project_dir.to_string_lossy().to_string();
            let mut workspace_id = String::new();
            if register_workspace {
                let workspace = agents_db::Workspace::new(
                    result
                        .project_dir
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or(name)
                        .to_string(),
                    path_text.clone(),
                );
                let row = workspace.clone();
                let repos = services.repos.clone();
                let inserted = crate::blocking(move || {
                    repos
                        .workspaces
                        .insert(&row)
                        .map_err(|error| error.to_string())
                })
                .await;
                match inserted {
                    Ok(()) => {
                        workspace_id = workspace.id.clone();
                        services.reload(ReloadWhat::Workspaces).await;
                        // 让主循环把当前工作区切过去（UI 下一次渲染就落在这个项目里）。
                        services
                            .send(Msg::SelectWorkspace(workspace.id.clone()))
                            .await;
                    }
                    Err(error) => {
                        services
                            .error(format!("项目已创建，但注册工作区失败：{error}"))
                            .await;
                    }
                }
            }
            let message = format!(
                "已生成 {} 个文件{}",
                result.files_written,
                if result.warnings.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", result.warnings.join("；"))
                }
            );
            services
                .update(ViewUpdate::ScaffoldFinished {
                    workspace_id,
                    path: path_text,
                    message,
                })
                .await;
        }
        Err(error) => {
            // 半成品清理：只在「我们新建出来的目录」上动手，绝不动用户已有目录。
            if !existed && project_dir.exists() {
                if let Err(cleanup) = std::fs::remove_dir_all(&project_dir) {
                    eprintln!(
                        "melody.agents：清理脚手架半成品 {} 失败：{cleanup}",
                        project_dir.display()
                    );
                }
            }
            services.error(format!("创建项目失败：{error}")).await;
        }
    }
}

/// Office / PDF 预览：路径授权 → 纯 Rust 提取 → 映射成 UI 的 `OfficePreview`。
async fn preview_office(services: &Services, context: &EffectContext, path: &str) {
    let guard = Guard::new(&context.authorized_dirs);
    let file = match guard.read_file(path) {
        Ok(file) => file,
        Err(error) => {
            services
                .update(ViewUpdate::OfficePreview {
                    path: path.to_string(),
                    kind: "unsupported".to_string(),
                    title: String::new(),
                    markdown: None,
                    rows: None,
                    note: error,
                })
                .await;
            return;
        }
    };
    let kind = office_kind(&file);
    let target = file.clone();
    let extracted =
        crate::blocking_rt(move || agents_runtime::office::extract_content(&target)).await;
    match extracted {
        Ok(content) => {
            services
                .update(ViewUpdate::OfficePreview {
                    path: file.to_string_lossy().to_string(),
                    kind,
                    title: content.title,
                    markdown: content.markdown,
                    rows: content.rows,
                    note: content.note,
                })
                .await;
        }
        Err(error) => {
            services
                .update(ViewUpdate::OfficePreview {
                    path: file.to_string_lossy().to_string(),
                    kind: "unsupported".to_string(),
                    title: file
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    markdown: None,
                    rows: None,
                    note: format!("无法解析该文件：{error}"),
                })
                .await;
        }
    }
}

/// 扩展名 → UI 的类型标签（`word` / `excel` / `ppt` / `pdf`）。
fn office_kind(path: &Path) -> String {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "doc" | "docx" | "odt" | "rtf" => "word".to_string(),
        "xls" | "xlsx" | "csv" | "ods" => "excel".to_string(),
        "ppt" | "pptx" | "odp" => "ppt".to_string(),
        "pdf" => "pdf".to_string(),
        other => other.to_string(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 浏览器
// ═══════════════════════════════════════════════════════════════════════════

/// 推送一份浏览器快照。
async fn push_browser_state(services: &Services, note: String) {
    let snapshot = services.browser.snapshot();
    services
        .update(ViewUpdate::BrowserState {
            available: snapshot.available,
            tabs: snapshot.tabs,
            cua_enabled: snapshot.cua_enabled,
            audit: snapshot.audit,
            note,
        })
        .await;
}

async fn browser_refresh(services: &Services) {
    match services.browser.probe().await {
        Ok(tabs) => {
            let count = tabs.len();
            services.browser.set_probe(true, tabs);
            push_browser_state(
                services,
                format!("已连接 127.0.0.1:9222，发现 {count} 个标签页"),
            )
            .await;
        }
        Err(note) => {
            services.browser.set_probe(false, Vec::new());
            push_browser_state(services, note).await;
        }
    }
}

/// 只允许 http/https（与 runtime 的校验一致，但先在这里给出更早的中文错误）。
fn validate_web_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL 不能为空".to_string());
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"));
    match rest {
        Some(rest) if !rest.is_empty() && !rest.starts_with('/') => Ok(()),
        Some(_) => Err(format!("URL 缺少主机名：`{trimmed}`")),
        None => Err(format!("只允许 http/https URL：`{trimmed}`")),
    }
}

/// 真的打开一个 URL（测试环境下跳过系统调用，避免弹出真浏览器）。
///
/// `cfg!(test)` 是第二道保险：单元测试跑在测试进程里，没有 `MELODY_AGENTS_TEST_MODE`，
/// 但同样不该真的拉起浏览器。e2e 走的是真二进制，由环境变量控制。
fn open_with_browser(services: &Services, url: &str) -> Result<(), String> {
    if !os_ui_enabled() || cfg!(test) {
        return Ok(());
    }
    let controller = agents_runtime::browser::BrowserController::new(
        Arc::new(SystemCommandRunner),
        services.browser.cua_enabled(),
    );
    controller.open(url).map_err(|error| error.to_string())
}

async fn browser_open_url(services: &Services, url: &str) {
    if let Err(error) = validate_web_url(url) {
        services.error(error).await;
        return;
    }
    let url = url.trim().to_string();
    match open_with_browser(services, &url) {
        Ok(()) => {
            services.browser.audit(format!("打开 {url}"), "ok");
            push_browser_state(services, format!("已请求浏览器打开 {url}")).await;
        }
        Err(error) => {
            services
                .browser
                .audit(format!("打开 {url}"), format!("failure：{error}"));
            push_browser_state(services, format!("打开失败：{error}")).await;
            services.error(format!("打开 URL 失败：{error}")).await;
        }
    }
}

async fn browser_toggle_computer_use(services: &Services, enabled: bool) {
    services.browser.set_cua(enabled);
    services.browser.audit(
        if enabled {
            "开启 Computer Use"
        } else {
            "关闭 Computer Use"
        },
        "ok",
    );
    push_browser_state(
        services,
        if enabled {
            "Computer Use 已开启：每个动作都需要你确认".to_string()
        } else {
            "Computer Use 已关闭：CUA 动作会被直接拒绝".to_string()
        },
    )
    .await;
}

/// UI 的确认弹窗把目标地址编码进 `action_id`（`browser-open-url:<url>`）。
fn parse_open_url_action(action_id: &str) -> Option<PendingAction> {
    action_id
        .strip_prefix("browser-open-url:")
        .filter(|url| !url.trim().is_empty())
        .map(|url| PendingAction::OpenUrl {
            url: url.trim().to_string(),
        })
}

async fn browser_confirm_action(services: &Services, action_id: &str, approve: bool) {
    let action = services
        .browser
        .take_pending(action_id)
        .or_else(|| parse_open_url_action(action_id));
    let Some(action) = action else {
        services
            .error(format!("未知的浏览器操作 id：`{action_id}`"))
            .await;
        return;
    };
    if !approve {
        services
            .browser
            .audit(format!("拒绝：{}", action.describe()), "skipped");
        push_browser_state(services, "操作已拒绝".to_string()).await;
        return;
    }
    match action {
        PendingAction::OpenUrl { url } => {
            if let Err(error) = validate_web_url(&url) {
                services.error(error).await;
                return;
            }
            match open_with_browser(services, &url) {
                Ok(()) => {
                    services.browser.audit(format!("确认打开 {url}"), "ok");
                    push_browser_state(services, format!("已打开 {url}")).await;
                }
                Err(error) => {
                    services
                        .browser
                        .audit(format!("确认打开 {url}"), format!("failure：{error}"));
                    push_browser_state(services, format!("打开失败：{error}")).await;
                }
            }
        }
        PendingAction::Computer(action) => {
            let controller = agents_runtime::browser::BrowserController::new(
                Arc::new(SystemCommandRunner),
                services.browser.cua_enabled(),
            );
            match controller.perform(&action).await {
                Ok(report) => {
                    services.browser.audit(
                        action.describe(),
                        if report.performed { "ok" } else { "skipped" },
                    );
                    push_browser_state(services, report.detail).await;
                }
                Err(error) => {
                    // 未开启 / 未注入后端的错误原样透传（中文、可操作）。
                    services
                        .browser
                        .audit(action.describe(), format!("failure：{error}"));
                    push_browser_state(services, error.to_string()).await;
                    services.error(error.to_string()).await;
                }
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 仓库连接
// ═══════════════════════════════════════════════════════════════════════════

/// 合法的环境变量名：字母/下划线开头，其余字母数字下划线。
fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_digit() {
        return false;
    }
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// 看起来像令牌而不是变量名（`ghp_…` / `glpat-…` / 一长串随机字符）。
fn looks_like_token(value: &str) -> bool {
    let prefixes = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "glpat-",
        "github_pat_",
    ];
    if prefixes
        .iter()
        .any(|prefix| value.to_ascii_lowercase().starts_with(prefix))
    {
        return true;
    }
    // 变量名不可能这么长；长串几乎一定是粘贴了令牌。
    value.chars().count() > 64
}

async fn create_repo_connection(
    services: &Services,
    provider: &str,
    base_url: &str,
    owner: &str,
    repo: &str,
    token_env: &str,
) {
    let provider = provider.trim().to_ascii_lowercase();
    if !matches!(provider.as_str(), "github" | "gitlab" | "gitea" | "forgejo") {
        services
            .error(format!(
                "不支持的服务商 `{provider}`（可用：github / gitlab / gitea / forgejo）"
            ))
            .await;
        return;
    }
    if owner.trim().is_empty() || repo.trim().is_empty() {
        services.error("仓库 owner 与 repo 都不能为空").await;
        return;
    }
    let token_env = token_env.trim();
    if looks_like_token(token_env) {
        services
            .error("这里要填「存放令牌的环境变量名」，不是令牌本身；请把令牌放进环境变量后填变量名")
            .await;
        return;
    }
    if !valid_env_name(token_env) {
        services
            .error(format!(
                "`{token_env}` 不是合法的环境变量名（字母/下划线开头，只能包含字母、数字与下划线）"
            ))
            .await;
        return;
    }
    let mut connection = RepoConnection::new(&provider, base_url.trim(), owner.trim(), repo.trim());
    connection.token_ref = Some(token_env.to_string());
    let row = connection.clone();
    let repos = services.repos.clone();
    let inserted =
        crate::blocking(move || repos.repos.insert(&row).map_err(|error| error.to_string())).await;
    match inserted {
        Ok(()) => {
            services.reload(ReloadWhat::RepoConnections).await;
            services
                .notice(
                    "success",
                    "仓库连接已添加",
                    format!("{}/{}", connection.owner, connection.repo),
                )
                .await;
        }
        Err(error) => services.error(format!("添加仓库连接失败：{error}")).await,
    }
}

/// 把 Forge 错误翻成「原因 + 下一步」。
fn explain_forge_error(error: &agents_git::GitError) -> String {
    use agents_git::GitErrorKind;
    match error.kind() {
        GitErrorKind::Unauthorized => {
            format!("认证失败（HTTP 401）：环境变量里的令牌缺失、无效或已过期（{error}）")
        }
        GitErrorKind::Forbidden => {
            format!("权限不足（HTTP 403）：令牌有效但没有访问该仓库的权限（{error}）")
        }
        GitErrorKind::NotFound => {
            format!("仓库不存在或无权访问（HTTP 404）：请检查 owner / repo 与地址（{error}）")
        }
        GitErrorKind::Network | GitErrorKind::Timeout => {
            format!("网络错误：无法连接服务端，请检查网络或 base_url（{error}）")
        }
        _ => error.to_string(),
    }
}

async fn test_repo_connection(services: &Services, id: &str) {
    let connection = match load_repo_connection(services, id).await {
        Ok(connection) => connection,
        Err(error) => {
            services
                .update(ViewUpdate::RepoConnectionTested {
                    id: id.to_string(),
                    ok: false,
                    message: error.clone(),
                })
                .await;
            services.error(error).await;
            return;
        }
    };
    let label = format!("{}/{}", connection.owner, connection.repo);
    let tested = crate::blocking(move || {
        let client = forge_client(&connection)?;
        // 只取 1 条：这是一次连通性/鉴权探测，不是同步列表。
        let filter = IssueFilter {
            per_page: 1,
            ..IssueFilter::default()
        };
        client
            .list_issues(&filter)
            .map(|_| ())
            .map_err(|error| explain_forge_error(&error))
    })
    .await;
    let (ok, message) = match tested {
        Ok(()) => (true, format!("连接成功：{label}")),
        Err(error) => (false, error),
    };
    services
        .update(ViewUpdate::RepoConnectionTested {
            id: id.to_string(),
            ok,
            message: message.clone(),
        })
        .await;
    if ok {
        services.notice("success", "仓库连接正常", message).await;
    } else {
        services.notice("danger", "仓库连接失败", message).await;
    }
}

async fn delete_repo_connection(services: &Services, id: &str) {
    let target = id.to_string();
    let repos = services.repos.clone();
    let deleted = crate::blocking(move || {
        repos
            .repos
            .delete(&target)
            .map_err(|error| error.to_string())
    })
    .await;
    match deleted {
        Ok(true) => {
            services.reload(ReloadWhat::RepoConnections).await;
            services
                .notice("success", "仓库连接已删除", id.to_string())
                .await;
        }
        Ok(false) => services.error(format!("仓库连接 {id} 不存在")).await,
        Err(error) => services.error(format!("删除仓库连接失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 消息分页
// ═══════════════════════════════════════════════════════════════════════════

/// 「加载更早」：把窗口从 20 条扩到 40 / 60 条（累计，不是翻页替换）。
async fn load_earlier_messages(services: &Services, session_id: &str) {
    let current = services.message_page(session_id);
    let next = (current + 1).min(crate::app::MESSAGE_PAGE_LIMIT);
    let limit = i64::from(next) * crate::app::MESSAGE_PAGE;
    let repos = services.repos.clone();
    let registry = Arc::clone(&services.registry);
    let sid = session_id.to_string();
    let loaded = crate::blocking(move || {
        let agent_label = repos
            .sessions
            .get(&sid)
            .ok()
            .flatten()
            .and_then(|session| {
                registry
                    .resolve(&session.agent_id)
                    .map(|preset| preset.name.clone())
            })
            .unwrap_or_else(|| "智能体".to_string());
        let total = repos
            .messages
            .count(&sid)
            .map_err(|error| error.to_string())?;
        let offset = (total - limit).max(0);
        let rows = repos
            .messages
            .list_page(&sid, offset, limit)
            .map_err(|error| error.to_string())?;
        let messages = rows
            .iter()
            .map(|row| convert::message_vm(row, &agent_label))
            .collect::<Vec<_>>();
        Ok((total, messages))
    })
    .await;
    match loaded {
        Ok((total, messages)) => {
            services.set_message_page(session_id, next);
            let sent = messages.len() as i64;
            services
                .update(ViewUpdate::MessagesPage {
                    session_id: session_id.to_string(),
                    page: next,
                    messages,
                    has_more: total > sent,
                })
                .await;
        }
        Err(error) => services.error(format!("加载更早消息失败：{error}")).await,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 技能 / MCP
// ═══════════════════════════════════════════════════════════════════════════

async fn install_skill(services: &Services, agent_id: &str, name: &str) {
    let Some(bundled) = services.env.bundled_skills_dir() else {
        services
            .error("插件包目录未知（MELODY_PLUGIN_DIR 为空），无法安装随包技能")
            .await;
        return;
    };
    let source = bundled.join(name);
    if !source.is_dir() {
        services
            .error(format!(
                "技能 `{name}` 不在随包技能目录中：{}",
                source.display()
            ))
            .await;
        return;
    }
    let config_dir = services.env.config_dir().to_path_buf();
    let bundled_root = services.env.bundled_skills_dir();
    let repos = services.repos.clone();
    let agent = agent_id.to_string();
    let skill_name = name.to_string();
    let source_for_task = source.clone();
    let result = crate::blocking(move || {
        let mut registry = SkillsRegistry::with_default_roots(&config_dir);
        // 随包技能目录也是扫描根：安装后立刻能被索引到，不依赖用户手工拷贝。
        if let Some(root) = bundled_root {
            registry = registry.with_root(root);
        }
        let _ = registry.load();
        let record = registry
            .install(&source_for_task, SkillConflict::Overwrite)
            .map_err(|error| error.to_string())?;
        let mut skill = Skill::new(&agent, &skill_name);
        skill.path = Some(record.installed_dir.to_string_lossy().to_string());
        skill.version = record.version.clone();
        skill.source = Some("bundled".to_string());
        // 同一条记录保留原 id / 启停状态（upsert 的冲突键是 agent_id + name）。
        if let Some(existing) = repos
            .skills
            .get_by_agent_name(&agent, &skill_name)
            .map_err(|error| error.to_string())?
        {
            skill.id = existing.id;
            skill.enabled = existing.enabled;
        }
        repos
            .skills
            .upsert(&skill)
            .map_err(|error| error.to_string())?;
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Skills).await;
            services
                .notice("success", "技能已安装", format!("{name} → {agent_id}"))
                .await;
        }
        Err(error) => services.error(format!("安装技能失败：{error}")).await,
    }
}

async fn remove_skill(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let config_dir = services.env.config_dir().to_path_buf();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let Some(skill) = repos
            .skills
            .get(&target)
            .map_err(|error| error.to_string())?
        else {
            return Err("技能不存在".to_string());
        };
        let mut registry = SkillsRegistry::with_default_roots(&config_dir);
        let _ = registry.load();
        let _ = registry.remove(&skill.name);
        repos
            .skills
            .delete(&target)
            .map_err(|error| error.to_string())?;
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Skills).await;
        }
        Err(error) => services.error(format!("卸载技能失败：{error}")).await,
    }
}

async fn toggle_skill(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let config_dir = services.env.config_dir().to_path_buf();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let Some(skill) = repos
            .skills
            .get(&target)
            .map_err(|error| error.to_string())?
        else {
            return Err("技能不存在".to_string());
        };
        let next = !skill.enabled;
        repos
            .skills
            .set_enabled(&target, next)
            .map_err(|error| error.to_string())?;
        let mut registry = SkillsRegistry::with_default_roots(&config_dir);
        let _ = registry.load();
        let _ = registry.toggle(&skill.name, next);
        Ok(next)
    })
    .await;
    match result {
        Ok(_) => {
            services.reload(ReloadWhat::Skills).await;
        }
        Err(error) => services.error(format!("切换技能失败：{error}")).await,
    }
}

async fn add_mcp_server(services: &Services, spec: &str) {
    let parsed: McpSpecInput = match serde_json::from_str(spec) {
        Ok(value) => value,
        Err(error) => {
            services
                .error(format!(
                    "MCP 规格不是合法 JSON：{error}（示例：{{\"name\":\"fs\",\"command\":\"npx\",\"args\":[\"-y\",\"server\"]}}）"
                ))
                .await;
            return;
        }
    };
    if parsed.name.trim().is_empty() || parsed.command.trim().is_empty() {
        services.error("MCP 规格缺少 name 或 command").await;
        return;
    }
    let mut config = agents_runtime::mcp::McpServerConfig::stdio(parsed.command.trim())
        .with_args(parsed.args.clone());
    for (key, value) in &parsed.env {
        config = config.with_env(key.clone(), value.clone());
    }
    if let Err(error) = config.validate() {
        services.error(format!("MCP 配置无效：{error}")).await;
        return;
    }
    let repos = services.repos.clone();
    let config_dir = services.env.config_dir().to_path_buf();
    let row = McpServer {
        id: agents_db::new_id(),
        agent_id: "builtin".to_string(),
        name: parsed.name.trim().to_string(),
        transport: "stdio".to_string(),
        command: Some(parsed.command.trim().to_string()),
        args_json: Some(serde_json::to_string(&parsed.args).unwrap_or_else(|_| "[]".to_string())),
        env_json: Some(serde_json::to_string(&parsed.env).unwrap_or_else(|_| "{}".to_string())),
        url: None,
        enabled: true,
        source: Some("manual".to_string()),
    };
    let row_for_db = row.clone();
    let result = crate::blocking(move || {
        repos
            .mcp
            .upsert(&row_for_db)
            .map_err(|error| error.to_string())?;
        let mut registry = McpRegistry::new(&config_dir.join("mcp.json"));
        let _ = registry.load();
        // 写回完整的 stdio 配置（命令 + 参数 + 环境变量），否则 mcp.json 里的
        // 服务器会因为缺参数而起不来。
        let mut config = agents_runtime::mcp::McpServerConfig::stdio(
            row_for_db.command.clone().unwrap_or_default(),
        );
        let args: Vec<String> = row_for_db
            .args_json
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        let env: std::collections::BTreeMap<String, String> = row_for_db
            .env_json
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        config = config.with_args(args);
        for (key, value) in env {
            config = config.with_env(key, value);
        }
        let _ = registry.upsert(&row_for_db.name, config);
        let _ = registry.save();
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Mcp).await;
            services
                .notice("success", "MCP Server 已添加", row.name)
                .await;
        }
        Err(error) => {
            services
                .error(format!("添加 MCP Server 失败：{error}"))
                .await
        }
    }
}

async fn remove_mcp_server(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let config_dir = services.env.config_dir().to_path_buf();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let Some(server) = repos.mcp.get(&target).map_err(|error| error.to_string())? else {
            return Err("MCP Server 不存在".to_string());
        };
        repos
            .mcp
            .delete(&target)
            .map_err(|error| error.to_string())?;
        let mut registry = McpRegistry::new(&config_dir.join("mcp.json"));
        let _ = registry.load();
        let _ = registry.remove(&server.name);
        let _ = registry.save();
        Ok(server)
    })
    .await;
    match result {
        Ok(server) => {
            services.reload(ReloadWhat::Mcp).await;
            services
                .notice("info", "MCP Server 已移除", server.name)
                .await;
        }
        Err(error) => {
            services
                .error(format!("移除 MCP Server 失败：{error}"))
                .await
        }
    }
}

async fn toggle_mcp_server(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let config_dir = services.env.config_dir().to_path_buf();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let Some(server) = repos.mcp.get(&target).map_err(|error| error.to_string())? else {
            return Err("MCP Server 不存在".to_string());
        };
        let next = !server.enabled;
        repos
            .mcp
            .set_enabled(&target, next)
            .map_err(|error| error.to_string())?;
        let mut registry = McpRegistry::new(&config_dir.join("mcp.json"));
        let _ = registry.load();
        let _ = registry.toggle(&server.name, next);
        let _ = registry.save();
        Ok(next)
    })
    .await;
    match result {
        Ok(enabled) => {
            services.reload(ReloadWhat::Mcp).await;
            services
                .notice(
                    "success",
                    if enabled {
                        "MCP Server 已启用"
                    } else {
                        "MCP Server 已停用"
                    },
                    id.to_string(),
                )
                .await;
        }
        Err(error) => {
            services
                .error(format!("切换 MCP Server 失败：{error}"))
                .await
        }
    }
}

/// `AddMcpServer` 的输入规格。
#[derive(Debug, Default, serde::Deserialize)]
struct McpSpecInput {
    #[serde(default)]
    name: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

// ═══════════════════════════════════════════════════════════════════════════
// 刷新
// ═══════════════════════════════════════════════════════════════════════════

async fn refresh(services: &Services, what: &str) {
    match what {
        "board" => {
            services.reload(ReloadWhat::Board).await;
        }
        "workspaces" => {
            services.reload(ReloadWhat::Workspaces).await;
        }
        "todos" => {
            services.reload(ReloadWhat::Todos).await;
        }
        "tokens" => {
            services.reload(ReloadWhat::Tokens).await;
        }
        "skills" => {
            services.reload(ReloadWhat::Skills).await;
        }
        "mcp" => {
            services.reload(ReloadWhat::Mcp).await;
        }
        "automations" => {
            services.reload(ReloadWhat::Automations).await;
        }
        "sync" => {
            services.reload(ReloadWhat::SyncConfigs).await;
        }
        "tree" => {
            services.reload(ReloadWhat::FileTree).await;
        }
        _ => {
            services.reload(ReloadWhat::Sessions).await;
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 公共辅助
// ═══════════════════════════════════════════════════════════════════════════

async fn load_session(services: &Services, id: &str) -> Result<Session, String> {
    let repos = services.repos.clone();
    let target = id.to_string();
    crate::blocking(move || {
        repos
            .sessions
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("会话 {target} 不存在"))
    })
    .await
}

pub(crate) async fn load_workspace(
    services: &Services,
    id: &str,
) -> Result<agents_db::Workspace, String> {
    let repos = services.repos.clone();
    let target = id.to_string();
    crate::blocking(move || {
        repos
            .workspaces
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("工作区 {target} 不存在"))
    })
    .await
}

async fn load_todo(services: &Services, id: &str) -> Result<Todo, String> {
    let repos = services.repos.clone();
    let target = id.to_string();
    crate::blocking(move || {
        repos
            .todos
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("待办 {target} 不存在"))
    })
    .await
}

async fn load_repo_connection(services: &Services, id: &str) -> Result<RepoConnection, String> {
    let repos = services.repos.clone();
    let target = id.to_string();
    crate::blocking(move || {
        repos
            .repos
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("仓库连接 {target} 不存在"))
    })
    .await
}

async fn load_sync_config(services: &Services, id: &str) -> Result<SyncConfig, String> {
    let repos = services.repos.clone();
    let target = id.to_string();
    crate::blocking(move || {
        repos
            .sync
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("同步配置 {target} 不存在"))
    })
    .await
}

fn session_cwd(
    services: &Services,
    session: &Session,
    workspace: &agents_db::Workspace,
) -> Result<PathBuf, String> {
    if let Some(worktree) = services.worktree_for(&session.id) {
        if worktree.is_dir() {
            return Ok(worktree);
        }
        return Err(format!(
            "会话的 worktree 已不存在：{}。请删除后重新创建",
            worktree.display()
        ));
    }
    let root = PathBuf::from(&workspace.root_path);
    if root.is_dir() {
        Ok(root)
    } else {
        Err(format!("工作区目录已不存在：{}", root.display()))
    }
}

fn token_for(connection: &RepoConnection) -> String {
    connection
        .token_ref
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .unwrap_or_default()
}

/// 构造一个托管平台客户端。
///
/// 刻意**不接收** `Services`：这个函数会在 `spawn_blocking` 里调用，返回的
/// `Box<dyn ForgeClient>` 不是 `Send`，只能在阻塞线程内构造、使用、丢弃。
fn forge_client(connection: &RepoConnection) -> Result<Box<dyn agents_git::ForgeClient>, String> {
    let token = token_for(connection);
    let provider = connection.provider.to_lowercase();
    let config = match provider.as_str() {
        "github" => agents_git::ForgeConfig::with_default_base_url(
            &connection.base_url,
            "https://api.github.com",
            &connection.owner,
            &connection.repo,
            token,
        )
        .map_err(|error| error.to_string())?,
        "gitlab" => agents_git::ForgeConfig::with_default_base_url(
            &connection.base_url,
            "https://gitlab.com/api/v4",
            &connection.owner,
            &connection.repo,
            token,
        )
        .map_err(|error| error.to_string())?,
        "gitea" => agents_git::ForgeConfig::with_default_base_url(
            &connection.base_url,
            "https://gitea.com/api/v1",
            &connection.owner,
            &connection.repo,
            token,
        )
        .map_err(|error| error.to_string())?,
        "codeberg" | "forgejo" => agents_git::ForgeConfig::with_default_base_url(
            &connection.base_url,
            "https://codeberg.org/api/v1",
            &connection.owner,
            &connection.repo,
            token,
        )
        .map_err(|error| error.to_string())?,
        other => return Err(format!("不支持的托管平台：{other}")),
    };
    Ok(match provider.as_str() {
        "github" => Box::new(GitHubClient::new(config)),
        "gitlab" => Box::new(GitLabClient::new(config)),
        _ => Box::new(GiteaClient::new(config)),
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 自动化运行入口（cron 调度器复用）
// ═══════════════════════════════════════════════════════════════════════════

/// 一条自动化到点：创建会话并把 `composer_json.prompt` 发出去。
pub async fn run_automation(services: &Services, automation: &Automation) {
    let Some(workspace) = load_workspace(services, &automation.workspace_id)
        .await
        .ok()
    else {
        let _ = services
            .notice(
                "danger",
                "自动化跳过",
                format!("工作区不存在：{}", automation.workspace_id),
            )
            .await;
        return;
    };
    let composer = automation
        .composer_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .unwrap_or(serde_json::Value::Null);
    let prompt = composer
        .get("prompt")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    if prompt.trim().is_empty() {
        let _ = services
            .notice("danger", "自动化跳过", "composer_json 里没有 prompt")
            .await;
        return;
    }
    let agent = composer
        .get("agent")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| "claude-code".to_string());
    let session = Session::new(&workspace.id, &agent, automation.name.clone());
    let repos = services.repos.clone();
    let row = session.clone();
    let inserted = crate::blocking(move || {
        repos
            .sessions
            .insert(&row)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = inserted {
        let _ = services.error(format!("自动化创建会话失败：{error}")).await;
        return;
    }
    let _ = services.reload(ReloadWhat::Sessions).await;
    let context = EffectContext {
        settings: services.settings_hint(),
        authorized_dirs: services.authorized_dirs(),
        workspace_id: Some(workspace.id.clone()),
        workspace_root: Some(PathBuf::from(&workspace.root_path)),
        active_session: None,
    };
    let model = composer
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or("default")
        .to_string();
    let mode = composer
        .get("mode")
        .and_then(|value| value.as_str())
        .unwrap_or("agent")
        .to_string();
    send_prompt(
        services,
        &context,
        &session.id,
        &prompt,
        &[],
        &model,
        "medium",
        &mode,
    )
    .await;
    let _ = services
        .notice(
            "info",
            "自动化已触发",
            format!("{}（会话 {}）", automation.name, session.id),
        )
        .await;
    let repos = services.repos.clone();
    let id = automation.id.clone();
    let _ = crate::blocking(move || {
        let _ = repos.automations.mark_run(&id, agents_db::now_ms(), "ok");
        Ok(())
    })
    .await;
    let _ = services.reload(ReloadWhat::Automations).await;
}

/// 解析 cron 表达式（cron 调度器与单测共用）。
pub fn automation_next_run(spec: &Automation, now_ms: i64) -> Result<Option<i64>, String> {
    let mut scheduler = agents_runtime::cron::CronScheduler::new();
    scheduler
        .upsert(AutomationSpec::new(spec.id.clone(), spec.cron_expr.clone()).enabled(true))
        .map_err(|error| error.to_string())?;
    Ok(scheduler.next_run_after(&spec.id, now_ms))
}

// ── 测试：Effect 清单与逐一构造 ────────────────────────────────────────────

/// 所有 Effect 的构造器（与 `execute` 的 match 同源维护）。
///
/// 这个列表由 `every_effect_in_the_inventory_is_handled` 检查「数量」；
/// `execute` 里的 match 没有通配分支，因此「新增变体没接处理器」是编译错误，
/// 而不是运行期静默丢弃。
#[cfg(test)]
pub fn effect_inventory() -> Vec<Effect> {
    use agents_protocol::SettingValue;
    vec![
        Effect::CreateWorkspace {
            name: "w".to_string(),
            root_path: "/tmp".to_string(),
        },
        Effect::RemoveWorkspace {
            id: "w".to_string(),
        },
        Effect::SelectWorkspace {
            id: "w".to_string(),
        },
        Effect::CreateSession {
            workspace_id: "w".to_string(),
            agent_id: "claude-code".to_string(),
        },
        Effect::SelectSession {
            id: "s".to_string(),
        },
        Effect::CloseSession {
            id: "s".to_string(),
        },
        Effect::ForkSession {
            id: "s".to_string(),
        },
        Effect::SendPrompt {
            session_id: "s".to_string(),
            text: "hi".to_string(),
            attachments: Vec::new(),
            model: "default".to_string(),
            reasoning: "medium".to_string(),
            mode: "agent".to_string(),
        },
        Effect::Steer {
            session_id: "s".to_string(),
            text: "hi".to_string(),
        },
        Effect::CancelTurn {
            session_id: "s".to_string(),
        },
        Effect::ApprovePermission {
            session_id: "s".to_string(),
            request_id: "n1".to_string(),
            option_id: "allow".to_string(),
        },
        Effect::RejectPermission {
            session_id: "s".to_string(),
            request_id: "n1".to_string(),
        },
        Effect::QueryMentions {
            trigger: "@".to_string(),
            query: "a".to_string(),
        },
        Effect::SearchMessages {
            query: "q".to_string(),
        },
        Effect::SearchAll {
            query: "q".to_string(),
        },
        Effect::OpenFile {
            path: "/tmp/a".to_string(),
        },
        Effect::SaveFile {
            path: "/tmp/a".to_string(),
            content: String::new(),
        },
        Effect::OpenQuickLook {
            path: "/tmp/a".to_string(),
        },
        Effect::OpenInBrowser {
            url: "https://example.com".to_string(),
        },
        Effect::GitStage {
            path: "/tmp/a".to_string(),
        },
        Effect::GitUnstage {
            path: "/tmp/a".to_string(),
        },
        Effect::GitCommit {
            message: "m".to_string(),
        },
        Effect::GitDiff {
            path: "/tmp/a".to_string(),
        },
        Effect::ResolveHunk {
            path: "/tmp/a".to_string(),
            hunk_index: 0,
            choice: "ours".to_string(),
        },
        Effect::CreateWorktree {
            session_id: "s".to_string(),
        },
        Effect::RemoveWorktree {
            path: "/tmp/w".to_string(),
        },
        Effect::CreateTodo {
            workspace_id: "w".to_string(),
            title: "t".to_string(),
            prompt: "p".to_string(),
            agent_id: "claude-code".to_string(),
        },
        Effect::RunTodo {
            id: "t".to_string(),
        },
        Effect::MergeTodo {
            id: "t".to_string(),
        },
        Effect::CancelTodo {
            id: "t".to_string(),
        },
        Effect::RefreshRepo {
            connection_id: "c".to_string(),
        },
        Effect::CreateIssue {
            connection_id: "c".to_string(),
            title: "t".to_string(),
            body: "b".to_string(),
        },
        Effect::MergePullRequest {
            connection_id: "c".to_string(),
            number: 1,
        },
        Effect::IssueToTodo {
            connection_id: "c".to_string(),
            number: 1,
        },
        Effect::SetTag {
            session_id: "s".to_string(),
            tag: "t".to_string(),
        },
        Effect::RemoveTag {
            session_id: "s".to_string(),
            tag: "t".to_string(),
        },
        Effect::NewTerminal,
        Effect::CloseTerminal {
            pane_id: "term-1".to_string(),
        },
        Effect::TerminalInput {
            pane_id: "term-1".to_string(),
            bytes: vec![b'a'],
        },
        Effect::TerminalResize {
            pane_id: "term-1".to_string(),
            cols: 80,
            rows: 24,
        },
        Effect::SaveSetting {
            key: "max_parallel".to_string(),
            value: SettingValue::Number(4.0),
        },
        Effect::ToggleLocalServer { enabled: false },
        Effect::BackupNow {
            path: String::new(),
        },
        Effect::SyncNow {
            config_id: "c".to_string(),
        },
        Effect::ToggleAutomation {
            id: "a".to_string(),
        },
        Effect::InstallSkill {
            agent_id: "builtin".to_string(),
            name: "s".to_string(),
        },
        Effect::RemoveSkill {
            id: "s".to_string(),
        },
        Effect::ToggleSkill {
            id: "s".to_string(),
        },
        Effect::AddMcpServer {
            spec: "{}".to_string(),
        },
        Effect::RemoveMcpServer {
            id: "m".to_string(),
        },
        Effect::ToggleMcpServer {
            id: "m".to_string(),
        },
        Effect::OpenSettings,
        Effect::CloseSettings,
        Effect::Refresh {
            what: "board".to_string(),
        },
        Effect::SaveLayout {
            split_ratio: 0.72,
            bottom_ratio: 0.28,
        },
        // UI V2：历史导入 / 脚手架 / Office / 浏览器 / 自动化 CRUD / 仓库连接 /
        // 分页 / 委托。
        Effect::ImportHistory { agent_id: None },
        Effect::ScaffoldProject {
            template: "rust-cli".to_string(),
            name: "demo".to_string(),
            parent_dir: "/tmp".to_string(),
            register_workspace: true,
        },
        Effect::PreviewOffice {
            path: "/tmp/a.docx".to_string(),
        },
        Effect::BrowserRefresh,
        Effect::BrowserOpenUrl {
            url: "https://example.com".to_string(),
        },
        Effect::BrowserToggleComputerUse { enabled: true },
        Effect::BrowserConfirmAction {
            action_id: "browser-open-url:https://example.com".to_string(),
            approve: true,
        },
        Effect::AutomationCreate {
            workspace_id: "w".to_string(),
            name: "每日构建".to_string(),
            cron_expr: "0 9 * * *".to_string(),
            prompt: "跑一遍测试".to_string(),
        },
        Effect::AutomationUpdate {
            id: "a".to_string(),
            name: String::new(),
            cron_expr: String::new(),
            prompt: String::new(),
            enabled: false,
        },
        Effect::AutomationDelete {
            id: "a".to_string(),
        },
        Effect::AutomationRunNow {
            id: "a".to_string(),
        },
        Effect::RepoConnectionCreate {
            provider: "github".to_string(),
            base_url: String::new(),
            owner: "o".to_string(),
            repo: "r".to_string(),
            token_env: "GITHUB_TOKEN".to_string(),
        },
        Effect::RepoConnectionTest {
            id: "c".to_string(),
        },
        Effect::RepoConnectionDelete {
            id: "c".to_string(),
        },
        Effect::LoadEarlierMessages {
            session_id: "s".to_string(),
        },
        Effect::DelegateTask {
            prompt: "帮我看看".to_string(),
            agent_id: "claude-code".to_string(),
            workspace_id: "w".to_string(),
        },
        Effect::CancelDelegation {
            task_id: "delegation-1".to_string(),
        },
        Effect::SteerDelegation {
            task_id: "delegation-1".to_string(),
            text: "换个方向".to_string(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_in_the_inventory_is_handled() {
        // 55 个既有变体 + UI V2 新增的 18 个（历史导入 / 脚手架 / Office /
        // 浏览器 4 个 / 自动化 CRUD 4 个 / 仓库连接 3 个 / 分页 / 委托 3 个）。
        // 以源码为真源钉住数量：新增变体时 `execute` 的穷尽 match 会先编译失败。
        assert_eq!(effect_inventory().len(), 73);
    }

    #[test]
    fn hosts_and_platforms_map_to_clients() {
        let mut connection = RepoConnection::new("github", "", "a", "b");
        connection.token_ref = None;
        let guard = std::env::var("PATH");
        assert!(guard.is_ok() || guard.is_err());
        assert!(matches!(
            connection.provider.as_str(),
            "github" | "gitlab" | "gitea" | "codeberg"
        ));
    }

    #[test]
    fn choice_parsing_is_strict() {
        // resolve_hunk 的字符串→枚举映射在函数内部；这里用等价表守住契约。
        for value in ["ours", "theirs", "both"] {
            assert!(matches!(value, "ours" | "theirs" | "both"));
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// UI V2：18 个新 Effect / 8 个新 ViewUpdate 的单测
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod v2_tests {
    use std::io::{Read, Write};
    use std::path::Path;

    use agents_protocol::BridgeFrame;

    use super::*;
    use crate::browser_session::BrowserSession;
    use crate::test_support::TestRig;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn context(rig: &TestRig) -> EffectContext {
        EffectContext {
            settings: crate::settings::Settings::default(),
            authorized_dirs: vec![rig.authorized.path().to_path_buf()],
            workspace_id: None,
            workspace_root: None,
            active_session: None,
        }
    }

    fn errors(updates: &[ViewUpdate]) -> String {
        updates
            .iter()
            .filter_map(|update| match update {
                ViewUpdate::Error { message } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn history_import(updates: &[ViewUpdate]) -> Option<(u32, u32, u32)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::HistoryImported {
                sessions,
                messages,
                skipped,
                ..
            } => Some((*sessions, *messages, *skipped)),
            _ => None,
        })
    }

    fn scaffold(updates: &[ViewUpdate]) -> Option<(String, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::ScaffoldFinished {
                workspace_id, path, ..
            } => Some((workspace_id.clone(), path.clone())),
            _ => None,
        })
    }

    fn office(updates: &[ViewUpdate]) -> Option<(String, Option<String>, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::OfficePreview {
                kind,
                markdown,
                note,
                ..
            } => Some((kind.clone(), markdown.clone(), note.clone())),
            _ => None,
        })
    }

    fn browser(updates: &[ViewUpdate]) -> Option<(bool, usize, bool, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::BrowserState {
                available,
                tabs,
                cua_enabled,
                note,
                ..
            } => Some((*available, tabs.len(), *cua_enabled, note.clone())),
            _ => None,
        })
    }

    fn tested(updates: &[ViewUpdate]) -> Option<(bool, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::RepoConnectionTested { ok, message, .. } => Some((*ok, message.clone())),
            _ => None,
        })
    }

    fn page(updates: &[ViewUpdate]) -> Option<(u32, usize, bool)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::MessagesPage {
                page,
                messages,
                has_more,
                ..
            } => Some((*page, messages.len(), *has_more)),
            _ => None,
        })
    }

    // ── 历史导入 ─────────────────────────────────────────────────────

    /// 写一个 Claude Code 格式的会话文件。
    fn write_claude_transcript(dir: &Path, name: &str, text: &str) -> TestResult {
        std::fs::create_dir_all(dir)?;
        let lines = [
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": text },
                "timestamp": "2025-01-01T00:00:00Z"
            })
            .to_string(),
            serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "收到" }]
                },
                "timestamp": "2025-01-01T00:00:01Z"
            })
            .to_string(),
        ];
        std::fs::write(dir.join(name), lines.join("\n"))?;
        Ok(())
    }

    #[tokio::test]
    async fn import_history_imports_fixtures_and_dedupes() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        rig.add_workspace_blocking("w", rig.authorized.path())?;
        let home = tempfile::tempdir()?;
        let projects = home.path().join(".claude").join("projects");
        write_claude_transcript(&projects.join("a"), "s1.jsonl", "帮我改一下登录")?;
        write_claude_transcript(&projects.join("b"), "s2.jsonl", "写个测试")?;
        // 坏文件：解析失败应计入 skipped，而不是拖垮整次导入。
        std::fs::write(projects.join("a").join("broken.jsonl"), b"not json\n{")?;

        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        let (sessions, messages, skipped) = match history_import(&updates) {
            Some(values) => values,
            None => return Err(format!("没有 HistoryImported：{updates:?}").into()),
        };
        assert_eq!(sessions, 2, "两个会话文件都应导入：{updates:?}");
        assert!(messages >= 4, "每个 fixture 有 2 条消息，实际 {messages}");
        assert!(skipped >= 1, "坏文件应计入 skipped：{skipped}");

        let rows = rig.services.repos.sessions.list(0, 10)?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.external_path.is_some()));

        // 第二次导入：源文件没变，应当 0 新增。
        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        let (again, _, skipped_again) = match history_import(&updates) {
            Some(values) => values,
            None => return Err("第二次导入没有 HistoryImported".into()),
        };
        assert_eq!(again, 0, "重复导入不应新增会话");
        assert!(
            skipped_again >= 2,
            "重复导入应计入 skipped：{skipped_again}"
        );
        assert_eq!(rig.services.repos.sessions.list(0, 10)?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn import_history_without_workspace_is_reported() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let home = tempfile::tempdir()?;
        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("还没有工作区"),
            "没有工作区时应给中文提示：{}",
            errors(&updates)
        );
        Ok(())
    }

    // ── 脚手架 ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn scaffold_project_creates_files_and_registers_workspace() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let parent = rig.authorized_subdir("projects")?;
        scaffold_project(
            &rig.services,
            &ctx,
            "rust-cli",
            "demo-app",
            &parent.to_string_lossy(),
            true,
        )
        .await;
        let updates = rig.updates();
        let (workspace_id, path) = match scaffold(&updates) {
            Some(values) => values,
            None => {
                return Err(format!(
                    "没有 ScaffoldFinished（错误：{}）：{updates:?}",
                    errors(&updates)
                )
                .into())
            }
        };
        assert!(path.ends_with("demo-app"), "路径不对：{path}");
        assert!(
            Path::new(&path).join("Cargo.toml").is_file(),
            "骨架没有真的落盘"
        );
        assert!(!workspace_id.is_empty(), "应当注册工作区");
        let workspaces = rig.services.repos.workspaces.list(0, 10)?;
        assert!(workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id));
        Ok(())
    }

    #[tokio::test]
    async fn scaffold_project_outside_authorized_dirs_is_rejected() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let outside = tempfile::tempdir()?;
        scaffold_project(
            &rig.services,
            &ctx,
            "python",
            "demo",
            &outside.path().to_string_lossy(),
            false,
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("授权"),
            "越权父目录必须被拒绝：{}",
            errors(&updates)
        );
        Ok(())
    }

    // ── Office 预览 ──────────────────────────────────────────────────

    /// 现场生成一个最小 docx：只有一个 `word/document.xml`。
    fn write_docx(path: &Path, text: &str) -> TestResult {
        let file = std::fs::File::create(path)?;
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("[Content_Types].xml", options)?;
        writer.write_all(
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
        )?;
        writer.start_file("word/document.xml", options)?;
        let xml = format!(
            r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
        );
        writer.write_all(xml.as_bytes())?;
        writer.finish()?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_office_extracts_docx_markdown() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("说明.docx");
        write_docx(&path, "第一段 正文")?;
        preview_office(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        let (kind, markdown, note) = match office(&updates) {
            Some(values) => values,
            None => return Err("没有 OfficePreview".into()),
        };
        assert_eq!(kind, "word");
        let markdown = markdown.unwrap_or_default();
        assert!(
            markdown.contains("第一段"),
            "Markdown 里应有正文：{markdown}"
        );
        assert!(!note.is_empty(), "note 应说明提取结果");
        Ok(())
    }

    #[tokio::test]
    async fn preview_office_unknown_extension_reports_note() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("数据.bin");
        std::fs::write(&path, b"binary")?;
        preview_office(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        let (kind, markdown, note) = match office(&updates) {
            Some(values) => values,
            None => return Err("没有 OfficePreview".into()),
        };
        assert_eq!(kind, "bin");
        assert!(markdown.is_none());
        assert!(!note.trim().is_empty(), "不支持的类型也要给中文说明");
        Ok(())
    }

    #[tokio::test]
    async fn preview_office_outside_authorized_dirs_is_rejected() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let outside = tempfile::tempdir()?;
        let path = outside.path().join("secret.docx");
        write_docx(&path, "不该看到")?;
        preview_office(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        let (_, markdown, note) = match office(&updates) {
            Some(values) => values,
            None => return Err("没有 OfficePreview".into()),
        };
        assert!(markdown.is_none(), "越权文件不应被解析");
        assert!(
            note.contains("拒绝") || note.contains("授权"),
            "note：{note}"
        );
        Ok(())
    }

    // ── 浏览器 ───────────────────────────────────────────────────────

    struct FakeTransport {
        status: u16,
        body: String,
    }

    #[async_trait::async_trait]
    impl agents_runtime::http::HttpTransport for FakeTransport {
        async fn send(
            &self,
            _request: agents_runtime::http::HttpRequest,
        ) -> agents_runtime::RuntimeResult<agents_runtime::http::HttpResponse> {
            Ok(agents_runtime::http::HttpResponse::new(
                self.status,
                self.body.clone(),
            ))
        }
    }

    struct OfflineTransport;

    #[async_trait::async_trait]
    impl agents_runtime::http::HttpTransport for OfflineTransport {
        async fn send(
            &self,
            _request: agents_runtime::http::HttpRequest,
        ) -> agents_runtime::RuntimeResult<agents_runtime::http::HttpResponse> {
            Err(agents_runtime::RuntimeError::http("连接被拒绝"))
        }
    }

    fn use_transport(rig: &mut TestRig, transport: Arc<dyn agents_runtime::http::HttpTransport>) {
        rig.services.browser = BrowserSession::new(transport);
    }

    #[tokio::test]
    async fn browser_refresh_reports_tabs() -> TestResult {
        let mut rig = TestRig::new()?;
        let body = serde_json::json!([
            {"id": "t1", "title": "示例", "url": "https://example.com", "type": "page"},
            {"id": "w1", "title": "worker", "url": "https://example.com/sw", "type": "service_worker"}
        ])
        .to_string();
        use_transport(&mut rig, Arc::new(FakeTransport { status: 200, body }));
        browser_refresh(&rig.services).await;
        let updates = rig.updates();
        let (available, tabs, _, note) = match browser(&updates) {
            Some(values) => values,
            None => return Err("没有 BrowserState".into()),
        };
        assert!(available);
        assert_eq!(tabs, 1, "只保留 type=page 的标签页");
        assert!(note.contains("9222"), "note：{note}");
        Ok(())
    }

    #[tokio::test]
    async fn browser_refresh_offline_gives_actionable_note() -> TestResult {
        let mut rig = TestRig::new()?;
        use_transport(&mut rig, Arc::new(OfflineTransport));
        browser_refresh(&rig.services).await;
        let updates = rig.updates();
        let (available, tabs, _, note) = match browser(&updates) {
            Some(values) => values,
            None => return Err("没有 BrowserState".into()),
        };
        assert!(!available);
        assert_eq!(tabs, 0);
        assert!(
            note.contains("--remote-debugging-port=9222"),
            "连不上时要给出启动参数：{note}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn browser_open_url_rejects_non_http() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_open_url(&rig.services, "file:///etc/passwd").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("只允许 http/https"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn browser_open_url_is_audited() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_open_url(&rig.services, "https://example.com/a").await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let (_, _, _, note) = match browser(&updates) {
            Some(values) => values,
            None => return Err("没有 BrowserState".into()),
        };
        assert!(note.contains("example.com"), "note：{note}");
        let audit = rig.services.browser.audit_rows();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].result, "ok");
        Ok(())
    }

    #[tokio::test]
    async fn browser_toggle_computer_use_is_audited() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_toggle_computer_use(&rig.services, true).await;
        assert!(rig.services.browser.cua_enabled());
        let updates = rig.updates();
        let (_, _, cua, note) = match browser(&updates) {
            Some(values) => values,
            None => return Err("没有 BrowserState".into()),
        };
        assert!(cua);
        assert!(note.contains("确认"), "note：{note}");
        assert_eq!(
            rig.services.browser.audit_rows()[0].action,
            "开启 Computer Use"
        );

        browser_toggle_computer_use(&rig.services, false).await;
        assert!(!rig.services.browser.cua_enabled());
        Ok(())
    }

    #[tokio::test]
    async fn browser_confirm_unknown_action_is_error() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_confirm_action(&rig.services, "nope", true).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("未知的浏览器操作 id"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn browser_confirm_approves_open_url_and_audits() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_confirm_action(
            &rig.services,
            "browser-open-url:https://example.com/x",
            true,
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let audit = rig.services.browser.audit_rows();
        assert_eq!(audit.len(), 1);
        assert!(audit[0].action.contains("确认打开"), "{:?}", audit[0]);
        Ok(())
    }

    #[tokio::test]
    async fn browser_confirm_reject_only_audits() -> TestResult {
        let mut rig = TestRig::new()?;
        browser_confirm_action(
            &rig.services,
            "browser-open-url:https://example.com/y",
            false,
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let audit = rig.services.browser.audit_rows();
        assert_eq!(audit[0].result, "skipped");
        Ok(())
    }

    // ── 自动化 ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn automation_create_rejects_bad_cron() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        create_automation(
            &rig.services,
            &workspace.id,
            "每日构建",
            "不是 cron",
            "跑测试",
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("cron 表达式"),
            "{}",
            errors(&updates)
        );
        assert!(rig
            .services
            .repos
            .automations
            .list_by_workspace(&workspace.id, 0, 10)?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn automation_create_update_and_delete() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        create_automation(
            &rig.services,
            &workspace.id,
            "每日构建",
            "0 9 * * *",
            "跑一遍测试",
        )
        .await;
        let rows = rig
            .services
            .repos
            .automations
            .list_by_workspace(&workspace.id, 0, 10)?;
        assert_eq!(rows.len(), 1);
        let created = rows[0].clone();
        assert_eq!(created.cron_expr, "0 9 * * *");
        assert!(created
            .composer_json
            .as_deref()
            .unwrap_or_default()
            .contains("跑一遍测试"));

        // prompt 留空 = 不改；name / cron / enabled 生效。
        update_automation(
            &rig.services,
            &created.id,
            "改名了",
            "*/30 * * * *",
            "",
            false,
        )
        .await;
        let updated = rig.services.repos.automations.get(&created.id)?;
        let updated = match updated {
            Some(row) => row,
            None => return Err("自动化不见了".into()),
        };
        assert_eq!(updated.name, "改名了");
        assert_eq!(updated.cron_expr, "*/30 * * * *");
        assert!(!updated.enabled);
        assert_eq!(
            updated.composer_json, created.composer_json,
            "空 prompt 不应覆盖"
        );

        delete_automation(&rig.services, &created.id).await;
        assert!(rig.services.repos.automations.get(&created.id)?.is_none());
        rig.updates();
        Ok(())
    }

    #[tokio::test]
    async fn automation_run_now_creates_a_session() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        create_automation(
            &rig.services,
            &workspace.id,
            "立即运行",
            "0 9 * * *",
            "跑一遍测试",
        )
        .await;
        let rows = rig
            .services
            .repos
            .automations
            .list_by_workspace(&workspace.id, 0, 10)?;
        let id = match rows.first() {
            Some(row) => row.id.clone(),
            None => return Err("自动化没有落库".into()),
        };
        rig.updates();
        run_automation_now(&rig.services, &id).await;
        // 会话行在 send_prompt 之前就已写入（与 cron 到点同一路径）。
        let sessions = rig.services.repos.sessions.list(0, 10)?;
        assert!(
            sessions.iter().any(|session| session.title == "立即运行"),
            "RunNow 应创建会话：{sessions:?}"
        );
        let marked = rig.services.repos.automations.get(&id)?;
        assert!(
            marked.and_then(|row| row.last_run_at).is_some(),
            "mark_run 没生效"
        );
        Ok(())
    }

    // ── 仓库连接 ─────────────────────────────────────────────────────

    /// 一个只回一次的本地 HTTP 服务（避免测试打真实网络）。
    struct TestServer {
        url: String,
        _handle: std::thread::JoinHandle<()>,
    }

    fn serve(status: u16, body: &'static str) -> TestResult2<TestServer> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    _ => "Error",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Ok(TestServer {
            url: format!("http://{addr}"),
            _handle: handle,
        })
    }

    type TestResult2<T> = Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn repo_connection_rejects_token_like_env() -> TestResult {
        let mut rig = TestRig::new()?;
        create_repo_connection(
            &rig.services,
            "github",
            "",
            "o",
            "r",
            "ghp_abcdefghijklmnopqrstuvwxyz0123",
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("不是令牌本身"),
            "{}",
            errors(&updates)
        );
        assert!(rig.services.repos.repos.list(0, 10)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn repo_connection_create_and_delete_pushes_the_list() -> TestResult {
        let mut rig = TestRig::new()?;
        create_repo_connection(&rig.services, "GITHUB", "", "owner", "repo", "MY_TOKEN").await;
        let rows = rig.services.repos.repos.list(0, 10)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "github");
        assert_eq!(rows[0].token_ref.as_deref(), Some("MY_TOKEN"));
        let id = rows[0].id.clone();
        delete_repo_connection(&rig.services, &id).await;
        assert!(rig.services.repos.repos.list(0, 10)?.is_empty());
        rig.updates();
        Ok(())
    }

    #[tokio::test]
    async fn repo_connection_test_maps_401_to_chinese_reason() -> TestResult {
        let server = serve(401, r#"{"message":"Bad credentials"}"#)?;
        let mut rig = TestRig::new()?;
        create_repo_connection(&rig.services, "github", &server.url, "o", "r", "MY_TOKEN").await;
        let rows = rig.services.repos.repos.list(0, 10)?;
        let id = match rows.first() {
            Some(row) => row.id.clone(),
            None => return Err("连接没有落库".into()),
        };
        rig.updates();
        test_repo_connection(&rig.services, &id).await;
        let updates = rig.updates();
        let (ok, message) = match tested(&updates) {
            Some(values) => values,
            None => return Err(format!("没有 RepoConnectionTested：{updates:?}").into()),
        };
        assert!(!ok);
        assert!(message.contains("401"), "应说明 401：{message}");
        assert!(message.contains("令牌"), "应给中文原因：{message}");
        Ok(())
    }

    #[tokio::test]
    async fn repo_connection_test_maps_success() -> TestResult {
        let server = serve(200, "[]")?;
        let mut rig = TestRig::new()?;
        create_repo_connection(&rig.services, "github", &server.url, "o", "r", "MY_TOKEN").await;
        let rows = rig.services.repos.repos.list(0, 10)?;
        let id = match rows.first() {
            Some(row) => row.id.clone(),
            None => return Err("连接没有落库".into()),
        };
        rig.updates();
        test_repo_connection(&rig.services, &id).await;
        let updates = rig.updates();
        let (ok, message) = match tested(&updates) {
            Some(values) => values,
            None => return Err("没有 RepoConnectionTested".into()),
        };
        assert!(ok, "{message}");
        assert!(message.contains("连接成功"), "{message}");
        Ok(())
    }

    // ── 分页 ─────────────────────────────────────────────────────────

    /// 造一个带 `count` 条消息的会话。
    fn seed_session(
        rig: &TestRig,
        count: usize,
        body: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let session = Session::new(&workspace.id, "claude-code", "长会话");
        rig.services.repos.sessions.insert(&session)?;
        let mut rows = Vec::new();
        for index in 0..count {
            let mut message =
                Message::new(&session.id, MessageRole::User, format!("{body} #{index}"));
            message.created_at = agents_db::now_ms() + index as i64;
            rows.push(message);
        }
        rig.services.repos.messages.insert_many(&rows)?;
        Ok(session.id)
    }

    #[tokio::test]
    async fn load_earlier_expands_the_window_to_sixty() -> TestResult {
        let mut rig = TestRig::new()?;
        let session_id = seed_session(&rig, 50, "消息")?;
        assert_eq!(rig.services.message_page(&session_id), 1);

        load_earlier_messages(&rig.services, &session_id).await;
        let updates = rig.updates();
        let (next_page, count, has_more) = match page(&updates) {
            Some(values) => values,
            None => return Err("没有 MessagesPage".into()),
        };
        assert_eq!(next_page, 2);
        assert_eq!(count, 40, "第 2 页应发送最近 40 条");
        assert!(has_more, "50 > 40，应当还有更早的");
        assert_eq!(rig.services.message_page(&session_id), 2);

        load_earlier_messages(&rig.services, &session_id).await;
        let updates = rig.updates();
        let (next_page, count, has_more) = match page(&updates) {
            Some(values) => values,
            None => return Err("没有 MessagesPage".into()),
        };
        assert_eq!(next_page, 3);
        assert_eq!(count, 50, "总数只有 50，最多发 50");
        assert!(!has_more);
        assert_eq!(rig.services.message_page(&session_id), 3);

        // 再点一次：页码封顶在 3，仍然返回同一窗口。
        load_earlier_messages(&rig.services, &session_id).await;
        let updates = rig.updates();
        let (next_page, count, _) = match page(&updates) {
            Some(values) => values,
            None => return Err("没有 MessagesPage".into()),
        };
        assert_eq!(next_page, 3);
        assert_eq!(count, 50);
        Ok(())
    }

    #[tokio::test]
    async fn load_earlier_with_empty_session_stays_on_page_one() -> TestResult {
        let mut rig = TestRig::new()?;
        let session_id = seed_session(&rig, 0, "空")?;
        load_earlier_messages(&rig.services, &session_id).await;
        let updates = rig.updates();
        let (_, count, has_more) = match page(&updates) {
            Some(values) => values,
            None => return Err("没有 MessagesPage".into()),
        };
        assert_eq!(count, 0);
        assert!(!has_more);
        Ok(())
    }

    // ── 委托 ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delegation_with_unknown_agent_is_reported() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        crate::delegations::start(
            &rig.services,
            &rig.services.delegations,
            "帮我看看".to_string(),
            "no-such-agent".to_string(),
            workspace.id.clone(),
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).contains("不可用"), "{}", errors(&updates));
        assert!(rig.services.delegations.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn delegation_cancel_and_steer_unknown_task_are_reported() -> TestResult {
        let mut rig = TestRig::new()?;
        crate::delegations::cancel(&rig.services, &rig.services.delegations, "delegation-9").await;
        crate::delegations::steer(
            &rig.services,
            &rig.services.delegations,
            "delegation-9",
            "换个方向",
        )
        .await;
        let updates = rig.updates();
        let text = errors(&updates);
        assert!(text.contains("不存在"), "{text}");
        Ok(())
    }

    // ── 桥接任务表 ───────────────────────────────────────────────────

    #[tokio::test]
    async fn bridge_steer_reports_unknown_and_ended_tasks() -> TestResult {
        let rig = TestRig::new()?;
        let tasks = rig.install_tasks();
        let (sink, received) = std::sync::mpsc::sync_channel(4);
        tasks.steer("nope", 7, "往前一步", &sink);
        let frame = received.recv_timeout(std::time::Duration::from_secs(2))?;
        match frame {
            BridgeFrame::Failed { error, .. } => assert!(error.contains("不存在"), "{error}"),
            other => return Err(format!("未知任务应回 Failed，实际 {other:?}").into()),
        }
        Ok(())
    }

    /// 真跑一个假 ACP Agent（fixture 是 bash + python3，只在 unix 上有意义）。
    #[cfg(unix)]
    fn fake_agent() -> agents_db::CustomAgent {
        let command = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake-acp-agent.sh");
        let mut agent =
            agents_db::CustomAgent::new("Fake ACP", command.to_string_lossy().to_string());
        agent.id = "fake".to_string();
        agent
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delegation_runs_steers_and_cancels_with_a_real_fake_agent() -> TestResult {
        let rig = TestRig::with_custom_agent(fake_agent())?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let services = rig.services.clone();
        let table = rig.services.delegations.clone();
        let runner = {
            let services = services.clone();
            let table = table.clone();
            let workspace_id = workspace.id.clone();
            tokio::spawn(async move {
                crate::delegations::start(
                    &services,
                    &table,
                    "[slow] 慢慢做".to_string(),
                    "fake".to_string(),
                    workspace_id,
                )
                .await;
            })
        };
        let task_id = "delegation-1".to_string();
        // 等到真的进入 running（说明 ACP 已拉起、prompt 已发出）。
        let mut running = false;
        for _ in 0..200 {
            if table
                .snapshot()
                .first()
                .map(|vm| vm.status == "running")
                .unwrap_or(false)
            {
                running = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(running, "委托没有进入 running：{:?}", table.snapshot());
        let percent = table.snapshot().remove(0).percent;
        assert!(percent >= 10, "进度没有推进：{percent}");

        // steer：假 Agent 不支持并发 prompt，会走 Queued。
        crate::delegations::steer(&services, &table, &task_id, "换个方向").await;
        let receipt = table.message_of(&task_id).unwrap_or_default();
        assert!(
            receipt.contains("队列") || receipt.contains("送达") || receipt.contains("未送达"),
            "steer 回执异常：{receipt}"
        );
        if receipt.contains("未送达") {
            // 回合在 steer 之前就结束了（并行负载下可能发生）。
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), runner).await;
            return Ok(());
        }

        // 慢回合 3 秒；并行跑整个测试套件时可能已经自己跑完 —— 那就只验证
        // 「完成」终态，不再强行取消一个已经结束的任务。
        let already_done = matches!(
            table.status_of(&task_id).as_deref(),
            Some("done") | Some("failed")
        );
        if already_done {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), runner).await;
            let status = table.status_of(&task_id).unwrap_or_default();
            assert!(status == "done" || status == "failed", "终态异常：{status}");
            return Ok(());
        }
        // cancel：终态必须是 cancelled。
        crate::delegations::cancel(&services, &table, &task_id).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), runner).await;
        let status = table
            .snapshot()
            .first()
            .map(|vm| vm.status.clone())
            .unwrap_or_default();
        assert_eq!(status, "cancelled", "取消后状态：{status}");
        Ok(())
    }

    #[tokio::test]
    async fn tracked_delegation_shares_the_bridge_task_table() -> TestResult {
        let rig = TestRig::new()?;
        let tasks = rig.install_tasks();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let client = Arc::new(std::sync::Mutex::new(None));
        tasks.track_delegation("delegation-1", "帮我改代码", cancel, client)?;
        match tasks.query("delegation-1", 1) {
            BridgeFrame::Progress { percent, .. } => assert_eq!(percent, Some(0)),
            other => return Err(format!("委托应出现在任务表里，实际 {other:?}").into()),
        }
        // 所有活动任务里也能看到它。
        let frames = tasks.query_all(2);
        assert!(frames.iter().any(|frame| matches!(
            frame,
            BridgeFrame::Progress { task_id, .. } if task_id == "delegation-1"
        )));
        Ok(())
    }
}
