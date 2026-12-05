//! 主循环状态机。
//!
//! `App` 是**唯一**持有可变状态的地方：UI 状态机、设置快照、流式 Turn 缓冲、
//! 工作区缓存都在这里。所有后台任务通过 [`Msg`] 把结果送回主循环，主循环再
//! 决定「更新 UI → 推补丁 / 整树」。这样做的直接好处是：
//!
//! - 不存在「两个 effect 同时改 `sessions`」的竞态，不需要给 UI 加锁；
//! - 每个 UI 变化的补丁顺序与消息到达顺序一致，宿主不会看到倒放的增量；
//! - 停机时只要停掉主循环，剩下的后台任务最多再发几条消息就自然结束。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agents_acp::{RpcId, SessionEvent, ToolCall};
use agents_db::{Session, SessionStatus, Skill, SyncConfig, Workspace};
use agents_protocol::{LogLevel, PluginFrame, SettingsValues, UiEvent, ViewNode};
use agents_ui::{
    option, AgentsView, Effect, PermissionOptionVm, PermissionVm, TokenSummaryVm, UsageToday,
    ViewUpdate,
};

use crate::bus::{Msg, ReloadWhat, Services};
use crate::convert;
use crate::files;
use crate::paths::Guard;
use crate::settings::{
    schema, Settings, KEY_ENABLE_LOCAL_SERVER, KEY_LOCAL_SERVER_PORT, KEY_TERMINAL_SHELL,
};
use crate::sink::Publisher;

/// 流式增量的合批阈值（字节）。
const DELTA_FLUSH_BYTES: usize = 16 * 1024;
/// 流式增量的合批间隔。
const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
/// 默认加载的消息条数（累积窗口的第一页）。
///
/// 从 200 降到 20 是 P0：30 条 50 KiB 的消息就足以让整树越过 1 MiB 单帧上限，
/// 宿主会**静默丢帧** —— 对话页看起来「突然空白」。小窗口 + 显式「加载更早」
/// 把每次发送的体积压在预算内。
pub const MESSAGE_PAGE: i64 = 20;
/// 累积窗口最多翻到第几页（20 / 40 / 60 条）。
pub const MESSAGE_PAGE_LIMIT: u32 = 3;
/// 启动时加载的会话条数上限。
pub const SESSION_PAGE: i64 = 200;
/// 一条消息正文的字节上限（与 UI 的裁剪保持一致）。
pub const MESSAGE_CONTENT_LIMIT: usize = 12 * 1024;
/// 一条消息思考过程的字节上限。
pub const MESSAGE_THINKING_LIMIT: usize = 6 * 1024;
/// 一条消息最多展示几张工具卡。
pub const MESSAGE_TOOL_LIMIT: usize = 6;
/// 整树编码后的软预算：超过就丢最旧的消息，而不是让宿主丢掉整帧。
const VIEW_BUDGET_BYTES: usize = 900 * 1024;
/// 增量补丁的软预算：超过就退回整树（整树仍会走预算裁剪）。
const PATCH_BUDGET_BYTES: usize = 48 * 1024;
/// Token 趋势的天数。
const TOKEN_TREND_DAYS: i64 = 30;

/// 一个进行中的回合。
#[derive(Debug, Default)]
pub struct TurnState {
    /// 助手消息 id（流式补丁的定位键）。
    pub message_id: String,
    /// 已累积正文。
    pub content: String,
    /// 已累积思考。
    pub thinking: String,
    /// 工具调用（按出现顺序）。
    pub tool_calls: Vec<agents_ui::ToolCallVm>,
    /// 输入 token。
    pub input_tokens: u64,
    /// 输出 token。
    pub output_tokens: u64,
    /// 缓存读。
    pub cache_read: u64,
    /// 缓存写。
    pub cache_write: u64,
    /// 待冲刷正文。
    pub pending_content: String,
    /// 待冲刷思考。
    pub pending_thinking: String,
    /// 是否已挂了一个 50ms 定时器。
    pub flush_scheduled: bool,
}

impl TurnState {
    fn new(message_id: String) -> Self {
        Self {
            message_id,
            ..Self::default()
        }
    }

    fn upsert_tool(&mut self, call: agents_ui::ToolCallVm) {
        if let Some(existing) = self
            .tool_calls
            .iter_mut()
            .find(|existing| existing.id == call.id)
        {
            *existing = call;
        } else {
            self.tool_calls.push(call);
        }
    }

    fn billable_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
}

/// Effect 执行快照。
///
/// 后台任务不能借用 `App`，所以在派发那一刻把「当前工作区、授权目录、设置」
/// 拷一份出去。这份快照只影响「从哪里开始」；执行结果仍以数据库为准。
#[derive(Debug, Clone)]
pub struct EffectContext {
    /// 当前设置。
    pub settings: Settings,
    /// 授权目录（环境 + start 帧的并集）。
    pub authorized_dirs: Vec<PathBuf>,
    /// 当前工作区 id。
    pub workspace_id: Option<String>,
    /// 当前工作区根目录。
    pub workspace_root: Option<PathBuf>,
    /// 当前活动会话。
    pub active_session: Option<String>,
}

/// 某个会话最近一次发送的消息窗口。
///
/// 预算裁剪需要「从最旧一条开始丢」的能力，而 `AgentsView` 只接受整体替换，
/// 因此在 daemon 侧保留一份窗口副本：丢一条 → 用剩下的重新 apply 一次。
#[derive(Debug, Clone)]
struct MessageSnapshot {
    /// 当前的累积页码。
    page: u32,
    /// 窗口里的消息（旧 → 新）。
    messages: Vec<agents_ui::MessageVm>,
    /// 是否还有更早的消息。
    has_more: bool,
}

/// 主循环状态。
pub struct App {
    services: Services,
    publisher: Publisher,
    settings: Settings,
    ui: AgentsView,
    authorized_dirs: Vec<PathBuf>,
    workspaces: Vec<Workspace>,
    sessions: Vec<Session>,
    selected_workspace: Option<String>,
    turns: HashMap<String, TurnState>,
    /// 会话 → 最近一次发送的消息窗口。
    message_snapshots: HashMap<String, MessageSnapshot>,
    started: bool,
    /// 停机请求（主循环看到后走优雅停机）。
    pub exit_requested: bool,
}

impl App {
    /// 新建（此时还没有 `start` 帧，设置用默认值）。
    pub fn new(services: Services, publisher: Publisher) -> Self {
        let settings = Settings::default();
        let ui = AgentsView::new(settings.values().clone(), schema());
        Self {
            authorized_dirs: services.env.authorized_dirs().to_vec(),
            services,
            publisher,
            settings,
            ui,
            workspaces: Vec::new(),
            sessions: Vec::new(),
            selected_workspace: None,
            turns: HashMap::new(),
            message_snapshots: HashMap::new(),
            started: false,
            exit_requested: false,
        }
    }

    // ── 输出 ───────────────────────────────────────────────────────────

    fn publish(&self, frame: &PluginFrame) {
        if let Err(error) = self.publisher.publish(frame) {
            self.publisher.log_error(error.describe());
        }
    }

    /// 整树重发（带预算裁剪）。
    ///
    /// 超过 [`VIEW_BUDGET_BYTES`] 时从**当前会话最旧一条**开始丢消息，丢到装得下
    /// 为止；确实丢过就顺手把「只显示了最近 N 条」告诉用户。绝不静默丢帧 ——
    /// 宿主那边看到的就是一块空白，比一条明确的提示糟得多。
    fn push_view(&mut self) {
        let mut dropped: Option<(String, usize)> = None;
        loop {
            let view = self.ui.render();
            let size = encoded_view_size(&view);
            if size <= VIEW_BUDGET_BYTES {
                if self
                    .publisher
                    .publish(&PluginFrame::ViewReplaced { view })
                    .is_err()
                {
                    // 超限的视图不能写半帧；记录错误并用一条日志帧告诉宿主。
                    eprintln!("melody.agents：整树视图超过单帧上限，已丢弃本次推送");
                    let _ = self.publisher.publish(&PluginFrame::Log {
                        level: LogLevel::Error,
                        message: "视图树超过 1 MiB 单帧上限，已跳过本次整树推送".to_string(),
                    });
                }
                break;
            }
            let Some(session_id) = self.trim_oldest_message() else {
                // 没有可丢的消息：此时只能报错，不能再静默丢帧。
                let message = format!(
                    "视图树编码后仍有 {size} 字节，超过单帧预算（{} KiB）；\
                     已跳过本次推送，请用搜索定位更早内容",
                    VIEW_BUDGET_BYTES / 1024
                );
                eprintln!("melody.agents：{message}");
                let _ = self.publisher.publish(&PluginFrame::Log {
                    level: LogLevel::Error,
                    message: message.clone(),
                });
                break;
            };
            dropped.get_or_insert((session_id, 0)).1 += 1;
        }
        if let Some((session_id, count)) = dropped {
            let remaining = self
                .message_snapshots
                .get(&session_id)
                .map(|snapshot| snapshot.messages.len())
                .unwrap_or(0);
            self.apply_update(ViewUpdate::Error {
                message: format!(
                    "会话过长，已只显示最近 {remaining} 条（为装进 1 MiB 单帧丢掉了 {count} 条），\
                     请用搜索定位更早内容"
                ),
            });
        }
    }

