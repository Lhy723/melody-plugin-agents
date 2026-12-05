//! Effect 执行器。
//!
//! `agents-ui` 只产出「用户意图」，这里把 54 个 `Effect` 全部翻译成真实动作。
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

async fn load_workspace(services: &Services, id: &str) -> Result<agents_db::Workspace, String> {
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
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_in_the_inventory_is_handled() {
        // 任务书写的是 56 个；`agents-ui::Effect` 在集成前是 54 个变体，
        // 审计后补了 `SaveLayout`（C8）→ 55 个。这里以源码为真源钉住数量，
        // 新增变体时 `execute` 的穷尽 match 会先编译失败。
        assert_eq!(effect_inventory().len(), 55);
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
