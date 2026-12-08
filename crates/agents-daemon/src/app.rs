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
use agents_protocol::host_api::{WindowClose, WindowSpec, WindowUpdate};
use agents_protocol::{LogLevel, PluginFrame, SettingsValues, UiEvent, ViewNode};
use agents_ui::{
    option, AgentsView, Effect, PermissionOptionVm, PermissionVm, TokenQuery, TokenSummaryVm,
    UsageToday, ViewUpdate, WindowContent,
};

use crate::bus::{Msg, ReloadWhat, Services};
use crate::convert;
use crate::files;
use crate::paths::Guard;
use crate::settings::{
    schema, Settings, KEY_BOARD_COLUMNS, KEY_DEFAULT_WORKSPACE, KEY_ENABLE_LOCAL_SERVER,
    KEY_LOCAL_SERVER_PORT, KEY_TERMINAL_SHELL,
};
use crate::sink::Publisher;
use crate::windows::Windows;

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
/// 单次推送最多裁剪几轮消息窗口（比例一次 + 之后逐轮减半）。
const MAX_TRIM_ROUNDS: usize = 8;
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

/// 看板卡片上「活的」那几列（当前工具 / 最近输出 / 本回合 token）。
///
/// 只存在于内存：它们描述「这一秒在干什么」，不是业务实体，落库没有意义。
#[derive(Debug, Clone, Default)]
struct BoardLive {
    /// 最近一次工具调用的名字。
    current_tool: String,
    /// 最近一段输出（已截成一行）。
    recent: String,
    /// 本回合累计 token（输入 + 输出 + 缓存）。
    tokens: u64,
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
    /// 会话 → 看板卡片上的实时字段。
    board_live: HashMap<String, BoardLive>,
    /// 工具开始时间（`会话\x1f调用 id` → 开始时刻），用于真实耗时。
    tool_started: HashMap<String, std::time::Instant>,
    /// Token 页当前的筛选与页码（daemon 侧那份：刷新时不必等 UI 回传）。
    token_query: TokenQuery,
    started: bool,
    /// 终端回放是否已经做过（启动后首次 render 只补一次）。
    terminal_replayed: bool,
    /// 插件弹出的子窗口注册表（宿主 v2：`open_window` / `close_window`）。
    windows: Windows,
    /// 每个子窗口上一次真正发出去的视图：渲染结果相等就不重发。
    window_views: HashMap<String, ViewNode>,
    /// 停机请求（主循环看到后走优雅停机）。
    pub exit_requested: bool,
}

/// 审批选项 → UI 模型：把协议里的作用域语义带进设置页/会话页。
fn permission_option_vm(option: &agents_acp::PermissionOption) -> PermissionOptionVm {
    PermissionOptionVm {
        id: option.option_id.clone(),
        label: option.name.clone(),
        scope: option.kind.scope_label().map(str::to_string),
    }
}

