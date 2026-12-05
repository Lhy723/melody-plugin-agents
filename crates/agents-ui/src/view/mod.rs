//! 三栏工作台状态机。
//!
//! # 这个模块为什么存在
//!
//! 宿主只认两样东西：一棵 [`ViewNode`] 树，和一串 [`ViewPatchOp`] 补丁。插件的
//! 全部界面逻辑就是「把状态翻译成这两样」。翻译过程必须是**纯函数**：
//!
//! - 不读文件、不发网络、不起进程、不取系统时间、不用随机数、不设定时器；
//! - 所有副作用都以 [`Effect`] 出站，由 daemon 执行；
//! - 所有数据都从 [`ViewUpdate`] 入站，由 daemon 注入。
//!
//! 于是「同一状态渲染两次结果相等」，空闲时 CPU 占用为零，整套交互可以在没有
//! 宿主、没有数据库的情况下用单元测试跑完。
//!
//! # 三栏骨架
//!
//! ```text
//! Page
//! ├─ sidebar  …… 工作区 / 检索 / 标签 / 会话树 / 用量 / 看板入口
//! └─ content = Split(vertical, content-vsplit)
//!    ├─ first  = Split(horizontal, content-hsplit)
//!    │  ├─ first  = VStack[ Tabs(center-tabs), 当前页 ]
//!    │  └─ second = VStack[ Tabs(right-tabs), 文件 / 代码 / 差异 / 仓库 ]
//!    └─ second = 终端区（Tabs + terminal 槽）
//! ```
//!
//! 分栏比例存的是**底部/右侧占比**：`ratio` 字段在宿主语义里是「第一侧占比」，
//! 所以渲染时取 `1 - bottom_ratio`，拖拽回来时再翻回去 —— 这样 `bottom_ratio`
//! 的含义与数据库列 `workspaces.bottom_ratio` 完全一致，不会在两层之间反复取反。

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use agents_protocol::{
    SettingValue, SettingsValues, SplitDirection, UiEvent, ViewNode, ViewPatchOp,
};

use crate::effect::Effect;
use crate::ids::*;
use crate::model::*;
use crate::setting::{SettingKind, SettingSpec, SettingsDraft};
use crate::text::truncate_bytes;
use crate::update::ViewUpdate;

mod board;
mod center;
mod conversation;
mod modals;
mod node;
mod right;
mod settings_page;
mod sidebar;
mod terminal;
mod tokens;

use node::*;

/// 单次 `apply` 返回的补丁总字节上限。
///
/// 超过这个量级时「增量」已经不比整树便宜，而且大补丁会把宿主那一帧的
/// 序列化开销顶上去；直接让调用方整树重发更划算，也更容易排查。
pub const MAX_APPLY_BYTES: usize = 48 * 1024;

/// 会话消息的保留条数（与宿主 `MAX_VIRTUAL_LIST_CHILDREN` 对齐）。
const MAX_MESSAGES: usize = 2000;

/// 站内通知的保留条数（避免通知区无限长）。
const MAX_NOTICES: usize = 6;

/// 底部终端默认占比。
const DEFAULT_BOTTOM_RATIO: f32 = 0.28;
/// 右抽屉默认占比（第一侧占比，即中间区占 72%）。
const DEFAULT_RIGHT_RATIO: f32 = 0.72;

/// Markdown 进 `Widget.props` 时的字节预算。
///
/// 宿主上限是 64 KiB（序列化后），留出 JSON 包装与转义的余量。
const MARKDOWN_PROP_LIMIT: usize = 48 * 1024;

/// 差异进 `Widget.props` 时的字节预算（需求规定 60 KiB 截断）。
const DIFF_PROP_LIMIT: usize = 60 * 1024;

/// 中间区的五个标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CenterTab {
    Conversation,
    Code,
    Diff,
    Board,
    Tokens,
}

impl CenterTab {
    const ALL: [Self; 5] = [
        Self::Conversation,
        Self::Code,
        Self::Diff,
        Self::Board,
        Self::Tokens,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Conversation => "center-tab-conversation",
            Self::Code => "center-tab-code",
            Self::Diff => "center-tab-diff",
            Self::Board => "center-tab-board",
            Self::Tokens => "center-tab-tokens",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Conversation => "对话",
            Self::Code => "代码",
            Self::Diff => "差异",
            Self::Board => "看板",
            Self::Tokens => "统计",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.id() == id)
    }
}

/// 右抽屉的四个标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RightTab {
    Files,
    Code,
    Diff,
    Repo,
}

impl RightTab {
    const ALL: [Self; 4] = [Self::Files, Self::Code, Self::Diff, Self::Repo];

    fn id(self) -> &'static str {
        match self {
            Self::Files => "right-tab-files",
            Self::Code => "right-tab-code",
            Self::Diff => "right-tab-diff",
            Self::Repo => "right-tab-repo",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Files => "文件",
            Self::Code => "代码",
            Self::Diff => "差异",
            Self::Repo => "仓库",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.id() == id)
    }
}

/// 设置页的五个分区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Skills,
    Mcp,
    Automations,
    Sync,
}

impl SettingsTab {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Skills,
        Self::Mcp,
        Self::Automations,
        Self::Sync,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::General => "settings-tab-general",
            Self::Skills => "settings-tab-skills",
            Self::Mcp => "settings-tab-mcp",
            Self::Automations => "settings-tab-automations",
            Self::Sync => "settings-tab-sync",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::Skills => "技能",
            Self::Mcp => "MCP",
            Self::Automations => "自动化",
            Self::Sync => "同步",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.id() == id)
    }
}

/// 一条消息在树里的四个 id。
///
/// 消息正文、思考、工具卡三处都要被增量补丁定位，所以 id 必须一起分配：
/// 从 `msg-<stem>` 派生出 `msg-md-<stem>` / `msg-think-md-<stem>` /
/// `msg-tools-<stem>`，四者同源，永远不会各写一套对不上。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MessageNodeIds {
    /// 正文 Markdown Widget（`set_widget_props` 的目标）。
    markdown: String,
    /// 思考 Markdown Widget（`set_widget_props` 的目标）。
    thinking: String,
    /// 思考折叠面板本体（`replace_node` 的目标）。
    thinking_accordion: String,
    /// 工具折叠面板本体（`replace_node` 的目标）。
    tool_accordion: String,
}

impl MessageNodeIds {
    /// 由正文 Widget id 反推消息 id 段（`msg-md-<stem>` → `<stem>`）。
    fn stem(&self) -> &str {
        self.markdown.strip_prefix("msg-md-").unwrap_or("msg")
    }

    /// 消息容器 id（`msg-<stem>`）。
    fn node(&self) -> String {
        format!("msg-{}", self.stem())
    }

    /// 内联差异 Widget id（`msg-diff-<stem>`）。
    fn diff(&self) -> String {
        format!("msg-diff-{}", self.stem())
    }
}

/// 最近一次渲染的索引：哪些 id 在树上、消息列表有几个孩子。
///
/// `render` 是 `&self`，但宿主需要用「刚才那棵树里有没有这个节点」来决定能不能
/// 发增量补丁，所以这里用 `RefCell` 记录一份指纹。它不影响渲染结果（纯函数性
/// 由测试守住），只影响「补丁还是整树」的选择。
#[derive(Debug, Default)]
struct RenderedSnapshot {
    ids: BTreeSet<String>,
    message_count: Option<usize>,
}

impl RenderedSnapshot {
    fn walk(&mut self, node: &ViewNode) {
        match node {
            ViewNode::VStack { children, .. }
            | ViewNode::HStack { children, .. }
            | ViewNode::Grid { children, .. } => {
                for child in children {
                    self.walk(child);
                }
            }
            ViewNode::Spacer | ViewNode::Divider => {}
            ViewNode::Box { id, child, .. } => {
                if let Some(id) = id {
                    self.ids.insert(id.clone());
                }
                self.walk(child);
            }
            ViewNode::Split {
                id, first, second, ..
            } => {
                if let Some(id) = id {
                    self.ids.insert(id.clone());
                }
                self.walk(first);
                self.walk(second);
            }
            ViewNode::Scroll { child } | ViewNode::Card { child, .. } => self.walk(child),
            ViewNode::Transition { child, .. } => self.walk(child),
            ViewNode::Text { .. }
            | ViewNode::Badge { .. }
            | ViewNode::Icon { .. }
            | ViewNode::Progress { .. }
            | ViewNode::Empty { .. }
            | ViewNode::Alert { .. }
            | ViewNode::Avatar { .. }
            | ViewNode::Skeleton { .. }
            | ViewNode::Table { .. } => {}
            ViewNode::Button { id, .. }
            | ViewNode::Input { id, .. }
            | ViewNode::Textarea { id, .. }
            | ViewNode::MentionInput { id, .. }
            | ViewNode::Switch { id, .. }
            | ViewNode::Tabs { id, .. }
            | ViewNode::List { id, .. }
            | ViewNode::Tree { id, .. }
            | ViewNode::Checkbox { id, .. }
            | ViewNode::Select { id, .. }
            | ViewNode::Slider { id, .. }
            | ViewNode::Breadcrumb { id, .. }
            | ViewNode::Pagination { id, .. }
            | ViewNode::Widget { id, .. }
            | ViewNode::Canvas { id, .. } => {
                self.ids.insert(id.clone());
            }
            ViewNode::VirtualList { id, children, .. } => {
                self.ids.insert(id.clone());
                if id == MESSAGES {
                    self.message_count = Some(children.len());
                }
                for child in children {
                    self.walk(child);
                }
            }
            ViewNode::Accordion { id, items } => {
                self.ids.insert(id.clone());
                for item in items {
                    self.walk(&item.content);
                }
            }
            ViewNode::Modal { id, child, .. } => {
                self.ids.insert(id.clone());
                self.walk(child);
            }
            ViewNode::Page { sidebar, content } => {
                if let Some(sidebar) = sidebar {
                    self.walk(sidebar);
                }
                self.walk(content);
            }
            ViewNode::Presence { id, child, .. } => {
                self.ids.insert(id.clone());
                self.walk(child);
            }
        }
    }
}

