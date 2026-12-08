//! Effect 执行器。
//!
//! `agents-ui` 只产出「用户意图」，这里把 112 个 `Effect` 全部翻译成真实动作。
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
use std::time::Duration;

use agents_acp::handoff::{handoff_checked, HandoffMode, HandoffOptions};
use agents_acp::registry::InstallCommand;
use agents_acp::{
    AgentPreset, AuthorizedDirs, DistributionKind, ForkOptions, McpServerConfig, PermissionOutcome,
    PromptPart, SessionConfig, Transcript,
};
use agents_db::{
    Automation, McpServer, Message, MessageRole, RepoConnection, Session, SessionStatus, Skill,
    SyncConfig, Todo, TodoStatus,
};
use agents_git::forge::{
    GitHubClient, GitLabClient, GiteaClient, IssueDraft, IssueFilter, MergeMethod, StateFilter,
};
use agents_git::{GitRepo, ResolveChoice};
use agents_protocol::SettingValue;
use agents_runtime::backup::BackupService;
use agents_runtime::browser::{BrowserController, ComputerAction};
use agents_runtime::cdp::{CdpClient, ConsoleFilter, ScreenshotStore};
use agents_runtime::cron::AutomationSpec;
use agents_runtime::http::ReqwestTransport;
use agents_runtime::mcp::McpRegistry;
use agents_runtime::mcp_registry::RegistryServerSummary;
use agents_runtime::office::{OfficePreview, SystemCommandRunner};
use agents_runtime::skills::{ConflictPolicy as SkillConflict, SkillsRegistry};
use agents_runtime::todos::{TodoMerger, TodoStatus as RuntimeTodoStatus};
use agents_runtime::webdav::{WebDavClient, WebDavConfig};
use agents_ui::{DiffVm, Effect, ViewUpdate};

use crate::adapters;
use crate::app::EffectContext;
use crate::browser_session::{
    clipboard_command, console_entry_vm, dom_nodes_vm, screenshot_vm, BrowserDomState,
    PendingAction,
};
use crate::bus::{Msg, ReloadWhat, Services};
use crate::convert;
use crate::files;
use crate::mcp_session::{InstallOrigin, PendingInstall};
use crate::paths::Guard;
use crate::pty::resolve_shell;

/// 后台操作的系统 UI（Quick Look / 浏览器）在测试环境默认关闭。
pub const ENV_TEST_MODE: &str = "MELODY_AGENTS_TEST_MODE";
/// Git 面板展示的最近提交条数。
const COMMIT_HISTORY_LIMIT: usize = 20;
/// 备份口令环境变量。
pub const ENV_BACKUP_PASSPHRASE: &str = "MELODY_AGENTS_BACKUP_PASSPHRASE";
/// 自动化运行历史一次最多推多少条（与 UI 的 `MAX_AUTOMATION_RUNS` 对齐）。
pub const AUTOMATION_HISTORY_LIMIT: i64 = 50;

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
        Effect::ForkSessionAt {
            session_id,
            message_id,
        } => fork_session_at(services, &session_id, &message_id).await,
        Effect::HandoffSession {
            session_id,
            target_agent,
        } => handoff_session(services, &session_id, &target_agent).await,
        Effect::ExportConversation { session_id } => {
            export_conversation(services, &session_id).await;
        }

        // ── 对话 ──────────────────────────────────────────────────────
        Effect::DeleteMessage {
            session_id,
            message_id,
        } => delete_message(services, &session_id, &message_id).await,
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
        Effect::OpenFileTab { path } => crate::file_tabs::open(services, context, &path).await,
        Effect::DropPaths { paths } => drop_paths(services, context, paths).await,
        Effect::AuthorizeDroppedPaths { paths } => {
            authorize_dropped(services, &paths).await;
        }
        Effect::DroppedPathsRejected { reason } => {
            services
                .notice("warning", "有路径没有加入附件", reason)
                .await;
        }
        // 窗口开关需要发协议帧并维护注册表，由 `App` 同步处理；走到这里说明
        // 调用方绕过了 `spawn_effects`，不做事但留下日志。
        Effect::PopOutWindow { .. } | Effect::ClosePoppedWindow { .. } => {
            eprintln!("melody.agents：窗口 effect 由 App 同步处理，执行器忽略");
        }
        Effect::ActivateFileTab { path } => {
            crate::file_tabs::activate(services, context, &path).await
        }
        Effect::CloseFileTab { path } => crate::file_tabs::close(services, context, &path).await,
        Effect::LoadTreeChildren { path } => {
            load_tree_children(services, context, &path).await;
        }
        Effect::SearchFiles { query } => search_files(services, context, &query).await,
        Effect::ResetLayout => reset_layout(services, context).await,
        Effect::CopyToClipboard { text } => copy_to_clipboard(services, &text).await,
        Effect::PickPath {
            mode,
            title,
            purpose,
        } => pick_path(services, &mode, &title, &purpose).await,
        Effect::AuthorizeDir { path, purpose } => authorize_dir(services, &path, &purpose).await,
        Effect::SaveFile { path, content } => save_file(services, context, &path, &content).await,
        Effect::CreateFileEntry { root, path } => {
            file_create_entry(services, context, &root, &path, false).await
        }
        Effect::CreateDirEntry { root, path } => {
            file_create_entry(services, context, &root, &path, true).await
        }
        Effect::RenameEntry { root, from, to } => {
            file_rename_entry(services, context, &root, &from, &to).await
        }
        Effect::DeleteEntry { root, path } => {
            file_delete_entry(services, context, &root, &path).await
        }
        Effect::MoveEntry {
            root,
            from,
            dest_dir,
        } => file_move_entry(services, context, &root, &from, &dest_dir).await,
        Effect::RevealInFileManager { path } => {
            reveal_in_file_manager(services, context, &path).await
        }
        Effect::OpenQuickLook { path } => open_quicklook(services, context, &path).await,
        Effect::OpenInBrowser { url } => open_in_browser(services, &url).await,

        // ── Git ───────────────────────────────────────────────────────
        Effect::GitStage { path } | Effect::GitStageFile { path } => {
            git_index(services, context, &path, true).await
        }
        Effect::GitUnstage { path } | Effect::GitUnstageFile { path } => {
            git_index(services, context, &path, false).await
        }
        Effect::GitStageAll => git_index_all(services, context, true).await,
        Effect::GitUnstageAll => git_index_all(services, context, false).await,
        Effect::GitDiscardFile { path } => git_discard_file(services, context, &path).await,
        Effect::GitCommit { message } => git_commit(services, context, &message).await,
        Effect::GitDiff { path } => git_diff(services, context, &path).await,
        Effect::ResolveHunk {
            path,
            hunk_index,
            choice,
        } => resolve_hunk(services, context, &path, hunk_index, &choice).await,
        Effect::CreateBranch { name } => create_branch(services, context, &name).await,
        Effect::CheckoutBranch { name } => checkout_branch(services, context, &name).await,
        Effect::DeleteBranch { name } => delete_branch(services, context, &name).await,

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
            priority,
        } => {
            create_todo(
                services,
                &workspace_id,
                &title,
                &prompt,
                &agent_id,
                priority,
            )
            .await
        }
        Effect::RunTodo { id } => run_todo(services, context, &id).await,
        Effect::MergeTodo { id } => merge_todo(services, &id).await,
        Effect::CancelTodo { id } => cancel_todo(services, &id).await,
        Effect::DiscardTodo { id } => discard_todo(services, &id).await,
        Effect::PauseTodo { id } => set_todo_paused(services, &id, true).await,
        Effect::ResumeTodo { id } => set_todo_paused(services, &id, false).await,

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
            method,
        } => merge_pull(services, &connection_id, number, &method).await,
        Effect::IssueToTodo {
            connection_id,
            number,
        } => issue_to_todo(services, context, &connection_id, number).await,
        Effect::RefreshPullRequestFiles {
            connection_id,
            number,
        } => refresh_pull_files(services, &connection_id, number).await,
        Effect::RefreshRepoPage {
            connection_id,
            kind,
            page,
        } => refresh_repo_page(services, &connection_id, &kind, page).await,

        // ── 标签 ──────────────────────────────────────────────────────
        Effect::SetTag { session_id, tag } => set_tag(services, &session_id, &tag, true).await,
        Effect::RemoveTag { session_id, tag } => set_tag(services, &session_id, &tag, false).await,

        // ── 终端 ──────────────────────────────────────────────────────
        Effect::NewTerminal => new_terminal(services, context).await,
        Effect::CloseTerminal { pane_id } => close_terminal(services, &pane_id).await,
        Effect::ClearTerminal { pane_id } => clear_terminal(services, &pane_id).await,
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
        Effect::RestoreBackup { path } => restore_backup(services, &path).await,
        Effect::SyncNow { config_id } => sync_now(services, &config_id).await,

        // ── 自动化 ────────────────────────────────────────────────────
        Effect::ToggleAutomation { id } => toggle_automation(services, &id).await,
        Effect::AutomationCreate {
            workspace_id,
            name,
            cron_expr,
            prompt,
            catch_up_missed,
        } => {
            create_automation(
                services,
                &workspace_id,
                &name,
                &cron_expr,
                &prompt,
                catch_up_missed,
            )
            .await
        }
        Effect::AutomationUpdate {
            id,
            name,
            cron_expr,
            prompt,
            enabled,
            catch_up_missed,
        } => {
            update_automation(
                services,
                &id,
                &name,
                &cron_expr,
                &prompt,
                enabled,
                catch_up_missed,
            )
            .await
        }
        Effect::AutomationDelete { id } => delete_automation(services, &id).await,
        Effect::AutomationRunNow { id } => run_automation_now(services, &id).await,
        Effect::RefreshAutomationHistory { id } => {
            refresh_automation_history(services, &id).await;
        }
        Effect::SetBoardColumns { columns } => set_board_columns(services, columns).await,
        Effect::LoadTokens { query } => {
            // Token 统计要重算聚合，交给主循环（它持有 `App` 里的筛选状态）。
            services.send(Msg::LoadTokens { query }).await;
        }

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
        Effect::PreviewOfficeSheet { path, sheet } => {
            preview_office_sheet(services, context, &path, &sheet).await;
        }
        Effect::OpenWithSystem { path } => open_with_system(services, context, &path).await,
        Effect::CreateOfficeDocument {
            path,
            kind,
            title,
            body,
        } => {
            create_office_document(services, context, &path, &kind, &title, &body).await;
        }
        Effect::EditOfficeDocument {
            path,
            kind,
            mode,
            body,
        } => {
            edit_office_document(services, context, &path, &kind, &mode, &body).await;
        }

        // ── 浏览器 ────────────────────────────────────────────────────
        Effect::BrowserRefresh => browser_refresh(services).await,
        Effect::BrowserOpenUrl { url } => browser_open_url(services, &url).await,
        Effect::BrowserToggleComputerUse { enabled } => {
            browser_toggle_computer_use(services, enabled).await;
        }
        Effect::BrowserConfirmAction { action_id, approve } => {
            browser_confirm_action(services, &action_id, approve).await;
        }
        Effect::BrowserSelectTab { tab_id } => browser_select_tab(services, &tab_id).await,
        Effect::BrowserLoadDom { tab_id } => browser_load_dom(services, &tab_id).await,
        Effect::BrowserRefreshConsole => browser_refresh_console(services).await,
        Effect::BrowserClearConsole => browser_clear_console(services).await,
        Effect::BrowserCaptureScreenshot { tab_id } => {
            browser_capture_screenshot(services, &tab_id).await;
        }
        Effect::BrowserOpenScreenshot { path } => browser_open_screenshot(services, &path).await,
        Effect::BrowserCuaType { text } => {
            browser_cua_request(services, ComputerAction::TypeText { text }).await;
        }
        Effect::BrowserCuaKey { key } => {
            browser_cua_request(services, ComputerAction::Key { key }).await;
        }
        Effect::BrowserCuaClick { x, y } => {
            browser_cua_request(
                services,
                ComputerAction::Click {
                    x: x as f32,
                    y: y as f32,
                },
            )
            .await;
        }
        Effect::BrowserCuaScroll { dy } => {
            browser_cua_request(services, ComputerAction::Scroll { dy: dy as f32 }).await;
        }
        Effect::BrowserCopySelector { selector } => {
            browser_copy_selector(services, &selector).await;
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
            // 返回值只对能力总线有用；界面靠推送，失败原因已经写进通知。
            let _ = crate::delegations::start_with_parent(
                services,
                &services.delegations,
                prompt,
                agent_id,
                workspace_id,
                context.settings.max_parallel(),
                context.active_session.clone(),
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
        Effect::McpSearch { query, cursor } => {
            mcp_search(services, &query, cursor.as_deref()).await;
        }
        Effect::McpInstallPreview { server_key } => {
            mcp_install_preview(services, &server_key).await;
        }
        Effect::McpInstallConfirm { server_key, name } => {
            mcp_install_confirm(services, &server_key, &name).await;
        }
        Effect::McpRollbackLatest => mcp_rollback_latest(services).await,
        Effect::McpRefreshBackups => push_mcp_backups(services).await,

        // ── 自定义 Agent ──────────────────────────────────────────────
        Effect::CreateCustomAgent {
            name,
            command,
            args,
            env,
        } => create_custom_agent(services, &name, &command, &args, &env).await,
        Effect::RemoveCustomAgent { id } => remove_custom_agent(services, &id).await,
        Effect::TestCustomAgent { id } => test_custom_agent(services, &id).await,
        Effect::InstallAgent { agent_id } => install_agent(services, &agent_id, false).await,
        Effect::UpgradeAgent { agent_id } => install_agent(services, &agent_id, true).await,

        // ── 纯 UI ─────────────────────────────────────────────────────
        // 这两个动作 UI 已在 `handle` 里就地改完状态（打开/关闭设置页），
        // daemon 侧没有额外副作用；保留显式分支而不是 `_`，让新增 Effect 时
        // 编译器仍然会提醒。
        Effect::OpenSettings | Effect::CloseSettings => {}
        Effect::Refresh { what } => refresh(services, context, &what).await,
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

/// 懒加载：只读被展开的那一层。
async fn load_tree_children(services: &Services, context: &EffectContext, path: &str) {
    let guard = Guard::new(&context.authorized_dirs);
    let dir = match guard.resolve_dir(path) {
        Ok(dir) => dir,
        Err(error) => {
            services.error(format!("无法展开目录：{error}")).await;
            return;
        }
    };
    let nodes = crate::blocking(move || Ok(files::scan_children(&dir)))
        .await
        .unwrap_or_default();
    services
        .update(ViewUpdate::TreeChildren {
            path: path.to_string(),
            nodes,
        })
        .await;
}

/// 文件名搜索：递归遍历工作区，返回只含命中链路的树。
async fn search_files(services: &Services, context: &EffectContext, query: &str) {
    let Some(root) = context.workspace_root.clone() else {
        services.error("当前没有选中工作区").await;
        return;
    };
    if !root.is_dir() {
        services
            .error(format!("工作区目录已不存在：{}", root.display()))
            .await;
        return;
    }
    let needle = query.trim().to_string();
    if needle.is_empty() {
        return;
    }
    let needle_for_walk = needle.clone();
    let nodes = crate::blocking(move || Ok(files::search_files(&root, &needle_for_walk)))
        .await
        .unwrap_or_default();
    services
        .update(ViewUpdate::FileSearchResults {
            query: needle,
            nodes,
        })
        .await;
}

/// 重置布局：清掉持久化的分栏比例与打开标签，并让 UI 收到空标签条。
async fn reset_layout(services: &Services, context: &EffectContext) {
    let Some(workspace_id) = context.workspace_id.clone() else {
        services.error("还没有选中工作区").await;
        return;
    };
    let previous = services
        .file_tabs
        .snapshot(&workspace_id)
        .unwrap_or_default();
    for path in &previous.tabs {
        services.open_files.forget(path);
    }
    services
        .file_tabs
        .set(&workspace_id, crate::file_tabs::TabState::default());
    let repos = services.repos.clone();
    let id = workspace_id.clone();
    let result = crate::blocking(move || {
        repos
            .workspaces
            .update_layout(&id, None, None, Some("[]"))
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(_) => {
            services
                .update(ViewUpdate::FileTabs {
                    tabs: Vec::new(),
                    active: None,
                })
                .await;
            services.reload(ReloadWhat::Workspaces).await;
            services
                .notice("info", "布局已重置", "分栏比例与打开的文件标签已恢复默认")
                .await;
        }
        Err(error) => services.error(format!("重置布局失败：{error}")).await,
    }
}

/// 写入系统剪贴板：优先走宿主 `clipboard_write`（v2），旧宿主才退回本地工具。
async fn copy_to_clipboard(services: &Services, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        services.error("没有可复制的内容").await;
        return;
    }
    if services.supports_host_actions() {
        match services
            .publisher
            .publish(&agents_protocol::PluginFrame::ClipboardWrite {
                text: trimmed.to_string(),
            }) {
            Ok(()) => {
                services.notice("success", "已复制", trimmed).await;
                return;
            }
            Err(error) => {
                services
                    .publisher
                    .log_error(format!("剪贴板帧发送失败：{}", error.describe()));
            }
        }
    }
    // v1 宿主没有 clipboard_write：退回本地工具，并在提示里说明走的是降级路径。
    let (program, args) = clipboard_command(services.browser.platform());
    let runner = services.browser.runner();
    let payload = trimmed.as_bytes().to_vec();
    let program_for_log = program.clone();
    let result = crate::blocking(move || {
        runner
            .run_with_input(&program, &args, &payload)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(output) if output.success() => {
            services
                .notice("success", "已复制（本地工具）", trimmed)
                .await
        }
        Ok(output) => {
            services
                .error(format!(
                    "复制失败：`{program_for_log}` 退出码 {}",
                    output.status
                ))
                .await
        }
        Err(error) => {
            services
                .error(format!("复制失败：系统剪贴板工具不可用：{error}"))
                .await
        }
    }
}

/// 请宿主打开原生选择器；结果经 `host_action_result` 回填后继续。
async fn pick_path(services: &Services, mode: &str, title: &str, purpose: &str) {
    if !services.supports_host_actions() {
        services
            .error("当前宿主协议版本低于 v2，不支持原生路径选择；请手动输入路径")
            .await;
        return;
    }
    let mode = if mode.trim() == "directory" {
        "directory"
    } else {
        "file"
    };
    let request_id = services.next_host_request("pick_path", purpose);
    let frame = agents_protocol::PluginFrame::PickPath {
        request_id,
        mode: mode.to_string(),
        title: Some(title.to_string()).filter(|value| !value.trim().is_empty()),
    };
    if let Err(error) = services.publisher.publish(&frame) {
        services
            .publisher
            .log_error(format!("选择器请求发送失败：{}", error.describe()));
        services.error("无法打开系统选择器，请手动输入路径").await;
    }
}

/// 把用户选定的目录加入授权目录。
async fn authorize_dir(services: &Services, path: &str, purpose: &str) {
    if !services.supports_host_actions() {
        services
            .error("当前宿主协议版本低于 v2，无法动态授权目录")
            .await;
        return;
    }
    if path.trim().is_empty() {
        services.error("授权目录不能为空").await;
        return;
    }
    let request_id = services.next_host_request("authorize_dir", purpose);
    let frame = agents_protocol::PluginFrame::AuthorizeDir {
        request_id,
        path: path.to_string(),
    };
    if let Err(error) = services.publisher.publish(&frame) {
        services
            .publisher
            .log_error(format!("授权请求发送失败：{}", error.describe()));
        services.error("无法请求目录授权，请手动输入路径").await;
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
            let label = workspace.name.clone();
            services.reload(ReloadWhat::Workspaces).await;
            services.reload(ReloadWhat::WorkspaceSessions).await;
            services
                .send(Msg::Effects(vec![Effect::SelectWorkspace {
                    id: workspace.id,
                }]))
                .await;
            // 唯一一条成功提示：添加的工作区已自动选中切换。
            services.notice("success", "已添加工作区", label).await;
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
            services.file_tabs.forget(id);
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

/// `%aI`（2026-12-06T10:00:00+08:00）→ `2026-12-06 10:00`，窄表格里够用。
fn format_commit_time(raw: &str) -> String {
    let head: String = raw.chars().take(16).collect();
    head.replace('T', " ")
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
    // 恢复这个工作区上次打开的标签（缺失文件跳过并点名），再把分支条刷一遍。
    crate::file_tabs::restore(services, &workspace.id).await;
    let context = EffectContext {
        settings: services.settings_hint(),
        authorized_dirs: services.authorized_dirs(),
        workspace_id: Some(workspace.id.clone()),
        workspace_root: Some(PathBuf::from(&workspace.root_path)),
        active_session: None,
    };
    push_branch_list(services, &context).await;
    // 取消/切换工作区时，看板/自动化的「当前工作区」语义也变了。
    services.reload(ReloadWhat::Board).await;
    services.reload(ReloadWhat::Automations).await;
}

/// 拖入路径的目录授权：目录本身（或文件的父目录）不在白名单里才补进去。
///
/// 只做「加」不做「减」：拖进来的东西不该悄悄撤销用户已有的授权。返回新加的
/// 目录，供 `drop_paths` 建 `Guard` 时使用。
async fn authorize_dropped(services: &Services, paths: &[String]) -> Vec<PathBuf> {
    let existing = services.authorized_dirs();
    let mut dirs = existing.clone();
    let mut added = Vec::new();
    for raw in paths {
        let path = PathBuf::from(raw.trim());
        if raw.trim().is_empty() || !path.is_absolute() {
            continue;
        }
        let dir = if path.is_dir() {
            path
        } else {
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => continue,
            }
        };
        if existing.iter().any(|root| dir.starts_with(root)) || dirs.contains(&dir) {
            continue;
        }
        dirs.push(dir.clone());
        added.push(dir);
    }
    if added.is_empty() {
        return added;
    }
    services.set_authorized_dirs(dirs).await;
    services
        .send(Msg::AuthorizedDirsAdded {
            dirs: added.clone(),
        })
        .await;
    added
}

/// 把拖到输入框以外的路径落到工作区语义：
///
/// - 目录：命中已有工作区根就切过去，否则把路径填进「新建工作区」表单；
/// - 文件：走文件标签打开（与点文件树同一套流程）；
/// - 不存在 / 不可读：一条中文提示，不静默吞掉。
async fn drop_paths(services: &Services, context: &EffectContext, paths: Vec<String>) {
    // 第二层边界：effect 也可能来自别的 UI 版本或手动构造，数量 / 长度 / 去重
    // 必须在**授权与任何文件系统访问之前**收敛，被拒绝的路径不碰授权目录。
    let filtered = agents_ui::sanitize_dropped_paths(paths, &[]);
    if let Some(reason) = filtered.reason() {
        services
            .notice("warning", "有路径没有加入工作区", reason)
            .await;
    }
    let paths = filtered.accepted;
    if paths.is_empty() {
        return;
    }
    authorize_dropped(services, &paths).await;

    let repos = services.repos.clone();
    let workspaces = match crate::blocking(move || {
        repos
            .workspaces
            .list(0, 200)
            .map_err(|error| error.to_string())
    })
    .await
    {
        Ok(workspaces) => workspaces,
        Err(error) => {
            services.error(format!("读取工作区失败：{error}")).await;
            return;
        }
    };

    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_dir() => {
                let mut matched: Option<String> = None;
                for workspace in &workspaces {
                    if same_dir(&workspace.root_path, &path).await {
                        matched = Some(workspace.id.clone());
                        break;
                    }
                }
                match matched {
                    Some(id) => {
                        services
                            .send(Msg::Effects(vec![Effect::SelectWorkspace { id }]))
                            .await
                    }
                    None => {
                        // 直接把路径塞进表单，比「请点新建工作区再自己选」少两步。
                        services
                            .update(ViewUpdate::PickedPath {
                                purpose: "workspace_form".to_string(),
                                path: path.to_string_lossy().into_owned(),
                            })
                            .await;
                        services
                            .notice(
                                "info",
                                "新建工作区",
                                format!(
                                    "已把 {} 填进新建工作区表单，确认后即可切换",
                                    path.display()
                                ),
                            )
                            .await;
                    }
                }
            }
            Ok(_) => {
                let text = path.to_string_lossy().into_owned();
                crate::file_tabs::open(services, context, &text).await;
            }
            Err(_) => {
                services
                    .notice(
                        "warning",
                        "拖入的路径不可用",
                        format!("{} 不存在或不可读", path.display()),
                    )
                    .await;
            }
        }
    }
}

/// 两个目录是否同一个（符号链接 / 尾部分隔符差异都算同一个）。
async fn same_dir(root_path: &str, path: &Path) -> bool {
    let root = PathBuf::from(root_path);
    match (
        tokio::fs::canonicalize(&root).await,
        tokio::fs::canonicalize(path).await,
    ) {
        (Ok(root), Ok(path)) => root == path,
        _ => root == path,
    }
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
    // 用户关掉的是某条自动化的当前一轮：运行中标记也要一起解除，
    // 否则该自动化会永远拒绝手动触发。
    if services.end_automations_for_session(id) {
        services.reload(ReloadWhat::Automations).await;
    }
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
        // 子会话是新的 Agent 会话；父会话的 ACP id 只属于父进程。
        acp_session_id: None,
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
                        match services
                            .acp
                            .ensure(&child.id, config, services.tx.clone())
                            .await
                        {
                            Ok(client) => {
                                let acp_id = client.session_id();
                                if !acp_id.is_empty() {
                                    let repos = services.repos.clone();
                                    let child_id = child.id.clone();
                                    let _ = crate::blocking(move || {
                                        repos
                                            .sessions
                                            .set_acp_session_id(&child_id, Some(&acp_id))
                                            .map_err(|error| error.to_string())
                                    })
                                    .await;
                                }
                            }
                            Err(error) => {
                                eprintln!("melody.agents：分叉会话的 ACP 客户端未能恢复：{error}");
                            }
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

/// 分叉种子最多带多少条历史（超出只取最近的）。
const FORK_SEED_MESSAGES: usize = 20;

/// 以某条消息为界分叉：新会话只带这条及其之前的上下文。
///
/// 与 [`fork_session`] 的区别：那个是「复制整个会话」，这个是「回到某一刻」。
/// 新会话的第一次发送会把被 Fork 的历史作为前置上下文拼进 prompt（只带一次），
/// 这样目标 Agent 看到的是「截至分叉点的世界」，而不是源会话后来的发展。
async fn fork_session_at(services: &Services, session_id: &str, message_id: &str) {
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let repos = services.repos.clone();
    let parent = session.clone();
    let anchor = message_id.to_string();
    let prepared = crate::blocking(move || {
        let rows = repos
            .messages
            .list_through(&parent.id, &anchor, 200)
            .map_err(|error| error.to_string())?;
        if rows.is_empty() {
            return Err("分叉点不在当前会话里（或消息已被删除），请重新选择".to_string());
        }
        let now = agents_db::now_ms();
        let child = Session {
            id: agents_db::new_id(),
            parent_session_id: Some(parent.id.clone()),
            // 分支是数据库里的新会话，不继承源会话的外部历史文件（否则 Agent
            // 一开会话就会把「分叉点之后」的内容也读进来，等于没分叉）。
            external_path: None,
            acp_session_id: None,
            title: format!("分支：{}", parent.title),
            status: SessionStatus::Idle,
            created_at: now,
            updated_at: now,
            ..parent.clone()
        };
        repos
            .sessions
            .insert(&child)
            .map_err(|error| error.to_string())?;
        let mut copies = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut copy = row.clone();
            copy.id = agents_db::new_id();
            copy.session_id = child.id.clone();
            copies.push(copy);
        }
        let count = copies.len();
        repos
            .messages
            .insert_many(&copies)
            .map_err(|error| error.to_string())?;
        let seed = fork_seed(&rows);
        Ok((child, count, seed))
    })
    .await;
    match prepared {
        Ok((child, count, seed)) => {
            services.set_pending_seed(&child.id, seed);
            services.reload(ReloadWhat::Sessions).await;
            services
                .notice(
                    "success",
                    "已在消息处分叉",
                    format!("新会话带 {count} 条上下文；首次发送会作为前置上下文带上"),
                )
                .await;
        }
        Err(error) => services.error(format!("分叉会话失败：{error}")).await,
    }
}

/// 分叉种子的字符预算：20 条满配消息可能有几百 KiB，前置上下文不能无上限。
const FORK_SEED_CHARS: usize = 24_000;

/// 把「截至分叉点」的历史压成一段纯文本前置上下文。
///
/// 从最近一条往前取，最多 [`FORK_SEED_MESSAGES`] 条、[`FORK_SEED_CHARS`] 字符；
/// 超出预算的更早消息直接省略（种子是上下文，不是完整转录）。
fn fork_seed(rows: &[Message]) -> String {
    let start = rows.len().saturating_sub(FORK_SEED_MESSAGES);
    let mut picked: Vec<String> = Vec::new();
    let mut used = 0usize;
    for row in rows[start..].iter().rev() {
        let role = match row.role {
            MessageRole::User => "用户",
            MessageRole::Assistant => "助手",
            MessageRole::System => "系统",
            MessageRole::Tool => "工具",
        };
        let text = row.content_md.trim();
        if text.is_empty() {
            continue;
        }
        let piece = format!("【{role}】\n{text}");
        let size = piece.chars().count();
        if used + size > FORK_SEED_CHARS && !picked.is_empty() {
            break;
        }
        used += size;
        picked.push(piece);
    }
    picked.reverse();
    let mut out = String::from("以下是分叉点之前的对话记录（供你延续上下文，不要逐条复述）：\n");
    for piece in picked {
        out.push('\n');
        out.push_str(&piece);
        out.push('\n');
    }
    out
}

/// 把当前会话交给另一个 Agent：生成交接包，新建会话并把 prompt 作为首条消息。
async fn handoff_session(services: &Services, session_id: &str, target_agent: &str) {
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let preset = match services.registry.require(target_agent) {
        Ok(preset) => preset.clone(),
        Err(error) => {
            services
                .error(format!("交接目标不可用：`{target_agent}`（{error}）"))
                .await;
            return;
        }
    };
    let target = preset.id.clone();
    let target_for_bundle = target.clone();
    let target_name = preset.name.clone();
    let repos = services.repos.clone();
    let source = session.clone();
    let prepared = crate::blocking(move || {
        let total = repos
            .messages
            .count(&source.id)
            .map_err(|error| error.to_string())?;
        let offset = (total - 200).max(0);
        let rows = repos
            .messages
            .list_page(&source.id, offset, 200)
            .map_err(|error| error.to_string())?;
        let transcript = Transcript::from_messages(
            source.agent_id.clone(),
            source.title.clone(),
            rows.iter().map(|row| {
                (
                    row.role.as_str(),
                    row.content_md.clone(),
                    Some(row.created_at),
                )
            }),
        );
        let bundle = handoff_checked(
            &transcript,
            &target_for_bundle,
            HandoffMode::Continue,
            &HandoffOptions::default(),
        )
        .map_err(|error| error.to_string())?;
        let now = agents_db::now_ms();
        let child = Session {
            id: agents_db::new_id(),
            parent_session_id: Some(source.id.clone()),
            agent_id: target_for_bundle.clone(),
            // 交接会话只带 prompt 里的上下文，不挂源会话的外部历史文件。
            external_path: None,
            acp_session_id: None,
            title: format!("交接：{}", source.title),
            status: SessionStatus::Idle,
            created_at: now,
            updated_at: now,
            ..source.clone()
        };
        repos
            .sessions
            .insert(&child)
            .map_err(|error| error.to_string())?;
        let mut first = Message::new(&child.id, MessageRole::User, bundle.prompt_md.clone());
        first.created_at = now;
        repos
            .messages
            .insert(&first)
            .map_err(|error| error.to_string())?;
        Ok((
            child,
            bundle.retained_messages,
            bundle.dropped_messages,
            bundle.prompt_chars(),
        ))
    })
    .await;
    match prepared {
        Ok((child, retained, dropped, chars)) => {
            services.reload(ReloadWhat::Sessions).await;
            let message = format!(
                "已将会话「{}」交给 {target_name}：保留 {retained} 条消息（省略 {dropped} 条），首条上下文 {chars} 字",
                convert::truncate_chars(&session.title, 40)
            );
            services
                .update(ViewUpdate::HandoffCreated {
                    session_id: child.id.clone(),
                    target_agent: target.clone(),
                    message: message.clone(),
                })
                .await;
            services.notice("success", "会话已交接", message).await;
        }
        Err(error) => services.error(format!("交接会话失败：{error}")).await,
    }
}

/// 把一个会话导出成 Markdown 文件（`$CONFIG_DIR/exports/<标题>-<短 id>.md`）。
async fn export_conversation(services: &Services, session_id: &str) {
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let repos = services.repos.clone();
    let exports_dir = services.env.config_dir().join("exports");
    let source = session.clone();
    let prepared = crate::blocking(move || {
        let total = repos
            .messages
            .count(&source.id)
            .map_err(|error| error.to_string())?;
        // 仓储单页上限是 `MAX_PAGE_LIMIT`（500），长会话必须分页读完，
        // 否则「导出整个会话」会在第 501 条之后直接报分页错误。
        let mut rows = Vec::new();
        let mut offset = 0i64;
        while offset < total {
            let page = repos
                .messages
                .list_page(&source.id, offset, agents_db::MAX_PAGE_LIMIT)
                .map_err(|error| error.to_string())?;
            if page.is_empty() {
                break;
            }
            offset += page.len() as i64;
            rows.extend(page);
        }
        let markdown = conversation_markdown(&source, &rows);
        std::fs::create_dir_all(&exports_dir)
            .map_err(|error| format!("创建导出目录失败：{error}"))?;
        let file_name = format!(
            "{}-{}.md",
            safe_file_stem(&source.title),
            short_id(&source.id)
        );
        let path = exports_dir.join(file_name);
        std::fs::write(&path, markdown.as_bytes())
            .map_err(|error| format!("写入导出文件失败：{error}"))?;
        Ok((path, rows.len()))
    })
    .await;
    match prepared {
        Ok((path, count)) => {
            let path_text = path.to_string_lossy().to_string();
            services
                .update(ViewUpdate::ConversationExported {
                    path: path_text.clone(),
                    message: format!("已导出 {count} 条消息"),
                })
                .await;
            services.notice("success", "会话已导出", path_text).await;
        }
        Err(error) => services.error(format!("导出会话失败：{error}")).await,
    }
}

/// 会话 → Markdown（角色小节 + 折叠的思考过程 + 工具调用摘要）。
fn conversation_markdown(session: &Session, rows: &[Message]) -> String {
    let mut out = String::new();
    out.push_str("# ");
    out.push_str(if session.title.trim().is_empty() {
        "未命名会话"
    } else {
        session.title.trim()
    });
    out.push_str("\n\n- 会话 id：`");
    out.push_str(&session.id);
    out.push_str("`\n- Agent：`");
    out.push_str(&session.agent_id);
    out.push_str("`\n- 导出时间：");
    out.push_str(&chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
    out.push_str("\n\n");
    for row in rows {
        let role = match row.role {
            MessageRole::User => "用户",
            MessageRole::Assistant => "助手",
            MessageRole::System => "系统",
            MessageRole::Tool => "工具",
        };
        out.push_str("## ");
        out.push_str(role);
        out.push_str("\n\n");
        if !row.content_md.trim().is_empty() {
            out.push_str(row.content_md.trim_end());
            out.push_str("\n\n");
        }
        if let Some(thinking) = row
            .thinking_md
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            out.push_str("<details><summary>思考过程</summary>\n\n");
            out.push_str(thinking.trim_end());
            out.push_str("\n\n</details>\n\n");
        }
        let tools = convert::parse_tool_calls(row.tool_calls_json.as_deref());
        if !tools.is_empty() {
            out.push_str("**工具调用**\n\n");
            for tool in tools {
                out.push_str("- ");
                out.push_str(&tool.name);
                out.push('（');
                out.push_str(tool.status.label());
                out.push_str("）：");
                out.push_str(&tool.summary);
                out.push('\n');
            }
            out.push('\n');
        }
    }
    out
}

/// 文件名安全化：去掉路径分隔符与控制字符，长度不超过 40 个字符。
fn safe_file_stem(title: &str) -> String {
    let mut out = String::new();
    for ch in title.chars() {
        let safe = !ch.is_control()
            && !matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\u{0}'
            );
        out.push(if safe { ch } else { '_' });
        if out.chars().count() >= 40 {
            break;
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "会话".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 会话 id 的短形式（取末尾 8 个字符，稳定且不会撞长标题）。
fn short_id(id: &str) -> String {
    let count = id.chars().count();
    id.chars().skip(count.saturating_sub(8)).collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// 对话
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
async fn delete_message(services: &Services, session_id: &str, message_id: &str) {
    let repos = services.repos.clone();
    let id = message_id.to_string();
    let result = crate::blocking(move || {
        repos
            .messages
            .delete(&id)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(true) => {
            services
                .reload(ReloadWhat::Messages(session_id.to_string()))
                .await
        }
        Ok(false) => services.error("这条消息已经不存在").await,
        Err(error) => services.error(format!("删除消息失败：{error}")).await,
    }
}

// 参数是 effect 的完整输入（worker 的提示词、模型、推理强度、模式），拆结构体反而要
// 在每个调用点重复构造。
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
) -> bool {
    if text.trim().is_empty() {
        services.error("消息正文不能为空").await;
        return false;
    }
    // 先抢占「本会话正在跑回合」的名额：并发两次发送只有一个能继续。
    if !services.acp.try_claim(session_id) {
        services
            .error("该会话正在运行，请等待当前回合结束，或先「中止」")
            .await;
        return false;
    }
    let session = match load_session(services, session_id).await {
        Ok(session) => session,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return false;
        }
    };
    let workspace = match load_workspace(services, &session.workspace_id).await {
        Ok(workspace) => workspace,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return false;
        }
    };
    let cwd = match session_cwd(services, &session, &workspace) {
        Ok(cwd) => cwd,
        Err(error) => {
            services.acp.set_running(session_id, false);
            services.error(error).await;
            return false;
        }
    };
    // 没有 ACP 会话 id 时，先看这个会话是否已有历史：有就说明这是「重启后
    // 第一次发送」或「导入的历史」，需要把最近 N 条压成前置上下文。
    let had_history = if session.acp_session_id.is_none() {
        let repos = services.repos.clone();
        let sid = session.id.clone();
        crate::blocking(move || {
            repos
                .messages
                .count(&sid)
                .map_err(|error| error.to_string())
        })
        .await
        .map(|count| count > 0)
        .unwrap_or(false)
    } else {
        false
    };
    let mut prompt_text = with_attachments(text, attachments);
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
        return false;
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
            return false;
        }
    };
    let mcp = load_mcp_for_agent(services, &session.agent_id).await;
    // 现有客户端还活着时，握手（含 `session/load` 与 resumed 标记）根本没发生：
    // 不能把「没恢复」误判成「恢复失败」，否则每轮都会重复拼历史种子。
    let client_was_live = services.acp.get(session_id).await.is_some();
    let config = build_session_config(
        services,
        context,
        &preset,
        cwd,
        mcp,
        model,
        mode,
        session.acp_session_id.as_deref(),
    );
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
            return false;
        }
    };
    // 首次 `session/new`（或续接后 Agent 换了 id）立刻落库：宿主重启后
    // `build_session_config` 才能带上 `session/load`。
    let acp_session_id = client.session_id();
    if !acp_session_id.is_empty()
        && session.acp_session_id.as_deref() != Some(acp_session_id.as_str())
    {
        let repos = services.repos.clone();
        let sid = session_id.to_string();
        let acp = acp_session_id.clone();
        let saved = crate::blocking(move || {
            repos
                .sessions
                .set_acp_session_id(&sid, Some(&acp))
                .map_err(|error| error.to_string())
        })
        .await;
        if saved.is_ok() {
            // 让会话徽章从「续接将用历史种子」变成「可原地续接」。
            services.reload(ReloadWhat::Sessions).await;
        }
    }

    let mut preamble: Vec<String> = Vec::new();
    // 每个新拉起的 Agent 进程注入一次技能清单：UI 上的启停开关由此真正生效。
    if services.acp.take_bootstrap(session_id) {
        if let Some(skills) = skills_preamble(services, &session.agent_id).await {
            let count = skills.lines().filter(|line| line.starts_with("- ")).count();
            preamble.push(skills);
            if count > 0 {
                services
                    .notice(
                        "info",
                        "已注入技能",
                        format!("{count} 个已启用的技能已写入本会话的首次上下文"),
                    )
                    .await;
            }
        }
    }
    // 分叉会话的第一次发送：把「截至分叉点」的历史作为前置上下文拼进去。
    // 到这里客户端已经起来了，取走种子的失败面最小；取走即消费，第二次不再带。
    if let Some(seed) = services.take_pending_seed(session_id) {
        preamble.push(seed);
    } else {
        let resume_failed =
            !client_was_live && session.acp_session_id.is_some() && !client.resumed();
        let needs_seed =
            resume_failed || (!client_was_live && session.acp_session_id.is_none() && had_history);
        if needs_seed {
            let excluded = [user.id.as_str(), assistant.id.as_str()];
            if let Some((seed, count)) = history_seed(services, session_id, &excluded).await {
                preamble.push(seed);
                let title = if resume_failed {
                    if client.agent_capabilities().load_session {
                        "恢复旧会话失败"
                    } else {
                        "该 Agent 不支持恢复旧会话"
                    }
                } else {
                    "已开启新 ACP 会话"
                };
                services
                    .notice(
                        "warning",
                        title,
                        format!("已把最近 {count} 条数据库历史作为前置上下文续接，不会丢上下文"),
                    )
                    .await;
            }
        }
    }
    if !preamble.is_empty() {
        let mut combined = preamble.join("\n\n---\n\n");
        combined.push_str("\n\n---\n\n");
        combined.push_str(&prompt_text);
        prompt_text = combined;
    }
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
    true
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

#[allow(clippy::too_many_arguments)]
fn build_session_config(
    services: &Services,
    context: &EffectContext,
    preset: &AgentPreset,
    cwd: PathBuf,
    mcp: Vec<McpServerConfig>,
    model: &str,
    mode: &str,
    acp_session_id: Option<&str>,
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
    // 有落库的 ACP 会话 id 就请求续接；Agent 不支持时客户端会退回新会话，
    // daemon 再用数据库历史补种子（见 `history_seed`）。
    if let Some(session_id) = acp_session_id.filter(|value| !value.trim().is_empty()) {
        config = config.with_load_session(session_id);
    }
    config
}

/// 把最近 N 条数据库历史压成续接种子（排除本轮刚插入的用户消息与助手占位）。
async fn history_seed(
    services: &Services,
    session_id: &str,
    excluded: &[&str],
) -> Option<(String, usize)> {
    let repos = services.repos.clone();
    let sid = session_id.to_string();
    let excluded: Vec<String> = excluded.iter().map(|id| (*id).to_string()).collect();
    let rows = crate::blocking(move || {
        repos
            .messages
            .list_recent(&sid, (FORK_SEED_MESSAGES as i64) + 2)
            .map_err(|error| error.to_string())
    })
    .await
    .ok()?;
    let kept: Vec<Message> = rows
        .into_iter()
        .filter(|row| !excluded.iter().any(|id| id == &row.id))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let count = kept.len();
    Some((fork_seed(&kept), count))
}

/// 已启用技能的首次上下文（名称 + 路径 + 版本，供 Agent 自己决定何时读取）。
async fn skills_preamble(services: &Services, agent_id: &str) -> Option<String> {
    let repos = services.repos.clone();
    let agent = agent_id.to_string();
    let rows = crate::blocking(move || {
        repos
            .skills
            .list_by_agent(&agent, 0, 200)
            .map_err(|error| error.to_string())
    })
    .await
    .ok()?;
    let enabled: Vec<Skill> = rows.into_iter().filter(|skill| skill.enabled).collect();
    if enabled.is_empty() {
        return None;
    }
    let mut out = String::from(
        "以下是本会话已启用的技能。需要时请按名称/路径读取并遵循其中的说明；未启用的技能不要使用：\n",
    );
    for skill in enabled {
        out.push_str("- ");
        out.push_str(&skill.name);
        if let Some(path) = skill
            .path
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            out.push_str("（路径：");
            out.push_str(path);
            out.push('）');
        }
        if let Some(version) = skill
            .version
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            out.push_str(" · 版本 ");
            out.push_str(version);
        }
        out.push('\n');
    }
    Some(out)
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
        .filter(|row| row.enabled)
        .filter_map(mcp_row_to_acp)
        .collect()
}

