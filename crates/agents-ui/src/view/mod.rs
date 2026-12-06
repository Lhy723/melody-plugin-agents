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
    SettingValue, SettingsValues, Spacing, SplitDirection, UiEvent, ViewNode, ViewPatchOp,
};

use crate::effect::{Effect, WindowContent};
use crate::ids::*;
use crate::model::*;
use crate::setting::{SettingKind, SettingSpec, SettingsDraft};
use crate::text::truncate_bytes;
use crate::update::{PoppedWindow, ViewUpdate};

mod automations;
mod board;
mod browser;
mod center;
mod conversation;
mod delegations;
mod modals;
mod node;
mod office;
mod repo_page;
mod right;
mod scaffold;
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

/// 顶栏同时展示的通知条数上限（再多就把主工作区挤没了）。
///
/// 上限内的条目可单独关闭；超出时最旧的先出队，保证新消息永远可见。
const MAX_NOTICES: usize = 2;

/// 单条消息正文的保留上限（防一条长消息把整树顶到 1 MiB）。
const MESSAGE_CONTENT_LIMIT: usize = 12 * 1024;

/// 单条消息思考过程的保留上限。
const MESSAGE_THINKING_LIMIT: usize = 6 * 1024;

/// 工具卡摘要的字符上限。
const TOOL_SUMMARY_CHARS: usize = 200;

/// 浏览器审计日志最多展示多少条。
const MAX_BROWSER_AUDIT_ROWS: usize = 50;

/// DOM 树的最大嵌套层数（宿主硬上限是 16，这里再留一半余量）。
const MAX_DOM_TREE_DEPTH: usize = 8;

/// DOM 树最多展示多少个节点。
const MAX_DOM_TREE_NODES: usize = 300;

/// 控制台记录在内存里最多保留多少条（表格只展示前 200 条）。
const MAX_BROWSER_CONSOLE_ENTRIES: usize = 1_000;

/// 控制台表格的展示行数上限。
const MAX_CONSOLE_ROWS: usize = 200;

/// 截图列表的展示上限。
const MAX_SCREENSHOTS: usize = 100;

/// MCP 注册表结果的展示上限。
const MAX_MCP_REGISTRY_ROWS: usize = 200;

/// MCP 备份表格的展示上限。
const MAX_MCP_BACKUPS: usize = 20;

/// 仓库连接卡的数量上限（表单/卡片都在同一页里）。
const MAX_REPO_CONNECTIONS: usize = 24;

/// 委托卡片数量上限。
const MAX_DELEGATIONS: usize = 40;

/// 自动化行数量上限。
const MAX_AUTOMATION_ROWS: usize = 48;

/// 表格类预览的列 / 行上限（宿主 `Table` 的硬限制）。
const MAX_TABLE_COLUMNS: usize = 12;
const MAX_TABLE_ROWS: usize = 200;

/// 自动化编辑模态的草稿（`id == None` 表示新建）。
#[derive(Debug, Default)]
struct AutomationDraft {
    open: bool,
    id: Option<String>,
    name: String,
    cron: String,
    prompt: String,
    workspace_id: String,
    enabled: bool,
    /// 离线漏跑时是否补跑一次。
    catch_up_missed: bool,
}

/// 「新建 Office 文档」模态的草稿。
#[derive(Debug, Clone)]
struct OfficeNewDraft {
    open: bool,
    path: String,
    kind: String,
    title: String,
    body: String,
}

impl Default for OfficeNewDraft {
    fn default() -> Self {
        Self {
            open: false,
            path: String::new(),
            kind: "docx".to_string(),
            title: String::new(),
            body: String::new(),
        }
    }
}

/// 仓库连接表单的草稿。
#[derive(Debug)]
struct RepoForm {
    provider: String,
    base_url: String,
    owner: String,
    repo: String,
    token_env: String,
    test_first: bool,
}

impl Default for RepoForm {
    fn default() -> Self {
        let (base_url, token_env) = repo_provider_defaults(DEFAULT_REPO_PROVIDER);
        Self {
            provider: DEFAULT_REPO_PROVIDER.to_string(),
            base_url: base_url.to_string(),
            owner: String::new(),
            repo: String::new(),
            token_env: token_env.to_string(),
            test_first: true,
        }
    }
}

/// 仓库连接默认服务商。
const DEFAULT_REPO_PROVIDER: &str = "github";

/// 服务商对应的默认服务地址与令牌环境变量名。
///
/// 只填「地址 + 变量名」，令牌本身永远不进 UI —— 状态机里存密钥等于让密钥跟着
/// 序列化后的整树到处走。
fn repo_provider_defaults(provider: &str) -> (&'static str, &'static str) {
    match provider {
        "gitlab" => ("https://gitlab.com", "GITLAB_TOKEN"),
        "gitea" => ("https://gitea.com", "GITEA_TOKEN"),
        "forgejo" => ("https://codeberg.org", "FORGEJO_TOKEN"),
        _ => ("https://github.com", "GITHUB_TOKEN"),
    }
}

/// 一次仓库连接测试的本地结果（`id` 为空表示「刚提交、还没回执」）。
#[derive(Debug, Clone, Default)]
struct RepoTestResult {
    id: String,
    ok: bool,
    message: String,
}

/// 仓库列表某一类（议题 / 拉取请求）的分页游标。
///
/// 只记「现在第几页、还有没有下一页」：总数由 daemon 判断，UI 不猜也不缓存
/// 跨页结果，免得两边的页边界漂移。
#[derive(Debug, Clone)]
struct RepoPageVm {
    page: u32,
    has_more: bool,
}

impl Default for RepoPageVm {
    fn default() -> Self {
        Self {
            page: 1,
            has_more: false,
        }
    }
}

/// 拉取请求文件面板的状态。
#[derive(Debug, Clone, Default)]
struct PrFilesState {
    /// 打开的是哪个 PR。
    number: u64,
    /// 是否正在读取。
    loading: bool,
    /// 文件列表（daemon 回推后才填）。
    files: Vec<FileChangeVm>,
    /// 读取失败的原因（中文）。
    error: Option<String>,
}

/// 委托模态的草稿。
#[derive(Debug, Default)]
struct DelegationDraft {
    open: bool,
    agent: String,
    workspace_id: String,
    prompt: String,
}

/// 项目脚手架模态的草稿。
#[derive(Debug, Default)]
struct ScaffoldDraft {
    open: bool,
    template: String,
    name: String,
    parent_dir: String,
    register_workspace: bool,
}

/// 导入历史模态的草稿（空串表示「全部 Agent」）。
#[derive(Debug, Default)]
struct ImportDraft {
    open: bool,
    agent: String,
}

/// 待确认的浏览器操作。
#[derive(Debug, Clone, Default)]
struct BrowserConfirmation {
    action_id: String,
    description: String,
}

/// 一个终端 pane 的运行状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TerminalRunState {
    /// 前台是否有进程。
    running: bool,
    /// 上一条命令的退出码。
    exit_code: Option<i32>,
}

/// 一次自动化最多展示多少条历史。
const MAX_AUTOMATION_RUNS: usize = 50;

/// 自定义 Agent 列表的展示上限。
const MAX_CUSTOM_AGENTS: usize = 48;

/// 文件标签的展示上限（再多就翻不动了）。
const MAX_FILE_TABS: usize = 24;

/// 分栏比例的合法区间（与 [`AgentsView::on_split`] 的夹取一致）。
fn valid_ratio(ratio: f64) -> Option<f32> {
    if !ratio.is_finite() || !(0.05..=0.95).contains(&ratio) {
        return None;
    }
    Some(ratio as f32)
}

/// 底部终端默认占比。
const DEFAULT_BOTTOM_RATIO: f32 = 0.28;

/// 插件私有设置键：看板列数（daemon 写进 `settings.json` 并在启动时送回来）。
const BOARD_COLUMNS_SETTING: &str = "board_columns";
/// 右抽屉默认占比（第一侧占比，即中间区占 72%）。
const DEFAULT_RIGHT_RATIO: f32 = 0.72;

/// Markdown 进 `Widget.props` 时的字节预算。
///
/// 宿主上限是 64 KiB（序列化后），留出 JSON 包装与转义的余量。
const MARKDOWN_PROP_LIMIT: usize = 48 * 1024;

/// 差异进 `Widget.props` 时的字节预算（需求规定 60 KiB 截断）。
const DIFF_PROP_LIMIT: usize = 60 * 1024;

/// 中间区的标签页。
///
/// `代码 / 差异 / 仓库` 是右栏的完整视图，放在中栏只会和右栏重复；中栏只保留
/// 主视图，右栏那份仍可独立使用。单页路由（`render_page`）仍然直达它们。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CenterTab {
    Conversation,
    Code,
    Diff,
    Board,
    Tokens,
    Automations,
    Repo,
    Office,
    Browser,
    Delegations,
}

impl CenterTab {
    const ALL: [Self; 10] = [
        Self::Conversation,
        Self::Code,
        Self::Diff,
        Self::Board,
        Self::Tokens,
        Self::Automations,
        Self::Repo,
        Self::Office,
        Self::Browser,
        Self::Delegations,
    ];

    /// 主区标签条：去掉与右栏重复的 `代码 / 差异 / 仓库`。
    const STRIP: [Self; 7] = [
        Self::Conversation,
        Self::Board,
        Self::Tokens,
        Self::Automations,
        Self::Office,
        Self::Browser,
        Self::Delegations,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Conversation => "center-tab-conversation",
            Self::Code => "center-tab-code",
            Self::Diff => "center-tab-diff",
            Self::Board => "center-tab-board",
            Self::Tokens => "center-tab-tokens",
            Self::Automations => "center-tab-automations",
            Self::Repo => "center-tab-repo",
            Self::Office => "center-tab-office",
            Self::Browser => "center-tab-browser",
            Self::Delegations => "center-tab-delegations",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Conversation => "对话",
            Self::Code => "代码",
            Self::Diff => "差异",
            Self::Board => "看板",
            Self::Tokens => "统计",
            Self::Automations => "自动化",
            Self::Repo => "仓库",
            Self::Office => "预览",
            Self::Browser => "浏览器",
            Self::Delegations => "委托",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.id() == id)
    }
}

/// 动态标签 id：宿主只接受 `[A-Za-z0-9._:-]`，路径里的 `/` 必须转义。
///
/// 截断到 96 个字符再拼一个 FNV-1a 短哈希：既满足长度上限，也避免
/// `a/b` 与 `a-b` 这类「替换后同名」的碰撞。
fn dynamic_tab_id(prefix: &str, raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(96));
    for character in raw.chars().take(96) {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':') {
            cleaned.push(character);
        } else {
            cleaned.push('-');
        }
    }
    let mut hash: u32 = 2_166_136_261;
    for byte in raw.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{prefix}{cleaned}-{hash:08x}")
}