/// 新建工作区模态的草稿。
#[derive(Debug, Default)]
struct NewWorkspaceDraft {
    open: bool,
    name: String,
    root: String,
}

/// 提交模态的草稿。
#[derive(Debug, Default)]
struct CommitDraft {
    open: bool,
    message: String,
}

/// 新建议题模态的草稿。
#[derive(Debug, Default)]
struct IssueDraft {
    open: bool,
    title: String,
    body: String,
}

/// 三栏工作台的状态机。
///
/// 一个实例对应宿主里的一个插件页面。生命周期完全由 daemon 掌控：`new` 之后
/// 反复 `apply` / `handle` / `render`，进程退出即丢弃。
#[derive(Debug)]
pub struct AgentsView {
    // —— 设置 ——
    settings: SettingsValues,
    schema: Vec<SettingSpec>,
    draft: SettingsDraft,
    settings_dirty: bool,
    settings_open: bool,
    settings_tab: SettingsTab,
    field_ids: Vec<(String, String)>,

    // —— 工作区与会话 ——
    workspaces: Vec<WorkspaceVm>,
    active_workspace: Option<String>,
    sessions: Vec<SessionVm>,
    active_session: Option<String>,
    session_nodes: BTreeMap<String, String>,
    session_node_ids: BTreeSet<String>,

    // —— 消息 ——
    messages: BTreeMap<String, Vec<MessageVm>>,
    message_nodes: BTreeMap<(String, String), MessageNodeIds>,
    node_ids_used: BTreeSet<String>,
    messages_loading: bool,
    expanded_accordions: BTreeSet<String>,

    // —— 输入区 ——
    agents: Vec<ViewSelectOption>,
    models: Vec<ViewSelectOption>,
    composer: ComposerState,
    busy: BTreeSet<String>,
    mentions: Vec<ViewSelectOption>,
    tag_input: String,
    tag_selected: BTreeSet<String>,
    tree_expanded: BTreeMap<String, bool>,

    // —— 布局 ——
    center_tab: CenterTab,
    right_tab: RightTab,
    bottom_ratio: f32,
    right_ratio: f32,

    // —— 终端 ——
    terminals: Vec<TerminalPaneVm>,
    active_terminal: Option<String>,
    terminal_bytes: u64,

    // —— 文件与差异 ——
    file_tree: Vec<agents_protocol::TreeNode>,
    file_paths: BTreeMap<String, String>,
    file_expanded: BTreeSet<String>,
    file_selected: Option<String>,
    file_filter: String,
    open_file: Option<OpenFileVm>,
    file_loading: bool,
    diff: Option<DiffVm>,
    diff_mode: DiffMode,

    // —— 仓库 ——
    repo_connection: Option<String>,
    issues: Vec<IssueVm>,
    pulls: Vec<PullVm>,
    checks: Vec<CheckVm>,
    issue_select: Option<u64>,
    pull_select: Option<u64>,

    // —— 看板 / 统计 ——
    todos: Vec<TodoVm>,
    todo_title: String,
    todo_prompt: String,
    todo_agent: String,
    board: Vec<BoardCardVm>,
    tokens: TokenSummaryVm,
    usage_today: UsageToday,

    // —— 扩展（设置页内） ——
    skills: Vec<SkillVm>,
    mcp: Vec<McpServerVm>,
    automations: Vec<AutomationVm>,
    skill_name: String,
    skill_agent: String,
    mcp_spec: String,
    backup_path: String,
    local_server: bool,
    sync_config: String,
    sync_configs: Vec<ViewSelectOption>,

    // —— 通知与模态 ——
    notices: Vec<NoticeVm>,
    last_error: Option<String>,
    approval: Option<PermissionVm>,
    new_workspace: NewWorkspaceDraft,
    commit: CommitDraft,
    issue: IssueDraft,

    // —— 检索 ——
    search: String,
    search_scope: SearchScope,
    hits: Vec<SearchHitVm>,

    // —— 渲染指纹 ——
    rendered: RefCell<RenderedSnapshot>,
    full_render_required: Cell<bool>,
}

impl Default for AgentsView {
    fn default() -> Self {
        Self::new(SettingsValues::new(), Vec::new())
    }
}

impl AgentsView {
    /// 用落盘设置与设置声明构造状态机。
    pub fn new(settings: SettingsValues, schema: Vec<SettingSpec>) -> Self {
        let draft = SettingsDraft::new(&schema, &settings);
        let field_ids = build_field_ids(&schema);
        Self {
            settings,
            schema,
            draft,
            settings_dirty: false,
            settings_open: false,
            settings_tab: SettingsTab::General,
            field_ids,

            workspaces: Vec::new(),
            active_workspace: None,
            sessions: Vec::new(),
            active_session: None,
            session_nodes: BTreeMap::new(),
            session_node_ids: BTreeSet::new(),

            messages: BTreeMap::new(),
            message_nodes: BTreeMap::new(),
            node_ids_used: BTreeSet::new(),
            messages_loading: false,
            expanded_accordions: BTreeSet::new(),

            agents: fallback_agents(),
            models: fallback_models(),
            composer: ComposerState::default(),
            busy: BTreeSet::new(),
            mentions: Vec::new(),
            tag_input: String::new(),
            tag_selected: BTreeSet::new(),
            tree_expanded: BTreeMap::new(),

            center_tab: CenterTab::Conversation,
            right_tab: RightTab::Files,
            bottom_ratio: DEFAULT_BOTTOM_RATIO,
            right_ratio: DEFAULT_RIGHT_RATIO,

            terminals: Vec::new(),
            active_terminal: None,
            terminal_bytes: 0,

            file_tree: Vec::new(),
            file_paths: BTreeMap::new(),
            file_expanded: BTreeSet::new(),
            file_selected: None,
            file_filter: String::new(),
            open_file: None,
            file_loading: false,
            diff: None,
            diff_mode: DiffMode::Unified,

            repo_connection: None,
            issues: Vec::new(),
            pulls: Vec::new(),
            checks: Vec::new(),
            issue_select: None,
            pull_select: None,

            todos: Vec::new(),
            todo_title: String::new(),
            todo_prompt: String::new(),
            todo_agent: DEFAULT_AGENT.to_string(),
            board: Vec::new(),
            tokens: TokenSummaryVm::default(),
            usage_today: UsageToday::default(),

            skills: Vec::new(),
            mcp: Vec::new(),
            automations: Vec::new(),
            skill_name: String::new(),
            skill_agent: DEFAULT_AGENT.to_string(),
            mcp_spec: String::new(),
            backup_path: String::new(),
            local_server: false,
            sync_config: DEFAULT_SYNC_CONFIG.to_string(),
            sync_configs: default_sync_configs(),

            notices: Vec::new(),
            last_error: None,
            approval: None,
            new_workspace: NewWorkspaceDraft::default(),
            commit: CommitDraft::default(),
            issue: IssueDraft::default(),

            search: String::new(),
            search_scope: SearchScope::Session,
            hits: Vec::new(),

            rendered: RefCell::new(RenderedSnapshot::default()),
            full_render_required: Cell::new(false),
        }
    }

    /// 宿主在 `settings_changed` 帧里送来的新设置快照。
    ///
    /// 如果用户正在设置页里改东西（草稿脏），保留草稿，避免用户的输入被一次
    /// 无关的外部刷新冲掉。
    pub fn apply_settings(&mut self, settings: SettingsValues) {
        self.settings = settings;
        if !self.settings_dirty {
            self.draft = SettingsDraft::new(&self.schema, &self.settings);
        }
    }

    /// 当前输入区状态（daemon 用来做「未发送草稿」持久化）。
    pub fn composer(&self) -> &ComposerState {
        &self.composer
    }

    /// 当前会话 id。
    pub fn active_session_id(&self) -> Option<&str> {
        self.active_session.as_deref()
    }

    /// 是否已经要求调用方整树重发。
    pub fn full_render_required(&self) -> bool {
        self.full_render_required.get()
    }

    /// 取走「整树重发」标记。
    pub fn take_full_render(&mut self) -> bool {
        let flag = self.full_render_required.get();
        self.full_render_required.set(false);
        flag
    }

    // ───────────────────────────── 渲染 ─────────────────────────────

    /// 渲染整棵树，并记录「这棵树里有哪些 id」。
    ///
    /// 记录动作只影响后续能不能发增量补丁，不改变返回结果：同一个状态调用两次
    /// 得到两棵相等的树。
    pub fn render(&self) -> ViewNode {
        let tree = ViewNode::Page {
            sidebar: Some(Box::new(self.build_sidebar())),
            content: Box::new(self.build_content()),
        };
        self.record(&tree);
        tree
    }

    /// 单独渲染某一页。
    ///
    /// 设置页是独立页面（宿主把它挂到设置入口）；其余四页复用主骨架，只是把
    /// 中间区固定成对应标签，方便「新开一个只显示看板的窗口」这类用法。
    pub fn render_page(&self, page: PageId) -> ViewNode {
        let tree = match page {
            PageId::Settings => self.build_settings_page(),
            PageId::Conversation => self.build_single_page(CenterTab::Conversation),
            PageId::Code => self.build_single_page(CenterTab::Code),
            PageId::Diff => self.build_single_page(CenterTab::Diff),
            PageId::Board => self.build_single_page(CenterTab::Board),
            PageId::Tokens => self.build_single_page(CenterTab::Tokens),
        };
        self.record(&tree);
        tree
    }

    fn build_single_page(&self, tab: CenterTab) -> ViewNode {
        let mut children = vec![
            self.build_notices(),
            tabs(CENTER_TABS, self.build_center_tabs(), tab.id()),
            self.build_center_content(tab),
        ];
        children.extend(self.build_modals());
        ViewNode::Page {
            sidebar: Some(Box::new(self.build_sidebar())),
            content: Box::new(vstack(children)),
        }
    }

    fn record(&self, tree: &ViewNode) {
        let mut snapshot = RenderedSnapshot::default();
        snapshot.walk(tree);
        *self.rendered.borrow_mut() = snapshot;
        // 整树已经是最新的，之前的「必须重发」自然失效。
        self.full_render_required.set(false);
    }