    /// 从当前会话的窗口里丢一条最旧的消息并重新应用；没有可丢的返回 `None`。
    fn trim_oldest_message(&mut self) -> Option<String> {
        let session_id = self
            .ui
            .active_session_id()
            .map(str::to_string)
            .or_else(|| {
                self.message_snapshots
                    .keys()
                    .next()
                    .map(|id| id.to_string())
            })?;
        let snapshot = self.message_snapshots.get_mut(&session_id)?;
        if snapshot.messages.is_empty() {
            return None;
        }
        snapshot.messages.remove(0);
        snapshot.has_more = false;
        let page = snapshot.page;
        let messages = snapshot.messages.clone();
        let _ = self.ui.apply(ViewUpdate::MessagesPage {
            session_id: session_id.clone(),
            page,
            messages,
            has_more: false,
        });
        Some(session_id)
    }

    /// 带视图的成功应答（超限时降级成 `ok:false`）。
    fn respond_view(&self, request_id: u64) {
        let view = self.ui.render();
        match self
            .publisher
            .publish(&PluginFrame::ok_with_view(request_id, view))
        {
            Ok(()) => {}
            Err(crate::sink::PublishError::Encode(error)) => {
                self.publish(&PluginFrame::error(
                    request_id,
                    format!("视图树过大，无法在单帧（≤1 MiB）内返回：{error}"),
                ));
            }
            Err(error) => {
                self.publisher.log_error(error.describe());
            }
        }
    }

    fn apply_update(&mut self, update: ViewUpdate) {
        // 消息窗口的推送统一走预算裁剪（`MessagesPage` 是它唯一的入口）。
        if let ViewUpdate::MessagesPage {
            session_id,
            page,
            messages,
            has_more,
        } = &update
        {
            let session_id = session_id.clone();
            let page = *page;
            let has_more = *has_more;
            let messages = messages.clone();
            self.apply_messages_window(session_id, page, messages, has_more);
            return;
        }
        // 追加消息也要进窗口副本，否则下一次预算裁剪会把它丢掉。
        if let ViewUpdate::MessageAppended {
            session_id,
            message,
        } = &update
        {
            if let Some(snapshot) = self.message_snapshots.get_mut(session_id) {
                snapshot.messages.push(message.clone());
            }
        }
        let ops = self.ui.apply(update);
        if self.ui.take_full_render() {
            self.push_view();
        } else {
            self.publish_ops(ops);
        }
    }

    /// 发一批增量补丁；过大（> 48 KiB）或发送失败时退回整树。
    ///
    /// 整树本身还会走 [`App::push_view`] 的预算裁剪，因此不会出现
    /// 「补丁丢了、整树也超限、用户只看到空白」。
    fn publish_ops(&mut self, ops: Vec<agents_protocol::ViewPatchOp>) {
        if ops.is_empty() {
            return;
        }
        let frame = PluginFrame::ViewPatched { ops };
        if encoded_frame_size(&frame) > PATCH_BUDGET_BYTES
            || self.publisher.publish(&frame).is_err()
        {
            self.push_view();
        }
    }

    /// 应用一个消息窗口，并在发送前做字节预算。
    ///
    /// 1. 逐条裁剪（正文 12 KiB / 思考 6 KiB / 工具卡 6 张）；
    /// 2. 渲染整树、编码，超过 [`VIEW_BUDGET_BYTES`] 就从最旧一条开始丢；
    /// 3. 丢过消息则 `has_more=false`，并明确告诉用户「只显示了最近 N 条」。
    fn apply_messages_window(
        &mut self,
        session_id: String,
        page: u32,
        mut messages: Vec<agents_ui::MessageVm>,
        has_more: bool,
    ) {
        for message in &mut messages {
            crate::convert::trim_message_vm(message);
        }
        let mut has_more = has_more;
        let mut dropped = 0usize;
        let ops = loop {
            let ops = self.ui.apply(ViewUpdate::MessagesPage {
                session_id: session_id.clone(),
                page,
                messages: messages.clone(),
                has_more,
            });
            let size = encoded_view_size(&self.ui.render());
            if size <= VIEW_BUDGET_BYTES {
                break ops;
            }
            if messages.is_empty() {
                break ops;
            }
            messages.remove(0);
            dropped += 1;
            has_more = false;
        };
        self.message_snapshots.insert(
            session_id.clone(),
            MessageSnapshot {
                page,
                messages: messages.clone(),
                has_more,
            },
        );
        self.services.set_message_page(&session_id, page);
        if self.ui.take_full_render() {
            self.push_view();
        } else if !ops.is_empty() {
            let frame = PluginFrame::ViewPatched { ops };
            if encoded_frame_size(&frame) > PATCH_BUDGET_BYTES
                || self.publisher.publish(&frame).is_err()
            {
                self.push_view();
            }
        }
        if dropped > 0 {
            self.apply_update(ViewUpdate::Error {
                message: format!(
                    "会话过长，已只显示最近 {} 条，请用搜索定位更早内容",
                    messages.len()
                ),
            });
        }
    }

    // ── 启动与数据加载 ────────────────────────────────────────────────

    /// 处理 `start` 帧：校验身份、切换设置、准备默认工作区。
    pub async fn start(
        &mut self,
        request_id: u64,
        protocol: u32,
        plugin_id: &str,
        authorized_dirs: &[String],
        settings: SettingsValues,
    ) {
        if let Err(error) = self.services.env.verify_start_frame(protocol, plugin_id) {
            self.publish(&PluginFrame::error(request_id, error.to_string()));
            self.exit_requested = true;
            return;
        }
        self.settings = Settings::from_values(settings);
        self.services
            .set_default_agent(self.settings.default_agent());
        self.ui = AgentsView::new(self.settings.values().clone(), schema());

        // 授权目录取「进程环境 ∪ start 帧」：宿主两种渠道都可能带，缺一不可。
        for raw in authorized_dirs {
            let path = PathBuf::from(raw);
            if path.is_absolute() && !self.authorized_dirs.contains(&path) {
                self.authorized_dirs.push(path);
            }
        }
        self.services
            .set_authorized_dirs(self.authorized_dirs.clone())
            .await;

        match self.prepare_default_workspace().await {
            Ok(()) => {}
            Err(error) => {
                self.publish(&PluginFrame::error(request_id, error));
                self.exit_requested = true;
                return;
            }
        }

        self.publish(&PluginFrame::ok(request_id));
        self.started = true;
        self.sync_bundled_skills().await;
        self.push_startup_updates().await;
        if self.settings.enable_local_server() {
            self.apply_local_server().await;
        }
    }