/// 中间区里「跟着数据走」的动态标签（可关闭）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum CenterDynamicKind {
    /// 一个会话。
    Session(String),
    /// 一个打开中的文件。
    File(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CenterDynamicTab {
    kind: CenterDynamicKind,
    label: String,
}

impl CenterDynamicTab {
    fn id(&self) -> String {
        match &self.kind {
            CenterDynamicKind::Session(id) => dynamic_tab_id(CENTER_DYNAMIC_SESSION_PREFIX, id),
            CenterDynamicKind::File(path) => dynamic_tab_id(CENTER_DYNAMIC_FILE_PREFIX, path),
        }
    }

    fn session_id(&self) -> Option<&str> {
        match &self.kind {
            CenterDynamicKind::Session(id) => Some(id),
            CenterDynamicKind::File(_) => None,
        }
    }

    fn file_path(&self) -> Option<&str> {
        match &self.kind {
            CenterDynamicKind::File(path) => Some(path),
            CenterDynamicKind::Session(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileOpKind {
    /// 新建文件。
    NewFile,
    /// 新建目录。
    NewDir,
    /// 重命名。
    Rename,
    /// 移动到目录。
    Move,
}

impl FileOpKind {
    fn title(self) -> &'static str {
        match self {
            FileOpKind::NewFile => "新建文件",
            FileOpKind::NewDir => "新建目录",
            FileOpKind::Rename => "重命名",
            FileOpKind::Move => "移动到目录",
        }
    }
}

/// 文件操作弹窗的草稿：路径 + 可选的第二个路径（重命名目标 / 目标目录）。
#[derive(Debug)]
struct FileOpDraft {
    kind: FileOpKind,
    path: String,
    target: String,
}

/// 需要二次确认的删除动作。
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeleteTarget {
    /// 本地分支名。
    Branch(String),
    /// Worktree 绝对路径。
    Worktree(String),
    /// 丢弃某个文件的未暂存改动。
    GitFile(String),
    /// 删除一条消息。
    Message {
        session_id: String,
        message_id: String,
    },
    /// 删除工作区里的文件或目录（相对路径）。
    File(String),
    /// 丢弃待办 worktree 里的全部改动（不可逆）。
    Todo(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeleteConfirm {
    target: DeleteTarget,
    /// 展示给用户的目标（分支名 / 路径）。
    label: String,
}

/// 浏览器页里的四个子标签。
///
/// 选中值保存在枚举里而不是字符串里：`Tabs` 的 `selected` 永远命中一个合法标签，
/// 不存在「daemon 推来一个不认识的 id，整页变白」的路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserSubTab {
    Pages,
    Dom,
    Console,
    Captures,
}

impl BrowserSubTab {
    const ALL: [Self; 4] = [Self::Pages, Self::Dom, Self::Console, Self::Captures];

    fn id(self) -> &'static str {
        match self {
            Self::Pages => BROWSER_SUBTAB_PAGES,
            Self::Dom => BROWSER_SUBTAB_DOM,
            Self::Console => BROWSER_SUBTAB_CONSOLE,
            Self::Captures => BROWSER_SUBTAB_CAPTURES,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pages => "标签页",
            Self::Dom => "DOM 树",
            Self::Console => "控制台",
            Self::Captures => "截图与 CUA",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.id() == id)
    }
}

/// 浏览器 DOM 树的一份快照（按标签页 id 分开存）。
#[derive(Debug, Clone, Default)]
struct BrowserDomState {
    nodes: Vec<DomNodeVm>,
    note: String,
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

/// 设置页的六个分区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Skills,
    Mcp,
    Agents,
    Automations,
    Sync,
}

impl SettingsTab {
    const ALL: [Self; 6] = [
        Self::General,
        Self::Skills,
        Self::Mcp,
        Self::Agents,
        Self::Automations,
        Self::Sync,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::General => "settings-tab-general",
            Self::Skills => "settings-tab-skills",
            Self::Mcp => "settings-tab-mcp",
            Self::Agents => "settings-tab-agents",
            Self::Automations => "settings-tab-automations",
            Self::Sync => "settings-tab-sync",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::Skills => "技能",
            Self::Mcp => "MCP",
            Self::Agents => "Agent 管理",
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
    /// 「从这里分叉」按钮（事件回来时靠它反查消息 id）。
    fork: String,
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
            ViewNode::Scroll { child, .. } | ViewNode::Card { child, .. } => self.walk(child),
            ViewNode::Transition { child, .. } => self.walk(child),
            ViewNode::Text { id: Some(id), .. } => {
                self.ids.insert(id.clone());
            }
            ViewNode::Text { id: None, .. }
            | ViewNode::Image { .. }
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
            | ViewNode::CodeEditor { id, .. }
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
            ViewNode::Page {
                sidebar, content, ..
            } => {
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

/// 一个 Agent 的安装态快照。
///
/// 两份来源：随注册表下发的 [`CustomAgentVm`] 字段（daemon 读库后推的），以及
/// `AgentInstallStatus`（安装 / 升级的结果）。后者更新，所以按 id 覆盖前者 ——
/// 一次安装刚完成时，注册表还没重推，用户已经该看到「已安装 v1.2」了。
#[derive(Debug, Clone, Default)]
pub(crate) struct AgentInstallHint {
    /// 是否已安装。
    pub(crate) installed: bool,
    /// 已安装版本。
    pub(crate) version: Option<String>,
    /// 能力名列表。
    pub(crate) capabilities: Vec<String>,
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
    /// 插件私有设置的渲染声明（`default_workspace` / `max_parallel` /
    /// `board_columns` 等）。宿主 Schema 只负责宿主托管的 5 项，两者分开绘制。
    private_schema: Vec<SettingSpec>,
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

    // —— 子窗口（宿主 v2）——
    /// 当前仍然开着的子窗口（daemon 权威，这里只用于按钮态与窗口路由）。
    popped: Vec<PoppedWindow>,
    /// 子窗口自己的输入草稿（按窗口 id）；关窗时丢弃。
    window_drafts: BTreeMap<String, ComposerState>,

    // —— 布局 ——
    center_tab: CenterTab,
    /// 会话 / 文件动态标签（可关闭）。
    center_dynamic: Vec<CenterDynamicTab>,
    /// 当前激活的动态标签 id（`None` = 激活的是固定页）。
    center_active_dynamic: Option<String>,
    right_tab: RightTab,
    bottom_ratio: f32,
    right_ratio: f32,
    /// 右栏显式开关：`None` = 按当前页默认（对话页展开、管理页收起）。
    right_visible: Option<bool>,
    /// 对话页会话头的标签编辑行是否展开。
    conv_tags_open: bool,
    /// 对话页的委托进度卡是否展开。
    delegation_cards_open: bool,
    /// 左侧会话树上被置顶的会话（纯前端排序 / 角标，不改后端数据）。
    pinned_sessions: BTreeSet<String>,

    // —— 终端 ——
    /// 用户是否把终端抽屉折叠成贴底单行（PTY 与缓冲都保留）。
    terminal_collapsed: bool,
    terminals: Vec<TerminalPaneVm>,
    active_terminal: Option<String>,
    /// 每个终端 pane 已收到的输出字节数（切 tab 不丢，也不互相覆盖）。
    terminal_bytes: BTreeMap<String, u64>,
    terminal_state: BTreeMap<String, TerminalRunState>,

    // —— 文件与差异 ——
    file_tree: Vec<agents_protocol::TreeNode>,
    /// 未展开的原始树（懒加载与过滤都基于它）。
    file_tree_source: Vec<FileNodeVm>,
    /// 文件名搜索结果（`Some` 时优先于本地树展示）。
    file_search_results: Option<Vec<FileNodeVm>>,
    file_paths: BTreeMap<String, String>,
    file_expanded: BTreeSet<String>,
    file_selected: Option<String>,
    file_filter: String,
    open_file: Option<OpenFileVm>,
    file_loading: bool,
    file_tabs: Vec<FileTabVm>,
    active_file_tab: Option<String>,
    /// 当前标签列表是按哪个工作区恢复出来的（`None` 表示还没恢复过）。
    tabs_workspace: Option<String>,
    diff: Option<DiffVm>,
    diff_mode: DiffMode,

    // —— 仓库 ——
    repo_connection: Option<String>,
    issues: Vec<IssueVm>,
    pulls: Vec<PullVm>,
    checks: Vec<CheckVm>,
    issue_select: Option<u64>,
    pull_select: Option<u64>,
    repo_filter_state: String,
    repo_filter_query: String,
    /// 议题标签筛选（`all` 表示不过滤）。
    repo_label_filter: String,
    /// 议题 / 拉取请求各自的分页游标（键为 `issues` / `pulls`）。
    repo_pages: BTreeMap<String, RepoPageVm>,
    /// 正在翻页的列表（值为 `issues` / `pulls`）。
    repo_page_loading: BTreeSet<String>,
    /// 拉取请求文件面板（`Some` 时弹模态）。
    pr_files: Option<PrFilesState>,
    /// 逐文件 Git 状态（已暂存 / 未暂存）。
    git_status: GitStatusVm,
    /// Worktree 列表。
    worktrees: Vec<WorktreeVm>,
    branches: Vec<BranchVm>,
    /// 最近 20 条提交（Git 面板）。
    commits: Vec<CommitVm>,
    branch_current: String,
    branch_selected: String,
    branch_name: String,
    merge_open: bool,
    merge_method: String,

    // —— 看板 / 统计 ——
    todos: Vec<TodoVm>,
    todo_title: String,
    todo_prompt: String,
    todo_agent: String,
    /// 看板「新建待办」弹窗是否打开。
    board_todo_open: bool,
    /// 弹窗里选中的工作区（空 = 当前工作区）。
    todo_workspace: String,
    /// 弹窗里选中的优先级（0 低 / 1 普通 / 2 高）。
    todo_priority: String,
    board: Vec<BoardCardVm>,
    board_columns: u8,
    tokens: TokenSummaryVm,
    /// Token 页当前的筛选 + 页码（改变时发 `LoadTokens`）。
    token_query: TokenQuery,
    usage_today: UsageToday,

    // —— 扩展（设置页内） ——
    skills: Vec<SkillVm>,
    mcp: Vec<McpServerVm>,
    automations: Vec<AutomationVm>,
    skill_name: String,
    skill_agent: String,
    mcp_spec: String,
    backup_path: String,
    restore_path: String,
    restore_confirm: bool,
    restore_result: Option<(String, String)>,
    custom_agents: Vec<CustomAgentVm>,
    custom_agent_name: String,
    custom_agent_command: String,
    custom_agent_args: String,
    custom_agent_env: String,
    local_server: bool,
    /// 本地服务的访问 token 与端口（`port == 0` 表示没启动）。
    local_server_port: u16,
    local_server_token: String,
    sync_config: String,
    sync_configs: Vec<ViewSelectOption>,

    // —— 自动化 / 仓库 / 预览 / 浏览器 / 委托 ——
    automation_modal: AutomationDraft,
    automation_history: BTreeMap<String, Vec<AutomationRunVm>>,
    /// 自动化页左列表当前选中的自动化 id。
    automation_selected: Option<String>,
    automation_history_open: Option<String>,
    repo_connections: Vec<RepoConnectionVm>,
    repo_form: RepoForm,
    repo_test: Option<RepoTestResult>,
    office: Option<office::OfficePreviewState>,
    office_path: String,
    /// 「新建 Office 文档」模态的草稿。
    office_new: OfficeNewDraft,
    /// 预览页的编辑草稿（模式 + 正文）。
    office_edit_mode: String,
    office_edit_body: String,
    browser_available: bool,
    browser_tabs: Vec<BrowserTabVm>,
    browser_cua: bool,
    browser_audit: Vec<BrowserAuditVm>,
    browser_note: String,
    browser_url: String,
    browser_confirm: Option<BrowserConfirmation>,
    /// 浏览器页当前的子标签（枚举保证 `Tabs.selected` 永远合法）。
    browser_subtab: BrowserSubTab,
    /// 按浏览器标签页 id 分开保存的 DOM 快照。
    browser_dom: BTreeMap<String, BrowserDomState>,
    /// DOM 树上选中的节点（树节点 id）。
    browser_dom_selected: Option<String>,
    /// 用户手动展开 / 收起的 DOM 节点（未记录时按深度给默认值）。
    browser_dom_expanded: BTreeMap<String, bool>,
    /// 控制台记录。
    browser_console: Vec<ConsoleEntryVm>,
    browser_console_note: String,
    /// 控制台级别筛选（`all` / `error` / `warning` / `log`）。
    browser_console_level: String,
    /// 截图列表。
    browser_shots: Vec<ScreenshotVm>,
    browser_shots_note: String,
    /// 选中的截图路径。
    browser_shot_selected: Option<String>,
    /// CUA 表单：动作（`type` / `key` / `click` / `scroll`）。
    browser_cua_action: String,
    browser_cua_text: String,
    browser_cua_key: String,
    browser_cua_x: String,
    browser_cua_y: String,
    browser_cua_dy: String,
    /// MCP 注册表搜索框。
    mcp_registry_query: String,
    /// 注册表搜索结果。
    mcp_registry_items: Vec<McpRegistryItemVm>,
    /// 下一页游标。
    mcp_registry_cursor: Option<String>,
    /// 注册表补充说明。
    mcp_registry_note: String,
    /// 本次结果是否追加到上一页（由「下一页」按钮设置）。
    mcp_registry_append: bool,
    /// 安装预览（`Some` 时弹确认）。
    mcp_install_preview: Option<McpInstallPreviewVm>,
    /// 最近一次安装结果（标题，说明）。
    mcp_install_result: Option<(String, String)>,
    /// MCP 配置备份列表。
    mcp_backups: Vec<McpBackupVm>,
    mcp_backups_message: String,
    /// 是否正在二次确认回滚。
    mcp_rollback_confirm: bool,
    /// 删除分支 / Worktree 的二次确认（`None` = 没有待确认动作）。
    confirm_delete: Option<DeleteConfirm>,
    /// 文件操作弹窗（新建 / 重命名 / 移动）。
    file_op: Option<FileOpDraft>,
    /// 最近一次回滚结果（路径，说明）。
    mcp_rollback_result: Option<(String, String)>,
    delegations: Vec<DelegationVm>,
    delegation_modal: DelegationDraft,
    delegation_steer: BTreeMap<String, String>,
    scaffold: ScaffoldDraft,
    import: ImportDraft,

    // —— 交接 / 安装 ——
    /// 「交接给」下拉的选中值（空表示还没选过，渲染时回落到第一个 Agent）。
    handoff_agent: String,
    /// 最近一次交接结果（目标 Agent，说明文案）。
    handoff_result: Option<(String, String)>,
    /// 正在安装 / 升级的 Agent id（按钮 loading 的本地状态）。
    installing_agents: BTreeSet<String>,
    /// `AgentInstallStatus` 的最新快照（按 Agent id 覆盖 VM 里随注册表下发的那份）。
    agent_install: BTreeMap<String, AgentInstallHint>,

    // —— 消息分页 ——
    messages_has_more: BTreeMap<String, bool>,
    messages_page: BTreeMap<String, u32>,

    // —— 通知与模态 ——
    notices: Vec<NoticeVm>,
    /// 通知 id 的自增序号：id 在会话内唯一，关掉一条后新来的不会撞号。
    notice_seq: u64,
    approval: Option<PermissionVm>,
    /// 等待审批的其它请求（同一时刻只把队首渲染成审批卡与模态）。
    approval_queue: Vec<PermissionVm>,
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
        let private_schema = crate::setting::private_setting_schema();
        let mut specs = schema.clone();
        specs.extend(private_schema.iter().cloned());
        let draft = SettingsDraft::new(&specs, &settings);
        let field_ids = build_field_ids(&private_schema);
        Self {
            settings,
            schema,
            draft,
            private_schema,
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

            popped: Vec::new(),
            window_drafts: BTreeMap::new(),

            center_tab: CenterTab::Conversation,
            center_dynamic: Vec::new(),
            center_active_dynamic: None,
            right_tab: RightTab::Files,
            bottom_ratio: DEFAULT_BOTTOM_RATIO,
            right_ratio: DEFAULT_RIGHT_RATIO,
            right_visible: None,
            conv_tags_open: true,
            delegation_cards_open: true,
            pinned_sessions: BTreeSet::new(),

            terminal_collapsed: false,
            terminals: Vec::new(),
            active_terminal: None,
            terminal_bytes: BTreeMap::new(),
            terminal_state: BTreeMap::new(),

            file_tree: Vec::new(),
            file_tree_source: Vec::new(),
            file_search_results: None,
            file_paths: BTreeMap::new(),
            file_expanded: BTreeSet::new(),
            file_selected: None,
            file_filter: String::new(),
            open_file: None,
            file_loading: false,
            file_tabs: Vec::new(),
            active_file_tab: None,
            tabs_workspace: None,
            diff: None,
            diff_mode: DiffMode::Unified,

            repo_connection: None,
            issues: Vec::new(),
            pulls: Vec::new(),
            checks: Vec::new(),
            issue_select: None,
            pull_select: None,
            repo_filter_state: DEFAULT_REPO_FILTER.to_string(),
            repo_filter_query: String::new(),
            repo_label_filter: DEFAULT_REPO_FILTER.to_string(),
            repo_pages: BTreeMap::new(),
            repo_page_loading: BTreeSet::new(),
            pr_files: None,
            git_status: GitStatusVm::default(),
            worktrees: Vec::new(),
            branches: Vec::new(),
            commits: Vec::new(),
            branch_current: String::new(),
            branch_selected: String::new(),
            branch_name: String::new(),
            merge_open: false,
            merge_method: DEFAULT_MERGE_METHOD.to_string(),

            todos: Vec::new(),
            todo_title: String::new(),
            todo_prompt: String::new(),
            todo_agent: DEFAULT_AGENT.to_string(),
            board_todo_open: false,
            todo_workspace: String::new(),
            todo_priority: "1".to_string(),
            board: Vec::new(),
            board_columns: DEFAULT_BOARD_COLUMNS,
            tokens: TokenSummaryVm::default(),
            token_query: TokenQuery::default(),
            usage_today: UsageToday::default(),

            skills: Vec::new(),
            mcp: Vec::new(),
            automations: Vec::new(),
            skill_name: String::new(),
            skill_agent: DEFAULT_AGENT.to_string(),
            mcp_spec: String::new(),
            backup_path: String::new(),
            restore_path: String::new(),
            restore_confirm: false,
            restore_result: None,
            custom_agents: Vec::new(),
            custom_agent_name: String::new(),
            custom_agent_command: String::new(),
            custom_agent_args: String::new(),
            custom_agent_env: String::new(),
            local_server: false,
            local_server_port: 0,
            local_server_token: String::new(),
            sync_config: DEFAULT_SYNC_CONFIG.to_string(),
            sync_configs: default_sync_configs(),

            automation_modal: AutomationDraft::default(),
            automation_history: BTreeMap::new(),
            automation_selected: None,
            automation_history_open: None,
            repo_connections: Vec::new(),
            repo_form: RepoForm::default(),
            repo_test: None,
            office: None,
            office_path: String::new(),
            office_new: OfficeNewDraft::default(),
            office_edit_mode: "append".to_string(),
            office_edit_body: String::new(),
            browser_available: false,
            browser_tabs: Vec::new(),
            browser_cua: false,
            browser_audit: Vec::new(),
            browser_note: String::new(),
            browser_url: String::new(),
            browser_confirm: None,
            browser_subtab: BrowserSubTab::Pages,
            browser_dom: BTreeMap::new(),
            browser_dom_selected: None,
            browser_dom_expanded: BTreeMap::new(),
            browser_console: Vec::new(),
            browser_console_note: String::new(),
            browser_console_level: "all".to_string(),
            browser_shots: Vec::new(),
            browser_shots_note: String::new(),
            browser_shot_selected: None,
            browser_cua_action: "type".to_string(),
            browser_cua_text: String::new(),
            browser_cua_key: String::new(),
            browser_cua_x: String::new(),
            browser_cua_y: String::new(),
            browser_cua_dy: String::new(),
            mcp_registry_query: String::new(),
            mcp_registry_items: Vec::new(),
            mcp_registry_cursor: None,
            mcp_registry_note: String::new(),
            mcp_registry_append: false,
            mcp_install_preview: None,
            mcp_install_result: None,
            mcp_backups: Vec::new(),
            mcp_backups_message: String::new(),
            mcp_rollback_confirm: false,
            confirm_delete: None,
            file_op: None,
            mcp_rollback_result: None,
            delegations: Vec::new(),
            delegation_modal: DelegationDraft::default(),
            delegation_steer: BTreeMap::new(),
            scaffold: ScaffoldDraft::default(),
            import: ImportDraft::default(),

            handoff_agent: String::new(),
            handoff_result: None,
            installing_agents: BTreeSet::new(),
            agent_install: BTreeMap::new(),

            messages_has_more: BTreeMap::new(),
            messages_page: BTreeMap::new(),

            notices: Vec::new(),
            notice_seq: 0,
            approval: None,
            approval_queue: Vec::new(),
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
        // 看板列数是插件私有设置（不在宿主 Schema 里），由 daemon 从
        // `settings.json` 读回后随快照一起送进来；没有这个键就保持当前值。
        if let Some(columns) = settings
            .get(crate::view::BOARD_COLUMNS_SETTING)
            .and_then(|value| value.as_number())
        {
            if columns.is_finite() {
                self.board_columns = columns.round().clamp(2.0, 4.0) as u8;
            }
        }
        self.settings = settings;
        // 私有项是「就地改、立即落盘」，没有待提交草稿：外部快照到达时直接用
        // 生效值重建草稿即可，不会覆盖用户尚未提交的输入（不存在这种状态）。
        let specs = self.all_setting_specs();
        self.draft = SettingsDraft::new(&specs, &self.settings);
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
            // 插件页自己撑满视口：宿主不再包 24px 外框，也不再套一层整页滚动。
            fill_viewport: true,
            padding: Some(0.0),
            sidebar_width: Some(260.0),
            sidebar: Some(Box::new(self.build_sidebar())),
            shortcuts: page_shortcuts(),
            // 整页接收文件拖放：落到输入框 / 文件区之外的路径统一走工作区语义。
            drop_target: Some(PAGE_DROP.to_string()),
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
            // 单页路由要能高亮 `代码 / 差异` 这类不在主标签条里的页，所以这里
            // 用全量列表；主骨架用 `STRIP`。
            tabs(
                CENTER_TABS,
                self.build_center_tabs_for(&CenterTab::ALL),
                tab.id(),
            ),
            self.build_center_content(tab),
        ];
        children.extend(self.build_modals());
        ViewNode::Page {
            fill_viewport: true,
            padding: Some(0.0),
            sidebar_width: Some(260.0),
            sidebar: Some(Box::new(self.build_sidebar())),
            shortcuts: page_shortcuts(),
            drop_target: None,
            content: Box::new(vstack_fill(Spacing::None, children)),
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
        // 右栏按页智能收展：对话页默认展开，管理页默认 100% 全宽；
        // 用户点顶部图标后以显式状态为准，切页时恢复各页默认。
        let body = if self.right_visible() {
            ViewNode::Split {
                fill: true,
                id: Some(CONTENT_HSPLIT.to_string()),
                direction: SplitDirection::Horizontal,
                resizable: true,
                first: Box::new(fill_box(Spacing::None, self.build_center())),
                second: Box::new(fill_box(Spacing::None, self.build_right())),
                ratio: self.right_ratio.clamp(0.05, 0.95),
            }
        } else {
            self.build_center()
        };
        let main = vstack_fill(
            Spacing::None,
            vec![
                self.build_top_nav(),
                // 中间区自身撑满：消息流 / 各管理页内部滚动，整页不滚。
                fill_box(Spacing::None, body),
            ],
        );
        // 终端抽屉固定贴底：无 pane 或用户折叠时只有一行底栏，
        // 只有真正展开的终端才占用纵向 Split（PTY 与缓冲都不销毁）。
        if self.terminals.is_empty() || self.terminal_collapsed {
            return vstack_fill(Spacing::None, vec![main, self.build_terminal_region()]);
        }
        ViewNode::Split {
            fill: true,
            id: Some(CONTENT_VSPLIT.to_string()),
            direction: SplitDirection::Vertical,
            resizable: true,
            first: Box::new(main),
            second: Box::new(self.build_terminal_region()),
            ratio: self.top_ratio(),
        }
    }

    /// 右栏是否可见：显式开关优先，否则按当前页默认。
    fn right_visible(&self) -> bool {
        self.right_visible.unwrap_or_else(|| {
            self.center_active_dynamic.is_none() && self.center_tab == CenterTab::Conversation
        })
    }

    /// 顶部导航：7 个主视图 Tab + 右侧纯图标「展开 / 收起右栏」。
    fn build_top_nav(&self) -> ViewNode {
        let (icon, tooltip) = if self.right_visible() {
            ("panel-right-close", "收起右栏，主区占满全宽")
        } else {
            ("panel-right-open", "展开右栏（文件 / 代码 / 差异 / 仓库）")
        };
        boxed(
            TOP_NAV,
            Spacing::Sm,
            hstack_fill(vec![
                tabs(
                    CENTER_TABS,
                    self.build_center_tabs(),
                    &self.active_center_id(),
                ),
                ViewNode::Spacer,
                icon_button(TOP_NAV_RIGHT_TOGGLE, icon, tooltip),
            ]),
        )
    }

    /// 主区（第一侧）占比 = 1 - 底部占比。
    fn top_ratio(&self) -> f32 {
        (1.0 - self.bottom_ratio).clamp(0.05, 0.95)
    }

    fn build_center(&self) -> ViewNode {
        let mut children = vec![
            self.build_notices(),
            // 各页正文自己撑满剩余高度，内层滚动而不是整页滚动。
            fill_box(Spacing::Md, self.build_active_center_content()),
        ];
        // 模态挂在中间区末尾：宿主用窗口坐标系绘制它们，位置不受这层影响，
        // 但结构上离使用它的页面最近，也不会把 `content` 从 `Split` 变成 `VStack`
        // （三栏骨架的结构断言依赖这一点）。
        children.extend(self.build_modals());
        vstack_fill(Spacing::None, children)
    }

    /// 当前激活的中心标签 id（动态标签优先）。
    fn active_center_id(&self) -> String {
        if let Some(dynamic) = &self.center_active_dynamic {
            return dynamic.clone();
        }
        // 主标签条里没有 `代码 / 差异 / 仓库`：宿主把这几个页面单独路由，
        // 主骨架上若残留这些值，选中项会不在列表中而让宿主拒收整棵树。
        if CenterTab::STRIP.contains(&self.center_tab) {
            self.center_tab.id().to_string()
        } else {
            CenterTab::STRIP[0].id().to_string()
        }
    }

    /// 打开（或聚焦）一个会话标签。
    fn open_center_session(&mut self, session_id: &str) {
        let label = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| {
                if session.title.trim().is_empty() {
                    "新会话".to_string()
                } else {
                    session.title.clone()
                }
            })
            .unwrap_or_else(|| "会话".to_string());
        let tab = CenterDynamicTab {
            kind: CenterDynamicKind::Session(session_id.to_string()),
            label,
        };
        let id = tab.id();
        if let Some(existing) = self.center_dynamic.iter_mut().find(|item| item.id() == id) {
            // 会话改名后标签文案要跟着变（标签 id 不变）。
            existing.label = tab.label;
        } else {
            self.center_dynamic.push(tab);
        }
        self.center_active_dynamic = Some(id);
    }

    /// 打开（或聚焦）一个文件标签；返回是否新建了标签。
    fn open_center_file(&mut self, path: &str) -> bool {
        let tab = CenterDynamicTab {
            kind: CenterDynamicKind::File(path.to_string()),
            label: file_name(path),
        };
        let id = tab.id();
        let added = !self.center_dynamic.iter().any(|item| item.id() == id);
        if added {
            self.center_dynamic.push(tab);
        }
        // 文件在右侧抽屉打开时不该把中间区从对话/看板抢走；只有用户本来
        // 就在代码页（或已经聚焦另一个文件）时才跟随切换。
        let focus_file = self.center_tab == CenterTab::Code
            || self
                .center_active_dynamic
                .as_deref()
                .and_then(|active| {
                    self.center_dynamic
                        .iter()
                        .find(|dynamic| dynamic.id() == active)
                })
                .and_then(CenterDynamicTab::file_path)
                .is_some();
        if focus_file {
            self.center_active_dynamic = Some(id);
        }
        added
    }

    /// 关闭一个动态标签：焦点落到相邻标签，关完则回到「对话」。
    fn close_center_dynamic(&mut self, tab_id: &str) {
        let Some(index) = self
            .center_dynamic
            .iter()
            .position(|dynamic| dynamic.id() == tab_id)
        else {
            return;
        };
        let removed = self.center_dynamic.remove(index);
        if self.center_active_dynamic.as_deref() != Some(tab_id) {
            return;
        }
        // 焦点只落到「同类」标签：关掉会话不该跳到文件，关掉文件也不该
        // 跳到一个无关的会话。没有同类了才回到对话页。
        let next = match &removed.kind {
            CenterDynamicKind::Session(_) => self
                .center_dynamic
                .iter()
                .filter(|dynamic| dynamic.session_id().is_some())
                .min_by_key(|dynamic| {
                    let position = self
                        .center_dynamic
                        .iter()
                        .position(|item| item.id() == dynamic.id())
                        .unwrap_or(usize::MAX);
                    position.abs_diff(index)
                })
                .map(CenterDynamicTab::id),
            CenterDynamicKind::File(_) => self
                .center_dynamic
                .iter()
                .filter(|dynamic| dynamic.file_path().is_some())
                .min_by_key(|dynamic| {
                    let position = self
                        .center_dynamic
                        .iter()
                        .position(|item| item.id() == dynamic.id())
                        .unwrap_or(usize::MAX);
                    position.abs_diff(index)
                })
                .map(CenterDynamicTab::id),
        };
        self.center_active_dynamic = next;
        if self.center_active_dynamic.is_none() {
            self.center_tab = CenterTab::Conversation;
        }
    }

    /// 重置布局：比例、固定页、动态标签一起回到默认。
    fn reset_layout(&mut self) {
        self.bottom_ratio = DEFAULT_BOTTOM_RATIO;
        self.right_ratio = DEFAULT_RIGHT_RATIO;
        self.center_tab = CenterTab::Conversation;
        self.center_dynamic.clear();
        self.center_active_dynamic = None;
        self.right_tab = RightTab::Files;
        self.full_render_required.set(true);
    }

    fn build_center_tabs(&self) -> Vec<agents_protocol::TabSpec> {
        self.build_center_tabs_for(&CenterTab::STRIP)
    }

    /// 按给定标签集合生成 TabSpec（徽标逻辑与标签条共用）。
    fn build_center_tabs_for(&self, sections: &[CenterTab]) -> Vec<agents_protocol::TabSpec> {
        let mut specs: Vec<agents_protocol::TabSpec> = sections
            .iter()
            .copied()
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
                if section == CenterTab::Delegations {
                    let running = self
                        .delegations
                        .iter()
                        .filter(|delegation| delegation.status.trim() == "running")
                        .count();
                    if running > 0 {
                        spec.badge = Some(format!("{running}"));
                    }
                }
                if section == CenterTab::Browser
                    && self.browser_available
                    && !self.browser_tabs.is_empty()
                {
                    spec.badge = Some(self.browser_tabs.len().to_string());
                }
                spec
            })
            .collect();
        // 会话 / 文件标签是「跟着数据走」的：关闭后从列表消失，打开时追加。
        for dynamic in &self.center_dynamic {
            let mut spec = agents_protocol::TabSpec {
                id: dynamic.id(),
                label: crate::text::truncate_chars(&dynamic.label, 24),
                badge: None,
                closable: true,
                dirty: false,
            };
            if let Some(session_id) = dynamic.session_id() {
                if self.busy.contains(session_id) {
                    spec.badge = Some("流式".to_string());
                }
            }
            specs.push(spec);
        }
        specs
    }

    /// 激活动态标签时的正文。
    fn build_active_center_content(&self) -> ViewNode {
        let Some(active) = self.center_active_dynamic.as_deref() else {
            let tab = if CenterTab::STRIP.contains(&self.center_tab) {
                self.center_tab
            } else {
                CenterTab::Conversation
            };
            return self.build_center_content(tab);
        };
        match self
            .center_dynamic
            .iter()
            .find(|dynamic| dynamic.id() == active)
        {
            Some(dynamic) if dynamic.session_id().is_some() => self.build_conversation(),
            Some(dynamic) if dynamic.file_path().is_some() => self.build_code_pane("center", true),
            _ => self.build_center_content(self.center_tab),
        }
    }

    fn build_center_content(&self, tab: CenterTab) -> ViewNode {
        match tab {
            CenterTab::Conversation => self.build_conversation(),
            CenterTab::Code => self.build_code_pane("center", true),
            CenterTab::Diff => self.build_diff_pane("center"),
            CenterTab::Board => self.build_board(),
            CenterTab::Tokens => self.build_tokens(),
            CenterTab::Automations => self.build_automations_page(),
            CenterTab::Repo => self.build_repo_page(),
            CenterTab::Office => self.build_office_page(),
            CenterTab::Browser => self.build_browser_page(),
            CenterTab::Delegations => self.build_delegations_page(),
        }
    }

    fn build_right(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    RIGHT_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            tabs(RIGHT_TABS, self.build_right_tabs(), self.right_tab.id()),
                            ViewNode::Spacer,
                            icon_button(RIGHT_COLLAPSE, "panel-right-close", "收起右栏"),
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_right_content()),
            ],
        )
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
            RightTab::Code => self.build_code_pane("right", false),
            RightTab::Diff => self.build_diff_pane("right"),
            RightTab::Repo => self.build_repo_pane(),
        }
    }

    fn build_notices(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        for notice in &self.notices {
            let tone = match notice.level {
                NoticeLevel::Info => agents_protocol::ColorToken::Primary,
                NoticeLevel::Success => agents_protocol::ColorToken::Success,
                NoticeLevel::Warning => agents_protocol::ColorToken::Warning,
                NoticeLevel::Danger => agents_protocol::ColorToken::Danger,
            };
            // 一条通知就是一行：级别角标 + 标题（正文合并进同一行）+ 右侧关闭。
            let label = if notice.body.is_empty() {
                notice.title.clone()
            } else {
                format!("{} · {}", notice.title, notice.body)
            };
            children.push(boxed(
                &format!("notice-bar-{}", notice.id),
                agents_protocol::Spacing::Xs,
                hstack(vec![
                    badge(notice.level.label().to_string(), tone),
                    text(label),
                    ViewNode::Spacer,
                    icon_button(
                        &format!("{DISMISS_NOTICE_PREFIX}{}", notice.id),
                        "x",
                        "关闭这条通知",
                    ),
                ]),
            ));
        }
        let body = if children.is_empty() {
            ViewNode::Spacer
        } else {
            vstack_gap(agents_protocol::Spacing::Xs, children)
        };
        boxed(CENTER_NOTICES, agents_protocol::Spacing::None, body)
    }

    // ───────────────────────────── 事件 ─────────────────────────────

    /// 处理一个宿主事件，返回要交给 daemon 执行的副作用。
    pub fn handle(&mut self, event: UiEvent) -> Vec<Effect> {
        let mut effects: Vec<Effect> = Vec::new();
        // 除了只读查询与宿主明确「没有对应控件」的事件，所有事件都可能改了
        // 本地状态（标签、弹窗、草稿、树节点……）。统一置脏，daemon 在
        // `HostFrame::Dispatch` 结束时会重发一次视图 —— 否则点了按钮画面不动。
        let mutates = !matches!(
            event,
            UiEvent::MentionQuery { .. }
                | UiEvent::CheckboxChanged { .. }
                | UiEvent::BreadcrumbClick { .. }
                | UiEvent::CanvasClick { .. }
        );
        match event {
            UiEvent::ButtonClick { id } => self.on_button(&id, &mut effects),
            UiEvent::BoxClick { id } => self.on_box(&id, &mut effects),
            UiEvent::TabSelected { id, tab_id } => self.on_tab(&id, &tab_id, &mut effects),
            UiEvent::TabClosed { id, tab_id } => self.on_tab_closed(&id, &tab_id, &mut effects),
            UiEvent::InputChanged { id, value } => self.on_input(&id, value, &mut effects),
            UiEvent::TextareaChanged { id, value } => self.on_textarea(&id, value),
            UiEvent::SwitchToggled { id, value } => self.on_switch(&id, value, &mut effects),
            UiEvent::SelectChanged { id, value } => self.on_select(&id, &value, &mut effects),
            UiEvent::SliderChanged { id, value } => self.on_slider(&id, value, &mut effects),
            UiEvent::TreeNodeSelected { id, node_id } => {
                self.on_tree_select(&id, &node_id, &mut effects)
            }
            UiEvent::TreeNodeToggled {
                id,
                node_id,
                expanded,
            } => self.on_tree_toggle(&id, &node_id, expanded, &mut effects),
            UiEvent::TreeNodeAction {
                id,
                node_id,
                action_id,
            } => self.on_tree_action(&id, &node_id, &action_id, &mut effects),
            UiEvent::TreeNodeContextMenu {
                id,
                node_id,
                action_id,
            } => self.on_tree_context_menu(&id, &node_id, &action_id, &mut effects),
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
                    // 宿主的 MentionInput 在忙碌时把按钮画成「停止」：这时收到
                    // 取消要真去中止回合；空闲时只是清掉草稿。
                    match self.active_session.clone() {
                        Some(session_id) if self.busy.contains(&session_id) => {
                            effects.push(Effect::CancelTurn { session_id });
                        }
                        _ => self.composer.draft.clear(),
                    }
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
            UiEvent::ListItemSelected { id, item_id } => {
                self.on_list_select(&id, &item_id, &mut effects)
            }
            UiEvent::PageChanged { id, page } => self.on_page_changed(&id, page, &mut effects),
            // 以下事件当前没有对应控件（面包屑 / 复选 / 画布点击），显式忽略
            // 而不是 `_ => {}`：宿主以后加事件时编译器会提醒这里要补。
            UiEvent::CodeEditorChanged { id, value } => {
                self.on_editor(&id, value, false, &mut effects)
            }
            UiEvent::CodeEditorSave { id, value } => self.on_editor(&id, value, true, &mut effects),
            UiEvent::Shortcut { id, .. } => self.on_shortcut(&id, &mut effects),
            UiEvent::ContextMenuAction { id, item_id } => {
                self.on_context_menu(&id, &item_id, &mut effects)
            }
            UiEvent::NotificationClicked { id } => self.on_notification_click(&id, &mut effects),
            UiEvent::FilesDropped { target_id, paths } => {
                effects.extend(self.on_files_dropped(&target_id, paths))
            }
            // 子窗口的回收由 daemon 统一处理（它才持有注册表）；这里只按
            // 当前快照清理草稿，收到 `PoppedWindows` 时还会再对齐一次。
            UiEvent::WindowClosed { window_id } => {
                self.window_drafts.remove(&window_id);
            }
            UiEvent::CheckboxChanged { .. }
            | UiEvent::BreadcrumbClick { .. }
            | UiEvent::CanvasClick { .. } => {}
        }
        if mutates {
            self.full_render_required.set(true);
        }
        effects
    }

    /// 拖放事件的路由：输入框收成附件，其余区域交给 daemon 判目录 / 文件。
    fn on_files_dropped(&mut self, target_id: &str, paths: Vec<String>) -> Vec<Effect> {
        if target_id == COMPOSER || target_id == COMPOSER_REGION {
            let (added, rejected) = attach_dropped_paths(&mut self.composer, paths);
            let mut effects = Vec::new();
            if !added.is_empty() {
                // 附件芯片是主树的一部分：不置整树标记，daemon 就没有补丁可发。
                self.full_render_required.set(true);
                effects.push(Effect::AuthorizeDroppedPaths { paths: added });
            }
            if let Some(reason) = rejected {
                effects.push(Effect::DroppedPathsRejected { reason });
            }
            return effects;
        }
        // 页面级落点同样要先过统一边界（数量 / 长度 / 去重），否则一次拖放
        // 就能把无界路径送进授权目录与文件系统访问。
        let filtered = crate::dropped_paths::sanitize_dropped_paths(paths, &[]);
        let reason = filtered.reason();
        let mut effects = Vec::new();
        if !filtered.accepted.is_empty() {
            effects.push(Effect::DropPaths {
                paths: filtered.accepted,
            });
        }
        if let Some(reason) = reason {
            effects.push(Effect::DroppedPathsRejected { reason });
        }
        effects
    }

    /// 弹出 / 浮窗 / 收回三连按钮；该内容已弹出时只给「收回」。
    pub(crate) fn window_controls(&self, content: &WindowContent) -> Vec<ViewNode> {
        let ids = match content {
            WindowContent::Session { .. } => (CONV_POPOUT, CONV_FLOAT, CONV_RECALL),
            WindowContent::Editor => (FILE_POPOUT, FILE_FLOAT, FILE_RECALL),
            WindowContent::Terminal => (TERMINAL_POPOUT, TERMINAL_FLOAT, TERMINAL_RECALL),
        };
        self.window_controls_with(content, ids)
    }

    /// 同一内容可能同时出现在两个面板（中心代码区 + 右侧文件区），id 必须
    /// 按面板分开，否则整棵树会因重复 id 被宿主拒收。
    pub(crate) fn window_controls_with(
        &self,
        content: &WindowContent,
        ids: (&str, &str, &str),
    ) -> Vec<ViewNode> {
        let (popout, float, recall) = ids;
        if self.popped.iter().any(|window| &window.content == content) {
            vec![icon_button(recall, "panel-top-close", "收回独立窗口")]
        } else {
            vec![
                icon_button(popout, "square-arrow-out-up-right", "在独立窗口打开"),
                icon_button(float, "pin", "置顶浮窗"),
            ]
        }
    }

    /// 子窗口的标题：尽量给用户看得懂的那一句，而不是「窗口 1」。
    pub fn window_title(&self, content: &WindowContent) -> String {
        match content {
            WindowContent::Session { session_id } => self
                .sessions
                .iter()
                .find(|session| &session.id == session_id)
                .map(|session| {
                    if session.title.trim().is_empty() {
                        "新会话".to_string()
                    } else {
                        crate::text::truncate_chars(&session.title, 60)
                    }
                })
                .unwrap_or_else(|| "会话".to_string()),
            WindowContent::Editor => match self.open_file.as_ref() {
                Some(file) => {
                    let name = file.path.rsplit('/').next().unwrap_or(file.path.as_str());
                    crate::text::truncate_chars(name, 60)
                }
                None => "文件".to_string(),
            },
            WindowContent::Terminal => match self.active_pane() {
                Some(pane) => crate::text::truncate_chars(&pane.title, 60),
                None => "终端".to_string(),
            },
        }
    }

    /// 子窗口里的事件：窗口级按钮先分流，其余复用主窗口的同一套 handler。
    ///
    /// 会话窗的输入必须落在**它自己的会话**上（主窗口可能已经切走），因此先
    /// 临时换上该窗口的会话与草稿，处理完再换回来。
    pub fn handle_in_window(&mut self, window_id: &str, event: UiEvent) -> Vec<Effect> {
        let Some(window) = self
            .popped
            .iter()
            .find(|window| window.window_id == window_id)
            .cloned()
        else {
            return Vec::new();
        };
        if let UiEvent::ButtonClick { id } = &event {
            if id == WINDOW_RECALL {
                return vec![Effect::ClosePoppedWindow {
                    content: window.content.clone(),
                }];
            }
        }
        match &window.content {
            WindowContent::Session { session_id } => {
                let previous_session = self.active_session.replace(session_id.clone());
                let draft = self.window_drafts.remove(window_id).unwrap_or_default();
                let previous_composer = std::mem::replace(&mut self.composer, draft);
                let effects = self.handle(event);
                let draft = std::mem::replace(&mut self.composer, previous_composer);
                self.window_drafts.insert(window_id.to_string(), draft);
                self.active_session = previous_session;
                effects
            }
            _ => self.handle(event),
        }
    }

    /// 渲染一个子窗口（窗口视图是独立的树，id 只需树内唯一）。
    pub fn render_window(&self, window: &PoppedWindow) -> ViewNode {
        let mut header = vec![text(self.window_title(&window.content)), ViewNode::Spacer];
        if window.floating {
            header.push(badge("置顶", agents_protocol::ColorToken::Primary));
        }
        header.push(small_button(WINDOW_RECALL, "收回", Some("x")));
        let body = match &window.content {
            WindowContent::Session { session_id } => {
                self.build_conversation_window(&window.window_id, session_id)
            }
            WindowContent::Editor => self.build_code_pane("window", false),
            WindowContent::Terminal => self.build_terminal_region(),
        };
        vstack(vec![hstack(header), body])
    }

    /// 可编辑代码视图的内容变化 / 保存请求。
    fn on_editor(&mut self, id: &str, value: String, save: bool, effects: &mut Vec<Effect>) {
        if id != CENTER_FILE_EDITOR && id != RIGHT_FILE_EDITOR {
            return;
        }
        let Some(file) = self.open_file.as_mut() else {
            return;
        };
        if file.is_read_only() {
            return;
        }
        file.content = value;
        file.dirty = true;
        if save {
            let path = file.path.clone();
            let content = file.content.clone();
            effects.push(Effect::SaveFile { path, content });
        }
    }

    /// 页面级快捷键。
    fn on_shortcut(&mut self, id: &str, effects: &mut Vec<Effect>) {
        match id {
            SHORTCUT_TERMINAL_CLEAR => {
                if let Some(pane) = self.active_terminal.clone() {
                    effects.push(Effect::ClearTerminal { pane_id: pane });
                }
            }
            SHORTCUT_NEW_SESSION => {
                if let (Some(workspace_id), agent) =
                    (self.active_workspace.clone(), self.composer.agent.clone())
                {
                    effects.push(Effect::CreateSession {
                        workspace_id,
                        agent_id: agent,
                    });
                }
            }
            SHORTCUT_RESET_LAYOUT => {
                self.reset_layout();
                effects.push(Effect::ResetLayout);
            }
            _ => {}
        }
    }

    /// 打开文件 CRUD 弹窗（树行尾按钮与右键菜单共用）。
    fn begin_file_op(&mut self, kind: FileOpKind, path: &str) {
        if !self.begin_modal() {
            return;
        }
        self.file_op = Some(FileOpDraft {
            kind,
            path: path.to_string(),
            target: if kind == FileOpKind::Rename {
                path.to_string()
            } else {
                String::new()
            },
        });
    }

    /// 右键菜单项。
    fn on_context_menu(&mut self, id: &str, item_id: &str, effects: &mut Vec<Effect>) {
        // 文件面板容器上的菜单：动作按「当前选中的文件」解析。
        if id == RIGHT_FILES_BODY || self.file_paths.contains_key(id) {
            let selected = self
                .file_paths
                .get(id)
                .cloned()
                .or_else(|| self.selected_path());
            match item_id {
                CONTEXT_COPY_PATH => {
                    if let Some(path) = selected {
                        effects.push(Effect::CopyToClipboard { text: path });
                    }
                }
                CONTEXT_REVEAL => {
                    if let Some(path) = selected {
                        effects.push(Effect::RevealInFileManager { path });
                    }
                }
                CONTEXT_DELETE => {
                    if let Some(path) = selected {
                        if self.begin_modal() {
                            self.confirm_delete = Some(DeleteConfirm {
                                label: path.clone(),
                                target: DeleteTarget::File(path),
                            });
                        }
                    }
                }
                CONTEXT_NEW_FILE | CONTEXT_NEW_DIR => {
                    if self.begin_modal() {
                        self.file_op = Some(FileOpDraft {
                            kind: if item_id == CONTEXT_NEW_FILE {
                                FileOpKind::NewFile
                            } else {
                                FileOpKind::NewDir
                            },
                            path: String::new(),
                            target: String::new(),
                        });
                    }
                }
                CONTEXT_RENAME | CONTEXT_MOVE => {
                    if let Some(path) = selected {
                        if self.begin_modal() {
                            self.file_op = Some(FileOpDraft {
                                kind: if item_id == CONTEXT_RENAME {
                                    FileOpKind::Rename
                                } else {
                                    FileOpKind::Move
                                },
                                path: path.clone(),
                                target: if item_id == CONTEXT_RENAME {
                                    path
                                } else {
                                    String::new()
                                },
                            });
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        if item_id != CONTEXT_COPY_PATH {
            return;
        }
        // 会话树节点的「复制标题」。
        if let Some(session) = self
            .session_nodes
            .iter()
            .find(|(_, node)| node.as_str() == id)
            .and_then(|(session_id, _)| self.sessions.iter().find(|item| &item.id == session_id))
        {
            effects.push(Effect::CopyToClipboard {
                text: session.title.clone(),
            });
        }
    }

    /// 系统通知被点击：切回对应会话（`action_id` 形如 `session:<id>`）。
    fn on_notification_click(&mut self, action_id: &str, effects: &mut Vec<Effect>) {
        let Some(session_id) = action_id.strip_prefix("session:") else {
            return;
        };
        if !self.sessions.iter().any(|session| session.id == session_id) {
            return;
        }
        self.active_session = Some(session_id.to_string());
        self.messages_loading = true;
        self.open_center_session(session_id);
        effects.push(Effect::SelectSession {
            id: session_id.to_string(),
        });
    }

    /// 列表行被选中（浏览器标签页列表 / 截图列表）。
    fn on_list_select(&mut self, id: &str, item_id: &str, effects: &mut Vec<Effect>) {
        if id == BROWSER_TAB_LIST {
            let index = match item_id.strip_prefix(BROWSER_TAB_ITEM_PREFIX) {
                Some(rest) => parse_index(rest),
                None => return,
            };
            let Some(tab_id) = self.browser_tabs.get(index).map(|tab| tab.id.clone()) else {
                return;
            };
            // 本地先把高亮移过去：等 daemon 回推 `BrowserState` 再亮会让点击像丢了。
            for tab in &mut self.browser_tabs {
                tab.active = tab.id == tab_id;
            }
            // 换文档后旧的 DOM 选中节点没有意义，别让详情面板跨页残留。
            self.browser_dom_selected = None;
            effects.push(Effect::BrowserSelectTab { tab_id });
            return;
        }
        if id == BROWSER_SHOT_LIST {
            let index = match item_id.strip_prefix(BROWSER_SHOT_ITEM_PREFIX) {
                Some(rest) => parse_index(rest),
                None => return,
            };
            if let Some(shot) = self.browser_shots.get(index) {
                self.browser_shot_selected = Some(shot.path.clone());
            }
        }
    }

    fn on_button(&mut self, id: &str, effects: &mut Vec<Effect>) {
        // 通知条的关闭按钮：id 即 `<前缀><notice id>`。
        if let Some(notice_id) = id.strip_prefix(DISMISS_NOTICE_PREFIX) {
            self.dismiss_notice(notice_id);
            return;
        }
        match id {
            TOP_NAV_RIGHT_TOGGLE | RIGHT_COLLAPSE => {
                let visible = self.right_visible();
                self.right_visible = Some(!visible);
            }
            TERMINAL_TOGGLE => {
                if self.terminals.is_empty() {
                    effects.push(Effect::NewTerminal);
                } else {
                    self.terminal_collapsed = !self.terminal_collapsed;
                }
            }
            CONV_TAGS_TOGGLE => self.conv_tags_open = !self.conv_tags_open,
            CONV_DELEGATIONS_TOGGLE => {
                self.delegation_cards_open = !self.delegation_cards_open;
            }
            RIGHT_FILE_NEW => self.begin_file_op(FileOpKind::NewFile, ""),
            RIGHT_FILE_NEW_DIR => self.begin_file_op(FileOpKind::NewDir, ""),
            RIGHT_FILES_REFRESH => {
                effects.push(Effect::Refresh {
                    what: "tree".to_string(),
                });
            }
            SIDEBAR_REFRESH => {
                effects.push(Effect::Refresh {
                    what: "workspaces".to_string(),
                });
            }
            SIDEBAR_NEW_SESSION => {
                if let Some(workspace_id) = self.active_workspace.clone() {
                    self.create_session_in(&workspace_id, effects);
                }
            }
            SIDEBAR_NEW_WORKSPACE => {
                if self.begin_modal() {
                    self.new_workspace.open = true;
                }
            }
            SIDEBAR_PICK_WORKSPACE => {
                effects.push(Effect::PickPath {
                    mode: "directory".to_string(),
                    title: "选择工作区目录".to_string(),
                    purpose: "workspace".to_string(),
                });
            }
            SIDEBAR_SETTINGS => {
                if self.begin_modal() {
                    self.settings_open = true;
                    effects.push(Effect::OpenSettings);
                }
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
            SIDEBAR_RESET_LAYOUT => {
                self.reset_layout();
                effects.push(Effect::ResetLayout);
            }
            SIDEBAR_WORKSPACE_REMOVE => {
                if let Some(id) = self.active_workspace.clone() {
                    effects.push(Effect::RemoveWorkspace { id });
                }
            }
            WORKSPACE_PICK => {
                // 手输路径仍然是备选；原生选择器只是更方便的入口。
                effects.push(Effect::PickPath {
                    mode: "directory".to_string(),
                    title: "选择工作区根目录".to_string(),
                    purpose: "workspace_form".to_string(),
                });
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
            CONV_POPOUT | CONV_FLOAT => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::PopOutWindow {
                        content: WindowContent::Session { session_id },
                        floating: id == CONV_FLOAT,
                    });
                }
            }
            CONV_RECALL => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::ClosePoppedWindow {
                        content: WindowContent::Session { session_id },
                    });
                }
            }
            FILE_POPOUT | FILE_FLOAT | FILES_POPOUT | FILES_FLOAT => {
                effects.push(Effect::PopOutWindow {
                    content: WindowContent::Editor,
                    floating: id == FILE_FLOAT || id == FILES_FLOAT,
                });
            }
            FILE_RECALL | FILES_RECALL => {
                effects.push(Effect::ClosePoppedWindow {
                    content: WindowContent::Editor,
                });
            }
            TERMINAL_POPOUT | TERMINAL_FLOAT => {
                effects.push(Effect::PopOutWindow {
                    content: WindowContent::Terminal,
                    floating: id == TERMINAL_FLOAT,
                });
            }
            TERMINAL_RECALL => {
                effects.push(Effect::ClosePoppedWindow {
                    content: WindowContent::Terminal,
                });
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
            CONV_EXPORT => {
                if let Some(session_id) = self.active_session.clone() {
                    effects.push(Effect::ExportConversation { session_id });
                }
            }
            CONV_HANDOFF => {
                // 目标在渲染时已经回落到第一个 Agent；这里再算一次，保证「按钮上
                // 显示谁就交给谁」。
                if let (Some(session_id), Some(target)) =
                    (self.active_session.clone(), self.handoff_target())
                {
                    effects.push(Effect::HandoffSession {
                        session_id,
                        target_agent: target,
                    });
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
            COMPOSER_STEER => {
                let text = self.composer.draft.trim().to_string();
                if let Some(session_id) = self.active_session.clone() {
                    if !text.is_empty() {
                        effects.push(Effect::Steer { session_id, text });
                    }
                }
            }
            TERMINAL_NEW => effects.push(Effect::NewTerminal),
            TERMINAL_CLOSE => {
                if let Some(pane_id) = self.active_terminal.clone() {
                    self.remove_terminal(&pane_id);
                    effects.push(Effect::CloseTerminal { pane_id });
                }
            }
            TERMINAL_CLEAR => {
                // 清的是「用户正在看的那个 pane」：活动 id 失效时界面会回落到
                // 第一个 pane，清屏必须跟着回落，否则清掉的是别处的屏幕。
                if let Some(pane) = self.active_pane() {
                    effects.push(Effect::ClearTerminal {
                        pane_id: pane.pane_id.clone(),
                    });
                }
            }
            BOARD_REFRESH => effects.push(Effect::Refresh {
                what: "board".to_string(),
            }),
            BOARD_TODO_OPEN => {
                if self.begin_modal() {
                    self.todo_workspace = self.active_workspace.clone().unwrap_or_default();
                    self.board_todo_open = true;
                }
            }
            BOARD_TODO_CANCEL_MODAL => self.board_todo_open = false,
            FILE_OP_CANCEL => self.file_op = None,
            FILE_OP_OK => {
                if let Some(draft) = self.file_op.take() {
                    let path = draft.path.trim().to_string();
                    let target = draft.target.trim().to_string();
                    if !path.is_empty() {
                        let effect = match draft.kind {
                            FileOpKind::NewFile => Some(Effect::CreateFileEntry {
                                root: String::new(),
                                path,
                            }),
                            FileOpKind::NewDir => Some(Effect::CreateDirEntry {
                                root: String::new(),
                                path,
                            }),
                            FileOpKind::Rename if !target.is_empty() => Some(Effect::RenameEntry {
                                root: String::new(),
                                from: path,
                                to: target,
                            }),
                            FileOpKind::Move if !target.is_empty() => Some(Effect::MoveEntry {
                                root: String::new(),
                                from: path,
                                dest_dir: target,
                            }),
                            _ => None,
                        };
                        if let Some(effect) = effect {
                            effects.push(effect);
                        }
                    }
                }
            }
            BOARD_TODO_CREATE => {
                let title = self.todo_title.trim().to_string();
                let workspace_id = if self.todo_workspace.trim().is_empty() {
                    self.active_workspace.clone().unwrap_or_default()
                } else {
                    self.todo_workspace.trim().to_string()
                };
                if !title.is_empty() && !workspace_id.is_empty() {
                    effects.push(Effect::CreateTodo {
                        workspace_id,
                        title,
                        prompt: self.todo_prompt.clone(),
                        agent_id: self.todo_agent.clone(),
                        priority: self.todo_priority.trim().parse::<u8>().unwrap_or(1).min(2),
                    });
                    self.todo_title.clear();
                    self.todo_prompt.clear();
                    self.board_todo_open = false;
                }
            }
            REPO_REFRESH => {
                if let Some(connection_id) = self.repo_connection.clone() {
                    effects.push(Effect::RefreshRepo { connection_id });
                }
                // 分支与最近提交也一起刷：用户点「刷新」期待的是整块 Git 信息。
                effects.push(Effect::Refresh {
                    what: "git".to_string(),
                });
            }
            REPO_NEW_ISSUE => {
                if self.repo_connection.is_some() && self.begin_modal() {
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
                // 合并是不可逆的：先弹确认，用户在弹窗里选完合并方式再真正提交。
                if self.repo_connection.is_some()
                    && self.pull_select.is_some()
                    && self.begin_modal()
                {
                    self.merge_open = true;
                }
            }
            REPO_MERGE_CONFIRM => {
                if let (Some(connection_id), Some(number)) =
                    (self.repo_connection.clone(), self.pull_select)
                {
                    effects.push(Effect::MergePullRequest {
                        connection_id,
                        number,
                        method: self.merge_method.clone(),
                    });
                    self.merge_open = false;
                }
            }
            REPO_MERGE_CANCEL => self.merge_open = false,
            REPO_BRANCH_CREATE => {
                let name = self.branch_name.trim().to_string();
                if !name.is_empty() {
                    effects.push(Effect::CreateBranch { name });
                    self.branch_name.clear();
                }
            }
            REPO_BRANCH_CHECKOUT => {
                if !self.branch_selected.is_empty() && self.branch_selected != self.branch_current {
                    effects.push(Effect::CheckoutBranch {
                        name: self.branch_selected.clone(),
                    });
                }
            }
            REPO_BRANCH_DELETE => {
                if !self.branch_selected.is_empty() && self.branch_selected != self.branch_current {
                    // 删除分支不可逆：先弹二次确认，确认后才发 DeleteBranch。
                    if !self.begin_modal() {
                        return;
                    }
                    self.confirm_delete = Some(DeleteConfirm {
                        label: self.branch_selected.clone(),
                        target: DeleteTarget::Branch(self.branch_selected.clone()),
                    });
                }
            }
            CONFIRM_DELETE_OK => {
                if let Some(confirm) = self.confirm_delete.take() {
                    match confirm.target {
                        DeleteTarget::Branch(name) => effects.push(Effect::DeleteBranch { name }),
                        DeleteTarget::Worktree(path) => {
                            effects.push(Effect::RemoveWorktree { path })
                        }
                        DeleteTarget::GitFile(path) => {
                            effects.push(Effect::GitDiscardFile { path })
                        }
                        DeleteTarget::Message {
                            session_id,
                            message_id,
                        } => effects.push(Effect::DeleteMessage {
                            session_id,
                            message_id,
                        }),
                        DeleteTarget::File(path) => effects.push(Effect::DeleteEntry {
                            root: String::new(),
                            path,
                        }),
                        DeleteTarget::Todo(id) => effects.push(Effect::DiscardTodo { id }),
                    }
                }
            }
            CONFIRM_DELETE_CANCEL => self.confirm_delete = None,
            AUTOMATION_HISTORY_CLOSE => self.automation_history_open = None,
            SYNC_RESTORE_OPEN => {
                if !self.restore_path.trim().is_empty() && self.begin_modal() {
                    self.restore_confirm = true;
                }
            }
            RESTORE_CONFIRM => {
                let path = self.restore_path.trim().to_string();
                if !path.is_empty() {
                    effects.push(Effect::RestoreBackup { path });
                    self.restore_confirm = false;
                }
            }
            RESTORE_CANCEL => self.restore_confirm = false,
            CUSTOM_AGENT_CREATE => {
                let name = self.custom_agent_name.trim().to_string();
                let command = self.custom_agent_command.trim().to_string();
                if !name.is_empty() && !command.is_empty() {
                    effects.push(Effect::CreateCustomAgent {
                        name,
                        command,
                        args: self.custom_agent_args.trim().to_string(),
                        env: self.custom_agent_env.trim().to_string(),
                    });
                    self.custom_agent_name.clear();
                    self.custom_agent_command.clear();
                    self.custom_agent_args.clear();
                    self.custom_agent_env.clear();
                }
            }
            OFFICE_PICK => {
                effects.push(Effect::PickPath {
                    mode: "file".to_string(),
                    title: "选择 Office / PDF / 图片".to_string(),
                    purpose: "office".to_string(),
                });
            }
            OFFICE_NEW => {
                if !self.begin_modal() {
                    return;
                }
                self.office_new = OfficeNewDraft {
                    open: true,
                    // 默认路径落在当前预览文件的同目录，省得用户手敲绝对路径。
                    path: self
                        .office
                        .as_ref()
                        .and_then(|preview| {
                            std::path::Path::new(&preview.path).parent().map(|parent| {
                                parent.join("新建文档.docx").to_string_lossy().into_owned()
                            })
                        })
                        .unwrap_or_default(),
                    kind: "docx".to_string(),
                    title: String::new(),
                    body: String::new(),
                };
            }
            OFFICE_NEW_CREATE => {
                let draft = self.office_new.clone();
                let extension = std::path::Path::new(draft.path.trim())
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let has_content = !draft.title.trim().is_empty() || !draft.body.trim().is_empty();
                if !draft.path.trim().is_empty() && extension == draft.kind && has_content {
                    effects.push(Effect::CreateOfficeDocument {
                        path: draft.path.trim().to_string(),
                        kind: draft.kind.clone(),
                        title: draft.title.clone(),
                        body: draft.body.clone(),
                    });
                    self.office_new = OfficeNewDraft::default();
                }
            }
            OFFICE_NEW_CANCEL => self.office_new = OfficeNewDraft::default(),
            OFFICE_EDIT_APPLY => {
                let path = self
                    .office
                    .as_ref()
                    .map(|preview| preview.path.clone())
                    .unwrap_or_default();
                let kind = std::path::Path::new(&path)
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let body = self.office_edit_body.trim().to_string();
                if !path.trim().is_empty() && !body.is_empty() {
                    effects.push(Effect::EditOfficeDocument {
                        path,
                        kind,
                        mode: self.office_edit_mode.clone(),
                        body,
                    });
                    self.office_edit_body.clear();
                }
            }
            OFFICE_OPEN_SYSTEM => {
                let path = self
                    .office
                    .as_ref()
                    .map(|preview| preview.path.clone())
                    .filter(|path| !path.trim().is_empty())
                    .or_else(|| Some(self.office_path.trim().to_string()))
                    .filter(|path| !path.is_empty());
                if let Some(path) = path {
                    effects.push(Effect::OpenWithSystem { path });
                }
            }
            CONV_DELEGATION_STEER_SEND => {
                // 对话页的委托条与委托页共用同一份草稿（按 task_id 存），
                // 因此这里只要找到「当前活动的那一条」就能取到文本。
                if let Some(delegation) = self.active_delegation().cloned() {
                    let text = self
                        .delegation_steer
                        .get(&delegation.task_id)
                        .map(|text| text.trim().to_string())
                        .unwrap_or_default();
                    if !text.is_empty() {
                        effects.push(Effect::SteerDelegation {
                            task_id: delegation.task_id.clone(),
                            text,
                        });
                    }
                }
            }
            CONV_DELEGATION_CANCEL => {
                if let Some(delegation) = self.active_delegation().cloned() {
                    effects.push(Effect::CancelDelegation {
                        task_id: delegation.task_id.clone(),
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
            SETTINGS_CLOSE => {
                self.settings_open = false;
                effects.push(Effect::CloseSettings);
            }
            id if id.starts_with(SETTINGS_SAVE_PREFIX) => {
                if let Some(key) = id.strip_prefix(SETTINGS_SAVE_PREFIX) {
                    if let Some(value) = self.draft.get(key).cloned() {
                        effects.push(Effect::SaveSetting {
                            key: key.to_string(),
                            value,
                        });
                    }
                }
            }
            APPROVAL_REJECT | CONV_APPROVAL_REJECT => {
                // 模态被关闭 / 用户点「拒绝」都走这里：清掉本地待审批状态，
                // 让 daemon 把拒绝回传给 Agent。
                if let Some(approval) = self.approval.take() {
                    effects.push(Effect::RejectPermission {
                        session_id: approval.session_id,
                        request_id: approval.request_id,
                    });
                }
                self.advance_approval();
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
                // 只读文件（大文件 / 非 UTF-8）一律不发保存意图：宿主理论上
                // 点不到禁用按钮，但过期帧 / 脚本事件仍可能把点击送进来。
                if let Some(file) = &self.open_file {
                    if !file.is_read_only() {
                        effects.push(Effect::SaveFile {
                            path: file.path.clone(),
                            content: file.content.clone(),
                        });
                    }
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
            GIT_STAGE_ALL => effects.push(Effect::GitStageAll),
            GIT_UNSTAGE_ALL => effects.push(Effect::GitUnstageAll),
            id if id.starts_with(GIT_FILE_OPEN_PREFIX) => {
                let index = parse_index(id.trim_start_matches(GIT_FILE_OPEN_PREFIX));
                let staged_len = self.git_status.staged.len();
                let path = if index < staged_len {
                    self.git_status.staged.get(index)
                } else {
                    self.git_status.unstaged.get(index - staged_len)
                }
                .map(|file| file.path.clone());
                if let Some(path) = path {
                    self.file_selected = Some(path.clone());
                    self.file_loading = true;
                    effects.push(Effect::GitDiff { path: path.clone() });
                    effects.push(Effect::OpenFile { path });
                }
            }
            id if id.starts_with(GIT_FILE_STAGE_PREFIX) => {
                let index = parse_index(id.trim_start_matches(GIT_FILE_STAGE_PREFIX));
                if let Some(file) = self.git_status.unstaged.get(index) {
                    effects.push(Effect::GitStageFile {
                        path: file.path.clone(),
                    });
                }
            }
            id if id.starts_with(GIT_FILE_UNSTAGE_PREFIX) => {
                let index = parse_index(id.trim_start_matches(GIT_FILE_UNSTAGE_PREFIX));
                if let Some(file) = self.git_status.staged.get(index) {
                    effects.push(Effect::GitUnstageFile {
                        path: file.path.clone(),
                    });
                }
            }
            id if id.starts_with(GIT_FILE_DISCARD_PREFIX) => {
                let index = parse_index(id.trim_start_matches(GIT_FILE_DISCARD_PREFIX));
                let path = self
                    .git_status
                    .unstaged
                    .get(index)
                    .map(|file| file.path.clone());
                if let Some(path) = path {
                    // 丢弃未暂存改动不可逆：先二次确认。
                    if !self.begin_modal() {
                        return;
                    }
                    self.confirm_delete = Some(DeleteConfirm {
                        label: path.clone(),
                        target: DeleteTarget::GitFile(path),
                    });
                }
            }
            id if id.starts_with(WORKTREE_OPEN_PREFIX) => {
                let index = parse_index(id.trim_start_matches(WORKTREE_OPEN_PREFIX));
                if let Some(worktree) = self.worktrees.get(index) {
                    effects.push(Effect::RevealInFileManager {
                        path: worktree.path.clone(),
                    });
                }
            }
            id if id.starts_with(WORKTREE_REMOVE_PREFIX) => {
                let index = parse_index(id.trim_start_matches(WORKTREE_REMOVE_PREFIX));
                let path = self
                    .worktrees
                    .get(index)
                    .map(|worktree| worktree.path.clone());
                if let Some(path) = path {
                    if !self.begin_modal() {
                        return;
                    }
                    self.confirm_delete = Some(DeleteConfirm {
                        label: path.clone(),
                        target: DeleteTarget::Worktree(path),
                    });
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
                if self.begin_modal() {
                    self.commit.open = true;
                }
            }
            OFFICE_PREVIEW => {
                let path = self.office_path.trim().to_string();
                if !path.is_empty() {
                    effects.push(Effect::PreviewOffice { path });
                }
            }
            OFFICE_REFRESH => {
                // 与按钮禁用条件同一套取值：预览里的路径优先，其次输入框。
                let path = self
                    .office
                    .as_ref()
                    .map(|preview| preview.path.clone())
                    .filter(|path| !path.trim().is_empty())
                    .unwrap_or_else(|| self.office_path.trim().to_string());
                if !path.trim().is_empty() {
                    effects.push(Effect::PreviewOffice { path });
                }
            }
            SIDEBAR_NEW_PROJECT => {
                if !self.begin_modal() {
                    return;
                }
                self.scaffold = ScaffoldDraft {
                    open: true,
                    template: scaffold::scaffold_template_options()
                        .first()
                        .map(|option| option.value.clone())
                        .unwrap_or_default(),
                    name: String::new(),
                    parent_dir: String::new(),
                    register_workspace: true,
                };
            }
            SIDEBAR_IMPORT_HISTORY => {
                if !self.begin_modal() {
                    return;
                }
                self.import = ImportDraft {
                    open: true,
                    agent: scaffold::IMPORT_ALL_AGENTS.to_owned(),
                };
            }
            SCAFFOLD_CONFIRM => {
                let template = self.scaffold.template.clone();
                let name = self.scaffold.name.trim().to_string();
                let parent_dir = self.scaffold.parent_dir.trim().to_string();
                let register_workspace = self.scaffold.register_workspace;
                let valid_template = scaffold::scaffold_template_options()
                    .iter()
                    .any(|option| option.value == template);
                if valid_template && !name.is_empty() && !parent_dir.is_empty() {
                    effects.push(Effect::ScaffoldProject {
                        template,
                        name,
                        parent_dir,
                        register_workspace,
                    });
                    self.scaffold = ScaffoldDraft::default();
                }
            }
            SCAFFOLD_CANCEL => self.scaffold = ScaffoldDraft::default(),
            HISTORY_CONFIRM => {
                let agent = self.import.agent.clone();
                let agent_id = if agent == scaffold::IMPORT_ALL_AGENTS {
                    None
                } else {
                    Some(agent)
                };
                effects.push(Effect::ImportHistory { agent_id });
                self.import = ImportDraft::default();
            }
            HISTORY_CANCEL => self.import = ImportDraft::default(),
            AUTOMATIONS_NEW => {
                if !self.begin_modal() {
                    return;
                }
                self.automation_modal = AutomationDraft {
                    open: true,
                    id: None,
                    name: String::new(),
                    cron: String::new(),
                    prompt: String::new(),
                    workspace_id: self.default_workspace_id(),
                    enabled: true,
                    catch_up_missed: false,
                };
            }
            AUTOMATIONS_CONFIRM => {
                let name = self.automation_modal.name.trim().to_string();
                let cron_expr = self.automation_modal.cron.trim().to_string();
                let workspace_ok = self
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.id == self.automation_modal.workspace_id);
                if !name.is_empty() && !cron_expr.is_empty() && workspace_ok {
                    let prompt = self.automation_modal.prompt.clone();
                    match self.automation_modal.id.clone() {
                        Some(id) => effects.push(Effect::AutomationUpdate {
                            id,
                            name,
                            cron_expr,
                            prompt,
                            enabled: self.automation_modal.enabled,
                            catch_up_missed: self.automation_modal.catch_up_missed,
                        }),
                        None => effects.push(Effect::AutomationCreate {
                            workspace_id: self.automation_modal.workspace_id.clone(),
                            name,
                            cron_expr,
                            prompt,
                            catch_up_missed: self.automation_modal.catch_up_missed,
                        }),
                    }
                    self.automation_modal = AutomationDraft::default();
                }
            }
            AUTOMATIONS_CANCEL => self.automation_modal = AutomationDraft::default(),
            REPO_CONNECT_SUBMIT => {
                let form = &self.repo_form;
                let ready = !form.base_url.trim().is_empty()
                    && !form.owner.trim().is_empty()
                    && !form.repo.trim().is_empty()
                    && !form.token_env.trim().is_empty();
                if ready {
                    effects.push(Effect::RepoConnectionCreate {
                        provider: form.provider.clone(),
                        base_url: form.base_url.trim().to_string(),
                        owner: form.owner.trim().to_string(),
                        repo: form.repo.trim().to_string(),
                        token_env: form.token_env.trim().to_string(),
                    });
                }
            }
            BROWSER_REFRESH | BROWSER_REDETECT => effects.push(Effect::BrowserRefresh),
            BROWSER_OPEN => {
                let url = self.browser_url.trim().to_string();
                if !url.is_empty() {
                    if self.browser_cua {
                        // Computer Use 开着时每一步都要人确认：先弹确认，批准后
                        // 由 daemon 执行；`action_id` 里带上目标地址，状态机不存密码
                        // 也不存浏览器句柄。
                        self.browser_confirm = Some(BrowserConfirmation {
                            action_id: format!(
                                "browser-open-url:{}",
                                crate::text::truncate_chars(&url, 160)
                            ),
                            description: format!("在可调试浏览器里打开 {url}"),
                        });
                    } else {
                        effects.push(Effect::BrowserOpenUrl { url });
                    }
                }
            }
            BROWSER_CONFIRM_APPROVE | BROWSER_CONFIRM_REJECT => {
                if let Some(confirm) = self.browser_confirm.take() {
                    effects.push(Effect::BrowserConfirmAction {
                        action_id: confirm.action_id,
                        approve: id == BROWSER_CONFIRM_APPROVE,
                    });
                }
            }
            BROWSER_DOM_RELOAD => {
                if let Some(tab_id) = self.active_browser_tab_id() {
                    // 换一棵树意味着旧的选中项可能已经不存在；先清掉，避免详情
                    // 面板指着一个看不见的节点。
                    self.browser_dom_selected = None;
                    effects.push(Effect::BrowserLoadDom { tab_id });
                }
            }
            BROWSER_DOM_COPY_SELECTOR => {
                if let Some(selector) = self
                    .selected_dom_node()
                    .map(|node| node.css_selector.clone())
                    .filter(|selector| !selector.trim().is_empty())
                {
                    effects.push(Effect::BrowserCopySelector { selector });
                }
            }
            BROWSER_CONSOLE_REFRESH => effects.push(Effect::BrowserRefreshConsole),
            BROWSER_CONSOLE_CLEAR => {
                // 清空是「把插件侧的记录扔掉」，浏览器自己的 console 不受影响。
                // 本地先清一次，daemon 的 `BrowserConsole` 回执再确认一遍。
                self.browser_console.clear();
                effects.push(Effect::BrowserClearConsole);
            }
            BROWSER_SHOT_CAPTURE => {
                if let Some(tab_id) = self.active_browser_tab_id() {
                    effects.push(Effect::BrowserCaptureScreenshot { tab_id });
                }
            }
            BROWSER_SHOT_OPEN => {
                if let Some(path) = self.browser_shot_selected.clone() {
                    effects.push(Effect::BrowserOpenScreenshot { path });
                }
            }
            BROWSER_CUA_SUBMIT => {
                if self.browser_cua {
                    match self.browser_cua_action.as_str() {
                        "type" => {
                            let text = self.browser_cua_text.clone();
                            if !text.trim().is_empty() {
                                effects.push(Effect::BrowserCuaType { text });
                            }
                        }
                        "key" => {
                            let key = self.browser_cua_key.trim().to_string();
                            if !key.is_empty() {
                                effects.push(Effect::BrowserCuaKey { key });
                            }
                        }
                        "click" => {
                            if let (Ok(x), Ok(y)) = (
                                self.browser_cua_x.trim().parse::<i32>(),
                                self.browser_cua_y.trim().parse::<i32>(),
                            ) {
                                effects.push(Effect::BrowserCuaClick { x, y });
                            }
                        }
                        "scroll" => {
                            if let Ok(dy) = self.browser_cua_dy.trim().parse::<i32>() {
                                effects.push(Effect::BrowserCuaScroll { dy });
                            }
                        }
                        _ => {}
                    }
                }
            }
            MCP_REGISTRY_SEARCH => {
                let query = self.mcp_registry_query.trim().to_string();
                if !query.is_empty() {
                    // 第一页是「换一个搜索」：清掉上一批结果与游标，避免用户
                    // 在旧结果上点「下一页」却拿到新关键字的第二页。
                    self.mcp_registry_items.clear();
                    self.mcp_registry_cursor = None;
                    self.mcp_registry_append = false;
                    effects.push(Effect::McpSearch {
                        query,
                        cursor: None,
                    });
                }
            }
            MCP_REGISTRY_NEXT => {
                if let Some(cursor) = self.mcp_registry_cursor.clone() {
                    let query = self.mcp_registry_query.trim().to_string();
                    if !query.is_empty() {
                        self.mcp_registry_append = true;
                        effects.push(Effect::McpSearch {
                            query,
                            cursor: Some(cursor),
                        });
                    }
                }
            }
            MCP_INSTALL_CONFIRM => {
                if let Some(preview) = self.mcp_install_preview.take() {
                    effects.push(Effect::McpInstallConfirm {
                        server_key: preview.server_key,
                        name: preview.name,
                    });
                }
            }
            MCP_INSTALL_CANCEL => self.mcp_install_preview = None,
            MCP_BACKUP_REFRESH => effects.push(Effect::McpRefreshBackups),
            MCP_BACKUP_ROLLBACK => {
                if self.begin_modal() {
                    self.mcp_rollback_confirm = true;
                }
            }
            MCP_ROLLBACK_CONFIRM => {
                if self.mcp_rollback_confirm {
                    self.mcp_rollback_confirm = false;
                    effects.push(Effect::McpRollbackLatest);
                }
            }
            MCP_ROLLBACK_CANCEL => self.mcp_rollback_confirm = false,
            DELEGATIONS_NEW => {
                if !self.begin_modal() {
                    return;
                }
                self.delegation_modal = DelegationDraft {
                    open: true,
                    agent: self
                        .agents
                        .first()
                        .map(|option| option.value.clone())
                        .unwrap_or_default(),
                    workspace_id: self.default_workspace_id(),
                    prompt: String::new(),
                };
            }
            DELEGATION_CONFIRM => {
                let prompt = self.delegation_modal.prompt.trim().to_string();
                let agent_ok = self
                    .agents
                    .iter()
                    .any(|option| option.value == self.delegation_modal.agent);
                let workspace_ok = self
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.id == self.delegation_modal.workspace_id);
                if !prompt.is_empty() && agent_ok && workspace_ok {
                    effects.push(Effect::DelegateTask {
                        prompt,
                        agent_id: self.delegation_modal.agent.clone(),
                        workspace_id: self.delegation_modal.workspace_id.clone(),
                    });
                    self.delegation_modal = DelegationDraft::default();
                }
            }
            DELEGATION_MODAL_CANCEL => self.delegation_modal = DelegationDraft::default(),
            TOKENS_PREV => {
                if self.token_query.page > 1 {
                    self.token_query.page -= 1;
                    effects.push(Effect::LoadTokens {
                        query: self.token_query.clone(),
                    });
                }
            }
            TOKENS_NEXT => {
                let total_pages = self.tokens.page.total_pages.max(1);
                if self.token_query.page < total_pages {
                    self.token_query.page += 1;
                    effects.push(Effect::LoadTokens {
                        query: self.token_query.clone(),
                    });
                }
            }
            CONV_LOAD_EARLIER => {
                if let Some(session_id) = self.active_session.clone() {
                    if self.active_session_has_more() {
                        effects.push(Effect::LoadEarlierMessages { session_id });
                    }
                }
            }
            _ => self.on_prefixed_button(id, effects),
        }
    }

    /// 前缀型按钮：列表行内的「运行 / 合并 / 取消 / 卸载」等。
    fn on_prefixed_button(&mut self, id: &str, effects: &mut Vec<Effect>) {
        // 仓库页与右抽屉各有一份 PR 行：两处前缀不同（同屏不撞 id），
        // 但回传的都是同一个意图。
        if let Some(rest) = id
            .strip_prefix(REPO_PULL_FILES_PREFIX)
            .or_else(|| id.strip_prefix(RIGHT_PULL_FILES_PREFIX))
        {
            if let Ok(number) = rest.parse::<u64>() {
                self.open_pr_files(number, effects);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(MCP_REGISTRY_INSTALL_PREFIX) {
            let index = parse_index(rest);
            // 不可安装的条目按钮本身是禁用的；这里再挡一次过期事件，别让
            // 一个「注册表里只读」的 Server 走到写配置那一步。
            if let Some(item) = self.mcp_registry_items.get(index) {
                if item.installable {
                    effects.push(Effect::McpInstallPreview {
                        server_key: item.server_key.clone(),
                    });
                }
            }
            return;
        }
        if let Some(rest) = id
            .strip_prefix(APPROVAL_OPTION_PREFIX)
            .or_else(|| id.strip_prefix(CONV_APPROVAL_OPTION_PREFIX))
        {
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
                self.advance_approval();
                effects.push(effect);
            }
            return;
        }
        if let Some((session_id, message_id, index)) = self.tool_node_target(id) {
            let path = self
                .messages
                .get(&session_id)
                .and_then(|messages| messages.iter().find(|message| message.id == message_id))
                .and_then(|message| message.tool_calls.get(index))
                .and_then(|call| call.diff_path.clone());
            if let Some(path) = path {
                effects.push(Effect::OpenFileTab { path });
            }
            return;
        }
        if id.starts_with(MSG_COPY_PREFIX) {
            if let Some((session_id, message_id)) =
                self.message_for_action_node(id, MSG_COPY_PREFIX)
            {
                if let Some(message) = self.message_vm(&session_id, &message_id) {
                    effects.push(Effect::CopyToClipboard {
                        text: message.content.clone(),
                    });
                }
            }
            return;
        }
        if id.starts_with(MSG_QUOTE_PREFIX) {
            if let Some((session_id, message_id)) =
                self.message_for_action_node(id, MSG_QUOTE_PREFIX)
            {
                if let Some(message) = self.message_vm(&session_id, &message_id) {
                    let quoted = message
                        .content
                        .lines()
                        .map(|line| format!("> {line}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !self.composer.draft.is_empty() {
                        self.composer.draft.push_str("\n\n");
                    }
                    self.composer.draft.push_str(&quoted);
                    self.composer.draft.push('\n');
                }
            }
            return;
        }
        if id.starts_with(MSG_RETRY_PREFIX) || id.starts_with(MSG_EDIT_PREFIX) {
            let prefix = if id.starts_with(MSG_RETRY_PREFIX) {
                MSG_RETRY_PREFIX
            } else {
                MSG_EDIT_PREFIX
            };
            if let Some((session_id, message_id)) = self.message_for_action_node(id, prefix) {
                if let Some(message) = self.message_vm(&session_id, &message_id) {
                    let text = message.content.clone();
                    let is_user = message.role == MessageRole::User;
                    if is_user && prefix == MSG_RETRY_PREFIX {
                        effects.push(Effect::SendPrompt {
                            session_id: session_id.clone(),
                            text: text.clone(),
                            attachments: Vec::new(),
                            model: self.composer.model.clone(),
                            reasoning: self.composer.reasoning.clone(),
                            mode: self.composer.mode.clone(),
                        });
                    } else if is_user {
                        self.composer.draft = text;
                    }
                }
            }
            return;
        }
        if id.starts_with(MSG_DELETE_PREFIX) {
            if let Some((session_id, message_id)) =
                self.message_for_action_node(id, MSG_DELETE_PREFIX)
            {
                if let Some(message) = self.message_vm(&session_id, &message_id) {
                    let label = crate::text::truncate_chars(&message.content, 40);
                    if self.begin_modal() {
                        self.confirm_delete = Some(DeleteConfirm {
                            target: DeleteTarget::Message {
                                session_id: session_id.clone(),
                                message_id: message_id.clone(),
                            },
                            label: if label.is_empty() {
                                "这条消息".to_string()
                            } else {
                                label
                            },
                        });
                    }
                }
            }
            return;
        }
        if id == CONV_BACK_TO_PARENT {
            if let Some(parent) = self
                .active_session
                .as_ref()
                .and_then(|id| self.sessions.iter().find(|session| &session.id == id))
                .and_then(|session| session.parent_id.clone())
            {
                self.jump_to_session(&parent, effects);
            }
            return;
        }
        if id.starts_with(CONV_DELEGATION_CARD_OPEN_PREFIX)
            || id.starts_with(DELEGATION_OPEN_PREFIX)
        {
            let prefix = if id.starts_with(CONV_DELEGATION_CARD_OPEN_PREFIX) {
                CONV_DELEGATION_CARD_OPEN_PREFIX
            } else {
                DELEGATION_OPEN_PREFIX
            };
            let child = self
                .delegations
                .iter()
                .find(|delegation| task_scoped(prefix, &delegation.task_id) == id)
                .and_then(|delegation| self.delegation_child_session_id(delegation));
            if let Some(child) = child {
                self.jump_to_session(&child, effects);
            }
            return;
        }
        if id.starts_with(MSG_FORK_PREFIX) {
            if let Some((session_id, message_id)) = self.message_for_fork_node(id) {
                // 系统提示与工具结果不渲染分叉按钮，但它们的 id 仍在映射表里
                // （映射按消息注册，不按是否渲染）。这里再按角色挡一次，过期
                // 事件不能在一个没有上下文的节点上开新会话。
                let forkable = self
                    .messages
                    .get(&session_id)
                    .and_then(|messages| messages.iter().find(|message| message.id == message_id))
                    .map(|message| {
                        matches!(message.role, MessageRole::User | MessageRole::Assistant)
                    })
                    .unwrap_or(false);
                if forkable {
                    effects.push(Effect::ForkSessionAt {
                        session_id,
                        message_id,
                    });
                }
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
        // 「关闭标签」的前缀比「标签」长，必须先匹配，否则 `file-tab-close-0`
        // 会被当成编号 `close-0` 的普通标签，解析失败后静默丢掉。
        if let Some(rest) = id.strip_prefix(FILE_TAB_CLOSE_PREFIX) {
            let index = parse_index(rest);
            if let Some(tab) = self.file_tabs.get(index).cloned() {
                self.close_file_tab(&tab.path, effects);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(FILE_TAB_PREFIX) {
            let index = parse_index(rest);
            if let Some(tab) = self.file_tabs.get(index).cloned() {
                self.active_file_tab = Some(tab.path.clone());
                effects.push(Effect::ActivateFileTab { path: tab.path });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_DISCARD_PREFIX) {
            if let Some(todo_id) = self.todo_id_at(rest) {
                if self.begin_modal() {
                    let label = self
                        .todos
                        .iter()
                        .find(|todo| todo.id == todo_id)
                        .map(|todo| format!("丢弃「{}」的改动", todo.title))
                        .unwrap_or_else(|| format!("丢弃待办 {todo_id} 的改动"));
                    self.confirm_delete = Some(DeleteConfirm {
                        label,
                        target: DeleteTarget::Todo(todo_id),
                    });
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(AUTOMATION_TOGGLE_BTN_PREFIX) {
            if let Some(automation) = self.automations.get(parse_index(rest)) {
                effects.push(Effect::ToggleAutomation {
                    id: automation.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(DELEGATION_JUMP_PARENT_PREFIX) {
            if let Some(delegation) = self.delegations.get(parse_index(rest)) {
                if let Some(parent) = delegation.parent_session_id.clone() {
                    self.center_tab = CenterTab::Conversation;
                    self.center_active_dynamic = None;
                    effects.push(Effect::SelectSession { id: parent });
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(DELEGATION_JUMP_CHILD_PREFIX) {
            if let Some(delegation) = self.delegations.get(parse_index(rest)) {
                if let Some(child) = delegation.session_id.clone() {
                    self.center_tab = CenterTab::Conversation;
                    self.center_active_dynamic = None;
                    effects.push(Effect::SelectSession { id: child });
                }
            }
            return;
        }
        if let Some(rest) = id
            .strip_prefix(AUTOMATIONS_HISTORY_PREFIX)
            .or_else(|| id.strip_prefix(AUTOMATION_DETAIL_HISTORY_PREFIX))
        {
            let index = parse_index(rest);
            if index < self.automations.len() {
                if !self.begin_modal() {
                    return;
                }
                let id = self.automations[index].id.clone();
                self.automation_history_open = Some(id.clone());
                effects.push(Effect::RefreshAutomationHistory { id });
            }
            return;
        }
        // 两个安装前缀的下标指向**两个不同的数组**（`custom_agents` 与 `agents`
        // 下拉），所以必须分开解析，不能合成一条。
        if let Some(rest) = id.strip_prefix(CUSTOM_AGENT_INSTALL_PREFIX) {
            let index = parse_index(rest);
            let target = self
                .custom_agents
                .get(index)
                .filter(|agent| agent.builtin)
                .map(|agent| {
                    (
                        agent.id.clone(),
                        self.agent_install_state(Some(agent), &agent.id).installed,
                    )
                });
            if let Some((agent_id, installed)) = target {
                self.installing_agents.insert(agent_id.clone());
                effects.push(if installed {
                    Effect::UpgradeAgent { agent_id }
                } else {
                    Effect::InstallAgent { agent_id }
                });
                // 按钮要立刻变成 loading：这一帧没有对应补丁，交给整树重发。
                self.full_render_required.set(true);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(AGENT_PRESET_INSTALL_PREFIX) {
            let index = parse_index(rest);
            let target = self.agents.get(index).map(|option| {
                (
                    option.value.clone(),
                    self.agent_install_state(None, &option.value).installed,
                )
            });
            if let Some((agent_id, installed)) = target {
                self.installing_agents.insert(agent_id.clone());
                effects.push(if installed {
                    Effect::UpgradeAgent { agent_id }
                } else {
                    Effect::InstallAgent { agent_id }
                });
                self.full_render_required.set(true);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(CUSTOM_AGENT_TEST_PREFIX) {
            if let Some(agent) = self.custom_agents.get(parse_index(rest)) {
                effects.push(Effect::TestCustomAgent {
                    id: agent.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(CUSTOM_AGENT_REMOVE_PREFIX) {
            let index = parse_index(rest);
            if let Some(agent) = self.custom_agents.get(index) {
                // 内置预设不能删：按钮本身是禁用的，这里再挡一次过期事件。
                if !agent.builtin {
                    effects.push(Effect::RemoveCustomAgent {
                        id: agent.id.clone(),
                    });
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
            let index = parse_index(rest);
            // 按钮在 `can_merge == false` 时是禁用的；这里再挡一次，过期事件
            // 不能绕过「还没审查就不能合并」这条规则。
            let mergeable = self
                .todos
                .get(index)
                .map(|todo| todo.can_merge)
                .unwrap_or(false);
            if mergeable {
                if let Some(todo_id) = self.todo_id_at(rest) {
                    effects.push(Effect::MergeTodo { id: todo_id });
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_CANCEL_PREFIX) {
            if let Some(todo_id) = self.todo_id_at(rest) {
                effects.push(Effect::CancelTodo { id: todo_id });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_PAUSE_PREFIX) {
            // 已暂停的不再发暂停：过期事件不能把状态再翻一遍。
            let paused = self.todos.get(parse_index(rest)).map(|todo| todo.paused);
            if paused == Some(false) {
                if let Some(todo_id) = self.todo_id_at(rest) {
                    effects.push(Effect::PauseTodo { id: todo_id });
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(BOARD_TODO_RESUME_PREFIX) {
            let paused = self.todos.get(parse_index(rest)).map(|todo| todo.paused);
            if paused == Some(true) {
                if let Some(todo_id) = self.todo_id_at(rest) {
                    effects.push(Effect::ResumeTodo { id: todo_id });
                }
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
                // Worktree 里可能有未提交改动：点一下就直接删是数据丢失路径。
                if !self.begin_modal() {
                    return;
                }
                self.confirm_delete = Some(DeleteConfirm {
                    label: path.clone(),
                    target: DeleteTarget::Worktree(path),
                });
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
            return;
        }
        if let Some(rest) = id
            .strip_prefix(AUTOMATIONS_RUN_PREFIX)
            .or_else(|| id.strip_prefix(AUTOMATION_DETAIL_RUN_PREFIX))
        {
            // 运行中的按钮是禁用的；这里再挡一次，过期事件不能让同一条自动化
            // 并行跑两遍。
            if let Some(automation) = self
                .automations
                .get(parse_index(rest))
                .filter(|automation| !automation.running)
            {
                effects.push(Effect::AutomationRunNow {
                    id: automation.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id
            .strip_prefix(AUTOMATIONS_EDIT_PREFIX)
            .or_else(|| id.strip_prefix(AUTOMATION_DETAIL_EDIT_PREFIX))
        {
            let index = parse_index(rest);
            if index < self.automations.len() {
                // 名称 / Cron / 启用 / 提示词都回填；工作区不在 VM 里（自动化建好
                // 就绑定了工作区），用当前工作区兜底，用户不动它就不会改。
                if !self.begin_modal() {
                    return;
                }
                let automation = self.automations[index].clone();
                self.automation_modal = AutomationDraft {
                    open: true,
                    id: Some(automation.id.clone()),
                    name: automation.name.clone(),
                    cron: automation.cron.clone(),
                    prompt: automation.prompt.clone().unwrap_or_default(),
                    workspace_id: self.default_workspace_id(),
                    enabled: automation.enabled,
                    catch_up_missed: automation.catch_up_missed,
                };
            }
            return;
        }
        if let Some(rest) = id
            .strip_prefix(AUTOMATIONS_DELETE_PREFIX)
            .or_else(|| id.strip_prefix(AUTOMATION_DETAIL_DELETE_PREFIX))
        {
            if let Some(automation) = self.automations.get(parse_index(rest)) {
                effects.push(Effect::AutomationDelete {
                    id: automation.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(REPO_TEST_PREFIX) {
            if let Some(connection) = self.repo_connections.get(parse_index(rest)) {
                effects.push(Effect::RepoConnectionTest {
                    id: connection.id.clone(),
                });
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(REPO_DELETE_PREFIX) {
            if let Some(connection) = self.repo_connections.get(parse_index(rest)) {
                effects.push(Effect::RepoConnectionDelete {
                    id: connection.id.clone(),
                });
            }
            return;
        }
        // 对话流里的委托卡按 task_id 寻址（委托页的卡片按下标寻址）。
        if let Some(task_id) = id.strip_prefix(CONV_DELEGATION_CARD_STEER_SEND_PREFIX) {
            let text = self
                .delegation_steer
                .get(task_id)
                .map(|text| text.trim().to_string())
                .unwrap_or_default();
            if !text.is_empty() {
                effects.push(Effect::SteerDelegation {
                    task_id: task_id.to_string(),
                    text,
                });
            }
            return;
        }
        if let Some(task_id) = id.strip_prefix(CONV_DELEGATION_CARD_CANCEL_PREFIX) {
            effects.push(Effect::CancelDelegation {
                task_id: task_id.to_string(),
            });
            return;
        }
        // 先匹配「发送引导」（它比输入框前缀更长），否则 `steer-send-0` 会被
        // 当成 `steer-` 的后续段落，解析失败后静默丢掉。
        if let Some(rest) = id.strip_prefix(DELEGATION_STEER_SEND_PREFIX) {
            let index = parse_index(rest);
            if let Some(delegation) = self.delegations.get(index) {
                let text = self
                    .delegation_steer
                    .get(&delegation.task_id)
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default();
                if !text.is_empty() {
                    effects.push(Effect::SteerDelegation {
                        task_id: delegation.task_id.clone(),
                        text,
                    });
                }
            }
            return;
        }
        if let Some(rest) = id.strip_prefix(DELEGATION_CANCEL_PREFIX) {
            if let Some(delegation) = self.delegations.get(parse_index(rest)) {
                effects.push(Effect::CancelDelegation {
                    task_id: delegation.task_id.clone(),
                });
            }
        }
    }

    fn on_box(&mut self, id: &str, effects: &mut Vec<Effect>) {
        if let Some(rest) = id.strip_prefix(SIDEBAR_TAG_PREFIX) {
            let tags = self.all_tags();
            if let Some(tag) = tags.get(parse_index(rest)) {
                if !self.tag_selected.remove(tag) {
                    self.tag_selected.insert(tag.clone());
                }
            }
            return;
        }
        // 自动化页左列表：选中即拉这条的执行历史。
        if let Some(rest) = id.strip_prefix(AUTOMATION_SELECT_PREFIX) {
            if let Some(automation) = self.automations.get(parse_index(rest)) {
                let id = automation.id.clone();
                self.automation_selected = Some(id.clone());
                effects.push(Effect::RefreshAutomationHistory { id });
            }
        }
    }

    fn on_tab(&mut self, id: &str, tab_id: &str, effects: &mut Vec<Effect>) {
        match id {
            CENTER_TABS => {
                if let Some(tab) = CenterTab::from_id(tab_id) {
                    self.center_tab = tab;
                    self.center_active_dynamic = None;
                    // 每页有自己的默认收展；用户在某页的手动切换不带去下一页。
                    self.right_visible = None;
                    return;
                }
                if let Some(dynamic) = self
                    .center_dynamic
                    .iter()
                    .find(|dynamic| dynamic.id() == tab_id)
                    .cloned()
                {
                    self.center_active_dynamic = Some(tab_id.to_string());
                    match &dynamic.kind {
                        CenterDynamicKind::Session(session_id) => {
                            self.active_session = Some(session_id.clone());
                            self.messages_loading = true;
                            effects.push(Effect::SelectSession {
                                id: session_id.clone(),
                            });
                        }
                        CenterDynamicKind::File(path) => {
                            self.active_file_tab = Some(path.clone());
                            self.file_loading = true;
                            effects.push(Effect::ActivateFileTab { path: path.clone() });
                        }
                    }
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
            BROWSER_TABS => {
                if let Some(tab) = BrowserSubTab::from_id(tab_id) {
                    self.browser_subtab = tab;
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
            return;
        }
        if id == CENTER_TABS
            && (tab_id.starts_with(CENTER_DYNAMIC_SESSION_PREFIX)
                || tab_id.starts_with(CENTER_DYNAMIC_FILE_PREFIX))
        {
            // 关闭的是「视图」，不是会话/文件本身：会话照常保留在侧栏，
            // 文件照常保留在右侧标签里。
            self.close_center_dynamic(tab_id);
            self.full_render_required.set(true);
        }
    }

    fn on_input(&mut self, id: &str, value: String, effects: &mut Vec<Effect>) {
        match id {
            SIDEBAR_SEARCH_INPUT => self.search = value,
            WORKSPACE_NAME => self.new_workspace.name = value,
            WORKSPACE_ROOT => self.new_workspace.root = value,
            CONV_TAG_INPUT => self.tag_input = value,
            BOARD_TODO_TITLE => self.todo_title = value,
            FILE_OP_PATH => {
                if let Some(draft) = self.file_op.as_mut() {
                    draft.path = value;
                }
            }
            FILE_OP_TARGET => {
                if let Some(draft) = self.file_op.as_mut() {
                    draft.target = value;
                }
            }
            SKILLS_NAME => self.skill_name = value,
            SYNC_BACKUP_PATH => self.backup_path = value,
            SYNC_RESTORE_PATH => self.restore_path = value,
            CUSTOM_AGENT_NAME => self.custom_agent_name = value,
            CUSTOM_AGENT_COMMAND => self.custom_agent_command = value,
            CUSTOM_AGENT_ARGS => self.custom_agent_args = value,
            CUSTOM_AGENT_ENV => self.custom_agent_env = value,
            REPO_BRANCH_INPUT => self.branch_name = value,
            REPO_FILTER_QUERY => {
                self.repo_filter_query = value;
                // 过滤条件一变，之前选中的编号可能被筛掉；不重算的话「转待办 /
                // 合并」会作用在一行已经看不见的记录上。
                self.sync_issue_select();
                self.sync_pull_select();
            }
            CONV_DELEGATION_STEER => {
                if let Some(task_id) = self.active_delegation().map(|item| item.task_id.clone()) {
                    self.delegation_steer.insert(task_id, value);
                }
            }
            ISSUE_TITLE => self.issue.title = value,
            RIGHT_FILE_FILTER => {
                self.file_filter = value;
                if self.file_filter.trim().is_empty() {
                    self.file_search_results = None;
                } else {
                    effects.push(Effect::SearchFiles {
                        query: self.file_filter.trim().to_string(),
                    });
                }
            }
            COMPOSER => self.composer.draft = value,
            AUTOMATIONS_NAME => self.automation_modal.name = value,
            AUTOMATIONS_CRON => self.automation_modal.cron = value,
            OFFICE_PATH => self.office_path = value,
            OFFICE_NEW_PATH => self.office_new.path = value,
            OFFICE_NEW_TITLE => self.office_new.title = value,
            OFFICE_NEW_BODY => self.office_new.body = value,
            OFFICE_EDIT_BODY => self.office_edit_body = value,
            BROWSER_URL => self.browser_url = value,
            BROWSER_CUA_TEXT => self.browser_cua_text = value,
            BROWSER_CUA_KEY => self.browser_cua_key = value,
            BROWSER_CUA_X => self.browser_cua_x = value,
            BROWSER_CUA_Y => self.browser_cua_y = value,
            BROWSER_CUA_DY => self.browser_cua_dy = value,
            MCP_REGISTRY_QUERY => self.mcp_registry_query = value,
            REPO_CONNECT_BASE_URL => self.repo_form.base_url = value,
            REPO_CONNECT_OWNER => self.repo_form.owner = value,
            REPO_CONNECT_REPO => self.repo_form.repo = value,
            REPO_CONNECT_TOKEN_ENV => self.repo_form.token_env = value,
            SCAFFOLD_NAME => self.scaffold.name = value,
            SCAFFOLD_PARENT => self.scaffold.parent_dir = value,
            _ => {
                if let Some(task_id) = id.strip_prefix(CONV_DELEGATION_CARD_STEER_PREFIX) {
                    self.delegation_steer.insert(task_id.to_string(), value);
                    return;
                }
                if let Some(rest) = id.strip_prefix(DELEGATION_STEER_PREFIX) {
                    let index = parse_index(rest);
                    if let Some(task_id) = self
                        .delegations
                        .get(index)
                        .map(|delegation| delegation.task_id.clone())
                    {
                        self.delegation_steer.insert(task_id, value);
                    }
                    return;
                }
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_text(&key, value, effects);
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
            AUTOMATIONS_PROMPT => self.automation_modal.prompt = value,
            DELEGATION_PROMPT => self.delegation_modal.prompt = value,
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
            AUTOMATIONS_ENABLED => {
                // 创建态没有 enabled 字段可提交（见 automations.rs 的说明），
                // 只有编辑态才接受这个开关的改动。
                if self.automation_modal.id.is_some() {
                    self.automation_modal.enabled = value;
                }
            }
            AUTOMATIONS_CATCH_UP => self.automation_modal.catch_up_missed = value,
            REPO_CONNECT_TEST_FIRST => self.repo_form.test_first = value,
            SCAFFOLD_REGISTER => self.scaffold.register_workspace = value,
            BROWSER_CUA => {
                self.browser_cua = value;
                effects.push(Effect::BrowserToggleComputerUse { enabled: value });
            }
            _ => {
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_bool(&key, value, effects);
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
                // 切工作区就恢复那个工作区保存的分栏比例与文件标签：不等 daemon
                // 回推 `Workspaces`，否则用户会先看到上一个工作区的版式闪一下。
                self.restore_layout_ratios();
                self.restore_file_tabs();
                self.full_render_required.set(true);
                effects.push(Effect::SelectWorkspace {
                    id: value.to_string(),
                });
            }
            SIDEBAR_SEARCH_SCOPE => self.search_scope = SearchScope::from_value(value),
            COMPOSER_AGENT => self.composer.agent = value.to_string(),
            COMPOSER_MODEL => self.composer.model = value.to_string(),
            CONV_HANDOFF_AGENT => self.handoff_agent = value.to_string(),
            COMPOSER_REASONING => self.composer.reasoning = value.to_string(),
            COMPOSER_MODE => self.composer.mode = value.to_string(),
            CENTER_DIFF_MODE | RIGHT_DIFF_MODE => {
                self.diff_mode = if value == "side_by_side" {
                    DiffMode::SideBySide
                } else {
                    DiffMode::Unified
                };
            }
            TOKENS_FILTER_WORKSPACE
            | TOKENS_FILTER_AGENT
            | TOKENS_FILTER_MODEL
            | TOKENS_FILTER_RANGE => {
                // 换筛选条件必须回到第 1 页：停在第 3 页上很可能已经没有数据。
                match id {
                    TOKENS_FILTER_WORKSPACE => {
                        self.token_query.workspace_id = TokenQuery::normalize_selection(value)
                    }
                    TOKENS_FILTER_AGENT => {
                        self.token_query.agent_id = TokenQuery::normalize_selection(value)
                    }
                    TOKENS_FILTER_MODEL => {
                        self.token_query.model = TokenQuery::normalize_selection(value)
                    }
                    _ => self.token_query.range = value.to_string(),
                }
                self.token_query.page = 1;
                effects.push(Effect::LoadTokens {
                    query: self.token_query.clone(),
                });
            }
            OFFICE_EDIT_MODE => self.office_edit_mode = value.to_string(),
            OFFICE_NEW_KIND => {
                self.office_new.kind = value.to_string();
                // 换类型时同步改扩展名，否则用户得自己回去改路径。
                if !self.office_new.path.trim().is_empty() {
                    let path = std::path::Path::new(&self.office_new.path);
                    if let Some(parent) = path.parent() {
                        let stem = path
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "新建文档".to_string());
                        self.office_new.path = parent
                            .join(format!("{stem}.{value}"))
                            .to_string_lossy()
                            .into_owned();
                    }
                }
            }
            BOARD_TODO_AGENT => self.todo_agent = value.to_string(),
            BOARD_TODO_WORKSPACE => self.todo_workspace = value.to_string(),
            BOARD_TODO_PRIORITY => self.todo_priority = value.to_string(),
            SKILLS_AGENT => self.skill_agent = value.to_string(),
            REPO_ISSUE_SELECT => self.issue_select = value.parse::<u64>().ok(),
            REPO_PR_SELECT => self.pull_select = value.parse::<u64>().ok(),
            REPO_FILTER_STATE => {
                self.repo_filter_state = value.to_string();
                self.sync_issue_select();
                self.sync_pull_select();
            }
            REPO_LABEL_FILTER | REPO_PAGE_LABEL_FILTER => {
                // 标签只作用于议题：下拉选完要把「转待办」的选中项重算一遍。
                self.repo_label_filter = value.to_string();
                self.sync_issue_select();
            }
            REPO_BRANCH_SELECT => self.branch_selected = value.to_string(),
            REPO_MERGE_METHOD => self.merge_method = value.to_string(),
            BOARD_COLUMNS_SELECT => {
                // 只接受 2 / 3 / 4：下拉值是字符串，脏值直接忽略而不是把 Grid
                // 拼成一个宿主会拒掉的列数。
                if let Ok(columns) = value.parse::<u8>() {
                    if (2..=4).contains(&columns) {
                        self.board_columns = columns;
                        effects.push(Effect::SetBoardColumns { columns });
                    }
                }
            }
            OFFICE_SHEET => {
                if let Some(preview) = self.office.as_mut() {
                    preview.active_sheet = value.to_string();
                    effects.push(Effect::PreviewOfficeSheet {
                        path: preview.path.clone(),
                        sheet: value.to_string(),
                    });
                }
            }
            BROWSER_CONSOLE_LEVEL => {
                // 只认四个合法值：脏值会让筛选结果永远为空，而用户看不出原因。
                if matches!(value, "all" | "error" | "warning" | "log") {
                    self.browser_console_level = value.to_string();
                }
            }
            BROWSER_CUA_ACTION => {
                if matches!(value, "type" | "key" | "click" | "scroll") {
                    self.browser_cua_action = value.to_string();
                }
            }
            SYNC_CONFIG => self.sync_config = value.to_string(),
            AUTOMATIONS_WORKSPACE => self.automation_modal.workspace_id = value.to_string(),
            REPO_CONNECT_PROVIDER => {
                self.repo_form.provider = value.to_string();
                // 换服务商时把地址与令牌变量名换成该服务商的默认值：用户已经
                // 手填过的值会被覆盖，但「GitHub 的地址配 GitLab 的变量名」这种
                // 半改状态更容易出错，默认值至少是自洽的一组。
                let (base_url, token_env) = repo_provider_defaults(value);
                self.repo_form.base_url = base_url.to_string();
                self.repo_form.token_env = token_env.to_string();
            }
            DELEGATION_AGENT => self.delegation_modal.agent = value.to_string(),
            DELEGATION_WORKSPACE => self.delegation_modal.workspace_id = value.to_string(),
            SCAFFOLD_TEMPLATE => self.scaffold.template = value.to_string(),
            HISTORY_AGENT => self.import.agent = value.to_string(),
            _ => {
                if let Some(key) = self.setting_key_for(id) {
                    self.set_draft_select(&key, value, effects);
                }
            }
        }
    }

    fn on_slider(&mut self, id: &str, value: f32, effects: &mut Vec<Effect>) {
        if let Some(key) = self.setting_key_for(id) {
            self.set_draft_number(&key, value as f64, effects);
        }
    }

    fn on_tree_select(&mut self, id: &str, node_id: &str, effects: &mut Vec<Effect>) {
        match id {
            SIDEBAR_SESSION_TREE => {
                if let Some(session_id) = self.session_for_node(node_id) {
                    self.jump_to_session(&session_id, effects);
                }
            }
            RIGHT_FILE_TREE => {
                self.file_selected = Some(node_id.to_string());
                if let Some(path) = self.file_paths.get(node_id) {
                    self.file_loading = true;
                    let path = path.clone();
                    // 先登记标签再读内容：读文件是 daemon 的活，标签是「用户刚
                    // 点了哪个文件」这件事本身，立刻生效才不会出现点完毫无反应。
                    self.ensure_file_tab(&path, false);
                    self.active_file_tab = Some(path.clone());
                    effects.push(Effect::OpenFile { path: path.clone() });
                    effects.push(Effect::OpenFileTab { path });
                }
            }
            BROWSER_DOM_TREE => {
                // 只认当前树里真实存在的节点：daemon 刚推来一棵新树时，旧事件
                // 不能把详情面板指到一个已经不存在的节点上。
                if self.dom_node_exists(node_id) {
                    self.browser_dom_selected = Some(node_id.to_string());
                }
            }
            _ => {}
        }
    }

    fn on_tree_toggle(
        &mut self,
        id: &str,
        node_id: &str,
        expanded: bool,
        effects: &mut Vec<Effect>,
    ) {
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
                // 懒加载：第一次展开且这一层还没读过时，向 daemon 要这一层。
                if expanded {
                    if let Some(path) = self.file_paths.get(node_id).cloned() {
                        if self
                            .find_source_node(&path)
                            .map(|node| node.is_dir && node.children.is_empty())
                            .unwrap_or(false)
                        {
                            effects.push(Effect::LoadTreeChildren { path });
                        }
                    }
                }
            }
            BROWSER_DOM_TREE => {
                // 记住用户的显式折叠 / 展开；没记录的节点按深度给默认值，
                // 这样重新加载 DOM 后不会把整棵树全部弹开或全部收起。
                self.browser_dom_expanded
                    .insert(node_id.to_string(), expanded);
            }
            _ => {}
        }
    }

    /// 工作区 id ↔ 树节点 id 反查（与构建用同一套 `unique_id` 规则重算）。
    fn workspace_for_node(&self, node_id: &str) -> Option<String> {
        let mut used = BTreeSet::new();
        self.workspaces
            .iter()
            .find(|workspace| unique_id(SIDEBAR_GROUP_PREFIX, &workspace.id, &mut used) == node_id)
            .map(|workspace| workspace.id.clone())
    }

    /// 树节点行尾动作（宿主 `TreeNodeAction`）。
    fn on_tree_action(
        &mut self,
        id: &str,
        node_id: &str,
        action_id: &str,
        effects: &mut Vec<Effect>,
    ) {
        match id {
            SIDEBAR_SESSION_TREE => {
                if let Some(workspace_id) = self.workspace_for_node(node_id) {
                    match action_id {
                        TREE_ACTION_NEW_SESSION => {
                            self.create_session_in(&workspace_id, effects);
                        }
                        TREE_ACTION_REVEAL => {
                            if let Some(path) = self
                                .workspaces
                                .iter()
                                .find(|workspace| workspace.id == workspace_id)
                                .map(|workspace| workspace.root_path.clone())
                            {
                                if !path.trim().is_empty() {
                                    effects.push(Effect::RevealInFileManager { path });
                                }
                            }
                        }
                        TREE_ACTION_REMOVE_WORKSPACE => {
                            effects.push(Effect::RemoveWorkspace { id: workspace_id });
                        }
                        _ => {}
                    }
                    return;
                }
                let Some(session_id) = self.session_for_node(node_id) else {
                    return;
                };
                match action_id {
                    TREE_ACTION_PIN | TREE_ACTION_UNPIN => {
                        if !self.pinned_sessions.remove(&session_id) {
                            self.pinned_sessions.insert(session_id);
                        }
                    }
                    TREE_ACTION_CLOSE_SESSION => {
                        effects.push(Effect::CloseSession { id: session_id });
                    }
                    _ => {}
                }
            }
            RIGHT_FILE_TREE => {
                let Some(path) = self.file_paths.get(node_id).cloned() else {
                    return;
                };
                self.file_selected = Some(node_id.to_string());
                match action_id {
                    TREE_ACTION_FILE_NEW => {
                        self.begin_file_op(FileOpKind::NewFile, &path);
                    }
                    TREE_ACTION_FILE_NEW_DIR => {
                        self.begin_file_op(FileOpKind::NewDir, &path);
                    }
                    TREE_ACTION_FILE_RENAME => {
                        self.begin_file_op(FileOpKind::Rename, &path);
                    }
                    TREE_ACTION_FILE_DELETE => {
                        if !self.begin_modal() {
                            return;
                        }
                        self.confirm_delete = Some(DeleteConfirm {
                            label: format!("删除 {}", file_name(&path)),
                            target: DeleteTarget::File(path),
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// 树节点右键菜单（宿主 `TreeNodeContextMenu`）。
    fn on_tree_context_menu(
        &mut self,
        id: &str,
        node_id: &str,
        item_id: &str,
        effects: &mut Vec<Effect>,
    ) {
        match id {
            SIDEBAR_SESSION_TREE => {
                if let Some(workspace_id) = self.workspace_for_node(node_id) {
                    match item_id {
                        CTX_NEW_SESSION => self.create_session_in(&workspace_id, effects),
                        CTX_REVEAL_WORKSPACE => {
                            if let Some(path) = self
                                .workspaces
                                .iter()
                                .find(|workspace| workspace.id == workspace_id)
                                .map(|workspace| workspace.root_path.clone())
                            {
                                if !path.trim().is_empty() {
                                    effects.push(Effect::RevealInFileManager { path });
                                }
                            }
                        }
                        CTX_REMOVE_WORKSPACE => {
                            effects.push(Effect::RemoveWorkspace { id: workspace_id });
                        }
                        _ => {}
                    }
                    return;
                }
                let Some(session_id) = self.session_for_node(node_id) else {
                    return;
                };
                match item_id {
                    CTX_POPOUT_SESSION => effects.push(Effect::PopOutWindow {
                        content: WindowContent::Session {
                            session_id: session_id.clone(),
                        },
                        floating: false,
                    }),
                    CTX_FORK_SESSION => effects.push(Effect::ForkSession { id: session_id }),
                    CTX_DELETE_SESSION => {
                        effects.push(Effect::CloseSession { id: session_id });
                    }
                    CTX_PIN_SESSION if self.pinned_sessions.remove(&session_id) => {}
                    CTX_PIN_SESSION => {
                        self.pinned_sessions.insert(session_id);
                    }
                    _ => {}
                }
            }
            RIGHT_FILE_TREE => {
                if let Some(path) = self.file_paths.get(node_id).cloned() {
                    self.file_selected = Some(node_id.to_string());
                    // 文件树菜单项与容器菜单共用同一套 id 与处理逻辑。
                    let _ = path;
                    self.on_context_menu(RIGHT_FILES_BODY, item_id, effects);
                }
            }
            _ => {}
        }
    }

    /// 在指定工作区新建会话（Agent 用当前 Composer 选择，缺失时取第一个）。
    fn create_session_in(&mut self, workspace_id: &str, effects: &mut Vec<Effect>) {
        let agent_id = if self.composer.agent.trim().is_empty() {
            self.agents.first().map(|agent| agent.value.clone())
        } else {
            Some(self.composer.agent.clone())
        };
        let Some(agent_id) = agent_id else {
            return;
        };
        self.active_workspace = Some(workspace_id.to_string());
        effects.push(Effect::CreateSession {
            workspace_id: workspace_id.to_string(),
            agent_id,
        });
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

    /// 关掉所有「纯本地」弹窗（不含审批与浏览器确认：它们关闭时要带副作用，
    /// 由各自的确认/拒绝路径收尾）。
    fn close_local_modals(&mut self) {
        self.new_workspace.open = false;
        self.commit.open = false;
        self.issue.open = false;
        self.settings_open = false;
        self.automation_modal.open = false;
        self.delegation_modal.open = false;
        self.scaffold.open = false;
        self.import.open = false;
        self.merge_open = false;
        self.restore_confirm = false;
        self.mcp_rollback_confirm = false;
        self.office_new.open = false;
        self.automation_history_open = None;
        self.mcp_install_preview = None;
        self.pr_files = None;
        self.board_todo_open = false;
        self.confirm_delete = None;
        self.file_op = None;
    }

    /// 打开弹窗前统一走这里：审批/浏览器确认占着弹窗位时不允许再叠一个，
    /// 否则先关掉其它弹窗 —— 任意时刻最多只有一个 `open: true` 的 Modal。
    fn begin_modal(&mut self) -> bool {
        if self.approval.is_some() || self.browser_confirm.is_some() {
            return false;
        }
        self.close_local_modals();
        true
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
                self.advance_approval();
            }
            MODAL_NEW_WORKSPACE => self.new_workspace = NewWorkspaceDraft::default(),
            MODAL_COMMIT => self.commit = CommitDraft::default(),
            MODAL_ISSUE => self.issue = IssueDraft::default(),
            MODAL_SETTINGS => {
                self.settings_open = false;
                effects.push(Effect::CloseSettings);
            }
            MODAL_AUTOMATION => self.automation_modal = AutomationDraft::default(),
            MODAL_OFFICE_NEW => self.office_new = OfficeNewDraft::default(),
            MODAL_AUTOMATION_HISTORY => self.automation_history_open = None,
            MODAL_MERGE_PR => self.merge_open = false,
            MODAL_RESTORE_BACKUP => self.restore_confirm = false,
            MODAL_DELEGATION => self.delegation_modal = DelegationDraft::default(),
            MODAL_SCAFFOLD => self.scaffold = ScaffoldDraft::default(),
            MODAL_IMPORT_HISTORY => self.import = ImportDraft::default(),
            MODAL_BROWSER_CONFIRM => {
                // Esc 等于「拒绝」：一次浏览器操作没有第三种结局，静默关掉会让
                // daemon 一直等一个永远不来的回执。
                if let Some(confirm) = self.browser_confirm.take() {
                    effects.push(Effect::BrowserConfirmAction {
                        action_id: confirm.action_id,
                        approve: false,
                    });
                }
            }
            MODAL_MCP_INSTALL_PREVIEW => self.mcp_install_preview = None,
            MODAL_MCP_ROLLBACK => self.mcp_rollback_confirm = false,
            MODAL_PR_FILES => self.pr_files = None,
            MODAL_CONFIRM_DELETE => self.confirm_delete = None,
            MODAL_BOARD_TODO => self.board_todo_open = false,
            MODAL_FILE_OP => self.file_op = None,
            _ => {}
        }
    }

    /// 默认工作区：当前选中的那一个，没有就取列表第一个。
    fn default_workspace_id(&self) -> String {
        self.active_workspace
            .clone()
            .filter(|id| self.workspaces.iter().any(|workspace| &workspace.id == id))
            .or_else(|| {
                self.workspaces
                    .first()
                    .map(|workspace| workspace.id.clone())
            })
            .unwrap_or_default()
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

    /// 仓库列表翻页：先把本地游标推到目标页，再发意图；加载态用一整个
    /// 「正在加载」行替掉分页（宿主 `Pagination` 没有禁用态）。
    fn on_page_changed(&mut self, id: &str, page: u32, effects: &mut Vec<Effect>) {
        let kind = if id == REPO_ISSUES_PAGE {
            "issues"
        } else if id == REPO_PULLS_PAGE {
            "pulls"
        } else {
            return;
        };
        if page == 0 {
            return;
        }
        if self.repo_page_loading.contains(kind) {
            return;
        }
        let Some(connection_id) = self.repo_connection.clone() else {
            return;
        };
        let state = self.repo_pages.entry(kind.to_string()).or_default();
        state.page = page;
        self.repo_page_loading.insert(kind.to_string());
        effects.push(Effect::RefreshRepoPage {
            connection_id,
            kind: kind.to_string(),
            page,
        });
    }

    /// 打开某个拉取请求的文件面板：先进入加载态，回执到了再填表。
    fn open_pr_files(&mut self, number: u64, effects: &mut Vec<Effect>) {
        let Some(connection_id) = self.repo_connection.clone() else {
            return;
        };
        if !self.begin_modal() {
            return;
        }
        self.pr_files = Some(PrFilesState {
            number,
            loading: true,
            files: Vec::new(),
            error: None,
        });
        effects.push(Effect::RefreshPullRequestFiles {
            connection_id,
            number,
        });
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
                // 版式跟着工作区走：比例每次都按数据库里的那一份恢复（它就是
                // 真源，拖拽后 daemon 会写回来再推一次），标签只在**切换工作区**
                // 时重建 —— 否则用户刚关掉一个标签，下一次工作区刷新又把它拉回来。
                self.restore_layout_ratios();
                self.restore_file_tabs();
                self.full_render_required.set(true);
            }
            ViewUpdate::WorkspaceSelected { id } => {
                // daemon 刚切换（或新建后选中）了工作区：本地下拉、文件树、
                // 版式都要立刻跟着走，否则界面还停在旧工作区。
                self.active_workspace = Some(id);
                self.reconcile_workspace();
                self.restore_layout_ratios();
                self.restore_file_tabs();
                self.full_render_required.set(true);
            }
            ViewUpdate::WorkspaceRemoved { id } => {
                self.workspaces.retain(|workspace| workspace.id != id);
                self.reconcile_workspace();
                self.restore_layout_ratios();
                self.restore_file_tabs();
                self.full_render_required.set(true);
            }
            ViewUpdate::Sessions { sessions } => {
                self.sessions = dedupe_sessions(sessions);
                self.register_sessions();
                self.reconcile_session();
                self.prune_center_dynamic();
                self.full_render_required.set(true);
            }
            ViewUpdate::SessionRemoved { id } => {
                self.pinned_sessions.remove(&id);
                self.sessions.retain(|session| session.id != id);
                self.messages.remove(&id);
                self.messages_has_more.remove(&id);
                self.messages_page.remove(&id);
                self.busy.remove(&id);
                self.register_sessions();
                self.reconcile_session();
                self.prune_center_dynamic();
                self.full_render_required.set(true);
            }
            ViewUpdate::Messages {
                session_id,
                messages,
            } => {
                // 全量替换意味着「从最早一条开始」，分页状态跟着归零。
                self.messages_has_more.remove(&session_id);
                self.messages_page.insert(session_id.clone(), 1);
                self.set_messages(&session_id, messages);
                if self.active_session.as_deref() == Some(session_id.as_str()) {
                    self.messages_loading = false;
                }
                self.full_render_required.set(true);
            }
            ViewUpdate::MessagesPage {
                session_id,
                page,
                messages,
                has_more,
            } => {
                self.messages_page.insert(session_id.clone(), page);
                self.messages_has_more.insert(session_id.clone(), has_more);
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
                self.close_local_modals();
                self.full_render_required.set(true);
                if self
                    .approval
                    .as_ref()
                    .is_some_and(|approval| approval.request_id == request.request_id)
                {
                    return ops;
                }
                if let Some(current) = self.approval.take() {
                    self.approval_queue.push(current);
                }
                self.approval = Some(request);
                self.sync_approval_counts();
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
                let current = self
                    .approval
                    .as_ref()
                    .map(|approval| approval.request_id == request_id)
                    .unwrap_or(false);
                if current {
                    self.approval = None;
                    self.advance_approval();
                    if self.was_rendered(MODAL_APPROVAL) {
                        if self.approval.is_some() {
                            let modal = self.build_approval_modal();
                            ops.push(ViewPatchOp::ReplaceNode {
                                id: MODAL_APPROVAL.to_string(),
                                node: modal,
                            });
                        } else {
                            ops.push(ViewPatchOp::RemoveNode {
                                id: MODAL_APPROVAL.to_string(),
                            });
                        }
                    }
                    if self.was_rendered(CONV_APPROVAL) {
                        let panel = self.build_approval_panel();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: CONV_APPROVAL.to_string(),
                            node: panel,
                        });
                    }
                } else if self
                    .approval_queue
                    .iter()
                    .any(|approval| approval.request_id == request_id)
                {
                    self.approval_queue
                        .retain(|approval| approval.request_id != request_id);
                    self.sync_approval_counts();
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
                    let entry = self.terminal_bytes.entry(pane_id).or_insert(0);
                    *entry = entry.saturating_add(bytes);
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
                self.file_search_results = None;
                self.rebuild_file_tree(nodes);
                if self.was_rendered(RIGHT_FILES_BODY) {
                    let body = self.build_files_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: RIGHT_FILES_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::TreeChildren { path, nodes } => {
                if let Some(node) = find_file_node(&mut self.file_tree_source, &path) {
                    node.children = nodes;
                    node.expanded = true;
                }
                let source = std::mem::take(&mut self.file_tree_source);
                self.rebuild_file_tree(source);
                if self.was_rendered(RIGHT_FILES_BODY) {
                    let body = self.build_files_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: RIGHT_FILES_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::PickedPath { purpose, path } => {
                match purpose.as_str() {
                    "workspace_form" => {
                        self.close_local_modals();
                        self.full_render_required.set(true);
                        self.new_workspace.root = path;
                        self.new_workspace.open = true;
                        if self.new_workspace.name.trim().is_empty() {
                            // 目录名是最合理的默认名称，用户仍可改。
                            self.new_workspace.name = file_name(&self.new_workspace.root);
                        }
                    }
                    "office" => {
                        self.office_path = path;
                        self.full_render_required.set(true);
                    }
                    _ => {}
                }
                if self.was_rendered(MODAL_NEW_WORKSPACE) {
                    let modal = self.build_new_workspace_modal();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: MODAL_NEW_WORKSPACE.to_string(),
                        node: modal,
                    });
                }
            }
            ViewUpdate::FileSearchResults { query, nodes } => {
                // 慢一拍的旧结果直接丢掉：用户已经改了查询串。
                if query == self.file_filter.trim() {
                    self.file_search_results = Some(nodes);
                    if self.was_rendered(RIGHT_FILES_BODY) {
                        let body = self.build_files_body();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: RIGHT_FILES_BODY.to_string(),
                            node: body,
                        });
                    }
                }
            }
            ViewUpdate::FileContent { file } => {
                // 内容到达 = 这个文件现在「正被看着」：没有标签就补一个，有就切过去。
                self.ensure_file_tab(&file.path, file.dirty);
                self.active_file_tab = Some(file.path.clone());
                self.open_file = Some(file.clone());
                self.file_loading = false;
                let added = self.open_center_file(&file.path);
                self.replace_code_panes(&mut ops);
                if added && self.was_rendered(CENTER_TABS) {
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: CENTER_TABS.to_string(),
                        node: tabs(
                            CENTER_TABS,
                            self.build_center_tabs(),
                            &self.active_center_id(),
                        ),
                    });
                }
            }
            ViewUpdate::FileSaved { path } => {
                if let Some(file) = self.open_file.as_mut() {
                    if file.path == path {
                        file.dirty = false;
                    }
                }
                for tab in &mut self.file_tabs {
                    if tab.path == path {
                        tab.dirty = false;
                    }
                }
                self.replace_code_panes(&mut ops);
            }
            ViewUpdate::FileTabs { tabs, active } => {
                self.file_tabs = dedupe_file_tabs(tabs);
                self.active_file_tab = active
                    .filter(|path| self.file_tabs.iter().any(|tab| &tab.path == path))
                    .or_else(|| self.file_tabs.first().map(|tab| tab.path.clone()));
                // 标签条是结构变化（数量会变），增量补丁定位不到就整树重发。
                self.full_render_required.set(true);
            }
            ViewUpdate::BranchList { items, current } => {
                self.branches = items;
                self.branch_current = current;
                // 选中值必须落在列表里：当前分支还在就选它，否则选第一个。
                let known = |name: &str| self.branches.iter().any(|branch| branch.name == name);
                if !known(&self.branch_selected) {
                    self.branch_selected = if known(&self.branch_current) {
                        self.branch_current.clone()
                    } else {
                        self.branches
                            .first()
                            .map(|branch| branch.name.clone())
                            .unwrap_or_default()
                    };
                }
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::GitStatus { status } => {
                self.git_status = status;
                for scope in ["center", "right"] {
                    let id = format!("{scope}-diff-pane");
                    if self.was_rendered(&id) {
                        let node = self.build_diff_pane(scope);
                        ops.push(ViewPatchOp::ReplaceNode { id, node });
                    }
                }
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::Worktrees { items } => {
                self.worktrees = items;
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::Commits { items } => {
                self.commits = items;
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::AutomationHistory {
                automation_id,
                runs,
            } => {
                let mut runs = runs;
                if runs.len() > MAX_AUTOMATION_RUNS {
                    runs.truncate(MAX_AUTOMATION_RUNS);
                }
                self.automation_history.insert(automation_id, runs);
                if self.was_rendered(AUTOMATIONS_DETAIL) {
                    let detail = self.build_automation_detail();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: AUTOMATIONS_DETAIL.to_string(),
                        node: detail,
                    });
                }
                if self.was_rendered(MODAL_AUTOMATION_HISTORY) {
                    let modal = self.build_automation_history_modal();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: MODAL_AUTOMATION_HISTORY.to_string(),
                        node: modal,
                    });
                }
            }
            ViewUpdate::CustomAgents { items } => {
                self.custom_agents = dedupe_custom_agents(items);
                // 注册表是新的真源：里面已经带了每个 Agent 的安装态，旧的
                // `AgentInstallStatus` 快照再压在上面只会让「卸了又装」显示成旧版本。
                let live: BTreeSet<String> = self
                    .custom_agents
                    .iter()
                    .map(|agent| agent.id.clone())
                    .collect();
                self.agent_install.retain(|id, _| !live.contains(id));
                self.installing_agents.retain(|id| live.contains(id));
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::BackupRestored { path, message } => {
                let summary = if message.trim().is_empty() {
                    format!("已从 {path} 恢复")
                } else {
                    message
                };
                self.push_notice(NoticeLevel::Success, "备份已恢复", summary.clone());
                self.restore_result = Some((path, summary));
                self.replace_notices(&mut ops);
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::TerminalStatus {
                pane_id,
                running,
                exit_code,
            } => {
                self.terminal_state
                    .insert(pane_id, TerminalRunState { running, exit_code });
                if self.was_rendered(TERMINAL_REGION) {
                    let region = self.build_terminal_region();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: TERMINAL_REGION.to_string(),
                        node: region,
                    });
                }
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
                // 标签筛选是纯客户端的：新数据里已经没有选中标签时回落到「全部」。
                self.reconcile_repo_label();
                self.sync_issue_select();
                if self.was_rendered(REPO_BODY) {
                    let body = self.build_repo_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_BODY.to_string(),
                        node: body,
                    });
                }
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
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
            ViewUpdate::RepoPullFiles { number, files } => {
                if let Some(state) = self.pr_files.as_mut() {
                    // 用户可能在回执到达前就关掉 / 换了一个 PR：编号对不上
                    // 的迟到数据不能覆盖面板。
                    if state.number == number {
                        state.files = files;
                        state.loading = false;
                        state.error = None;
                    }
                }
                // 面板已经关掉时不要再把它画回去：`was_rendered` 看的是上一帧
                // 的快照，关掉与迟到回执同帧到达时它仍然是 true。
                if self.pr_files.is_some() && self.was_rendered(MODAL_PR_FILES) {
                    let modal = self.build_pr_files_modal();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: MODAL_PR_FILES.to_string(),
                        node: modal,
                    });
                }
            }
            ViewUpdate::RepoPageState {
                kind,
                page,
                has_more,
            } => {
                let kind_key = kind.trim().to_ascii_lowercase();
                if kind_key == "issues" || kind_key == "pulls" {
                    let state = self.repo_pages.entry(kind_key.clone()).or_default();
                    state.page = page.max(1);
                    state.has_more = has_more;
                    self.repo_page_loading.remove(&kind_key);
                    if self.was_rendered(REPO_PAGE_BODY) {
                        let body = self.build_repo_page_body();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: REPO_PAGE_BODY.to_string(),
                            node: body,
                        });
                    }
                    if self.was_rendered(REPO_BODY) {
                        let body = self.build_repo_body();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: REPO_BODY.to_string(),
                            node: body,
                        });
                    }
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
            ViewUpdate::LocalServerToken { port, token } => {
                self.local_server_port = port;
                self.local_server_token = token;
                self.local_server = port != 0;
                if self.was_rendered(SETTINGS_BODY) {
                    let body = self.build_settings_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: SETTINGS_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::TokenSummary { summary } => {
                // daemon 回来的筛选值就是「生效的那一份」：把它写回查询状态，
                // 这样刷新后下拉不会跳回默认值。
                self.token_query = TokenQuery {
                    workspace_id: summary.filter.workspace_id.clone(),
                    agent_id: summary.filter.agent_id.clone(),
                    model: summary.filter.model.clone(),
                    range: summary.filter.range.clone(),
                    page: summary.page.page.max(1),
                };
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
            ViewUpdate::McpRegistryResults {
                items,
                next_cursor,
                note,
            } => {
                if self.mcp_registry_append {
                    // 翻页：按 `server_key` 去重后追加，避免 daemon 在两页边界
                    // 重复推同一个条目。
                    let existing: BTreeSet<String> = self
                        .mcp_registry_items
                        .iter()
                        .map(|item| item.server_key.clone())
                        .collect();
                    self.mcp_registry_items.extend(
                        items
                            .into_iter()
                            .filter(|item| !existing.contains(&item.server_key)),
                    );
                } else {
                    self.mcp_registry_items = items;
                }
                self.mcp_registry_items.truncate(MAX_MCP_REGISTRY_ROWS);
                self.mcp_registry_append = false;
                self.mcp_registry_cursor = next_cursor;
                self.mcp_registry_note = note;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::McpInstallPreview { preview } => {
                self.close_local_modals();
                self.full_render_required.set(true);
                self.mcp_install_preview = Some(preview);
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::McpInstalled {
                name,
                path,
                message,
            } => {
                let title = format!("已安装 {name}");
                let detail = if message.trim().is_empty() {
                    path
                } else {
                    format!("{message}（{path}）")
                };
                self.mcp_install_result = Some((title, detail));
                self.mcp_install_preview = None;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::McpBackups { items, message } => {
                self.mcp_backups = items;
                // daemon 不保证顺序：按时间倒序排一遍，「最近备份时间」
                // 与表格第一行才是同一个东西。
                self.mcp_backups
                    .sort_by_key(|backup| std::cmp::Reverse(backup.taken_at));
                self.mcp_backups.truncate(MAX_MCP_BACKUPS);
                self.mcp_backups_message = message;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::McpRolledBack { path, message } => {
                let detail = if message.trim().is_empty() {
                    path
                } else {
                    format!("{message}（{path}）")
                };
                self.mcp_rollback_result = Some(("已回滚配置".to_string(), detail));
                self.mcp_rollback_confirm = false;
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::Automations { automations } => {
                self.automations = automations;
                self.replace_settings_body(&mut ops);
                if self.was_rendered(AUTOMATIONS_BODY) {
                    let body = self.build_automations_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: AUTOMATIONS_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::HistoryImported {
                sessions,
                messages,
                skipped,
                message,
            } => {
                let summary = if message.trim().is_empty() {
                    format!("导入 {sessions} 个会话、{messages} 条消息，跳过 {skipped} 条")
                } else {
                    message
                };
                self.push_notice(NoticeLevel::Success, "历史导入完成", summary);
                self.replace_notices(&mut ops);
            }
            ViewUpdate::ScaffoldFinished {
                workspace_id,
                path,
                message,
            } => {
                let summary = if message.trim().is_empty() {
                    format!("项目已生成：{path}")
                } else {
                    format!("{message}：{path}")
                };
                let body = if workspace_id.trim().is_empty() {
                    summary
                } else {
                    format!("{summary}（工作区 {workspace_id}）")
                };
                self.push_notice(NoticeLevel::Success, "项目已创建", body);
                self.replace_notices(&mut ops);
            }
            ViewUpdate::OfficePreview {
                path,
                kind,
                title,
                markdown,
                rows,
                note,
                sheets,
                active_sheet,
            } => {
                self.office = Some(office::OfficePreviewState {
                    path: path.clone(),
                    kind,
                    title,
                    markdown,
                    rows,
                    note,
                    sheets,
                    active_sheet,
                });
                self.office_path = path;
                if self.was_rendered(OFFICE_BODY) {
                    let body = self.build_office_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: OFFICE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BrowserState {
                available,
                tabs,
                cua_enabled,
                audit,
                note,
            } => {
                let previous_tab = self.active_browser_tab_id();
                self.browser_available = available;
                self.browser_tabs = tabs;
                self.browser_cua = cua_enabled;
                self.browser_audit = audit;
                self.browser_note = note;
                // 活动标签变了就是换了一份文档：旧的 DOM 选中节点与展开状态
                // 都不能跨页保留（树节点 id 是按遍历顺序生成的）。
                if previous_tab != self.active_browser_tab_id() {
                    self.browser_dom_selected = None;
                    self.browser_dom_expanded.clear();
                }
                self.reconcile_browser_selections();
                if self.was_rendered(BROWSER_BODY) {
                    let body = self.build_browser_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BROWSER_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BrowserDom {
                tab_id,
                nodes,
                note,
            } => {
                // 新树的节点 id 按遍历顺序重排：旧树的展开记忆可能指到别的
                // 节点上，重载当前页时直接清空。
                if self.active_browser_tab_id().as_deref() == Some(tab_id.as_str()) {
                    self.browser_dom_expanded.clear();
                }
                self.browser_dom
                    .insert(tab_id, BrowserDomState { nodes, note });
                // 新树里没有这个节点就清掉选中：Tree 的 `selected` 必须是树内
                // 真实存在的 id，否则宿主会拒绝整棵树。
                if !self.dom_node_exists_current() {
                    self.browser_dom_selected = None;
                }
                if self.was_rendered(BROWSER_BODY) {
                    let body = self.build_browser_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BROWSER_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BrowserConsole { entries, note } => {
                // 只保留最近的一段：控制台可以无限长，状态机不能。
                let skip = entries.len().saturating_sub(MAX_BROWSER_CONSOLE_ENTRIES);
                self.browser_console = entries.into_iter().skip(skip).collect();
                self.browser_console_note = note;
                if self.was_rendered(BROWSER_BODY) {
                    let body = self.build_browser_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BROWSER_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BrowserScreenshots { items, note } => {
                self.browser_shots = items;
                self.browser_shots.truncate(MAX_SCREENSHOTS);
                self.browser_shots_note = note;
                self.reconcile_browser_selections();
                if self.was_rendered(BROWSER_BODY) {
                    let body = self.build_browser_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: BROWSER_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::BrowserCuaPending {
                action_id,
                description,
            } => {
                // 复用浏览器操作确认弹窗：批准 / 拒绝回传同一个 action_id。
                self.close_local_modals();
                self.browser_confirm = Some(BrowserConfirmation {
                    action_id,
                    description,
                });
                // 弹窗挂在主骨架上，不依赖浏览器页当前是否渲染。
                self.full_render_required.set(true);
            }
            ViewUpdate::RepoConnections { items } => {
                self.repo_connections = items;
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::RepoConnectionTested { id, ok, message } => {
                self.repo_test = Some(RepoTestResult { id, ok, message });
                if self.was_rendered(REPO_PAGE_BODY) {
                    let body = self.build_repo_page_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: REPO_PAGE_BODY.to_string(),
                        node: body,
                    });
                }
            }
            ViewUpdate::Delegations { items } => {
                self.delegations = items;
                // 委托消失后它的引导草稿也不能留着，否则下一次同名任务会带着
                // 上一次没发出去的文本出现。
                let live: BTreeSet<String> = self
                    .delegations
                    .iter()
                    .map(|delegation| delegation.task_id.clone())
                    .collect();
                self.delegation_steer
                    .retain(|task_id, _| live.contains(task_id));
                if self.was_rendered(DELEGATIONS_BODY) {
                    let body = self.build_delegations_body();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: DELEGATIONS_BODY.to_string(),
                        node: body,
                    });
                }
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
            ViewUpdate::PoppedWindows { windows } => {
                // 新窗口的草稿继承主窗口的 Agent / 模型 / 模式（正文与附件
                // 不继承）：子窗口是同一块工作面的延伸，配置不该从默认值重来。
                let mut seeded = self.composer.clone();
                seeded.draft.clear();
                seeded.attachments.clear();
                for window in &windows {
                    if !self
                        .popped
                        .iter()
                        .any(|open| open.window_id == window.window_id)
                    {
                        self.window_drafts
                            .entry(window.window_id.clone())
                            .or_insert_with(|| seeded.clone());
                    }
                }
                // 关窗时顺手丢掉它的草稿：窗口 id 之后不会再出现，留着只会
                // 让 `window_drafts` 随会话数无限长。
                for window in &self.popped {
                    if !windows
                        .iter()
                        .any(|open| open.window_id == window.window_id)
                    {
                        self.window_drafts.remove(&window.window_id);
                    }
                }
                self.popped = windows;
                // 主窗口的「弹出 / 收回」按钮与子窗口注册表是同一份状态。
                self.full_render_required.set(true);
            }
            ViewUpdate::Notifications { notices } => {
                for notice in notices {
                    self.push_notice(notice.level, notice.title, notice.body);
                }
                self.replace_notices(&mut ops);
            }
            ViewUpdate::AgentInstallStatus {
                agent_id,
                installed,
                version,
                capabilities,
                message,
            } => {
                for agent in &mut self.custom_agents {
                    if agent.id == agent_id {
                        agent.installed = installed;
                        agent.version = version.clone();
                        agent.capabilities = capabilities.clone();
                        break;
                    }
                }
                // 即便注册表里还没有这一条（daemon 先推结果、后推注册表），也把
                // 结果记下来：预设表退回「composer 下拉」时仍要显示新的安装态。
                self.agent_install.insert(
                    agent_id.clone(),
                    AgentInstallHint {
                        installed,
                        version,
                        capabilities,
                    },
                );
                self.installing_agents.remove(&agent_id);
                if !message.trim().is_empty() {
                    self.push_notice(
                        if installed {
                            NoticeLevel::Success
                        } else {
                            NoticeLevel::Warning
                        },
                        if installed {
                            "Agent 已就绪"
                        } else {
                            "Agent 未就绪"
                        },
                        message,
                    );
                    self.replace_notices(&mut ops);
                }
                self.replace_settings_body(&mut ops);
            }
            ViewUpdate::HandoffCreated {
                session_id,
                target_agent,
                message,
            } => {
                let summary = if message.trim().is_empty() {
                    format!(
                        "已交给 {} 接手，新会话 {session_id} 已就绪",
                        crate::text::truncate_chars(&target_agent, 40)
                    )
                } else {
                    message
                };
                self.handoff_result = Some((target_agent.clone(), summary.clone()));
                // 通知是给「已经切到别的页面」的用户看的；对话页内的 Alert 是给
                // 正看着这个会话的用户看的，两条都留。
                self.push_notice(NoticeLevel::Success, "已交接", summary);
                self.replace_notices(&mut ops);
                if self.was_rendered(CONV_HANDOFF_RESULT) {
                    let panel = self.build_handoff_result();
                    ops.push(ViewPatchOp::ReplaceNode {
                        id: CONV_HANDOFF_RESULT.to_string(),
                        node: panel,
                    });
                }
            }
            ViewUpdate::ConversationExported { path, message } => {
                let body = if message.trim().is_empty() {
                    format!("已导出到 {path}")
                } else {
                    format!("{message}：{path}")
                };
                self.push_notice(NoticeLevel::Success, "会话已导出", body);
                self.replace_notices(&mut ops);
            }
            ViewUpdate::Error { message } => {
                // 打开文件失败（例如超过 5 MiB 被拒）时不能一直停在骨架屏：
                // 清掉加载态，把代码面板换回空态 / 上一次内容。
                if self.file_loading {
                    self.file_loading = false;
                    self.replace_code_panes(&mut ops);
                }
                // 拉取请求文件 / 列表翻页失败同样不能停在加载态：错误进面板，
                // 分页还原成可点击（否则用户被卡在「正在加载」上）。
                if let Some(state) = self.pr_files.as_mut() {
                    if state.loading {
                        state.loading = false;
                        state.error = Some(message.clone());
                        if self.was_rendered(MODAL_PR_FILES) {
                            let modal = self.build_pr_files_modal();
                            ops.push(ViewPatchOp::ReplaceNode {
                                id: MODAL_PR_FILES.to_string(),
                                node: modal,
                            });
                        }
                    }
                }
                if !self.repo_page_loading.is_empty() {
                    self.repo_page_loading.clear();
                    if self.was_rendered(REPO_PAGE_BODY) {
                        let body = self.build_repo_page_body();
                        ops.push(ViewPatchOp::ReplaceNode {
                            id: REPO_PAGE_BODY.to_string(),
                            node: body,
                        });
                    }
                }
                // 错误只留一条可关闭通知：不再同时渲染 `last_error` 横幅，
                // 否则同一个失败会在顶部叠两层。
                self.push_notice(NoticeLevel::Danger, "出错了", message);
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
                    reconcile_choice(&mut self.delegation_modal.agent, &self.agents);
                    // 交接目标同理：它选中的 Agent 一旦从注册表里消失，下拉会
                    // 显示第一项，状态必须跟着走，否则点「交接」交出去的是个空 id。
                    reconcile_choice(&mut self.handoff_agent, &self.agents);
                    // 导入历史的「来源 Agent」允许一个额外的「全部」哨兵值，
                    // 不能直接用 reconcile_choice（它会把这个哨兵换成第一个 Agent）。
                    if self.import.agent != scaffold::IMPORT_ALL_AGENTS
                        && !self
                            .agents
                            .iter()
                            .any(|option| option.value == self.import.agent)
                    {
                        self.import.agent = scaffold::IMPORT_ALL_AGENTS.to_owned();
                    }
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
                self.settings.insert(key.clone(), value.clone());
                if let Some(spec) = self.spec_for(&key).cloned() {
                    let _ = self.draft.set(&spec, value);
                }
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
        // 模态里的工作区下拉同样是「选中值必须存在」：工作区被删掉之后还留着
        // 旧 id，宿主会拒绝整棵树。
        let fallback = self.default_workspace_id();
        let known = |id: &str| self.workspaces.iter().any(|workspace| workspace.id == id);
        if !known(&self.automation_modal.workspace_id) {
            self.automation_modal.workspace_id = fallback.clone();
        }
        if !known(&self.delegation_modal.workspace_id) {
            self.delegation_modal.workspace_id = fallback;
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
        for message in &mut messages {
            trim_message(message);
        }
        trim_messages(&mut messages);
        self.messages.insert(session_id.to_string(), messages);
        self.register_messages(session_id);
    }

    /// 收一条站内通知：`(level, title, body)` 完全相同的不重复入列，
    /// 新条目分配唯一 id（关闭按钮靠它定位）。
    fn push_notice(
        &mut self,
        level: NoticeLevel,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        let title = title.into();
        let body = body.into();
        if self
            .notices
            .iter()
            .any(|notice| notice.level == level && notice.title == title && notice.body == body)
        {
            return;
        }
        self.notice_seq = self.notice_seq.wrapping_add(1);
        self.notices.push(NoticeVm {
            id: format!("notice-{}", self.notice_seq),
            level,
            title,
            body,
        });
        self.trim_notices();
    }

    /// 关掉一条通知（右上角 ×）：未知 id 忽略。
    fn dismiss_notice(&mut self, id: &str) {
        self.notices.retain(|notice| notice.id != id);
    }

    /// 站内通知只留最近几条。
    fn trim_notices(&mut self) {
        let excess = self.notices.len().saturating_sub(MAX_NOTICES);
        if excess > 0 {
            self.notices.drain(0..excess);
        }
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
                    fork: format!("{MSG_FORK_PREFIX}{stem}"),
                },
            );
        }
        self.node_ids_used = used;
        self.messages.insert(session_id.to_string(), messages);
    }

    fn append_message(&mut self, session_id: &str, message: MessageVm) -> Vec<ViewPatchOp> {
        let mut message = message;
        trim_message(&mut message);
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
        // pane 关掉之后它的运行状态不会再有更新，留着只会在同名 pane 重建时
        // 冒充「上一次的退出码」。
        self.terminal_state.remove(pane_id);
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

    /// 下拉里真正可选的议题（已过状态 + 关键词筛选）。
    ///
    /// 筛选是**纯客户端**的：数据全在内存里，再发一次网络请求既慢又会让
    /// 「刚刷出来的列表」在筛选时闪一下。
    fn visible_issues(&self) -> Vec<IssueVm> {
        self.issues
            .iter()
            .filter(|issue| self.issue_label_matches(issue))
            .filter(|issue| self.filter_matches(&issue.state, &[&issue.title, &issue.assignee]))
            .cloned()
            .collect()
    }

    /// 议题是否命中标签筛选。PR 没有标签字段，这条只作用于议题。
    fn issue_label_matches(&self, issue: &IssueVm) -> bool {
        let wanted = self.repo_label_filter.trim();
        if wanted.is_empty() || wanted.eq_ignore_ascii_case("all") {
            return true;
        }
        issue.labels.iter().any(|label| label == wanted)
    }

    /// 已加载议题的标签去重列表（「全部」之后按字典序）。
    fn repo_issue_labels(&self) -> Vec<String> {
        let mut labels: BTreeSet<String> = BTreeSet::new();
        for issue in &self.issues {
            for label in &issue.labels {
                let label = label.trim();
                if !label.is_empty() {
                    labels.insert(label.to_string());
                }
            }
        }
        labels.into_iter().collect()
    }

    /// 选中的标签如果在新数据里消失了，回落到「全部」；否则用户会停在
    /// 一个永远为空的筛选上，还以为接口没返回数据。
    fn reconcile_repo_label(&mut self) {
        if self.repo_label_filter.trim().eq_ignore_ascii_case("all") {
            return;
        }
        if !self
            .repo_issue_labels()
            .iter()
            .any(|label| label == &self.repo_label_filter)
        {
            self.repo_label_filter = DEFAULT_REPO_FILTER.to_string();
        }
    }

    fn visible_pulls(&self) -> Vec<PullVm> {
        self.pulls
            .iter()
            .filter(|pull| self.filter_matches(&pull.state, &[&pull.title, &pull.branch]))
            .cloned()
            .collect()
    }

    /// 状态 + 关键词是否命中当前筛选。
    fn filter_matches(&self, state: &str, haystacks: &[&str]) -> bool {
        let wanted = self.repo_filter_state.trim().to_ascii_lowercase();
        if !wanted.is_empty() && wanted != "all" && state.trim().to_ascii_lowercase() != wanted {
            return false;
        }
        let query = self.repo_filter_query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        haystacks
            .iter()
            .any(|text| text.to_ascii_lowercase().contains(&query))
    }

    fn sync_issue_select(&mut self) {
        let visible = self.visible_issues();
        let valid = self
            .issue_select
            .map(|number| visible.iter().any(|issue| issue.number == number))
            .unwrap_or(false);
        if !valid {
            self.issue_select = visible.first().map(|issue| issue.number);
        }
    }

    fn sync_pull_select(&mut self) {
        let visible = self.visible_pulls();
        let valid = self
            .pull_select
            .map(|number| visible.iter().any(|pull| pull.number == number))
            .unwrap_or(false);
        if !valid {
            self.pull_select = visible.first().map(|pull| pull.number);
        }
    }

    /// 当前「活动」的委托：先找运行中的，其次排队中的。
    ///
    /// 对话页只挂一条委托条 —— 把 N 条全铺在输入框上方会把输入区顶出屏幕，
    /// 完整列表仍在「委托」标签页里。
    fn active_delegation(&self) -> Option<&DelegationVm> {
        self.delegations.iter().find(|delegation| {
            // 有排队位次的一律算「活动」：哪怕状态词是 provider 自己的说法，
            // 用户也需要在对话页看到「我的任务排在第几」。
            if delegation.queue_position.is_some() {
                return true;
            }
            let status = delegation.status.trim().to_ascii_lowercase();
            status == "running" || status == "queued" || status == "pending"
        })
    }

    /// 「交接给」的实际目标 Agent。
    ///
    /// 状态里存的是用户选过的那一个；还没选过（或那个 Agent 已经不在列表里）时
    /// 回落到第一个。渲染与点击共用这一个函数，避免「界面显示 A、点下去却发 B」。
    fn handoff_target(&self) -> Option<String> {
        if self
            .agents
            .iter()
            .any(|option| option.value == self.handoff_agent)
        {
            return Some(self.handoff_agent.clone());
        }
        self.agents.first().map(|option| option.value.clone())
    }

    /// 一个 Agent 当前的安装态：`AgentInstallStatus` 的最新快照优先，其次是
    /// 跟随注册表下发的 VM 字段。
    pub(crate) fn agent_install_state(
        &self,
        vm: Option<&CustomAgentVm>,
        agent_id: &str,
    ) -> AgentInstallHint {
        if let Some(hint) = self.agent_install.get(agent_id) {
            return hint.clone();
        }
        match vm {
            Some(vm) => AgentInstallHint {
                installed: vm.installed,
                version: vm.version.clone(),
                capabilities: vm.capabilities.clone(),
            },
            None => AgentInstallHint::default(),
        }
    }

    /// 这个 Agent 是否正在安装 / 升级（按钮 loading）。
    pub(crate) fn agent_installing(&self, agent_id: &str) -> bool {
        self.installing_agents.contains(agent_id)
    }

    /// 由「从这里分叉」按钮 id 反查（会话 id，消息 id）。
    ///
    /// 按钮 id 是 `msg-fork-<段>`，段来自消息节点的唯一化 id，同一棵树里不会
    /// 重复；按下标存会在「裁掉最旧消息」之后错位，所以按 id 反查。
    /// 「在代码页打开」按钮 →（会话, 消息, 工具下标）。
    fn tool_node_target(&self, node_id: &str) -> Option<(String, String, usize)> {
        let rest = node_id.strip_prefix(MSG_TOOL_OPEN_PREFIX)?;
        let (stem, index) = rest.rsplit_once("--")?;
        let index = index.parse::<usize>().ok()?;
        self.message_nodes
            .iter()
            .find(|(_, ids)| ids.stem() == stem)
            .map(|(key, _)| (key.0.clone(), key.1.clone(), index))
    }

    fn message_for_fork_node(&self, node_id: &str) -> Option<(String, String)> {
        self.message_nodes
            .iter()
            .find(|(_, ids)| ids.fork == node_id)
            .map(|(key, _)| key.clone())
    }

    /// 消息操作按钮 id → (会话 id, 消息 id)。按钮后缀是消息节点 stem。
    fn message_for_action_node(&self, node_id: &str, prefix: &str) -> Option<(String, String)> {
        let stem = node_id.strip_prefix(prefix)?;
        self.message_nodes
            .iter()
            .find(|(_, ids)| ids.stem() == stem)
            .map(|(key, _)| key.clone())
    }

    fn message_vm(&self, session_id: &str, message_id: &str) -> Option<&MessageVm> {
        self.messages
            .get(session_id)?
            .iter()
            .find(|message| message.id == message_id)
    }

    /// 切到某个会话（侧栏、委托卡片、返回父会话共用一条路径）。
    fn jump_to_session(&mut self, session_id: &str, effects: &mut Vec<Effect>) {
        self.active_session = Some(session_id.to_string());
        self.messages_loading = true;
        if let Some(session) = self.sessions.iter().find(|s| s.id == session_id) {
            if !session.agent_id.is_empty() {
                self.composer.agent = session.agent_id.clone();
            }
        }
        self.open_center_session(session_id);
        effects.push(Effect::SelectSession {
            id: session_id.to_string(),
        });
    }

    /// 委托卡片能跳到的子会话：优先运行期记录的 id，历史记录按父会话 +
    /// 标题前缀回退匹配。
    fn delegation_child_session_id(&self, delegation: &DelegationVm) -> Option<String> {
        if let Some(id) = &delegation.session_id {
            if self.sessions.iter().any(|session| &session.id == id) {
                return Some(id.clone());
            }
        }
        let expected = format!(
            "委托：{}",
            crate::text::truncate_chars(&delegation.prompt, 40)
        );
        let parent = match &delegation.parent_session_id {
            Some(parent) => parent,
            None => self.active_session.as_ref()?,
        };
        self.sessions
            .iter()
            .find(|session| {
                session.parent_id.as_deref() == Some(parent.as_str()) && session.title == expected
            })
            .map(|session| session.id.clone())
    }

    /// 把数据库里的分栏比例恢复成当前布局。
    ///
    /// 0.0 / 越界值表示「这一列还没写过」，保持当前值不动 —— 老数据没有这两列，
    /// 不能因为反序列化出 0 就把分栏压成一条线。
    fn restore_layout_ratios(&mut self) {
        let Some(workspace) = self
            .active_workspace
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|workspace| &workspace.id == id))
        else {
            return;
        };
        if let Some(ratio) = valid_ratio(workspace.split_ratio) {
            self.right_ratio = ratio;
        }
        if let Some(ratio) = valid_ratio(workspace.bottom_ratio) {
            self.bottom_ratio = ratio;
        }
    }

    /// 切换工作区后按 `open_tabs` 重建文件标签。
    ///
    /// 只在工作区真的换了时重建（[`AgentsView::tabs_workspace`] 记住上一次恢复
    /// 的是谁），否则用户刚关掉一个标签，下一次工作区刷新又把它拉回来。
    fn restore_file_tabs(&mut self) {
        let Some(workspace_id) = self.active_workspace.clone() else {
            self.file_tabs.clear();
            self.active_file_tab = None;
            self.open_file = None;
            self.tabs_workspace = None;
            return;
        };
        if self.tabs_workspace.as_deref() == Some(workspace_id.as_str()) {
            return;
        }
        let paths = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .map(|workspace| workspace.open_tabs.clone())
            .unwrap_or_default();

        // 文件树还没到（`file_paths` 为空）时无法判断「文件是否存在」，
        // 这时全部照收，不要把每一个标签都标成缺失。
        let known: BTreeSet<String> = self.file_paths.values().cloned().collect();
        let mut missing: Vec<String> = Vec::new();
        let mut tabs: Vec<FileTabVm> = Vec::new();
        for path in paths {
            if !known.is_empty() && !known.contains(&path) {
                missing.push(path);
                continue;
            }
            tabs.push(FileTabVm {
                title: file_name(&path),
                dirty: false,
                path,
            });
        }
        self.file_tabs = dedupe_file_tabs(tabs);
        self.active_file_tab = self.file_tabs.first().map(|tab| tab.path.clone());
        if self.file_tabs.is_empty() {
            self.open_file = None;
        }
        self.tabs_workspace = Some(workspace_id);
        if !missing.is_empty() {
            let shown: Vec<String> = missing.iter().take(3).map(|path| file_name(path)).collect();
            self.push_notice(
                NoticeLevel::Warning,
                "部分标签未能恢复",
                format!("{} 个文件已不在工作区：{}", missing.len(), shown.join("、")),
            );
        }
    }

    /// 确保某个路径有标签（没有就追加），并把内容状态同步过去。
    fn ensure_file_tab(&mut self, path: &str, dirty: bool) {
        if let Some(tab) = self.file_tabs.iter_mut().find(|tab| tab.path == path) {
            tab.dirty = dirty;
            return;
        }
        if self.file_tabs.len() >= MAX_FILE_TABS {
            self.file_tabs.remove(0);
        }
        self.file_tabs.push(FileTabVm {
            path: path.to_string(),
            title: file_name(path),
            dirty,
        });
    }

    /// 关闭一个文件标签；关掉最后一个时页面回到空态。
    fn close_file_tab(&mut self, path: &str, effects: &mut Vec<Effect>) {
        let Some(index) = self.file_tabs.iter().position(|tab| tab.path == path) else {
            return;
        };
        self.file_tabs.remove(index);
        effects.push(Effect::CloseFileTab {
            path: path.to_string(),
        });
        if self.active_file_tab.as_deref() == Some(path) {
            let next = self
                .file_tabs
                .get(index)
                .or_else(|| self.file_tabs.last())
                .map(|tab| tab.path.clone());
            self.active_file_tab = next.clone();
            match next {
                // 内容要跟着切过去，否则页面上留着一份「已经关掉的标签」的正文。
                Some(next) => effects.push(Effect::ActivateFileTab { path: next }),
                None => self.open_file = None,
            }
        }
        self.full_render_required.set(true);
    }

    // ───────────────────────────── 设置 ─────────────────────────────

    fn setting_key_for(&self, node_id: &str) -> Option<String> {
        self.field_ids
            .iter()
            .find(|(id, _)| id == node_id)
            .map(|(_, key)| key.clone())
    }

    fn spec_for(&self, key: &str) -> Option<&SettingSpec> {
        self.schema
            .iter()
            .chain(self.private_schema.iter())
            .find(|spec| spec.key == key)
    }

    fn all_setting_specs(&self) -> Vec<SettingSpec> {
        let mut specs = self.schema.clone();
        specs.extend(self.private_schema.iter().cloned());
        specs
    }

    /// 草稿变更即落盘：插件设置页没有「保存」按钮，改完立刻发
    /// `SaveSetting`，daemon 写 `settings.json` 后回 `SettingSaved`。
    fn set_draft_text(&mut self, key: &str, value: String, effects: &mut Vec<Effect>) {
        // 文本逐字符落盘会把半截路径写进 settings.json；先只更新草稿，
        // 由字段旁的「保存」按钮统一提交。
        if let Some(spec) = self.spec_for(key).cloned() {
            if matches!(spec.kind, SettingKind::Text) {
                let _ = self.draft.set(&spec, SettingValue::Text(value));
                return;
            }
        }
        self.commit_draft(key, SettingValue::Text(value), effects);
    }

    fn set_draft_bool(&mut self, key: &str, value: bool, effects: &mut Vec<Effect>) {
        self.commit_draft(key, SettingValue::Bool(value), effects);
    }

    fn set_draft_number(&mut self, key: &str, value: f64, effects: &mut Vec<Effect>) {
        self.commit_draft(key, SettingValue::Number(value), effects);
    }

    fn set_draft_select(&mut self, key: &str, value: &str, effects: &mut Vec<Effect>) {
        self.commit_draft(key, SettingValue::Text(value.to_string()), effects);
    }

    fn commit_draft(&mut self, key: &str, value: SettingValue, effects: &mut Vec<Effect>) {
        let Some(spec) = self.spec_for(key).cloned() else {
            return;
        };
        if self.draft.set(&spec, value).is_err() {
            return;
        }
        // 发出去的是夹紧后的值：滑块越界时 daemon 与 UI 不应各记一个数。
        if let Some(coerced) = self.draft.get(key).cloned() {
            effects.push(Effect::SaveSetting {
                key: key.to_string(),
                value: coerced,
            });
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

    /// 在原始树里按路径找节点（只读；懒加载判定用）。
    fn find_source_node(&self, path: &str) -> Option<&FileNodeVm> {
        fn walk<'a>(nodes: &'a [FileNodeVm], path: &str) -> Option<&'a FileNodeVm> {
            for node in nodes {
                if node.path == path {
                    return Some(node);
                }
                if let Some(found) = walk(&node.children, path) {
                    return Some(found);
                }
            }
            None
        }
        walk(&self.file_tree_source, path)
    }

    /// 删掉那些会话已经消失的动态标签。
    fn prune_center_dynamic(&mut self) {
        for dynamic in &mut self.center_dynamic {
            if let Some(session_id) = dynamic.session_id() {
                if let Some(session) = self.sessions.iter().find(|item| item.id == session_id) {
                    if !session.title.trim().is_empty() {
                        dynamic.label = session.title.clone();
                    }
                }
            }
        }
        self.center_dynamic
            .retain(|dynamic| match dynamic.session_id() {
                Some(id) => self.sessions.iter().any(|session| session.id == id),
                None => true,
            });
        if let Some(active) = self.center_active_dynamic.as_deref() {
            if !self
                .center_dynamic
                .iter()
                .any(|dynamic| dynamic.id() == active)
            {
                self.center_active_dynamic = None;
                self.center_tab = CenterTab::Conversation;
            }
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
        self.file_tree_source = nodes;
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

/// 标签按路径去重（保留第一次出现），并裁到展示上限。
///
/// 同一个文件被打开两次在数据上不该发生，但一旦发生就会得到两个同路径的标签，
/// 点击时前半截匹配到的永远是第一个 —— 关都关不掉。
fn dedupe_file_tabs(tabs: Vec<FileTabVm>) -> Vec<FileTabVm> {
    let mut seen = BTreeSet::new();
    let mut kept: Vec<FileTabVm> = tabs
        .into_iter()
        .filter(|tab| !tab.path.trim().is_empty())
        .filter(|tab| seen.insert(tab.path.clone()))
        .collect();
    if kept.len() > MAX_FILE_TABS {
        kept.truncate(MAX_FILE_TABS);
    }
    kept
}

fn dedupe_custom_agents(items: Vec<CustomAgentVm>) -> Vec<CustomAgentVm> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|agent| seen.insert(agent.id.clone()))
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

/// 单条消息的展示上限：[`MESSAGE_CONTENT_LIMIT`] / [`MESSAGE_THINKING_LIMIT`] /
/// [`TOOL_SUMMARY_CHARS`]。
///
/// `Messages` 与 `MessagesPage` 都走这里 —— 两条入口如果各写一份，翻页回来的
/// 消息就会比首屏的长一倍。截断提示直接追加在文本末尾（和 Markdown Widget 的
/// 处理一致），不额外占一个节点。
fn trim_message(message: &mut MessageVm) {
    message.content = truncate_bytes(
        &message.content,
        MESSAGE_CONTENT_LIMIT,
        crate::text::TRUNCATION_NOTICE,
    );
    message.thinking = truncate_bytes(
        &message.thinking,
        MESSAGE_THINKING_LIMIT,
        crate::text::TRUNCATION_NOTICE,
    );
    for call in &mut message.tool_calls {
        call.summary = crate::text::truncate_chars(&call.summary, TOOL_SUMMARY_CHARS);
    }
    // 动态 UI 原文再大也不会被解析：渲染侧只在 64 KiB 内尝试 parse，超出的
    // 直接按 `code-block` 降级。这里先截一刀，避免一条坏消息把整棵树撑大。
    if let Some(raw) = message.ui_render.as_mut() {
        if raw.len() > crate::ui_render::MAX_DYNAMIC_RAW_BYTES {
            *raw = crate::text::truncate_bytes(
                raw,
                crate::ui_render::MAX_DYNAMIC_RAW_BYTES,
                "\n…（动态块原文过长，已截断）",
            );
        }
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

/// 页面级快捷键：只在插件页面获得焦点时生效，触发后回传 `UiEvent::Shortcut`。
/// 把拖入路径并进附件：精确去重、按宿主上限截断、过长路径跳过。
///
/// 返回真正新增的路径 —— daemon 只给这些路径授权，重复 / 超限的路径不会再走
/// 一次宿主动作。宿主会校验 `MentionInput.attachments` 的条数与单条长度，超了
/// 整棵树都会被拒收，所以这里必须先裁。
fn attach_dropped_paths(
    composer: &mut ComposerState,
    paths: Vec<String>,
) -> (Vec<String>, Option<String>) {
    let filtered = crate::dropped_paths::sanitize_with_limit(
        paths,
        &composer.attachments,
        agents_protocol::host_api::MAX_MENTION_ATTACHMENTS,
    );
    composer
        .attachments
        .extend(filtered.accepted.iter().cloned());
    let reason = filtered.reason();
    (filtered.accepted, reason)
}

fn page_shortcuts() -> Vec<agents_protocol::host_api::ShortcutSpec> {
    [
        (SHORTCUT_TERMINAL_CLEAR, "cmd+shift+k", "清空当前终端"),
        (SHORTCUT_NEW_SESSION, "cmd+n", "新建会话"),
        (SHORTCUT_RESET_LAYOUT, "cmd+shift+r", "重置布局"),
    ]
    .into_iter()
    .map(|(id, key, label)| agents_protocol::host_api::ShortcutSpec {
        id: id.to_string(),
        key: key.to_string(),
        label: Some(label.to_string()),
    })
    .collect()
}

/// 在原始树里按路径找到节点（懒加载结果回填用）。
fn find_file_node<'a>(nodes: &'a mut [FileNodeVm], path: &str) -> Option<&'a mut FileNodeVm> {
    for node in nodes.iter_mut() {
        if node.path == path {
            return Some(node);
        }
        if let Some(found) = find_file_node(&mut node.children, path) {
            return Some(found);
        }
    }
    None
}

/// 客户端文件名过滤：保留命中文件与它们的祖先目录。
///
/// 服务端搜索（[`Effect::SearchFiles`]）负责「没展开的深层目录」；这里只是
/// 让已经加载到内存的树在输入时立刻收窄，避免每敲一个字都等一次往返。
fn filter_file_nodes(nodes: &[FileNodeVm], query: &str) -> Vec<FileNodeVm> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return nodes.to_vec();
    }
    let mut kept = Vec::new();
    for node in nodes {
        let children = filter_file_nodes(&node.children, &needle);
        let matches = node.label.to_lowercase().contains(&needle)
            || node.path.to_lowercase().contains(&needle);
        if matches || !children.is_empty() {
            let mut copy = node.clone();
            copy.children = children;
            copy.expanded = true;
            kept.push(copy);
        }
    }
    kept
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
            // 行尾操作 + 右键菜单：目录多「新建文件 / 新建目录」，文件只有
            // 重命名 / 删除；宿主树行操作上限 4 个，这里正好。
            let mut actions = Vec::new();
            if node.is_dir {
                actions.push(tree_action(
                    TREE_ACTION_FILE_NEW,
                    "file-plus",
                    Some("在此目录新建文件"),
                ));
                actions.push(tree_action(
                    TREE_ACTION_FILE_NEW_DIR,
                    "folder-plus",
                    Some("在此目录新建子目录"),
                ));
            }
            actions.push(tree_action(
                TREE_ACTION_FILE_RENAME,
                "pencil",
                Some("重命名"),
            ));
            actions.push(tree_action(TREE_ACTION_FILE_DELETE, "trash", Some("删除")));
            agents_protocol::TreeNode {
                id: id.clone(),
                label,
                icon: Some(if node.is_dir { "folder" } else { "file" }.to_string()),
                expanded: node.expanded || expanded.contains(&id),
                children,
                badge: None,
                actions,
                context_menu: vec![
                    menu_item(CONTEXT_NEW_FILE, "新建文件", !node.is_dir),
                    menu_item(CONTEXT_NEW_DIR, "新建目录", !node.is_dir),
                    menu_item(CONTEXT_RENAME, "重命名", false),
                    menu_item(CONTEXT_DELETE, "删除", false),
                    menu_item(CONTEXT_MOVE, "移动到目录", false),
                    menu_item(CONTEXT_COPY_PATH, "复制路径", false),
                    menu_item(CONTEXT_REVEAL, "在访达中显示", false),
                ],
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
        // 没有终端时底部只留折叠栏：纵向 Split 不该出现，但区域本身仍要在。
        assert!(!ids.iter().any(|id| id == CONTENT_VSPLIT));
        assert!(ids.iter().any(|id| id == CONTENT_HSPLIT));
        assert!(ids.iter().any(|id| id == TERMINAL_REGION));
        assert!(ids.iter().any(|id| id == COMPOSER));
        assert_eq!(view.rendered.borrow().message_count, None);
    }

    #[test]
    fn top_ratio_is_the_complement_of_bottom_ratio() {
        let view = AgentsView::default();
        let ratio = view.top_ratio();
        assert!((ratio - 0.72).abs() < 0.001);
    }

    fn popped_window(session: &str) -> PoppedWindow {
        PoppedWindow {
            window_id: "win-1".to_string(),
            content: WindowContent::Session {
                session_id: session.to_string(),
            },
            floating: false,
        }
    }

    #[test]
    fn dropping_files_on_the_composer_attaches_and_authorizes_them() {
        let mut view = AgentsView::default();
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: COMPOSER.to_string(),
            paths: vec!["/tmp/a.rs".to_string(), "/tmp/b.rs".to_string()],
        });
        assert_eq!(
            view.composer.attachments,
            vec!["/tmp/a.rs".to_string(), "/tmp/b.rs".to_string()]
        );
        assert!(matches!(
            effects.as_slice(),
            [Effect::AuthorizeDroppedPaths { paths }] if paths.len() == 2
        ));
        // 同一批再拖一次：附件不重复，也不再走授权。
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: COMPOSER.to_string(),
            paths: vec!["/tmp/a.rs".to_string()],
        });
        assert!(effects.is_empty());
        assert_eq!(view.composer.attachments.len(), 2);
    }

    #[test]
    fn composer_attachments_stop_at_the_host_limit() {
        let mut view = AgentsView::default();
        let paths: Vec<String> = (0..30).map(|index| format!("/tmp/{index}.rs")).collect();
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: COMPOSER.to_string(),
            paths,
        });
        assert_eq!(
            view.composer.attachments.len(),
            agents_protocol::host_api::MAX_MENTION_ATTACHMENTS
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::DroppedPathsRejected { reason } if reason.contains("最多 16 条")
            )),
            "附件提示要写真实上限：{effects:?}"
        );
        // 渲染出来的输入框必须仍然能被宿主校验通过（附件超限会拒收整棵树）。
        let tree = view.render();
        let report = tree.validate();
        assert!(
            report.is_ok(),
            "拖入附件后整棵树仍应能通过宿主校验：{report:?}"
        );
    }

    #[test]
    fn overlong_attachments_are_skipped_with_a_reason() {
        let mut view = AgentsView::default();
        let long = format!("/tmp/{}", "a".repeat(600));
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: COMPOSER.to_string(),
            paths: vec![long, "/tmp/ok.rs".to_string()],
        });
        assert_eq!(view.composer.attachments, vec!["/tmp/ok.rs".to_string()]);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::DroppedPathsRejected { reason } if reason.contains("超过长度上限")
            )),
            "超长路径要给出可读提示：{effects:?}"
        );
    }

    #[test]
    fn page_drop_is_capped_and_rejects_overlong_paths() {
        let mut view = AgentsView::default();
        let mut paths: Vec<String> = (0..100).map(|index| format!("/tmp/page-{index}")).collect();
        paths.push(format!("/tmp/{}", "x".repeat(600)));
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: PAGE_DROP.to_string(),
            paths,
        });
        let Some(dropped) = effects.iter().find_map(|effect| match effect {
            Effect::DropPaths { paths } => Some(paths),
            _ => None,
        }) else {
            panic!("页面拖放要产出 DropPaths");
        };
        assert_eq!(
            dropped.len(),
            agents_protocol::host_api::MAX_DROPPED_PATHS,
            "页面级路径数量必须先被截断"
        );
        let Some(reason) = effects.iter().find_map(|effect| match effect {
            Effect::DroppedPathsRejected { reason } => Some(reason.as_str()),
            _ => None,
        }) else {
            panic!("超量 / 超长要有提示");
        };
        assert!(reason.contains("超出上限"), "{reason}");
        assert!(reason.contains("超过长度上限"), "{reason}");
        assert!(view.composer.attachments.is_empty());

        // 重复路径不会再进一次 effect。
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: PAGE_DROP.to_string(),
            paths: vec!["/tmp/page-0".to_string(), "/tmp/page-0".to_string()],
        });
        let Some(dropped) = effects.iter().find_map(|effect| match effect {
            Effect::DropPaths { paths } => Some(paths),
            _ => None,
        }) else {
            panic!("去重后仍有一条");
        };
        assert_eq!(dropped, &vec!["/tmp/page-0".to_string()]);
    }

    #[test]
    fn dropping_outside_the_composer_goes_to_the_daemon() {
        let mut view = AgentsView::default();
        let effects = view.handle(UiEvent::FilesDropped {
            target_id: PAGE_DROP.to_string(),
            paths: vec!["/tmp/repo".to_string()],
        });
        assert!(matches!(
            effects.as_slice(),
            [Effect::DropPaths { paths }] if paths == &["/tmp/repo".to_string()]
        ));
        assert!(view.composer.attachments.is_empty());
    }

    #[test]
    fn window_events_use_the_window_session_and_recall_closes_it() {
        let mut view = AgentsView {
            active_session: Some("s1".to_string()),
            ..AgentsView::default()
        };
        view.apply(ViewUpdate::PoppedWindows {
            windows: vec![popped_window("s2")],
        });
        view.handle_in_window(
            "win-1",
            UiEvent::InputChanged {
                id: COMPOSER.to_string(),
                value: "只在窗口里".to_string(),
            },
        );
        assert!(view.composer.draft.is_empty(), "主窗口草稿不受子窗口影响");
        assert_eq!(
            view.window_drafts
                .get("win-1")
                .map(|draft| draft.draft.as_str()),
            Some("只在窗口里")
        );
        // 主窗口已经切到 s1：子窗口的发送仍然必须落在 s2 上。
        view.active_session = Some("s1".to_string());
        let effects = view.handle_in_window(
            "win-1",
            // 宿主的 MentionInput 在窗口里按回车/发送，发的是 ComposerSubmitted。
            UiEvent::ComposerSubmitted {
                id: COMPOSER.to_string(),
                value: "只在窗口里".to_string(),
            },
        );
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::SendPrompt { session_id, text, .. }]
                    if session_id == "s2" && text == "只在窗口里"
            ),
            "窗口内发送必须落在窗口自己的会话上：{effects:?}"
        );
        let effects = view.handle_in_window(
            "win-1",
            UiEvent::ButtonClick {
                id: WINDOW_RECALL.to_string(),
            },
        );
        assert!(matches!(
            effects.as_slice(),
            [Effect::ClosePoppedWindow { .. }]
        ));
        // 宿主已经关掉的窗口：事件一律丢弃，不能落回主窗口会话。
        assert!(view
            .handle_in_window(
                "win-9",
                UiEvent::ComposerSubmitted {
                    id: COMPOSER.to_string(),
                    value: "hi".to_string(),
                },
            )
            .is_empty());
    }

    #[test]
    fn closed_windows_drop_their_drafts() {
        let mut view = AgentsView::default();
        view.apply(ViewUpdate::PoppedWindows {
            windows: vec![popped_window("s2")],
        });
        view.window_drafts
            .insert("win-1".to_string(), ComposerState::default());
        view.apply(ViewUpdate::PoppedWindows {
            windows: Vec::new(),
        });
        assert!(view.window_drafts.is_empty());
        assert!(view.popped.is_empty());
    }

    #[test]
    fn parse_index_rejects_garbage() {
        assert_eq!(parse_index("3"), 3);
        assert_eq!(parse_index("abc"), usize::MAX);
        assert_eq!(parse_index("-1"), usize::MAX);
    }

    #[test]
    fn terminal_buffers_are_tracked_per_pane() {
        let mut view = AgentsView::default();
        for (pane_id, title) in [("term-1", "zsh 1"), ("term-2", "zsh 2")] {
            view.apply(ViewUpdate::TerminalOpened {
                pane: TerminalPaneVm {
                    pane_id: pane_id.to_string(),
                    title: title.to_string(),
                    cols: 80,
                    rows: 24,
                },
            });
        }
        view.apply(ViewUpdate::TerminalOutput {
            pane_id: "term-1".to_string(),
            bytes: 10,
        });
        view.apply(ViewUpdate::TerminalOutput {
            pane_id: "term-2".to_string(),
            bytes: 3,
        });
        view.apply(ViewUpdate::TerminalOutput {
            pane_id: "term-2".to_string(),
            bytes: 4,
        });
        assert_eq!(view.terminal_bytes.get("term-1"), Some(&10));
        assert_eq!(view.terminal_bytes.get("term-2"), Some(&7));
    }

    #[test]
    fn cmd_k_is_free_and_clear_terminal_uses_cmd_shift_k() {
        let shortcuts = page_shortcuts();
        let clear = shortcuts
            .iter()
            .find(|shortcut| shortcut.id == SHORTCUT_TERMINAL_CLEAR);
        let clear = match clear {
            Some(shortcut) => shortcut,
            None => panic!("缺少清空终端快捷键"),
        };
        assert_eq!(clear.key, "cmd+shift+k");
        assert!(
            shortcuts.iter().all(|shortcut| shortcut.key != "cmd+k"),
            "cmd+k 必须让给宿主命令面板"
        );

        let mut view = AgentsView::default();
        view.apply(ViewUpdate::TerminalOpened {
            pane: TerminalPaneVm {
                pane_id: "term-1".to_string(),
                title: "zsh".to_string(),
                cols: 80,
                rows: 24,
            },
        });
        let effects = view.handle(UiEvent::Shortcut {
            id: SHORTCUT_TERMINAL_CLEAR.to_string(),
            key: "cmd+shift+k".to_string(),
        });
        assert_eq!(
            effects,
            vec![Effect::ClearTerminal {
                pane_id: "term-1".to_string()
            }]
        );
    }

    #[test]
    fn browser_cua_actions_require_an_explicit_confirmation() {
        let mut view = AgentsView::default();
        view.handle(UiEvent::SwitchToggled {
            id: BROWSER_CUA.to_string(),
            value: true,
        });
        view.handle(UiEvent::SelectChanged {
            id: BROWSER_CUA_ACTION.to_string(),
            value: "click".to_string(),
        });
        view.handle(UiEvent::InputChanged {
            id: BROWSER_CUA_X.to_string(),
            value: "120".to_string(),
        });
        view.handle(UiEvent::InputChanged {
            id: BROWSER_CUA_Y.to_string(),
            value: "48".to_string(),
        });
        let effects = view.handle(UiEvent::ButtonClick {
            id: BROWSER_CUA_SUBMIT.to_string(),
        });
        assert_eq!(effects, vec![Effect::BrowserCuaClick { x: 120, y: 48 }]);

        // daemon 登记动作后推 Pending，插件必须再弹一次确认，批准才真的动手。
        view.apply(ViewUpdate::BrowserCuaPending {
            action_id: "browser-cua-click".to_string(),
            description: "点击页面坐标 (120, 48)".to_string(),
        });
        let ids = node_ids(&view.render());
        assert!(ids.iter().any(|id| id == MODAL_BROWSER_CONFIRM));
        let effects = view.handle(UiEvent::ButtonClick {
            id: BROWSER_CONFIRM_APPROVE.to_string(),
        });
        assert_eq!(
            effects,
            vec![Effect::BrowserConfirmAction {
                action_id: "browser-cua-click".to_string(),
                approve: true,
            }]
        );
    }

    #[test]
    fn file_context_menu_drives_create_rename_delete_and_reveal() {
        let mut view = AgentsView::default();

        // 新建文件：菜单 → 弹窗 → 输入路径 → 发 Effect。
        view.on_context_menu(RIGHT_FILES_BODY, CONTEXT_NEW_FILE, &mut Vec::new());
        let ids = node_ids(&view.render());
        assert!(ids.iter().any(|id| id == MODAL_FILE_OP));
        view.handle(UiEvent::InputChanged {
            id: FILE_OP_PATH.to_string(),
            value: "src/new.rs".to_string(),
        });
        assert_eq!(
            view.handle(UiEvent::ButtonClick {
                id: FILE_OP_OK.to_string()
            }),
            vec![Effect::CreateFileEntry {
                root: String::new(),
                path: "src/new.rs".to_string(),
            }]
        );

        // 重命名 / 移动 / 删除都按选中文件的相对路径解析。
        view.file_paths
            .insert("node-1".to_string(), "src/main.rs".to_string());
        view.on_context_menu("node-1", CONTEXT_RENAME, &mut Vec::new());
        view.handle(UiEvent::InputChanged {
            id: FILE_OP_TARGET.to_string(),
            value: "src/lib.rs".to_string(),
        });
        assert_eq!(
            view.handle(UiEvent::ButtonClick {
                id: FILE_OP_OK.to_string()
            }),
            vec![Effect::RenameEntry {
                root: String::new(),
                from: "src/main.rs".to_string(),
                to: "src/lib.rs".to_string(),
            }]
        );

        view.on_context_menu("node-1", CONTEXT_DELETE, &mut Vec::new());
        let ids = node_ids(&view.render());
        assert!(ids.iter().any(|id| id == MODAL_CONFIRM_DELETE));
        assert_eq!(
            view.handle(UiEvent::ButtonClick {
                id: CONFIRM_DELETE_OK.to_string()
            }),
            vec![Effect::DeleteEntry {
                root: String::new(),
                path: "src/main.rs".to_string(),
            }]
        );

        view.on_context_menu("node-1", CONTEXT_REVEAL, &mut Vec::new());
        let _ = view.handle(UiEvent::ButtonClick {
            id: "noop".to_string(),
        });
        let mut effects = Vec::new();
        view.on_context_menu("node-1", CONTEXT_REVEAL, &mut effects);
        assert_eq!(
            effects,
            vec![Effect::RevealInFileManager {
                path: "src/main.rs".to_string()
            }]
        );
    }
}