    fn build_content(&self) -> ViewNode {
        ViewNode::Split {
            id: Some(CONTENT_VSPLIT.to_string()),
            direction: SplitDirection::Vertical,
            resizable: true,
            first: Box::new(ViewNode::Split {
                id: Some(CONTENT_HSPLIT.to_string()),
                direction: SplitDirection::Horizontal,
                resizable: true,
                first: Box::new(self.build_center()),
                second: Box::new(self.build_right()),
                ratio: self.right_ratio.clamp(0.05, 0.95),
            }),
            second: Box::new(self.build_terminal_region()),
            ratio: self.top_ratio(),
        }
    }

    /// 主区（第一侧）占比 = 1 - 底部占比。
    fn top_ratio(&self) -> f32 {
        (1.0 - self.bottom_ratio).clamp(0.05, 0.95)
    }

    fn build_center(&self) -> ViewNode {
        let mut children = vec![
            self.build_notices(),
            tabs(CENTER_TABS, self.build_center_tabs(), self.center_tab.id()),
            self.build_center_content(self.center_tab),
        ];
        // 模态挂在中间区末尾：宿主用窗口坐标系绘制它们，位置不受这层影响，
        // 但结构上离使用它的页面最近，也不会把 `content` 从 `Split` 变成 `VStack`
        // （三栏骨架的结构断言依赖这一点）。
        children.extend(self.build_modals());
        vstack(children)
    }

    fn build_center_tabs(&self) -> Vec<agents_protocol::TabSpec> {
        CenterTab::ALL
            .into_iter()
            .map(|section| {
                let mut spec = tab(section.id(), section.label());
                if section == CenterTab::Board {
                    let running = self
                        .board
                        .iter()
                        .filter(|card| card.status.is_busy())
                        .count();
                    if running > 0 {
                        spec.badge = Some(format!("{running}"));
                    }
                }
                if section == CenterTab::Conversation {
                    if let Some(session_id) = &self.active_session {
                        let streaming = self
                            .busy
                            .contains(session_id)
                            .then_some("流式")
                            .map(str::to_string);
                        spec.badge = streaming;
                    }
                }
                spec
            })
            .collect()
    }

    fn build_center_content(&self, tab: CenterTab) -> ViewNode {
        match tab {
            CenterTab::Conversation => self.build_conversation(),
            CenterTab::Code => self.build_code_pane("center"),
            CenterTab::Diff => self.build_diff_pane("center"),
            CenterTab::Board => self.build_board(),
            CenterTab::Tokens => self.build_tokens(),
        }
    }

    fn build_right(&self) -> ViewNode {
        vstack(vec![
            tabs(RIGHT_TABS, self.build_right_tabs(), self.right_tab.id()),
            self.build_right_content(),
        ])
    }

    fn build_right_tabs(&self) -> Vec<agents_protocol::TabSpec> {
        RightTab::ALL
            .into_iter()
            .map(|section| {
                let mut spec = tab(section.id(), section.label());
                if section == RightTab::Diff {
                    if let Some(diff) = &self.diff {
                        if diff.hunk_count > 0 {
                            spec.badge = Some(format!("{}", diff.hunk_count));
                        }
                    }
                }
                if section == RightTab::Repo && !self.pulls.is_empty() {
                    spec.badge = Some(format!("{}", self.pulls.len()));
                }
                spec
            })
            .collect()
    }

    fn build_right_content(&self) -> ViewNode {
        match self.right_tab {
            RightTab::Files => self.build_files_pane(),
            RightTab::Code => self.build_code_pane("right"),
            RightTab::Diff => self.build_diff_pane("right"),
            RightTab::Repo => self.build_repo_pane(),
        }
    }

    fn build_notices(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if let Some(error) = &self.last_error {
            children.push(alert(
                "出错了",
                Some(error.clone()),
                agents_protocol::ColorToken::Danger,
            ));
        }
        for notice in &self.notices {
            let tone = match notice.level {
                NoticeLevel::Info => agents_protocol::ColorToken::Primary,
                NoticeLevel::Success => agents_protocol::ColorToken::Success,
                NoticeLevel::Warning => agents_protocol::ColorToken::Warning,
                NoticeLevel::Danger => agents_protocol::ColorToken::Danger,
            };
            let body = if notice.body.is_empty() {
                None
            } else {
                Some(notice.body.clone())
            };
            children.push(alert(notice.title.clone(), body, tone));
        }
        let body = if children.is_empty() {
            ViewNode::Spacer
        } else {
            vstack_gap(agents_protocol::Spacing::Sm, children)
        };
        boxed(CENTER_NOTICES, agents_protocol::Spacing::None, body)
    }

    // ───────────────────────────── 事件 ─────────────────────────────

    /// 处理一个宿主事件，返回要交给 daemon 执行的副作用。
    pub fn handle(&mut self, event: UiEvent) -> Vec<Effect> {
        let mut effects: Vec<Effect> = Vec::new();
        match event {
            UiEvent::ButtonClick { id } => self.on_button(&id, &mut effects),
            UiEvent::BoxClick { id } => self.on_box(&id),
            UiEvent::TabSelected { id, tab_id } => self.on_tab(&id, &tab_id),
            UiEvent::TabClosed { id, tab_id } => self.on_tab_closed(&id, &tab_id, &mut effects),
            UiEvent::InputChanged { id, value } => self.on_input(&id, value),
            UiEvent::TextareaChanged { id, value } => self.on_textarea(&id, value),
            UiEvent::SwitchToggled { id, value } => self.on_switch(&id, value, &mut effects),
            UiEvent::SelectChanged { id, value } => self.on_select(&id, &value, &mut effects),
            UiEvent::SliderChanged { id, value } => self.on_slider(&id, value),
            UiEvent::TreeNodeSelected { id, node_id } => {
                self.on_tree_select(&id, &node_id, &mut effects)
            }
            UiEvent::TreeNodeToggled {
                id,
                node_id,
                expanded,
            } => self.on_tree_toggle(&id, &node_id, expanded),
            UiEvent::AccordionToggled {
                id,
                item_id,
                expanded,
            } => self.on_accordion(&id, &item_id, expanded),
            UiEvent::MentionQuery { id, trigger, query } => {
                if id == COMPOSER {
                    effects.push(Effect::QueryMentions { trigger, query });
                }
            }
            UiEvent::MentionSelected { id, value } => {
                if id == COMPOSER {
                    self.composer.draft = value;
                }
            }
            UiEvent::ComposerSubmitted { id, value } => self.on_submit(&id, value, &mut effects),
            UiEvent::ComposerCancelled { id } => {
                if id == COMPOSER {
                    self.composer.draft.clear();
                }
            }
            UiEvent::ModalClosed { id } => self.on_modal_closed(&id, &mut effects),
            UiEvent::SplitResized { id, ratio } => {
                if let Some(effect) = self.on_split(&id, ratio) {
                    effects.push(effect);
                }
            }
            UiEvent::WidgetEvent {
                id,
                kind,
                event,
                payload,
            } => self.on_widget(&id, &kind, &event, &payload, &mut effects),
            // 以下事件当前没有对应控件（面包屑 / 分页 / 复选 / 画布点击），
            // 显式忽略而不是 `_ => {}`：宿主以后加事件时编译器会提醒这里要补。
            UiEvent::ListItemSelected { .. }
            | UiEvent::CheckboxChanged { .. }
            | UiEvent::BreadcrumbClick { .. }
            | UiEvent::PageChanged { .. }
            | UiEvent::CanvasClick { .. } => {}
        }
        effects
    }