    /// 重新加载一个数据域。
    async fn reload(&mut self, what: ReloadWhat) {
        match what {
            ReloadWhat::Workspaces => match self.load_workspaces().await {
                Ok(workspaces) => {
                    self.workspaces = workspaces;
                    self.push_workspaces();
                }
                Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
            },
            ReloadWhat::Sessions => self.reload_sessions().await,
            ReloadWhat::WorkspaceSessions => {
                self.reload_sessions().await;
                // UI 在收到 Sessions 时会同步 reconcile 出新的活动会话；这里
                // 紧接着把它的消息也拉回来，避免切工作区后对话页一直空着。
                self.reload_messages_for_active().await;
            }
            ReloadWhat::Messages(session_id) => self.reload_messages(&session_id).await,
            ReloadWhat::Todos => self.reload_todos().await,
            ReloadWhat::Tokens => self.reload_tokens().await,
            ReloadWhat::Skills => self.reload_skills().await,
            ReloadWhat::Mcp => self.reload_mcp().await,
            ReloadWhat::Automations => self.reload_automations().await,
            ReloadWhat::SyncConfigs => self.reload_sync_configs().await,
            ReloadWhat::FileTree => self.reload_file_tree().await,
            ReloadWhat::UsageToday => self.reload_usage_today().await,
            ReloadWhat::Board => self.reload_board().await,
            ReloadWhat::RepoConnections => self.reload_repo_connections().await,
            ReloadWhat::Delegations => {
                let items = self.services.delegations.snapshot();
                self.apply_update(ViewUpdate::Delegations { items });
            }
        }
    }