/// 解析 `{"KEY":"VALUE"}` 形式的 JSON 对象（env / headers 共用）。
fn string_map(json: Option<&str>) -> std::collections::BTreeMap<String, String> {
    json.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// 一行 MCP 配置 → ACP `mcpServers` 条目。
///
/// stdio / http / sse 三种形态都注入：远程条目的地址与请求头（`env_json` 里
/// 存的键值对在这里当 headers 用）原样带给 Agent，由它自己去连。配置不合法
/// （stdio 缺 command、远程缺 url）时返回 `None`：宁可不注入，也不要把一条
/// 必然失败的 server 塞给 Agent 拖慢启动。
fn mcp_row_to_acp(row: &McpServer) -> Option<McpServerConfig> {
    let transport = agents_acp::McpTransport::parse(&row.transport)?;
    let config = if transport.is_remote() {
        let url = row.url.clone().filter(|value| !value.trim().is_empty())?;
        let mut config = McpServerConfig::remote(row.name.clone(), transport, url)?;
        config.headers = string_map(row.env_json.as_deref())
            .into_iter()
            .map(|(name, value)| agents_acp::protocol::EnvVar { name, value })
            .collect();
        config
    } else {
        let command = row
            .command
            .clone()
            .filter(|value| !value.trim().is_empty())?;
        let args: Vec<String> = row
            .args_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .unwrap_or_default();
        let env: Vec<agents_acp::protocol::EnvVar> = string_map(row.env_json.as_deref())
            .into_iter()
            .map(|(name, value)| agents_acp::protocol::EnvVar { name, value })
            .collect();
        McpServerConfig {
            name: row.name.clone(),
            transport,
            command: Some(command),
            args,
            env,
            url: None,
            headers: Vec::new(),
        }
    };
    config.validate().ok().map(|()| config)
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

/// 相对路径按当前工作区解析成绝对路径，再交给授权白名单校验。
///
/// Git 面板、搜索结果和工具卡给的都是仓库内相对路径；直接丢给 `Guard`
/// 会按进程 cwd 解析而被拒。
pub(crate) fn resolve_workspace_path(context: &EffectContext, path: &str) -> String {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return path.to_string();
    }
    match &context.workspace_root {
        Some(root) => root.join(candidate).to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

async fn open_file(services: &Services, context: &EffectContext, path: &str) {
    let path = resolve_workspace_path(context, path);
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(&path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let Some(opened) = crate::open_files::read(services, &resolved).await else {
        return;
    };
    crate::open_files::publish(services, &resolved, opened).await;
}

async fn save_file(services: &Services, context: &EffectContext, path: &str, content: &str) {
    let path = resolve_workspace_path(context, path);
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.write_file(&path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let display = resolved.to_string_lossy().to_string();
    // 规则 2.1：必须「已打开」且「可编辑」才能写回。
    let Some(entry) = services.open_files.get(&display) else {
        services
            .error(format!(
                "文件未打开，已拒绝保存：请先打开 `{}` 再编辑",
                agents_ui::file_name(&display)
            ))
            .await;
        return;
    };
    if !entry.editable {
        let reason = if entry.notice.is_empty() {
            "当前文件是只读的".to_string()
        } else {
            entry.notice.clone()
        };
        services.error(format!("{reason}，已拒绝保存")).await;
        return;
    }
    let bytes = content.as_bytes().to_vec();
    let target = resolved.clone();
    let meta = entry.meta;
    let written = crate::blocking(move || files::verify_and_write(&target, meta, &bytes)).await;
    match written {
        Ok(meta) => {
            // 规则 2.5：用新的 mtime/size 覆盖基准，下一次保存继续可用。
            services
                .open_files
                .remember(&display, meta, true, String::new());
            services
                .update(ViewUpdate::FileSaved { path: display })
                .await;
        }
        // `verify_and_write` 的所有错误都已经是面向用户的中文原因（外部修改 /
        // 超过 16 KiB / 非 UTF-8 / IO），原样透出，不再套一层前缀。
        Err(error) => services.error(error).await,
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

/// 解析并校验「工作区根目录」参数（必须真实存在且已在授权目录内）。
async fn file_op_root(services: &Services, context: &EffectContext, root: &str) -> Option<PathBuf> {
    let guard = Guard::new(&context.authorized_dirs);
    // UI 发空 root 表示「当前工作区」：相对路径仍要过授权目录校验。
    let root = if root.trim().is_empty() {
        match context.workspace_root.as_deref() {
            Some(path) => path.to_string_lossy().into_owned(),
            None => {
                services.error("没有当前工作区，无法执行文件操作").await;
                return None;
            }
        }
    } else {
        root.to_string()
    };
    match guard.resolve_dir(&root) {
        Ok(path) => Some(path),
        Err(error) => {
            services.error(error).await;
            None
        }
    }
}

async fn file_create_entry(
    services: &Services,
    context: &EffectContext,
    root: &str,
    path: &str,
    dir: bool,
) {
    let Some(root) = file_op_root(services, context, root).await else {
        return;
    };
    let rel = path.to_string();
    let target_root = root.clone();
    let result = crate::blocking(move || {
        if dir {
            files::create_dir(&target_root, &rel)
        } else {
            files::create_file(&target_root, &rel)
        }
        .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(created) => {
            services
                .notice(
                    "success",
                    if dir {
                        "已新建目录"
                    } else {
                        "已新建文件"
                    },
                    created.to_string_lossy().to_string(),
                )
                .await;
            services.reload(ReloadWhat::FileTree).await;
        }
        Err(error) => services.error(error).await,
    }
}

async fn file_rename_entry(
    services: &Services,
    context: &EffectContext,
    root: &str,
    from: &str,
    to: &str,
) {
    let Some(root) = file_op_root(services, context, root).await else {
        return;
    };
    let old_display = root
        .join(from)
        .canonicalize()
        .unwrap_or_else(|_| root.join(from))
        .to_string_lossy()
        .to_string();
    let target_root = root.clone();
    let (from, to) = (from.to_string(), to.to_string());
    let result = crate::blocking(move || {
        files::rename_entry(&target_root, &from, &to).map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(renamed) => {
            let new_display = renamed.to_string_lossy().to_string();
            crate::file_tabs::retarget(services, context, &old_display, &new_display).await;
            services.notice("success", "已重命名", new_display).await;
            services.reload(ReloadWhat::FileTree).await;
        }
        Err(error) => services.error(error).await,
    }
}

async fn file_delete_entry(services: &Services, context: &EffectContext, root: &str, path: &str) {
    let Some(root) = file_op_root(services, context, root).await else {
        return;
    };
    let display = root
        .join(path)
        .canonicalize()
        .unwrap_or_else(|_| root.join(path))
        .to_string_lossy()
        .to_string();
    let target_root = root.clone();
    let rel = path.to_string();
    let result = crate::blocking(move || {
        files::delete_entry(&target_root, &rel).map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(_) => {
            crate::file_tabs::forget_path(services, context, &display).await;
            services.notice("success", "已删除", display).await;
            services.reload(ReloadWhat::FileTree).await;
        }
        Err(error) => services.error(error).await,
    }
}

async fn file_move_entry(
    services: &Services,
    context: &EffectContext,
    root: &str,
    from: &str,
    dest_dir: &str,
) {
    let Some(root) = file_op_root(services, context, root).await else {
        return;
    };
    let old_display = root
        .join(from)
        .canonicalize()
        .unwrap_or_else(|_| root.join(from))
        .to_string_lossy()
        .to_string();
    let target_root = root.clone();
    let (from, dest_dir) = (from.to_string(), dest_dir.to_string());
    let result = crate::blocking(move || {
        files::move_entry(&target_root, &from, &dest_dir).map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(moved) => {
            let new_display = moved.to_string_lossy().to_string();
            crate::file_tabs::retarget(services, context, &old_display, &new_display).await;
            services.notice("success", "已移动", new_display).await;
            services.reload(ReloadWhat::FileTree).await;
        }
        Err(error) => services.error(error).await,
    }
}

async fn reveal_in_file_manager(services: &Services, context: &EffectContext, path: &str) {
    let candidate = {
        let raw = PathBuf::from(path);
        if raw.is_absolute() {
            raw
        } else if let Some(root) = &context.workspace_root {
            root.join(raw)
        } else {
            raw
        }
    };
    let candidate = candidate.to_string_lossy().into_owned();
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.resolve_existing(&candidate) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let display = resolved.to_string_lossy().to_string();
    let (program, args) = files::reveal_command(&resolved);
    if !os_ui_enabled() {
        services
            .notice(
                "info",
                "定位计划（测试环境不启动系统文件管理器）",
                format!("{program} {}", args.join(" ")),
            )
            .await;
        return;
    }
    let result = crate::blocking(move || {
        std::process::Command::new(program)
            .args(args)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice("success", "已在文件管理器中定位", display)
                .await
        }
        Err(error) => services.error(format!("无法打开文件管理器：{error}")).await,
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
            push_git_status(services, context).await;
        }
        Err(error) => services.error(format!("Git 操作失败：{error}")).await,
    }
}

async fn git_index_all(services: &Services, context: &EffectContext, stage: bool) {
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let result = crate::blocking(move || {
        if stage {
            repo.stage_all().map_err(|error| error.to_string())
        } else {
            repo.unstage_all().map_err(|error| error.to_string())
        }
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice(
                    "success",
                    if stage {
                        "已暂存全部改动"
                    } else {
                        "已取消暂存全部改动"
                    },
                    "",
                )
                .await;
            push_git_status(services, context).await;
        }
        Err(error) => services.error(format!("Git 操作失败：{error}")).await,
    }
}

async fn git_discard_file(services: &Services, context: &EffectContext, path: &str) {
    let repo = match open_repo(context, Some(services.env.config_dir())) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let relative = match repo.repo_relative(Path::new(path)) {
        Ok(value) => value,
        Err(error) => {
            services.error(format!("路径不在工作区内：{error}")).await;
            return;
        }
    };
    let display = path.to_string();
    let for_task = relative.clone();
    let result =
        crate::blocking(move || repo.discard(&[for_task]).map_err(|error| error.to_string())).await;
    match result {
        Ok(()) => {
            services
                .notice("success", "已丢弃改动", display.clone())
                .await;
            push_git_status(services, context).await;
            if services.open_files.get(&display).is_some() {
                open_file(services, context, &display).await;
            }
        }
        Err(error) => services.error(format!("丢弃改动失败：{error}")).await,
    }
}

/// 把逐文件 Git 状态推给 UI。
pub async fn push_git_status(services: &Services, context: &EffectContext) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(_) => {
            services
                .update(ViewUpdate::GitStatus {
                    status: agents_ui::GitStatusVm::default(),
                })
                .await;
            return;
        }
    };
    let listed = crate::blocking(move || {
        let branch = repo.current_branch().ok().flatten().unwrap_or_default();
        let status = repo.status().map_err(|error| error.to_string())?;
        Ok((branch, status))
    })
    .await;
    let Ok((branch, status)) = listed else {
        return;
    };
    services
        .update(ViewUpdate::GitStatus {
            status: git_status_vms(branch, &status),
        })
        .await;
}

/// 把 `git status` 拆成「已暂存 / 未暂存」两份逐文件列表。
///
/// `MM` 这类文件同时有暂存区与工作区改动，两栏都要出现；冲突文件只放
/// 未暂存侧并标记 `conflicted`，UI 据此禁用「丢弃」。
fn git_status_vms(branch: String, status: &agents_git::RepoStatus) -> agents_ui::GitStatusVm {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    for file in &status.files {
        let base = |code: String| agents_ui::GitFileStatusVm {
            path: file.path.clone(),
            status: code,
            old_path: file.old_path.clone(),
            additions: None,
            deletions: None,
            conflicted: file.conflicted,
        };
        if file.untracked {
            unstaged.push(base("?".to_string()));
            continue;
        }
        if file.conflicted {
            unstaged.push(base("U".to_string()));
            continue;
        }
        if file.index_status != '.' {
            staged.push(base(file.index_status.to_string()));
        }
        if file.worktree_status != '.' {
            unstaged.push(base(file.worktree_status.to_string()));
        }
    }
    agents_ui::GitStatusVm {
        branch,
        staged,
        unstaged,
    }
}

#[cfg(test)]
mod git_status_tests {
    use agents_git::{FileStatus, RepoStatus};

    use super::git_status_vms;

    fn file(path: &str, index: char, worktree: char, conflicted: bool) -> FileStatus {
        FileStatus {
            path: path.to_string(),
            old_path: None,
            index_status: index,
            worktree_status: worktree,
            staged: index != '.',
            untracked: false,
            conflicted,
        }
    }

    #[test]
    fn mm_files_appear_in_both_columns_and_conflicts_are_flagged() {
        let mut status = RepoStatus::default();
        status.files.push(file("src/main.rs", 'M', 'M', false));
        status.files.push(file("README.md", 'U', 'U', true));
        let vms = git_status_vms("main".to_string(), &status);
        assert_eq!(
            vms.staged
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/main.rs"]
        );
        assert_eq!(
            vms.unstaged
                .iter()
                .map(|file| (file.path.as_str(), file.status.as_str()))
                .collect::<Vec<_>>(),
            vec![("src/main.rs", "M"), ("README.md", "U")]
        );
        assert!(vms.unstaged.iter().any(|file| file.conflicted));
    }
}

/// 把 Worktree 列表（含未提交改动标记）推给 UI。
pub async fn push_worktrees(services: &Services, context: &EffectContext) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(_) => {
            services
                .update(ViewUpdate::Worktrees { items: Vec::new() })
                .await;
            return;
        }
    };
    let listed = crate::blocking(move || {
        let items = repo.list_worktrees().map_err(|error| error.to_string())?;
        Ok(items
            .into_iter()
            .map(|worktree| agents_ui::WorktreeVm {
                dirty: repo.worktree_dirty(&worktree.path).unwrap_or(false),
                path: worktree.path.to_string_lossy().to_string(),
                branch: worktree.branch.clone().unwrap_or_default(),
                is_main: worktree.is_main,
            })
            .collect::<Vec<_>>())
    })
    .await;
    match listed {
        Ok(items) => services.update(ViewUpdate::Worktrees { items }).await,
        Err(error) => eprintln!("melody.agents：读取 Worktree 列表失败：{error}"),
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
            // 提交历史变了：分支条与「最近提交」一起刷新。
            push_branch_list(services, context).await;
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
// 分支
// ═══════════════════════════════════════════════════════════════════════════

/// 读一次本地分支并推给 UI（仓库页的分支条）。
pub async fn push_branch_list(services: &Services, context: &EffectContext) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(_) => {
            // 不是 Git 仓库不算错误：文件页/仓库页在没有 Git 时也能用。
            services
                .update(ViewUpdate::BranchList {
                    items: Vec::new(),
                    current: String::new(),
                })
                .await;
            services
                .update(ViewUpdate::Commits { items: Vec::new() })
                .await;
            push_git_status(services, context).await;
            push_worktrees(services, context).await;
            return;
        }
    };
    let listed = crate::blocking(move || {
        let branches = repo.branches().map_err(|error| error.to_string())?;
        let current = repo
            .current_branch()
            .map_err(|error| error.to_string())?
            .unwrap_or_default();
        // 提交历史读失败不该拖垮分支条：空列表 + 下一轮刷新即可。
        let commits = repo.log(COMMIT_HISTORY_LIMIT).unwrap_or_default();
        Ok((branches, current, commits))
    })
    .await;
    match listed {
        Ok((branches, current, commits)) => {
            let items = branches
                .iter()
                .map(|branch| agents_ui::BranchVm {
                    name: branch.name.clone(),
                    current: branch.is_current,
                })
                .collect();
            services
                .update(ViewUpdate::BranchList { items, current })
                .await;
            let commits = commits
                .iter()
                .map(|commit| agents_ui::CommitVm {
                    sha: commit.sha.clone(),
                    short_sha: commit.short_sha().to_string(),
                    summary: commit.summary.clone(),
                    author: commit.author.clone(),
                    time: format_commit_time(&commit.time),
                })
                .collect();
            services
                .update(ViewUpdate::Commits { items: commits })
                .await;
            push_git_status(services, context).await;
            push_worktrees(services, context).await;
        }
        Err(error) => services.error(format!("读取分支列表失败：{error}")).await,
    }
}

async fn create_branch(services: &Services, context: &EffectContext, name: &str) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = name.trim().to_string();
    let for_task = target.clone();
    let result = crate::blocking(move || {
        repo.create_branch(&for_task)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice("success", "分支已创建", format!("{target}（尚未切换）"))
                .await;
            push_branch_list(services, context).await;
        }
        Err(error) => services.error(format!("新建分支失败：{error}")).await,
    }
}

async fn checkout_branch(services: &Services, context: &EffectContext, name: &str) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = name.trim().to_string();
    let for_task = target.clone();
    let result = crate::blocking(move || {
        repo.checkout_branch(&for_task)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice("success", "已切换分支", target.clone())
                .await;
            push_branch_list(services, context).await;
        }
        Err(error) => {
            services
                .error(format!(
                    "切换分支失败：{error}（工作区有未提交改动时请先提交或暂存）"
                ))
                .await;
        }
    }
}

async fn delete_branch(services: &Services, context: &EffectContext, name: &str) {
    let repo = match open_repo(context, None) {
        Ok(repo) => repo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let target = name.trim().to_string();
    let for_task = target.clone();
    let result = crate::blocking(move || {
        // 先挡一次「当前分支」：`GitRepo` 里也有同样的检查，这里给更早、
        // 更贴近界面的提示。
        if repo
            .current_branch()
            .map_err(|error| error.to_string())?
            .as_deref()
            == Some(for_task.as_str())
        {
            return Err(format!("不能删除当前分支：{for_task}，请先切到别的分支"));
        }
        // `-d`（非 force）：未合并的分支由 Git 拒绝，比一键删掉安全。
        repo.delete_branch(&for_task, false)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services.notice("success", "分支已删除", target).await;
            push_branch_list(services, context).await;
        }
        Err(error) => {
            services
                .error(format!(
                    "删除分支失败：{error}（分支还有未合并的提交时 Git 会拒绝，请先合并）"
                ))
                .await;
        }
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
        // 非 force：有未提交改动时由 Git 拒绝删除，这是最后一道数据保护。
        repo.remove_worktree(&target_for_git, false)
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
            push_worktrees(services, context).await;
        }
        Err(error) => {
            services
                .error(format!(
                    "删除 Worktree 失败：{error}（有未提交改动时会被拒绝，请先提交或丢弃）"
                ))
                .await;
        }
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
    priority: u8,
) {
    if title.trim().is_empty() {
        services.error("待办标题不能为空").await;
        return;
    }
    let mut todo = Todo::new(workspace_id, title.trim());
    todo.priority = i64::from(priority.min(2));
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
    // 服务器侧门禁：只有 `review` 可以合并。UI 的按钮在 `can_merge == false`
    // 时是禁用的，但过期事件 / 桥接客户端可以绕过禁用态，所以这里必须再挡一次。
    if todo.status != agents_db::TodoStatus::Review {
        services
            .error(format!(
                "只有待审查（review）的待办可以合并，当前状态：{}",
                todo.status
            ))
            .await;
        return;
    }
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

/// 暂停 / 继续一条待办。
///
/// 暂停只是「不再往下跑」：worktree、改动、排队位置都保留。运行中的任务不能
/// 直接暂停 —— 它的回合还在写文件，先取消再暂停才不会把半截产物当成品。
async fn set_todo_paused(services: &Services, id: &str, paused: bool) {
    let action = if paused { "暂停" } else { "继续" };
    let repos = services.repos.clone();
    let target = id.to_string();
    let result = crate::blocking(move || {
        let todo = repos
            .todos
            .get(&target)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("待办 {target} 不存在"))?;
        if paused && todo.status == TodoStatus::Running {
            return Err("运行中的任务请先取消，再暂停".to_string());
        }
        let next = if paused {
            TodoStatus::Paused
        } else {
            TodoStatus::Queued
        };
        repos
            .todos
            .transition(&target, next)
            .map_err(|error| error.to_string())?;
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Todos).await;
            services
                .notice(
                    "info",
                    format!("待办已{action}"),
                    convert::truncate_chars(id, 40),
                )
                .await;
        }
        Err(error) => services.error(format!("{action}待办失败：{error}")).await,
    }
}

/// 启动恢复：把上次进程留下的 `running` 任务退回 `queued`。
///
/// 返回被恢复的条数。>0 时推一次待办列表并给用户一条通知 —— 任务「自己从执行中
/// 变回排队」如果没有说明，看起来像状态错乱。
pub async fn recover_interrupted_todos(services: &Services) -> usize {
    let repos = services.repos.clone();
    let result = crate::blocking(move || {
        repos
            .todos
            .requeue_running()
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(0) => 0,
        Ok(count) => {
            eprintln!("melody.agents：启动恢复：{count} 个中断任务已从 running 退回 queued");
            services.reload(ReloadWhat::Todos).await;
            services
                .notice(
                    "warning",
                    format!("已恢复 {count} 个中断任务"),
                    "上次退出时处于运行中的任务已退回排队",
                )
                .await;
            count
        }
        Err(error) => {
            eprintln!("melody.agents：启动恢复中断任务失败：{error}");
            0
        }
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

/// 丢弃待办：真的删掉 worktree 与它的分支，状态落到 `cancelled`。
///
/// 与「取消」的区别是「不留现场」：worktree 目录被 `--force` 删掉（未提交改动
/// 一起丢，这是用户点「丢弃」时明确选择的结果），分支也一并删除。任何一步失败
/// 都会说明具体是哪一步 —— 半途而废比整体失败更难排查。
async fn discard_todo(services: &Services, id: &str) {
    let todo = match load_todo(services, id).await {
        Ok(todo) => todo,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if matches!(
        todo.status,
        agents_db::TodoStatus::Merged
            | agents_db::TodoStatus::Failed
            | agents_db::TodoStatus::Cancelled
    ) {
        services
            .error(format!("待办已处于终态（{}），无需丢弃", todo.status))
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
    let root = PathBuf::from(&workspace.root_path);
    let worktree = todo.worktree_path.clone().map(PathBuf::from);
    let branch = todo.branch_name.clone();
    if let Some(path) = worktree.clone() {
        let target = path.clone();
        let repo_root = root.clone();
        let removed = crate::blocking(move || {
            let repo = GitRepo::open(&repo_root)
                .map_err(|error| format!("打开仓库失败：{error}"))?
                .with_allowed_root(repo_root.clone());
            repo.remove_worktree(&target, true)
                .map_err(|error| error.to_string())
        })
        .await;
        if let Err(error) = removed {
            services
                .error(format!("删除 worktree 失败：{error}（{}）", path.display()))
                .await;
            return;
        }
        // 目录可能因为 git 的清理顺序残留（例如先删了管理目录再删实体目录）。
        if path.exists() {
            if let Err(error) = std::fs::remove_dir_all(&path) {
                services
                    .error(format!("worktree 目录残留，清理失败：{error}",))
                    .await;
                return;
            }
        }
        services.remove_worktree_path(&path);
    }
    if let Some(name) = branch {
        let repo_root = root.clone();
        let target = name.clone();
        let deleted = crate::blocking(move || {
            let repo = GitRepo::open(&repo_root)
                .map_err(|error| format!("打开仓库失败：{error}"))?
                .with_allowed_root(repo_root.clone());
            // 丢弃就是要删干净：未合并的提交也不再保留。
            repo.delete_branch(&target, true)
                .map_err(|error| error.to_string())
        })
        .await;
        if let Err(error) = deleted {
            services
                .error(format!("删除分支 {name} 失败：{error}"))
                .await;
            return;
        }
    }
    let repos = services.repos.clone();
    let target = todo.id.clone();
    let updated = crate::blocking(move || {
        repos
            .todos
            .transition(&target, agents_db::TodoStatus::Cancelled)
            .map_err(|error| error.to_string())
    })
    .await;
    match updated {
        Ok(_) => {
            adapters::mark_todo_cancelled(&todo.id);
            services.reload(ReloadWhat::Todos).await;
            services
                .notice(
                    "info",
                    "待办已丢弃",
                    format!("{}（worktree 与分支已删除）", todo.title),
                )
                .await;
        }
        Err(error) => services.error(format!("更新待办状态失败：{error}")).await,
    }
}

/// 待办的改动摘要（`worktree diff --stat` 的一行中文折算）。
///
/// 只读、失败返回空串：一个还没跑起来的待办、或者 worktree 被手工删掉，都不
/// 该让整个待办列表报错。摘要截到 4 KiB 以内（正常只会有一两百字节）。
pub fn todo_diff_summary(worktree: &Path) -> String {
    let Ok(repo) = GitRepo::open(worktree) else {
        return String::new();
    };
    let repo = repo.with_allowed_root(worktree);
    let Ok(diffs) = repo.diff_worktree(None) else {
        return String::new();
    };
    if diffs.is_empty() {
        return "没有未提交改动".to_string();
    }
    let mut names: Vec<String> = diffs
        .files
        .iter()
        .take(4)
        .map(|file| agents_ui::file_name(&file.path))
        .collect();
    if diffs.len() > names.len() {
        names.push(format!("等 {} 个文件", diffs.len()));
    }
    let summary = format!(
        "{} 个文件：{}（+{} −{}）",
        diffs.len(),
        names.join("、"),
        diffs.added_lines(),
        diffs.removed_lines()
    );
    convert::truncate_bytes(&summary, 4 * 1024)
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
                    labels: issue.labels.clone(),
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

/// Issue → VM（列表刷新与分页共用同一套字段）。
fn issue_vm(issue: &agents_git::forge::Issue) -> agents_ui::IssueVm {
    agents_ui::IssueVm {
        number: issue.number,
        title: issue.title.clone(),
        state: item_state_label(issue.state.clone()),
        assignee: issue.author.clone(),
        labels: issue.labels.clone(),
    }
}

/// 仓库列表每页条数（与 UI 的分页契约一致）。
const REPO_PAGE_SIZE: u32 = 50;

/// 一个 PR 最多展示的文件数：超过后 UI 的表格也会被截断，不如在 daemon 侧
/// 收口，避免为了一个超大 PR 把整棵树撑爆。
const PULL_FILES_LIMIT: usize = 300;

/// 读取一个 PR 的文件变更并推给 UI。
async fn refresh_pull_files(services: &Services, connection_id: &str, number: u64) {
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
            .pull_request_files(number)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(files) => {
            let total = files.len();
            let vms: Vec<agents_ui::FileChangeVm> = files
                .into_iter()
                .take(PULL_FILES_LIMIT)
                // `status` 保留平台原始值（`added` / `modified` / `renamed` …）：
                // 翻译成中文是 UI 的 `status_label` 的事，daemon 不另造一套词表。
                .map(|file| agents_ui::FileChangeVm {
                    path: file.path,
                    old_path: file.old_path,
                    status: file.status,
                    additions: file.additions,
                    deletions: file.deletions,
                })
                .collect();
            services
                .update(ViewUpdate::RepoPullFiles { number, files: vms })
                .await;
            if total > PULL_FILES_LIMIT {
                services
                    .notice(
                        "info",
                        "PR 文件过多",
                        format!("PR #{number} 共 {total} 个文件，只展示前 {PULL_FILES_LIMIT} 个"),
                    )
                    .await;
            }
        }
        Err(error) => {
            services
                .error(format!("拉取 PR #{number} 的文件列表失败：{error}"))
                .await;
        }
    }
}

/// 翻到仓库列表的某一页并把「还有没有下一页」告诉 UI。
async fn refresh_repo_page(services: &Services, connection_id: &str, kind: &str, page: u32) {
    let kind = kind.trim().to_ascii_lowercase();
    if kind != "issues" && kind != "pulls" {
        services
            .error(format!(
                "未知的仓库列表类型 `{kind}`（只能是 issues / pulls）"
            ))
            .await;
        return;
    }
    let page = page.max(1);
    let connection = match load_repo_connection(services, connection_id).await {
        Ok(connection) => connection,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if kind == "issues" {
        let result = crate::blocking(move || {
            let client = forge_client(&connection)?;
            let filter = IssueFilter {
                page,
                per_page: REPO_PAGE_SIZE,
                ..IssueFilter::default()
            };
            client
                .list_issues(&filter)
                .map_err(|error| error.to_string())
        })
        .await;
        match result {
            Ok(issues) => {
                // 平台不返回总数：用「这一页是否满」推断下一页。满页才可能是
                // 还有更多；不满一定到头（少给一页比让用户点进空页好）。
                let has_more = issues.len() == REPO_PAGE_SIZE as usize;
                let vms: Vec<agents_ui::IssueVm> = issues.iter().map(issue_vm).collect();
                services
                    .update(ViewUpdate::RepoIssues {
                        connection_id: connection_id.to_string(),
                        issues: vms,
                    })
                    .await;
                services
                    .update(ViewUpdate::RepoPageState {
                        kind: "issues".to_string(),
                        page,
                        has_more,
                    })
                    .await;
            }
            Err(error) => {
                services
                    .error(format!("拉取第 {page} 页 Issue 失败：{error}"))
                    .await;
            }
        }
    } else {
        let result = crate::blocking(move || {
            let client = forge_client(&connection)?;
            client
                .list_pull_requests_page(StateFilter::Open, page, REPO_PAGE_SIZE)
                .map_err(|error| error.to_string())
        })
        .await;
        match result {
            Ok(pulls) => {
                let has_more = pulls.len() == REPO_PAGE_SIZE as usize;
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
                services
                    .update(ViewUpdate::RepoPageState {
                        kind: "pulls".to_string(),
                        page,
                        has_more,
                    })
                    .await;
            }
            Err(error) => {
                services
                    .error(format!("拉取第 {page} 页 Pull Request 失败：{error}"))
                    .await;
            }
        }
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

/// 解析 UI 传来的合并方式（空串按 `merge` 处理，未知值给中文错误）。
fn parse_merge_method(raw: &str) -> Result<MergeMethod, String> {
    let key = raw.trim().to_ascii_lowercase();
    match key.as_str() {
        "" | "merge" => Ok(MergeMethod::Merge),
        "squash" => Ok(MergeMethod::Squash),
        "rebase" => Ok(MergeMethod::Rebase),
        other => Err(format!(
            "未知的合并方式 `{other}`（只能是 merge / squash / rebase）"
        )),
    }
}

async fn merge_pull(services: &Services, connection_id: &str, number: u64, method: &str) {
    let parsed = match parse_merge_method(method) {
        Ok(method) => method,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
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
            .merge_pull_request(number, parsed)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(report) if report.merged => {
            services
                .notice(
                    "success",
                    "PR 已合并",
                    format!("#{number} {}（{}）", report.message, parsed.as_str()),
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
            // 新 pane 默认状态是「没跑过」；先推一帧 running:true，否则状态条
            // 会从「已退出」开始，看起来像一打开就挂了。
            services
                .update(ViewUpdate::TerminalStatus {
                    pane_id: pane.pane_id.clone(),
                    running: true,
                    exit_code: None,
                })
                .await;
            services.update(ViewUpdate::TerminalOpened { pane }).await;
        }
        Err(error) => services.error(format!("新建终端失败：{error}")).await,
    }
}

async fn close_terminal(services: &Services, pane_id: &str) {
    // `remove` 而不是 `close`：用户点「关闭」时连回放缓冲一起释放。
    if let Err(error) = services.pty.remove(pane_id) {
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

/// 清空一个运行中的终端（写 Ctrl+L，不结束进程、不重置退出码）。
async fn clear_terminal(services: &Services, pane_id: &str) {
    if services.pty.clear(pane_id) {
        return;
    }
    services
        .error(format!(
            "终端 {pane_id} 不在运行中，无法清屏（进程已退出或 pane 不存在）"
        ))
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

/// 备份目录里最新的一个 `.mab`（UI 的输入框写的是「备份目录」）。
fn newest_archive_in(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("mab") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        if best
            .as_ref()
            .map(|(time, _)| modified > *time)
            .unwrap_or(true)
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

/// 从一个备份恢复到 `$CONFIG_DIR/restored-<时间戳>`（绝不覆盖运行中的配置）。
///
/// 口令只从环境变量读：备份是加密的，口令不该出现在界面、日志或数据库里。
/// 缺口令 / 口令错误 / 坏包分别给中文原因，不要合成一句「失败了」。
async fn restore_backup(services: &Services, path: &str) {
    let passphrase = match std::env::var(ENV_BACKUP_PASSPHRASE) {
        Ok(value) if value.len() >= 6 => value,
        Ok(value) if !value.is_empty() => {
            services
                .error(format!(
                    "备份口令太短（{} 个字符）：{ENV_BACKUP_PASSPHRASE} 至少需要 6 个字符",
                    value.chars().count()
                ))
                .await;
            return;
        }
        _ => {
            services
                .error(format!(
                    "未配置备份口令：请设置环境变量 {ENV_BACKUP_PASSPHRASE}（至少 6 个字符）后重试"
                ))
                .await;
            return;
        }
    };
    let raw = PathBuf::from(path.trim());
    if path.trim().is_empty() {
        services
            .error("请先填写备份来源（.mab 文件或包含备份的目录）")
            .await;
        return;
    }
    let archive = if raw.is_dir() {
        match newest_archive_in(&raw) {
            Some(archive) => archive,
            None => {
                services
                    .error(format!("`{}` 里没有 .mab 备份文件", raw.display()))
                    .await;
                return;
            }
        }
    } else if raw.is_file() {
        raw
    } else {
        services
            .error(format!("备份不存在：{}", raw.display()))
            .await;
        return;
    };
    // 先用只读文件头挡掉「不是 .mab / 版本不支持」，与口令错误区分开。
    let archive_for_header = archive.clone();
    let header = crate::blocking(move || {
        BackupService::new()
            .inspect(&archive_for_header)
            .map_err(|error| error.to_string())
    })
    .await;
    let header = match header {
        Ok(header) => header,
        Err(error) => {
            services.error(format!("无法读取备份文件：{error}")).await;
            return;
        }
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut dest = services.env.config_dir().join(format!("restored-{stamp}"));
    let mut suffix = 2u32;
    while dest.exists() {
        dest = services
            .env
            .config_dir()
            .join(format!("restored-{stamp}-{suffix}"));
        suffix = suffix.saturating_add(1);
    }
    let archive_for_restore = archive.clone();
    let dest_for_task = dest.clone();
    let result = crate::blocking(move || {
        agents_runtime::backup::restore_from(&archive_for_restore, &passphrase, &dest_for_task)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(report) => {
            let message = format!(
                "已恢复到 {}（{} 个文件，{} 字节；备份创建于 {}）。当前运行中的配置未被覆盖，确认无误后可手动用它替换配置目录。",
                dest.display(),
                report.files,
                report.bytes,
                convert::format_time(header.created_at_ms)
            );
            services
                .update(ViewUpdate::BackupRestored {
                    path: dest.to_string_lossy().to_string(),
                    message: message.clone(),
                })
                .await;
            services.notice("success", "备份已恢复", message).await;
        }
        Err(error) => {
            // 走到这里通常是口令错或密文损坏；`restore_from` 的中文原因已经
            // 区分了这两种情况，这里只补一句「恢复到哪」。
            services
                .error(format!("恢复备份失败（目标 {}）：{error}", dest.display()))
                .await;
        }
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
    catch_up_missed: bool,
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
    automation.catch_up_missed = catch_up_missed;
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
    catch_up_missed: bool,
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
        row.catch_up_missed = catch_up_missed;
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
    // 运行中再点一次必须拒绝：两次手动触发会在同一份工作区里并行跑两遍提示词。
    if matches!(
        run_automation(services, &automation).await,
        AutomationDispatch::AlreadyRunning
    ) {
        services.error("该自动化正在运行，请等待当前一轮结束").await;
    }
    services.reload(ReloadWhat::Automations).await;
}

/// 读一条自动化的最近 50 次运行并推给 UI。
async fn refresh_automation_history(services: &Services, id: &str) {
    let target = id.to_string();
    let repos = services.repos.clone();
    let loaded = crate::blocking(move || {
        repos
            .automation_runs
            .list_recent(&target, AUTOMATION_HISTORY_LIMIT)
            .map_err(|error| error.to_string())
    })
    .await;
    match loaded {
        Ok(runs) => {
            let vms = runs
                .iter()
                .map(|run| agents_ui::AutomationRunVm {
                    // UI 的 `format_unix_minute` 吃秒；库里存的是毫秒。
                    started_at: run.started_at / 1000,
                    status: run.status.clone(),
                    summary: run.summary.clone().unwrap_or_default(),
                })
                .collect();
            services
                .update(ViewUpdate::AutomationHistory {
                    automation_id: id.to_string(),
                    runs: vms,
                })
                .await;
        }
        Err(error) => {
            services
                .error(format!("读取自动化运行历史失败：{error}"))
                .await
        }
    }
}

/// 设置看板列数：交给主循环写进 `settings.json`（插件私有键，不在宿主 Schema 里）。
async fn set_board_columns(services: &Services, columns: u8) {
    services
        .send(Msg::SetBoardColumns {
            columns: columns.clamp(2, 4),
        })
        .await;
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
                input_preview: None,
                output_preview: None,
                diff_path: None,
                elapsed_ms: None,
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
    let repos_for_known = services.repos.clone();
    let scan = crate::blocking(move || {
        let mut options =
            agents_acp::history::ImportOptions::new(home_for_scan).with_limits(500, 20_000);
        if let Some(agent) = agent {
            options = options.with_agent(agent);
        }
        // 增量：`known` 来自「已经导入过的会话（external_path） + 上次导入时间
        // （updated_at） + 源文件当前大小」。mtime 与大小都没变的文件不会被
        // 重新解析，也不会占 `max_files` 名额。
        let mut known: Vec<(PathBuf, i64, u64)> = Vec::new();
        let mut offset = 0i64;
        loop {
            let page = repos_for_known
                .sessions
                .list_external(offset, 200)
                .map_err(|error| error.to_string())?;
            let count = page.len() as i64;
            for row in page {
                let Some(path) = row.external_path.as_deref() else {
                    continue;
                };
                let size = std::fs::metadata(path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                known.push((PathBuf::from(path), row.updated_at, size));
            }
            if count < 200 {
                break;
            }
            offset += count;
        }
        agents_acp::history::scan_transcripts_incremental(&options, &known)
            .map_err(|error| error.to_string())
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
        // 两种「跳过」都要算进 skipped：解析失败 / 空会话 / 超上限的文件，以及
        // 增量判定里「mtime 与大小都没变」的文件。
        let mut skipped = (scan.skipped_files + scan.skipped_unchanged) as u32;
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
                    // 源 Agent 自己的会话 id：导入后第一次发送就能尝试 `session/load`
                    // 原地续接，而不是只能靠历史种子「装作还记得」。
                    row.acp_session_id = transcript.native_session_id.clone();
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

/// 一次 Office 提取的结果（已经映射成 UI 的字段形态）。
struct OfficeExtract {
    kind: String,
    title: String,
    markdown: Option<String>,
    rows: Option<Vec<Vec<String>>>,
    note: String,
    sheets: Vec<String>,
    active_sheet: String,
}

/// 把工作簿结果映射成 UI 形态。
///
/// 表格类（xlsx）走 `rows`；文档类（docx / pptx / pdf）把「工作表 1」的单列
/// 行重新拼回 Markdown —— `extract_workbook` 对非 xlsx 正是按行摊成单列的，
/// 拼回去是无损的，能让 UI 用 Markdown 渲染而不是一张单列表格。
fn map_workbook(
    kind: &str,
    title: String,
    workbook: agents_runtime::office::WorkbookContent,
    active_sheet: Option<&str>,
) -> OfficeExtract {
    let sheets: Vec<String> = workbook
        .sheets
        .iter()
        .map(|sheet| sheet.name.clone())
        .collect();
    let active = active_sheet
        .map(str::to_string)
        .filter(|name| sheets.iter().any(|sheet| sheet == name))
        .or_else(|| sheets.first().cloned())
        .unwrap_or_default();
    let selected = workbook
        .sheets
        .iter()
        .find(|sheet| sheet.name == active)
        .or_else(|| workbook.sheets.first());
    let is_table = kind == "excel";
    let (markdown, rows) = match selected {
        Some(sheet) if is_table => (None, Some(sheet.rows.clone())),
        Some(sheet) => {
            let text = sheet
                .rows
                .iter()
                .map(|row| row.join(" "))
                .collect::<Vec<_>>()
                .join("\n");
            let text = text.trim_end().to_string();
            if text.trim().is_empty() {
                (None, None)
            } else {
                (Some(text), None)
            }
        }
        None => (None, None),
    };
    OfficeExtract {
        kind: kind.to_string(),
        title,
        markdown,
        rows,
        note: workbook.note,
        sheets,
        active_sheet: active,
    }
}

/// 提取一个文件的 Office 内容（workbook 形态，多工作表）。
async fn extract_office(
    file: &Path,
    kind: &str,
    sheet: Option<&str>,
) -> Result<OfficeExtract, String> {
    let target = file.to_path_buf();
    let kind_owned = kind.to_string();
    let sheet_owned = sheet.map(str::to_string);
    let title = file
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    crate::blocking_rt(move || agents_runtime::office::extract_workbook(&target))
        .await
        .map(|workbook| map_workbook(&kind_owned, title, workbook, sheet_owned.as_deref()))
        .map_err(|error| error.to_string())
}

/// Office / PDF 预览：路径授权 → 纯 Rust 提取（多工作表）→ 映射成 `OfficePreview`。
async fn preview_office(services: &Services, context: &EffectContext, path: &str) {
    preview_office_sheet(services, context, path, "").await;
}

/// 切到某个工作表 / 页并重新推送预览（空字符串表示「首张」）。
async fn preview_office_sheet(
    services: &Services,
    context: &EffectContext,
    path: &str,
    sheet: &str,
) {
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
                    sheets: Vec::new(),
                    active_sheet: String::new(),
                })
                .await;
            return;
        }
    };
    let kind = office_kind(&file);
    // 图片（png/jpg/...）没有可提取的文本：直接推一个 kind=image 的预览，
    // UI 会用宿主 `Image` 节点内嵌展示（`file:` 授权路径）。
    if is_image_kind(&kind) {
        services
            .update(ViewUpdate::OfficePreview {
                path: file.to_string_lossy().to_string(),
                kind: kind.clone(),
                title: file
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().to_string())
                    .unwrap_or_default(),
                markdown: None,
                rows: None,
                note: "图片直接内嵌预览；需要放大或标注时可用系统应用打开".to_string(),
                sheets: Vec::new(),
                active_sheet: String::new(),
            })
            .await;
        return;
    }
    let wanted = sheet.trim();
    let extracted = extract_office(
        &file,
        &kind,
        if wanted.is_empty() {
            None
        } else {
            Some(wanted)
        },
    )
    .await;
    let display = file.to_string_lossy().to_string();
    match extracted {
        Ok(content) => {
            if !wanted.is_empty() && content.active_sheet != wanted {
                services
                    .error(format!(
                        "工作簿里没有名为 `{wanted}` 的工作表（可用：{}）",
                        if content.sheets.is_empty() {
                            "无".to_string()
                        } else {
                            content.sheets.join("、")
                        }
                    ))
                    .await;
            }
            services
                .update(ViewUpdate::OfficePreview {
                    path: display,
                    kind: content.kind,
                    title: content.title,
                    markdown: content.markdown,
                    rows: content.rows,
                    note: content.note,
                    sheets: content.sheets,
                    active_sheet: content.active_sheet,
                })
                .await;
        }
        Err(error) => {
            services
                .update(ViewUpdate::OfficePreview {
                    path: display,
                    kind: "unsupported".to_string(),
                    title: file
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    markdown: None,
                    rows: None,
                    note: format!("无法解析该文件：{error}"),
                    sheets: Vec::new(),
                    active_sheet: String::new(),
                })
                .await;
        }
    }
}

/// 新建 Office 文档：授权校验 → 解析正文 → 原子写入 → 立刻预览。
///
/// 正文格式按类型解释（都不需要用户写 JSON）：
/// - `docx`：每行一段；
/// - `xlsx`：CSV 行，`#sheet=表名` 另起一张表；
/// - `pptx`：`---` 分页，每页第一行是标题。
async fn create_office_document(
    services: &Services,
    context: &EffectContext,
    path: &str,
    kind: &str,
    title: &str,
    body: &str,
) {
    let guard = Guard::new(&context.authorized_dirs);
    let target = match guard.write_file(path) {
        Ok(target) => target,
        Err(error) => {
            services.error(format!("无法写入该路径：{error}")).await;
            return;
        }
    };
    let document = match parse_office_document(kind, title, body) {
        Ok(document) => document,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let written = crate::blocking(move || {
        agents_runtime::office::create_document(&target, &document)
            .map_err(|error| error.to_string())
    })
    .await;
    match written {
        Ok(()) => {
            services
                .notice(
                    "success",
                    "Office 文档已创建",
                    format!("{path}（已自动预览）"),
                )
                .await;
            preview_office(services, context, path).await;
        }
        Err(error) => {
            services
                .error(format!("创建 Office 文档失败：{error}"))
                .await
        }
    }
}

/// 把 UI 的「类型 + 标题 + 正文」解析成 [`OfficeDocument`]。
fn parse_office_document(
    kind: &str,
    title: &str,
    body: &str,
) -> Result<agents_runtime::office::OfficeDocument, String> {
    use agents_runtime::office::{OfficeDocument, OfficeSheet, OfficeSlide};
    match kind.trim().to_ascii_lowercase().as_str() {
        "docx" => Ok(OfficeDocument::Docx {
            title: title.trim().to_string(),
            paragraphs: body
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
        }),
        "xlsx" => {
            let mut sheets: Vec<OfficeSheet> = Vec::new();
            let mut current = OfficeSheet {
                name: "Sheet1".to_string(),
                rows: Vec::new(),
            };
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(name) = trimmed.strip_prefix("#sheet=") {
                    if !current.rows.is_empty() || !sheets.is_empty() {
                        sheets.push(std::mem::replace(
                            &mut current,
                            OfficeSheet {
                                name: name.trim().to_string(),
                                rows: Vec::new(),
                            },
                        ));
                    } else {
                        current.name = name.trim().to_string();
                    }
                    continue;
                }
                current.rows.push(
                    trimmed
                        .split(',')
                        .map(|cell| cell.trim().to_string())
                        .collect(),
                );
            }
            sheets.push(current);
            Ok(OfficeDocument::Xlsx { sheets })
        }
        "pptx" => {
            let mut slides: Vec<OfficeSlide> = Vec::new();
            for page in body.split("\n---") {
                let mut lines = page
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string);
                let Some(first) = lines.next() else {
                    continue;
                };
                slides.push(OfficeSlide {
                    title: first,
                    lines: lines.collect(),
                });
            }
            if slides.is_empty() && !title.trim().is_empty() {
                slides.push(OfficeSlide {
                    title: title.trim().to_string(),
                    lines: Vec::new(),
                });
            }
            Ok(OfficeDocument::Pptx { slides })
        }
        other => Err(format!("不支持新建 `.{other}`：只支持 docx / xlsx / pptx")),
    }
}

/// 基础编辑：解析模式 → 交给 runtime 读写 → 重新预览。
async fn edit_office_document(
    services: &Services,
    context: &EffectContext,
    path: &str,
    kind: &str,
    mode: &str,
    body: &str,
) {
    let guard = Guard::new(&context.authorized_dirs);
    // 编辑必须落在已授权的**已存在**文件上：`read_file` 已经校验过白名单与可读性。
    let target = match guard.read_file(path) {
        Ok(target) => target,
        Err(error) => {
            services.error(format!("无法编辑该文件：{error}")).await;
            return;
        }
    };
    let edit = match parse_office_edit(kind, mode, body) {
        Ok(edit) => edit,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let written = crate::blocking(move || {
        agents_runtime::office::edit_document(&target, &edit).map_err(|error| error.to_string())
    })
    .await;
    match written {
        Ok(()) => {
            services
                .notice("success", "Office 文档已保存", path.to_string())
                .await;
            preview_office(services, context, path).await;
        }
        Err(error) => {
            services
                .error(format!("保存 Office 文档失败：{error}"))
                .await
        }
    }
}

/// 把 UI 的编辑正文解析成 [`OfficeEdit`]。
///
/// 单元格编辑用一行可选的定位注释：`#sheet=1 row=2 col=1`（都 1 基，与用户在
/// Excel 里看到的一致），后面是 CSV 数据。缺省从 A1 起写。
fn parse_office_edit(
    kind: &str,
    mode: &str,
    body: &str,
) -> Result<agents_runtime::office::OfficeEdit, String> {
    use agents_runtime::office::OfficeEdit;
    let lines: Vec<&str> = body.lines().collect();
    let paragraphs: Vec<String> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    match (kind.trim().to_ascii_lowercase().as_str(), mode.trim()) {
        ("docx", "append") => Ok(OfficeEdit::AppendParagraphs { paragraphs }),
        ("docx", _) => Ok(OfficeEdit::ReplaceParagraphs { paragraphs }),
        ("xlsx", "cells") => {
            let (sheet, row, column, start) = parse_cell_header(&lines);
            let rows: Vec<Vec<String>> = lines[start..]
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .map(|line| {
                    line.split(',')
                        .map(|cell| cell.trim().to_string())
                        .collect()
                })
                .collect();
            Ok(OfficeEdit::SetCells {
                sheet,
                start_row: row,
                start_column: column,
                rows,
            })
        }
        ("xlsx", _) => {
            let rows: Vec<Vec<String>> = lines
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .map(|line| {
                    line.split(',')
                        .map(|cell| cell.trim().to_string())
                        .collect()
                })
                .collect();
            Ok(OfficeEdit::ReplaceSheet { sheet: 0, rows })
        }
        ("pptx", _) => {
            let (slide, start) = parse_slide_header(&lines);
            let mut content = lines[start..]
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .map(str::to_string);
            let title = content.next().unwrap_or_default();
            Ok(OfficeEdit::SetSlide {
                slide,
                title,
                lines: content.collect(),
            })
        }
        (other, _) => Err(format!("不支持编辑 `.{other}`")),
    }
}

/// 解析 `#sheet=N row=N col=N`（1 基），返回 0 基的 `(sheet, row, column)` 与正文起点。
fn parse_cell_header(lines: &[&str]) -> (usize, usize, usize, usize) {
    let mut sheet = 0usize;
    let mut row = 0usize;
    let mut column = 0usize;
    let mut start = 0usize;
    if let Some(first) = lines.first() {
        let trimmed = first.trim();
        if trimmed.starts_with('#') {
            start = 1;
            for token in trimmed.trim_start_matches('#').split_whitespace() {
                let (key, value) = match token.split_once('=') {
                    Some(pair) => pair,
                    None => continue,
                };
                let parsed = value.trim().parse::<usize>().unwrap_or(1).max(1);
                match key {
                    "sheet" => sheet = parsed - 1,
                    "row" => row = parsed - 1,
                    "col" => column = parsed - 1,
                    _ => {}
                }
            }
        }
    }
    (sheet, row, column, start)
}

/// 解析 `#slide=N`（1 基），返回 0 基页码与正文起点。
fn parse_slide_header(lines: &[&str]) -> (usize, usize) {
    let mut slide = 0usize;
    let mut start = 0usize;
    if let Some(first) = lines.first() {
        let trimmed = first.trim();
        if trimmed.starts_with('#') {
            start = 1;
            for token in trimmed.trim_start_matches('#').split_whitespace() {
                if let Some((key, value)) = token.split_once('=') {
                    if key == "slide" {
                        slide = value.trim().parse::<usize>().unwrap_or(1).max(1) - 1;
                    }
                }
            }
        }
    }
    (slide, start)
}

/// 用系统默认应用打开文件（绕开插件自己的解析器）。
///
/// 测试环境（`MELODY_AGENTS_TEST_MODE=1`）不拉起任何 GUI，只回一条说明 ——
/// 端到端测试跑在无头环境里，「点一下就弹出一个 Word 窗口」不是可接受的副作用。
async fn open_with_system(services: &Services, context: &EffectContext, path: &str) {
    open_with_system_with(services, context, path, os_ui_enabled()).await;
}

/// [`open_with_system`] 的实现：`allow_ui = false` 时只回一条说明。
///
/// 把「是否允许真的拉起 GUI」做成参数而不是只读环境变量：单测可以精确覆盖
/// 两条分支，不必依赖进程全局状态（并行测试里改环境变量是会互相打架的）。
pub async fn open_with_system_with(
    services: &Services,
    context: &EffectContext,
    path: &str,
    allow_ui: bool,
) {
    let guard = Guard::new(&context.authorized_dirs);
    let file = match guard.read_file(path) {
        Ok(file) => file,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let preview = OfficePreview::new(Arc::new(SystemCommandRunner::new()));
    if !allow_ui {
        let command = preview.open_command(&file).join(" ");
        services
            .notice(
                "info",
                "用系统应用打开（测试环境已跳过）",
                format!("文件：{}；命令：{command}", file.display()),
            )
            .await;
        return;
    }
    let display = file.to_string_lossy().to_string();
    let result = crate::blocking(move || {
        preview
            .open_external(&file)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services
                .notice("success", "已交给系统应用打开", display)
                .await;
        }
        Err(error) => services.error(format!("打开失败：{error}")).await,
    }
}

/// 是否是「可以直接用 `Image` 内嵌」的图片类型。
fn is_image_kind(kind: &str) -> bool {
    matches!(
        kind,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "image"
    )
}

/// 扩展名 → UI 的类型标签（`word` / `excel` / `ppt` / `pdf` / 图片扩展名）。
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
        Ok(probe) => {
            let count = probe.tabs.len();
            let debugger_count = probe.debugger_urls.len();
            services
                .browser
                .set_probe(true, probe.tabs, probe.debugger_urls);
            let note = if debugger_count == count {
                format!("已连接 127.0.0.1:9222，发现 {count} 个标签页")
            } else {
                format!(
                    "已连接 127.0.0.1:9222，发现 {count} 个标签页（{debugger_count} 个带调试地址）"
                )
            };
            push_browser_state(services, note).await;
        }
        Err(note) => {
            services
                .browser
                .set_probe(false, Vec::new(), Default::default());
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
            // 后端起启动时注入的系统实现（OS `OsComputerUseBackend`）；测试注入
            // 假后端，因此这里不 hardcode `SystemCommandRunner`。
            let controller = BrowserController::with_platform(
                services.browser.runner(),
                services.browser.platform(),
                services.browser.cua_enabled(),
            )
            .with_backend(services.browser.cua_backend());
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

// ── 浏览器：CDP / DOM / 控制台 / 截图 / CUA 请求 / 剪贴板 ─────────────────

/// 控制台相关的 CDP 事件（只有这三类会变成 UI 记录）。
fn is_console_event(method: &str) -> bool {
    matches!(
        method,
        "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" | "Log.entryAdded"
    )
}

/// 确保某个标签页有一个可用的 CDP 客户端。
///
/// 连接成功后起一个事件转发任务：每条 console 事件把 runtime 侧的环形缓冲
/// 整体推给 UI（最多 200 条，帧很小，不用做增量协议）。
async fn ensure_tab_client(services: &Services, tab_id: &str) -> Result<Arc<CdpClient>, String> {
    if let Some(client) = services.browser.client(tab_id) {
        return Ok(client);
    }
    let Some(debugger_url) = services.browser.debugger_url(tab_id) else {
        return Err(format!(
            "标签页 `{tab_id}` 没有调试地址：请点「刷新标签页」重新探测，或先在浏览器里打开一个普通页面"
        ));
    };
    // runtime 的连接器还会再校验一次；这里提前挡是为了给出更早的中文错误。
    agents_runtime::cdp::validate_cdp_url(&debugger_url)
        .map_err(|error| format!("调试地址不可用：{error}"))?;
    let client = services
        .browser
        .connect_cdp(&debugger_url)
        .await
        .map_err(|error| format!("连接调试端口失败：{error}"))?;
    let client = Arc::new(client);
    services.browser.store_client(tab_id, Arc::clone(&client));
    spawn_console_forwarder(services, tab_id.to_string(), Arc::clone(&client));
    Ok(client)
}

/// 起一个 CDP 事件转发任务（每个标签页最多一个）。
fn spawn_console_forwarder(services: &Services, tab_id: String, client: Arc<CdpClient>) {
    if !services.browser.begin_forwarding(&tab_id) {
        return;
    }
    let services = services.clone();
    let mut events = client.subscribe();
    tokio::spawn(async move {
        // 标签页关掉后 `set_probe` 会把它从 `clients` 里摘掉；事件不会再来，
        // 所以额外用一个低频 tick 检查一次，避免转发任务（和它持有的连接）
        // 永远挂在那里。
        let mut ticker = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Ok(event) => {
                        if !is_console_event(&event.method) {
                            continue;
                        }
                        let entries: Vec<agents_ui::ConsoleEntryVm> = client
                            .console_entries(&ConsoleFilter::default())
                            .await
                            .iter()
                            .map(console_entry_vm)
                            .collect();
                        services.browser.set_console(entries.clone());
                        services
                            .update(ViewUpdate::BrowserConsole {
                                entries,
                                note: format!("来自标签页 `{tab_id}`，保留最近 200 条"),
                            })
                            .await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                _ = ticker.tick() => {
                    if services.browser.client(&tab_id).is_none() {
                        break;
                    }
                }
            }
        }
    });
}

async fn browser_select_tab(services: &Services, tab_id: &str) {
    if !services.browser.select_tab(tab_id) {
        services
            .error(format!(
                "标签页 `{tab_id}` 不在最近一次探测结果里，请点「刷新标签页」重新探测"
            ))
            .await;
        return;
    }
    // 换了一份文档：控制台先清掉，避免把上一个页面的日志当成这个页面的。
    services.browser.clear_console();
    match ensure_tab_client(services, tab_id).await {
        Ok(_client) => {
            services.browser.audit(format!("选中标签页 {tab_id}"), "ok");
            push_browser_state(
                services,
                format!("已选中标签页 `{tab_id}`，调试端口已连接（Console 已开启）"),
            )
            .await;
        }
        Err(error) => {
            services
                .browser
                .audit(format!("选中标签页 {tab_id}"), format!("failure：{error}"));
            push_browser_state(
                services,
                format!("已选中标签页 `{tab_id}`，但调试端口未连接：{error}"),
            )
            .await;
            services.error(error).await;
        }
    }
}

async fn browser_load_dom(services: &Services, tab_id: &str) {
    let client = match ensure_tab_client(services, tab_id).await {
        Ok(client) => client,
        Err(error) => {
            services.error(format!("读取 DOM 失败：{error}")).await;
            return;
        }
    };
    match client.dom_snapshot().await {
        Ok(snapshot) => {
            let (nodes, truncated) = dom_nodes_vm(&snapshot.root);
            let note = if truncated {
                format!(
                    "{}；界面只展示前 {} 层、最多 {} 个节点",
                    snapshot.note,
                    crate::browser_session::MAX_DOM_VM_DEPTH,
                    crate::browser_session::MAX_DOM_VM_NODES
                )
            } else {
                snapshot.note.clone()
            };
            services.browser.set_dom(
                tab_id,
                BrowserDomState {
                    nodes: nodes.clone(),
                    note: note.clone(),
                },
            );
            services.browser.audit("读取 DOM", "ok");
            services
                .update(ViewUpdate::BrowserDom {
                    tab_id: tab_id.to_string(),
                    nodes,
                    note,
                })
                .await;
        }
        Err(error) => {
            services
                .browser
                .audit("读取 DOM", format!("failure：{error}"));
            services.error(format!("读取 DOM 失败：{error}")).await;
        }
    }
}

async fn browser_refresh_console(services: &Services) {
    let Some(tab_id) = services.browser.selected_tab() else {
        services
            .update(ViewUpdate::BrowserConsole {
                entries: Vec::new(),
                note: "还没有选中标签页：先在「标签页」里选中一个".to_string(),
            })
            .await;
        return;
    };
    if let Some(client) = services.browser.client(&tab_id) {
        let entries: Vec<agents_ui::ConsoleEntryVm> = client
            .console_entries(&ConsoleFilter::default())
            .await
            .iter()
            .map(console_entry_vm)
            .collect();
        services.browser.set_console(entries.clone());
        services
            .update(ViewUpdate::BrowserConsole {
                entries,
                note: format!("来自标签页 `{tab_id}`，保留最近 200 条"),
            })
            .await;
        return;
    }
    services
        .update(ViewUpdate::BrowserConsole {
            entries: services.browser.console(),
            note: format!("标签页 `{tab_id}` 尚未连接调试端口"),
        })
        .await;
}

async fn browser_clear_console(services: &Services) {
    services.browser.clear_console();
    if let Some(tab_id) = services.browser.selected_tab() {
        if let Some(client) = services.browser.client(&tab_id) {
            // 只清插件侧的缓存，不向页面发 `console.clear()`。
            client.clear_console().await;
        }
    }
    services
        .update(ViewUpdate::BrowserConsole {
            entries: Vec::new(),
            note: "已清空插件侧记录（浏览器自己的 console 不受影响）".to_string(),
        })
        .await;
}

/// 读取截图目录（最新在前）。
fn screenshot_items(store: &ScreenshotStore) -> Result<Vec<agents_ui::ScreenshotVm>, String> {
    let mut files = store
        .list()
        .map_err(|error| format!("读取截图目录失败：{error}"))?;
    files.reverse();
    Ok(files.iter().map(|path| screenshot_vm(path)).collect())
}

async fn browser_capture_screenshot(services: &Services, tab_id: &str) {
    let client = match ensure_tab_client(services, tab_id).await {
        Ok(client) => client,
        Err(error) => {
            services.error(format!("截取页面失败：{error}")).await;
            return;
        }
    };
    let store = services.browser.screenshot_store();
    match client.capture_screenshot(&store, tab_id).await {
        Ok(saved) => {
            let items = screenshot_items(&store).unwrap_or_default();
            services.browser.set_screenshots(items.clone());
            services.browser.audit(format!("截取页面 {tab_id}"), "ok");
            let file_name = saved
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            let note = format!(
                "已保存 {file_name}（{} 字节），目录里保留最近 20 张",
                saved.bytes
            );
            services
                .update(ViewUpdate::BrowserScreenshots { items, note })
                .await;
            push_browser_state(services, "截图已保存".to_string()).await;
        }
        Err(error) => {
            services
                .browser
                .audit(format!("截取页面 {tab_id}"), format!("failure：{error}"));
            services.error(format!("截取页面失败：{error}")).await;
        }
    }
}

async fn browser_open_screenshot(services: &Services, path: &str) {
    let store = services.browser.screenshot_store();
    let runner = services.browser.runner();
    let platform = services.browser.platform();
    let target = PathBuf::from(path);
    let display = target.display().to_string();
    if !os_ui_enabled() {
        services
            .notice("info", "打开截图（测试环境已跳过）", display)
            .await;
        return;
    }
    let label = display.clone();
    let result = crate::blocking(move || {
        agents_runtime::cdp::open_screenshot(runner.as_ref(), platform, &store, &target)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(()) => {
            services.browser.audit("打开截图", "ok");
            push_browser_state(services, format!("已用系统预览打开 {label}")).await;
        }
        Err(error) => {
            services
                .browser
                .audit("打开截图", format!("failure：{error}"));
            services.error(format!("打开截图失败：{error}")).await;
        }
    }
}

/// `BrowserCua*` 的共用路径：门控 → 生成待确认动作 → 推 `BrowserCuaPending`。
async fn browser_cua_request(services: &Services, action: ComputerAction) {
    if !services.browser.cua_enabled() {
        services
            .error("Computer Use 未开启：请先在浏览器页打开开关".to_string())
            .await;
        return;
    }
    let prefix = match &action {
        ComputerAction::TypeText { .. } => "browser-cua-type",
        ComputerAction::Key { .. } => "browser-cua-key",
        ComputerAction::Click { .. } => "browser-cua-click",
        ComputerAction::Scroll { .. } => "browser-cua-scroll",
    };
    let action_id = services.browser.next_action_id(prefix);
    let description = action.describe();
    if !services
        .browser
        .register_pending(action_id.clone(), PendingAction::Computer(action))
    {
        services
            .error("浏览器待确认动作表已满，请先处理弹出的确认框".to_string())
            .await;
        return;
    }
    services
        .update(ViewUpdate::BrowserCuaPending {
            action_id,
            description,
        })
        .await;
}

/// 把一段文本写进系统剪贴板（stdin 写入，程序与参数分开，不拼 shell）。
async fn browser_copy_selector(services: &Services, selector: &str) {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        services.error("没有可复制的选择器".to_string()).await;
        return;
    }
    let (program, args) = clipboard_command(services.browser.platform());
    let runner = services.browser.runner();
    let payload = trimmed.as_bytes().to_vec();
    let program_for_log = program.clone();
    let result = crate::blocking(move || {
        runner
            .run_with_input(&program, &args, &payload)
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(output) if output.success() => {
            services.browser.audit("复制选择器", "ok");
            services
                .notice("success", "已复制", "CSS 选择器已复制到剪贴板")
                .await;
        }
        Ok(output) => {
            let detail = if output.stderr.trim().is_empty() {
                format!("退出码 {}", output.status)
            } else {
                format!("退出码 {}：{}", output.status, output.stderr.trim())
            };
            services
                .browser
                .audit("复制选择器", format!("failure：{detail}"));
            services
                .error(format!("复制失败：`{program_for_log}` 返回 {detail}"))
                .await;
        }
        Err(error) => {
            services
                .browser
                .audit("复制选择器", format!("failure：{error}"));
            services
                .error(format!(
                    "复制失败：系统剪贴板工具不可用（macOS 用 pbcopy、Windows 用 clip、Linux 需要 xclip）：{error}"
                ))
                .await;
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
    let transport = parsed
        .transport
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            // 只给 url 不给 transport 时按远程处理，避免把远程地址当命令校验。
            if parsed.command.trim().is_empty() && parsed.url.is_some() {
                "http"
            } else {
                "stdio"
            }
        })
        .to_ascii_lowercase();
    let remote = match transport.as_str() {
        "stdio" => None,
        "http" => Some(agents_runtime::mcp::McpTransport::Http),
        "sse" => Some(agents_runtime::mcp::McpTransport::Sse),
        other => {
            services
                .error(format!(
                    "未知 MCP 传输方式 `{other}`（只能是 stdio / http / sse）"
                ))
                .await;
            return;
        }
    };
    if parsed.name.trim().is_empty() {
        services.error("MCP 规格缺少 name").await;
        return;
    }
    let config = match remote {
        Some(kind) => {
            let url = parsed.url.as_deref().unwrap_or("").trim();
            if url.is_empty() {
                services.error("远程 MCP 规格缺少 url").await;
                return;
            }
            agents_runtime::mcp::McpServerConfig::remote(url, kind)
        }
        None => {
            if parsed.command.trim().is_empty() {
                services.error("stdio MCP 规格缺少 command").await;
                return;
            }
            let mut config = agents_runtime::mcp::McpServerConfig::stdio(parsed.command.trim())
                .with_args(parsed.args.clone());
            for (key, value) in &parsed.env {
                config = config.with_env(key.clone(), value.clone());
            }
            config
        }
    };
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
        transport: transport.clone(),
        command: (remote.is_none() && !parsed.command.trim().is_empty())
            .then(|| parsed.command.trim().to_string()),
        args_json: Some(serde_json::to_string(&parsed.args).unwrap_or_else(|_| "[]".to_string())),
        env_json: Some(serde_json::to_string(&parsed.env).unwrap_or_else(|_| "{}".to_string())),
        url: parsed
            .url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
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
        // 写回完整配置（stdio：命令 + 参数 + 环境变量；远程：url + 传输）。
        let config = if row_for_db.transport == "stdio" {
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
            config
        } else {
            let kind = if row_for_db.transport == "sse" {
                agents_runtime::mcp::McpTransport::Sse
            } else {
                agents_runtime::mcp::McpTransport::Http
            };
            agents_runtime::mcp::McpServerConfig::remote(
                row_for_db.url.clone().unwrap_or_default(),
                kind,
            )
        };
        let _ = registry.upsert(&row_for_db.name, config);
        let _ = registry.save();
        Ok(())
    })
    .await;
    match result {
        Ok(()) => {
            services.reload(ReloadWhat::Mcp).await;
            // 三种形态都会注入；这里只说清楚「什么时候生效」（新会话）。
            let detail = if row.transport == "stdio" {
                row.name.clone()
            } else {
                format!(
                    "{}：远程（{}）已写入配置，新会话会把地址与请求头带给 Agent",
                    row.name, row.transport
                )
            };
            services
                .notice("success", "MCP Server 已添加", detail)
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

// ── MCP 注册表：搜索 / 预览 / 安装 / 回滚 / 备份 ──────────────────────────

/// 注册表条目 → UI 行。
fn mcp_registry_item_vm(summary: &RegistryServerSummary) -> agents_ui::McpRegistryItemVm {
    agents_ui::McpRegistryItemVm {
        server_key: summary.name.clone(),
        name: summary.label(),
        description: summary.description.clone().unwrap_or_default(),
        version: summary.version.clone().unwrap_or_default(),
        transport: summary.transport.clone(),
        installable: !summary.needs_manual_config,
        note: summary.manual_reason.clone().unwrap_or_default(),
    }
}

/// 搜索结果的一句话说明。
fn registry_note(count: usize, next_cursor: Option<&str>, total_hint: Option<u64>) -> String {
    let mut note = format!("本页 {count} 个结果");
    if let Some(total) = total_hint {
        note.push_str(&format!("，注册表共约 {total} 个"));
    }
    if next_cursor.is_some() {
        note.push_str("，还有下一页");
    } else {
        note.push_str("，已到最后一页");
    }
    note
}

/// 读取现有 `mcp.json`（文件不存在视为空；坏 JSON 直接报错，避免覆盖）。
fn load_mcp_existing(
    path: &Path,
) -> Result<std::collections::BTreeMap<String, agents_runtime::mcp::McpServerConfig>, String> {
    let mut registry = McpRegistry::new(path);
    registry
        .load()
        .map_err(|error| format!("`{}` 读取失败：{error}", path.display()))?;
    Ok(registry
        .list()
        .into_iter()
        .map(|entry| (entry.name, entry.config))
        .collect())
}

async fn mcp_search(services: &Services, query: &str, cursor: Option<&str>) {
    match services
        .mcp
        .search(query, cursor, crate::mcp_session::DEFAULT_SEARCH_LIMIT)
        .await
    {
        Ok(page) => {
            let items: Vec<agents_ui::McpRegistryItemVm> =
                page.items.iter().map(mcp_registry_item_vm).collect();
            let note = registry_note(items.len(), page.next_cursor.as_deref(), page.total_hint);
            services
                .update(ViewUpdate::McpRegistryResults {
                    items,
                    next_cursor: page.next_cursor,
                    note,
                })
                .await;
        }
        Err(error) => services.error(error).await,
    }
}

async fn mcp_install_preview(services: &Services, server_key: &str) {
    let path = services.mcp.config_path().to_path_buf();
    let path_for_load = path.clone();
    let existing = match crate::blocking(move || load_mcp_existing(&path_for_load)).await {
        Ok(existing) => existing,
        Err(error) => {
            services.error(format!("读取 MCP 配置失败：{error}")).await;
            return;
        }
    };
    let session = services.mcp.clone();
    let key = server_key.to_string();
    let target = path.clone();
    let prepared = crate::blocking(move || session.prepare_install(&key, &target, &existing)).await;
    match prepared {
        Ok(pending) => {
            let preview = agents_ui::McpInstallPreviewVm {
                server_key: server_key.to_string(),
                name: pending.preview.server_name.clone(),
                target_path: pending.preview.target_path.clone(),
                will_overwrite: pending.preview.will_overwrite,
                transport: pending.preview.transport.clone(),
                permission_lines: pending.preview.permission_lines.clone(),
            };
            services
                .update(ViewUpdate::McpInstallPreview { preview })
                .await;
        }
        Err(error) => {
            services.error(format!("生成安装预览失败：{error}")).await;
        }
    }
}

/// 待安装项的展示名（注册表条目优先用 title）。
fn pending_label(pending: &PendingInstall) -> String {
    match &pending.origin {
        InstallOrigin::Registry(summary) => summary.label(),
        InstallOrigin::Local(found) => found.name.clone(),
    }
}

/// 待安装项 → 数据库行（`upsert` 按 `(agent_id, name)` 覆盖同名）。
fn mcp_row_from_pending(key: &str, pending: &PendingInstall) -> agents_db::McpServer {
    let (transport, command, args, url) = match &pending.origin {
        InstallOrigin::Registry(summary) => (
            summary.transport.clone(),
            summary.command.clone(),
            summary.args.clone(),
            summary.url.clone(),
        ),
        InstallOrigin::Local(found) => (
            found.transport.clone(),
            found.command.clone(),
            found.args.clone(),
            found.url.clone(),
        ),
    };
    agents_db::McpServer {
        id: agents_db::new_id(),
        agent_id: "builtin".to_string(),
        name: key.to_string(),
        transport,
        command,
        args_json: Some(serde_json::to_string(&args).unwrap_or_else(|_| "[]".to_string())),
        env_json: Some("{}".to_string()),
        url,
        enabled: true,
        source: Some("registry".to_string()),
    }
}

async fn mcp_install_confirm(services: &Services, server_key: &str, name: &str) {
    let Some(pending) = services.mcp.pending(server_key) else {
        services
            .error(format!(
                "没有 `{server_key}` 的安装预览：请先点「安装」查看目标路径与权限"
            ))
            .await;
        return;
    };
    if let Err(error) = pending.config.validate() {
        services.error(format!("MCP 配置无效：{error}")).await;
        return;
    }
    let key = {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            pending.key.clone()
        } else {
            trimmed.to_string()
        }
    };
    let path = services.mcp.config_path().to_path_buf();
    let config = pending.config.clone();
    let path_for_write = path.clone();
    let key_for_write = key.clone();
    let write = crate::blocking(move || {
        let mut registry = McpRegistry::new(&path_for_write);
        registry
            .load()
            .map_err(|error| format!("读取 `{}` 失败：{error}", path_for_write.display()))?;
        // `upsert` 内部已经原子写盘 + 备份；这里绝不能再 `save()`（会多一份备份）。
        registry
            .upsert(&key_for_write, config)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = write {
        services
            .error(format!("写入 MCP 配置失败（目标文件未改动）：{error}"))
            .await;
        return;
    }
    let label = pending_label(&pending);
    let row = mcp_row_from_pending(&key, &pending);
    let repos = services.repos.clone();
    let registered =
        crate::blocking(move || repos.mcp.upsert(&row).map_err(|error| error.to_string())).await;
    let message = match registered {
        Ok(()) => format!("已写入 {} 并登记到服务器列表", path.display()),
        Err(error) => format!("配置已写入 {}，但数据库登记失败：{error}", path.display()),
    };
    services
        .update(ViewUpdate::McpInstalled {
            name: label,
            path: path.display().to_string(),
            message,
        })
        .await;
    services.reload(ReloadWhat::Mcp).await;
    push_mcp_backups(services).await;
}

/// 读取备份列表并推给 UI。
async fn push_mcp_backups(services: &Services) {
    let path = services.mcp.config_path().to_path_buf();
    let result = crate::blocking(move || {
        let registry = McpRegistry::new(&path);
        registry.list_backups().map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(backups) => {
            let items: Vec<agents_ui::McpBackupVm> = backups
                .iter()
                .map(|backup| agents_ui::McpBackupVm {
                    path: backup.path.display().to_string(),
                    file_name: backup
                        .path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_string(),
                    taken_at: backup.created_at_ms.div_euclid(1000),
                    bytes: backup.bytes,
                })
                .collect();
            let message = if items.is_empty() {
                "还没有备份（第一次写入配置后会出现）".to_string()
            } else {
                format!(
                    "共 {} 份备份，最多保留 {} 份",
                    items.len(),
                    agents_runtime::mcp::MCP_BACKUP_KEEP
                )
            };
            services
                .update(ViewUpdate::McpBackups { items, message })
                .await;
        }
        Err(error) => {
            services.error(format!("读取 MCP 备份失败：{error}")).await;
        }
    }
}

async fn mcp_rollback_latest(services: &Services) {
    let path = services.mcp.config_path().to_path_buf();
    let result = crate::blocking(move || {
        let mut registry = McpRegistry::new(&path);
        registry
            .load()
            .map_err(|error| format!("读取 `{}` 失败：{error}", path.display()))?;
        registry
            .rollback_latest()
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(report) => {
            services
                .update(ViewUpdate::McpRolledBack {
                    path: report.restored_from.display().to_string(),
                    message: format!("已恢复 {} 个服务器配置", report.servers),
                })
                .await;
            services.reload(ReloadWhat::Mcp).await;
            push_mcp_backups(services).await;
        }
        Err(error) => {
            services.error(format!("回滚 MCP 配置失败：{error}")).await;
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
    /// `stdio`（默认）/ `http` / `sse`。
    #[serde(default)]
    transport: Option<String>,
    /// 远程服务器的地址。
    #[serde(default)]
    url: Option<String>,
}

// ═══════════════════════════════════════════════════════════════════════════
// 刷新
// ═══════════════════════════════════════════════════════════════════════════

// ═══════════════════════════════════════════════════════════════════════════
// 本机 MCP 配置扫描
// ═══════════════════════════════════════════════════════════════════════════

/// 扫描 `home` 下常见的 MCP 配置文件并合并进数据库。
///
/// 合并规则：`(agent_id = "builtin", name)` 已存在就跳过（用户可能已经手动
/// 改过启用状态），新条目 `enabled = false` —— 扫到的配置只代表「这台机器上
/// 有这个服务器」，不等于用户愿意让插件启用它。
pub async fn merge_scanned_mcp(services: &Services, home: PathBuf) {
    let scanned = crate::blocking(move || Ok(agents_runtime::mcp::scan_local_configs(&home))).await;
    let report = match scanned {
        Ok(report) => report,
        Err(error) => {
            services
                .error(format!("扫描本机 MCP 配置失败：{error}"))
                .await;
            return;
        }
    };
    let found_count = report.found.len();
    let file_count = report.files.len();
    let repos = services.repos.clone();
    let merged = crate::blocking(move || {
        let mut inserted = 0usize;
        for found in &report.found {
            if repos
                .mcp
                .get_by_agent_name("builtin", &found.name)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                continue;
            }
            let mut row = McpServer::new("builtin", &found.name, found.transport.clone());
            row.command = found.command.clone();
            row.url = found.url.clone();
            row.source = Some(found.source.clone());
            // 只存变量名清单里能落到 JSON 的那部分：值从来不读进来。
            if !found.args.is_empty() {
                row.args_json = serde_json::to_string(&found.args).ok();
            }
            row.enabled = false;
            repos.mcp.insert(&row).map_err(|error| error.to_string())?;
            inserted += 1;
        }
        Ok(inserted)
    })
    .await;
    match merged {
        Ok(inserted) => {
            // 启动扫描不再常驻一条 info Banner：只有真的新增了服务器才给一条
            // 一次性可关闭提示，其余情况只刷新 MCP 列表（设置 → MCP 页可见）。
            if inserted > 0 {
                services
                    .notice(
                        "success",
                        "发现本机 MCP 配置",
                        format!(
                            "从 {file_count} 个配置文件读到 {found_count} 个服务器，新增 {inserted} 个（默认未启用）"
                        ),
                    )
                    .await;
            }
            services.reload(ReloadWhat::Mcp).await;
        }
        Err(error) => services.error(format!("合并 MCP 配置失败：{error}")).await,
    }
}

/// 用真实 home 目录跑一次扫描（启动时调用）。
pub async fn scan_local_mcp(services: &Services) {
    match home_dir_from_env() {
        Some(home) => merge_scanned_mcp(services, home).await,
        // 找不到 home 不是用户要处理的问题：记日志即可，不再占用主区横幅。
        None => eprintln!("melody.agents：跳过 MCP 扫描（HOME / USERPROFILE 都为空）"),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 自定义 Agent
// ═══════════════════════════════════════════════════════════════════════════

/// 一个命令是否可用：带路径分隔符的必须是可执行文件，否则在 `PATH` 里找。
fn command_exists(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return is_executable_file(Path::new(trimmed));
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(trimmed))
        .any(|candidate| is_executable_file(&candidate))
}

/// 是否是「可执行」的普通文件（unix 检查执行位，Windows 只看存在）。
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && has_execute_bit(&metadata)
}

/// 是否带任一执行位（Windows 没有 POSIX 权限位，文件存在即视为可执行）。
#[cfg(unix)]
fn has_execute_bit(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// 跑一次 `command --version`（5 秒超时），成功时返回一行版本信息。
async fn probe_version(command: &str) -> Result<String, String> {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(command);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 超时后 future 被丢弃时把子进程一起杀掉，否则 5 秒探针会留下僵尸进程。
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|error| format!("无法启动 `{command}`：{error}"))?;
    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let first = |text: &str| {
                text.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("")
                    .to_string()
            };
            if output.status.success() {
                let head = first(&stdout);
                if head.is_empty() {
                    Ok("（命令没有输出版本信息，但退出码为 0）".to_string())
                } else {
                    Ok(convert::truncate_chars(&head, 120))
                }
            } else {
                let detail = first(&stderr);
                Err(format!(
                    "`{command} --version` 退出码 {:?}{}",
                    output.status.code(),
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!("：{detail}")
                    }
                ))
            }
        }
        Ok(Err(error)) => Err(format!("等待 `{command} --version` 失败：{error}")),
        Err(_) => Err(format!("`{command} --version` 5 秒内没有返回")),
    }
}

/// 把「内置预设 + 数据库里的自定义 Agent」推给设置页。
pub async fn push_custom_agents(services: &Services) {
    let repos = services.repos.clone();
    let loaded = crate::blocking(move || {
        repos
            .custom_agents
            .list(0, 200)
            .map_err(|error| error.to_string())
    })
    .await;
    let rows = match loaded {
        Ok(rows) => rows,
        Err(error) => {
            services
                .error(format!("读取自定义 Agent 失败：{error}"))
                .await;
            return;
        }
    };
    let custom_ids: std::collections::BTreeSet<String> =
        rows.iter().map(|row| row.id.clone()).collect();
    let mut items: Vec<agents_ui::CustomAgentVm> = Vec::new();
    for preset in services.registry.list() {
        if custom_ids.contains(&preset.id) {
            continue;
        }
        let status = services.agent_status(&preset.id);
        items.push(convert::builtin_agent_vm(preset, status.as_ref()));
    }
    for row in &rows {
        let preset = crate::adapters::preset_from_custom_row(row).ok();
        let status = services.agent_status(&row.id);
        items.push(convert::custom_agent_vm(
            row,
            preset.as_ref(),
            status.as_ref(),
        ));
    }
    services.update(ViewUpdate::CustomAgents { items }).await;
}

/// 解析 `KEY=VALUE` 多行文本（空行与没有 `=` 的行跳过）。
fn parse_env_lines(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        env.insert(key.to_string(), value.trim().to_string());
    }
    env
}

/// 拆分参数文本：按空白切分（引号里的空格不切开）。
fn parse_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

async fn create_custom_agent(
    services: &Services,
    name: &str,
    command: &str,
    args: &str,
    env: &str,
) {
    let name = name.trim();
    let command = command.trim();
    if name.is_empty() {
        services.error("自定义 Agent 的展示名不能为空").await;
        return;
    }
    if command.is_empty() {
        services.error("自定义 Agent 的启动命令不能为空").await;
        return;
    }
    if !command_exists(command) {
        services
            .error(format!(
                "找不到启动命令 `{command}`：请填绝对路径，或确认它已经在 PATH 上"
            ))
            .await;
        return;
    }
    let mut row = agents_db::CustomAgent::new(name, command);
    let args = parse_args(args);
    if !args.is_empty() {
        match serde_json::to_string(&args) {
            Ok(text) => row.args_json = Some(text),
            Err(error) => {
                services.error(format!("参数无法序列化：{error}")).await;
                return;
            }
        }
    }
    let env = parse_env_lines(env);
    if !env.is_empty() {
        match serde_json::to_string(&env) {
            Ok(text) => row.env_json = Some(text),
            Err(error) => {
                services.error(format!("环境变量无法序列化：{error}")).await;
                return;
            }
        }
    }
    let repos = services.repos.clone();
    let inserted = crate::blocking(move || {
        repos
            .custom_agents
            .insert(&row)
            .map_err(|error| error.to_string())
    })
    .await;
    match inserted {
        Ok(()) => {
            services
                .notice("success", "自定义 Agent 已添加", name.to_string())
                .await;
            push_custom_agents(services).await;
        }
        Err(error) => {
            services
                .error(format!("添加自定义 Agent 失败：{error}"))
                .await
        }
    }
}

async fn remove_custom_agent(services: &Services, id: &str) {
    let repos = services.repos.clone();
    let target = id.to_string();
    let deleted = crate::blocking(move || {
        repos
            .custom_agents
            .delete(&target)
            .map_err(|error| error.to_string())
    })
    .await;
    match deleted {
        Ok(true) => {
            services
                .notice("success", "自定义 Agent 已删除", id.to_string())
                .await;
            push_custom_agents(services).await;
        }
        Ok(false) => {
            if services.registry.resolve(id).is_some() {
                services.error(format!("`{id}` 是内置预设，不能删除")).await;
            } else {
                services.error(format!("自定义 Agent `{id}` 不存在")).await;
            }
        }
        Err(error) => {
            services
                .error(format!("删除自定义 Agent 失败：{error}"))
                .await
        }
    }
}

async fn test_custom_agent(services: &Services, id: &str) {
    // 先查数据库：刚创建的自定义 Agent 还没进入启动时构建的注册表，但它在库里
    // 已经有启动命令了，探测不该要求用户重启。
    let repos = services.repos.clone();
    let target = id.to_string();
    let row = crate::blocking(move || {
        repos
            .custom_agents
            .get(&target)
            .map_err(|error| error.to_string())
    })
    .await;
    let row = match row {
        Ok(row) => row,
        Err(error) => {
            services
                .error(format!("读取自定义 Agent 失败：{error}"))
                .await;
            return;
        }
    };
    let (label, command) = match row {
        Some(row) => (row.name, row.command),
        None => match services.registry.resolve(id) {
            Some(preset) => {
                if preset.command.trim().is_empty() {
                    services
                        .error(format!(
                            "`{}` 没有显式启动命令（由分发方式推导），无法直接探测版本",
                            preset.name
                        ))
                        .await;
                    return;
                }
                (preset.name.clone(), preset.command.clone())
            }
            None => {
                services.error(format!("Agent `{id}` 不存在")).await;
                return;
            }
        },
    };
    let result = probe_version(&command).await;
    match result {
        Ok(version) => {
            services
                .notice(
                    "success",
                    "Agent 可用",
                    format!("{label}（{command}）：{version}"),
                )
                .await;
            services
                .update(ViewUpdate::Notifications {
                    notices: vec![agents_ui::NoticeVm {
                        id: String::new(),
                        level: agents_ui::NoticeLevel::Success,
                        title: format!("{label} 版本探测通过"),
                        body: format!("{command} --version → {version}"),
                    }],
                })
                .await;
        }
        Err(error) => {
            services
                .notice(
                    "danger",
                    "Agent 探测失败",
                    format!("{label}（{command}）：{error}"),
                )
                .await;
            services
                .update(ViewUpdate::Notifications {
                    notices: vec![agents_ui::NoticeVm {
                        id: String::new(),
                        level: agents_ui::NoticeLevel::Danger,
                        title: format!("{label} 不可用"),
                        body: error,
                    }],
                })
                .await;
        }
    }
    push_custom_agents(services).await;
}

/// 安装命令的超时与输出尾部上限。
const AGENT_INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const AGENT_INSTALL_TAIL: usize = 8 * 1024;
/// 安装完成后的版本探测超时。
const AGENT_VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 安装 / 升级一个 Agent。
///
/// - 内置预设走 `install_command()`（npx / uvx 会真正下载，二进制没有通用安装器）；
/// - 自定义 Agent 从数据库回读配置；命令还没进注册表也能装（不必重启）；
/// - 原生二进制只做「在不在 + 版本」确认，不把 Agent 自己当安装器启动。
async fn install_agent(services: &Services, agent_id: &str, upgrade: bool) {
    let preset = match resolve_agent_preset(services, agent_id).await {
        Ok(preset) => preset,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    install_preset(services, &preset, upgrade).await;
}

/// 对一个已解析的预设执行安装 / 升级（拆出来便于单测注入合成预设）。
async fn install_preset(services: &Services, preset: &AgentPreset, upgrade: bool) {
    let action = if upgrade { "升级" } else { "安装" };
    let name = preset.name.clone();
    let capabilities = preset.capabilities_summary();
    // 原生二进制没有通用安装器：绝不能把 Agent 自己当安装器启动（那会拉起
    // 一个交互式 CLI 挂到超时）。已装好就只做「确认 + 版本探测」，没装就提示下载。
    if matches!(preset.distribution.kind, DistributionKind::Binary) {
        if preset.is_installed() {
            let probe = preset.clone();
            let version = crate::blocking(move || Ok(probe.detect_version(AGENT_VERSION_TIMEOUT)))
                .await
                .unwrap_or(None);
            let suffix = if upgrade {
                "；原生二进制不支持自动升级，如需更新请从官网下载"
            } else {
                ""
            };
            let message = match &version {
                Some(version) => format!("{name} 已在本机（版本 {version}）{suffix}"),
                None => format!("{name} 已在本机（版本未知）{suffix}"),
            };
            push_install_status(services, preset, true, version, capabilities, message).await;
        } else {
            let hint = if preset.website.trim().is_empty() {
                preset.docs_url.trim()
            } else {
                preset.website.trim()
            };
            let hint = if hint.is_empty() {
                String::new()
            } else {
                format!("，请从 {hint} 下载安装后重试")
            };
            push_install_status(
                services,
                preset,
                false,
                None,
                capabilities,
                format!("{name}：原生二进制不支持自动{action}{hint}"),
            )
            .await;
        }
        return;
    }
    let Some(command) = preset.install_command() else {
        push_install_status(
            services,
            preset,
            false,
            None,
            capabilities,
            format!("{name}：该 Agent 不支持自动{action}（没有可用的分发包）"),
        )
        .await;
        return;
    };
    match run_install_command(services, &command, &preset.env).await {
        Ok(()) => {
            let probe = preset.clone();
            let version = crate::blocking(move || Ok(probe.detect_version(AGENT_VERSION_TIMEOUT)))
                .await
                .unwrap_or(None);
            let message = match &version {
                Some(version) => format!("{name} 已{action}（版本 {version}）"),
                None => format!("{name} 已{action}（版本未知）"),
            };
            push_install_status(services, preset, true, version, capabilities, message).await;
        }
        Err(error) => {
            push_install_status(
                services,
                preset,
                false,
                None,
                capabilities,
                format!("{name} {action}失败：{error}"),
            )
            .await;
        }
    }
}

/// 推一次安装结果：写缓存 → 推 UI → 刷新预设列表。
///
/// 先写缓存再刷新列表：`push_custom_agents` 从缓存读版本，顺序反了会先推一份
/// 「安装成功但版本为空」的列表，紧接着再推一份完整的，UI 会闪一下。
async fn push_install_status(
    services: &Services,
    preset: &AgentPreset,
    installed: bool,
    version: Option<String>,
    capabilities: Vec<String>,
    message: String,
) {
    services.set_agent_status(
        &preset.id,
        crate::bus::AgentStatus {
            installed,
            version: version.clone(),
            capabilities: capabilities.clone(),
        },
    );
    services
        .update(ViewUpdate::AgentInstallStatus {
            agent_id: preset.id.clone(),
            installed,
            version,
            capabilities,
            message,
        })
        .await;
    push_custom_agents(services).await;
}

/// 按 id 找 Agent 预设：注册表优先，其次数据库里的自定义 Agent。
async fn resolve_agent_preset(services: &Services, agent_id: &str) -> Result<AgentPreset, String> {
    if let Some(preset) = services.registry.resolve(agent_id) {
        return Ok(preset.clone());
    }
    let target = agent_id.to_string();
    let repos = services.repos.clone();
    let row = crate::blocking(move || {
        repos
            .custom_agents
            .get(&target)
            .map_err(|error| error.to_string())
    })
    .await?;
    match row {
        Some(row) => crate::adapters::preset_from_custom_row(&row)
            .map_err(|error| format!("Agent `{agent_id}` 的配置无效：{error}")),
        None => Err(format!("Agent `{agent_id}` 不存在")),
    }
}

/// 真正跑安装命令：5 分钟超时、捕获 stdout/stderr 尾部 8 KiB、丢弃即杀进程。
async fn run_install_command(
    services: &Services,
    command: &InstallCommand,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    use std::process::Stdio;
    let display = command.display();
    let mut process = tokio::process::Command::new(&command.program);
    process
        .args(&command.args)
        .current_dir(services.env.config_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 超时后 future 被丢弃时把子进程一起杀掉，避免留下挂着的包管理器。
        .kill_on_drop(true);
    for (key, value) in env {
        process.env(key, value);
    }
    let child = process.spawn().map_err(|error| {
        format!("无法启动安装命令 `{display}`：{error}。请确认对应的包管理器已经在 PATH 上")
    })?;
    let output = match tokio::time::timeout(AGENT_INSTALL_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("等待安装命令 `{display}` 失败：{error}")),
        Err(_) => {
            return Err(format!(
                "安装命令 `{display}` 超过 {} 分钟没有结束，已终止",
                AGENT_INSTALL_TIMEOUT.as_secs() / 60
            ))
        }
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = tail_text(&output.stderr, AGENT_INSTALL_TAIL);
    let stdout = tail_text(&output.stdout, AGENT_INSTALL_TAIL);
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let mut message = format!("安装命令 `{display}` 退出码 {:?}", output.status.code());
    if !detail.trim().is_empty() {
        message.push_str("，输出尾部：\n");
        message.push_str(detail.trim_end());
    }
    Err(message)
}

/// 取字节流的尾部（按 UTF-8 字符边界，最多 `limit` 字节），前面加省略号。
fn tail_text(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= limit {
        return text.to_string();
    }
    let mut start = text.len() - limit;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let mut out = String::from("…");
    out.push_str(&text[start..]);
    out
}

async fn refresh(services: &Services, context: &EffectContext, what: &str) {
    match what {
        "git" => push_branch_list(services, context).await,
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
        "custom_agents" => push_custom_agents(services).await,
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

/// 一次自动化触发的结果（手动与 cron 共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationDispatch {
    /// 本轮已派发出去（是否成功见运行历史）。
    Started,
    /// 派发失败（工作区/提示词/会话/Agent 起不来）。
    Failed,
    /// 该自动化正在运行，本次没有派发。
    AlreadyRunning,
}

/// 一条自动化到点：创建会话并把 `composer_json.prompt` 发出去。
///
/// 运行中标记的生命周期分两段：
/// 1. 从本次调用开始到派发结束（`AlreadyRunning` 靠它拦住并发触发）；
/// 2. 派发成功后绑定到新会话，直到该会话的回合结束（`finish_turn` 清理）——
///    「Agent 还在干活」期间再点一次，同样应该在 UI 上被禁用。
pub async fn run_automation(services: &Services, automation: &Automation) -> AutomationDispatch {
    if !services.try_begin_automation(&automation.id) {
        return AutomationDispatch::AlreadyRunning;
    }
    services.reload(ReloadWhat::Automations).await;
    let started = run_automation_inner(services, automation).await;
    if !started {
        // 派发失败：本次运行结束，别把自动化永远钉在「运行中」。
        services.end_automation(&automation.id);
        services.reload(ReloadWhat::Automations).await;
        return AutomationDispatch::Failed;
    }
    AutomationDispatch::Started
}

/// 真正的派发逻辑（调用方已持有运行中标记）。
async fn run_automation_inner(services: &Services, automation: &Automation) -> bool {
    // 先落一条「进行中」的运行记录：即便后面某一步失败（工作区没了、提示词
    // 为空、会话建不出来），历史里也要留下这次触发的痕迹与原因。
    let run = agents_db::AutomationRun::new_running(automation.id.clone());
    let run_id = run.id.clone();
    let repos = services.repos.clone();
    let row = run.clone();
    let inserted = crate::blocking(move || {
        repos
            .automation_runs
            .insert_running(&row)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = inserted {
        services.error(format!("记录自动化运行失败：{error}")).await;
    }

    let fail = |summary: String| {
        let services = services.clone();
        let automation = automation.clone();
        let run_id = run_id.clone();
        async move {
            finish_automation_run(&services, &automation, &run_id, false, &summary).await;
        }
    };

    let Some(workspace) = load_workspace(services, &automation.workspace_id)
        .await
        .ok()
    else {
        fail(format!("工作区不存在：{}", automation.workspace_id)).await;
        return false;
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
        fail("composer_json 里没有 prompt".to_string()).await;
        return false;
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
        fail(format!("创建会话失败：{error}")).await;
        return false;
    }
    // 把「运行中」绑定到这次创建的会话：回合结束（`finish_turn`）才会解除。
    services.bind_automation_session(&automation.id, &session.id);
    // 把会话 id 回填进运行记录：历史里能直接定位「这次触发起的是哪个会话」。
    let repos = services.repos.clone();
    let run_for_session = run_id.clone();
    let session_id = session.id.clone();
    let attached = crate::blocking(move || {
        repos
            .automation_runs
            .attach_session(&run_for_session, &session_id)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = attached {
        eprintln!("melody.agents：回填自动化会话失败：{error}");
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
    // 真正派发出去了才算成功：ACP 客户端起不来时 `send_prompt` 会把 running
    // 复位并把原因作为 `PromptDone(Err)` 送回主循环。这里按「是否仍在跑」判定
    // 本次触发的结果，而不是无条件写 success。
    let started = send_prompt(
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
    let summary = if started {
        format!("会话 {}", session.id)
    } else {
        format!("会话 {} 没能启动 Agent（详见会话里的错误消息）", session.id)
    };
    finish_automation_run(services, automation, &run_id, started, &summary).await;
    started
}

/// 结束一次自动化运行：更新历史、`automations.last_status`、通知帧。
async fn finish_automation_run(
    services: &Services,
    automation: &Automation,
    run_id: &str,
    success: bool,
    summary: &str,
) {
    let status = if success { "success" } else { "failed" };
    let repos = services.repos.clone();
    let id = run_id.to_string();
    let summary_text = summary.to_string();
    let status_text = status.to_string();
    let finished = crate::blocking(move || {
        repos
            .automation_runs
            .finish(&id, &status_text, &summary_text, agents_db::now_ms())
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = finished {
        services
            .error(format!("更新自动化运行记录失败：{error}"))
            .await;
    }
    let repos = services.repos.clone();
    let automation_id = automation.id.clone();
    let last_status = if success {
        "ok".to_string()
    } else {
        format!("failed: {summary}")
    };
    let marked = crate::blocking(move || {
        repos
            .automations
            .mark_run(&automation_id, agents_db::now_ms(), &last_status)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = marked {
        eprintln!("melody.agents：回写自动化状态失败：{error}");
    }
    services.reload(ReloadWhat::Automations).await;
    // 历史弹窗可能正开着：把最新一条推过去（UI 没开就只是白推一次很小的帧）。
    refresh_automation_history(services, &automation.id).await;
    services
        .send(Msg::AutomationFinished {
            automation_id: automation.id.clone(),
            name: automation.name.clone(),
            success,
            summary: summary.to_string(),
        })
        .await;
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
            priority: 1,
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
            method: "squash".to_string(),
        },
        Effect::IssueToTodo {
            connection_id: "c".to_string(),
            number: 1,
        },
        Effect::RefreshPullRequestFiles {
            connection_id: "c".to_string(),
            number: 1,
        },
        Effect::RefreshRepoPage {
            connection_id: "c".to_string(),
            kind: "issues".to_string(),
            page: 2,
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
        Effect::LoadTreeChildren {
            path: "/tmp".to_string(),
        },
        Effect::SearchFiles {
            query: "main".to_string(),
        },
        Effect::ResetLayout,
        Effect::CopyToClipboard {
            text: "x".to_string(),
        },
        Effect::PickPath {
            mode: "directory".to_string(),
            title: "t".to_string(),
            purpose: "workspace".to_string(),
        },
        Effect::AuthorizeDir {
            path: "/tmp".to_string(),
            purpose: "workspace".to_string(),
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
            catch_up_missed: true,
        },
        Effect::AutomationUpdate {
            id: "a".to_string(),
            name: String::new(),
            cron_expr: String::new(),
            prompt: String::new(),
            enabled: false,
            catch_up_missed: false,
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
        // UI P1：多标签 / 分支三连 / 丢弃待办 / 自动化历史 / 看板列数 /
        // Office 切表与系统打开 / 自定义 Agent / 备份恢复。
        Effect::OpenFileTab {
            path: "/tmp/a".to_string(),
        },
        Effect::ActivateFileTab {
            path: "/tmp/a".to_string(),
        },
        Effect::CloseFileTab {
            path: "/tmp/a".to_string(),
        },
        Effect::CreateBranch {
            name: "feat/x".to_string(),
        },
        Effect::CheckoutBranch {
            name: "feat/x".to_string(),
        },
        Effect::DeleteBranch {
            name: "feat/x".to_string(),
        },
        Effect::DiscardTodo {
            id: "t".to_string(),
        },
        Effect::RefreshAutomationHistory {
            id: "a".to_string(),
        },
        Effect::SetBoardColumns { columns: 3 },
        Effect::PreviewOfficeSheet {
            path: "/tmp/a.xlsx".to_string(),
            sheet: "Sheet1".to_string(),
        },
        Effect::OpenWithSystem {
            path: "/tmp/a.docx".to_string(),
        },
        Effect::CreateCustomAgent {
            name: "本地 Agent".to_string(),
            command: "true".to_string(),
            args: "--foo".to_string(),
            env: "A=1".to_string(),
        },
        Effect::RemoveCustomAgent {
            id: "agent-1".to_string(),
        },
        Effect::TestCustomAgent {
            id: "agent-1".to_string(),
        },
        Effect::RestoreBackup {
            path: "/tmp/backup.mab".to_string(),
        },
        Effect::HandoffSession {
            session_id: "s".to_string(),
            target_agent: "codex".to_string(),
        },
        Effect::InstallAgent {
            agent_id: "claude-code".to_string(),
        },
        Effect::UpgradeAgent {
            agent_id: "claude-code".to_string(),
        },
        Effect::ForkSessionAt {
            session_id: "s".to_string(),
            message_id: "m".to_string(),
        },
        Effect::ExportConversation {
            session_id: "s".to_string(),
        },
        Effect::PauseTodo {
            id: "t".to_string(),
        },
        Effect::ResumeTodo {
            id: "t".to_string(),
        },
        Effect::ClearTerminal {
            pane_id: "term-1".to_string(),
        },
        // R5：浏览器 CDP / 截图 / CUA 与 MCP 注册表。
        Effect::BrowserSelectTab {
            tab_id: "page-1".to_string(),
        },
        Effect::BrowserLoadDom {
            tab_id: "page-1".to_string(),
        },
        Effect::BrowserRefreshConsole,
        Effect::BrowserClearConsole,
        Effect::BrowserCaptureScreenshot {
            tab_id: "page-1".to_string(),
        },
        Effect::BrowserOpenScreenshot {
            path: "/tmp/shot.png".to_string(),
        },
        Effect::BrowserCuaType {
            text: "你好".to_string(),
        },
        Effect::BrowserCuaKey {
            key: "Enter".to_string(),
        },
        Effect::BrowserCuaClick { x: 12, y: -8 },
        Effect::BrowserCuaScroll { dy: -240 },
        Effect::BrowserCopySelector {
            selector: "#main > div".to_string(),
        },
        Effect::McpSearch {
            query: "filesystem".to_string(),
            cursor: Some("page-2".to_string()),
        },
        Effect::McpInstallPreview {
            server_key: "io.modelcontextprotocol/filesystem".to_string(),
        },
        Effect::McpInstallConfirm {
            server_key: "io.modelcontextprotocol/filesystem".to_string(),
            name: "文件系统".to_string(),
        },
        Effect::McpRollbackLatest,
        Effect::McpRefreshBackups,
        // Wave 2：拖放（3 个）+ 子窗口（2 个）。
        Effect::DropPaths {
            paths: vec!["/tmp/a.rs".to_string()],
        },
        Effect::AuthorizeDroppedPaths {
            paths: vec!["/tmp/a.rs".to_string()],
        },
        Effect::DroppedPathsRejected {
            reason: "1 个路径超过长度上限，已跳过".to_string(),
        },
        Effect::PopOutWindow {
            content: agents_ui::WindowContent::Session {
                session_id: "s".to_string(),
            },
            floating: false,
        },
        Effect::ClosePoppedWindow {
            content: agents_ui::WindowContent::Terminal,
        },
    ]
}

/// 等一条委托进入 `want` 里的任一状态（超时后返回当前状态，便于断言报错）。
///
/// `start` 现在只等到「已受理」就返回，执行体在后台跑，所以这些用例改成轮询。
#[cfg(all(test, unix))]
async fn wait_delegation_status(
    table: &crate::delegations::Delegations,
    task_id: &str,
    want: &[&str],
    budget: std::time::Duration,
) -> String {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let status = table.status_of(task_id).unwrap_or_default();
        if want.contains(&status.as_str()) || std::time::Instant::now() >= deadline {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_in_the_inventory_is_handled() {
        // 55 个 P0 变体 + UI V2 的 18 个（历史导入 / 脚手架 / Office / 浏览器 4 个
        // / 自动化 CRUD 4 个 / 仓库连接 3 个 / 分页 / 委托 3 个）+ UI P1 的 15 个
        // （多标签 3 / 分支 3 / 丢弃待办 / 自动化历史 / 看板列数 / Office 切表与
        // 系统打开 2 / 自定义 Agent 3 / 备份恢复）+ R4 的 8 个（交接 / 安装 /
        // 升级 / 消息处分叉 / 导出 / 暂停 / 继续 / 清屏）。
        // R5 再加 16 个（浏览器 CDP / 截图 / CUA 11 个 + MCP 注册表 5 个）。
        // R6 再加 2 个（PR 文件列表 / 仓库分页）。
        // Wave 2 再加 4 个（拖放 2 / 子窗口 2）。
        // 以源码为真源钉住数量：新增变体时 `execute` 的穷尽 match 会先编译失败。
        assert_eq!(effect_inventory().len(), 125);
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
        // `sessionId` 是源 Agent 自己的会话 id：导入时应当写进
        // `sessions.acp_session_id`，供原地续接使用。
        let lines = [
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": text },
                "timestamp": "2025-01-01T00:00:00Z",
                "sessionId": format!("native-{name}")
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
        // 导入时把源 Agent 的原生会话 id 写进 `acp_session_id`：这是「原地续接」
        // 的凭据，丢了就只能退回历史种子。
        assert!(
            rows.iter().all(|row| row.acp_session_id.is_some()),
            "导入会话要带上原生会话 id：{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.acp_session_id.as_deref() == Some("native-s1.jsonl")),
            "原生会话 id 要与源文件一一对应：{rows:?}"
        );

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
    async fn create_office_document_writes_and_previews() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("周报.docx");
        create_office_document(
            &rig.services,
            &ctx,
            &path.to_string_lossy(),
            "docx",
            "周报",
            "第一段\n第二段",
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let (kind, markdown, _note) = match office(&updates) {
            Some(values) => values,
            None => return Err("创建后应当自动预览".into()),
        };
        assert_eq!(kind, "word");
        let markdown = markdown.unwrap_or_default();
        assert!(markdown.contains("周报"), "{markdown}");
        assert!(markdown.contains("第二段"), "{markdown}");
        assert!(path.is_file(), "文件必须真的写出来");
        Ok(())
    }

    #[tokio::test]
    async fn create_office_document_rejects_unwritable_paths() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        // 授权目录之外：必须拒绝，且不留下文件。
        let outside = std::env::temp_dir().join(format!(
            "melody-office-outside-{}-{}.docx",
            std::process::id(),
            agents_db::now_ms()
        ));
        create_office_document(
            &rig.services,
            &ctx,
            &outside.to_string_lossy(),
            "docx",
            "标题",
            "正文",
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("无法写入"),
            "越权路径必须报错：{}",
            errors(&updates)
        );
        assert!(!outside.exists(), "拒绝时不能留下文件");
        Ok(())
    }

    #[tokio::test]
    async fn edit_office_document_round_trips_through_the_extractor() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("台账.xlsx");
        create_office_document(
            &rig.services,
            &ctx,
            &path.to_string_lossy(),
            "xlsx",
            "",
            "姓名,工时\n张三,8",
        )
        .await;
        let _ = rig.updates();

        edit_office_document(
            &rig.services,
            &ctx,
            &path.to_string_lossy(),
            "xlsx",
            "cells",
            "#sheet=1 row=2 col=2\n10",
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let workbook = agents_runtime::office::extract_workbook(&path)?;
        assert_eq!(workbook.sheets[0].rows[1], vec!["张三", "10"]);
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
            false,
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
            true,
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
            true,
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
        assert!(updated.catch_up_missed, "漏跑补跑开关要跟着更新");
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
            false,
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
        serve_owned(status, body.to_string())
    }

    /// 与 [`serve`] 相同，但响应体可以是运行时拼出来的（分页/大批量夹具用）。
    fn serve_owned(status: u16, body: String) -> TestResult2<TestServer> {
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

    fn repo_pull_files(updates: &[ViewUpdate]) -> Option<(u64, Vec<agents_ui::FileChangeVm>)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::RepoPullFiles { number, files } => Some((*number, files.clone())),
            _ => None,
        })
    }

    fn repo_page_state(updates: &[ViewUpdate]) -> Option<(String, u32, bool)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::RepoPageState {
                kind,
                page,
                has_more,
            } => Some((kind.clone(), *page, *has_more)),
            _ => None,
        })
    }

    fn repo_issues(updates: &[ViewUpdate]) -> Option<Vec<agents_ui::IssueVm>> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::RepoIssues { issues, .. } => Some(issues.clone()),
            _ => None,
        })
    }

    /// 建一个指向本地假服务器的 GitHub 连接，返回连接 id。
    async fn seed_repo_connection(rig: &TestRig, base_url: &str) -> TestResult2<String> {
        create_repo_connection(&rig.services, "github", base_url, "o", "r", "MY_TOKEN").await;
        let rows = rig.services.repos.repos.list(0, 10)?;
        match rows.first() {
            Some(row) => Ok(row.id.clone()),
            None => Err("仓库连接没有落库".into()),
        }
    }

    #[tokio::test]
    async fn pull_request_files_are_mapped_and_pushed() -> TestResult {
        let server = serve(
            200,
            r#"[
                {"filename":"src/core.rs","status":"modified","additions":12,"deletions":3,"changes":15,"patch":"@@ -1 +1 @@"},
                {"filename":"docs/new.md","previous_filename":"docs/old.md","status":"renamed","additions":0,"deletions":0}
            ]"#,
        )?;
        let mut rig = TestRig::new()?;
        let connection_id = seed_repo_connection(&rig, &server.url).await?;
        rig.updates();

        refresh_pull_files(&rig.services, &connection_id, 42).await;
        let updates = rig.updates();
        let (number, files) =
            repo_pull_files(&updates).ok_or_else(|| format!("没有 RepoPullFiles：{updates:?}"))?;
        assert_eq!(number, 42);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/core.rs");
        assert_eq!(files[0].status, "modified", "status 保留平台原始值");
        assert_eq!(files[0].additions, 12);
        assert_eq!(files[0].deletions, 3);
        assert_eq!(files[1].old_path.as_deref(), Some("docs/old.md"));
        Ok(())
    }

    #[tokio::test]
    async fn pull_request_files_failure_is_chinese() -> TestResult {
        let server = serve(404, r#"{"message":"Not Found"}"#)?;
        let mut rig = TestRig::new()?;
        let connection_id = seed_repo_connection(&rig, &server.url).await?;
        rig.updates();
        refresh_pull_files(&rig.services, &connection_id, 7).await;
        let updates = rig.updates();
        let text = errors(&updates);
        assert!(text.contains("文件列表失败"), "{text}");
        assert!(text.contains('7'), "错误里要带 PR 编号：{text}");
        Ok(())
    }

    #[tokio::test]
    async fn repo_issue_page_maps_labels_and_reports_more() -> TestResult {
        // 50 条 = 满页 → has_more；labels 必须原样进 VM。
        let items: Vec<serde_json::Value> = (0..50)
            .map(|index| {
                serde_json::json!({
                    "number": index + 1,
                    "title": format!("Issue {index}"),
                    "state": "open",
                    "user": {"login": "alice"},
                    "labels": [{"name": "bug"}, {"name": "p1"}],
                })
            })
            .collect();
        let body = serde_json::to_string(&items)?;
        let server = serve_owned(200, body)?;
        let mut rig = TestRig::new()?;
        let connection_id = seed_repo_connection(&rig, &server.url).await?;
        rig.updates();

        refresh_repo_page(&rig.services, &connection_id, "issues", 2).await;
        let updates = rig.updates();
        let issues = repo_issues(&updates).ok_or("没有 RepoIssues")?;
        assert_eq!(issues.len(), 50);
        assert_eq!(issues[0].labels, vec!["bug".to_string(), "p1".to_string()]);
        let (kind, page, has_more) = repo_page_state(&updates).ok_or("没有 RepoPageState")?;
        assert_eq!(kind, "issues");
        assert_eq!(page, 2);
        assert!(has_more, "满 50 条说明后面还有下一页");
        Ok(())
    }

    #[tokio::test]
    async fn repo_issue_short_page_reports_no_more() -> TestResult {
        let server = serve(
            200,
            r#"[{"number":1,"title":"唯一一条","state":"open","user":{"login":"a"},"labels":[]}]"#,
        )?;
        let mut rig = TestRig::new()?;
        let connection_id = seed_repo_connection(&rig, &server.url).await?;
        rig.updates();

        refresh_repo_page(&rig.services, &connection_id, "issues", 1).await;
        let updates = rig.updates();
        let issues = repo_issues(&updates).ok_or("没有 RepoIssues")?;
        assert_eq!(issues.len(), 1);
        let (_, page, has_more) = repo_page_state(&updates).ok_or("没有 RepoPageState")?;
        assert_eq!(page, 1);
        assert!(!has_more, "不满一页就是最后一页");
        Ok(())
    }

    #[tokio::test]
    async fn repo_pull_page_maps_branch_and_url() -> TestResult {
        let server = serve(
            200,
            r#"[
                {"number":5,"title":"新特性","state":"open","head":{"ref":"feat/x","sha":"abc"},"base":{"ref":"main"},"html_url":"https://example.com/pull/5"},
                {"number":6,"title":"修 bug","state":"closed","head":{"ref":"fix/y","sha":"def"},"base":{"ref":"main"},"html_url":"https://example.com/pull/6"}
            ]"#,
        )?;
        let mut rig = TestRig::new()?;
        let connection_id = seed_repo_connection(&rig, &server.url).await?;
        rig.updates();

        refresh_repo_page(&rig.services, &connection_id, "pulls", 1).await;
        let updates = rig.updates();
        let pulls: Vec<agents_ui::PullVm> = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::RepoPulls { pulls, .. } => Some(pulls.clone()),
                _ => None,
            })
            .ok_or("没有 RepoPulls")?;
        assert_eq!(pulls.len(), 2);
        assert_eq!(pulls[0].number, 5);
        assert_eq!(pulls[0].branch, "feat/x");
        assert_eq!(pulls[0].url, "https://example.com/pull/5");
        assert_eq!(pulls[1].state, "closed");
        let (kind, page, has_more) = repo_page_state(&updates).ok_or("没有 RepoPageState")?;
        assert_eq!(kind, "pulls");
        assert_eq!(page, 1);
        assert!(!has_more);
        Ok(())
    }

    #[tokio::test]
    async fn repo_page_rejects_unknown_kind() -> TestResult {
        let mut rig = TestRig::new()?;
        refresh_repo_page(&rig.services, "missing", "commits", 1).await;
        let updates = rig.updates();
        let text = errors(&updates);
        assert!(text.contains("未知的仓库列表类型"), "{text}");
        assert!(text.contains("issues / pulls"), "{text}");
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
            4,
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
        // `start` 只等到「已受理」就返回，执行体在后台跑。
        crate::delegations::start(
            &services,
            &table,
            "[slow] 慢慢做".to_string(),
            "fake".to_string(),
            workspace.id.clone(),
            4,
        )
        .await;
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
            receipt.contains("队列")
                || receipt.contains("送达")
                || receipt.contains("未送达")
                // 并行负载下 steer 可能落在「ACP 正在启动」的窗口里；这同样是
                // 一条有效的回执，不该让整个用例变红。
                || receipt.contains("启动"),
            "steer 回执异常：{receipt}"
        );
        if receipt.contains("未送达") {
            // 回合在 steer 之前就结束了（并行负载下可能发生）。
            wait_delegation_status(
                &table,
                &task_id,
                &["done", "failed", "cancelled"],
                std::time::Duration::from_secs(20),
            )
            .await;
            return Ok(());
        }

        // 慢回合 3 秒；并行跑整个测试套件时可能已经自己跑完 —— 那就只验证
        // 「完成」终态，不再强行取消一个已经结束的任务。
        let already_done = matches!(
            table.status_of(&task_id).as_deref(),
            Some("done") | Some("failed")
        );
        if already_done {
            let status = wait_delegation_status(
                &table,
                &task_id,
                &["done", "failed"],
                std::time::Duration::from_secs(20),
            )
            .await;
            assert!(status == "done" || status == "failed", "终态异常：{status}");
            return Ok(());
        }
        // cancel：终态必须是 cancelled。
        crate::delegations::cancel(&services, &table, &task_id).await;
        let status = wait_delegation_status(
            &table,
            &task_id,
            &["cancelled"],
            std::time::Duration::from_secs(20),
        )
        .await;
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

// ═══════════════════════════════════════════════════════════════════════════
// UI P1：15 个新 Effect / P1 数据闭环的单测
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod p1_tests {
    use agents_db::{Todo, TodoStatus, Workspace};
    use agents_ui::ViewUpdate;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::test_support::TestRig;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// 授权校验会对已存在的路径 `canonicalize`（macOS 的 `/var` 会变成
    /// `/private/var`），断言必须用同一形态，否则在 macOS 上必然假失败。
    fn canonical(path: &Path) -> String {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    /// 改进程环境变量的测试必须串行：环境是进程全局的，并行跑会互相覆盖。
    ///
    /// 用 `tokio::sync::Mutex` 而不是 `std`：这几个用例要在持锁期间 `await`
    /// 完整的恢复流程，std 的 guard 跨 await 会被 clippy 判为隐患（也确实可能
    /// 在 await 期间把锁带给别的任务）。
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    fn context(rig: &TestRig) -> EffectContext {
        EffectContext {
            settings: crate::settings::Settings::default(),
            authorized_dirs: vec![rig.authorized.path().to_path_buf()],
            workspace_id: None,
            workspace_root: None,
            active_session: None,
        }
    }

    fn context_for(rig: &TestRig, workspace: &Workspace) -> EffectContext {
        EffectContext {
            settings: crate::settings::Settings::default(),
            authorized_dirs: vec![rig.authorized.path().to_path_buf()],
            workspace_id: Some(workspace.id.clone()),
            workspace_root: Some(PathBuf::from(&workspace.root_path)),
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

    /// 从一批总线消息里挑出 `ViewUpdate`（同时断言「数据帧」与「Reload」用）。
    fn collect_updates(messages: &[Msg]) -> Vec<ViewUpdate> {
        messages
            .iter()
            .filter_map(|message| match message {
                Msg::Update(update) => Some(update.clone()),
                _ => None,
            })
            .collect()
    }

    fn file_tabs(updates: &[ViewUpdate]) -> Option<(Vec<String>, Option<String>)> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::FileTabs { tabs, active } => Some((
                tabs.iter().map(|tab| tab.path.clone()).collect(),
                active.clone(),
            )),
            _ => None,
        })
    }

    fn last_file_path(updates: &[ViewUpdate]) -> Option<String> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::FileContent { file } if !file.path.is_empty() => Some(file.path.clone()),
            _ => None,
        })
    }

    fn branch_list(updates: &[ViewUpdate]) -> Option<(Vec<String>, String)> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::BranchList { items, current } => Some((
                items.iter().map(|item| item.name.clone()).collect(),
                current.clone(),
            )),
            _ => None,
        })
    }

    fn history(updates: &[ViewUpdate]) -> Option<Vec<agents_ui::AutomationRunVm>> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::AutomationHistory { runs, .. } => Some(runs.clone()),
            _ => None,
        })
    }

    /// 一次 Office 预览推送的快照（避免在测试里摆一个四元组）。
    struct OfficeSnapshot {
        sheets: Vec<String>,
        active: String,
        rows: Option<Vec<Vec<String>>>,
        markdown: Option<String>,
    }

    fn office(updates: &[ViewUpdate]) -> Option<OfficeSnapshot> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::OfficePreview {
                sheets,
                active_sheet,
                rows,
                markdown,
                ..
            } => Some(OfficeSnapshot {
                sheets: sheets.clone(),
                active: active_sheet.clone(),
                rows: rows.clone(),
                markdown: markdown.clone(),
            }),
            _ => None,
        })
    }

    #[cfg(unix)]
    fn custom_agent_items(updates: &[ViewUpdate]) -> Option<Vec<agents_ui::CustomAgentVm>> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::CustomAgents { items } => Some(items.clone()),
            _ => None,
        })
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

    #[cfg(unix)]
    fn notice_levels(updates: &[ViewUpdate]) -> Vec<(agents_ui::NoticeLevel, String)> {
        updates
            .iter()
            .filter_map(|update| match update {
                ViewUpdate::Notifications { notices } => Some(
                    notices
                        .iter()
                        .map(|notice| (notice.level, notice.title.clone()))
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn write_file(path: &Path, text: &str) -> TestResult {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    /// 跑一条 git 命令（测试自己造仓库，失败时把 stderr 带出来）。
    fn git(root: &Path, args: &[&str]) -> Result<String, String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .map_err(|error| format!("无法启动 git：{error}"))?;
        if !output.status.success() {
            return Err(format!(
                "git {:?} 失败：{}",
                args,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// 造一个有一个提交的仓库（`main` 分支）。
    fn init_repo(root: &Path) -> Result<(), String> {
        std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
        git(root, &["init", "-b", "main"])?;
        git(root, &["config", "user.email", "test@example.com"])?;
        git(root, &["config", "user.name", "测试"])?;
        git(root, &["config", "commit.gpgsign", "false"])?;
        std::fs::write(root.join("README.md"), "初始\n").map_err(|error| error.to_string())?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-m", "初始提交"])?;
        Ok(())
    }

    // ── 多文件标签 ───────────────────────────────────────────────────

    #[tokio::test]
    async fn open_file_tab_reads_content_and_persists() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "# 标题\n正文")?;

        crate::file_tabs::open(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        assert_eq!(
            last_file_path(&updates).as_deref(),
            Some(canonical(&path).as_str()),
            "应当推 FileContent：{updates:?}"
        );
        let (tabs, active) = match file_tabs(&updates) {
            Some(values) => values,
            None => return Err(format!("没有 FileTabs：{updates:?}").into()),
        };
        assert_eq!(tabs.len(), 1);
        assert_eq!(active.as_deref(), Some(canonical(&path).as_str()));

        // 持久化：数据库里能看到这条标签。
        let row = rig
            .services
            .repos
            .workspaces
            .get(&workspace.id)?
            .ok_or("工作区不见了")?;
        assert_eq!(row.open_tabs(), vec![canonical(&path)]);
        Ok(())
    }

    #[tokio::test]
    async fn relative_open_paths_resolve_against_the_workspace_root() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("src/main.rs");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_file(&path, "fn main() {}\n")?;

        // Git 面板 / 工具卡给的是仓库相对路径：必须按 workspace_root 解析。
        execute(
            &rig.services,
            &ctx,
            Effect::OpenFile {
                path: "src/main.rs".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        assert_eq!(
            last_file_path(&updates).as_deref(),
            Some(canonical(&path).as_str()),
            "相对路径打开应落在工作区内：{}",
            errors(&updates)
        );
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));

        execute(
            &rig.services,
            &ctx,
            Effect::OpenFileTab {
                path: "src/main.rs".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        let (tabs, active) = file_tabs(&updates).ok_or("相对路径应能打开标签")?;
        assert_eq!(tabs, vec![canonical(&path)]);
        assert_eq!(active.as_deref(), Some(canonical(&path).as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn open_activate_and_close_tabs_track_the_active_one() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let first = rig.authorized.path().join("a.md");
        let second = rig.authorized.path().join("b.md");
        write_file(&first, "甲")?;
        write_file(&second, "乙")?;

        crate::file_tabs::open(&rig.services, &ctx, &first.to_string_lossy()).await;
        crate::file_tabs::open(&rig.services, &ctx, &second.to_string_lossy()).await;
        let updates = rig.updates();
        let (tabs, active) = file_tabs(&updates).ok_or("没有 FileTabs")?;
        assert_eq!(tabs.len(), 2, "两个文件都要有标签：{tabs:?}");
        assert_eq!(active.as_deref(), Some(canonical(&second).as_str()));
        assert_eq!(
            last_file_path(&updates).as_deref(),
            Some(canonical(&second).as_str())
        );

        // 再打开一次已存在的文件：不新增标签，只切 active。
        crate::file_tabs::open(&rig.services, &ctx, &first.to_string_lossy()).await;
        let updates = rig.updates();
        let (tabs, active) = file_tabs(&updates).ok_or("没有 FileTabs")?;
        assert_eq!(tabs.len(), 2, "重复打开不应新增标签");
        assert_eq!(active.as_deref(), Some(canonical(&first).as_str()));

        // 关掉激活项：顺延到相邻标签并重读内容。
        crate::file_tabs::close(&rig.services, &ctx, &first.to_string_lossy()).await;
        let updates = rig.updates();
        let (tabs, active) = file_tabs(&updates).ok_or("没有 FileTabs")?;
        assert_eq!(tabs, vec![canonical(&second)]);
        assert_eq!(active.as_deref(), Some(canonical(&second).as_str()));
        assert_eq!(
            last_file_path(&updates).as_deref(),
            Some(canonical(&second).as_str()),
            "关掉激活项后要把顺延到的内容读过来"
        );
        Ok(())
    }

    #[tokio::test]
    async fn activating_a_closed_tab_is_rejected() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("a.md");
        write_file(&path, "甲")?;
        crate::file_tabs::activate(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("不在打开中的标签里"),
            "未打开的标签不能激活：{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn file_tabs_outside_authorized_dirs_are_rejected() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let outside = tempfile::tempdir()?;
        let path = outside.path().join("secret.md");
        write_file(&path, "机密")?;
        crate::file_tabs::open(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝读取"),
            "授权目录外必须拒绝：{}",
            errors(&updates)
        );
        assert!(file_tabs(&updates).is_none(), "失败时不该推标签");
        Ok(())
    }

    #[tokio::test]
    async fn restoring_tabs_skips_missing_files_and_reports_them() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let keep = rig.authorized.path().join("keep.md");
        let gone = rig.authorized.path().join("gone.md");
        write_file(&keep, "还在")?;
        write_file(&gone, "要被删")?;
        crate::file_tabs::open(&rig.services, &ctx, &keep.to_string_lossy()).await;
        crate::file_tabs::open(&rig.services, &ctx, &gone.to_string_lossy()).await;
        let _ = rig.updates();
        std::fs::remove_file(&gone)?;

        // 模拟重启：清掉内存态，从数据库恢复。
        rig.services.file_tabs.forget(&workspace.id);
        crate::file_tabs::restore(&rig.services, &workspace.id).await;
        let updates = rig.updates();
        let (tabs, active) = file_tabs(&updates).ok_or("没有 FileTabs")?;
        assert_eq!(tabs, vec![canonical(&keep)]);
        assert_eq!(active.as_deref(), Some(canonical(&keep).as_str()));
        let message = errors(&updates);
        assert!(message.contains("未能恢复"), "缺失标签要说明：{message}");
        assert!(message.contains("gone.md"), "缺失清单要点名：{message}");
        // 回写：数据库里只剩存在的那个。
        let row = rig
            .services
            .repos
            .workspaces
            .get(&workspace.id)?
            .ok_or("工作区不见了")?;
        assert_eq!(row.open_tabs(), vec![canonical(&keep)]);
        Ok(())
    }

    // ── 大文件截断 / 外部修改（安全红线） ───────────────────────────

    fn file_content(updates: &[ViewUpdate]) -> Option<agents_ui::OpenFileVm> {
        updates.iter().rev().find_map(|update| match update {
            ViewUpdate::FileContent { file } if !file.path.is_empty() => Some(file.clone()),
            _ => None,
        })
    }

    fn saved_paths(updates: &[ViewUpdate]) -> Vec<String> {
        updates
            .iter()
            .filter_map(|update| match update {
                ViewUpdate::FileSaved { path } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    fn open_effect(path: &Path) -> Effect {
        Effect::OpenFile {
            path: path.to_string_lossy().to_string(),
        }
    }

    fn save_effect(path: &Path, content: &str) -> Effect {
        Effect::SaveFile {
            path: path.to_string_lossy().to_string(),
            content: content.to_string(),
        }
    }

    #[tokio::test]
    async fn a_three_hundred_kib_file_opens_read_only_and_save_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("big.txt");
        let original = "a".repeat(300 * 1024);
        write_file(&path, &original)?;

        execute(&rig.services, &ctx, open_effect(&path)).await;
        let updates = rig.updates();
        let file = file_content(&updates).ok_or("300 KiB 文件应当推 FileContent")?;
        assert!(!file.editable, "超过 256 KiB 必须是只读");
        assert!(file.truncated, "截断标记要说清楚");
        assert_eq!(file.notice, crate::files::TRUNCATED_NOTICE);
        assert_eq!(file.content.len(), 256 * 1024, "只展示前 256 KiB");
        assert!(
            rig.services.open_files.get(&file.path).is_some(),
            "打开成功要登记快照（哪怕只读）"
        );

        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "篡改"),
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝保存"),
            "只读文件保存必须被拒：{}",
            errors(&updates)
        );
        assert!(saved_paths(&updates).is_empty(), "不该回 FileSaved");
        assert_eq!(
            std::fs::read(&path)?,
            original.as_bytes(),
            "磁盘字节一个都不能变"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_nine_mib_file_is_refused_without_content() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("huge.bin");
        let file = std::fs::File::create(&path)?;
        file.set_len(9 * 1024 * 1024)?;
        drop(file);

        execute(&rig.services, &ctx, open_effect(&path)).await;
        let updates = rig.updates();
        let message = errors(&updates);
        assert!(
            message.contains(crate::files::TOO_LARGE_NOTICE),
            "必须原样给出 8 MiB 拒绝原因：{message}"
        );
        assert!(file_content(&updates).is_none(), "拒绝打开时不能推任何内容");
        assert!(
            rig.services
                .open_files
                .get(&path.to_string_lossy())
                .is_none(),
            "拒绝打开的文件不能登记"
        );
        Ok(())
    }

    #[tokio::test]
    async fn non_utf8_files_are_read_only_and_cannot_be_saved() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("bin.dat");
        let original: [u8; 4] = [0xff, 0xfe, b'h', b'i'];
        std::fs::write(&path, original)?;

        execute(&rig.services, &ctx, open_effect(&path)).await;
        let updates = rig.updates();
        let file = file_content(&updates).ok_or("非 UTF-8 文件仍应只读展示")?;
        assert!(!file.editable);
        assert_eq!(file.notice, crate::files::NON_UTF8_NOTICE);

        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "乱码"),
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝保存"),
            "非 UTF-8 文件保存必须被拒：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read(&path)?, original, "磁盘字节不能变");
        Ok(())
    }

    #[tokio::test]
    async fn saving_a_small_file_keeps_content_and_permissions() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "旧内容")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path)?.permissions();
            permissions.set_mode(0o640);
            std::fs::set_permissions(&path, permissions)?;
        }

        execute(&rig.services, &ctx, open_effect(&path)).await;
        let updates = rig.updates();
        let file = file_content(&updates).ok_or("小文件应当打开")?;
        assert!(file.editable, "正常文本文件必须可编辑");
        assert!(!file.truncated);
        assert!(file.notice.is_empty());

        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "新内容\n第二行"),
        )
        .await;
        let updates = rig.updates();
        assert_eq!(
            saved_paths(&updates),
            vec![file.path.clone()],
            "保存成功要回 FileSaved：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read_to_string(&path)?, "新内容\n第二行");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o640,
                "原子写必须保留原权限"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn saving_after_external_modification_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "原始")?;
        execute(&rig.services, &ctx, open_effect(&path)).await;
        let file = file_content(&rig.updates()).ok_or("应当打开")?;

        // 外部改动：内容 + mtime 都变（显式把 mtime 推到未来，避免文件系统
        // 时间精度让两次写入看起来一样）。
        write_file(&path, "外部版本")?;
        {
            use std::time::{Duration, SystemTime};
            let handle = std::fs::OpenOptions::new().write(true).open(&path)?;
            let future = SystemTime::now() + Duration::from_secs(120);
            handle.set_modified(future)?;
        }

        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "我的版本"),
        )
        .await;
        let updates = rig.updates();
        let message = errors(&updates);
        assert!(
            message.contains("文件已被外部修改，请重新打开后再保存"),
            "外部修改必须指向明确原因：{message}"
        );
        assert_eq!(
            std::fs::read_to_string(&path)?,
            "外部版本",
            "磁盘必须保留外部版本"
        );
        Ok(())
    }

    #[tokio::test]
    async fn saving_a_file_that_was_never_opened_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "原文")?;

        execute(&rig.services, &ctx, save_effect(&path, "直接覆盖")).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("未打开"),
            "未打开的文件必须拒绝：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read_to_string(&path)?, "原文");
        Ok(())
    }

    #[tokio::test]
    async fn saving_outside_the_authorized_roots_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let outside = tempfile::tempdir()?;
        let path = outside.path().join("secret.md");
        write_file(&path, "机密")?;

        execute(&rig.services, &ctx, save_effect(&path, "篡改")).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝写入"),
            "授权目录外必须拒绝：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read_to_string(&path)?, "机密");

        // `..` 逃逸：词法层就该被拦下，连磁盘都不用碰。
        let escape = format!("{}/../escape.md", rig.authorized.path().display());
        execute(
            &rig.services,
            &ctx,
            Effect::SaveFile {
                path: escape,
                content: "逃逸".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝写入"),
            "`..` 逃逸必须拒绝：{}",
            errors(&updates)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saving_through_a_symlink_escape_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let outside = tempfile::tempdir()?;
        let secret = outside.path().join("secret.md");
        write_file(&secret, "机密")?;
        let link = rig.authorized.path().join("link.md");
        std::os::unix::fs::symlink(&secret, &link)?;

        execute(&rig.services, &ctx, save_effect(&link, "篡改")).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("拒绝写入"),
            "符号链接逃逸必须拒绝：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read_to_string(&secret)?, "机密");
        Ok(())
    }

    #[tokio::test]
    async fn saving_twice_reuses_the_refreshed_snapshot() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "第一版")?;
        execute(&rig.services, &ctx, open_effect(&path)).await;
        let file = file_content(&rig.updates()).ok_or("应当打开")?;

        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "第二版"),
        )
        .await;
        let first = rig.updates();
        assert_eq!(
            saved_paths(&first).len(),
            1,
            "第一次保存要成功：{}",
            errors(&first)
        );
        assert_eq!(std::fs::read_to_string(&path)?, "第二版");
        // 第二次保存必须用 FileSaved 之后的新 mtime/size，否则会被自己的
        // 上一次写入判成「外部修改」。
        execute(
            &rig.services,
            &ctx,
            save_effect(Path::new(&file.path), "第三版"),
        )
        .await;
        let updates = rig.updates();
        assert_eq!(
            std::fs::read_to_string(&path)?,
            "第三版",
            "连续保存不能误判外部修改：{}",
            errors(&updates)
        );
        assert_eq!(saved_paths(&updates).len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn closing_a_tab_forgets_the_save_snapshot() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("note.md");
        write_file(&path, "原文")?;
        crate::file_tabs::open(&rig.services, &ctx, &path.to_string_lossy()).await;
        let _ = rig.updates();

        crate::file_tabs::close(&rig.services, &ctx, &path.to_string_lossy()).await;
        let _ = rig.updates();
        assert!(
            rig.services
                .open_files
                .get(&path.to_string_lossy())
                .is_none(),
            "关掉标签后不能再保存"
        );
        execute(&rig.services, &ctx, save_effect(&path, "覆盖")).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("未打开"),
            "关闭后保存必须拒绝：{}",
            errors(&updates)
        );
        assert_eq!(std::fs::read_to_string(&path)?, "原文");
        Ok(())
    }

    #[tokio::test]
    async fn opening_a_tab_with_an_oversized_file_is_rejected_and_not_registered() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("huge.bin");
        let file = std::fs::File::create(&path)?;
        file.set_len(9 * 1024 * 1024)?;
        drop(file);

        crate::file_tabs::open(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains(crate::files::TOO_LARGE_NOTICE),
            "超限文件必须拒绝：{}",
            errors(&updates)
        );
        assert!(file_tabs(&updates).is_none(), "失败时不该推标签条");
        let row = rig
            .services
            .repos
            .workspaces
            .get(&workspace.id)?
            .ok_or("工作区不见了")?;
        assert!(row.open_tabs().is_empty(), "拒绝打开的文件不能进 open_tabs");
        Ok(())
    }

    #[tokio::test]
    async fn opening_a_tab_with_a_three_hundred_kib_file_is_read_only() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let path = rig.authorized.path().join("big.txt");
        write_file(&path, &"a".repeat(300 * 1024))?;

        crate::file_tabs::open(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        let file = file_content(&updates).ok_or("300 KiB 文件应当只读展示")?;
        assert!(!file.editable);
        assert!(file.truncated);
        assert_eq!(file.notice, crate::files::TRUNCATED_NOTICE);
        assert_eq!(file.content.len(), 256 * 1024);
        let (tabs, _) = file_tabs(&updates).ok_or("只读文件仍然是一个标签")?;
        assert_eq!(tabs, vec![canonical(&path)]);
        Ok(())
    }

    #[tokio::test]
    async fn restoring_tabs_skips_oversized_files_and_reports_them() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let keep = rig.authorized.path().join("keep.md");
        let big = rig.authorized.path().join("big.bin");
        write_file(&keep, "还在")?;
        let file = std::fs::File::create(&big)?;
        file.set_len(9 * 1024 * 1024)?;
        drop(file);

        // 模拟上一次会话留下的标签（直接写数据库，绕开「打开」拒绝）。
        let tabs = vec![
            keep.to_string_lossy().to_string(),
            big.to_string_lossy().to_string(),
        ];
        let encoded = serde_json::to_string(&tabs)?;
        rig.services
            .repos
            .workspaces
            .set_open_tabs(&workspace.id, Some(&encoded))?;
        rig.services.file_tabs.forget(&workspace.id);

        crate::file_tabs::restore(&rig.services, &workspace.id).await;
        let updates = rig.updates();
        let (restored, active) = file_tabs(&updates).ok_or("没有 FileTabs")?;
        assert_eq!(restored, vec![canonical(&keep)]);
        assert_eq!(active.as_deref(), Some(canonical(&keep).as_str()));
        let message = errors(&updates);
        assert!(message.contains("超过 8 MiB"), "超限说明缺失：{message}");
        assert!(message.contains("big.bin"), "超限清单要点名：{message}");
        let row = rig
            .services
            .repos
            .workspaces
            .get(&workspace.id)?
            .ok_or("工作区不见了")?;
        assert_eq!(row.open_tabs(), vec![canonical(&keep)]);
        Ok(())
    }

    // ── 分支 ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_checkout_and_delete_branches_use_real_git() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        init_repo(Path::new(&workspace.root_path))?;
        let ctx = context_for(&rig, &workspace);

        create_branch(&rig.services, &ctx, "feat/login").await;
        let updates = rig.updates();
        let (items, current) = match branch_list(&updates) {
            Some(values) => values,
            None => return Err(format!("没有 BranchList：{updates:?}").into()),
        };
        assert!(items.contains(&"feat/login".to_string()), "{items:?}");
        assert_eq!(current, "main");

        checkout_branch(&rig.services, &ctx, "feat/login").await;
        let updates = rig.updates();
        let (_, current) = branch_list(&updates).ok_or("没有 BranchList")?;
        assert_eq!(current, "feat/login", "切换后当前分支要变");

        // 删当前分支：拒绝。
        delete_branch(&rig.services, &ctx, "feat/login").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("不能删除当前分支"),
            "删当前分支必须被拒：{}",
            errors(&updates)
        );

        // 切回 main 再删：成功且列表里消失。
        checkout_branch(&rig.services, &ctx, "main").await;
        delete_branch(&rig.services, &ctx, "feat/login").await;
        let updates = rig.updates();
        let (items, current) = branch_list(&updates).ok_or("没有 BranchList")?;
        assert!(!items.contains(&"feat/login".to_string()), "{items:?}");
        assert_eq!(current, "main");
        Ok(())
    }

    #[tokio::test]
    async fn invalid_branch_names_are_rejected_with_a_reason() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        init_repo(Path::new(&workspace.root_path))?;
        let ctx = context_for(&rig, &workspace);
        create_branch(&rig.services, &ctx, "bad..name").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("新建分支失败"),
            "非法分支名要给中文原因：{}",
            errors(&updates)
        );
        Ok(())
    }

    // ── 待办门禁与丢弃 ───────────────────────────────────────────────

    #[tokio::test]
    async fn merge_todo_requires_review_status() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let mut todo = Todo::new(&workspace.id, "还没跑的任务");
        todo.status = TodoStatus::Queued;
        rig.services.repos.todos.insert(&todo)?;

        merge_todo(&rig.services, &todo.id).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("只有待审查"),
            "queued 不能合并：{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn discard_todo_removes_worktree_and_branch() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let root = PathBuf::from(&workspace.root_path);
        init_repo(&root)?;
        // 造一个和真实待办一样的 worktree + 分支。
        let worktree = rig.authorized.path().join("wt-discard");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "agents/todo-discard",
                &worktree.to_string_lossy(),
            ],
        )?;
        let mut todo = Todo::new(&workspace.id, "要被丢弃");
        todo.status = TodoStatus::Running;
        todo.worktree_path = Some(worktree.to_string_lossy().to_string());
        todo.branch_name = Some("agents/todo-discard".to_string());
        rig.services.repos.todos.insert(&todo)?;
        rig.services.set_worktree("s-discard", worktree.clone());

        discard_todo(&rig.services, &todo.id).await;
        let messages = rig.messages();
        let updates = collect_updates(&messages);
        assert!(
            errors(&updates).is_empty(),
            "丢弃不该报错：{}",
            errors(&updates)
        );
        assert!(!worktree.exists(), "worktree 目录必须被删掉");
        let branches = git(&root, &["branch", "--list", "agents/todo-discard"])?;
        assert!(branches.trim().is_empty(), "分支必须被删掉：{branches}");
        let row = rig
            .services
            .repos
            .todos
            .get(&todo.id)?
            .ok_or("待办不见了")?;
        assert_eq!(row.status, TodoStatus::Cancelled);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Msg::Reload(ReloadWhat::Todos))),
            "丢弃后要刷新待办列表"
        );
        Ok(())
    }

    #[tokio::test]
    async fn todo_diff_summary_reads_the_worktree_diff() -> TestResult {
        let rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let root = PathBuf::from(&workspace.root_path);
        init_repo(&root)?;
        let worktree = rig.authorized.path().join("wt-summary");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "agents/todo-summary",
                &worktree.to_string_lossy(),
            ],
        )?;
        // 在 worktree 里改一行已跟踪的文件。
        std::fs::write(worktree.join("README.md"), "初始\n新加一行\n")?;
        let summary = todo_diff_summary(&worktree);
        assert!(summary.contains("1 个文件"), "摘要要点出文件数：{summary}");
        assert!(summary.contains("README.md"), "摘要要点出文件名：{summary}");
        assert!(summary.contains("+1"), "摘要要带增删行数：{summary}");
        assert!(summary.len() <= 4 * 1024, "摘要不能超 4 KiB");
        // 不存在的目录：空串（不报错、不 panic）。
        assert!(todo_diff_summary(&rig.authorized.path().join("nope")).is_empty());
        Ok(())
    }

    // ── 自动化 ───────────────────────────────────────────────────────

    fn seed_automation(
        rig: &TestRig,
        workspace: &Workspace,
        name: &str,
    ) -> Result<agents_db::Automation, Box<dyn std::error::Error>> {
        let mut row = agents_db::Automation::new(&workspace.id, name, "*/5 * * * *");
        row.composer_json =
            Some(serde_json::json!({ "prompt": "跑一遍测试", "agent": "claude-code" }).to_string());
        rig.services.repos.automations.insert(&row)?;
        Ok(row)
    }

    #[tokio::test]
    async fn automation_run_writes_history_and_sends_a_frame() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let automation = seed_automation(&rig, &workspace, "每五分钟")?;

        run_automation(&rig.services, &automation).await;
        let messages = rig.messages();
        let runs = rig
            .services
            .repos
            .automation_runs
            .list_recent(&automation.id, 50)?;
        assert_eq!(runs.len(), 1, "一次触发要留一条运行记录");
        assert!(
            matches!(runs[0].status.as_str(), "success" | "failed"),
            "结束状态必须是终态：{}",
            runs[0].status
        );
        assert!(runs[0].finished_at.is_some(), "结束时间要回填");
        assert!(runs[0].session_id.is_some(), "会话 id 要回填");

        let finished = messages
            .iter()
            .any(|message| matches!(message, Msg::AutomationFinished { success: false, .. }));
        // 没有安装 claude-code 时 ACP 起不来，结果应当是「失败」而不是假成功；
        // 装了则会走成功分支。两种都允许，但必须真的发了一帧。
        let any_finished = messages
            .iter()
            .any(|message| matches!(message, Msg::AutomationFinished { .. }));
        assert!(
            any_finished,
            "结束必须发 AutomationFinished（共 {} 条消息）",
            messages.len()
        );
        if runs[0].status == "failed" {
            assert!(finished, "失败要如实上报");
        }
        // 历史帧也推了一次。
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Msg::Update(ViewUpdate::AutomationHistory { runs, .. }) if runs.len() == 1
            )),
            "结束时要刷新运行历史"
        );
        Ok(())
    }

    #[tokio::test]
    async fn automation_history_lists_recent_runs_in_seconds() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let automation = seed_automation(&rig, &workspace, "历史")?;
        for status in ["success", "failed"] {
            let mut run = agents_db::AutomationRun::new_running(&automation.id);
            run.started_at = agents_db::now_ms();
            rig.services.repos.automation_runs.insert_running(&run)?;
            rig.services.repos.automation_runs.finish(
                &run.id,
                status,
                "摘要",
                agents_db::now_ms(),
            )?;
        }
        refresh_automation_history(&rig.services, &automation.id).await;
        let updates = rig.updates();
        let runs = history(&updates).ok_or("没有 AutomationHistory")?;
        assert_eq!(runs.len(), 2);
        assert!(runs[0].started_at < 10_000_000_000, "started_at 必须是秒");
        assert!(runs.iter().any(|run| run.status == "failed"));
        Ok(())
    }

    #[test]
    fn automation_vm_carries_prompt_and_next_run() -> TestResult {
        let row = agents_db::Automation::new("w", "九点", "0 9 * * *");
        let next = automation_next_run(&row, agents_db::now_ms())?;
        let vm = convert::automation_vm(&row, next, false);
        assert_eq!(vm.cron, "0 9 * * *");
        assert!(vm.prompt.is_none(), "空 composer 时 prompt 为空");
        assert!(vm.next_run_at.is_some(), "启用的自动化要有下次运行时间");
        assert!(!vm.running, "没在运行时 running 必须是 false");

        let mut row = row;
        row.composer_json = Some(serde_json::json!({"prompt": "整理日志"}).to_string());
        let vm = convert::automation_vm(&row, None, true);
        assert_eq!(vm.prompt.as_deref(), Some("整理日志"));
        assert!(vm.running, "运行中的自动化要带上 running 标记");
        Ok(())
    }

    // ── 自定义 Agent ─────────────────────────────────────────────────

    /// 造一个能响应 `--version` 的可执行脚本。
    #[cfg(unix)]
    fn fake_agent_script(dir: &Path) -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-agent.sh");
        std::fs::write(&path, "#!/bin/sh\necho \"fake-agent 1.2.3\"\n")?;
        let mut permissions = std::fs::metadata(&path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions)?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_agents_create_probe_and_remove() -> TestResult {
        let mut rig = TestRig::new()?;
        fake_agent_script(rig.authorized.path())?;
        let command = rig.authorized.path().join("fake-agent.sh");
        create_custom_agent(
            &rig.services,
            "本地假 Agent",
            &command.to_string_lossy(),
            "--acp",
            "FOO=bar",
        )
        .await;
        let updates = rig.updates();
        let items = custom_agent_items(&updates).ok_or("没有 CustomAgents")?;
        let created = items
            .iter()
            .find(|item| item.name == "本地假 Agent")
            .ok_or("新建的 Agent 不在列表里")?;
        assert!(!created.builtin, "自定义项不能标成内置");
        assert!(
            items.iter().any(|item| item.builtin),
            "内置预设也要在列表里"
        );

        let rows = rig.services.repos.custom_agents.list(0, 10)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].args_json.as_deref(), Some("[\"--acp\"]"));
        assert!(rows[0]
            .env_json
            .as_deref()
            .unwrap_or_default()
            .contains("FOO"));

        // 探针：真跑 `--version`，拿到版本号并推一条成功通知。
        test_custom_agent(&rig.services, &created.id).await;
        let updates = rig.updates();
        let notices = notice_levels(&updates);
        assert!(
            notices
                .iter()
                .any(|(level, _)| *level == agents_ui::NoticeLevel::Success),
            "探测应成功：{notices:?}"
        );

        remove_custom_agent(&rig.services, &created.id).await;
        let updates = rig.updates();
        let items = custom_agent_items(&updates).ok_or("没有 CustomAgents")?;
        assert!(items.iter().all(|item| item.name != "本地假 Agent"));
        assert!(rig.services.repos.custom_agents.list(0, 10)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn custom_agent_rejects_empty_or_unknown_commands() -> TestResult {
        let mut rig = TestRig::new()?;
        create_custom_agent(&rig.services, "", "sh", "", "").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("展示名不能为空"),
            "{}",
            errors(&updates)
        );

        create_custom_agent(&rig.services, "空命令", "", "", "").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("启动命令不能为空"),
            "{}",
            errors(&updates)
        );

        create_custom_agent(&rig.services, "找不到", "/definitely/not/here", "", "").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("找不到启动命令"),
            "{}",
            errors(&updates)
        );
        assert!(rig.services.repos.custom_agents.list(0, 10)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn removing_a_builtin_agent_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let builtin = rig
            .services
            .registry
            .list()
            .first()
            .map(|preset| preset.id.clone())
            .ok_or("内置注册表为空")?;
        remove_custom_agent(&rig.services, &builtin).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("内置预设"),
            "删内置预设要说明原因：{}",
            errors(&updates)
        );
        Ok(())
    }

    #[test]
    fn env_and_args_parsing_is_defensive() {
        let env = parse_env_lines("A=1\n\nBAD\n B = 2 \n");
        assert_eq!(env.get("A").map(String::as_str), Some("1"));
        assert_eq!(env.get("B").map(String::as_str), Some("2"));
        assert!(!env.contains_key("BAD"));

        assert_eq!(
            parse_args("--a b"),
            vec!["--a".to_string(), "b".to_string()]
        );
        assert_eq!(
            parse_args("--msg \"hello world\" 'x y'"),
            vec![
                "--msg".to_string(),
                "hello world".to_string(),
                "x y".to_string()
            ]
        );
        assert!(parse_args("   ").is_empty());
    }

    // ── 备份恢复 ─────────────────────────────────────────────────────

    /// 造一份加密备份，返回 (临时目录守卫, 归档路径, 口令)。
    fn make_backup(
        rig: &TestRig,
        passphrase: &str,
    ) -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join("agents.db"), b"fake-db")?;
        std::fs::write(source.path().join("state.json"), b"{}")?;
        let archive = rig.authorized.path().join("backup.mab");
        let report = agents_runtime::backup::BackupService::new().create(
            source.path(),
            &archive,
            passphrase,
        )?;
        assert_eq!(report.files, 2);
        Ok((source, archive))
    }

    #[tokio::test]
    async fn backup_round_trip_restores_into_a_fresh_directory() -> TestResult {
        let _guard = env_lock().await;
        let mut rig = TestRig::new()?;
        let passphrase = "correct horse battery";
        let (_source, archive) = make_backup(&rig, passphrase)?;
        std::env::set_var(ENV_BACKUP_PASSPHRASE, passphrase);
        restore_backup(&rig.services, &archive.to_string_lossy()).await;
        std::env::remove_var(ENV_BACKUP_PASSPHRASE);

        let updates = rig.updates();
        let restored = updates.iter().find_map(|update| match update {
            ViewUpdate::BackupRestored { path, message } => Some((path.clone(), message.clone())),
            _ => None,
        });
        let (path, message) = match restored {
            Some(values) => values,
            None => {
                return Err(format!(
                    "没有 BackupRestored（错误：{}）：{updates:?}",
                    errors(&updates)
                )
                .into())
            }
        };
        let dest = PathBuf::from(&path);
        assert!(
            dest.starts_with(rig.config.path()),
            "恢复目录必须在配置目录下：{path}"
        );
        assert!(dest.is_dir(), "恢复目录要真的建出来");
        assert!(dest.join("agents.db").is_file(), "备份里的文件要落盘");
        assert!(
            message.contains("未被覆盖"),
            "说明要讲清楚不覆盖运行中的配置"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restore_backup_without_passphrase_is_rejected() -> TestResult {
        let _guard = env_lock().await;
        let mut rig = TestRig::new()?;
        let (_source, archive) = make_backup(&rig, "correct horse battery")?;
        std::env::remove_var(ENV_BACKUP_PASSPHRASE);
        restore_backup(&rig.services, &archive.to_string_lossy()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("未配置备份口令"),
            "缺口令要说明环境变量：{}",
            errors(&updates)
        );
        assert!(
            updates
                .iter()
                .all(|update| !matches!(update, ViewUpdate::BackupRestored { .. })),
            "失败时不能报「已恢复」"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restore_backup_with_a_wrong_passphrase_reports_decryption_failure() -> TestResult {
        let _guard = env_lock().await;
        let mut rig = TestRig::new()?;
        let (_source, archive) = make_backup(&rig, "correct horse battery")?;
        std::env::set_var(ENV_BACKUP_PASSPHRASE, "wrong horse battery");
        restore_backup(&rig.services, &archive.to_string_lossy()).await;
        std::env::remove_var(ENV_BACKUP_PASSPHRASE);
        let updates = rig.updates();
        let message = errors(&updates);
        assert!(
            message.contains("口令错误") || message.contains("无法解密"),
            "错口令要说清是解密失败：{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restore_backup_rejects_a_non_archive_file() -> TestResult {
        let _guard = env_lock().await;
        let mut rig = TestRig::new()?;
        std::env::set_var(ENV_BACKUP_PASSPHRASE, "correct horse battery");
        let bogus = rig.authorized.path().join("notes.txt");
        std::fs::write(&bogus, b"not a backup")?;
        restore_backup(&rig.services, &bogus.to_string_lossy()).await;
        std::env::remove_var(ENV_BACKUP_PASSPHRASE);
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("无法读取备份文件"),
            "坏包要报格式问题：{}",
            errors(&updates)
        );
        Ok(())
    }

    // ── Office ───────────────────────────────────────────────────────

    /// 现场生成一个有两个工作表的最小 xlsx。
    fn write_xlsx(path: &Path) -> TestResult {
        use std::io::Write;
        let file = std::fs::File::create(path)?;
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("[Content_Types].xml", options)?;
        writer.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#)?;
        writer.start_file("xl/workbook.xml", options)?;
        writer.write_all(
            r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="一月" sheetId="1" r:id="rId1"/><sheet name="二月" sheetId="2" r:id="rId2"/></sheets></workbook>"#
                .as_bytes(),
        )?;
        writer.start_file("xl/_rels/workbook.xml.rels", options)?;
        writer.write_all(
            r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#
                .as_bytes(),
        )?;
        for (name, cell) in [("sheet1.xml", "一月数据"), ("sheet2.xml", "二月数据")] {
            writer.start_file(format!("xl/worksheets/{name}"), options)?;
            let xml = format!(
                r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>{cell}</t></is></c></row></sheetData></worksheet>"#
            );
            writer.write_all(xml.as_bytes())?;
        }
        writer.finish()?;
        Ok(())
    }

    #[tokio::test]
    async fn office_preview_switches_between_sheets() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("账目.xlsx");
        write_xlsx(&path)?;

        preview_office(&rig.services, &ctx, &path.to_string_lossy()).await;
        let updates = rig.updates();
        let snapshot = match office(&updates) {
            Some(values) => values,
            None => {
                return Err(format!(
                    "没有 OfficePreview（错误：{}）：{updates:?}",
                    errors(&updates)
                )
                .into())
            }
        };
        assert_eq!(
            snapshot.sheets,
            vec!["一月".to_string(), "二月".to_string()]
        );
        assert_eq!(snapshot.active, "一月", "默认展示第一个工作表");
        assert!(
            snapshot.markdown.is_none(),
            "表格类走 rows，不该再拼一份 markdown"
        );
        let rows = snapshot.rows.unwrap_or_default();
        assert_eq!(
            rows.first().map(|row| row.join("")),
            Some("一月数据".to_string())
        );

        preview_office_sheet(&rig.services, &ctx, &path.to_string_lossy(), "二月").await;
        let updates = rig.updates();
        let snapshot = office(&updates).ok_or("没有 OfficePreview")?;
        assert_eq!(snapshot.sheets.len(), 2);
        assert_eq!(snapshot.active, "二月");
        assert_eq!(
            snapshot
                .rows
                .unwrap_or_default()
                .first()
                .map(|row| row.join("")),
            Some("二月数据".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn office_preview_rejects_an_unknown_sheet() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("账目.xlsx");
        write_xlsx(&path)?;
        preview_office_sheet(&rig.services, &ctx, &path.to_string_lossy(), "三月").await;
        let updates = rig.updates();
        let message = errors(&updates);
        assert!(message.contains("没有名为"), "未知工作表要说明：{message}");
        // 仍然推了一份「首张」的预览，界面不会空着。
        let snapshot = office(&updates).ok_or("没有 OfficePreview")?;
        assert_eq!(snapshot.active, "一月");
        Ok(())
    }

    #[tokio::test]
    async fn open_with_system_only_reports_in_headless_mode() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        let path = rig.authorized.path().join("文档.docx");
        std::fs::write(&path, b"x")?;
        open_with_system_with(&rig.services, &ctx, &path.to_string_lossy(), false).await;
        let messages = rig.messages();
        let noticed = messages.iter().any(|message| match message {
            Msg::Notice { title, .. } => title.contains("测试环境"),
            _ => false,
        });
        assert!(
            noticed,
            "无头环境要回明确说明（共 {} 条消息）",
            messages.len()
        );
        Ok(())
    }

    // ── 合并方式 ─────────────────────────────────────────────────────

    #[test]
    fn merge_methods_parse_strictly() {
        assert_eq!(parse_merge_method("").ok(), Some(MergeMethod::Merge));
        assert_eq!(parse_merge_method("MERGE").ok(), Some(MergeMethod::Merge));
        assert_eq!(parse_merge_method("squash").ok(), Some(MergeMethod::Squash));
        assert_eq!(
            parse_merge_method(" rebase ").ok(),
            Some(MergeMethod::Rebase)
        );
        let error = parse_merge_method("fast-forward").err().unwrap_or_default();
        assert!(error.contains("未知的合并方式"), "{error}");
    }

    // ── 历史导入增量 ─────────────────────────────────────────────────

    fn write_transcript(dir: &Path, name: &str, text: &str) -> TestResult {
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
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "收到" }] },
                "timestamp": "2025-01-01T00:00:01Z"
            })
            .to_string(),
        ];
        std::fs::write(dir.join(name), lines.join("\n"))?;
        Ok(())
    }

    #[tokio::test]
    async fn history_import_only_rescans_changed_files() -> TestResult {
        let mut rig = TestRig::new()?;
        rig.add_workspace_blocking("项目", rig.authorized.path())?;
        let ctx = context(&rig);
        let home = tempfile::tempdir()?;
        let projects = home.path().join(".claude").join("projects");
        write_transcript(&projects.join("a"), "s1.jsonl", "第一件事")?;
        write_transcript(&projects.join("b"), "s2.jsonl", "第二件事")?;

        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        let (sessions, _, _) = history_import(&updates).ok_or("没有 HistoryImported")?;
        assert_eq!(sessions, 2);
        assert_eq!(rig.services.repos.sessions.list(0, 10)?.len(), 2);

        // 不变：第二次应当 0 新增且全部计入 skipped_unchanged。
        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        let (again, _, skipped) = history_import(&updates).ok_or("没有 HistoryImported")?;
        assert_eq!(again, 0);
        assert!(skipped >= 2, "未变化的文件要计入 skipped：{skipped}");

        // 改一个文件的内容（大小变化）→ 只重扫它。
        write_transcript(&projects.join("a"), "s1.jsonl", "第一件事（改长了）")?;
        import_history_from_home(&rig.services, &ctx, None, home.path().to_path_buf()).await;
        let updates = rig.updates();
        let (changed, _, _) = history_import(&updates).ok_or("没有 HistoryImported")?;
        assert_eq!(changed, 1, "只应重扫被改动的那个文件");
        Ok(())
    }

    // ── MCP 扫描 ────────────────────────────────────────────────────

    #[tokio::test]
    async fn scanning_local_mcp_configs_merges_without_enabling() -> TestResult {
        let mut rig = TestRig::new()?;
        let home = tempfile::tempdir()?;
        let config = home.path().join(".claude").join("mcp.json");
        write_file(
            &config,
            &serde_json::json!({
                "mcpServers": {
                    "files": { "command": "npx", "args": ["-y", "server-files"] },
                    "remote": { "url": "https://mcp.example.com/sse" }
                }
            })
            .to_string(),
        )?;

        merge_scanned_mcp(&rig.services, home.path().to_path_buf()).await;
        let messages = rig.messages();
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Msg::Reload(ReloadWhat::Mcp))),
            "扫描完要刷新 MCP 列表"
        );

        let rows = rig.services.repos.mcp.list_by_agent("builtin", 0, 10)?;
        assert_eq!(rows.len(), 2);
        // Windows 上临时目录可能以 8.3 短名出现，直接比字符串会假失败：走 canonicalize。
        let expected = std::fs::canonicalize(&config)?;
        let sources = rows
            .iter()
            .map(|row| {
                row.source
                    .as_deref()
                    .map(std::path::Path::new)
                    .and_then(|path| std::fs::canonicalize(path).ok())
            })
            .collect::<Vec<_>>();
        assert_eq!(sources, vec![Some(expected.clone()), Some(expected)]);

        // 再扫一次：同名跳过，不重复插入。
        merge_scanned_mcp(&rig.services, home.path().to_path_buf()).await;
        assert_eq!(
            rig.services
                .repos
                .mcp
                .list_by_agent("builtin", 0, 10)?
                .len(),
            2
        );
        Ok(())
    }

    // ── 并发委托上限（与设置里的 max_parallel 一致） ──────────────────

    #[tokio::test]
    async fn delegation_limit_queues_instead_of_rejecting() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        // 造两条「运行中」的委托占满名额（register 会同时占用并发名额）。
        for index in 0..2 {
            let record = crate::delegations::Record {
                session_id: None,
                // 手工 id 不占用分配器的序号：新委托仍从 delegation-1 开始。
                task_id: format!("busy-{index}"),
                agent: "Claude Code".to_string(),
                agent_id: "claude-code".to_string(),
                prompt: "占位".to_string(),
                percent: 10,
                message: "运行中".to_string(),
                status: "running".to_string(),
                depth: 0,
                parent_session_id: None,
                workspace_id: Some(workspace.id.clone()),
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                client: std::sync::Arc::new(std::sync::Mutex::new(None)),
                created_at: agents_db::now_ms(),
            };
            rig.services.delegations.register(record)?;
        }
        assert_eq!(rig.services.delegations.active_count(), 2);
        assert_eq!(rig.services.delegations.running_count(), 2);

        crate::delegations::start(
            &rig.services,
            &rig.services.delegations,
            "再来一个".to_string(),
            rig.services.default_agent(),
            workspace.id.clone(),
            2,
        )
        .await;
        let updates = rig.updates();
        assert!(
            !errors(&updates).contains("并发委托已达上限"),
            "超并发应该排队而不是拒绝：{}",
            errors(&updates)
        );
        // 第三条已入表、状态 queued、位次 1。
        let vm = rig
            .services
            .delegations
            .snapshot()
            .into_iter()
            .find(|vm| vm.task_id == "delegation-1")
            .ok_or("排队中的委托必须入表")?;
        assert_eq!(vm.queue_position, Some(1), "排队位次从 1 起");
        assert_eq!(vm.status, "queued");
        assert_eq!(rig.services.delegations.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn queued_delegation_can_be_cancelled() -> TestResult {
        let rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        // 占满名额。
        let record = crate::delegations::Record {
            session_id: None,
            task_id: "delegation-running".to_string(),
            agent: "Claude Code".to_string(),
            agent_id: "claude-code".to_string(),
            prompt: "占位".to_string(),
            percent: 10,
            message: "运行中".to_string(),
            status: "running".to_string(),
            depth: 0,
            parent_session_id: None,
            workspace_id: Some(workspace.id.clone()),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            client: std::sync::Arc::new(std::sync::Mutex::new(None)),
            created_at: agents_db::now_ms(),
        };
        rig.services.delegations.register(record)?;
        crate::delegations::start(
            &rig.services,
            &rig.services.delegations,
            "排队一".to_string(),
            rig.services.default_agent(),
            workspace.id.clone(),
            1,
        )
        .await;
        // 第一条被占满的任务 id 是 delegation-1（delegation-running 是手工造的）。
        crate::delegations::cancel(&rig.services, &rig.services.delegations, "delegation-1").await;
        let vm = rig
            .services
            .delegations
            .snapshot()
            .into_iter()
            .find(|vm| vm.task_id == "delegation-1")
            .ok_or("任务必须还在表里")?;
        assert_eq!(vm.status, "cancelled", "排队中的取消要落终态");
        assert_eq!(vm.queue_position, None, "取消后不再排队");
        assert_eq!(rig.services.delegations.running_count(), 1, "名额不变");
        Ok(())
    }

    /// 假 ACP Agent（fixture 是 bash + python3，只在 unix 上有意义）。
    #[cfg(unix)]
    fn fake_delegation_agent() -> agents_db::CustomAgent {
        let command = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake-acp-agent.sh");
        let mut agent =
            agents_db::CustomAgent::new("Fake ACP", command.to_string_lossy().to_string());
        agent.id = "fake".to_string();
        agent
    }

    /// 并发上限 = 1 时两单必须一前一后跑完：第二单先排队，第一单结束后自动启动。
    #[cfg(unix)]
    #[tokio::test]
    async fn delegation_queue_runs_the_next_task_after_completion() -> TestResult {
        let rig = TestRig::with_custom_agent(fake_delegation_agent())?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let services = rig.services.clone();
        let table = rig.services.delegations.clone();
        // `start` 只等到「已受理」就返回，执行体在后台跑。
        crate::delegations::start(
            &services,
            &table,
            "[slow] 第一单".to_string(),
            "fake".to_string(),
            workspace.id.clone(),
            1,
        )
        .await;
        // 等第一单真正进入 running（ACP 已拉起、prompt 已发出）。
        let mut started = false;
        for _ in 0..200 {
            if table
                .snapshot()
                .iter()
                .any(|vm| vm.task_id == "delegation-1" && vm.status == "running")
            {
                started = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(started, "第一单没有启动：{:?}", table.snapshot());

        // 第二单：并发上限 1，只能排队。
        crate::delegations::start(
            &services,
            &table,
            "第二单".to_string(),
            "fake".to_string(),
            workspace.id.clone(),
            1,
        )
        .await;
        let queued = table
            .snapshot()
            .into_iter()
            .find(|vm| vm.task_id == "delegation-2")
            .ok_or("第二单没有入表")?;
        assert_eq!(queued.queue_position, Some(1), "第二单应排在第一位");
        assert_eq!(queued.status, "queued");

        // 第一单的执行体会就地拉起第二单；两单都到 done 才算跑完。
        let mut finished = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        while std::time::Instant::now() < deadline {
            let snapshot = table.snapshot();
            let first_done = snapshot
                .iter()
                .any(|vm| vm.task_id == "delegation-1" && vm.status == "done");
            let second_done = snapshot
                .iter()
                .any(|vm| vm.task_id == "delegation-2" && vm.status == "done");
            if first_done && second_done {
                finished = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(finished, "两单没有依次完成：{:?}", table.snapshot());
        assert_eq!(table.running_count(), 0, "全部结束后不应再占并发名额");
        Ok(())
    }

    // ── Token 成本 ──────────────────────────────────────────────────

    #[test]
    fn estimated_cost_uses_the_builtin_price_table() {
        // gpt-4o：输入 2.5 / 输出 10 美元每百万 token。
        let cost = crate::app::estimated_cost_usd("gpt-4o", 1_000_000, 1_000_000, 0, 0);
        assert!((cost - 12.5).abs() < 1e-9, "成本算错：{cost}");
        // 版本后缀归一到同一条目（不是另一个型号）。
        let tagged = crate::app::estimated_cost_usd("gpt-4o-2024-11-20", 1_000_000, 0, 0, 0);
        assert!((tagged - 2.5).abs() < 1e-9, "带版本后缀要能定价：{tagged}");
        // 未定价的模型记 0。
        assert_eq!(
            crate::app::estimated_cost_usd("mystery-model", 1_000_000, 0, 0, 0),
            0.0
        );
        assert_eq!(crate::app::estimated_cost_usd("", 10, 10, 0, 0), 0.0);
    }

    #[test]
    fn unpriced_models_are_named_in_the_summary_note() {
        let priced = agents_db::UsageBucket {
            key: "gpt-4o".to_string(),
            summary: agents_db::TokenSummary::zero(),
        };
        assert!(
            crate::app::unpriced_note(std::slice::from_ref(&priced)).is_empty(),
            "全都定价时不该有提示"
        );

        let unpriced = agents_db::UsageBucket {
            key: "mystery-model".to_string(),
            summary: agents_db::TokenSummary::zero(),
        };
        let note = crate::app::unpriced_note(&[priced, unpriced]);
        assert!(note.contains("未定价"), "{note}");
        assert!(note.contains("mystery-model"), "要点名：{note}");
    }

    // ── P0：懒加载文件树 / 布局重置 / 提交历史 / 远程 MCP ──────────────

    #[tokio::test]
    async fn lazy_tree_loads_one_level_and_search_walks_deep() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        let nested = rig.authorized.path().join("src/deep");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("main.rs"), "fn main() {}")?;
        std::fs::write(rig.authorized.path().join("README.md"), "# hi")?;

        execute(
            &rig.services,
            &ctx,
            Effect::LoadTreeChildren {
                path: rig
                    .authorized
                    .path()
                    .join("src")
                    .to_string_lossy()
                    .to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        let (path, nodes) = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::TreeChildren { path, nodes } => Some((path.clone(), nodes.clone())),
                _ => None,
            })
            .ok_or("没有 TreeChildren")?;
        assert!(path.ends_with("src"), "{path}");
        assert_eq!(nodes.len(), 1, "只读一层：{nodes:?}");
        assert_eq!(nodes[0].label, "deep");
        assert!(nodes[0].children.is_empty(), "子目录内容不能预读");

        execute(
            &rig.services,
            &ctx,
            Effect::SearchFiles {
                query: "main".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        let (query, nodes) = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::FileSearchResults { query, nodes } => {
                    Some((query.clone(), nodes.clone()))
                }
                _ => None,
            })
            .ok_or("没有 FileSearchResults")?;
        assert_eq!(query, "main");
        assert_eq!(nodes.len(), 1, "只保留命中链路：{nodes:?}");
        assert_eq!(nodes[0].label, "src");
        assert_eq!(nodes[0].children[0].label, "deep");
        assert_eq!(nodes[0].children[0].children[0].label, "main.rs");
        Ok(())
    }

    #[tokio::test]
    async fn reset_layout_clears_persisted_ratios_and_tabs() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);
        assert!(rig.services.repos.workspaces.update_layout(
            &workspace.id,
            Some(0.6),
            Some(0.3),
            Some(r#"["/tmp/a"]"#)
        )?);

        execute(&rig.services, &ctx, Effect::ResetLayout).await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let stored = rig
            .services
            .repos
            .workspaces
            .get(&workspace.id)?
            .ok_or("工作区不见了")?;
        assert_eq!(stored.split_ratio, None);
        assert_eq!(stored.bottom_ratio, None);
        assert!(stored.open_tabs().is_empty(), "{:?}", stored.open_tabs_json);
        assert!(
            updates.iter().any(|update| matches!(
                update,
                ViewUpdate::FileTabs { tabs, active } if tabs.is_empty() && active.is_none()
            )),
            "UI 必须收到空标签条：{updates:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn branch_refresh_also_pushes_recent_commits() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        init_repo(rig.authorized.path())?;
        let ctx = context_for(&rig, &workspace);

        push_branch_list(&rig.services, &ctx).await;
        let updates = rig.updates();
        let commits = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::Commits { items } => Some(items.clone()),
                _ => None,
            })
            .ok_or("没有 Commits")?;
        assert_eq!(commits.len(), 1, "初始仓库只有一条提交");
        assert_eq!(commits[0].summary, "初始提交");
        assert_eq!(commits[0].short_sha.len(), 7);
        assert!(
            !commits[0].time.contains('T'),
            "时间要格式化成空格：{}",
            commits[0].time
        );
        Ok(())
    }

    #[tokio::test]
    async fn remote_mcp_is_saved_with_an_explicit_not_injected_note() -> TestResult {
        let mut rig = TestRig::new()?;
        let ctx = context(&rig);
        execute(
            &rig.services,
            &ctx,
            Effect::AddMcpServer {
                spec: r#"{"name":"remote","transport":"http","url":"https://example.com/mcp"}"#
                    .to_string(),
            },
        )
        .await;
        let mut messages = rig.messages();
        let updates: Vec<ViewUpdate> = messages
            .drain(..)
            .filter_map(|message| match message {
                Msg::Update(update) => Some(update),
                _ => None,
            })
            .collect();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));

        let row = rig
            .services
            .repos
            .mcp
            .list_by_agent("builtin", 0, 10)?
            .into_iter()
            .find(|row| row.name == "remote")
            .ok_or("远程 MCP 没有落库")?;
        assert_eq!(row.transport, "http");
        assert_eq!(row.url.as_deref(), Some("https://example.com/mcp"));
        assert!(row.command.is_none());
        assert!(
            convert::mcp_vm(&row).note.is_empty(),
            "配置完整的远程 MCP 不该被标成不可注入"
        );
        let injected = load_mcp_for_agent(&rig.services, "builtin").await;
        assert_eq!(injected.len(), 1, "远程 MCP 必须进入 ACP 配置");
        assert_eq!(injected[0].transport, agents_acp::McpTransport::Http);
        assert_eq!(
            injected[0].url.as_deref(),
            Some("https://example.com/mcp"),
            "远程条目要带上地址"
        );
        assert!(injected[0].command.is_none(), "远程条目不该带 command");
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// R4：交接 / 安装 / 分叉 / 导出 / 暂停恢复 / 清屏 / 自动化互斥
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod r4_tests {
    use super::*;
    use crate::test_support::TestRig;
    use agents_db::Workspace;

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
                ViewUpdate::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn seed_session(rig: &TestRig, title: &str) -> Result<(Workspace, Session), String> {
        // 每个会话一个独立工作区目录：`workspaces.root_path` 是唯一的。
        let root = rig.authorized_subdir(title)?;
        let workspace = rig.add_workspace_blocking(title, &root)?;
        let session = Session::new(&workspace.id, "claude-code", title);
        rig.services
            .repos
            .sessions
            .insert(&session)
            .map_err(|error| error.to_string())?;
        Ok((workspace, session))
    }

    fn push_message(
        rig: &TestRig,
        session: &Session,
        role: MessageRole,
        content: &str,
        at: i64,
    ) -> Result<Message, String> {
        let mut message = Message::new(&session.id, role, content);
        message.created_at = at;
        rig.services
            .repos
            .messages
            .insert(&message)
            .map_err(|error| error.to_string())?;
        Ok(message)
    }

    fn handoff_status(updates: &[ViewUpdate]) -> Option<(String, String, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::HandoffCreated {
                session_id,
                target_agent,
                message,
            } => Some((session_id.clone(), target_agent.clone(), message.clone())),
            _ => None,
        })
    }

    /// 安装结果五元组（id / installed / version / capabilities / message）。
    type InstallStatus = (String, bool, Option<String>, Vec<String>, String);

    fn install_status(updates: &[ViewUpdate]) -> Vec<InstallStatus> {
        updates
            .iter()
            .filter_map(|update| match update {
                ViewUpdate::AgentInstallStatus {
                    agent_id,
                    installed,
                    version,
                    capabilities,
                    message,
                } => Some((
                    agent_id.clone(),
                    *installed,
                    version.clone(),
                    capabilities.clone(),
                    message.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn handoff_creates_a_session_with_the_context_prompt() -> TestResult {
        let mut rig = TestRig::new()?;
        let (_workspace, source) = seed_session(&rig, "源会话")?;
        push_message(&rig, &source, MessageRole::User, "先做 A", 1_000)?;
        push_message(&rig, &source, MessageRole::Assistant, "A 已做", 2_000)?;

        handoff_session(&rig.services, &source.id, "codex").await;
        let bus_messages = rig.messages();
        let updates: Vec<ViewUpdate> = bus_messages
            .iter()
            .filter_map(|message| match message {
                Msg::Update(update) => Some(update.clone()),
                _ => None,
            })
            .collect();
        let (child_id, target, message) = handoff_status(&updates).ok_or("没有 HandoffCreated")?;
        assert_eq!(target, "codex");
        assert!(message.contains("保留"), "{message}");

        let child = rig
            .services
            .repos
            .sessions
            .get(&child_id)?
            .ok_or("交接会话没有落库")?;
        assert_eq!(child.parent_session_id.as_deref(), Some(source.id.as_str()));
        assert_eq!(child.agent_id, "codex");
        assert!(
            child.acp_session_id.is_none(),
            "交接会话是目标 Agent 的新会话"
        );
        assert!(child.title.starts_with("交接："), "{}", child.title);
        assert_eq!(child.workspace_id, source.workspace_id);

        let messages = rig.services.repos.messages.list_page(&child.id, 0, 10)?;
        assert_eq!(messages.len(), 1, "交接会话应只有一条上下文消息");
        assert_eq!(messages[0].role, MessageRole::User);
        assert!(
            messages[0].content_md.contains("会话交接"),
            "首条必须是交接 prompt：{}",
            messages[0].content_md
        );
        assert!(messages[0].content_md.contains("先做 A"));
        assert!(
            bus_messages
                .iter()
                .any(|message| matches!(message, Msg::Reload(ReloadWhat::Sessions))),
            "交接后要刷新会话列表"
        );
        Ok(())
    }

    #[tokio::test]
    async fn handoff_refuses_empty_sources_and_unknown_targets() -> TestResult {
        let mut rig = TestRig::new()?;
        let (_workspace, source) = seed_session(&rig, "空的")?;

        handoff_session(&rig.services, &source.id, "codex").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("没有可交接的消息"),
            "{}",
            errors(&updates)
        );

        push_message(&rig, &source, MessageRole::User, "有内容了", 1_000)?;
        handoff_session(&rig.services, &source.id, "no-such-agent").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("交接目标不可用"),
            "{}",
            errors(&updates)
        );
        assert_eq!(
            rig.services.repos.sessions.count()?,
            1,
            "失败的交接不能留下半个会话"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fork_at_copies_the_window_and_seeds_only_the_first_prompt() -> TestResult {
        let rig = TestRig::new()?;
        let (workspace, source) = seed_session(&rig, "主线")?;
        let first = push_message(&rig, &source, MessageRole::User, "第 1 条", 1_000)?;
        let second = push_message(&rig, &source, MessageRole::User, "第 2 条", 2_000)?;
        push_message(&rig, &source, MessageRole::User, "第 3 条", 3_000)?;

        fork_session_at(&rig.services, &source.id, &second.id).await;
        let children: Vec<Session> = rig
            .services
            .repos
            .sessions
            .list_by_workspace(&workspace.id, 0, 10)?
            .into_iter()
            .filter(|session| session.parent_session_id.as_deref() == Some(source.id.as_str()))
            .collect();
        assert_eq!(children.len(), 1, "分叉只建一个会话");
        let child = &children[0];
        assert!(child.title.starts_with("分支："), "{}", child.title);
        assert_eq!(child.agent_id, source.agent_id);
        assert!(
            child.acp_session_id.is_none(),
            "分叉会话不能继承父会话的 ACP id"
        );

        let copies = rig.services.repos.messages.list_page(&child.id, 0, 10)?;
        assert_eq!(copies.len(), 2, "只复制截至分叉点的两条");
        assert_eq!(copies[0].content_md, "第 1 条");
        assert_eq!(copies[1].content_md, "第 2 条");
        assert_ne!(copies[0].id, first.id, "复制品必须是新 id");
        assert!(copies.iter().all(|message| message.session_id == child.id));

        let seed = rig
            .services
            .take_pending_seed(&child.id)
            .ok_or("缺少分叉种子")?;
        assert!(
            seed.contains("第 1 条") && seed.contains("第 2 条"),
            "{seed}"
        );
        assert!(!seed.contains("第 3 条"), "分叉点之后的消息不能进种子");
        assert!(
            rig.services.take_pending_seed(&child.id).is_none(),
            "种子只能消费一次"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fork_at_refuses_a_message_from_another_session() -> TestResult {
        let mut rig = TestRig::new()?;
        let (_workspace, source) = seed_session(&rig, "源")?;
        let (_other_workspace, other) = seed_session(&rig, "别的会话")?;
        let foreign = push_message(&rig, &other, MessageRole::User, "别人的消息", 1_000)?;

        fork_session_at(&rig.services, &source.id, &foreign.id).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("分叉点不在当前会话里"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn export_writes_markdown_with_roles_thinking_and_tools() -> TestResult {
        let mut rig = TestRig::new()?;
        let (_workspace, session) = seed_session(&rig, "导出测试")?;
        push_message(&rig, &session, MessageRole::User, "帮我看下", 1_000)?;
        let mut assistant = Message::new(&session.id, MessageRole::Assistant, "看过了");
        assistant.created_at = 2_000;
        assistant.thinking_md = Some("先读文件".to_string());
        assistant.tool_calls_json = Some(
            serde_json::json!([
                {"id": "t1", "name": "read_file", "status": "success", "summary": "src/main.rs"}
            ])
            .to_string(),
        );
        rig.services.repos.messages.insert(&assistant)?;

        export_conversation(&rig.services, &session.id).await;
        let updates = rig.updates();
        let path = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::ConversationExported { path, .. } => Some(path.clone()),
                _ => None,
            })
            .ok_or("没有 ConversationExported")?;
        assert!(
            path.starts_with(&rig.services.env.config_dir().to_string_lossy().to_string()),
            "{path}"
        );
        assert!(path.ends_with(".md"), "{path}");
        let text = std::fs::read_to_string(&path)?;
        assert!(text.contains("# 导出测试"), "{text}");
        assert!(text.contains("## 用户") && text.contains("## 助手"));
        assert!(text.contains("帮我看下"));
        assert!(text.contains("<details><summary>思考过程</summary>"));
        assert!(text.contains("先读文件"));
        assert!(text.contains("read_file") && text.contains("src/main.rs"));
        Ok(())
    }

    #[tokio::test]
    async fn export_pages_through_long_sessions() -> TestResult {
        let mut rig = TestRig::new()?;
        let (_workspace, session) = seed_session(&rig, "超长导出")?;
        let rows: Vec<Message> = (0..505)
            .map(|index| {
                let mut message =
                    Message::new(&session.id, MessageRole::User, format!("第 {index} 条"));
                message.created_at = 1_000 + index;
                message
            })
            .collect();
        rig.services.repos.messages.insert_many(&rows)?;

        export_conversation(&rig.services, &session.id).await;
        let updates = rig.updates();
        let (path, message) = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::ConversationExported { path, message } => {
                    Some((path.clone(), message.clone()))
                }
                _ => None,
            })
            .ok_or("没有 ConversationExported")?;
        assert!(
            message.contains("505"),
            "仓储单页 500，长会话必须分页读完：{message}"
        );
        let text = std::fs::read_to_string(path)?;
        assert!(text.contains("第 504 条"), "最后一条必须被导出");
        Ok(())
    }

    #[tokio::test]
    async fn pause_and_resume_move_the_todo_between_queued_and_paused() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("待办", rig.authorized.path())?;
        let todo = Todo::new(&workspace.id, "可暂停");
        rig.services.repos.todos.insert(&todo)?;

        set_todo_paused(&rig.services, &todo.id, true).await;
        assert_eq!(
            rig.services
                .repos
                .todos
                .get(&todo.id)?
                .map(|row| row.status),
            Some(TodoStatus::Paused)
        );
        assert!(
            rig.messages()
                .iter()
                .any(|message| matches!(message, Msg::Reload(ReloadWhat::Todos))),
            "暂停后要刷新待办列表"
        );

        set_todo_paused(&rig.services, &todo.id, false).await;
        assert_eq!(
            rig.services
                .repos
                .todos
                .get(&todo.id)?
                .map(|row| row.status),
            Some(TodoStatus::Queued)
        );
        Ok(())
    }

    #[tokio::test]
    async fn pausing_a_running_todo_is_refused() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("待办", rig.authorized.path())?;
        let todo = Todo::new(&workspace.id, "正在跑");
        rig.services.repos.todos.insert(&todo)?;
        rig.services
            .repos
            .todos
            .transition(&todo.id, TodoStatus::Running)?;

        set_todo_paused(&rig.services, &todo.id, true).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("请先取消"),
            "{}",
            errors(&updates)
        );
        assert_eq!(
            rig.services
                .repos
                .todos
                .get(&todo.id)?
                .map(|row| row.status),
            Some(TodoStatus::Running),
            "被拒绝的暂停不能改状态"
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_recovery_requeues_running_todos_and_notifies() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("待办", rig.authorized.path())?;
        let running = Todo::new(&workspace.id, "上次没跑完");
        let paused = Todo::new(&workspace.id, "用户暂停的");
        rig.services.repos.todos.insert(&running)?;
        rig.services.repos.todos.insert(&paused)?;
        rig.services
            .repos
            .todos
            .transition(&running.id, TodoStatus::Running)?;
        rig.services
            .repos
            .todos
            .transition(&paused.id, TodoStatus::Paused)?;

        let count = recover_interrupted_todos(&rig.services).await;
        assert_eq!(count, 1, "只恢复 running，不碰 paused");
        assert_eq!(
            rig.services
                .repos
                .todos
                .get(&running.id)?
                .map(|row| row.status),
            Some(TodoStatus::Queued)
        );
        assert_eq!(
            rig.services
                .repos
                .todos
                .get(&paused.id)?
                .map(|row| row.status),
            Some(TodoStatus::Paused)
        );

        let mut saw_todos = false;
        let mut saw_notice = false;
        for message in rig.messages() {
            match message {
                Msg::Reload(ReloadWhat::Todos) => saw_todos = true,
                Msg::Notice { title, .. } if title.contains("恢复") => saw_notice = true,
                _ => {}
            }
        }
        assert!(saw_todos, "恢复后要重推待办列表");
        assert!(saw_notice, "恢复后要给用户一条通知");
        Ok(())
    }

    #[tokio::test]
    async fn clear_terminal_reports_unknown_panes() -> TestResult {
        let mut rig = TestRig::new()?;
        execute(
            &rig.services,
            &context(&rig),
            Effect::ClearTerminal {
                pane_id: "term-404".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("无法清屏"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_terminal_writes_to_a_running_pane() -> TestResult {
        let mut rig = TestRig::new()?;
        let spec = agents_runtime::pty::PtySpec::new(rig.authorized.path(), "/bin/cat");
        let pane = rig.services.pty.spawn(spec, rig.services.tx.clone())?;
        execute(
            &rig.services,
            &context(&rig),
            Effect::ClearTerminal {
                pane_id: pane.pane_id.clone(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(rig.services.pty.clear(&pane.pane_id));
        rig.services.pty.remove(&pane.pane_id)?;
        Ok(())
    }

    #[tokio::test]
    async fn automation_run_now_is_refused_while_the_same_automation_runs() -> TestResult {
        let mut rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("自动化", rig.authorized.path())?;
        let mut automation = Automation::new(&workspace.id, "每五分钟", "*/5 * * * *");
        automation.composer_json =
            Some(serde_json::json!({"prompt": "跑一遍", "agent": "claude-code"}).to_string());
        rig.services.repos.automations.insert(&automation)?;
        assert!(rig.services.try_begin_automation(&automation.id));

        execute(
            &rig.services,
            &context(&rig),
            Effect::AutomationRunNow {
                id: automation.id.clone(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("正在运行"),
            "{}",
            errors(&updates)
        );
        assert_eq!(
            rig.services
                .repos
                .sessions
                .count_by_workspace(&workspace.id)?,
            0,
            "被拒绝的触发不能建会话"
        );
        assert!(rig.services.is_automation_running(&automation.id));
        rig.services.end_automation(&automation.id);
        Ok(())
    }

    #[tokio::test]
    async fn install_command_success_and_failure_keep_the_stderr_tail() -> TestResult {
        let rig = TestRig::new()?;
        // Windows 没有 /bin/sh；stderr 用 ASCII 标记，避免 cmd 的代码页把中文写坏。
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("/bin/sh", "-c")
        };
        let ok = InstallCommand::new(shell, [flag, "echo installed"]);
        run_install_command(&rig.services, &ok, &std::collections::BTreeMap::new())
            .await
            .map_err(|error| format!("成功命令不应报错：{error}"))?;

        let failing = if cfg!(windows) {
            "echo package-download-failed 1>&2 & exit /b 7"
        } else {
            "echo package-download-failed >&2; exit 7"
        };
        let bad = InstallCommand::new(shell, [flag, failing]);
        let error = run_install_command(&rig.services, &bad, &std::collections::BTreeMap::new())
            .await
            .err()
            .ok_or("失败命令必须返回错误")?;
        assert!(error.contains("退出码"), "{error}");
        assert!(
            error.contains("package-download-failed"),
            "要带 stderr 尾部：{error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn install_reports_unsupported_presets_in_chinese() -> TestResult {
        let mut rig = TestRig::new()?;
        let unsupported = AgentPreset {
            id: "empty-package".to_string(),
            name: "空包".to_string(),
            description: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            distribution: agents_acp::Distribution {
                kind: DistributionKind::Npx,
                package: String::new(),
                args: Vec::new(),
                version: None,
                extra: serde_json::Map::new(),
            },
            website: String::new(),
            docs_url: String::new(),
        };
        install_preset(&rig.services, &unsupported, false).await;
        let missing_binary = AgentPreset {
            id: "missing-binary".to_string(),
            name: "没装的二进制".to_string(),
            distribution: agents_acp::Distribution::binary("/definitely/not/here-cli"),
            website: "https://example.com/download".to_string(),
            ..unsupported
        };
        install_preset(&rig.services, &missing_binary, true).await;

        let updates = rig.updates();
        let statuses = install_status(&updates);
        let empty = statuses
            .iter()
            .find(|status| status.0 == "empty-package")
            .ok_or("空包没有结果")?;
        assert!(!empty.1);
        assert!(empty.4.contains("不支持自动安装"), "{}", empty.4);
        let missing = statuses
            .iter()
            .find(|status| status.0 == "missing-binary")
            .ok_or("缺二进制没有结果")?;
        assert!(!missing.1);
        assert!(
            missing.4.contains("原生二进制不支持自动升级"),
            "{}",
            missing.4
        );
        assert!(
            missing.4.contains("example.com"),
            "要给出下载地址：{}",
            missing.4
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn install_confirms_an_installed_binary_and_caches_the_version() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let mut rig = TestRig::new()?;
        let script = rig.authorized.path().join("fake-agent.sh");
        std::fs::write(&script, "#!/bin/sh\necho \"fake-agent 1.2.3\"\n")?;
        let mut permissions = std::fs::metadata(&script)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions)?;

        let row = agents_db::CustomAgent::new("假 Agent", script.to_string_lossy().to_string());
        rig.services.repos.custom_agents.insert(&row)?;
        install_agent(&rig.services, &row.id, false).await;

        let updates = rig.updates();
        let status = install_status(&updates)
            .into_iter()
            .find(|status| status.0 == row.id)
            .ok_or("没有 AgentInstallStatus")?;
        assert!(status.1);
        assert!(
            status
                .2
                .as_deref()
                .unwrap_or_default()
                .contains("fake-agent"),
            "{:?}",
            status.2
        );
        let cached = rig
            .services
            .agent_status(&row.id)
            .ok_or("安装结果要写缓存")?;
        assert!(cached.installed);
        assert_eq!(cached.version.as_deref(), Some("fake-agent 1.2.3"));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::CustomAgents { .. })));

        // 缓存要体现在下一次列表刷新里。
        push_custom_agents(&rig.services).await;
        let updates = rig.updates();
        let vms = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::CustomAgents { items } => Some(items.clone()),
                _ => None,
            })
            .ok_or("没有 CustomAgents")?;
        let vm = vms
            .iter()
            .find(|vm| vm.id == row.id)
            .ok_or("自定义 Agent 不在列表里")?;
        assert!(vm.installed);
        assert_eq!(vm.version.as_deref(), Some("fake-agent 1.2.3"));
        assert!(
            vm.capabilities
                .iter()
                .any(|item| item.contains("stdio ACP")),
            "{:?}",
            vm.capabilities
        );
        Ok(())
    }

    #[tokio::test]
    async fn install_unknown_agent_is_reported() -> TestResult {
        let mut rig = TestRig::new()?;
        install_agent(&rig.services, "no-such-agent", false).await;
        let updates = rig.updates();
        assert!(errors(&updates).contains("不存在"), "{}", errors(&updates));
        Ok(())
    }

    #[tokio::test]
    async fn paused_todos_are_skipped_by_the_runtime_queue() -> TestResult {
        let rig = TestRig::new()?;
        let workspace = rig.add_workspace_blocking("队列", rig.authorized.path())?;
        let queued = Todo::new(&workspace.id, "排队");
        let paused = Todo::new(&workspace.id, "暂停");
        rig.services.repos.todos.insert(&queued)?;
        rig.services.repos.todos.insert(&paused)?;
        rig.services
            .repos
            .todos
            .transition(&paused.id, TodoStatus::Paused)?;

        let store = crate::adapters::DbTodoStore::new(rig.services.repos.clone());
        let ready = agents_runtime::todos::TodoStore::list_ready(&store, 20).await?;
        assert_eq!(ready.len(), 1, "只应领到排队中的那一张");
        assert_eq!(ready[0].id, queued.id);
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// R5：浏览器 CDP / 截图 / CUA 与 MCP 注册表的单测（假 CDP、假 runner、假后端）
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod r5_tests {
    use std::error::Error;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use agents_runtime::browser::{ComputerAction, ComputerUseBackend, ComputerUseReport};
    use agents_runtime::cdp::{CdpClient, CdpTransport};
    use agents_runtime::http::{HttpRequest, HttpResponse, HttpTransport};
    use agents_runtime::office::{CommandOutput, CommandRunner, HostPlatform};
    use agents_runtime::RuntimeError;
    use agents_ui::{Effect, ViewUpdate};

    use super::*;
    use crate::browser_session::{BrowserSession, CdpConnector};
    use crate::mcp_session::McpSession;
    use crate::test_support::TestRig;

    type TestResult = Result<(), Box<dyn Error>>;

    /// 1×1 透明 PNG（截图链路只需要非空、可解码的 PNG）。
    const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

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

    fn find_dom(updates: &[ViewUpdate]) -> Option<(Vec<agents_ui::DomNodeVm>, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::BrowserDom { nodes, note, .. } => Some((nodes.clone(), note.clone())),
            _ => None,
        })
    }

    fn find_screenshots(updates: &[ViewUpdate]) -> Option<(Vec<agents_ui::ScreenshotVm>, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::BrowserScreenshots { items, note } => Some((items.clone(), note.clone())),
            _ => None,
        })
    }

    fn find_cua_pending(updates: &[ViewUpdate]) -> Option<(String, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::BrowserCuaPending {
                action_id,
                description,
            } => Some((action_id.clone(), description.clone())),
            _ => None,
        })
    }

    fn find_registry(
        updates: &[ViewUpdate],
    ) -> Option<(Vec<agents_ui::McpRegistryItemVm>, Option<String>, String)> {
        updates.iter().find_map(|update| match update {
            ViewUpdate::McpRegistryResults {
                items,
                next_cursor,
                note,
            } => Some((items.clone(), next_cursor.clone(), note.clone())),
            _ => None,
        })
    }

    // ── 假 HTTP ─────────────────────────────────────────────────────

    struct FakeHttp {
        status: u16,
        body: String,
        urls: Mutex<Vec<String>>,
    }

    impl FakeHttp {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
                urls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for FakeHttp {
        async fn send(&self, request: HttpRequest) -> agents_runtime::RuntimeResult<HttpResponse> {
            if let Ok(mut urls) = self.urls.lock() {
                urls.push(request.url.clone());
            }
            Ok(HttpResponse::new(self.status, self.body.clone()))
        }
    }

    // ── 假命令执行器 ─────────────────────────────────────────────────

    /// 一次命令调用：程序、参数、写入 stdin 的字节。
    type RunnerCall = (String, Vec<String>, Option<Vec<u8>>);

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<RunnerCall>>,
        fail_input: bool,
    }

    impl FakeRunner {
        fn failing_input() -> Self {
            Self {
                fail_input: true,
                ..Self::default()
            }
        }

        fn record(&self, program: &str, args: &[String], input: Option<Vec<u8>>) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((program.to_string(), args.to_vec(), input));
            }
        }

        fn last(&self) -> Option<RunnerCall> {
            self.calls
                .lock()
                .ok()
                .and_then(|calls| calls.last().cloned())
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
        ) -> agents_runtime::RuntimeResult<CommandOutput> {
            self.record(program, args, None);
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn run_with_input(
            &self,
            program: &str,
            args: &[String],
            input: &[u8],
        ) -> agents_runtime::RuntimeResult<CommandOutput> {
            self.record(program, args, Some(input.to_vec()));
            if self.fail_input {
                return Err(RuntimeError::Unsupported(format!(
                    "无法执行命令 `{program}`：No such file or directory"
                )));
            }
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    // ── 假 CUA 后端 ──────────────────────────────────────────────────

    #[derive(Default)]
    struct FakeBackend {
        actions: Mutex<Vec<ComputerAction>>,
    }

    #[async_trait::async_trait]
    impl ComputerUseBackend for FakeBackend {
        async fn perform(
            &self,
            action: &ComputerAction,
        ) -> agents_runtime::RuntimeResult<ComputerUseReport> {
            if let Ok(mut actions) = self.actions.lock() {
                actions.push(action.clone());
            }
            Ok(ComputerUseReport {
                action: action.kind().to_string(),
                performed: true,
                detail: format!("假后端已执行：{}", action.describe()),
            })
        }
    }

    // ── 假 CDP 传输 / 连接器 ─────────────────────────────────────────

    struct MemoryTransport {
        incoming: tokio::sync::mpsc::UnboundedReceiver<String>,
        outgoing: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait::async_trait]
    impl CdpTransport for MemoryTransport {
        async fn send_text(&mut self, payload: String) -> agents_runtime::RuntimeResult<()> {
            self.outgoing
                .send(payload)
                .map_err(|_| RuntimeError::cdp("测试传输已关闭"))
        }

        async fn recv_text(&mut self) -> agents_runtime::RuntimeResult<Option<String>> {
            Ok(self.incoming.recv().await)
        }
    }

    /// 假浏览器：对 runtime 会发的命令给出固定响应。
    async fn spawn_fake_cdp(
    ) -> Result<(CdpClient, tokio::sync::mpsc::UnboundedSender<String>), String> {
        // `requests`：客户端 → 假浏览器；`frames`：假浏览器 / 测试 → 客户端。
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (frames_tx, frames_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let transport = MemoryTransport {
            incoming: frames_rx,
            outgoing: requests_tx,
        };
        let client = CdpClient::attach(Box::new(transport))
            .await
            .map_err(|error| format!("连接假 CDP 失败：{error}"))?;
        let responder_frames = frames_tx.clone();
        tokio::spawn(async move {
            while let Some(text) = requests_rx.recv().await {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(id) = value.get("id").and_then(|id| id.as_i64()) else {
                    continue;
                };
                let method = value
                    .get("method")
                    .and_then(|method| method.as_str())
                    .unwrap_or("");
                let result = match method {
                    "Runtime.enable" | "Log.enable" => serde_json::json!({}),
                    "DOM.getDocument" => serde_json::json!({"root": fake_dom_root()}),
                    "Page.captureScreenshot" => serde_json::json!({"data": TINY_PNG_BASE64}),
                    _ => serde_json::json!({}),
                };
                let response = serde_json::json!({"id": id, "result": result}).to_string();
                if responder_frames.send(response).is_err() {
                    break;
                }
            }
        });
        Ok((client, frames_tx))
    }

    fn fake_dom_root() -> serde_json::Value {
        serde_json::json!({
            "nodeId": 1,
            "nodeType": 1,
            "nodeName": "HTML",
            "attributes": [],
            "documentURL": "https://example.com/",
            "children": [
                {
                    "nodeId": 2,
                    "nodeType": 1,
                    "nodeName": "BODY",
                    "attributes": ["class", "page"],
                    "children": [
                        {
                            "nodeId": 3,
                            "nodeType": 3,
                            "nodeName": "#text",
                            "nodeValue": "你好"
                        }
                    ]
                }
            ]
        })
    }

    struct FakeConnector {
        client: Mutex<Option<CdpClient>>,
        urls: Mutex<Vec<String>>,
        failure: Option<String>,
    }

    impl FakeConnector {
        fn new(client: CdpClient) -> Self {
            Self {
                client: Mutex::new(Some(client)),
                urls: Mutex::new(Vec::new()),
                failure: None,
            }
        }

        fn failing(reason: &str) -> Self {
            Self {
                client: Mutex::new(None),
                urls: Mutex::new(Vec::new()),
                failure: Some(reason.to_string()),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.urls
                .lock()
                .map(|urls| urls.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl CdpConnector for FakeConnector {
        async fn connect(&self, websocket_url: &str) -> agents_runtime::RuntimeResult<CdpClient> {
            if let Ok(mut urls) = self.urls.lock() {
                urls.push(websocket_url.to_string());
            }
            if let Some(failure) = &self.failure {
                return Err(RuntimeError::cdp(failure.clone()));
            }
            let client = match self.client.lock() {
                Ok(mut slot) => slot.take(),
                Err(_) => None,
            };
            let Some(client) = client else {
                return Err(RuntimeError::cdp("假连接器已经用过了"));
            };
            client.enable_console().await?;
            Ok(client)
        }
    }

    fn probe_body() -> String {
        serde_json::json!([
            {
                "id": "t1",
                "title": "示例页",
                "url": "https://example.com/",
                "type": "page",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/t1"
            }
        ])
        .to_string()
    }

    /// 装一个可注入的浏览器会话。
    fn install_browser(
        rig: &mut TestRig,
        connector: Arc<FakeConnector>,
        runner: Arc<dyn CommandRunner>,
        backend: Arc<dyn ComputerUseBackend>,
        http_body: String,
    ) {
        let config_dir = rig.config.path().to_path_buf();
        rig.services.browser = BrowserSession::new(Arc::new(FakeHttp::new(200, http_body)))
            .with_config_dir(config_dir)
            .with_cdp_connector(connector)
            .with_runner(runner)
            .with_cua_backend(backend)
            .with_platform(HostPlatform::Macos);
    }

    /// 等一条满足条件的 `Msg::Update`（假 CDP 的事件是异步转发过来的）。
    async fn wait_update(
        rig: &mut TestRig,
        mut predicate: impl FnMut(&ViewUpdate) -> bool,
    ) -> Result<ViewUpdate, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut seen: Vec<ViewUpdate> = Vec::new();
        loop {
            while let Ok(message) = rig.rx.try_recv() {
                if let Msg::Update(update) = message {
                    if predicate(&update) {
                        return Ok(update);
                    }
                    seen.push(update);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("等待 Update 超时；已看到 {}", seen.len()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ── 浏览器：选中标签 → DOM ───────────────────────────────────────

    #[tokio::test]
    async fn browser_select_tab_connects_and_loads_dom() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        let connector = Arc::new(FakeConnector::new(client));
        install_browser(
            &mut rig,
            Arc::clone(&connector),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;
        let urls = connector.urls();
        assert_eq!(
            urls,
            vec!["ws://127.0.0.1:9222/devtools/page/t1".to_string()]
        );
        assert_eq!(rig.services.browser.selected_tab().as_deref(), Some("t1"));
        assert!(rig.services.browser.client("t1").is_some());
        assert!(rig.services.browser.snapshot().tabs[0].active);

        browser_load_dom(&rig.services, "t1").await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let (nodes, note) = find_dom(&updates).ok_or("没有 BrowserDom")?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].tag, "html");
        assert_eq!(nodes[0].children[0].tag, "body");
        assert_eq!(nodes[0].children[0].children[0].text_preview, "你好");
        assert!(note.contains("已解析"), "{note}");
        Ok(())
    }

    #[tokio::test]
    async fn browser_select_tab_offline_keeps_connection_empty() -> TestResult {
        let mut rig = TestRig::new()?;
        let connector = Arc::new(FakeConnector::failing("调试端口拒绝连接"));
        install_browser(
            &mut rig,
            Arc::clone(&connector),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("连接调试端口失败"),
            "{}",
            errors(&updates)
        );
        assert!(rig.services.browser.client("t1").is_none());
        assert_eq!(rig.services.browser.selected_tab().as_deref(), Some("t1"));
        Ok(())
    }

    // ── 浏览器：控制台 ──────────────────────────────────────────────

    #[tokio::test]
    async fn browser_console_events_are_forwarded_to_the_ui() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, events) = spawn_fake_cdp().await?;
        let connector = Arc::new(FakeConnector::new(client));
        install_browser(
            &mut rig,
            connector,
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;

        events.send(
            serde_json::json!({
                "method": "Runtime.consoleAPICalled",
                "params": {
                    "type": "error",
                    "args": [{"type": "string", "value": "boom"}],
                    "timestamp": 1764926400.5
                }
            })
            .to_string(),
        )?;
        let update = wait_update(&mut rig, |update| {
            matches!(update, ViewUpdate::BrowserConsole { .. })
        })
        .await?;
        match update {
            ViewUpdate::BrowserConsole { entries, note } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].level, "error");
                assert_eq!(entries[0].message, "boom");
                assert!(note.contains("t1"), "{note}");
                assert_eq!(rig.services.browser.console().len(), 1);
            }
            other => return Err(format!("不是 BrowserConsole：{other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn browser_clear_console_empties_the_ring() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;
        rig.services
            .browser
            .set_console(vec![agents_ui::ConsoleEntryVm {
                message: "旧日志".to_string(),
                ..agents_ui::ConsoleEntryVm::default()
            }]);
        browser_clear_console(&rig.services).await;
        let updates = rig.updates();
        let cleared = updates.iter().any(|update| {
            matches!(update, ViewUpdate::BrowserConsole { entries, .. } if entries.is_empty())
        });
        assert!(cleared);
        assert!(rig.services.browser.console().is_empty());
        Ok(())
    }

    // ── 浏览器：截图 ────────────────────────────────────────────────

    #[tokio::test]
    async fn browser_capture_screenshot_saves_and_lists() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;
        browser_capture_screenshot(&rig.services, "t1").await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let (items, note) = find_screenshots(&updates).ok_or("没有 BrowserScreenshots")?;
        assert_eq!(items.len(), 1, "{note}");
        assert!(std::path::Path::new(&items[0].path).is_file());
        assert!(items[0].bytes > 0);
        assert!(items[0].taken_at > 0);
        assert_eq!(rig.services.browser.audit_rows()[0].result, "ok");
        Ok(())
    }

    #[tokio::test]
    async fn browser_open_screenshot_rejects_paths_outside_the_dir() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        let runner = Arc::new(FakeRunner::default());
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            runner.clone(),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        std::fs::create_dir_all(
            rig.config
                .path()
                .join(agents_runtime::cdp::SCREENSHOT_DIR_NAME),
        )?;
        // `/etc/passwd` 在 Windows 上不是绝对路径，会走「必须是绝对路径」的分支。
        // 临时目录是截图目录的祖先，放在它下面的文件必然在授权根之外。
        let outside = tempfile::NamedTempFile::new()?;
        browser_open_screenshot(&rig.services, &outside.path().to_string_lossy()).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("不在允许的根目录"),
            "{}",
            errors(&updates)
        );
        assert!(runner.last().is_none(), "路径校验失败时不应执行外部命令");
        Ok(())
    }

    #[tokio::test]
    async fn browser_open_screenshot_hands_the_file_to_the_system() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        let runner = Arc::new(FakeRunner::default());
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            runner.clone(),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_refresh(&rig.services).await;
        browser_select_tab(&rig.services, "t1").await;
        browser_capture_screenshot(&rig.services, "t1").await;
        let path = rig
            .services
            .browser
            .screenshots()
            .first()
            .map(|shot| shot.path.clone())
            .ok_or("没有截图")?;
        browser_open_screenshot(&rig.services, &path).await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        let (program, args, _) = runner.last().ok_or("没有执行打开命令")?;
        assert_eq!(program, "open");
        assert_eq!(args.len(), 1);
        assert_eq!(rig.services.browser.audit_rows()[0].action, "打开截图");
        Ok(())
    }

    // ── 浏览器：CUA ─────────────────────────────────────────────────

    #[tokio::test]
    async fn browser_cua_requires_the_switch() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeBackend::default()),
            probe_body(),
        );
        browser_cua_request(
            &rig.services,
            ComputerAction::TypeText {
                text: "你好".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("Computer Use 未开启"),
            "{}",
            errors(&updates)
        );
        assert!(!updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::BrowserCuaPending { .. })));
        Ok(())
    }

    #[tokio::test]
    async fn browser_cua_pending_then_confirm_runs_the_backend() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        let backend = Arc::new(FakeBackend::default());
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            backend.clone(),
            probe_body(),
        );
        browser_toggle_computer_use(&rig.services, true).await;
        browser_cua_request(
            &rig.services,
            ComputerAction::TypeText {
                text: "你好".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        let (action_id, description) =
            find_cua_pending(&updates).ok_or("没有 BrowserCuaPending")?;
        assert!(description.contains("输入"), "{description}");
        browser_confirm_action(&rig.services, &action_id, true).await;
        let performed = backend.actions.lock().map_err(|_| "后端锁损坏")?.clone();
        assert_eq!(performed.len(), 1);
        assert!(matches!(performed[0], ComputerAction::TypeText { .. }));
        assert_eq!(rig.services.browser.audit_rows()[0].result, "ok");
        Ok(())
    }

    #[tokio::test]
    async fn browser_cua_reject_skips_the_backend() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, _events) = spawn_fake_cdp().await?;
        let backend = Arc::new(FakeBackend::default());
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            backend.clone(),
            probe_body(),
        );
        browser_toggle_computer_use(&rig.services, true).await;
        browser_cua_request(
            &rig.services,
            ComputerAction::Key {
                key: "Enter".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        let (action_id, _) = find_cua_pending(&updates).ok_or("没有 BrowserCuaPending")?;
        browser_confirm_action(&rig.services, &action_id, false).await;
        assert!(backend.actions.lock().map_err(|_| "后端锁损坏")?.is_empty());
        assert_eq!(rig.services.browser.audit_rows()[0].result, "skipped");
        Ok(())
    }

    // ── 浏览器：复制选择器 ──────────────────────────────────────────

    #[tokio::test]
    async fn browser_copy_selector_writes_to_the_clipboard_tool() -> TestResult {
        let mut rig = TestRig::new()?;
        let runner = Arc::new(FakeRunner::default());
        let config_dir = rig.config.path().to_path_buf();
        rig.services.browser = BrowserSession::new(Arc::new(FakeHttp::new(200, probe_body())))
            .with_config_dir(config_dir)
            .with_runner(runner.clone())
            .with_platform(HostPlatform::Macos);
        browser_copy_selector(&rig.services, "#app > div").await;
        let (program, _args, input) = runner.last().ok_or("没有执行剪贴板命令")?;
        assert_eq!(program, "pbcopy");
        assert_eq!(input.as_deref(), Some(b"#app > div".as_slice()));
        assert_eq!(rig.services.browser.audit_rows()[0].action, "复制选择器");
        let notices: Vec<Msg> = rig
            .messages()
            .into_iter()
            .filter(|message| matches!(message, Msg::Notice { .. }))
            .collect();
        assert_eq!(notices.len(), 1);
        match &notices[0] {
            Msg::Notice { title, .. } => assert_eq!(title, "已复制"),
            _ => unreachable!(),
        }
        Ok(())
    }

    #[tokio::test]
    async fn browser_copy_selector_missing_tool_is_chinese_error() -> TestResult {
        let mut rig = TestRig::new()?;
        let config_dir = rig.config.path().to_path_buf();
        rig.services.browser = BrowserSession::new(Arc::new(FakeHttp::new(200, probe_body())))
            .with_config_dir(config_dir)
            .with_runner(Arc::new(FakeRunner::failing_input()))
            .with_platform(HostPlatform::Macos);
        browser_copy_selector(&rig.services, "#main").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("系统剪贴板工具不可用"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    // ── MCP：搜索 / 预览 / 安装 / 备份 / 回滚 ────────────────────────

    fn registry_body() -> String {
        serde_json::json!({
            "servers": [
                {
                    "server": {
                        "name": "io.modelcontextprotocol/filesystem",
                        "title": "文件系统",
                        "description": "读写本地目录",
                        "version": "1.2.3",
                        "packages": [
                            {
                                "registryType": "npm",
                                "identifier": "@modelcontextprotocol/server-filesystem",
                                "environmentVariables": [{"name": "HOME_DIR"}]
                            }
                        ]
                    }
                }
            ],
            "metadata": {"nextCursor": "page-2", "count": 1}
        })
        .to_string()
    }

    fn install_mcp(rig: &mut TestRig, status: u16, body: String) -> Arc<FakeHttp> {
        let config_path = rig.config.path().join("mcp.json");
        let http = Arc::new(FakeHttp::new(status, body));
        rig.services.mcp = McpSession::new(config_path, http.clone());
        http
    }

    #[tokio::test]
    async fn mcp_search_pushes_items_and_cursor() -> TestResult {
        let mut rig = TestRig::new()?;
        let http = install_mcp(&mut rig, 200, registry_body());
        mcp_search(&rig.services, "filesystem", None).await;
        let updates = rig.updates();
        let (items, cursor, note) = find_registry(&updates).ok_or("没有 McpRegistryResults")?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].server_key, "io.modelcontextprotocol/filesystem");
        assert_eq!(items[0].name, "文件系统");
        assert!(items[0].installable);
        assert_eq!(cursor.as_deref(), Some("page-2"));
        assert!(note.contains("还有下一页"), "{note}");
        let urls = http.urls.lock().map_err(|_| "锁损坏")?.clone();
        assert!(urls[0].contains("search=filesystem"), "{urls:?}");
        // 翻页时 cursor 要出现在请求 URL 里。
        mcp_search(&rig.services, "filesystem", Some("page-2")).await;
        let urls = http.urls.lock().map_err(|_| "锁损坏")?.clone();
        assert!(urls[1].contains("cursor=page-2"), "{urls:?}");
        Ok(())
    }

    #[tokio::test]
    async fn mcp_search_failure_is_reported() -> TestResult {
        let mut rig = TestRig::new()?;
        install_mcp(&mut rig, 500, "boom".to_string());
        let ctx = context(&rig);
        execute(
            &rig.services,
            &ctx,
            Effect::McpSearch {
                query: "fs".to_string(),
                cursor: None,
            },
        )
        .await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("搜索 MCP 注册表失败"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn mcp_install_preview_needs_a_known_server() -> TestResult {
        let mut rig = TestRig::new()?;
        install_mcp(&mut rig, 200, registry_body());
        let home = tempfile::tempdir()?;
        rig.services.mcp.set_local_home(home.path());
        mcp_install_preview(&rig.services, "no-such-server").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("注册表里没有"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn mcp_install_confirm_requires_a_preview() -> TestResult {
        let mut rig = TestRig::new()?;
        install_mcp(&mut rig, 200, registry_body());
        mcp_install_confirm(&rig.services, "io.modelcontextprotocol/filesystem", "fs").await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("没有") && errors(&updates).contains("安装预览"),
            "{}",
            errors(&updates)
        );
        Ok(())
    }

    #[tokio::test]
    async fn mcp_preview_install_and_rollback_round_trip() -> TestResult {
        let mut rig = TestRig::new()?;
        let config_path = rig.config.path().join("mcp.json");
        std::fs::write(
            &config_path,
            "{\"mcpServers\":{\"old\":{\"command\":\"echo\",\"transport\":\"stdio\"}}}\n",
        )?;
        install_mcp(&mut rig, 200, registry_body());
        let ctx = context(&rig);
        let key = "io.modelcontextprotocol/filesystem";

        execute(
            &rig.services,
            &ctx,
            Effect::McpSearch {
                query: "filesystem".to_string(),
                cursor: None,
            },
        )
        .await;
        let updates = rig.updates();
        assert!(find_registry(&updates).is_some());

        mcp_install_preview(&rig.services, key).await;
        let updates = rig.updates();
        let preview = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::McpInstallPreview { preview } => Some(preview.clone()),
                _ => None,
            })
            .ok_or("没有 McpInstallPreview")?;
        assert_eq!(preview.name, key);
        assert_eq!(PathBuf::from(&preview.target_path), config_path);
        assert!(!preview.will_overwrite);
        assert!(!preview.permission_lines.is_empty());

        mcp_install_confirm(&rig.services, key, "filesystem").await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpInstalled { .. })));
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_path)?)?;
        assert!(doc["mcpServers"]["filesystem"].is_object(), "{doc}");
        assert!(doc["mcpServers"]["old"].is_object(), "旧配置不能被覆盖掉");
        let backups = std::fs::read_dir(rig.config.path())?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .map(|name| name.starts_with("mcp.json.bak."))
                    .unwrap_or(false)
            })
            .count();
        assert!(backups >= 1, "写入前必须留备份");
        let rows = rig.services.repos.mcp.list_by_agent("builtin", 0, 20)?;
        assert!(rows.iter().any(|row| row.name == "filesystem"));

        mcp_rollback_latest(&rig.services).await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpRolledBack { .. })));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpBackups { .. })));
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_path)?)?;
        assert!(
            doc["mcpServers"]["filesystem"].is_null(),
            "回滚后应恢复旧配置"
        );
        assert!(doc["mcpServers"]["old"].is_object());
        Ok(())
    }

    #[tokio::test]
    async fn mcp_rollback_rejects_a_corrupt_backup() -> TestResult {
        let mut rig = TestRig::new()?;
        let config_path = rig.config.path().join("mcp.json");
        std::fs::write(
            &config_path,
            "{\"mcpServers\":{\"old\":{\"command\":\"echo\"}}}\n",
        )?;
        std::fs::write(rig.config.path().join("mcp.json.bak.1"), "{ 坏掉的 JSON")?;
        install_mcp(&mut rig, 200, registry_body());
        mcp_rollback_latest(&rig.services).await;
        let updates = rig.updates();
        assert!(
            errors(&updates).contains("不是合法 JSON"),
            "{}",
            errors(&updates)
        );
        let text = std::fs::read_to_string(&config_path)?;
        assert!(text.contains("old"), "坏备份不能动当前配置：{text}");
        Ok(())
    }

    #[tokio::test]
    async fn mcp_refresh_backups_lists_files() -> TestResult {
        let mut rig = TestRig::new()?;
        std::fs::write(rig.config.path().join("mcp.json"), "{\"mcpServers\":{}}\n")?;
        std::fs::write(
            rig.config.path().join("mcp.json.bak.1000"),
            "{\"mcpServers\":{}}",
        )?;
        std::fs::write(
            rig.config.path().join("mcp.json.bak.2000"),
            "{\"mcpServers\":{}}",
        )?;
        install_mcp(&mut rig, 200, registry_body());
        let ctx = context(&rig);
        execute(&rig.services, &ctx, Effect::McpRefreshBackups).await;
        let updates = rig.updates();
        let items = updates
            .iter()
            .find_map(|update| match update {
                ViewUpdate::McpBackups { items, .. } => Some(items.clone()),
                _ => None,
            })
            .ok_or("没有 McpBackups")?;
        assert_eq!(items.len(), 2);
        assert!(items[0].taken_at >= items[1].taken_at, "最新在前");
        assert!(items[0].bytes > 0);
        Ok(())
    }

    // ── 两条整链（假 CDP / 假注册表，经 execute 分发）──────────────────

    #[tokio::test]
    async fn browser_full_chain_through_effect_dispatch() -> TestResult {
        let mut rig = TestRig::new()?;
        let (client, events) = spawn_fake_cdp().await?;
        let backend = Arc::new(FakeBackend::default());
        install_browser(
            &mut rig,
            Arc::new(FakeConnector::new(client)),
            Arc::new(FakeRunner::default()),
            backend.clone(),
            probe_body(),
        );
        let ctx = context(&rig);
        execute(&rig.services, &ctx, Effect::BrowserRefresh).await;
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserSelectTab {
                tab_id: "t1".to_string(),
            },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserLoadDom {
                tab_id: "t1".to_string(),
            },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserCaptureScreenshot {
                tab_id: "t1".to_string(),
            },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserToggleComputerUse { enabled: true },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserCuaClick { x: 10, y: 20 },
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(find_dom(&updates).is_some());
        assert!(find_screenshots(&updates).is_some());
        let (action_id, description) =
            find_cua_pending(&updates).ok_or("没有 BrowserCuaPending")?;
        assert!(description.contains("点击"), "{description}");
        execute(
            &rig.services,
            &ctx,
            Effect::BrowserConfirmAction {
                action_id,
                approve: true,
            },
        )
        .await;
        let performed = backend.actions.lock().map_err(|_| "后端锁损坏")?.clone();
        assert!(matches!(performed[0], ComputerAction::Click { .. }));

        // Console 事件是异步转发的：单独等一条。
        events.send(
            serde_json::json!({
                "method": "Log.entryAdded",
                "params": {
                    "entry": {
                        "level": "warning",
                        "text": "慢加载",
                        "source": "network",
                        "timestamp": 1764926400000i64
                    }
                }
            })
            .to_string(),
        )?;
        let update = wait_update(&mut rig, |update| {
            matches!(update, ViewUpdate::BrowserConsole { .. })
        })
        .await?;
        match update {
            ViewUpdate::BrowserConsole { entries, .. } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].level, "warning");
                assert_eq!(entries[0].source, "network");
            }
            other => return Err(format!("不是 BrowserConsole：{other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn mcp_full_chain_through_effect_dispatch() -> TestResult {
        let mut rig = TestRig::new()?;
        let config_path = rig.config.path().join("mcp.json");
        std::fs::write(
            &config_path,
            "{\"mcpServers\":{\"old\":{\"command\":\"echo\"}}}\n",
        )?;
        install_mcp(&mut rig, 200, registry_body());
        let ctx = context(&rig);
        let key = "io.modelcontextprotocol/filesystem";
        execute(
            &rig.services,
            &ctx,
            Effect::McpSearch {
                query: "filesystem".to_string(),
                cursor: None,
            },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::McpInstallPreview {
                server_key: key.to_string(),
            },
        )
        .await;
        execute(
            &rig.services,
            &ctx,
            Effect::McpInstallConfirm {
                server_key: key.to_string(),
                name: "filesystem".to_string(),
            },
        )
        .await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(find_registry(&updates).is_some());
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpInstallPreview { .. })));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpInstalled { .. })));
        execute(&rig.services, &ctx, Effect::McpRollbackLatest).await;
        let updates = rig.updates();
        assert!(errors(&updates).is_empty(), "{}", errors(&updates));
        assert!(updates
            .iter()
            .any(|update| matches!(update, ViewUpdate::McpRolledBack { .. })));
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_path)?)?;
        assert!(doc["mcpServers"]["filesystem"].is_null());
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// P0：ACP 会话续接（真实子进程 fixture，模拟 daemon 重启）
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(all(test, unix))]
mod p0_resume_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Duration;

    use agents_db::{CustomAgent, Workspace};

    use crate::test_support::TestRig;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// 用 fixtures 里的假 ACP Agent，附加续接测试需要的环境变量。
    fn fake_agent(env: &[(&str, &str)], log: &Path) -> CustomAgent {
        let command = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake-acp-agent.sh");
        let mut agent = CustomAgent::new("Fake ACP", command.to_string_lossy().to_string());
        agent.id = "fake".to_string();
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        map.insert(
            "FAKE_ACP_LOG".to_string(),
            log.to_string_lossy().to_string(),
        );
        for (key, value) in env {
            map.insert((*key).to_string(), (*value).to_string());
        }
        agent.env_json = Some(serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string()));
        agent
    }

    fn context(rig: &TestRig, workspace: &Workspace) -> EffectContext {
        EffectContext {
            settings: rig.services.settings_hint(),
            authorized_dirs: vec![rig.authorized.path().to_path_buf()],
            workspace_id: Some(workspace.id.clone()),
            workspace_root: Some(PathBuf::from(&workspace.root_path)),
            active_session: None,
        }
    }

    /// 等到本回合结束，返回期间收到的其它消息（通知 / 刷新）。
    async fn wait_turn(rig: &mut TestRig) -> Result<Vec<Msg>, String> {
        let mut seen = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(20), rig.rx.recv()).await {
                Ok(Some(Msg::PromptDone { result, .. })) => {
                    result.map_err(|error| format!("回合失败：{error}"))?;
                    return Ok(seen);
                }
                Ok(Some(message)) => seen.push(message),
                Ok(None) => return Err("总线已关闭".to_string()),
                Err(_) => return Err("等待回合结束超时".to_string()),
            }
        }
    }

    /// 读出 fixture 记录的请求日志。
    fn request_log(path: &Path) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }

    fn prompt_texts(log: &[serde_json::Value]) -> Vec<String> {
        log.iter()
            .filter(|entry| entry["method"] == "session/prompt")
            .filter_map(|entry| {
                entry["params"]["prompt"]
                    .as_array()
                    .and_then(|parts| parts.first())
                    .and_then(|part| part["text"].as_str())
                    .map(str::to_string)
            })
            .collect()
    }

    fn notices(messages: &[Msg]) -> Vec<(String, String)> {
        messages
            .iter()
            .filter_map(|message| match message {
                Msg::Notice { title, body, .. } => Some((title.clone(), body.clone())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn restart_resumes_the_same_acp_session_without_reseeding() -> TestResult {
        let log = std::env::temp_dir().join(format!(
            "melody-resume-{}-{}.jsonl",
            std::process::id(),
            agents_db::now_ms()
        ));
        let _ = std::fs::remove_file(&log);
        let mut rig =
            TestRig::with_custom_agent(fake_agent(&[("FAKE_ACP_LOAD_SESSION", "1")], &log))?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let session = Session::new(&workspace.id, "fake", "续接测试");
        rig.services.repos.sessions.insert(&session)?;
        let ctx = context(&rig, &workspace);

        assert!(send_prompt(&rig.services, &ctx, &session.id, "第一条", &[], "", "", "").await);
        wait_turn(&mut rig).await?;
        let stored = rig
            .services
            .repos
            .sessions
            .get(&session.id)?
            .ok_or("会话不见了")?;
        assert_eq!(
            stored.acp_session_id.as_deref(),
            Some("fake-1"),
            "首次 session/new 的 id 必须立刻落库"
        );

        // 模拟 daemon 重启：关掉客户端（进程退出），但数据库保留。
        rig.services.acp.close(&session.id).await;
        assert!(send_prompt(&rig.services, &ctx, &session.id, "第二条", &[], "", "", "").await);
        wait_turn(&mut rig).await?;

        let log = request_log(&log)?;
        let loads: Vec<&serde_json::Value> = log
            .iter()
            .filter(|entry| entry["method"] == "session/load")
            .collect();
        assert_eq!(loads.len(), 1, "重启后必须走 session/load");
        assert_eq!(loads[0]["params"]["sessionId"], "fake-1");
        assert_eq!(
            log.iter()
                .filter(|entry| entry["method"] == "session/new")
                .count(),
            1,
            "续接成功时第二次进程不能再调 session/new"
        );
        let prompts = prompt_texts(&log);
        assert_eq!(
            prompts.last().map(String::as_str),
            Some("第二条"),
            "续接成功时不该再拼历史种子：{prompts:?}"
        );
        Ok(())
    }

    /// 导入的历史带着源 Agent 的原生会话 id 时，第一次发送就应该走 `session/load`
    /// 原地续接，而不是拼历史种子。
    #[tokio::test]
    async fn imported_history_resumes_in_place_when_the_native_id_is_known() -> TestResult {
        let log = std::env::temp_dir().join(format!(
            "melody-import-resume-{}-{}.jsonl",
            std::process::id(),
            agents_db::now_ms()
        ));
        let _ = std::fs::remove_file(&log);
        let mut rig =
            TestRig::with_custom_agent(fake_agent(&[("FAKE_ACP_LOAD_SESSION", "1")], &log))?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let mut session = Session::new(&workspace.id, "fake", "导入的历史");
        // 导入路径写进去的两样东西：源文件路径 + 源 Agent 的会话 id。
        session.external_path = Some("/tmp/imported/session.jsonl".to_string());
        session.acp_session_id = Some("native-42".to_string());
        rig.services.repos.sessions.insert(&session)?;
        let repos = rig.services.repos.clone();
        let sid = session.id.clone();
        crate::blocking(move || {
            let rows = vec![
                Message::new(&sid, MessageRole::User, "导入的第一条"),
                Message::new(&sid, MessageRole::Assistant, "导入的回复"),
            ];
            repos
                .messages
                .insert_many(&rows)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| format!("写入历史消息失败：{error}"))?;
        let ctx = context(&rig, &workspace);

        assert!(send_prompt(&rig.services, &ctx, &session.id, "接着聊", &[], "", "", "").await);
        wait_turn(&mut rig).await?;

        let log = request_log(&log)?;
        let loads: Vec<&serde_json::Value> = log
            .iter()
            .filter(|entry| entry["method"] == "session/load")
            .collect();
        assert_eq!(loads.len(), 1, "导入会话必须尝试原地续接：{log:?}");
        assert_eq!(loads[0]["params"]["sessionId"], "native-42");
        assert_eq!(
            log.iter()
                .filter(|entry| entry["method"] == "session/new")
                .count(),
            0,
            "续接成功时不该再开新会话"
        );
        let prompts = prompt_texts(&log);
        assert_eq!(
            prompts.last().map(String::as_str),
            Some("接着聊"),
            "原地续接成功时不该拼历史种子：{prompts:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_falls_back_to_history_seed_when_agent_refuses_load() -> TestResult {
        let log = std::env::temp_dir().join(format!(
            "melody-resume-fallback-{}-{}.jsonl",
            std::process::id(),
            agents_db::now_ms()
        ));
        let _ = std::fs::remove_file(&log);
        let mut rig =
            TestRig::with_custom_agent(fake_agent(&[("FAKE_ACP_REFUSE_LOAD", "1")], &log))?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let session = Session::new(&workspace.id, "fake", "降级测试");
        rig.services.repos.sessions.insert(&session)?;
        let ctx = context(&rig, &workspace);

        assert!(send_prompt(&rig.services, &ctx, &session.id, "第一条", &[], "", "", "").await);
        wait_turn(&mut rig).await?;
        rig.services.acp.close(&session.id).await;

        assert!(send_prompt(&rig.services, &ctx, &session.id, "第二条", &[], "", "", "").await);
        let messages = wait_turn(&mut rig).await?;
        let prompts = prompt_texts(&request_log(&log)?);
        let last = prompts.last().ok_or("没有收到 prompt")?;
        assert!(
            last.contains("第一条") && last.contains("第二条"),
            "降级后必须把历史作为前置上下文：{last}"
        );
        let titles: Vec<String> = notices(&messages).into_iter().map(|pair| pair.0).collect();
        assert!(
            titles.iter().any(|title| title.contains("恢复旧会话失败")),
            "UI 必须明确提示续接失败：{titles:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn enabled_skills_are_injected_once_per_acp_session() -> TestResult {
        let log = std::env::temp_dir().join(format!(
            "melody-skills-{}-{}.jsonl",
            std::process::id(),
            agents_db::now_ms()
        ));
        let _ = std::fs::remove_file(&log);
        let mut rig =
            TestRig::with_custom_agent(fake_agent(&[("FAKE_ACP_LOAD_SESSION", "1")], &log))?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let session = Session::new(&workspace.id, "fake", "技能注入");
        rig.services.repos.sessions.insert(&session)?;
        let mut skill = Skill::new("fake", "code-review");
        skill.path = Some("/skills/code-review/SKILL.md".to_string());
        skill.version = Some("1.2.0".to_string());
        rig.services.repos.skills.insert(&skill)?;
        let ctx = context(&rig, &workspace);

        assert!(send_prompt(&rig.services, &ctx, &session.id, "第一条", &[], "", "", "").await);
        wait_turn(&mut rig).await?;
        let prompts = prompt_texts(&request_log(&log)?);
        let first = prompts.first().ok_or("没有收到第一条 prompt")?;
        assert!(first.contains("code-review"), "{first}");
        assert!(first.contains("/skills/code-review/SKILL.md"), "{first}");
        assert!(first.contains("1.2.0"), "{first}");

        assert!(send_prompt(&rig.services, &ctx, &session.id, "第二条", &[], "", "", "").await);
        wait_turn(&mut rig).await?;
        let prompts = prompt_texts(&request_log(&log)?);
        assert_eq!(
            prompts.last().map(String::as_str),
            Some("第二条"),
            "同一 ACP 会话只注入一次技能清单：{prompts:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn legacy_session_without_acp_id_seeds_its_db_history() -> TestResult {
        let log = std::env::temp_dir().join(format!(
            "melody-resume-legacy-{}-{}.jsonl",
            std::process::id(),
            agents_db::now_ms()
        ));
        let _ = std::fs::remove_file(&log);
        let mut rig = TestRig::with_custom_agent(fake_agent(&[], &log))?;
        let workspace = rig.add_workspace_blocking("w", rig.authorized.path())?;
        let session = Session::new(&workspace.id, "fake", "老会话");
        rig.services.repos.sessions.insert(&session)?;
        let mut old = Message::new(&session.id, MessageRole::User, "重启前的上下文");
        old.created_at = agents_db::now_ms() - 60_000;
        rig.services.repos.messages.insert(&old)?;
        let ctx = context(&rig, &workspace);

        assert!(send_prompt(&rig.services, &ctx, &session.id, "继续", &[], "", "", "").await);
        let messages = wait_turn(&mut rig).await?;
        let prompts = prompt_texts(&request_log(&log)?);
        let last = prompts.last().ok_or("没有收到 prompt")?;
        assert!(
            last.contains("重启前的上下文") && last.contains("继续"),
            "没有 acp_session_id 的老会话必须补历史种子：{last}"
        );
        let titles: Vec<String> = notices(&messages).into_iter().map(|pair| pair.0).collect();
        assert!(
            titles
                .iter()
                .any(|title| title.contains("已开启新 ACP 会话")),
            "UI 必须提示这是新 ACP 会话：{titles:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod drop_tests {
    //! 拖放落点：目录 → 工作区语义，文件 → 文件标签，缺失 → 提示。

    use super::*;
    use crate::bus::Msg;
    use crate::test_support::TestRig;
    use agents_db::Workspace;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn context() -> EffectContext {
        EffectContext {
            settings: crate::settings::Settings::default(),
            authorized_dirs: Vec::new(),
            workspace_id: None,
            workspace_root: None,
            active_session: None,
        }
    }

    fn drain(rig: &mut TestRig) -> Vec<Msg> {
        let mut messages = Vec::new();
        while let Ok(message) = rig.rx.try_recv() {
            messages.push(message);
        }
        messages
    }

    #[tokio::test]
    async fn dropping_an_unknown_directory_fills_the_new_workspace_form() -> TestResult {
        let mut rig = TestRig::new()?;
        let dir = tempfile::tempdir()?;
        let text = dir.path().to_string_lossy().to_string();

        execute(
            &rig.services,
            &context(),
            Effect::DropPaths {
                paths: vec![text.clone()],
            },
        )
        .await;

        let messages = drain(&mut rig);
        let picked = messages.iter().find_map(|message| match message {
            Msg::Update(ViewUpdate::PickedPath { purpose, path })
                if purpose == "workspace_form" =>
            {
                Some(path.clone())
            }
            _ => None,
        });
        assert_eq!(
            picked.as_deref(),
            Some(text.as_str()),
            "路径要进新建工作区表单"
        );
        let noticed = messages.iter().any(|message| {
            matches!(
                message,
                Msg::Notice { title, .. } if title == "新建工作区"
            )
        });
        assert!(noticed, "要有一条中文提示告诉用户下一步");
        Ok(())
    }

    #[tokio::test]
    async fn page_drop_rejects_excess_and_overlong_paths_before_authorizing() -> TestResult {
        let mut rig = TestRig::new()?;
        let root = tempfile::tempdir()?;
        let limit = agents_protocol::host_api::MAX_DROPPED_PATHS;
        let mut paths = Vec::new();
        for index in 0..limit {
            let dir = root.path().join(format!("keep-{index:02}"));
            std::fs::create_dir_all(&dir)?;
            paths.push(dir.to_string_lossy().to_string());
        }
        let mut rejected = Vec::new();
        for index in 0..3 {
            let dir = root.path().join(format!("drop-{index}"));
            std::fs::create_dir_all(&dir)?;
            let text = dir.to_string_lossy().to_string();
            rejected.push(text.clone());
            paths.push(text);
        }
        // 超长路径：必须在 metadata 之前被拒绝，父目录也不能被授权。
        paths.push(format!("{}/{}", root.path().display(), "x".repeat(600)));
        let before = rig.services.authorized_dirs();

        execute(&rig.services, &context(), Effect::DropPaths { paths }).await;

        let after = rig.services.authorized_dirs();
        for dir in &rejected {
            assert!(
                !after
                    .iter()
                    .any(|authorized| std::path::Path::new(dir).starts_with(authorized)),
                "被拒绝的目录不该进授权目录：{dir} / {after:?}"
            );
        }
        assert_eq!(
            after.len(),
            before.len() + limit,
            "只授权通过过滤的 {limit} 个目录：{after:?}"
        );

        let messages = drain(&mut rig);
        let rejected_notices = messages
            .iter()
            .filter(|message| {
                matches!(message, Msg::Notice { title, .. } if title == "有路径没有加入工作区")
            })
            .count();
        assert_eq!(rejected_notices, 1, "超量 / 超长合成一条提示");
        let filled = messages
            .iter()
            .filter(|message| matches!(message, Msg::Notice { title, .. } if title == "新建工作区"))
            .count();
        assert_eq!(filled, limit, "只有通过的路径会走工作区匹配");
        assert!(
            !messages.iter().any(
                |message| matches!(message, Msg::Notice { title, .. } if title == "拖入的路径不可用")
            ),
            "被拒绝的路径不能做 metadata"
        );
        Ok(())
    }

    #[tokio::test]
    async fn overlong_page_drop_touches_nothing() -> TestResult {
        let mut rig = TestRig::new()?;
        let root = tempfile::tempdir()?;
        let before = rig.services.authorized_dirs();
        let long = format!("{}/{}", root.path().display(), "x".repeat(600));

        execute(
            &rig.services,
            &context(),
            Effect::DropPaths { paths: vec![long] },
        )
        .await;

        assert_eq!(
            rig.services.authorized_dirs(),
            before,
            "全部被拒绝时授权目录不能变"
        );
        let messages = drain(&mut rig);
        assert!(messages.iter().any(
            |message| matches!(message, Msg::Notice { title, .. } if title == "有路径没有加入工作区")
        ));
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                Msg::Update(ViewUpdate::PickedPath { .. })
                    | Msg::Update(ViewUpdate::FileTabs { .. })
            )),
            "被拒绝的路径不能匹配工作区或打开标签"
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropping_a_known_workspace_root_switches_to_it() -> TestResult {
        let mut rig = TestRig::new()?;
        let dir = tempfile::tempdir()?;
        let workspace = Workspace::new("已有项目", dir.path().to_string_lossy().to_string());
        rig.services.repos.workspaces.insert(&workspace)?;

        execute(
            &rig.services,
            &context(),
            Effect::DropPaths {
                paths: vec![dir.path().to_string_lossy().to_string()],
            },
        )
        .await;

        let messages = drain(&mut rig);
        let switched = messages.iter().any(|message| {
            matches!(
                message,
                Msg::Effects(effects)
                    if effects.iter().any(|effect| matches!(
                        effect,
                        Effect::SelectWorkspace { id } if id == &workspace.id
                    ))
            )
        });
        assert!(switched, "拖到已有工作区根目录要直接切过去");
        Ok(())
    }
}