    fn on_button(&mut self, id: &str, effects: &mut Vec<Effect>) {
        match id {
            SIDEBAR_NEW_SESSION => {
                if let (Some(workspace_id), agent) =
                    (self.active_workspace.clone(), self.composer.agent.clone())
                {
                    effects.push(Effect::CreateSession {
                        workspace_id,
                        agent_id: agent,
                    });
                }
            }
            SIDEBAR_NEW_WORKSPACE => {
                self.new_workspace.open = true;
            }
            SIDEBAR_SETTINGS => {
                self.settings_open = true;
                effects.push(Effect::OpenSettings);
            }
            SIDEBAR_SEARCH_SUBMIT => {
                let query = self.search.trim().to_string();
                if !query.is_empty() {
                    match self.search_scope {
                        SearchScope::Session => effects.push(Effect::SearchMessages { query }),
                        SearchScope::All => effects.push(Effect::SearchAll { query }),
                    }
                }
            }
            SIDEBAR_BOARD => {
                self.center_tab = CenterTab::Board;
            }
            SIDEBAR_WORKSPACE_REMOVE => {
                if let Some(id) = self.active_workspace.clone() {
                    effects.push(Effect::RemoveWorkspace { id });
                }
            }
            WORKSPACE_CREATE => {
                let name = self.new_workspace.name.trim().to_string();
                let root = self.new_workspace.root.trim().to_string();
                if !name.is_empty() && !root.is_empty() {
                    effects.push(Effect::CreateWorkspace {
                        name,
                        root_path: root,
                    });
                    self.new_workspace = NewWorkspaceDraft::default();
                }
            }
            WORKSPACE_CANCEL => {
                self.new_workspace = NewWorkspaceDraft::default();
            }
            COMMIT_CONFIRM => {
                let message = self.commit.message.trim().to_string();
                if !message.is_empty() {
                    effects.push(Effect::GitCommit { message });
                    self.commit = CommitDraft::default();
                }
            }
            COMMIT_CANCEL => {
                self.commit = CommitDraft::default();
            }
            ISSUE_CREATE => {
                let title = self.issue.title.trim().to_string();
                if !title.is_empty() {
                    if let Some(connection_id) = self.repo_connection.clone() {
                        effects.push(Effect::CreateIssue {
                            connection_id,
                            title: title.clone(),
                            body: self.issue.body.clone(),
                        });
                        self.issue = IssueDraft::default();
                    }
                }
            }
            ISSUE_CANCEL => {
                self.issue = IssueDraft::default();
            }
            CONV_FORK => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::ForkSession { id: session_id });
                }
            }
            CONV_CLOSE => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::CloseSession { id: session_id });
                }
            }
            CONV_WORKTREE => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::CreateWorktree { session_id });
                }
            }
            CONV_TAG_ADD => {
                let tag = self.tag_input.trim().to_string();
                if !tag.is_empty() {
                    if let Some(session_id) = self.active_session.clone() {
                        effects.push(Effect::SetTag { session_id, tag });
                        self.tag_input.clear();
                    }
                }
            }
            COMPOSER_SEND => {
                let text = self.composer.draft.clone();
                effects.extend(self.send_or_steer(text));
            }
            COMPOSER_STEER => {
                let text = self.composer.draft.trim().to_string();
                if let Some(session_id) = self.active_session.clone() {
                    if !text.is_empty() {
                        effects.push(Effect::Steer { session_id, text });
                    }
                }
            }
            COMPOSER_CANCEL => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::CancelTurn { session_id });
                }
            }
            TERMINAL_NEW => effects.push(Effect::NewTerminal),
            TERMINAL_CLOSE => {
                if let Some(pane_id) = self.active_terminal.clone() {
                    self.remove_terminal(&pane_id);
                    effects.push(Effect::CloseTerminal { pane_id });
                }
            }
            BOARD_REFRESH => effects.push(Effect::Refresh {
                what: "board".to_string(),
            }),
            BOARD_TODO_CREATE => {
                let title = self.todo_title.trim().to_string();
                if !title.is_empty() {
                    if let Some(workspace_id) = self.active_workspace.clone() {
                        effects.push(Effect::CreateTodo {
                            workspace_id,
                            title,
                            prompt: self.todo_prompt.clone(),
                            agent_id: self.todo_agent.clone(),
                        });
                        self.todo_title.clear();
                        self.todo_prompt.clear();
                    }
                }
            }
            REPO_REFRESH => {
                if let Some(connection_id) = self.repo_connection.clone() {
                    effects.push(Effect::RefreshRepo { connection_id });
                }
            }
            REPO_NEW_ISSUE => {
                if self.repo_connection.is_some() {
                    self.issue.open = true;
                }
            }
            REPO_ISSUE_TO_TODO => {
                if let (Some(connection_id), Some(number)) =
                    (self.repo_connection.clone(), self.issue_select)
                {
                    effects.push(Effect::IssueToTodo {
                        connection_id,
                        number,
                    });
                }
            }
            REPO_MERGE_PR => {
                if let (Some(connection_id), Some(number)) =
                    (self.repo_connection.clone(), self.pull_select)
                {
                    effects.push(Effect::MergePullRequest {
                        connection_id,
                        number,
                    });
                }
            }
            REPO_OPEN_PR => {
                let number = self.pull_select;
                if let Some(number) = number {
                    if let Some(pull) = self.pulls.iter().find(|pull| pull.number == number) {
                        if !pull.url.is_empty() {
                            effects.push(Effect::OpenInBrowser {
                                url: pull.url.clone(),
                            });
                        }
                    }
                }
            }
            SETTINGS_SAVE => {
                let keys = self.draft.dirty_keys(&self.schema, &self.settings);
                for key in keys {
                    if let Some(value) = self.draft.get(&key).cloned() {
                        effects.push(Effect::SaveSetting { key, value });
                    }
                }
                self.settings_dirty = false;
            }
            SETTINGS_RESET => {
                self.draft = SettingsDraft::new(&self.schema, &self.settings);
                self.settings_dirty = false;
            }
            SETTINGS_CLOSE => {
                self.settings_open = false;
                effects.push(Effect::CloseSettings);
            }
            APPROVAL_REJECT => {
                // 模态被关闭 / 用户点「拒绝」都走这里：清掉本地待审批状态，
                // 让 daemon 把拒绝回传给 Agent。
                if let Some(approval) = self.approval.take() {
                    effects.push(Effect::RejectPermission {
                        session_id: approval.session_id,
                        request_id: approval.request_id,
                    });
                }
            }
            SKILLS_INSTALL => {
                let name = self.skill_name.trim().to_string();
                if !name.is_empty() {
                    effects.push(Effect::InstallSkill {
                        agent_id: self.skill_agent.clone(),
                        name,
                    });
                    self.skill_name.clear();
                }
            }
            MCP_ADD => {
                let spec = self.mcp_spec.trim().to_string();
                if !spec.is_empty() {
                    effects.push(Effect::AddMcpServer { spec });
                    self.mcp_spec.clear();
                }
            }
            SYNC_BACKUP => {
                let path = self.backup_path.trim().to_string();
                if !path.is_empty() {
                    effects.push(Effect::BackupNow { path });
                }
            }
            SYNC_NOW => {
                if !self.sync_config.is_empty() {
                    effects.push(Effect::SyncNow {
                        config_id: self.sync_config.clone(),
                    });
                }
            }
            CENTER_SAVE_FILE | RIGHT_SAVE_FILE => {
                if let Some(file) = &self.open_file {
                    effects.push(Effect::SaveFile {
                        path: file.path.clone(),
                        content: file.content.clone(),
                    });
                }
            }
            CENTER_QUICKLOOK | RIGHT_QUICKLOOK => {
                if let Some(file) = &self.open_file {
                    effects.push(Effect::OpenQuickLook {
                        path: file.path.clone(),
                    });
                }
            }
            CENTER_DIFF_REFRESH | RIGHT_DIFF_REFRESH => {
                if let Some(path) = self.selected_path() {
                    effects.push(Effect::GitDiff { path });
                }
            }
            CENTER_STAGE | RIGHT_STAGE => {
                if let Some(path) = self.selected_path() {
                    effects.push(Effect::GitStage { path });
                }
            }
            CENTER_UNSTAGE | RIGHT_UNSTAGE => {
                if let Some(path) = self.selected_path() {
                    effects.push(Effect::GitUnstage { path });
                }
            }
            CENTER_COMMIT_OPEN | RIGHT_COMMIT_OPEN => {
                self.commit.open = true;
            }
            _ => self.on_prefixed_button(id, effects),
        }
    }

    /// 前缀型按钮：列表行内的「运行 / 合并 / 取消 / 卸载」等。
    fn on_prefixed_button(&mut self, id: &str, effects: &mut Vec<Effect>) {
        if let Some(rest) = id.strip_prefix(APPROVAL_OPTION_PREFIX) {
            let index = parse_index(rest);
            // 先把决策算出来再改状态：两个可变借用不能同时活着。
            let decision = self.approval.as_ref().and_then(|approval| {
                approval
                    .options
                    .get(index)
                    .map(|option| Effect::ApprovePermission {
                        session_id: approval.session_id.clone(),
                        request_id: approval.request_id.clone(),
                        option_id: option.id.clone(),
                    })
            });
            if let Some(effect) = decision {
                // 本地立刻收起模态；daemon 之后仍会推 PermissionResolved，
                // 那是幂等的。
                self.approval = None;
                effects.push(effect);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(COMPOSER_ATTACHMENT_PREFIX) {
            if let Ok(index) = rest.parse::<usize>() {
                if index < self.composer.attachments.len() {
                    self.composer.attachments.remove(index);
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(CONV_TAG_REMOVE_PREFIX) {
            if let Ok(index) = rest.parse::<usize>() {
                if let Some(tag) = self.active_session_tags().get(index).cloned() {
                    if let Some(session_id) = self.active_session.clone() {
                        effects.push(Effect::RemoveTag { session_id, tag });
                    }
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_CARD_FOCUS_PREFIX) {
            if let Some(session_id) = self.board_session_at(rest) {
                effects.push(Effect::SelectSession { id: session_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_CARD_CANCEL_PREFIX) {
            if let Some(session_id) = self.board_session_at(rest) {
                effects.push(Effect::CancelTurn { session_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_RUN_PREFIX) {
            if let Some(todo_id) = self.todo_id_at(rest) {
                effects.push(Effect::RunTodo { id: todo_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_MERGE_PREFIX) {
            if let Some(todo_id) = self.todo_id_at(rest) {
                effects.push(Effect::MergeTodo { id: todo_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_CANCEL_PREFIX) {
            if let Some(todo_id) = self.todo_id_at(rest) {
                effects.push(Effect::CancelTodo { id: todo_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_CLEAN_PREFIX) {
            let index = parse_index(rest);
            if let Some(path) = self
                .todos
                .get(index)
                .map(|todo| todo.worktree_path.clone())
                .filter(|path| !path.is_empty())
            {
                effects.push(Effect::RemoveWorktree { path });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(SKILL_REMOVE_PREFIX) {
            if let Some(skill) = self.skills.get(parse_index(rest)) {
                effects.push(Effect::RemoveSkill {
                    id: skill.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(MCP_REMOVE_PREFIX) {
            if let Some(server) = self.mcp.get(parse_index(rest)) {
                effects.push(Effect::RemoveMcpServer {
                    id: server.id.clone(),
                });
            }
        }
    }

    fn on_box(&mut self, id: &str) {
        if let Some(rest) = id.strip_prefix(SIDEBAR_TAG_PREFIX) {
            let tags = self.all_tags();
            if let Some(tag) = tags.get(parse_index(rest)) {
                if !self.tag_selected.remove(tag) {
                    self.tag_selected.insert(tag.clone());
                }
            }
        }
    }

    fn on_tab(&mut self, id: &str, tab_id: &str) {
        match id {
            CENTER_TABS => {
                if let Some(tab) = CenterTab::from_id(tab_id) {
                    self.center_tab = tab;
                }
            }
            RIGHT_TABS => {
                if let Some(tab) = RightTab::from_id(tab_id) {
                    self.right_tab = tab;
                }
            }
            TERMINAL_TABS => {
                if self.terminals.iter().any(|pane| pane.pane_id == tab_id) {
                    self.active_terminal = Some(tab_id.to_string());
                }
            }
            SETTINGS_TABS => {
                if let Some(tab) = SettingsTab::from_id(tab_id) {
                    self.settings_tab = tab;
                }
            }
            _ => {}
        }
    }

    fn on_tab_closed(&mut self, id: &str, tab_id: &str, effects: &mut Vec<Effect>) {
        if id == TERMINAL_TABS {
            self.remove_terminal(tab_id);
            effects.push(Effect::CloseTerminal {
                pane_id: tab_id.to_string(),
            });
        }
    }

    fn on_input(&mut self, id: &str, value: String) {
        match id {
            SIDEBAR_SEARCH_INPUT => self.search = value,
            WORKSPACE_NAME => self.new_workspace.name = value,
            WORKSPACE_ROOT => self.new_workspace.root = value,
            CONV_TAG_INPUT => self.tag_input = value,
            BOARD_TODO_TITLE => self.todo_title = value,
            SKILLS_NAME => self.skill_name = value,
            SYNC_BACKUP_PATH => self.backup_path = value,
            ISSUE_TITLE => self.issue.title = value,
            RIGHT_FILE_FILTER => self.file_filter = value,
            COMPOSER => self.composer.draft = value,
            _ => {
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_text(&key, value);
                }
            }
        }
    }

    fn on_textarea(&mut self, id: &str, value: String) {
        match id {
            COMMIT_MESSAGE => self.commit.message = value,
            BOARD_TODO_PROMPT => self.todo_prompt = value,
            MCP_SPEC => self.mcp_spec = value,
            ISSUE_BODY => self.issue.body = value,
            CENTER_FILE_EDITOR | RIGHT_FILE_EDITOR => {
                if let Some(file) = self.open_file.as_mut() {
                    if !file.is_read_only() {
                        file.content = value;
                        file.dirty = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn on_switch(&mut self, id: &str, value: bool, effects: &mut Vec<Effect>) {
        match id {
            SYNC_LOCAL_SERVER => {
                self.local_server = value;
                effects.push(Effect::ToggleLocalServer { enabled: value });
            }
            _ => {
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_bool(&key, value);
                    return;
                }
                if let Some(rest) = id.strip_prefix(SKILL_TOGGLE_PREFIX) {
                    if let Some(skill) = self.skills.get(parse_index(rest)) {
                        effects.push(Effect::ToggleSkill {
                            id: skill.id.clone(),
                        });
                    }
                    return;
                }
                if let Some(rest) = id.strip_prefix(AUTOMATION_TOGGLE_PREFIX) {
                    if let Some(automation) = self.automations.get(parse_index(rest)) {
                        effects.push(Effect::ToggleAutomation {
                            id: automation.id.clone(),
                        });
                    }
                    return;
                }
                if let Some(rest) = id.strip_prefix(MCP_TOGGLE_PREFIX) {
                    if let Some(server) = self.mcp.get(parse_index(rest)) {
                        effects.push(Effect::ToggleMcpServer {
                            id: server.id.clone(),
                        });
                    }
                }
            }
        }
    }

    fn on_select(&mut self, id: &str, value: &str, effects: &mut Vec<Effect>) {
        match id {
            SIDEBAR_WORKSPACE_SELECT => {
                self.active_workspace = Some(value.to_string());
                self.reconcile_session();
                self.messages_loading = self.active_session.is_some();
                effects.push(Effect::SelectWorkspace {
                    id: value.to_string(),
                });
            }
            SIDEBAR_SEARCH_SCOPE => self.search_scope = SearchScope::from_value(value),
            COMPOSER_AGENT => self.composer.agent = value.to_string(),
            COMPOSER_MODEL => self.composer.model = value.to_string(),
            COMPOSER_REASONING => self.composer.reasoning = value.to_string(),
            COMPOSER_MODE => self.composer.mode = value.to_string(),
            CENTER_DIFF_MODE | RIGHT_DIFF_MODE => {
                self.diff_mode = if value == "side_by_side" {
                    DiffMode::SideBySide
                } else {
                    DiffMode::Unified
                };
            }
            BOARD_TODO_AGENT => self.todo_agent = value.to_string(),
            SKILLS_AGENT => self.skill_agent = value.to_string(),
            REPO_ISSUE_SELECT => self.issue_select = value.parse::<u64>().ok(),
            REPO_PR_SELECT => self.pull_select = value.parse::<u64>().ok(),
            SYNC_CONFIG => self.sync_config = value.to_string(),
            _ => {
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_select(&key, value);
                }
            }
        }
    }

    fn on_slider(&mut self, id: &str, value: f32) {
        if let Some(key) = self.setting_key_for(id) {
            self.set_draft_number(&key, value as f64);
        }
    }

    fn on_tree_select(&mut self, id: &str, node_id: &str, effects: &mut Vec<Effect>) {
        match id {
            SIDEBAR_SESSION_TREE => {
                if let Some(session_id) = self.session_for_node(node_id) {
                    self.active_session = Some(session_id.clone());
                    self.messages_loading = true;
                    if let Some(session) = self.sessions.iter().find(|s| s.id == session_id) {
                        if !session.agent_id.is_empty() {
                            self.composer.agent = session.agent_id.clone();
                        }
                    }
                    effects.push(Effect::SelectSession { id: session_id });
                }
            }
            RIGHT_FILE_TREE => {
                self.file_selected = Some(node_id.to_string());
                if let Some(path) = self.file_paths.get(node_id) {
                    self.file_loading = true;
                    effects.push(Effect::OpenFile { path: path.clone() });
                }
            }
            _ => {}
        }
    }

    fn on_tree_toggle(&mut self, id: &str, node_id: &str, expanded: bool) {
        match id {
            SIDEBAR_SESSION_TREE => {
                self.tree_expanded.insert(node_id.to_string(), expanded);
            }
            RIGHT_FILE_TREE => {
                if expanded {
                    self.file_expanded.insert(node_id.to_string());
                } else {
                    self.file_expanded.remove(node_id);
                }
                set_tree_expanded(&mut self.file_tree, node_id, expanded);
            }
            _ => {}
        }
    }

    fn on_accordion(&mut self, id: &str, item_id: &str, expanded: bool) {
        let key = format!("{id}/{item_id}");
        if expanded {
            self.expanded_accordions.insert(key);
        } else {
            self.expanded_accordions.remove(&key);
        }
    }

    fn on_submit(&mut self, id: &str, value: String, effects: &mut Vec<Effect>) {
        if id == COMPOSER {
            effects.extend(self.send_or_steer(value));
        }
    }

    fn on_modal_closed(&mut self, id: &str, effects: &mut Vec<Effect>) {
        match id {
            MODAL_APPROVAL => {
                if let Some(approval) = self.approval.take() {
                    effects.push(Effect::RejectPermission {
                        session_id: approval.session_id,
                        request_id: approval.request_id,
                    });
                }
            }
            MODAL_NEW_WORKSPACE => self.new_workspace = NewWorkspaceDraft::default(),
            MODAL_COMMIT => self.commit = CommitDraft::default(),
            MODAL_ISSUE => self.issue = IssueDraft::default(),
            MODAL_SETTINGS => {
                self.settings_open = false;
                effects.push(Effect::CloseSettings);
            }
            _ => {}
        }
    }

    fn on_split(&mut self, id: &str, ratio: f32) -> Option<Effect> {
        let clamped = if ratio.is_finite() {
            ratio.clamp(0.05, 0.95)
        } else {
            return None;
        };
        match id {
            CONTENT_VSPLIT => {
                self.bottom_ratio = 1.0 - clamped;
                Some(Effect::SaveLayout {
                    split_ratio: self.right_ratio,
                    bottom_ratio: self.bottom_ratio,
                })
            }
            CONTENT_HSPLIT => {
                self.right_ratio = clamped;
                Some(Effect::SaveLayout {
                    split_ratio: self.right_ratio,
                    bottom_ratio: self.bottom_ratio,
                })
            }
            _ => None,
        }
    }

    fn on_widget(
        &mut self,
        id: &str,
        kind: &str,
        event: &str,
        payload: &serde_json::Value,
        effects: &mut Vec<Effect>,
    ) {
        let is_code_view = id == CENTER_CODE_VIEW || id == RIGHT_CODE_VIEW;
        let is_diff_view = id == CENTER_DIFF_VIEW || id == RIGHT_DIFF_VIEW;
        if is_code_view && kind == "code-view" && event == "add_to_chat" {
            let path = payload
                .get("path")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            if path.is_empty() {
                return;
            }
            let from = payload
                .get("from")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            let to = payload
                .get("to")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            let attachment = format!("file:{path}:{from}-{to}");
            if self.composer.attachments.len() < agents_protocol::host_api::MAX_MENTION_ATTACHMENTS
            {
                self.composer.attachments.push(attachment);
            }
            return;
        }
        if is_diff_view && kind == "diff-view" && event == "resolve_hunk" {
            let hunk_index = payload
                .get("hunk_index")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as usize;
            let choice = payload
                .get("choice")
                .and_then(|value| value.as_str())
                .unwrap_or("both")
                .to_string();
            let path = self
                .diff
                .as_ref()
                .map(|diff| diff.path.clone())
                .or_else(|| self.selected_path());
            if let Some(path) = path {
                effects.push(Effect::ResolveHunk {
                    path,
                    hunk_index,
                    choice,
                });
            }
        }
    }

    // ───────────────────────────── 增量 ─────────────────────────────

    /// 应用一条数据注入，返回可以增量下发的补丁。
    ///
    /// 无法定位（节点不在最近一次渲染的树里）时返回空串并置
    /// [`AgentsView::full_render_required`]，由调用方整树重发。
    pub fn apply(&mut self, update: ViewUpdate) -> Vec<ViewPatchOp> {
        let mut ops: Vec<ViewPatchOp> = Vec::new();
        match update {
            ViewUpdate::Workspaces { workspaces } => {
                self.workspaces = dedupe_workspaces(workspaces);
                self.reconcile_workspace();
                self.full_render_required.set(true);
            }
            ViewUpdate::WorkspaceRemoved { id } => {
                self.workspaces.retain(|workspace| workspace.id != id);
                self.reconcile_workspace();
                self.full_render_required.set(true);
            }
            ViewUpdate::Sessions { sessions } => {
                self.sessions = dedupe_sessions(sessions);
                self.register_sessions();
                self.reconcile_session();
                self.full_render_required.set(true);
            }
            ViewUpdate::SessionRemoved { id } => {
                self.sessions.retain(|session| session.id != id);
                self.messages.remove(&id);
                self.busy.remove(&id);
                self.register_sessions();
                self.reconcile_session();
                self.full_render_required.set(true);
            }
            ViewUpdate::Messages {
                session_id,
                messages,
            } => {
                self.set_messages(&session_id, messages);
                if self.active_session.as_deref() == Some(session_id.as_str()) {
                    self.messages_loading = false;
                }
                self.full_render_required.set(true);
            }
            ViewUpdate::MessageAppended {
                session_id,
                message,
            } => {
                let appended = self.append_message(&session_id, message);
                ops.extend(appended);
            }
            ViewUpdate::ContentDelta {
                session_id,
                message_id,
                delta,
            } => {
                let found = self.push_delta(&session_id, &message_id, delta, DeltaField::Content);
                if !found {
                    self.full_render_required.set(true);
                } else if let Some(ids) = self
                    .message_nodes
                    .get(&(session_id.clone(), message_id.clone()))
                    .cloned()
                {
                    if self.was_rendered(&ids.markdown) {
                        let content =
                            self.message_field(&session_id, &message_id, DeltaField::Content);
                        ops.push(ViewPatchOp::SetWidgetProps {
                            id: ids.markdown,
                            props: markdown_props(&content),
                        });
                    } else {
                        self.full_render_required.set(true);
                    }
                } else {
                    self.full_render_required.set(true);
                }
            }
            ViewUpdate::ThoughtDelta {
                session_id,
                message_id,
                delta,
            } => {
                let found = self.push_delta(&session_id, &message_id, delta, DeltaField::Thinking);
                if !found {
                    self.full_render_required.set(true);
                } else if let Some(ids) = self
                    .message_nodes
                    .get(&(session_id.clone(), message_id.clone()))
                    .cloned()
                {
                    if self.was_rendered(&ids.thinking) {
                        let content =
                            self.message_field(&session_id, &message_id, DeltaField::Thinking);
                        ops.push(ViewPatchOp::SetWidgetProps {
                            id: ids.thinking,
                            props: markdown_props(&content),
                        });
                    } else {
                        self.full_render_required.set(true);
                    }
                } else {
                    self.full_render_required.set(true);
                }
            }
            ViewUpdate::ToolCallStarted {
                session_id,
                message_id,
                call,
            }
            | ViewUpdate::ToolCallUpdated {
                session_id,
                message_id,
                call,
            } => {
                if self.upsert_tool_call(&session_id, &message_id, call) {
                    if let Some(ids) = self
                        .message_nodes
                        .get(&(session_id.clone(), message_id.clone()))
                        .cloned()
                    {
                        if self.was_rendered(&ids.tool_accordion) {
                            let accordion = self.build_tool_accordion(&session_id, &message_id);
                            ops.push(ViewPatchOp::ReplaceNode {
                                id: ids.tool_accordion,
                                node: accordion,
                            });
                        } else {
                            self.full_render_required.set(true);
                        }
                    } else {
                        self.full_render_required.set(true);
                    }
                } else {
                    self.full_render_required.set(true);
                }
            }
            ViewUpdate::PermissionRequested { request } => {
                let visible = self.was_rendered(MODAL_APPROVAL);
                self.approval = Some(request);
                if visible {
                    let modal = self.build_approval_modal();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: MODAL_APPROVAL.to_string(),
                        node: modal,
                    });
                    if self.was_rendered(CONV_APPROVAL) {
                        let panel = self.build_approval_panel();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: CONV_APPROVAL.to_string(),
                            node: panel,
                        });
                    }
                } else {
                    self.full_render_required.set(true);
                }
            }
            ViewUpdate::PermissionResolved { request_id } => {
                let matches = self
                    .approval
                    .as_ref()
                    .map(|approval| approval.request_id == request_id)
                    .unwrap_or(false);
                if matches {
                    self.approval = None;
                    if self.was_rendered(MODAL_APPROVAL) {
                        ops.push(ViewPatchOp::RemoveNode {
                            id: MODAL_APPROVAL.to_string(),
                        });
                    }
                    if self.was_rendered(CONV_APPROVAL) {
                        let panel = self.build_approval_panel();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: CONV_APPROVAL.to_string(),
                            node: panel,
                        });
                    }
                }
            }
            ViewUpdate::TurnFinished { session_id } => {
                self.busy.remove(&session_id);
                if self.was_rendered(COMPOSER_REGION) {
                    let region = self.build_composer();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: COMPOSER_REGION.to_string(),
                        node: region,
                    });
                }
            }
            ViewUpdate::UsageUpdated { today } => {
                self.usage_today = today;
                if self.was_rendered(SIDEBAR_USAGE) {
                    let usage = self.build_usage_card();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: SIDEBAR_USAGE.to_string(),
                        node: usage,
                    });
                }
            }
            ViewUpdate::TerminalOutput { pane_id, bytes } => {
                // 字节流本身由 daemon 直接发 `terminal_output` 帧，UI 只累计一个
                // 统计量。这里刻意不改 pane 标题：每来一帧就拼一次后缀，标题会
                // 变成一长串「（有输出）」。
                if self.terminals.iter().any(|pane| pane.pane_id == pane_id) {
                    self.terminal_bytes = self.terminal_bytes.saturating_add(bytes);
                }
            }
            ViewUpdate::TerminalOpened { pane } => {
                if !self
                    .terminals
                    .iter()
                    .any(|item| item.pane_id == pane.pane_id)
                {
                    self.active_terminal = Some(pane.pane_id.clone());
                    self.terminals.push(pane);
                }
                if self.was_rendered(TERMINAL_REGION) {
                    let region = self.build_terminal_region();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: TERMINAL_REGION.to_string(),
                        node: region,
                    });
                }
            }
            ViewUpdate::TerminalClosed { pane_id } => {
                self.remove_terminal(&pane_id);
                if self.was_rendered(TERMINAL_REGION) {
                    let region = self.build_terminal_region();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: TERMINAL_REGION.to_string(),
                        node: region,
                    });
                }
            }
            ViewUpdate::Mentions { suggestions } => {
                self.mentions = suggestions;
                if self.was_rendered(COMPOSER) {
                    let composer = self.build_mention_input();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: COMPOSER.to_string(),
                        node: composer,
                    });
                }
            }
            ViewUpdate::SearchResults { hits } => {
                self.hits = hits;
                if self.was_rendered(SIDEBAR_HITS) {
                    let panel = self.build_search_hits();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: SIDEBAR_HITS.to_string(),
                        node: panel,
                    });
                }
            }
            ViewUpdate::FileTree { nodes } => {
                self.rebuild_file_tree(nodes);
                if self.was_rendered(RIGHT_FILES_BODY) {
                    let body = self.build_files_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: RIGHT_FILES_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::FileContent { file } => {
                self.open_file = Some(file);
                self.file_loading = false;
                self.replace_code_panes(&mut ops);
            }
            ViewUpdate::FileSaved { path } => {
                if let Some(file) = self.open_file.as_mut() {
                    if file.path == path {
                        file.dirty = false;
                    }
                }
                self.replace_code_panes(&mut ops);
            }
            ViewUpdate::DiffUpdated { diff } => {
                self.diff = Some(diff);
                self.replace_diff_panes(&mut ops);
            }
            ViewUpdate::RepoIssues {
                connection_id,
                issues,
            } => {
                self.repo_connection = Some(connection_id);
                self.issues = issues;
                self.sync_issue_select();
                if self.was_rendered(REPO_BODY) {
                    let body = self.build_repo_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::RepoPulls {
                connection_id,
                pulls,
            } => {
                self.repo_connection = Some(connection_id);
                self.pulls = pulls;
                self.sync_pull_select();
                if self.was_rendered(REPO_BODY) {
                    let body = self.build_repo_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::ChecksUpdated {
                connection_id,
                checks,
            } => {
                self.repo_connection = Some(connection_id);
                self.checks = checks;
                if self.was_rendered(REPO_BODY) {
                    let body = self.build_repo_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::Todos { todos } => {
                self.todos = todos;
                if self.was_rendered(BOARD_BODY) {
                    let body = self.build_board_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BOARD_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BoardSnapshot { cards } => {
                self.board = cards;
                if self.was_rendered(BOARD_BODY) {
                    let body = self.build_board_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BOARD_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::TokenSummary { summary } => {
                self.tokens = summary;
                if self.was_rendered(TOKENS_BODY) {
                    let body = self.build_tokens_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: TOKENS_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::Skills { skills } => {
                self.skills = skills;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::McpServers { servers } => {
                self.mcp = servers;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::Automations { automations } => {
                self.automations = automations;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::SyncConfigs { configs } => {
                if !configs.is_empty() {
                    self.sync_configs = configs;
                }
                if !self
                    .sync_configs
                    .iter()
                    .any(|option| option.value == self.sync_config)
                {
                    self.sync_config = self
                        .sync_configs
                        .first()
                        .map(|option| option.value.clone())
                        .unwrap_or_default();
                }
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::Notifications { notices } => {
                for notice in notices {
                    self.notices.push(notice);
                }
                let excess = self.notices.len().saturating_sub(MAX_NOTICES);
                if excess > 0 {
                    self.notices.drain(0..excess);
                }
                self.replace_notices(&mut ops);
            }
            ViewUpdate::Error { message } => {
                self.last_error = Some(message.clone());
                self.notices.push(NoticeVm {
                    level: NoticeLevel::Danger,
                    title: "操作失败".to_string(),
                    body: message,
                });
                let excess = self.notices.len().saturating_sub(MAX_NOTICES);
                if excess > 0 {
                    self.notices.drain(0..excess);
                }
                self.replace_notices(&mut ops);
            }
            ViewUpdate::Agents { agents } => {
                if !agents.is_empty() {
                    self.agents = agents;
                    // 注册表换了之后，任何「旧 id」都会让下拉框的选中值悬空。
                    // 渲染层会把 selected 拉回第一项，但状态也必须跟着走，
                    // 否则下一次 SendPrompt 会带出一个已经不存在的 Agent。
                    reconcile_choice(&mut self.composer.agent, &self.agents);
                    reconcile_choice(&mut self.todo_agent, &self.agents);
                    reconcile_choice(&mut self.skill_agent, &self.agents);
                }
                if self.was_rendered(COMPOSER_AGENT) {
                    let node = self.build_agent_select();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: COMPOSER_AGENT.to_string(),
                        node,
                    });
                }
            }
            ViewUpdate::Models { models } => {
                if !models.is_empty() {
                    self.models = models;
                    reconcile_choice(&mut self.composer.model, &self.models);
                }
                if self.was_rendered(COMPOSER_MODEL) {
                    let node = self.build_model_select();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: COMPOSER_MODEL.to_string(),
                        node,
                    });
                }
            }
            ViewUpdate::Settings { values } => {
                self.apply_settings(values);
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::SettingSaved { key, value } => {
                self.settings.insert(key.clone(), value);
                // 只把「这一条已落盘」算进去：还有别的脏键时保存按钮必须继续可用。
                self.settings_dirty = !self
                    .draft
                    .dirty_keys(&self.schema, &self.settings)
                    .is_empty();
                self.replace_settings_body(&mut ops);
            }
        }
        self.finish(ops)
    }

    fn finish(&mut self, ops: Vec<ViewPatchOp>) -> Vec<ViewPatchOp> {
        if self.full_render_required.get() || ops.is_empty() {
            return Vec::new();
        }
        let mut total = 0usize;
        for op in &ops {
            match serde_json::to_vec(op) {
                Ok(encoded) => total += encoded.len(),
                Err(_) => {
                    self.full_render_required.set(true);
                    return Vec::new();
                }
            }
        }
        if total > MAX_APPLY_BYTES {
            self.full_render_required.set(true);
            return Vec::new();
        }
        ops
    }

    fn was_rendered(&self, id: &str) -> bool {
        self.rendered.borrow().ids.contains(id)
    }

    // ───────────────────────── 状态维护小工具 ─────────────────────────

    fn reconcile_workspace(&mut self) {
        let valid = self
            .active_workspace
            .as_ref()
            .map(|id| self.workspaces.iter().any(|workspace| &workspace.id == id))
            .unwrap_or(false);
        if !valid {
            self.active_workspace = self
                .workspaces
                .first()
                .map(|workspace| workspace.id.clone());
            self.reconcile_session();
        }
    }

    fn reconcile_session(&mut self) {
        let valid = self
            .active_session
            .as_ref()
            .map(|id| self.sessions.iter().any(|session| &session.id == id))
            .unwrap_or(false);
        if valid {
            return;
        }
        let workspace = self.active_workspace.clone();
        self.active_session = self
            .sessions
            .iter()
            .find(|session| Some(&session.workspace_id) == workspace.as_ref())
            .or_else(|| self.sessions.first())
            .map(|session| session.id.clone());
        self.messages_loading = self.active_session.is_some();
    }

    fn register_sessions(&mut self) {
        let mut used = self.session_node_ids.clone();
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for session in &self.sessions {
            let node = match self.session_nodes.get(&session.id) {
                Some(existing) => existing.clone(),
                None => unique_id(SIDEBAR_SESSION_PREFIX, &session.id, &mut used),
            };
            map.insert(session.id.clone(), node);
        }
        self.session_nodes = map;
        self.session_node_ids = used;
        // 标签可能随会话一起消失；留着一个已经不存在于任何胶囊里的筛选条件，
        // 用户会看到「会话树空空如也，但没有任何胶囊是亮的」，无从取消。
        let available = self.all_tags();
        self.tag_selected.retain(|tag| available.contains(tag));
    }

    fn session_for_node(&self, node_id: &str) -> Option<String> {
        self.session_nodes
            .iter()
            .find(|(_, node)| node.as_str() == node_id)
            .map(|(session, _)| session.clone())
    }

    fn set_messages(&mut self, session_id: &str, messages: Vec<MessageVm>) {
        let mut messages = dedupe_messages(messages);
        trim_messages(&mut messages);
        self.messages.insert(session_id.to_string(), messages);
        self.register_messages(session_id);
    }

    fn register_messages(&mut self, session_id: &str) {
        let Some(messages) = self.messages.remove(session_id) else {
            return;
        };
        let mut used = self.node_ids_used.clone();
        for message in &messages {
            let key = (session_id.to_string(), message.id.clone());
            if self.message_nodes.contains_key(&key) {
                continue;
            }
            let node = unique_id("msg-", &message.id, &mut used);
            let stem = node.trim_start_matches("msg-").to_string();
            self.message_nodes.insert(
                key,
                MessageNodeIds {
                    markdown: format!("msg-md-{stem}"),
                    thinking: format!("msg-think-md-{stem}"),
                    thinking_accordion: format!("msg-think-{stem}"),
                    tool_accordion: format!("msg-tools-{stem}"),
                },
            );
        }
        self.node_ids_used = used;
        self.messages.insert(session_id.to_string(), messages);
    }

    fn append_message(&mut self, session_id: &str, message: MessageVm) -> Vec<ViewPatchOp> {
        let is_active = self.active_session.as_deref() == Some(session_id);
        let before = self
            .messages
            .get(session_id)
            .map(|messages| messages.len())
            .unwrap_or(0);
        // 同 id 的消息重发（daemon 重试）不能变成两条：按 id 覆盖，并整树重发。
        let duplicate = self
            .messages
            .get(session_id)
            .map(|messages| messages.iter().any(|existing| existing.id == message.id))
            .unwrap_or(false);
        if duplicate {
            if let Some(messages) = self.messages.get_mut(session_id) {
                if let Some(existing) = messages
                    .iter_mut()
                    .find(|existing| existing.id == message.id)
                {
                    *existing = message;
                }
            }
            self.full_render_required.set(true);
            return Vec::new();
        }
        let entry = self.messages.entry(session_id.to_string()).or_default();
        entry.push(message);
        let overflow = entry.len() > MAX_MESSAGES;
        if overflow {
            let excess = entry.len() - MAX_MESSAGES;
            entry.drain(0..excess);
        }
        self.register_messages(session_id);

        if !is_active {
            // 后台会话的新消息不改变当前可见树（会话标题不随消息更新）。
            return Vec::new();
        }
        if overflow {
            self.full_render_required.set(true);
            return Vec::new();
        }
        let rendered_count = self.rendered.borrow().message_count;
        if self.center_tab == CenterTab::Conversation && rendered_count == Some(before) {
            let node = self
                .build_message_node(session_id, before)
                .unwrap_or(ViewNode::Spacer);
            return vec![ViewPatchOp::InsertChild {
                parent_id: MESSAGES.to_string(),
                index: before,
                node,
            }];
        }
        self.full_render_required.set(true);
        Vec::new()
    }

    fn push_delta(
        &mut self,
        session_id: &str,
        message_id: &str,
        delta: String,
        field: DeltaField,
    ) -> bool {
        let Some(messages) = self.messages.get_mut(session_id) else {
            return false;
        };
        let Some(message) = messages.iter_mut().find(|message| message.id == message_id) else {
            return false;
        };
        match field {
            DeltaField::Content => message.content.push_str(&delta),
            DeltaField::Thinking => message.thinking.push_str(&delta),
        }
        true
    }

    fn message_field(&self, session_id: &str, message_id: &str, field: DeltaField) -> String {
        self.messages
            .get(session_id)
            .and_then(|messages| messages.iter().find(|message| message.id == message_id))
            .map(|message| match field {
                DeltaField::Content => message.content.clone(),
                DeltaField::Thinking => message.thinking.clone(),
            })
            .unwrap_or_default()
    }

    fn upsert_tool_call(&mut self, session_id: &str, message_id: &str, call: ToolCallVm) -> bool {
        let Some(messages) = self.messages.get_mut(session_id) else {
            return false;
        };
        let Some(message) = messages.iter_mut().find(|message| message.id == message_id) else {
            return false;
        };
        match message
            .tool_calls
            .iter_mut()
            .find(|existing| existing.id == call.id)
        {
            Some(existing) => *existing = call,
            None => message.tool_calls.push(call),
        }
        true
    }

    fn remove_terminal(&mut self, pane_id: &str) {
        self.terminals.retain(|pane| pane.pane_id != pane_id);
        if self.active_terminal.as_deref() == Some(pane_id) {
            self.active_terminal = self.terminals.first().map(|pane| pane.pane_id.clone());
        }
    }

    fn send_or_steer(&mut self, text: String) -> Vec<Effect> {
        let Some(session_id) = self.active_session.clone() else {
            return Vec::new();
        };
        let text = text.trim().to_string();
        if text.is_empty() {
            return Vec::new();
        }
        if self.busy.contains(&session_id) {
            return vec![Effect::Steer { session_id, text }];
        }
        self.busy.insert(session_id.clone());
        let attachments = std::mem::take(&mut self.composer.attachments);
        self.composer.draft.clear();
        vec![Effect::SendPrompt {
            session_id,
            text,
            attachments,
            model: self.composer.model.clone(),
            reasoning: self.composer.reasoning.clone(),
            mode: self.composer.mode.clone(),
        }]
    }

    fn selected_path(&self) -> Option<String> {
        self.file_selected
            .as_ref()
            .and_then(|node| self.file_paths.get(node).cloned())
            .or_else(|| self.open_file.as_ref().map(|file| file.path.clone()))
    }

    fn active_session_tags(&self) -> Vec<String> {
        self.active_session
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|session| &session.id == id))
            .map(|session| session.tags.clone())
            .unwrap_or_default()
    }

    fn all_tags(&self) -> Vec<String> {
        let mut tags: BTreeSet<String> = BTreeSet::new();
        for session in &self.sessions {
            for tag in &session.tags {
                tags.insert(tag.clone());
            }
        }
        tags.into_iter().collect()
    }

    fn board_session_at(&self, raw: &str) -> Option<String> {
        self.board
            .get(parse_index(raw))
            .map(|card| card.session_id.clone())
    }

    fn todo_id_at(&self, raw: &str) -> Option<String> {
        self.todos.get(parse_index(raw)).map(|todo| todo.id.clone())
    }

    fn sync_issue_select(&mut self) {
        let valid = self
            .issue_select
            .map(|number| self.issues.iter().any(|issue| issue.number == number))
            .unwrap_or(false);
        if !valid {
            self.issue_select = self.issues.first().map(|issue| issue.number);
        }
    }

    fn sync_pull_select(&mut self) {
        let valid = self
            .pull_select
            .map(|number| self.pulls.iter().any(|pull| pull.number == number))
            .unwrap_or(false);
        if !valid {
            self.pull_select = self.pulls.first().map(|pull| pull.number);
        }
    }

    // ───────────────────────────── 设置 ─────────────────────────────

    fn setting_key_for(&self, node_id: &str) -> Option<String> {
        self.field_ids
            .iter()
            .find(|(id, _)| id == node_id)
            .map(|(_, key)| key.clone())
    }

    fn spec_for(&self, key: &str) -> Option<&SettingSpec> {
        self.schema.iter().find(|spec| spec.key == key)
    }

    fn set_draft_text(&mut self, key: &str, value: String) {
        if let Some(spec) = self.spec_for(key).cloned() {
            if self.draft.set(&spec, SettingValue::Text(value)).is_ok() {
                self.settings_dirty = true;
            }
        }
    }

    fn set_draft_bool(&mut self, key: &str, value: bool) {
        if let Some(spec) = self.spec_for(key).cloned() {
            if self.draft.set(&spec, SettingValue::Bool(value)).is_ok() {
                self.settings_dirty = true;
            }
        }
    }

    fn set_draft_number(&mut self, key: &str, value: f64) {
        if let Some(spec) = self.spec_for(key).cloned() {
            if self.draft.set(&spec, SettingValue::Number(value)).is_ok() {
                self.settings_dirty = true;
            }
        }
    }

    fn set_draft_select(&mut self, key: &str, value: &str) {
        if let Some(spec) = self.spec_for(key).cloned() {
            if self
                .draft
                .set(&spec, SettingValue::Text(value.to_string()))
                .is_ok()
            {
                self.settings_dirty = true;
            }
        }
    }

    fn replace_notices(&self, ops: &mut Vec<ViewPatchOp>) {
        if self.was_rendered(CENTER_NOTICES) {
            let notices = self.build_notices();
            ops.push(ViewPatchOp::ReplaceNode {
                id: CENTER_NOTICES.to_string(),
                node: notices,
            });
        }
    }

    fn replace_code_panes(&self, ops: &mut Vec<ViewPatchOp>) {
        for id in [CENTER_CODE_PANE, RIGHT_CODE_PANE] {
            if self.was_rendered(id) {
                let pane = self.build_code_body(if id == CENTER_CODE_PANE {
                    "center"
                } else {
                    "right"
                });
                ops.push(ViewPatchOp::ReplaceNode {
                    id: id.to_string(),
                    node: pane,
                });
            }
        }
    }

    fn replace_diff_panes(&self, ops: &mut Vec<ViewPatchOp>) {
        for id in [CENTER_DIFF_PANE, RIGHT_DIFF_PANE] {
            if self.was_rendered(id) {
                let pane = self.build_diff_body(if id == CENTER_DIFF_PANE {
                    "center"
                } else {
                    "right"
                });
                ops.push(ViewPatchOp::ReplaceNode {
                    id: id.to_string(),
                    node: pane,
                });
            }
        }
    }

    fn replace_settings_body(&self, ops: &mut Vec<ViewPatchOp>) {
        if self.was_rendered(SETTINGS_BODY) {
            let body = self.build_settings_body();
            ops.push(ViewPatchOp::ReplaceNode {
                id: SETTINGS_BODY.to_string(),
                node: body,
            });
        }
    }

    fn rebuild_file_tree(&mut self, nodes: Vec<FileNodeVm>) {
        // 节点 id 是按遍历顺序生成的，树一变 id 就会重排；选中状态必须按**路径**
        // 而不是按 id 延续，否则「刷新一次文件树，选中项跳到别的文件」。
        let selected_path = self
            .file_selected
            .as_ref()
            .and_then(|id| self.file_paths.get(id).cloned());
        let mut used = BTreeSet::new();
        let mut paths = BTreeMap::new();
        let expanded = self.file_expanded.clone();
        let tree = build_file_nodes(&nodes, &mut used, &mut paths, &expanded);
        self.file_tree = tree;
        self.file_paths = paths;
        self.file_selected = selected_path.and_then(|path| {
            self.file_paths
                .iter()
                .find(|(_, candidate)| **candidate == path)
                .map(|(id, _)| id.clone())
        });
    }
}

/// 消息增量落在哪个字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeltaField {
    Content,
    Thinking,
}

/// 按 id 去重（保留第一次出现）。
///
/// daemon 送来重复主键属于「上游数据已坏」，但 UI 不能因此渲染出重 id 的树 ——
/// 宿主会整棵拒绝，用户看到的是白屏，比少显示一行糟得多。
fn dedupe_workspaces(workspaces: Vec<WorkspaceVm>) -> Vec<WorkspaceVm> {
    let mut seen = BTreeSet::new();
    workspaces
        .into_iter()
        .filter(|workspace| seen.insert(workspace.id.clone()))
        .collect()
}

fn dedupe_sessions(sessions: Vec<SessionVm>) -> Vec<SessionVm> {
    let mut seen = BTreeSet::new();
    sessions
        .into_iter()
        .filter(|session| seen.insert(session.id.clone()))
        .collect()
}

fn dedupe_messages(messages: Vec<MessageVm>) -> Vec<MessageVm> {
    let mut seen = BTreeSet::new();
    messages
        .into_iter()
        .filter(|message| seen.insert(message.id.clone()))
        .collect()
}

fn trim_messages(messages: &mut Vec<MessageVm>) {
    if messages.len() > MAX_MESSAGES {
        let excess = messages.len() - MAX_MESSAGES;
        messages.drain(0..excess);
    }
}

fn parse_index(raw: &str) -> usize {
    raw.parse::<usize>().unwrap_or(usize::MAX)
}

/// 让一个「选项值」始终落在 `options` 里：悬空时回落到第一项。
fn reconcile_choice(value: &mut String, options: &[ViewSelectOption]) {
    if options.iter().any(|option| &option.value == value) {
        return;
    }
    *value = options
        .first()
        .map(|option| option.value.clone())
        .unwrap_or_default();
}

fn build_field_ids(schema: &[SettingSpec]) -> Vec<(String, String)> {
    let mut used = BTreeSet::new();
    schema
        .iter()
        .map(|spec| {
            let node = unique_id(SETTINGS_FIELD_PREFIX, &spec.key, &mut used);
            (node, spec.key.clone())
        })
        .collect()
}

fn set_tree_expanded(nodes: &mut [agents_protocol::TreeNode], id: &str, expanded: bool) {
    for node in nodes {
        if node.id == id {
            node.expanded = expanded;
            return;
        }
        set_tree_expanded(&mut node.children, id, expanded);
    }
}

fn build_file_nodes(
    nodes: &[FileNodeVm],
    used: &mut BTreeSet<String>,
    paths: &mut BTreeMap<String, String>,
    expanded: &BTreeSet<String>,
) -> Vec<agents_protocol::TreeNode> {
    nodes
        .iter()
        .map(|node| {
            let id = unique_id(RIGHT_FILE_PREFIX, &node.path, used);
            let children = build_file_nodes(&node.children, used, paths, expanded);
            paths.insert(id.clone(), node.path.clone());
            let label = if node.label.is_empty() {
                node.path.clone()
            } else {
                node.label.clone()
            };
            agents_protocol::TreeNode {
                id: id.clone(),
                label,
                icon: Some(if node.is_dir { "folder" } else { "file" }.to_string()),
                expanded: node.expanded || expanded.contains(&id),
                children,
            }
        })
        .collect()
}

fn markdown_props(content: &str) -> serde_json::Value {
    serde_json::json!({
        "markdown": truncate_bytes(content, MARKDOWN_PROP_LIMIT, crate::text::TRUNCATION_NOTICE),
        "wrap": true,
    })
}

fn diff_props(diff: &DiffVm, mode: DiffMode) -> serde_json::Value {
    serde_json::json!({
        "diff": truncate_bytes(&diff.diff, DIFF_PROP_LIMIT, crate::text::DIFF_TRUNCATION_NOTICE),
        "path": diff.path,
        "mode": mode.as_prop(),
    })
}

/// 差异正文的截断提示（供渲染层在 Widget 上方加一行说明）。
pub(crate) fn diff_needs_truncation(diff: &DiffVm) -> bool {
    diff.diff.len() > DIFF_PROP_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_ids(tree: &ViewNode) -> Vec<String> {
        let mut snapshot = RenderedSnapshot::default();
        snapshot.walk(tree);
        snapshot.ids.into_iter().collect()
    }

    #[test]
    fn snapshot_captures_ids_and_message_count() {
        let view = AgentsView::default();
        let tree = view.render();
        let ids = node_ids(&tree);
        assert!(ids.iter().any(|id| id == CONTENT_VSPLIT));
        assert!(ids.iter().any(|id| id == COMPOSER));
        assert_eq!(view.rendered.borrow().message_count, None);
    }

    #[test]
    fn top_ratio_is_the_complement_of_bottom_ratio() {
        let view = AgentsView::default();
        let ratio = view.top_ratio();
        assert!((ratio - 0.72).abs() < 0.001);
    }

    #[test]
    fn parse_index_rejects_garbage() {
        assert_eq!(parse_index("3"), 3);
        assert_eq!(parse_index("abc"), usize::MAX);
        assert_eq!(parse_index("-1"), usize::MAX);
    }
}