impl App {
    /// 新建（此时还没有 `start` 帧，设置用默认值）。
    pub fn new(services: Services, publisher: Publisher) -> Self {
        let settings = Settings::default();
        services.set_max_delegation_depth(settings.max_delegation_depth());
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
            board_live: HashMap::new(),
            tool_started: HashMap::new(),
            token_query: TokenQuery::default(),
            started: false,
            terminal_replayed: false,
            windows: Windows::new(),
            window_views: HashMap::new(),
            exit_requested: false,
        }
    }

    // ── 输出 ───────────────────────────────────────────────────────────

    /// 出站帧发送器（停机时要显式关闭通道）。
    pub fn publisher(&self) -> &Publisher {
        &self.publisher
    }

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
        let mut view = self.ui.render();
        let mut size = encoded_view_size(&view);
        let mut round = 0usize;
        while size > VIEW_BUDGET_BYTES && round < MAX_TRIM_ROUNDS {
            let Some(session_id) = self.window_session_id() else {
                break;
            };
            let count = self
                .message_snapshots
                .get(&session_id)
                .map(|snapshot| snapshot.messages.len())
                .unwrap_or(0);
            // 第一轮按体积比例一次算掉最旧的若干条；估算不准时再减半，
            // 而不是每条消息都整树重渲染一遍（O(n²) → O(n log n) 最坏）。
            let keep = if round == 0 {
                proportional_keep(size, count)
            } else {
                (count / 2).max(1)
            };
            if keep >= count {
                break;
            }
            let removed = self.trim_session_to(&session_id, keep);
            if removed == 0 {
                break;
            }
            dropped.get_or_insert((session_id, 0)).1 += removed;
            round += 1;
            view = self.ui.render();
            size = encoded_view_size(&view);
        }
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
        } else {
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

    /// 整树超预算时优先裁剪的那个会话窗口：当前会话，否则第一个窗口。
    fn window_session_id(&self) -> Option<String> {
        self.ui.active_session_id().map(str::to_string).or_else(|| {
            self.message_snapshots
                .keys()
                .next()
                .map(|id| id.to_string())
        })
    }

    /// 把会话窗口裁到 `keep` 条（丢弃最旧的若干条），返回丢掉的条数。
    fn trim_session_to(&mut self, session_id: &str, keep: usize) -> usize {
        let Some(snapshot) = self.message_snapshots.get_mut(session_id) else {
            return 0;
        };
        let len = snapshot.messages.len();
        if keep >= len {
            return 0;
        }
        let removed = len - keep;
        snapshot.messages.drain(0..removed);
        snapshot.has_more = false;
        let page = snapshot.page;
        let messages = snapshot.messages.clone();
        let _ = self.ui.apply(ViewUpdate::MessagesPage {
            session_id: session_id.to_string(),
            page,
            messages,
            has_more: false,
        });
        removed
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
        // 已弹出的子窗口跟着主状态刷新（流式回复、切换标签、审批出现…）。
        self.sync_windows();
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
        let mut ops = self.ui.apply(ViewUpdate::MessagesPage {
            session_id: session_id.clone(),
            page,
            messages: messages.clone(),
            has_more,
        });
        let mut size = encoded_view_size(&self.ui.render());
        let mut round = 0usize;
        while size > VIEW_BUDGET_BYTES && round < MAX_TRIM_ROUNDS {
            let keep = if round == 0 {
                proportional_keep(size, messages.len())
            } else {
                (messages.len() / 2).max(1)
            };
            if keep >= messages.len() {
                break;
            }
            let removed = messages.len() - keep;
            messages.drain(0..removed);
            dropped += removed;
            has_more = false;
            round += 1;
            ops = self.ui.apply(ViewUpdate::MessagesPage {
                session_id: session_id.clone(),
                page,
                messages: messages.clone(),
                has_more,
            });
            size = encoded_view_size(&self.ui.render());
        }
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
        self.sync_windows();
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
        // 一次性迁移：旧版宿主设置里还带着 default_workspace / max_parallel 时，
        // 先把它们搬进插件私有 settings.json，绝不丢配置。`start` 帧里的旧键
        // 会被宿主 Schema::merge 丢掉，因此迁移还要直接读宿主的旧插件设置文件。
        let migration = crate::settings::migrate_legacy_host_settings(
            self.services.env.config_dir(),
            self.services.env.plugin_id(),
            &settings,
        );
        // 设置合并：宿主托管的 5 项以宿主显式值为准，插件私有的 5 项以
        // settings.json 为唯一真源（刚迁移进来的值已在文件里）。
        let persisted = crate::settings::load_persisted(self.services.env.config_dir());
        self.settings = Settings::from_host_and_persisted(settings, persisted);
        self.services
            .set_default_agent(self.settings.default_agent());
        self.services
            .set_max_delegation_depth(self.settings.max_delegation_depth());
        self.ui = AgentsView::new(self.settings.values().clone(), schema());
        // 把插件私有设置（看板列数）也送进 UI：它不在 Schema 里，`new` 不会读。
        self.ui.apply_settings(self.settings.values().clone());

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
        // 上次进程留下的 `running` 任务已经没有执行者：先退回排队再注入数据，
        // 否则待办页第一次渲染就会把它们画成「执行中」。
        crate::effects::recover_interrupted_todos(&self.services).await;
        self.push_startup_updates().await;
        if !migration.migrated.is_empty() {
            self.notify(
                "info",
                "已迁移插件设置",
                format!(
                    "{} 已从宿主旧设置迁移到插件配置文件，后续可在「设置 → 通用」里修改。",
                    migration.migrated.join("、")
                ),
            );
        }
        // 恢复「上次退出时的打开标签」并按需重建激活文件的内容。
        if let Some(workspace_id) = self.selected_workspace.clone() {
            crate::file_tabs::restore(&self.services, &workspace_id).await;
        }
        // 仓库页的分支条：不是 Git 仓库时给空列表（不算错误）。
        let context = self.effect_context();
        crate::effects::push_branch_list(&self.services, &context).await;
        // 本机 MCP 配置扫描（只读、不自动启用）。
        crate::effects::scan_local_mcp(&self.services).await;
        // 自定义 Agent 注册表：设置页第一次渲染就能看到内置 + 自定义。
        crate::effects::push_custom_agents(&self.services).await;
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
    ///
    /// 宿主托管的键走 `set`（按清单 Schema 校验）；插件私有的键走 `set_private`
    /// （只写 `settings.json`，宿主快照不会覆盖）。
    async fn apply_setting(&mut self, key: &str, value: agents_ui::SettingValue) {
        let result = if Settings::is_private_key(key) {
            self.settings.set_private(key, value)
        } else {
            self.settings.set(key, value)
        };
        match result {
            Ok(coerced) => {
                self.services
                    .set_default_agent(self.settings.default_agent());
                self.services
                    .set_max_delegation_depth(self.settings.max_delegation_depth());
                self.ui.apply_settings(self.settings.values().clone());
                self.persist_settings();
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
                if key == KEY_DEFAULT_WORKSPACE && self.request_default_workspace_authorization() {
                    self.notify(
                        "info",
                        "正在请求目录授权",
                        "默认工作区要经宿主授权后才能打开；请在系统弹窗里允许访问。",
                    );
                }
            }
            Err(error) => self.apply_update(ViewUpdate::Error {
                message: format!("设置 `{key}` 保存失败：{error}"),
            }),
        }
    }

    /// 把当前设置写进 `$CONFIG_DIR/settings.json`（原子写，失败只提示不中断）。
    fn persist_settings(&mut self) {
        let config_dir = self.services.env.config_dir();
        if let Err(error) = crate::settings::save_persisted(config_dir, self.settings.values()) {
            self.apply_update(ViewUpdate::Error {
                message: format!("设置已生效，但写入 settings.json 失败：{error}"),
            });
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
                // token 只走这条私有更新交给设置页，不进通知正文 / 日志。
                let token = tasks.local_server_token().await.unwrap_or_default();
                self.apply_update(ViewUpdate::LocalServerToken { port, token });
                self.notify(
                    "success",
                    "本地服务已启动",
                    format!(
                        "监听 {}:{port}（访问需要 Bearer token，见设置页）",
                        crate::bridge_server::local_server_bind_label()
                    ),
                );
            }
            Ok(None) => {
                self.apply_update(ViewUpdate::LocalServerToken {
                    port: 0,
                    token: String::new(),
                });
                self.notify("info", "本地服务已关闭", "监听端口已释放");
            }
            Err(error) => {
                self.notify("danger", "本地服务启动失败", error);
            }
        }
    }

    /// 默认工作区迁入插件私有设置后，宿主不会自动授权它。
    ///
    /// 启动和修改默认工作区时主动发起一次 `AuthorizeDir`：授权结果回来后
    /// `prepare_default_workspace` 才能把它建成工作区，而不是静默忽略。
    fn request_default_workspace_authorization(&mut self) -> bool {
        let configured = self.settings.default_workspace();
        if configured.trim().is_empty() {
            return false;
        }
        let path = PathBuf::from(&configured);
        if !path.is_absolute() {
            return false;
        }
        let guard = Guard::new(&self.authorized_dirs);
        if guard.resolve_dir(&path.to_string_lossy()).is_ok() {
            return false;
        }
        let request = self
            .services
            .next_host_request("authorize_dir", "default_workspace");
        self.publish_host_action(&PluginFrame::AuthorizeDir {
            request_id: request,
            path: path.to_string_lossy().into_owned(),
        })
    }

    /// 没有任何工作区时，用授权目录的第一个建一个默认工作区。
    async fn prepare_default_workspace(&mut self) -> Result<(), String> {
        let loaded = self.load_workspaces().await?;
        self.workspaces = loaded;
        if self.workspaces.is_empty() {
            // 默认工作区还没被宿主授权：先请宿主授权，授权回调会重新准备。
            self.request_default_workspace_authorization();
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
        // 推之前先把每个工作区的标签状态装进内存表（首次加载来自数据库）。
        for workspace in &self.workspaces {
            crate::file_tabs::adopt(&self.services, workspace);
        }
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
                // 导入的历史源可能已被 Agent 清理：UI 要能一眼看出「还能不能
                // 回放源文件」，而不是等用户点开才发现是空壳。
                let history_alive = session
                    .external_path
                    .as_deref()
                    .map(|path| agents_acp::transcript_alive(std::path::Path::new(path)))
                    .unwrap_or(false);
                vms.push(convert::session_vm(
                    session,
                    &label,
                    tags,
                    has_worktree,
                    history_alive,
                ));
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
                // 改动摘要要读 worktree 的 git 状态：放在阻塞线程里一次性算完，
                // 不让 N 个待办各自 await 一轮。
                let worktrees: Vec<(String, String)> = todos
                    .iter()
                    .filter_map(|todo| {
                        let path = todo.worktree_path.clone()?;
                        Some((todo.id.clone(), path))
                    })
                    .collect();
                let summaries = crate::blocking(move || {
                    let mut out = std::collections::BTreeMap::new();
                    for (id, path) in worktrees {
                        let summary =
                            crate::effects::todo_diff_summary(std::path::Path::new(&path));
                        out.insert(id, summary);
                    }
                    Ok(out)
                })
                .await
                .unwrap_or_default();
                let vms = todos
                    .iter()
                    .map(|todo| {
                        let mut vm = convert::todo_vm(todo);
                        if let Some(summary) = summaries.get(&todo.id) {
                            vm.diff_summary = summary.clone();
                        }
                        vm
                    })
                    .collect();
                self.apply_update(ViewUpdate::Todos { todos: vms });
            }
            Err(error) => self.apply_update(ViewUpdate::Error { message: error }),
        }
    }

    pub async fn reload_tokens(&mut self) {
        let query = self.token_query.clone();
        self.reload_tokens_with(query).await;
    }

    /// 按给定查询条件重新聚合 Token 统计（筛选与翻页共用）。
    ///
    /// 所有口径（KPI、趋势、按模型、明细）都走同一份 [`agents_db::TokenFilter`]：
    /// 否则会出现「表头算全量、表格算筛选后」这种自相矛盾的页面。
    pub async fn reload_tokens_with(&mut self, query: TokenQuery) {
        self.token_query = query.clone();
        let repos = self.services.repos.clone();
        let now = chrono::Utc::now().timestamp_millis();
        let filter = agents_db::TokenFilter {
            workspace_id: Some(query.workspace_id.clone()).filter(|v| !v.is_empty()),
            agent_id: Some(query.agent_id.clone()).filter(|v| !v.is_empty()),
            model: Some(query.model.clone()).filter(|v| !v.is_empty()),
            from_ms: query
                .range_days()
                .map(|days| now - days * agents_db::DAY_MS),
            to_ms: None,
        };
        let trend_days = query
            .range_days()
            .unwrap_or(TOKEN_TREND_DAYS)
            .min(TOKEN_TREND_DAYS);
        let from = now - trend_days * agents_db::DAY_MS;
        let page_size = i64::from(agents_ui::TOKEN_PAGE_SIZE);
        let page = i64::from(query.page.max(1));
        let offset = (page - 1) * page_size;
        let loaded = crate::blocking(move || {
            let totals = repos
                .tokens
                .summary_filtered(&filter)
                .map_err(|error| error.to_string())?;
            let days = repos
                .tokens
                .summary_by_day_filtered(&filter, from, now)
                .map_err(|error| error.to_string())?;
            let models = repos
                .tokens
                .summary_by_model_filtered(&filter)
                .map_err(|error| error.to_string())?;
            let details = repos
                .tokens
                .list_page_filtered(&filter, offset, page_size)
                .map_err(|error| error.to_string())?;
            let total_rows = repos
                .tokens
                .count_filtered(&filter)
                .map_err(|error| error.to_string())?;
            let workspaces = repos
                .tokens
                .distinct_workspaces()
                .map_err(|error| error.to_string())?;
            let agents = repos
                .tokens
                .distinct_agents()
                .map_err(|error| error.to_string())?;
            let model_names = repos
                .tokens
                .distinct_models()
                .map_err(|error| error.to_string())?;
            Ok((
                totals,
                days,
                models,
                details,
                total_rows,
                workspaces,
                agents,
                model_names,
            ))
        })
        .await;
        match loaded {
            Ok((totals, days, models, details, total_rows, workspaces, agents, model_names)) => {
                let page_size_u32 = agents_ui::TOKEN_PAGE_SIZE.max(1);
                let total_pages = if total_rows <= 0 {
                    1
                } else {
                    u32::try_from(
                        (total_rows + i64::from(page_size_u32) - 1) / i64::from(page_size_u32),
                    )
                    .unwrap_or(u32::MAX)
                };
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
                    note: unpriced_note(&models),
                    details: details
                        .iter()
                        .map(|row| agents_ui::TokenDetailVm {
                            date_label: convert::day_label(&agents_db::date_key(row.date)),
                            agent: row
                                .agent_id
                                .clone()
                                .filter(|value| !value.trim().is_empty())
                                .unwrap_or_else(|| "（未记录）".to_string()),
                            model: row
                                .model
                                .clone()
                                .filter(|value| !value.trim().is_empty())
                                .unwrap_or_else(|| "（未记录）".to_string()),
                            input_tokens: row.input_tokens.max(0) as u64,
                            output_tokens: row.output_tokens.max(0) as u64,
                            cache_tokens: (row.cache_read + row.cache_write).max(0) as u64,
                            cost_usd: row.estimated_cost_usd,
                        })
                        .collect(),
                    page: agents_ui::TokenPageVm {
                        page: query.page.max(1).min(total_pages),
                        page_size: page_size_u32,
                        total_rows,
                        total_pages,
                    },
                    filter: agents_ui::TokenFilterVm {
                        workspaces: workspaces
                            .iter()
                            .map(|id| agents_ui::ViewSelectOption {
                                value: id.clone(),
                                label: self
                                    .workspaces
                                    .iter()
                                    .find(|workspace| &workspace.id == id)
                                    .map(|workspace| workspace.name.clone())
                                    .unwrap_or_else(|| id.clone()),
                            })
                            .collect(),
                        agents: agents
                            .iter()
                            .map(|id| agents_ui::ViewSelectOption {
                                value: id.clone(),
                                label: id.clone(),
                            })
                            .collect(),
                        models: model_names
                            .iter()
                            .map(|name| agents_ui::ViewSelectOption {
                                value: name.clone(),
                                label: name.clone(),
                            })
                            .collect(),
                        workspace_id: query.workspace_id.clone(),
                        agent_id: query.agent_id.clone(),
                        model: query.model.clone(),
                        range: query.range.clone(),
                    },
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
        let workspace = self.selected_workspace.clone();
        let running = self.services.automation_running_set();
        let loaded = crate::blocking(move || {
            let rows = match workspace {
                // 有当前工作区就列它的全部自动化（含已停用：停用后消失就再也
                // 点不回来了）；没有工作区时退回「全部已启用」。
                Some(id) => repos.automations.list_by_workspace(&id, 0, 200),
                None => repos.automations.list_enabled(0, 200),
            }
            .map_err(|error| error.to_string())?;
            let now = agents_db::now_ms();
            let items = rows
                .iter()
                .map(|row| {
                    let next = crate::effects::automation_next_run(row, now)
                        .ok()
                        .flatten()
                        // UI 的 `format_unix_minute` 吃秒；调度器给的是毫秒。
                        .map(|ms| ms / 1000);
                    convert::automation_vm(row, next, running.contains(&row.id))
                })
                .collect();
            Ok(items)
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

    /// 终端进程退出：先把「退出码」推给 UI（状态条从运行中变成已退出）。
    fn mark_terminal_exited(&mut self, pane_id: &str, code: u32) {
        self.apply_update(ViewUpdate::TerminalStatus {
            pane_id: pane_id.to_string(),
            running: false,
            exit_code: Some(i32::try_from(code).unwrap_or(i32::MAX)),
        });
    }

    /// 启动后首次渲染：给每个已有 pane 补发一次回放缓冲（≤256 KiB，按 64 KiB 分块）。
    ///
    /// 回放只做一次：之后的输出都由 PTY 转发实时推，重复回放会让终端里出现
    /// 重影。没有 pane 时也置位 —— 「首次渲染」是时间点，不是「第一次有 pane」。
    pub(crate) async fn replay_terminals_once(&mut self) {
        if self.terminal_replayed {
            return;
        }
        self.terminal_replayed = true;
        for record in self.services.pty.records() {
            let Some(bytes) = self.services.pty.replay(&record.pane_id) else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            for chunk in bytes.chunks(agents_protocol::MAX_TERMINAL_CHUNK) {
                match PluginFrame::terminal_output(record.pane_id.clone(), chunk.to_vec()) {
                    Ok(frame) => self.publish(&frame),
                    Err(error) => {
                        eprintln!("melody.agents：终端回放帧非法：{error}");
                        break;
                    }
                }
                self.apply_update(ViewUpdate::TerminalOutput {
                    pane_id: record.pane_id.clone(),
                    bytes: chunk.len() as u64,
                });
            }
        }
    }

    /// 按当前状态拼出看板卡片（纯读，便于单测直接断言字段）。
    fn build_board_cards(&self) -> Vec<agents_ui::BoardCardVm> {
        let now = agents_db::now_ms();
        self.sessions
            .iter()
            .map(|session| {
                let live = self.board_live.get(&session.id);
                let turn_tokens = self
                    .turns
                    .get(&session.id)
                    .map(|turn| turn.billable_tokens())
                    .unwrap_or(0);
                agents_ui::BoardCardVm {
                    session_id: session.id.clone(),
                    title: session.title.clone(),
                    agent_label: session.agent_id.clone(),
                    status: crate::status::session_board_ui(session.status),
                    progress: board_progress(session.status),
                    elapsed_label: board_elapsed(session.created_at, now),
                    current_tool: live
                        .map(|live| live.current_tool.clone())
                        .unwrap_or_default(),
                    tokens: live.map(|live| live.tokens).unwrap_or(0).max(turn_tokens),
                    recent: live.map(|live| live.recent.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    /// 刷新看板快照（每个会话一张卡）。
    pub async fn reload_board(&mut self) {
        let cards = self.build_board_cards();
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
                // 只推状态、不摘 pane：终端进程退出后保留「已退出（code）」，
                // 让用户能看到退出码与最后一屏；真正移除要等用户点「关闭」
                // （`CloseTerminal` → `PtyManager::remove` 释放回放缓冲）。
                self.mark_terminal_exited(&pane_id, code);
            }
            Msg::AuthorizedDirsAdded { dirs } => {
                for dir in dirs {
                    if !self.authorized_dirs.contains(&dir) {
                        self.authorized_dirs.push(dir);
                    }
                }
            }
            Msg::SetBoardColumns { columns } => {
                self.settings.insert_extra(
                    KEY_BOARD_COLUMNS,
                    agents_protocol::SettingValue::Number(f64::from(columns)),
                );
                self.ui.apply_settings(self.settings.values().clone());
                self.persist_settings();
                // 列数是结构性变化（Grid 的 columns），整树重发最省心。
                self.push_view();
            }
            Msg::LoadTokens { query } => {
                self.reload_tokens_with(query).await;
            }
            Msg::AutomationFinished {
                automation_id,
                name,
                success,
                summary,
            } => {
                let level = if success { "success" } else { "danger" };
                let title = if success {
                    format!("自动化完成：{name}")
                } else {
                    format!("自动化失败：{name}")
                };
                self.notify(level, &title, summary.clone());
                if self.settings.enable_notifications() {
                    self.publish(&PluginFrame::Notification {
                        title,
                        subtitle: Some(automation_id.clone()),
                        body: summary,
                        silent: false,
                        // 点通知回到该自动化的当前会话（没有会话时不带动作）。
                        action_id: self
                            .services
                            .automation_running
                            .lock()
                            .ok()
                            .and_then(|map| map.get(&automation_id).cloned().flatten())
                            .map(|session_id| format!("session:{session_id}")),
                    });
                }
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
                        action_id: None,
                    });
                }
                self.reload_board().await;
            }
            Msg::Notice { level, title, body } => self.notify(level, &title, body),
            Msg::SelectWorkspace(id) => {
                // 后台任务（脚手架）建好并注册了工作区，主循环负责切过去。
                self.selected_workspace = Some(id.clone());
                self.message_snapshots.clear();
                // 让 UI 的左侧下拉框与文件树立刻跟着新工作区走，不等用户再点一次。
                self.apply_update(ViewUpdate::WorkspaceSelected { id });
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
                min_protocol,
                plugin_id,
                config_dir: _,
                plugin_dir: _,
                authorized_dirs,
                settings,
            } => {
                // 协商结果必须先落库：启动阶段的默认工作区授权要据此决定
                // 是否发 v2 `authorize_dir`，晚一步就会被当成 v1 宿主静默跳过。
                let negotiated = match min_protocol {
                    Some(min) if min > agents_protocol::SIDECAR_PROTOCOL_VERSION => 1,
                    Some(_) => agents_protocol::SIDECAR_PROTOCOL_VERSION,
                    None => protocol.min(agents_protocol::SIDECAR_PROTOCOL_VERSION),
                };
                self.services.set_host_protocol(negotiated);
                self.start(request_id, protocol, &plugin_id, &authorized_dirs, settings)
                    .await;
                // v2 握手：`ready` 必须在 `start` 应答前后尽快发出，宿主据此
                // 决定是否推送 v2 帧（超时则按 v1 降级）。
                self.publish(&PluginFrame::ready(env!("CARGO_PKG_VERSION")));
            }
            HostFrame::Render { request_id, .. } => {
                // 启动后的第一次渲染：把已有 pane 的最后 ≤256 KiB 输出补一遍，
                // 否则宿主重连后终端会从一片空白开始。只补一次。
                self.replay_terminals_once().await;
                self.respond_view(request_id);
            }
            HostFrame::Dispatch {
                request_id,
                event,
                window_id,
                settings: _,
            } => {
                let effects = match window_id {
                    Some(window_id) => self.dispatch_event_in_window(&window_id, event),
                    None => self.dispatch_event(event),
                };
                self.publish(&PluginFrame::ok(request_id));
                self.spawn_effects(effects);
                // 事件也可能只改了 UI 本地状态（拖入附件、切换标签），没有后续
                // 数据更新；这种时候按整树刷新一次，否则用户看不到变化。
                if self.ui.take_full_render() {
                    self.push_view();
                }
                self.sync_windows();
            }
            HostFrame::SettingsChanged {
                request_id,
                settings,
            } => {
                // 宿主整份替换设置：走与启动同一套合并规则，插件持久化的值
                // （包括不在宿主 Schema 里的看板列数）不会被宿主那份「没改过」
                // 的默认值冲掉；宿主显式改过的项仍然赢。
                let persisted = crate::settings::load_persisted(self.services.env.config_dir());
                self.settings = Settings::from_host_and_persisted(settings, persisted);
                self.services
                    .set_default_agent(self.settings.default_agent());
                self.services
                    .set_max_delegation_depth(self.settings.max_delegation_depth());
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
            HostFrame::AuthorizedDirsChanged { authorized_dirs } => {
                self.apply_authorized_dirs(&authorized_dirs).await;
            }
            HostFrame::Invoke {
                request_id,
                method,
                caller,
                depth,
                params,
            } => {
                // 能力总线调用：真正路由到服务上执行，把结果放进 `response.result`。
                // 未知方法 / 参数不合法都回 `ok = false` + 中文原因，宿主不会
                // 等到超时，调用方也能直接展示失败理由。
                self.handle_invoke(request_id, &method, &caller, depth, params)
                    .await;
            }
            HostFrame::HostActionResult {
                request_id,
                ok,
                path,
                error,
            } => {
                self.handle_host_action_result(request_id, ok, path, error)
                    .await;
            }
            HostFrame::Shutdown => self.exit_requested = true,
            HostFrame::Unknown { kind, .. } => {
                eprintln!("melody.agents：忽略未知宿主帧 `{kind}`");
            }
        }
    }

    /// 处理一次能力总线调用。
    ///
    /// `depth` 是宿主给的调用深度（防环）：超过 1 层说明另一个插件在本插件的
    /// 能力里又调了一次插件，直接拒绝，避免 A→B→A 的无限环。
    async fn handle_invoke(
        &mut self,
        request_id: u64,
        method: &str,
        caller: &str,
        depth: usize,
        params: serde_json::Value,
    ) {
        if depth > crate::exports::EXPORTED_METHODS.len() + 8 {
            self.publish(&PluginFrame::error(
                request_id,
                format!("能力调用深度超限（第 {depth} 层），疑似环"),
            ));
            return;
        }
        if !caller.trim().is_empty() {
            eprintln!("melody.agents：能力调用 `{method}` 来自 `{caller}`");
        }
        match crate::exports::invoke(&self.services, method, &params).await {
            Ok(result) => self.publish(&PluginFrame::ok_with_result(request_id, result)),
            Err(error) => self.publish(&PluginFrame::error(request_id, error)),
        }
    }

    /// UI 事件 → Effect；个工作区/会话的即时切换在这里同步记账。
    fn dispatch_event(&mut self, event: UiEvent) -> Vec<Effect> {
        // 宿主关窗不经过 UI：注册表在 daemon 这边，先摘掉再让主窗口重渲染。
        if let UiEvent::WindowClosed { window_id } = &event {
            self.on_window_closed(window_id);
            return Vec::new();
        }
        let effects = self.ui.handle(event);
        for effect in &effects {
            if let Effect::SelectWorkspace { id } = effect {
                self.selected_workspace = Some(id.clone());
            }
        }
        effects
    }

    /// 子窗口里的事件：窗口可能已经被宿主关掉（事件与 `window_closed` 竞争），
    /// 注册表里找不到就丢弃，绝不能落到主窗口的会话上。
    fn dispatch_event_in_window(&mut self, window_id: &str, event: UiEvent) -> Vec<Effect> {
        if self.windows.get(window_id).is_none() {
            eprintln!("melody.agents：忽略已关闭子窗口 {window_id} 的事件");
            return Vec::new();
        }
        let effects = self.ui.handle_in_window(window_id, event);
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
        // 窗口的开关是**同步**的：发帧前要拿到 `request_id` 与渲染好的视图，
        // 也要在同一个 tick 里把 `popped` 快照推给 UI，才能让主窗口按钮
        // 立刻变成「收回」。文件系统类的 effect 仍走 tokio。
        let mut remote = Vec::new();
        for effect in effects {
            match effect {
                Effect::PopOutWindow { content, floating } => self.open_window(content, floating),
                Effect::ClosePoppedWindow { content } => self.close_window(&content),
                other => remote.push(other),
            }
        }
        if remote.is_empty() {
            return;
        }
        let context = self.effect_context();
        let services = self.services.clone();
        tokio::spawn(async move {
            for effect in remote {
                if services.is_cancelled() {
                    break;
                }
                crate::effects::execute(&services, &context, effect).await;
            }
        });
    }

    /// 弹出子窗口：登记 → 渲染 → 发 `open_window`，并把新快照同步给主窗口。
    fn open_window(&mut self, content: WindowContent, floating: bool) {
        if !self.services.supports_host_actions() {
            self.notify(
                "warning",
                "宿主不支持子窗口",
                "当前宿主协议低于 v2，升级宿主后再试",
            );
            return;
        }
        if let Some(existing) = self.windows.find(&content) {
            let window_id = existing.window_id.clone();
            let kind = if existing.floating {
                "浮窗"
            } else {
                "独立窗口"
            };
            self.notify("info", "窗口已经开着", format!("{kind} {window_id}"));
            self.push_window_view(&window_id);
            return;
        }
        let window_id = match self.windows.register(content.clone(), floating) {
            Ok(window_id) => window_id,
            Err(error) => {
                self.notify("warning", "无法再开子窗口", error);
                return;
            }
        };
        let Some(window) = self.windows.get(&window_id).cloned() else {
            return;
        };
        let view = self.ui.render_window(&window);
        let spec = WindowSpec {
            window_id: window_id.clone(),
            title: self.ui.window_title(&content),
            width: None,
            height: None,
            floating,
            view: view.clone(),
        };
        let request = self.services.next_host_request("open_window", &window_id);
        let sent = self.publish_host_action(&PluginFrame::OpenWindow {
            request_id: Some(request),
            spec,
        });
        if !sent {
            // 宿主不收这个帧：把注册表退回去，别留一个「开着的」幽灵窗口。
            self.windows.remove(&window_id);
            self.notify("warning", "子窗口打开失败", "宿主没有接受 open_window 帧");
            return;
        }
        self.window_views.insert(window_id, view);
        self.sync_windows_state();
    }

    /// 收回子窗口：先发 `close_window`，成功后立刻恢复主窗口状态。
    ///
    /// 宿主随后还会回 `window_closed`，那条路径是幂等的（窗口已不在注册表里
    /// 就直接忽略），所以先清本地不会漏掉清理。
    fn close_window(&mut self, content: &WindowContent) {
        let Some(window_id) = self
            .windows
            .find(content)
            .map(|window| window.window_id.clone())
        else {
            return;
        };
        let request = self.services.next_host_request("close_window", &window_id);
        let sent = self.publish_host_action(&PluginFrame::CloseWindow {
            request_id: Some(request),
            close: WindowClose {
                window_id: window_id.clone(),
            },
        });
        if sent {
            self.forget_window(&window_id);
        }
    }

    /// 从注册表里摘掉一个窗口，并把新快照推给 UI。
    fn forget_window(&mut self, window_id: &str) {
        self.window_views.remove(window_id);
        if self.windows.remove(window_id).is_some() {
            self.sync_windows_state();
        }
    }

    /// 把当前窗口快照推给 UI（主窗口的「弹出 / 收回」按钮跟着变）。
    fn sync_windows_state(&mut self) {
        self.apply_update(ViewUpdate::PoppedWindows {
            windows: self.windows.list(),
        });
    }

    /// 宿主关掉了子窗口（用户点了窗口的关闭按钮）。
    fn on_window_closed(&mut self, window_id: &str) {
        if self.windows.get(window_id).is_none() {
            return;
        }
        eprintln!("melody.agents：宿主关闭子窗口 {window_id}");
        self.forget_window(window_id);
    }

    /// 子窗口内容变了才发 `update_window`（整树视图，不手写 diff）。
    fn sync_windows(&mut self) {
        if self.windows.is_empty() {
            return;
        }
        for window in self.windows.list() {
            self.push_window_view(&window.window_id);
        }
    }

    /// 重渲染一个窗口并与上次发出的视图比较。
    fn push_window_view(&mut self, window_id: &str) {
        let Some(window) = self.windows.get(window_id).cloned() else {
            return;
        };
        let view = self.ui.render_window(&window);
        if self.window_views.get(window_id) == Some(&view) {
            return;
        }
        let frame = PluginFrame::UpdateWindow {
            request_id: None,
            update: WindowUpdate {
                window_id: window_id.to_string(),
                view: Some(view.clone()),
                patches: None,
            },
        };
        if !self.publish_host_action(&frame) {
            return;
        }
        self.window_views.insert(window_id.to_string(), view);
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
                let total = usage
                    .input_tokens
                    .saturating_add(usage.output_tokens)
                    .saturating_add(usage.cache_read_tokens)
                    .saturating_add(usage.cache_write_tokens);
                if let Some(turn) = self.turns.get_mut(session_id) {
                    turn.input_tokens = turn.input_tokens.saturating_add(usage.input_tokens);
                    turn.output_tokens = turn.output_tokens.saturating_add(usage.output_tokens);
                    turn.cache_read = turn.cache_read.saturating_add(usage.cache_read_tokens);
                    turn.cache_write = turn.cache_write.saturating_add(usage.cache_write_tokens);
                }
                // 看板卡片上的 token 累计（进程内，不落库）。
                let live = self.board_live.entry(session_id.to_string()).or_default();
                live.tokens = live.tokens.saturating_add(total);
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

    /// 记下「这段输出是会话最近的内容」（看板卡片的一行摘要）。
    fn note_board_output(&mut self, session_id: &str, text: &str) {
        let line = text
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty());
        let Some(line) = line else {
            return;
        };
        let live = self.board_live.entry(session_id.to_string()).or_default();
        live.recent = convert::truncate_chars(line, 96);
    }

    /// 追加一段流式增量（正文或思考），按「16 KiB 或 50ms」合批。
    fn push_delta(&mut self, session_id: &str, text: &str, thinking: bool) {
        let Some(turn) = self.turns.get_mut(session_id) else {
            eprintln!("melody.agents：收到没有回合归属的流式增量（会话 {session_id}），已忽略");
            return;
        };
        let mut noted: Option<String> = None;
        let should_flush = if thinking {
            turn.thinking.push_str(text);
            turn.pending_thinking.push_str(text);
            turn.pending_thinking.len() >= DELTA_FLUSH_BYTES
        } else {
            turn.content.push_str(text);
            turn.pending_content.push_str(text);
            noted = Some(text.to_string());
            turn.pending_content.len() >= DELTA_FLUSH_BYTES
        };
        // 先把「要不要挂定时器」定下来：`turn` 的借用到这里结束，后面才能
        // 同时借 `board_live` / `services`。
        let needs_timer = !should_flush && !turn.flush_scheduled;
        if needs_timer {
            turn.flush_scheduled = true;
        }
        if let Some(text) = noted {
            self.note_board_output(session_id, &text);
        }
        if should_flush {
            self.flush_turn(session_id);
        } else if needs_timer {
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
        let key = tool_timing_key(session_id, &vm.id);
        if vm.status == agents_ui::ToolCallStatus::Running {
            self.tool_started.insert(key, std::time::Instant::now());
        } else {
            self.tool_started.remove(&key);
            if vm.elapsed_ms.is_none() {
                vm.elapsed_ms = Some(0);
                vm.elapsed_label = convert::format_elapsed(0);
            }
        }
        turn.upsert_tool(vm.clone());
        {
            let live = self.board_live.entry(session_id.to_string()).or_default();
            live.current_tool = vm.name.clone();
            if !vm.summary.trim().is_empty() {
                live.recent = convert::truncate_chars(&vm.summary, 96);
            }
        }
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
            vm.output_preview = convert::preview_json(&update.raw_output);
        }
        if let Some(path) = update
            .content
            .iter()
            .flatten()
            .find_map(|content| match content {
                agents_acp::ToolCallContent::Diff { path, .. } => Some(path.clone()),
                _ => None,
            })
        {
            vm.diff_path = Some(path);
        }
        if vm.status != agents_ui::ToolCallStatus::Running {
            let key = tool_timing_key(session_id, &vm.id);
            if let Some(started) = self.tool_started.remove(&key) {
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                vm.elapsed_ms = Some(elapsed);
                vm.elapsed_label = convert::format_elapsed(elapsed);
            }
        }
        let message_id = turn.message_id.clone();
        turn.upsert_tool(vm.clone());
        {
            let live = self.board_live.entry(session_id.to_string()).or_default();
            live.current_tool = vm.name.clone();
            if !vm.summary.trim().is_empty() {
                live.recent = convert::truncate_chars(&vm.summary, 96);
            }
        }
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
            .map(permission_option_vm)
            .collect::<Vec<_>>();
        let title = if request.tool_call.title.trim().is_empty() {
            "权限审批".to_string()
        } else {
            request.tool_call.title.clone()
        };
        let detail = convert::truncate_chars(
            &request
                .tool_call
                .raw_input
                .as_ref()
                .and_then(|value| serde_json::to_string(value).ok())
                .unwrap_or_default(),
            400,
        );
        let target = request
            .tool_call
            .locations
            .first()
            .map(|location| location.path.clone())
            .unwrap_or_default();
        let permission = PermissionVm {
            kind: convert::approval_kind(Some(&request.tool_call), &title, &detail),
            summary: if target.is_empty() {
                format!(
                    "{}：{}",
                    convert::tool_kind_label(&request.tool_call.kind),
                    title
                )
            } else {
                format!(
                    "{}：{target}",
                    convert::tool_kind_label(&request.tool_call.kind)
                )
            },
            queued_count: 1,
            session_id: session_id.to_string(),
            request_id: crate::acp_manager::encode_rpc_id(&request_id),
            title,
            detail,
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
        // 这个会话如果是某条自动化的「当前一轮」，回合结束就该解除运行中标记：
        // 否则自动化会永远显示「运行中」，手动触发也会被一直拒绝。
        if self.services.end_automations_for_session(session_id) {
            self.reload(ReloadWhat::Automations).await;
        }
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
        // 成本在这里算：收到 Usage 的同一时刻按运行时的价格表折算，写进
        // `token_usage.estimated_cost_usd`。未知型号按 0 记，并在 TokenSummary
        // 的 note 里点名（不是静默当成免费）。
        let model = session
            .as_ref()
            .and_then(|s| s.model.clone())
            .unwrap_or_else(|| agents_ui::DEFAULT_MODEL.to_string());
        let estimated_cost =
            estimated_cost_usd(&model, input_tokens, output_tokens, cache_read, cache_write);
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
                usage_row.estimated_cost_usd = estimated_cost;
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

    /// 授权目录被宿主热更新：整份替换，并刷新依赖它的视图。
    ///
    /// 必须真正换掉内存里的白名单（`Guard` 每次都从这里取），否则新授权目录
    /// 下的文件仍然会被拒；刷新工作区/文件树让用户马上看到结果，无需重启。
    async fn apply_authorized_dirs(&mut self, raw_dirs: &[String]) {
        let mut dirs: Vec<PathBuf> = Vec::with_capacity(raw_dirs.len());
        for raw in raw_dirs {
            let path = PathBuf::from(raw);
            if !path.is_absolute() || path.as_os_str().is_empty() {
                eprintln!("melody.agents：忽略非绝对授权目录 `{raw}`");
                continue;
            }
            if !dirs.contains(&path) {
                dirs.push(path);
            }
        }
        // 进程环境里的授权目录永远保留：宿主热更新只应「加」，不该悄悄减掉
        // 启动时已经授予的范围。
        for existing in self.services.env.authorized_dirs() {
            if !dirs.contains(existing) {
                dirs.push(existing.clone());
            }
        }
        self.authorized_dirs = dirs.clone();
        self.services.set_authorized_dirs(dirs).await;
        self.reload(ReloadWhat::Workspaces).await;
        self.reload(ReloadWhat::FileTree).await;
    }

    /// 宿主动作（`pick_path` / `authorize_dir`）的结果回填。
    async fn handle_host_action_result(
        &mut self,
        request_id: u64,
        ok: bool,
        path: Option<String>,
        error: Option<String>,
    ) {
        let Some(action) = self.services.take_host_action(request_id) else {
            eprintln!("melody.agents：收到没有对应请求的宿主动作结果 {request_id}");
            return;
        };
        // 窗口动作没有 `path`：成功/失败都只看 `ok` 与 `error`，不能掉进下面
        // 「未选择路径」的门槛。
        if action.kind == "open_window" || action.kind == "close_window" {
            if ok {
                return;
            }
            let reason = error.unwrap_or_else(|| "宿主拒绝了窗口请求".to_string());
            let window_id = action.purpose.clone();
            if action.kind == "open_window" {
                // 窗口没开成：注册表退回去，主窗口按钮跟着恢复。
                self.forget_window(&window_id);
                self.notify("warning", "子窗口打开失败", reason);
            } else {
                // 收回失败（窗口已被用户关掉也会走到这里）：本地状态以宿主为准
                // 清干净，别让一个已经不存在的窗口继续占着按钮。
                self.forget_window(&window_id);
            }
            return;
        }
        if !ok {
            self.notify(
                "warning",
                "未选择路径",
                error.unwrap_or_else(|| "宿主没有返回路径".to_string()),
            );
            return;
        }
        let Some(path) = path.filter(|value| !value.trim().is_empty()) else {
            self.notify("warning", "未选择路径", "宿主返回了空路径");
            return;
        };
        match action.kind.as_str() {
            "pick_path" => {
                if action.purpose == "office" {
                    // 预览一个文件不需要目录授权：文件所在目录由宿主在
                    // `pick_path` 阶段已经授权过（或落在既有授权根内）。
                    // 直接把路径回填给 UI，省掉一次多余的授权往返。
                    self.apply_update(ViewUpdate::PickedPath {
                        purpose: "office".to_string(),
                        path,
                    });
                    return;
                }
                // 目录：选完立刻请宿主授权，再按用途继续（授权结果会再回来
                // 一次，走 `authorize_dir` 分支）。这里不再弹「已选择路径」
                // 通知：成功添加/切换工作区时会有一条简洁提示，否则只有失败通知。
                let purpose = action.purpose.clone();
                let request = self.services.next_host_request("authorize_dir", &purpose);
                self.publish_host_action(&PluginFrame::AuthorizeDir {
                    request_id: request,
                    path: path.clone(),
                });
            }
            "authorize_dir" => self.after_dir_authorized(&action.purpose, &path).await,
            other => eprintln!("melody.agents：未知宿主动作 `{other}`"),
        }
    }

    /// 目录授权完成后的后续动作。
    ///
    /// 侧栏「选目录」(`purpose="workspace"`)：授权成功即把目录添加为工作区并
    /// 切换过去；其余用途把路径回填给 UI（新建工作区表单 / 预览路径），用户
    /// 确认后才真正建工作区或预览 —— 选个目录不该顺手创建任何东西。
    async fn after_dir_authorized(&mut self, purpose: &str, path: &str) {
        // 宿主的授权结果只回「成功」，白名单仍以 `authorized_dirs_changed`
        // 为准；这里先把路径并入内存白名单，保证紧接着的打开/预览不被拒。
        let mut dirs = self.authorized_dirs.clone();
        let added = PathBuf::from(path);
        if added.is_absolute() && !dirs.contains(&added) {
            dirs.push(added);
            self.authorized_dirs = dirs.clone();
            self.services.set_authorized_dirs(dirs).await;
        }
        if purpose == "workspace" {
            self.select_or_create_workspace(path).await;
            return;
        }
        if purpose == "default_workspace" && self.workspaces.is_empty() {
            if let Err(error) = self.prepare_default_workspace().await {
                self.notify("warning", "默认工作区不可用", error);
            }
        }
        self.apply_update(ViewUpdate::PickedPath {
            purpose: purpose.to_string(),
            path: path.to_string(),
        });
        self.reload(ReloadWhat::Workspaces).await;
        self.reload(ReloadWhat::FileTree).await;
    }

    /// 侧栏「选目录」的结果：目录已在工作区列表就切过去，否则直接新建并切换。
    async fn select_or_create_workspace(&mut self, path: &str) {
        let root = PathBuf::from(path);
        let existing = self.workspaces.iter().find(|workspace| {
            let stored = PathBuf::from(&workspace.root_path);
            stored == root
                || root
                    .canonicalize()
                    .ok()
                    .zip(stored.canonicalize().ok())
                    .is_some_and(|(left, right)| left == right)
        });
        if let Some(workspace) = existing {
            let id = workspace.id.clone();
            let name = workspace.name.clone();
            self.selected_workspace = Some(id.clone());
            self.message_snapshots.clear();
            self.apply_update(ViewUpdate::WorkspaceSelected { id: id.clone() });
            self.spawn_effects(vec![Effect::SelectWorkspace { id }]);
            self.notify("success", "已切换工作区", name);
            return;
        }
        let name = root
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| path.to_string());
        self.spawn_effects(vec![Effect::CreateWorkspace {
            name,
            root_path: path.to_string(),
        }]);
    }

    /// 发一条宿主动作帧；v1 宿主（未握手到 v2）返回 false 并提示。
    fn publish_host_action(&self, frame: &PluginFrame) -> bool {
        if !self.services.supports_host_actions() {
            self.services
                .publisher
                .log_error("宿主协议版本低于 v2，宿主动作不可用");
            return false;
        }
        if let Err(error) = self.services.publisher.publish(frame) {
            self.services
                .publisher
                .log_error(format!("发送宿主动作失败：{}", error.describe()));
            return false;
        }
        true
    }

    async fn handle_acp_closed(&mut self, session_id: &str) {
        // Agent 进程没了：即使没有进行中的回合，也要解除绑定在这个会话上的
        // 自动化「运行中」标记。
        if self.services.end_automations_for_session(session_id) {
            self.reload(ReloadWhat::Automations).await;
        }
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
                id: String::new(),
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

/// 按整树大小估算「留下多少条消息」。
///
/// 整树体积与消息条数近似线性：直接按 `budget / size` 的比例一次算掉最旧的
/// 若干条，避免逐条 `remove(0)` 时的 O(n²) 重渲染。至少留 1 条；估算偏乐观时
/// 调用方会再减半。
fn proportional_keep(size: usize, count: usize) -> usize {
    if size == 0 || count <= 1 {
        return count;
    }
    count
        .saturating_mul(VIEW_BUDGET_BYTES)
        .checked_div(size)
        .unwrap_or(0)
        .max(1)
        .min(count - 1)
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

/// 一次回合的估算成本（美元）：按内置价格表查；查不到的型号记 0。
pub(crate) fn estimated_cost_usd(
    model: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> f64 {
    let prices = agents_runtime::tokens::PriceTable::with_builtin();
    prices
        .resolve(model)
        .map(|price| price.cost(input, output, cache_read, cache_write))
        .unwrap_or(0.0)
}

/// Token 汇总的「未定价」提示（没有未定价型号时是空串）。
pub(crate) fn unpriced_note(models: &[agents_db::UsageBucket]) -> String {
    let prices = agents_runtime::tokens::PriceTable::with_builtin();
    let mut unpriced: Vec<String> = models
        .iter()
        .map(|bucket| bucket.key.clone())
        .filter(|key| !key.trim().is_empty())
        .filter(|key| prices.resolve(key).is_none())
        .collect();
    unpriced.sort();
    unpriced.dedup();
    if unpriced.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = unpriced.iter().take(3).cloned().collect();
    let more = if unpriced.len() > shown.len() {
        format!(" 等 {} 个", unpriced.len())
    } else {
        String::new()
    };
    format!(
        "有 {} 个模型未定价，成本按 0 计：{}{more}（可在设置里补充价格表前先按 token 数估算）",
        unpriced.len(),
        shown.join("、")
    )
}

/// 看板进度：空闲 0、跑着（含等审批）0.5、出错 1.0。
///
/// 数据库的会话状态只有四态，没有「完成」；`Error` 是唯一能确定「这一回合已经
/// 结束」的状态，所以它拿满分。卡片消失前最后一帧停在 1.0，符合「进度条走到头」。
fn board_progress(status: SessionStatus) -> f32 {
    match status {
        SessionStatus::Idle => 0.0,
        SessionStatus::Running | SessionStatus::WaitingApproval => 0.5,
        SessionStatus::Error => 1.0,
    }
}

/// 看板耗时：「N 分钟」（不足一分钟按 1 分钟算，不摆一个 0 分钟给人看）。
fn board_elapsed(created_at: i64, now: i64) -> String {
    let minutes = (now - created_at).max(0) / 60_000;
    format!("{} 分钟", minutes.max(1))
}

/// 工具耗时表的键：同一工具 id 在不同会话里不能互相覆盖。
fn tool_timing_key(session_id: &str, tool_call_id: &str) -> String {
    format!("{session_id}\u{1f}{tool_call_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_upsert_keeps_order_and_replaces_by_id() {
        let mut turn = TurnState::new("m1".to_string());
        turn.upsert_tool(agents_ui::ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: "a".to_string(),
            name: "read".to_string(),
            ..Default::default()
        });
        turn.upsert_tool(agents_ui::ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: "b".to_string(),
            name: "write".to_string(),
            ..Default::default()
        });
        turn.upsert_tool(agents_ui::ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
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
                ..Default::default()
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

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_replay_is_pushed_only_once() -> Result<(), Box<dyn std::error::Error>> {
        let rig = crate::test_support::TestRig::new()?;
        let recorder = RecordingWriter::default();
        let (publisher, _writer) = crate::sink::spawn_writer_to(recorder.clone());
        let mut app = App::new(rig.services.clone(), publisher);
        let spec = agents_runtime::pty::PtySpec::new(rig.authorized.path(), "/bin/cat");
        let pane = rig.services.pty.spawn(spec, rig.services.tx.clone())?;
        rig.services.pty.write(&pane.pane_id, b"hello-replay\n")?;

        // 等回放缓冲里出现输出（cat 会回显写入的字节）。
        let mut captured = false;
        for _ in 0..200 {
            let has_output = rig
                .services
                .pty
                .replay(&pane.pane_id)
                .map(|bytes| !bytes.is_empty())
                .unwrap_or(false);
            if has_output {
                captured = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(captured, "回放缓冲应拿到 cat 的回显");

        app.replay_terminals_once().await;
        assert!(
            recorder.wait_for("terminal_output"),
            "首次 render 应补发回放帧：{}",
            recorder.text()
        );
        let first = recorder.text();
        app.replay_terminals_once().await;
        assert_eq!(recorder.text(), first, "回放只允许发生一次");

        rig.services.pty.remove(&pane.pane_id)?;
        Ok(())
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
    fn proportional_keep_trims_most_of_the_excess_in_one_shot() {
        // 整树体积与消息条数近似线性：超一倍就一次砍掉一半，而不是逐条 remove(0)。
        assert_eq!(proportional_keep(VIEW_BUDGET_BYTES * 2, 100), 50);
        assert_eq!(proportional_keep(VIEW_BUDGET_BYTES * 4, 100), 25);
        // 永远至少留一条、且必须真的丢掉一条（否则调用方会空转）。
        assert_eq!(proportional_keep(VIEW_BUDGET_BYTES * 4, 1), 1);
        assert_eq!(proportional_keep(VIEW_BUDGET_BYTES + 1, 2), 1);
        assert_eq!(proportional_keep(usize::MAX, 100), 1);
        assert_eq!(proportional_keep(0, 10), 10);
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

    // ── UI P1：终端状态 / 看板字段 / 设置持久化 / 看板列数 ──────────────

    #[tokio::test]
    async fn terminal_exit_reports_the_status_before_the_pane_is_removed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        app.apply_update(ViewUpdate::TerminalOpened {
            pane: agents_ui::TerminalPaneVm {
                pane_id: "term-1".to_string(),
                title: "终端".to_string(),
                cols: 80,
                rows: 24,
            },
        });
        app.handle(Msg::TerminalExited {
            pane_id: "term-1".to_string(),
            code: 3,
        })
        .await;
        let rendered = serde_json::to_string(&app.render())?;
        assert!(
            rendered.contains("已退出（3）"),
            "终端状态条要显示退出码：{rendered}"
        );
        // pane 不会自动消失（否则退出码根本来不及看）：由用户点「关闭」清理。
        assert!(rendered.contains("term-1"), "退出后 pane 仍然保留");
        Ok(())
    }

    #[test]
    fn board_cards_carry_tool_tokens_and_recent_output() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        // 会话进入运行态 + 一个回合（否则 token 只来自 board_live）。
        let mut session = Session::new("w1", "claude-code", "看板卡片");
        session.id = "s1".to_string();
        session.status = SessionStatus::Running;
        app.sessions.push(session);
        app.turns
            .insert("s1".to_string(), TurnState::new("m1".to_string()));
        app.board_live.insert(
            "s1".to_string(),
            BoardLive {
                current_tool: "read_file".to_string(),
                recent: "看见了 src/main.rs".to_string(),
                tokens: 1234,
            },
        );
        let cards = app.build_board_cards();
        let card = cards.first().ok_or("应当有一张卡片")?;
        assert_eq!(card.current_tool, "read_file");
        assert_eq!(card.tokens, 1234);
        assert_eq!(card.recent, "看见了 src/main.rs");
        assert!((card.progress - 0.5).abs() < f32::EPSILON, "运行中进度 0.5");
        assert!(
            card.elapsed_label.ends_with("分钟"),
            "{}",
            card.elapsed_label
        );
        Ok(())
    }

    /// ACP 事件真的会写进看板字段（不是只有手工塞的 `board_live`）。
    #[tokio::test]
    async fn acp_events_feed_the_board_live_fields() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, _recorder) = app_with_active_session()?;
        let mut session = Session::new("w1", "claude-code", "看板卡片");
        session.id = "s1".to_string();
        session.status = SessionStatus::Running;
        app.sessions.push(session);
        app.turns
            .insert("s1".to_string(), TurnState::new("m1".to_string()));
        let call = ToolCall {
            tool_call_id: "t1".to_string(),
            title: "读取文件".to_string(),
            ..ToolCall::default()
        };
        app.handle(Msg::Acp {
            session_id: "s1".to_string(),
            event: SessionEvent::ToolCall { tool_call: call },
        })
        .await;
        app.handle(Msg::Acp {
            session_id: "s1".to_string(),
            event: SessionEvent::Usage {
                usage: agents_acp::Usage {
                    input_tokens: 100,
                    output_tokens: 40,
                    cache_read_tokens: 10,
                    cache_write_tokens: 0,
                    total_tokens: 0,
                },
            },
        })
        .await;
        let cards = app.build_board_cards();
        let card = cards.first().ok_or("应当有一张卡片")?;
        assert_eq!(card.current_tool, "读取文件");
        assert_eq!(card.tokens, 150, "token 要累加输入/输出/缓存");
        Ok(())
    }

    #[test]
    fn board_progress_maps_the_four_session_states() {
        assert!((board_progress(SessionStatus::Idle) - 0.0).abs() < f32::EPSILON);
        assert!((board_progress(SessionStatus::Running) - 0.5).abs() < f32::EPSILON);
        assert!((board_progress(SessionStatus::WaitingApproval) - 0.5).abs() < f32::EPSILON);
        assert!((board_progress(SessionStatus::Error) - 1.0).abs() < f32::EPSILON);
        assert_eq!(board_elapsed(0, 30_000), "1 分钟");
        assert_eq!(board_elapsed(0, 5 * 60_000), "5 分钟");
    }

    #[tokio::test]
    async fn settings_are_persisted_and_survive_a_restart() -> Result<(), Box<dyn std::error::Error>>
    {
        let (mut app, rig, _recorder) = app_with_active_session()?;
        app.apply_setting(
            crate::settings::KEY_MAX_PARALLEL,
            agents_protocol::SettingValue::Number(9.0),
        )
        .await;
        let path = crate::settings::settings_path(rig.config.path());
        assert!(path.is_file(), "设置应当落盘：{}", path.display());
        let persisted = crate::settings::load_persisted(rig.config.path());
        assert_eq!(
            persisted
                .get(crate::settings::KEY_MAX_PARALLEL)
                .and_then(|value| value.as_number()),
            Some(9.0)
        );

        // 模拟重启：宿主给的默认值不该覆盖插件持久化的值。
        let host = Settings::from_values(SettingsValues::new());
        let merged = Settings::from_host_and_persisted(SettingsValues::new(), persisted.clone());
        assert_eq!(merged.max_parallel(), 9, "重启后要读回插件的值");
        assert_eq!(host.max_parallel(), 4);

        // 私有键以插件自己的 settings.json 为准：宿主残留的旧值不会覆盖它。
        let mut explicit = SettingsValues::new();
        explicit.insert(
            crate::settings::KEY_MAX_PARALLEL,
            agents_protocol::SettingValue::Number(2.0),
        );
        let merged = Settings::from_host_and_persisted(explicit, persisted);
        assert_eq!(
            merged.max_parallel(),
            9,
            "max_parallel 已迁入插件私有设置，宿主旧值只能通过一次性迁移写入"
        );
        Ok(())
    }

    #[test]
    fn board_columns_are_persisted_as_a_plugin_private_key(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, rig, _recorder) = app_with_active_session()?;
        app.settings.insert_extra(
            KEY_BOARD_COLUMNS,
            agents_protocol::SettingValue::Number(4.0),
        );
        app.persist_settings();
        let text = std::fs::read_to_string(crate::settings::settings_path(rig.config.path()))?;
        assert!(text.contains("board_columns"), "{text}");
        let persisted = crate::settings::load_persisted(rig.config.path());
        let merged = Settings::from_host_and_persisted(SettingsValues::new(), persisted);
        assert_eq!(merged.board_columns(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn set_board_columns_clamps_and_republishes_the_view(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, rig, recorder) = app_with_active_session()?;
        app.handle(Msg::SetBoardColumns { columns: 9 }).await;
        assert_eq!(app.settings().board_columns(), 4, "越界值要夹紧");
        assert!(
            recorder.wait_for("view_replaced"),
            "列数是结构变化，应当整树重发"
        );
        let text = std::fs::read_to_string(crate::settings::settings_path(rig.config.path()))?;
        assert!(text.contains("board_columns"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn finish_turn_writes_the_estimated_cost() -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, rig, _recorder) = app_with_active_session()?;
        // `token_usage.session_id` 有外键：会话要先真的落库，否则插入会被
        // SQLite 静默拒绝（`foreign_keys = ON`）。
        let workspace = Workspace::new("w1", rig.authorized.path().to_string_lossy().to_string());
        rig.services.repos.workspaces.insert(&workspace)?;
        let mut session = Session::new(&workspace.id, "claude-code", "成本");
        session.id = "s1".to_string();
        session.model = Some("gpt-4o".to_string());
        rig.services.repos.sessions.insert(&session)?;
        app.sessions.push(session);
        let mut turn = TurnState::new("m1".to_string());
        turn.input_tokens = 1_000_000;
        turn.output_tokens = 1_000_000;
        app.turns.insert("s1".to_string(), turn);
        app.finish_turn("s1", None, None).await;

        let rows = rig.services.repos.tokens.list_page(0, 10)?;
        assert_eq!(rows.len(), 1, "一回合应当记一行用量");
        assert!(
            (rows[0].estimated_cost_usd - 12.5).abs() < 1e-6,
            "gpt-4o 一百万输入 + 一百万输出应当是 12.5 美元：{}",
            rows[0].estimated_cost_usd
        );
        Ok(())
    }

    #[tokio::test]
    async fn local_ui_event_pushes_a_fresh_view_immediately(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, _rig, recorder) = app_with_active_session()?;
        app.handle(Msg::Host(agents_protocol::HostFrame::Dispatch {
            request_id: 7,
            event: UiEvent::TabSelected {
                id: "center-tabs".to_string(),
                tab_id: "center-tab-board".to_string(),
            },
            settings: agents_protocol::SettingsValues::default(),
            window_id: None,
        }))
        .await;
        assert!(
            recorder.wait_for("view_replaced"),
            "纯本地状态变更也要立刻把新树推给宿主：{}",
            recorder.text()
        );
        let rendered = serde_json::to_string(&app.render())?;
        assert!(
            rendered.contains("board-column-todo"),
            "应当切到看板：{rendered}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn picking_a_directory_switches_to_the_existing_workspace(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut app, rig, _recorder) = app_with_active_session()?;
        let root = rig.authorized.path().to_string_lossy().to_string();
        // 已有一个工作区指向这个目录：选目录应该切过去，而不是再建一个。
        let mut workspace = Workspace::new("w1", root.clone());
        workspace.id = "w1".to_string();
        app.workspaces = vec![workspace];
        // 宿主回调：目录已授权。授权用途 `workspace` 应当直接切过去。
        let request = app.services.next_host_request("authorize_dir", "workspace");
        app.handle_host_action_result(request, true, Some(root), None)
            .await;
        assert_eq!(
            app.selected_workspace.as_deref(),
            Some("w1"),
            "已存在的目录应当直接切换，而不是再建一个工作区"
        );
        assert_eq!(app.workspaces.len(), 1, "不能重复创建工作区");
        Ok(())
    }

    #[test]
    fn approval_options_carry_the_real_scope() {
        use agents_acp::{PermissionOption, PermissionOptionKind};
        let option = |kind| PermissionOption {
            option_id: "allow-always".to_string(),
            name: "始终允许".to_string(),
            kind,
        };
        assert_eq!(
            permission_option_vm(&option(PermissionOptionKind::AllowAlways))
                .scope
                .as_deref(),
            Some("本会话")
        );
        assert_eq!(
            permission_option_vm(&option(PermissionOptionKind::AllowOnce))
                .scope
                .as_deref(),
            Some("本次")
        );
        assert_eq!(
            permission_option_vm(&option(PermissionOptionKind::Unknown(String::new()))).scope,
            None
        );
    }
}