    /// 仓库连接列表（仓库页的列表与「测试」按钮都吃这一份）。
    pub async fn reload_repo_connections(&mut self) {
        let repos = self.services.repos.clone();
        let loaded =
            crate::blocking(move || repos.repos.list(0, 200).map_err(|error| error.to_string()))
                .await;
        match loaded {
            Ok(rows) => {
                let items = rows
                    .iter()
                    .map(|row| agents_ui::RepoConnectionVm {
                        id: row.id.clone(),
                        provider: row.provider.clone(),
                        base_url: row.base_url.clone(),
                        owner: row.owner.clone(),
                        repo: row.repo.clone(),
                        // 状态只有「测试过」才知道：未知不是失败，用 unknown。
                        status: "unknown".to_string(),
                    })
                    .collect();
                self.apply_update(ViewUpdate::RepoConnections { items });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    /// 回写一个设置项（UI 的 `SaveSetting` / `ToggleLocalServer` 最终都走这里）。
    async fn apply_setting(&mut self, key: &str, value: agents_ui::SettingValue) {
        match self.settings.set(key, value) {
            Ok(coerced) => {
                self.services
                    .set_default_agent(self.settings.default_agent());
                self.ui.apply_settings(self.settings.values().clone());
                self.apply_update(ViewUpdate::SettingSaved {
                    key: key.to_string(),
                    value: coerced,
                });
                if key == KEY_ENABLE_LOCAL_SERVER || key == KEY_LOCAL_SERVER_PORT {
                    self.apply_local_server().await;
                }
                if key == KEY_TERMINAL_SHELL {
                    self.notify(
                        "info",
                        "终端 Shell 已更新",
                        "新开的终端会使用新的 Shell；已存在的终端不受影响",
                    );
                }
            }
            Err(error) => self.apply_update(ViewUpdate::Error {
                message: format!("设置 `{key}` 保存失败：{error}"),
            }),
        }
    }

    /// 按当前设置启动或关闭本地 HTTP 服务。
    async fn apply_local_server(&mut self) {
        let Some(tasks) = self.services.task_service() else {
            return;
        };
        let settings = self.settings.clone();
        match tasks.apply_local_server(&settings).await {
            Ok(Some(port)) => {
                self.notify(
                    "success",
                    "本地服务已启动",
                    format!("监听 127.0.0.1:{port}"),
                );
            }
            Ok(None) => {
                self.notify("info", "本地服务已关闭", "监听端口已释放");
            }
            Err(error) => {
                self.notify("danger", "本地服务启动失败", error);
            }
        }
    }

    /// 没有任何工作区时，用授权目录的第一个建一个默认工作区。
    async fn prepare_default_workspace(&mut self) -> Result<(), String> {
        let loaded = self.load_workspaces().await?;
        self.workspaces = loaded;
        if self.workspaces.is_empty() {
            let mut candidates: Vec<PathBuf> = Vec::new();
            let configured = self.settings.default_workspace();
            if !configured.trim().is_empty() {
                candidates.push(PathBuf::from(configured));
            }
            candidates.extend(self.authorized_dirs.iter().cloned());
            let guard = Guard::new(&self.authorized_dirs);
            let mut created = None;
            for candidate in candidates {
                let Ok(root) = guard.resolve_dir(&candidate.to_string_lossy()) else {
                    continue;
                };
                let name = root
                    .file_name()
                    .and_then(|value| value.to_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| root.display().to_string());
                let mut workspace = Workspace::new(name, root.to_string_lossy().to_string());
                workspace.default_agent = Some(self.settings.default_agent());
                let repo = self.services.repos.workspaces();
                let to_insert = workspace.clone();
                crate::blocking(move || repo.insert(&to_insert).map_err(|error| error.to_string()))
                    .await?;
                created = Some(workspace);
                break;
            }
            if let Some(workspace) = created {
                self.workspaces.push(workspace);
            }
        }
        self.selected_workspace = self
            .workspaces
            .first()
            .map(|workspace| workspace.id.clone());
        Ok(())
    }

    /// 启动时的整批数据注入。
    async fn push_startup_updates(&mut self) {
        // Agent 注册表：让 composer 的 Agent 下拉第一次渲染就有真实数据。
        let agents = self
            .services
            .registry
            .list()
            .iter()
            .map(|preset| option(preset.id.clone(), preset.name.clone()))
            .collect::<Vec<_>>();
        if !agents.is_empty() {
            self.apply_update(ViewUpdate::Agents { agents });
        }

        self.push_workspaces();
        self.reload_sessions().await;
        self.reload_messages_for_active().await;
        self.reload_todos().await;
        self.reload_tokens().await;
        self.reload_skills().await;
        self.reload_mcp().await;
        self.reload_automations().await;
        self.reload_sync_configs().await;
        self.reload_file_tree().await;
        self.reload_usage_today().await;
        // 仓库页与委托页的初始数据：不推的话两个页面永远是空态。
        self.reload_repo_connections().await;
        let items = self.services.delegations.snapshot();
        self.apply_update(ViewUpdate::Delegations { items });
    }

    /// 把随包分发的 `skills/` 扫进数据库索引。
    ///
    /// `agents-runtime` 的 `SkillsRegistry` 以「扫描根」为真源；这里在启动时
    /// 把 `$MELODY_PLUGIN_DIR/skills` 作为一个根扫一遍，并把结果 upsert 到
    /// `skills` 表（agent_id = builtin）。这样用户第一次打开设置页就能看到
    /// 随包技能，而不是必须点一次「安装」。
    async fn sync_bundled_skills(&mut self) {
        let Some(root) = self.services.env.bundled_skills_dir() else {
            return;
        };
        if !root.is_dir() {
            return;
        }
        let config_dir = self.services.env.config_dir().to_path_buf();
        let repos = self.services.repos.clone();
        let scanned = crate::blocking(move || {
            let mut registry =
                agents_runtime::skills::SkillsRegistry::with_default_roots(&config_dir);
            registry = registry.with_root(root);
            let _ = registry.load();
            registry.scan().map_err(|error| error.to_string())?;
            let mut rows = Vec::new();
            for record in registry.list() {
                let name = record.name.clone();
                let mut skill = Skill::new("builtin", name.clone());
                skill.path = Some(record.installed_dir.to_string_lossy().to_string());
                skill.version = record.version.clone();
                skill.source = Some("bundled".to_string());
                if let Some(existing) = repos
                    .skills
                    .get_by_agent_name("builtin", &name)
                    .map_err(|error| error.to_string())?
                {
                    skill.id = existing.id;
                    skill.enabled = existing.enabled;
                }
                repos
                    .skills
                    .upsert(&skill)
                    .map_err(|error| error.to_string())?;
                rows.push(skill);
            }
            Ok(rows.len())
        })
        .await;
        match scanned {
            Ok(0) => {}
            Ok(count) => eprintln!("melody.agents：已索引 {count} 个随包技能"),
            Err(error) => eprintln!("melody.agents：扫描随包技能失败：{error}"),
        }
    }

    async fn load_workspaces(&self) -> Result<Vec<Workspace>, String> {
        let repo = self.services.repos.workspaces();
        crate::blocking(move || repo.list(0, 200).map_err(|error| error.to_string())).await
    }

    fn push_workspaces(&mut self) {
        let workspaces = self
            .workspaces
            .iter()
            .map(convert::workspace_vm)
            .collect::<Vec<_>>();
        self.apply_update(ViewUpdate::Workspaces { workspaces });
    }

    /// 重新加载当前工作区的会话列表。
    pub async fn reload_sessions(&mut self) {
        let Some(workspace_id) = self.selected_workspace.clone() else {
            self.sessions.clear();
            self.apply_update(ViewUpdate::Sessions {
                sessions: Vec::new(),
            });
            return;
        };
        let repos = self.services.repos.clone();
        let registry = Arc::clone(&self.services.registry);
        let worktrees = self
            .services
            .worktrees
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default();
        let loaded = crate::blocking(move || {
            let sessions = repos
                .sessions
                .list_by_workspace(&workspace_id, 0, SESSION_PAGE)
                .map_err(|error| error.to_string())?;
            let mut vms = Vec::with_capacity(sessions.len());
            for session in &sessions {
                let label = registry
                    .resolve(&session.agent_id)
                    .map(|preset| preset.name.clone())
                    .unwrap_or_else(|| session.agent_id.clone());
                let tags = repos
                    .tags
                    .list_of_session(&session.id)
                    .map(|tags| tags.into_iter().map(|tag| tag.name).collect())
                    .unwrap_or_default();
                let has_worktree = worktrees.contains_key(&session.id);
                vms.push(convert::session_vm(session, &label, tags, has_worktree));
            }
            Ok((sessions, vms))
        })
        .await;
        match loaded {
            Ok((sessions, vms)) => {
                self.sessions = sessions;
                self.apply_update(ViewUpdate::Sessions { sessions: vms });
                // UI 在收到 Sessions 时已经自行选中第一个会话；这里不再重复记账。
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    /// 加载当前会话最近 200 条消息。
    pub async fn reload_messages_for_active(&mut self) {
        let Some(session_id) = self.ui.active_session_id().map(str::to_string) else {
            return;
        };
        self.reload_messages(&session_id).await;
    }

    /// 按会话加载消息（默认最近 [`MESSAGE_PAGE`] 条）。
    ///
    /// 打开会话一律回到第 1 页：分页是「累积窗口」，从一个更大的窗口往回退会
    /// 让「加载更早」的按钮状态与真实窗口对不上。
    pub async fn reload_messages(&mut self, session_id: &str) {
        let repos = self.services.repos.clone();
        let registry = Arc::clone(&self.services.registry);
        let sid = session_id.to_string();
        self.services.set_message_page(session_id, 1);
        self.message_snapshots.remove(session_id);
        let agent_label = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| registry.resolve(&session.agent_id).map(|p| p.name.clone()))
            .unwrap_or_else(|| "智能体".to_string());
        let loaded = crate::blocking(move || {
            let count = repos
                .messages
                .count(&sid)
                .map_err(|error| error.to_string())?;
            let offset = (count - MESSAGE_PAGE).max(0);
            let rows = repos
                .messages
                .list_page(&sid, offset, MESSAGE_PAGE)
                .map_err(|error| error.to_string())?;
            let messages: Vec<agents_ui::MessageVm> = rows
                .iter()
                .map(|row| convert::message_vm(row, &agent_label))
                .collect();
            Ok((count, messages))
        })
        .await;
        match loaded {
            Ok((total, messages)) => {
                let sent = messages.len() as i64;
                self.apply_update(ViewUpdate::MessagesPage {
                    session_id: session_id.to_string(),
                    page: 1,
                    messages,
                    has_more: total > sent,
                });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    pub async fn reload_todos(&mut self) {
        let Some(workspace_id) = self.selected_workspace.clone() else {
            return;
        };
        let repo = self.services.repos.todos();
        let loaded = crate::blocking(move || {
            repo.list_by_workspace(&workspace_id, None, 0, 200)
                .map_err(|error| error.to_string())
        })
        .await;
        match loaded {
            Ok(todos) => {
                let vms = todos.iter().map(convert::todo_vm).collect();
                self.apply_update(ViewUpdate::Todos { todos: vms });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    pub async fn reload_tokens(&mut self) {
        let repos = self.services.repos.clone();
        let now = chrono::Utc::now().timestamp_millis();
        let from = now - TOKEN_TREND_DAYS * agents_db::DAY_MS;
        let loaded = crate::blocking(move || {
            let totals = repos.tokens.summary().map_err(|error| error.to_string())?;
            let days = repos
                .tokens
                .summary_by_day(from, now)
                .map_err(|error| error.to_string())?;
            let models = repos
                .tokens
                .summary_by_model()
                .map_err(|error| error.to_string())?;
            Ok((totals, days, models))
        })
        .await;
        match loaded {
            Ok((totals, days, models)) => {
                let summary = TokenSummaryVm {
                    days: days
                        .iter()
                        .map(|bucket| agents_ui::DayUsageVm {
                            date_label: convert::day_label(&bucket.key),
                            input_tokens: bucket.summary.input_tokens.max(0) as u64,
                            output_tokens: bucket.summary.output_tokens.max(0) as u64,
                            cache_tokens: (bucket.summary.cache_read + bucket.summary.cache_write)
                                .max(0) as u64,
                            cost_usd: bucket.summary.estimated_cost_usd,
                        })
                        .collect(),
                    models: models
                        .iter()
                        .map(|bucket| agents_ui::ModelUsageVm {
                            model: bucket.key.clone(),
                            input_tokens: bucket.summary.input_tokens.max(0) as u64,
                            output_tokens: bucket.summary.output_tokens.max(0) as u64,
                            cache_tokens: (bucket.summary.cache_read + bucket.summary.cache_write)
                                .max(0) as u64,
                            cost_usd: bucket.summary.estimated_cost_usd,
                        })
                        .collect(),
                    total_input: totals.input_tokens.max(0) as u64,
                    total_output: totals.output_tokens.max(0) as u64,
                    total_cache: (totals.cache_read + totals.cache_write).max(0) as u64,
                    total_cost_usd: totals.estimated_cost_usd,
                };
                self.apply_update(ViewUpdate::TokenSummary { summary });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    async fn reload_usage_today(&mut self) {
        let repo = self.services.repos.tokens();
        let now = agents_db::now_ms();
        let loaded = crate::blocking(move || {
            let day = agents_db::day_start_ms(now);
            let buckets = repo
                .summary_by_day(day, day)
                .map_err(|error| error.to_string())?;
            let mut today = UsageToday::default();
            for bucket in buckets {
                today.input_tokens = today
                    .input_tokens
                    .saturating_add(bucket.summary.input_tokens.max(0) as u64);
                today.output_tokens = today
                    .output_tokens
                    .saturating_add(bucket.summary.output_tokens.max(0) as u64);
                today.cache_tokens = today.cache_tokens.saturating_add(
                    (bucket.summary.cache_read + bucket.summary.cache_write).max(0) as u64,
                );
            }
            Ok(today)
        })
        .await;
        if let Ok(today) = loaded {
            self.apply_update(ViewUpdate::UsageUpdated { today });
        }
    }

    /// 所有可能挂着技能的 Agent id（`builtin` + 注册表里的全部预设）。
    ///
    /// `skills` / `mcp_servers` 是按 Agent 分表的，UI 的列表却是「全部」；
    /// 仓储没有 list-all，这里按 Agent 逐个查再按 id 去重（本地 SQLite 上
    /// 27 次索引查询的成本可以忽略）。
    fn agent_ids_for_extensions(&self) -> Vec<String> {
        let mut ids = vec!["builtin".to_string()];
        let mut seen: std::collections::BTreeSet<String> = ids.iter().cloned().collect();
        for preset in self.services.registry.list() {
            if seen.insert(preset.id.clone()) {
                ids.push(preset.id.clone());
            }
        }
        ids
    }

    async fn reload_skills(&mut self) {
        let repos = self.services.repos.clone();
        let agents = self.agent_ids_for_extensions();
        let loaded = crate::blocking(move || {
            let mut rows: Vec<Skill> = Vec::new();
            for agent in &agents {
                rows.extend(
                    repos
                        .skills
                        .list_by_agent(agent, 0, 200)
                        .map_err(|error| error.to_string())?,
                );
            }
            rows.sort_by(|left, right| left.name.cmp(&right.name));
            rows.dedup_by(|left, right| left.id == right.id);
            Ok(rows.iter().map(convert::skill_vm).collect::<Vec<_>>())
        })
        .await;
        match loaded {
            Ok(skills) => self.apply_update(ViewUpdate::Skills { skills }),
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    async fn reload_mcp(&mut self) {
        let repos = self.services.repos.clone();
        let agents = self.agent_ids_for_extensions();
        let loaded = crate::blocking(move || {
            let mut rows: Vec<agents_db::McpServer> = Vec::new();
            for agent in &agents {
                rows.extend(
                    repos
                        .mcp
                        .list_by_agent(agent, 0, 200)
                        .map_err(|error| error.to_string())?,
                );
            }
            rows.sort_by(|left, right| left.name.cmp(&right.name));
            rows.dedup_by(|left, right| left.id == right.id);
            Ok(rows.iter().map(convert::mcp_vm).collect::<Vec<_>>())
        })
        .await;
        match loaded {
            Ok(servers) => self.apply_update(ViewUpdate::McpServers { servers }),
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    async fn reload_automations(&mut self) {
        let repos = self.services.repos.clone();
        let loaded = crate::blocking(move || {
            repos
                .automations
                .list_enabled(0, 200)
                .map(|items| items.iter().map(convert::automation_vm).collect::<Vec<_>>())
                .map_err(|error| error.to_string())
        })
        .await;
        match loaded {
            Ok(automations) => self.apply_update(ViewUpdate::Automations { automations }),
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    async fn reload_sync_configs(&mut self) {
        let repos = self.services.repos.clone();
        let loaded = crate::blocking(move || {
            repos
                .sync
                .list(0, 100)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| option(item.id.clone(), sync_label(item)))
                        .collect::<Vec<_>>()
                })
                .map_err(|error| error.to_string())
        })
        .await;
        match loaded {
            Ok(configs) => {
                let configs = if configs.is_empty() {
                    agents_ui::default_sync_configs()
                } else {
                    configs
                };
                self.apply_update(ViewUpdate::SyncConfigs { configs });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    /// 扫描当前工作区的文件树。
    pub async fn reload_file_tree(&mut self) {
        let root = self
            .workspaces
            .iter()
            .find(|workspace| Some(&workspace.id) == self.selected_workspace.as_ref())
            .map(|workspace| PathBuf::from(&workspace.root_path));
        let Some(root) = root else {
            self.apply_update(ViewUpdate::FileTree { nodes: Vec::new() });
            return;
        };
        let loaded = crate::blocking(move || Ok(files::scan_tree(&root))).await;
        match loaded {
            Ok(nodes) => self.apply_update(ViewUpdate::FileTree { nodes }),
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    /// 刷新看板快照（每个运行中的会话一张卡）。
    pub async fn reload_board(&mut self) {
        let cards = self
            .sessions
            .iter()
            .map(|session| agents_ui::BoardCardVm {
                session_id: session.id.clone(),
                title: session.title.clone(),
                agent_label: session.agent_id.clone(),
                status: crate::status::session_board_ui(session.status),
                progress: if session.status == SessionStatus::Running {
                    0.5
                } else {
                    0.0
                },
                elapsed_label: convert::format_time(session.updated_at),
            })
            .collect::<Vec<_>>();
        self.apply_update(ViewUpdate::BoardSnapshot { cards });
    }

    // ── 消息分发 ─────────────────────────────────────────────────────

    /// 处理一条总线上来的消息。
    pub async fn handle(&mut self, message: Msg) {
        match message {
            Msg::Host(frame) => self.handle_host(frame).await,
            Msg::DecodeError(error) => {
                eprintln!("melody.agents：输入帧解码失败（已跳过该行）：{error}");
            }
            Msg::Eof | Msg::Shutdown => self.exit_requested = true,
            Msg::Effects(effects) => self.spawn_effects(effects),
            Msg::Update(update) => self.apply_update(update),
            Msg::Reload(what) => self.reload(what).await,
            Msg::TurnStarted {
                session_id,
                user,
                assistant,
            } => {
                self.turns
                    .insert(session_id.clone(), TurnState::new(assistant.id.clone()));
                self.apply_update(ViewUpdate::MessageAppended {
                    session_id: session_id.clone(),
                    message: user,
                });
                self.apply_update(ViewUpdate::MessageAppended {
                    session_id,
                    message: assistant,
                });
            }
            Msg::ApplySetting { key, value } => self.apply_setting(&key, value).await,
            Msg::Acp { session_id, event } => self.handle_acp_event(&session_id, event).await,
            Msg::AcpClosed { session_id } => self.handle_acp_closed(&session_id).await,
            Msg::PromptDone { session_id, result } => {
                if let Err(error) = result {
                    self.fail_turn(&session_id, &error).await;
                }
            }
            Msg::TerminalOutput { pane_id, bytes } => {
                let len = bytes.len() as u64;
                match PluginFrame::terminal_output(pane_id.clone(), bytes) {
                    Ok(frame) => self.publish(&frame),
                    Err(error) => {
                        eprintln!("melody.agents：终端输出帧非法：{error}");
                    }
                }
                self.apply_update(ViewUpdate::TerminalOutput {
                    pane_id,
                    bytes: len,
                });
            }
            Msg::TerminalExited { pane_id, code } => {
                if code != 0 {
                    eprintln!("melody.agents：终端 {pane_id} 退出，退出码 {code}");
                }
                self.apply_update(ViewUpdate::TerminalClosed { pane_id });
            }
            Msg::FlushDeltas => self.flush_all_turns(),
            Msg::TaskChanged => self.reload_board().await,
            Msg::TaskFinished {
                task_id,
                success,
                message,
            } => {
                let level = if success { "success" } else { "danger" };
                let title = if success {
                    "后台任务完成"
                } else {
                    "后台任务失败"
                };
                self.notify(level, title, format!("{message}（任务 {task_id}）"));
                // 系统通知（宿主 `notifications` 权限）：设置里关掉就不发。
                if self.settings.enable_notifications() {
                    self.publish(&PluginFrame::Notification {
                        title: title.to_string(),
                        subtitle: Some(task_id.clone()),
                        body: message,
                        silent: false,
                    });
                }
                self.reload_board().await;
            }
            Msg::Notice { level, title, body } => self.notify(level, &title, body),
            Msg::SelectWorkspace(id) => {
                // 后台任务（脚手架）建好并注册了工作区，主循环负责切过去。
                self.selected_workspace = Some(id);
                self.message_snapshots.clear();
                self.reload(ReloadWhat::WorkspaceSessions).await;
            }
        }
    }

    async fn handle_host(&mut self, frame: agents_protocol::HostFrame) {
        use agents_protocol::HostFrame;
        match frame {
            HostFrame::Start {
                request_id,
                protocol,
                plugin_id,
                config_dir: _,
                plugin_dir: _,
                authorized_dirs,
                settings,
            } => {
                self.start(request_id, protocol, &plugin_id, &authorized_dirs, settings)
                    .await;
            }
            HostFrame::Render { request_id, .. } => self.respond_view(request_id),
            HostFrame::Dispatch {
                request_id, event, ..
            } => {
                let effects = self.dispatch_event(event);
                self.publish(&PluginFrame::ok(request_id));
                self.spawn_effects(effects);
            }
            HostFrame::SettingsChanged {
                request_id,
                settings,
            } => {
                self.settings = Settings::from_values(settings);
                self.services
                    .set_default_agent(self.settings.default_agent());
                self.ui.apply_settings(self.settings.values().clone());
                self.publish(&PluginFrame::ok(request_id));
                // 宿主改的是「整份设置」：直接整树重发，避免增量补丁里出现
                // 旧控件 id 与新 Schema 对不上的半更新状态。
                self.push_view();
            }
            HostFrame::Stop { request_id } => {
                self.publish(&PluginFrame::ok(request_id));
                self.exit_requested = true;
            }
            HostFrame::TerminalInput { pane_id, bytes } => {
                if let Err(error) = self.services.pty.write(&pane_id, &bytes) {
                    eprintln!("melody.agents：终端 {pane_id} 写入失败：{error}");
                }
            }
            HostFrame::TerminalResize {
                pane_id,
                cols,
                rows,
            } => {
                if let Err(error) = self.services.pty.resize(&pane_id, cols, rows) {
                    eprintln!("melody.agents：终端 {pane_id} 缩放失败：{error}");
                }
            }
            HostFrame::Shutdown => self.exit_requested = true,
            HostFrame::Unknown { kind, .. } => {
                eprintln!("melody.agents：忽略未知宿主帧 `{kind}`");
            }
        }
    }

    /// UI 事件 → Effect；个工作区/会话的即时切换在这里同步记账。
    fn dispatch_event(&mut self, event: UiEvent) -> Vec<Effect> {
        let effects = self.ui.handle(event);
        for effect in &effects {
            if let Effect::SelectWorkspace { id } = effect {
                self.selected_workspace = Some(id.clone());
            }
        }
        effects
    }

    fn effect_context(&self) -> EffectContext {
        let workspace_root = self
            .workspaces
            .iter()
            .find(|workspace| Some(&workspace.id) == self.selected_workspace.as_ref())
            .map(|workspace| PathBuf::from(&workspace.root_path));
        EffectContext {
            settings: self.settings.clone(),
            authorized_dirs: self.authorized_dirs.clone(),
            workspace_id: self.selected_workspace.clone(),
            workspace_root,
            active_session: self.ui.active_session_id().map(str::to_string),
        }
    }

    fn spawn_effects(&mut self, effects: Vec<Effect>) {
        if effects.is_empty() {
            return;
        }
        let context = self.effect_context();
        let services = self.services.clone();
        tokio::spawn(async move {
            for effect in effects {
                if services.is_cancelled() {
                    break;
                }
                crate::effects::execute(&services, &context, effect).await;
            }
        });
    }

    // ── ACP 事件 ─────────────────────────────────────────────────────

    async fn handle_acp_event(&mut self, session_id: &str, event: SessionEvent) {
        match event {
            SessionEvent::ContentDelta { text, .. } => {
                self.push_delta(session_id, &text, false);
            }
            SessionEvent::ThoughtDelta { text, .. } => {
                self.push_delta(session_id, &text, true);
            }
            SessionEvent::ToolCall { tool_call } => {
                self.on_tool_call(session_id, &tool_call, None);
            }
            SessionEvent::ToolCallUpdate { update } => {
                self.on_tool_update(session_id, &update);
            }
            SessionEvent::PermissionRequest {
                request_id,
                request,
            } => {
                self.on_permission(session_id, request_id, request).await;
            }
            SessionEvent::TurnFinished { stop_reason, usage } => {
                self.finish_turn(session_id, usage, Some(stop_reason)).await;
            }
            SessionEvent::Usage { usage } => {
                if let Some(turn) = self.turns.get_mut(session_id) {
                    turn.input_tokens = turn.input_tokens.saturating_add(usage.input_tokens);
                    turn.output_tokens = turn.output_tokens.saturating_add(usage.output_tokens);
                    turn.cache_read = turn.cache_read.saturating_add(usage.cache_read_tokens);
                    turn.cache_write = turn.cache_write.saturating_add(usage.cache_write_tokens);
                }
            }
            SessionEvent::Error { message, fatal } => {
                self.apply_update(ViewUpdate::Error {
                    message: message.clone(),
                });
                if fatal {
                    self.fail_turn(session_id, &message).await;
                }
            }
            SessionEvent::ModeChanged { mode_id } => {
                let repos = self.services.repos.clone();
                let sid = session_id.to_string();
                let _ = crate::blocking(move || {
                    let _ = repos
                        .sessions
                        .update_runtime(&sid, None, None, Some(&mode_id));
                    Ok(())
                })
                .await;
            }
            SessionEvent::Plan { .. } | SessionEvent::CommandsUpdated { .. } => {}
        }
    }

    /// 追加一段流式增量（正文或思考），按「16 KiB 或 50ms」合批。
    fn push_delta(&mut self, session_id: &str, text: &str, thinking: bool) {
        let Some(turn) = self.turns.get_mut(session_id) else {
            eprintln!("melody.agents：收到没有回合归属的流式增量（会话 {session_id}），已忽略");
            return;
        };
        let should_flush = if thinking {
            turn.thinking.push_str(text);
            turn.pending_thinking.push_str(text);
            turn.pending_thinking.len() >= DELTA_FLUSH_BYTES
        } else {
            turn.content.push_str(text);
            turn.pending_content.push_str(text);
            turn.pending_content.len() >= DELTA_FLUSH_BYTES
        };
        if should_flush {
            self.flush_turn(session_id);
        } else if !turn.flush_scheduled {
            turn.flush_scheduled = true;
            let tx = self.services.tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(DELTA_FLUSH_INTERVAL).await;
                let _ = tx.send(Msg::FlushDeltas).await;
            });
        }
    }

    /// 冲刷一个回合的待发增量。
    fn flush_turn(&mut self, session_id: &str) {
        let Some(turn) = self.turns.get_mut(session_id) else {
            return;
        };
        turn.flush_scheduled = false;
        let content = std::mem::take(&mut turn.pending_content);
        let thinking = std::mem::take(&mut turn.pending_thinking);
        let message_id = turn.message_id.clone();
        if !content.is_empty() {
            self.apply_update(ViewUpdate::ContentDelta {
                session_id: session_id.to_string(),
                message_id: message_id.clone(),
                delta: content,
            });
        }
        if !thinking.is_empty() {
            self.apply_update(ViewUpdate::ThoughtDelta {
                session_id: session_id.to_string(),
                message_id,
                delta: thinking,
            });
        }
    }

    fn flush_all_turns(&mut self) {
        let sessions: Vec<String> = self.turns.keys().cloned().collect();
        for session_id in sessions {
            self.flush_turn(&session_id);
        }
    }

    fn on_tool_call(
        &mut self,
        session_id: &str,
        call: &ToolCall,
        override_status: Option<agents_ui::ToolCallStatus>,
    ) {
        let Some(turn) = self.turns.get_mut(session_id) else {
            return;
        };
        let mut vm = convert::tool_call_vm(call);
        if let Some(status) = override_status {
            vm.status = status;
        }
        let message_id = turn.message_id.clone();
        turn.upsert_tool(vm.clone());
        self.apply_update(ViewUpdate::ToolCallStarted {
            session_id: session_id.to_string(),
            message_id,
            call: vm,
        });
    }

    fn on_tool_update(&mut self, session_id: &str, update: &agents_acp::ToolCallUpdate) {
        let Some(turn) = self.turns.get_mut(session_id) else {
            return;
        };
        let Some(existing) = turn
            .tool_calls
            .iter()
            .find(|call| call.id == update.tool_call_id)
            .cloned()
        else {
            return;
        };
        let mut vm = existing;
        if let Some(title) = &update.title {
            vm.name = title.clone();
        }
        if let Some(status) = update.status.as_ref() {
            vm.status = convert::tool_status(status);
        }
        if update.raw_output.is_some() {
            vm.summary = convert::truncate_chars(
                &update
                    .raw_output
                    .as_ref()
                    .and_then(|value| serde_json::to_string(value).ok())
                    .unwrap_or_default(),
                160,
            );
        }
        let message_id = turn.message_id.clone();
        turn.upsert_tool(vm.clone());
        self.apply_update(ViewUpdate::ToolCallUpdated {
            session_id: session_id.to_string(),
            message_id,
            call: vm,
        });
    }

    async fn on_permission(
        &mut self,
        session_id: &str,
        request_id: RpcId,
        request: agents_acp::PermissionRequest,
    ) {
        let options = request
            .options
            .iter()
            .map(|option| PermissionOptionVm {
                id: option.option_id.clone(),
                label: option.name.clone(),
            })
            .collect::<Vec<_>>();
        let permission = PermissionVm {
            session_id: session_id.to_string(),
            request_id: crate::acp_manager::encode_rpc_id(&request_id),
            title: if request.tool_call.title.trim().is_empty() {
                "权限审批".to_string()
            } else {
                request.tool_call.title.clone()
            },
            detail: convert::truncate_chars(
                &request
                    .tool_call
                    .raw_input
                    .as_ref()
                    .and_then(|value| serde_json::to_string(value).ok())
                    .unwrap_or_default(),
                400,
            ),
            options,
        };
        {
            let repos = self.services.repos.clone();
            let sid = session_id.to_string();
            let _ = crate::blocking(move || {
                let _ = repos
                    .sessions
                    .update_status(&sid, SessionStatus::WaitingApproval);
                Ok(())
            })
            .await;
        }
        self.apply_update(ViewUpdate::PermissionRequested {
            request: permission,
        });
    }

    /// 回合结束：落库助手消息、结算用量、刷新 UI。
    async fn finish_turn(
        &mut self,
        session_id: &str,
        usage: Option<agents_acp::Usage>,
        stop_reason: Option<agents_acp::StopReason>,
    ) {
        self.flush_turn(session_id);
        let Some(mut turn) = self.turns.remove(session_id) else {
            return;
        };
        if let Some(usage) = usage {
            turn.input_tokens = turn.input_tokens.saturating_add(usage.input_tokens);
            turn.output_tokens = turn.output_tokens.saturating_add(usage.output_tokens);
            turn.cache_read = turn.cache_read.saturating_add(usage.cache_read_tokens);
            turn.cache_write = turn.cache_write.saturating_add(usage.cache_write_tokens);
        }
        self.services.acp.set_running(session_id, false);

        let tool_calls_json = if turn.tool_calls.is_empty() {
            None
        } else {
            serde_json::to_string(&turn.tool_calls).ok()
        };
        let cancelled = matches!(stop_reason, Some(agents_acp::StopReason::Cancelled));
        let failed = matches!(
            stop_reason,
            Some(agents_acp::StopReason::Refusal) | Some(agents_acp::StopReason::Unknown(_))
        );
        let status = if failed {
            SessionStatus::Error
        } else {
            SessionStatus::Idle
        };

        let repos = self.services.repos.clone();
        let sid = session_id.to_string();
        let message_id = turn.message_id.clone();
        let content = turn.content.clone();
        let thinking = turn.thinking.clone();
        let input_tokens = turn.input_tokens;
        let output_tokens = turn.output_tokens;
        let cache_read = turn.cache_read;
        let cache_write = turn.cache_write;
        let usage_total = turn.billable_tokens();
        let session = self.sessions.iter().find(|s| s.id == session_id).cloned();
        let today = agents_db::now_ms();
        let _ = crate::blocking(move || {
            if let Ok(Some(mut row)) = repos.messages.get(&message_id) {
                row.content_md = content;
                row.thinking_md = if thinking.is_empty() {
                    None
                } else {
                    Some(thinking)
                };
                row.tool_calls_json = tool_calls_json;
                row.input_tokens = input_tokens as i64;
                row.output_tokens = output_tokens as i64;
                row.cache_read_tokens = cache_read as i64;
                let _ = repos.messages.update(&row);
            }
            let _ = repos.sessions.update_status(&sid, status);
            if usage_total > 0 {
                let mut usage_row = agents_db::TokenUsage::new(today);
                usage_row.session_id = Some(sid.clone());
                usage_row.workspace_id = session.as_ref().map(|s| s.workspace_id.clone());
                usage_row.agent_id = session.as_ref().map(|s| s.agent_id.clone());
                usage_row.model = session.as_ref().and_then(|s| s.model.clone());
                usage_row.input_tokens = input_tokens as i64;
                usage_row.output_tokens = output_tokens as i64;
                usage_row.cache_read = cache_read as i64;
                usage_row.cache_write = cache_write as i64;
                let _ = repos.tokens.insert(&usage_row);
            }
            Ok(())
        })
        .await;

        self.apply_update(ViewUpdate::TurnFinished {
            session_id: session_id.to_string(),
        });
        if cancelled {
            self.notify("info", "回合已取消", "已保留已经生成的内容");
        }
        self.reload_usage_today().await;
        self.reload_tokens().await;
        self.reload_sessions().await;
    }

    /// 回合失败：保留已生成内容并标红。
    async fn fail_turn(&mut self, session_id: &str, error: &str) {
        self.apply_update(ViewUpdate::Error {
            message: error.to_string(),
        });
        if self.turns.contains_key(session_id) {
            self.finish_turn(
                session_id,
                None,
                Some(agents_acp::StopReason::Unknown(error.to_string())),
            )
            .await;
        }
        let repos = self.services.repos.clone();
        let sid = session_id.to_string();
        let _ = crate::blocking(move || {
            let _ = repos.sessions.update_status(&sid, SessionStatus::Error);
            Ok(())
        })
        .await;
    }

    async fn handle_acp_closed(&mut self, session_id: &str) {
        if self.turns.contains_key(session_id) {
            let message = "Agent 进程已退出，本回合中断".to_string();
            self.apply_update(ViewUpdate::Error {
                message: message.clone(),
            });
            self.finish_turn(
                session_id,
                None,
                Some(agents_acp::StopReason::Unknown(message)),
            )
            .await;
        }
    }

    // ── 供 effects 使用的同步书签更新 ────────────────────────────────

    /// 记录某个会话的 worktree（用于 `SessionVm.has_worktree` 与 prompt cwd）。
    pub fn set_session_worktree(&mut self, session_id: &str, path: PathBuf) {
        self.services.set_worktree(session_id, path);
    }

    /// 移除会话 worktree 记录。
    pub fn remove_session_worktree(&mut self, path: &std::path::Path) {
        self.services.remove_worktree_path(path);
    }

    /// 当前会话的 worktree 路径。
    pub fn session_worktree(&self, session_id: &str) -> Option<PathBuf> {
        self.services.worktree_for(session_id)
    }

    /// 当前工作区根（effects 快照用）。
    pub fn selected_workspace_root(&self) -> Option<PathBuf> {
        self.effect_context().workspace_root
    }

    /// 推一条站内通知。
    pub fn notify(&mut self, level: &str, title: &str, body: impl Into<String>) {
        let level = match level {
            "success" => agents_ui::NoticeLevel::Success,
            "warning" => agents_ui::NoticeLevel::Warning,
            "danger" => agents_ui::NoticeLevel::Danger,
            _ => agents_ui::NoticeLevel::Info,
        };
        self.apply_update(ViewUpdate::Notifications {
            notices: vec![agents_ui::NoticeVm {
                level,
                title: title.to_string(),
                body: body.into(),
            }],
        });
    }

    /// 主循环退出前的收尾：把待发增量与视图刷出去。
    pub fn flush_before_exit(&mut self) {
        self.flush_all_turns();
    }

    /// 当前设置（effects 快照之外的地方用）。
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// 是否已经收到过 `start`。
    pub fn started(&self) -> bool {
        self.started
    }

    /// `render` 帧用：整棵树。
    pub fn render(&self) -> ViewNode {
        self.ui.render()
    }

    /// 已加载的会话（effects 之外的查询用）。
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// 已加载的工作区。
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// 选中工作区 id。
    pub fn selected_workspace(&self) -> Option<&str> {
        self.selected_workspace.as_deref()
    }

    /// 供 effects 在后台读取设置（不经过 UI）。
    pub fn settings_snapshot(&self) -> Settings {
        self.settings.clone()
    }

    /// 是否处于停机状态。
    pub fn cancelled(&self) -> bool {
        self.services.cancelled.load(Ordering::SeqCst)
    }

    /// 后台服务句柄（停机流程用）。
    pub fn services(&self) -> &Services {
        &self.services
    }
}

/// 视图树编码后的字节数（序列化失败按「超预算」处理）。
fn encoded_view_size(view: &ViewNode) -> usize {
    serde_json::to_vec(view)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

/// 协议帧编码后的字节数（编码失败按「超预算」处理）。
fn encoded_frame_size(frame: &PluginFrame) -> usize {
    frame.encode().map(|line| line.len()).unwrap_or(usize::MAX)
}

fn sync_label(config: &SyncConfig) -> String {
    if config.url.trim().is_empty() {
        config.provider.clone()
    } else {
        format!("{} · {}", config.provider, config.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_upsert_keeps_order_and_replaces_by_id() {
        let mut turn = TurnState::new("m1".to_string());
        turn.upsert_tool(agents_ui::ToolCallVm {
            id: "a".to_string(),
            name: "read".to_string(),
            ..Default::default()
        });
        turn.upsert_tool(agents_ui::ToolCallVm {
            id: "b".to_string(),
            name: "write".to_string(),
            ..Default::default()
        });
        turn.upsert_tool(agents_ui::ToolCallVm {
            id: "a".to_string(),
            name: "read2".to_string(),
            ..Default::default()
        });
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].name, "read2");
        assert_eq!(turn.tool_calls[1].name, "write");
    }

    #[test]
    fn billable_tokens_sums_all_categories() {
        let mut turn = TurnState::new("m".to_string());
        turn.input_tokens = 1;
        turn.output_tokens = 2;
        turn.cache_read = 3;
        turn.cache_write = 4;
        assert_eq!(turn.billable_tokens(), 10);
    }

    /// 记录所有出站帧文本的写端（验证「补丁超限 → 退回整树」用）。
    #[derive(Clone, Default)]
    struct RecordingWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl RecordingWriter {
        fn text(&self) -> String {
            self.0
                .lock()
                .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                .unwrap_or_default()
        }

        /// 等到输出里出现某个片段（写线程是异步的）。
        fn wait_for(&self, needle: &str) -> bool {
            for _ in 0..100 {
                if self.text().contains(needle) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }
    }

    impl std::io::Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut bytes) = self.0.lock() {
                bytes.extend_from_slice(buf);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 造一个「有活动会话」的 App，让对话页真的参与渲染。
    fn app_with_active_session(
    ) -> Result<(App, crate::test_support::TestRig, RecordingWriter), Box<dyn std::error::Error>>
    {
        let rig = crate::test_support::TestRig::new()?;
        let recorder = RecordingWriter::default();
        let (publisher, _writer) = crate::sink::spawn_writer_to(recorder.clone());
        let mut app = App::new(rig.services.clone(), publisher);
        app.apply_update(ViewUpdate::Workspaces {
            workspaces: vec![agents_ui::WorkspaceVm {
                id: "w1".to_string(),
                name: "w".to_string(),
                root_path: rig.authorized.path().to_string_lossy().to_string(),
                default_agent: "claude-code".to_string(),
            }],
        });
        app.apply_update(ViewUpdate::Sessions {
            sessions: vec![agents_ui::SessionVm {
                id: "s1".to_string(),
                workspace_id: "w1".to_string(),
                agent_id: "claude-code".to_string(),
                agent_label: "Claude".to_string(),
                title: "长会话".to_string(),
                ..Default::default()
            }],
        });
        Ok((app, rig, recorder))
    }

    #[test]
    fn message_window_is_trimmed_to_the_view_budget() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        assert_eq!(
            app.ui.active_session_id().map(str::to_string),
            Some("s1".to_string()),
            "UI 应当自动选中第一个会话"
        );
        // 30 条 × 50 KiB = 1.5 MiB 原始体积：不裁剪必然超过 1 MiB 单帧上限。
        let messages: Vec<agents_ui::MessageVm> = (0..30)
            .map(|index| agents_ui::MessageVm {
                id: format!("m{index}"),
                role: agents_ui::MessageRole::User,
                author: "我".to_string(),
                content: "x".repeat(50 * 1024),
                ..Default::default()
            })
            .collect();
        app.apply_update(ViewUpdate::MessagesPage {
            session_id: "s1".to_string(),
            page: 1,
            messages,
            has_more: true,
        });
        let size = serde_json::to_vec(&app.render())?.len();
        assert!(
            size <= VIEW_BUDGET_BYTES,
            "整树编码 {size} 字节，超过预算 {VIEW_BUDGET_BYTES}"
        );
        let snapshot = match app.message_snapshots.get("s1") {
            Some(snapshot) => snapshot,
            None => return Err("没有留下消息窗口快照".into()),
        };
        // 每条被裁到 12 KiB 后 30 条仍在预算内：不丢消息，但正文必须被截断。
        assert_eq!(snapshot.messages.len(), 30, "预算内不应丢消息");
        assert!(snapshot.has_more, "has_more 应当保留");
        for message in &snapshot.messages {
            assert!(
                message.content.len() <= MESSAGE_CONTENT_LIMIT + 64,
                "正文没有裁到上限：{}",
                message.content.len()
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_window_drops_the_oldest_messages() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        // 每条都接近上限（正文 12 KiB + 思考 6 KiB + 差异 6 KiB ≈ 24 KiB），
        // 60 条 ≈ 1.4 MiB：裁剪单条不够，必须从最旧一条开始丢。
        let messages: Vec<agents_ui::MessageVm> = (0..60)
            .map(|index| agents_ui::MessageVm {
                id: format!("m{index}"),
                role: agents_ui::MessageRole::User,
                author: "我".to_string(),
                content: "x".repeat(50 * 1024),
                thinking: "y".repeat(20 * 1024),
                inline_diff: Some(format!("+{index}")),
                ..Default::default()
            })
            .collect();
        app.apply_update(ViewUpdate::MessagesPage {
            session_id: "s1".to_string(),
            page: 3,
            messages,
            has_more: true,
        });
        let size = serde_json::to_vec(&app.render())?.len();
        assert!(size <= VIEW_BUDGET_BYTES, "整树 {size} 字节仍然超预算");
        let snapshot = match app.message_snapshots.get("s1") {
            Some(snapshot) => snapshot,
            None => return Err("没有留下消息窗口快照".into()),
        };
        assert!(snapshot.messages.len() < 60, "应当丢掉最旧的消息");
        assert!(!snapshot.has_more, "丢过消息就不能再声称还有更早的");
        let rendered = serde_json::to_string(&app.render())?;
        assert!(
            rendered.contains("会话过长"),
            "应当推一条中文提示，而不是静默丢帧"
        );
        Ok(())
    }

    #[test]
    fn small_message_window_is_kept_whole() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        let messages: Vec<agents_ui::MessageVm> = (0..20)
            .map(|index| agents_ui::MessageVm {
                id: format!("m{index}"),
                role: agents_ui::MessageRole::User,
                content: format!("短消息 {index}"),
                ..Default::default()
            })
            .collect();
        app.apply_update(ViewUpdate::MessagesPage {
            session_id: "s1".to_string(),
            page: 1,
            messages,
            has_more: true,
        });
        let snapshot = match app.message_snapshots.get("s1") {
            Some(snapshot) => snapshot,
            None => return Err("没有留下消息窗口快照".into()),
        };
        assert_eq!(snapshot.messages.len(), 20, "预算内不应丢消息");
        assert!(snapshot.has_more, "has_more 应当保留");
        let rendered = serde_json::to_string(&app.render())?;
        assert!(
            rendered.contains("conv-load-earlier"),
            "有更早消息时对话页应当出现「加载更早」"
        );
        Ok(())
    }

    #[test]
    fn oversized_patch_falls_back_to_a_full_render() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, recorder) = app_with_active_session()?;
        // 一批 60 KiB 的补丁（UI 单条 markdown 会裁到 12 KiB，所以用多条 ops
        // 拼出超过 48 KiB 的补丁帧）：必须退回整树，而不是静默丢弃。
        let ops: Vec<agents_protocol::ViewPatchOp> = (0..6)
            .map(|index| agents_protocol::ViewPatchOp::SetWidgetProps {
                id: format!("node-{index}"),
                props: serde_json::json!({ "markdown": "y".repeat(10 * 1024) }),
            })
            .collect();
        app.publish_ops(ops);
        assert!(
            recorder.wait_for("view_replaced"),
            "超 48 KiB 的补丁应当回退成整树重发（输出 {} 字节）",
            recorder.text().len()
        );
        assert!(
            encoded_view_size(&app.render()) <= VIEW_BUDGET_BYTES,
            "整树本身必须落在预算内"
        );
        Ok(())
    }

    #[test]
    fn small_patch_is_published_as_a_patch() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, recorder) = app_with_active_session()?;
        app.publish_ops(vec![agents_protocol::ViewPatchOp::SetWidgetProps {
            id: "node-1".to_string(),
            props: serde_json::json!({ "markdown": "短" }),
        }]);
        assert!(recorder.wait_for("view_patched"), "小补丁应当直接下发");
        Ok(())
    }
}
