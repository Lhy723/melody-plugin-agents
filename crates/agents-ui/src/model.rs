//! UI 侧视图模型（VM）。
//!
//! 这些类型是 daemon 与状态机之间**唯一**的数据契约：daemon 把数据库行、ACP
//! 事件、Git 输出翻译成 VM，状态机只读 VM 渲染，不反查任何外部存储。
//!
//! 所有字段都是「已经格式化好的展示数据」（如 `time_label`）或「可直接判定的
//! 语义值」（如 `status`）。状态机不会去解析时间戳、不会拼路径、不会数行号 ——
//! 那些属于 daemon 的活，放进 UI 只会把 I/O 混进纯函数。

use serde::{Deserialize, Serialize};

/// 视图下拉选项。
///
/// 注意：宿主根命名空间里有两个同名类型 —— 视图层的 `view::SelectOption`（本别名）
/// 与设置 Schema 的 `settings::SelectOption`。`agents-protocol` 根上的
/// `ViewSelectOption` 实际别名到了**设置**那一个，所以这里必须显式走
/// `host_api::ViewSelectOption`（= 视图层），否则 `Select.options` 会类型不符。
pub use agents_protocol::host_api::ViewSelectOption;

/// 构造一个视图下拉选项。
///
/// 视图层的 `SelectOption` 没有 `new`（只有设置 Schema 那个同名类型有），
/// 直接用结构体字面量又太吵，这里统一给一个构造入口。
pub fn option(value: impl Into<String>, label: impl Into<String>) -> ViewSelectOption {
    ViewSelectOption {
        value: value.into(),
        label: label.into(),
    }
}

/// 独立渲染的页面标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageId {
    /// 对话页。
    Conversation,
    /// 代码页。
    Code,
    /// 差异页。
    Diff,
    /// 多 Agent 看板。
    Board,
    /// Token 统计。
    Tokens,
    /// 设置页。
    Settings,
}

/// 工作区。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceVm {
    /// 工作区 id（数据库主键）。
    pub id: String,
    /// 展示名称。
    pub name: String,
    /// 仓库根目录绝对路径。
    pub root_path: String,
    /// 默认 Agent id（新建会话时预选）。
    #[serde(default)]
    pub default_agent: String,
}

/// 会话状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// 空闲。
    #[default]
    Idle,
    /// 正在跑回合。
    Running,
    /// 等待用户审批权限。
    WaitingApproval,
    /// 上一回合失败。
    Error,
}

impl SessionStatus {
    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "空闲",
            Self::Running => "运行中",
            Self::WaitingApproval => "待审批",
            Self::Error => "出错",
        }
    }

    /// 是否需要在会话树上挂状态角标。
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }
}

/// 会话。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionVm {
    /// 会话 id。
    pub id: String,
    /// 所属工作区 id。
    pub workspace_id: String,
    /// Agent id。
    #[serde(default)]
    pub agent_id: String,
    /// Agent 展示名。
    #[serde(default)]
    pub agent_label: String,
    /// 标题（首条消息摘要）。
    #[serde(default)]
    pub title: String,
    /// 状态。
    #[serde(default)]
    pub status: SessionStatus,
    /// 当前模型。
    #[serde(default)]
    pub model: String,
    /// 当前推理强度。
    #[serde(default)]
    pub reasoning: String,
    /// 当前模式。
    #[serde(default)]
    pub mode: String,
    /// 标签。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 「最后活动」的展示文案（如 `12:03`），由 daemon 格式化。
    #[serde(default)]
    pub time_label: String,
    /// Fork 来源会话 id。
    #[serde(default)]
    pub parent_id: Option<String>,
    /// 是否存在 worktree。
    #[serde(default)]
    pub has_worktree: bool,
}

/// 消息角色。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// 用户。
    User,
    /// 智能体。
    #[default]
    Assistant,
    /// 系统提示。
    System,
    /// 工具结果。
    Tool,
}

impl MessageRole {
    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "我",
            Self::Assistant => "智能体",
            Self::System => "系统",
            Self::Tool => "工具",
        }
    }
}

/// 工具调用状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    /// 已发起，未完成。
    #[default]
    Running,
    /// 成功。
    Success,
    /// 失败。
    Failed,
    /// 被拒绝（权限）。
    Rejected,
}

impl ToolCallStatus {
    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "执行中",
            Self::Success => "完成",
            Self::Failed => "失败",
            Self::Rejected => "已拒绝",
        }
    }
}

/// 一次工具调用。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallVm {
    /// 调用 id（同一条消息内唯一）。
    pub id: String,
    /// 工具名（如 `read_file`）。
    #[serde(default)]
    pub name: String,
    /// 状态。
    #[serde(default)]
    pub status: ToolCallStatus,
    /// 一行摘要（参数或结果摘要）。
    #[serde(default)]
    pub summary: String,
    /// 耗时展示文案（如 `420 毫秒`）。
    #[serde(default)]
    pub elapsed_label: String,
}

/// 一条消息。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageVm {
    /// 消息 id。
    pub id: String,
    /// 角色。
    #[serde(default)]
    pub role: MessageRole,
    /// 角色展示名（如具体 Agent 名）。
    #[serde(default)]
    pub author: String,
    /// 时间展示文案（如 `12:03`）。
    #[serde(default)]
    pub time_label: String,
    /// 正文 Markdown。
    #[serde(default)]
    pub content: String,
    /// 思考过程 Markdown。
    #[serde(default)]
    pub thinking: String,
    /// 工具调用。
    #[serde(default)]
    pub tool_calls: Vec<ToolCallVm>,
    /// 内联差异（unified diff 文本）。
    #[serde(default)]
    pub inline_diff: Option<String>,
    /// 输入 token。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token。
    #[serde(default)]
    pub output_tokens: u64,
}

/// 权限审批的一个选项。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOptionVm {
    /// 选项 id（回传给 Agent）。
    pub id: String,
    /// 展示文案。
    #[serde(default)]
    pub label: String,
}

/// 一条待审批的权限请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionVm {
    /// 所属会话。
    pub session_id: String,
    /// 请求 id。
    pub request_id: String,
    /// 标题（如「读取文件」）。
    #[serde(default)]
    pub title: String,
    /// 详情（命令、路径或参数）。
    #[serde(default)]
    pub detail: String,
    /// 可选决策。
    #[serde(default)]
    pub options: Vec<PermissionOptionVm>,
}

/// 终端面板。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalPaneVm {
    /// 局部 pane id（`term-1`），不带插件前缀。
    pub pane_id: String,
    /// 标签标题。
    #[serde(default)]
    pub title: String,
    /// 列数。
    #[serde(default)]
    pub cols: u16,
    /// 行数。
    #[serde(default)]
    pub rows: u16,
}

impl TerminalPaneVm {
    /// 宿主 `Widget("terminal")` 需要的完整 pane id。
    pub fn qualified_pane_id(&self) -> String {
        format!("{}{}", agents_protocol::PANE_PREFIX, self.pane_id)
    }
}

/// 文件树节点（daemon 给的是层级结构，UI 再分配节点 id）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNodeVm {
    /// 文件/目录绝对或相对路径。
    pub path: String,
    /// 展示名。
    #[serde(default)]
    pub label: String,
    /// 是否目录。
    #[serde(default)]
    pub is_dir: bool,
    /// 是否默认展开。
    #[serde(default)]
    pub expanded: bool,
    /// 子节点。
    #[serde(default)]
    pub children: Vec<FileNodeVm>,
}

/// 当前打开的文件。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFileVm {
    /// 路径。
    pub path: String,
    /// 语言标识（用于 code-view / 编辑器高亮）。
    #[serde(default)]
    pub language: String,
    /// 内容。
    #[serde(default)]
    pub content: String,
    /// 是否有未保存改动。
    #[serde(default)]
    pub dirty: bool,
}

impl OpenFileVm {
    /// 宿主编辑器（`Textarea` / `Input`）与 `code-view` 都只接受 16 KiB 字符。
    ///
    /// 超过就只能只读展示：硬塞进可编辑控件会被宿主校验直接拒绝整棵树。
    pub fn is_read_only(&self) -> bool {
        self.content.chars().count() > EDITABLE_CHAR_LIMIT
    }
}

/// 可编辑文本的字符上限（与宿主 `MAX_TEXT_LEN` 对齐）。
pub const EDITABLE_CHAR_LIMIT: usize = 16 * 1024;

/// 差异展示模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffMode {
    /// 单栏统一视图。
    #[default]
    Unified,
    /// 双栏并排视图。
    SideBySide,
}

impl DiffMode {
    /// 传给 `diff-view` 的 `mode` 值（宿主只认这两个字符串）。
    pub fn as_prop(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::SideBySide => "side_by_side",
        }
    }
}

/// 当前差异。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffVm {
    /// 文件路径。
    pub path: String,
    /// unified diff 文本。
    #[serde(default)]
    pub diff: String,
    /// 可裁决的冲突块数量。
    #[serde(default)]
    pub hunk_count: usize,
}

/// 议题（Issue）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueVm {
    /// 编号。
    pub number: u64,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 状态（如 `open`）。
    #[serde(default)]
    pub state: String,
    /// 负责人。
    #[serde(default)]
    pub assignee: String,
}

/// 拉取请求（PR / MR）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullVm {
    /// 编号。
    pub number: u64,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 状态。
    #[serde(default)]
    pub state: String,
    /// 源分支。
    #[serde(default)]
    pub branch: String,
    /// 网页地址（「在浏览器打开」用）。
    #[serde(default)]
    pub url: String,
    /// 是否可合并。
    #[serde(default)]
    pub mergeable: bool,
}

/// 一次 CI 检查。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckVm {
    /// 检查名。
    pub name: String,
    /// 结论（`success` / `failure` / `pending`）。
    #[serde(default)]
    pub conclusion: String,
}

/// 待办状态。
///
/// 与 `agents-db::TodoStatus` / `agents-runtime::todos::TodoStatus` **逐态对齐**
/// （queued / running / review / merged / failed / cancelled）：daemon 直接把
/// 数据库的 `status` 放进 [`TodoVm`]，两套词表一旦不同，`review` / `failed`
/// 会在反序列化时被拒。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// 排队中。
    #[default]
    Queued,
    /// 执行中。
    Running,
    /// 已产出改动，等待审查。
    Review,
    /// 已合并。
    Merged,
    /// 执行失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl TodoStatus {
    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "排队",
            Self::Running => "执行中",
            Self::Review => "待审查",
            Self::Merged => "已合并",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    /// 是否终态。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Failed | Self::Cancelled)
    }
}

/// 一条待办。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoVm {
    /// id。
    pub id: String,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 状态。
    #[serde(default)]
    pub status: TodoStatus,
    /// 目标 Agent。
    #[serde(default)]
    pub agent_id: String,
    /// worktree 路径。
    #[serde(default)]
    pub worktree_path: String,
}

/// 看板上的一张会话卡片。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BoardCardVm {
    /// 会话 id。
    pub session_id: String,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// Agent 展示名。
    #[serde(default)]
    pub agent_label: String,
    /// 状态。
    #[serde(default)]
    pub status: SessionStatus,
    /// 进度（0.0..=1.0）。
    #[serde(default)]
    pub progress: f32,
    /// 耗时展示文案。
    #[serde(default)]
    pub elapsed_label: String,
}

/// 单日用量。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DayUsageVm {
    /// 日期展示文案（如 `12-05`）。
    pub date_label: String,
    /// 输入 token。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token。
    #[serde(default)]
    pub output_tokens: u64,
    /// 缓存读取 token。
    #[serde(default)]
    pub cache_tokens: u64,
    /// 估算成本（美元）。
    #[serde(default)]
    pub cost_usd: f64,
}

/// 单个模型的用量。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageVm {
    /// 模型名。
    pub model: String,
    /// 输入 token。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token。
    #[serde(default)]
    pub output_tokens: u64,
    /// 缓存 token。
    #[serde(default)]
    pub cache_tokens: u64,
    /// 成本。
    #[serde(default)]
    pub cost_usd: f64,
}

/// Token 统计快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenSummaryVm {
    /// 按天的用量（趋势图与热力图的数据源）。
    #[serde(default)]
    pub days: Vec<DayUsageVm>,
    /// 按模型的用量（表格数据源）。
    #[serde(default)]
    pub models: Vec<ModelUsageVm>,
    /// 总计输入。
    #[serde(default)]
    pub total_input: u64,
    /// 总计输出。
    #[serde(default)]
    pub total_output: u64,
    /// 总计缓存。
    #[serde(default)]
    pub total_cache: u64,
    /// 总计成本。
    #[serde(default)]
    pub total_cost_usd: f64,
}

/// 今日用量（侧栏卡片）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageToday {
    /// 输入 token。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token。
    #[serde(default)]
    pub output_tokens: u64,
    /// 缓存 token。
    #[serde(default)]
    pub cache_tokens: u64,
}

/// 已安装的技能。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillVm {
    /// id。
    pub id: String,
    /// 名称。
    #[serde(default)]
    pub name: String,
    /// 归属 Agent。
    #[serde(default)]
    pub agent_id: String,
    /// 是否启用。
    #[serde(default)]
    pub enabled: bool,
}

/// 一个 MCP Server。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerVm {
    /// id。
    pub id: String,
    /// 名称。
    #[serde(default)]
    pub name: String,
    /// 传输方式（`stdio` / `http`）。
    #[serde(default)]
    pub transport: String,
    /// 是否启用。
    #[serde(default)]
    pub enabled: bool,
}

/// 一条自动化（Cron）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationVm {
    /// id。
    pub id: String,
    /// 名称。
    #[serde(default)]
    pub name: String,
    /// Cron 表达式（数据库/运行时字段名是 `cron_expr`，两种写法都接受）。
    #[serde(default, alias = "cron_expr")]
    pub cron: String,
    /// 是否启用。
    #[serde(default)]
    pub enabled: bool,
    /// 上次运行结果。
    #[serde(default)]
    pub last_status: String,
}

/// 一个可调试的浏览器标签页。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTabVm {
    /// 标签页 id（浏览器侧唯一）。
    pub id: String,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 地址。
    #[serde(default)]
    pub url: String,
    /// 是否是当前激活标签。
    #[serde(default)]
    pub active: bool,
}

/// 浏览器审计日志的一条。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserAuditVm {
    /// 发生时间（daemon 已格式化）。
    #[serde(default)]
    pub at: String,
    /// 动作说明。
    #[serde(default)]
    pub action: String,
    /// 结果（`ok` / `failure` …，展示前过 [`status_label`]）。
    #[serde(default)]
    pub result: String,
}

/// 一个仓库连接。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConnectionVm {
    /// 连接 id。
    pub id: String,
    /// 服务商（`github` / `gitlab` / `gitea` / `forgejo`）。
    #[serde(default)]
    pub provider: String,
    /// 服务地址。
    #[serde(default)]
    pub base_url: String,
    /// 仓库所有者。
    #[serde(default)]
    pub owner: String,
    /// 仓库名。
    #[serde(default)]
    pub repo: String,
    /// 连接状态（`ok` / `failure` / `unknown` …，展示前过 [`status_label`]）。
    #[serde(default)]
    pub status: String,
}

/// 一个委托任务（把一段提示词交给另一个 Agent 在指定工作区执行）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationVm {
    /// 任务 id。
    pub task_id: String,
    /// 目标 Agent 展示名。
    #[serde(default)]
    pub agent: String,
    /// 交给对方的提示词。
    #[serde(default)]
    pub prompt: String,
    /// 进度（0..=100）。
    #[serde(default)]
    pub percent: u8,
    /// 最新一条回执。
    #[serde(default)]
    pub message: String,
    /// 状态（`queued` / `running` / `done` / `failed` …，展示前过 [`status_label`]）。
    #[serde(default)]
    pub status: String,
}

/// 把 daemon 送来的英文状态词翻成中文。
///
/// 仓库议题/PR、CI 检查、自动化、委托的状态都是**自由字符串**（不同 provider
/// 用词不同），直接渲染会在中文界面里露出 `open` / `merged` / `queued`。这里
/// 是唯一一张映射表：认识的词翻成中文，不认识的按原样保留 —— 宁可露出原始值，
/// 也不要把「已拒绝」显示成「未知」。
pub fn status_label(raw: &str) -> String {
    let key = raw.trim();
    let label = match key.to_ascii_lowercase().as_str() {
        "open" => "待处理",
        "closed" => "已关闭",
        "merged" => "已合并",
        "draft" => "草稿",
        "ok" => "正常",
        "success" => "成功",
        "failure" | "failed" => "失败",
        "error" => "出错",
        "pending" => "等待中",
        "skipped" => "已跳过",
        "queued" => "排队",
        "running" => "运行中",
        "review" => "待审查",
        "done" => "已完成",
        "cancelled" | "canceled" => "已取消",
        "unknown" | "" => "未知",
        _ => return key.to_string(),
    };
    label.to_string()
}

/// 通知级别。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// 普通信息。
    #[default]
    Info,
    /// 成功。
    Success,
    /// 警告。
    Warning,
    /// 错误。
    Danger,
}

impl NoticeLevel {
    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "提示",
            Self::Success => "成功",
            Self::Warning => "警告",
            Self::Danger => "错误",
        }
    }
}

/// 一条站内通知。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeVm {
    /// 级别。
    #[serde(default)]
    pub level: NoticeLevel,
    /// 标题。
    pub title: String,
    /// 正文。
    #[serde(default)]
    pub body: String,
}

/// 一条检索命中。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHitVm {
    /// 会话 id。
    pub session_id: String,
    /// 会话标题（数据库 `SearchHit.title` 直接映射过来，两种字段名都接受）。
    #[serde(default, alias = "title")]
    pub session_title: String,
    /// 片段。
    #[serde(default)]
    pub snippet: String,
}

/// 检索范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    /// 只搜当前会话。
    #[default]
    Session,
    /// 搜全部会话与工作区。
    All,
}

impl SearchScope {
    /// 传给 `SidebarSearchScope` 下拉的选项值。
    pub fn as_value(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::All => "all",
        }
    }

    /// 从下拉值还原；无法识别时回落默认范围。
    pub fn from_value(value: &str) -> Self {
        match value {
            "all" => Self::All,
            _ => Self::Session,
        }
    }
}

/// 对话输入区的状态。
///
/// 这些字段全部是「用户还没提交的意图」，没有一条会落库；提交时整体塞进
/// [`crate::Effect::SendPrompt`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerState {
    /// 正文草稿。
    pub draft: String,
    /// 附件标识（`file:src/main.rs` / `skill:review` …）。
    pub attachments: Vec<String>,
    /// 选中的 Agent id。
    pub agent: String,
    /// 选中的模型。
    pub model: String,
    /// 选中的推理强度。
    pub reasoning: String,
    /// 选中的模式。
    pub mode: String,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            draft: String::new(),
            attachments: Vec::new(),
            agent: DEFAULT_AGENT.to_string(),
            model: DEFAULT_MODEL.to_string(),
            reasoning: DEFAULT_REASONING.to_string(),
            mode: DEFAULT_MODE.to_string(),
        }
    }
}

impl ComposerState {
    /// 是否有可发送的正文（只有附件不算）。
    pub fn has_text(&self) -> bool {
        !self.draft.trim().is_empty()
    }
}

/// 兜底 Agent 的 id（与 [`fallback_agents`] 的第一项一致）。
///
/// 新建会话、待办、技能安装都要一个「非空」的 Agent，否则下拉框在没有注册表
/// 时会渲染出一个悬空选中值，宿主直接拒绝整棵树。
pub const DEFAULT_AGENT: &str = "claude-code";

/// 默认模型选项值。
pub const DEFAULT_MODEL: &str = "default";
/// 默认推理强度选项值。
pub const DEFAULT_REASONING: &str = "medium";
/// 默认模式选项值。
pub const DEFAULT_MODE: &str = "agent";

/// 内置 Agent 兜底列表：daemon 还没注入注册表时也要能渲染出合法的 `Select`。
///
/// 这里只放「展示名 + id」，不含任何启动命令 —— 真正的注册表在 `agents-acp`，
/// 通过 [`crate::ViewUpdate::Agents`] 覆盖这份兜底。
pub fn fallback_agents() -> Vec<ViewSelectOption> {
    vec![
        option("claude-code", "Claude Code"),
        option("codex", "Codex CLI"),
        option("gemini", "Gemini CLI"),
    ]
}

/// 内置模型兜底列表。
pub fn fallback_models() -> Vec<ViewSelectOption> {
    vec![option(DEFAULT_MODEL, "默认模型")]
}

/// 推理强度选项（固定四档，对应 ACP 的 `reasoning_effort`）。
pub fn reasoning_options() -> Vec<ViewSelectOption> {
    vec![
        option("low", "低"),
        option("medium", "中"),
        option("high", "高"),
    ]
}

/// 模式选项（对应 Codeg 的规划 / 执行 / 询问三态）。
pub fn mode_options() -> Vec<ViewSelectOption> {
    vec![
        option("agent", "执行"),
        option("plan", "规划"),
        option("ask", "询问"),
    ]
}

/// 默认同步目标 id。
pub const DEFAULT_SYNC_CONFIG: &str = "local";

/// 同步目标的兜底列表。
///
/// WebDAV / 备份目标由 daemon 从 `sync_configs` 表读出后用
/// [`crate::ViewUpdate::SyncConfigs`] 覆盖；在它到达之前先给一个「本机」目标，
/// 保证下拉框永远有合法选项。
pub fn default_sync_configs() -> Vec<ViewSelectOption> {
    vec![option(DEFAULT_SYNC_CONFIG, "本机默认配置")]
}

/// 差异模式选项。
pub fn diff_mode_options() -> Vec<ViewSelectOption> {
    vec![option("unified", "单栏"), option("side_by_side", "双栏")]
}

/// 检索范围选项。
pub fn search_scope_options() -> Vec<ViewSelectOption> {
    vec![option("session", "当前会话"), option("all", "全部")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_maps_to_chinese_labels() {
        assert_eq!(SessionStatus::Running.label(), "运行中");
        assert!(SessionStatus::WaitingApproval.is_busy());
        assert!(!SessionStatus::Idle.is_busy());
    }

    #[test]
    fn terminal_pane_ids_are_qualified_with_the_plugin_prefix() {
        let pane = TerminalPaneVm {
            pane_id: "term-1".to_string(),
            ..TerminalPaneVm::default()
        };
        assert_eq!(pane.qualified_pane_id(), "melody.agents:term-1");
    }

    #[test]
    fn editable_files_stop_at_the_host_text_limit() {
        let mut file = OpenFileVm {
            content: "a".repeat(EDITABLE_CHAR_LIMIT),
            ..OpenFileVm::default()
        };
        assert!(!file.is_read_only());
        file.content.push('b');
        assert!(file.is_read_only());
    }

    #[test]
    fn composer_needs_real_text_not_just_attachments() {
        let mut composer = ComposerState::default();
        composer.attachments.push("file:a.md".to_string());
        assert!(!composer.has_text());
        composer.draft = "  你好  ".to_string();
        assert!(composer.has_text());
    }

    /// 待办状态必须覆盖 db/runtime 的六态（audit C2）：少一个状态就会让
    /// `ViewUpdate` 里的 `review` / `failed` 反序列化失败。
    #[test]
    fn todo_status_covers_all_six_states() {
        for (status, label) in [
            (TodoStatus::Queued, "排队"),
            (TodoStatus::Running, "执行中"),
            (TodoStatus::Review, "待审查"),
            (TodoStatus::Merged, "已合并"),
            (TodoStatus::Failed, "失败"),
            (TodoStatus::Cancelled, "已取消"),
        ] {
            assert_eq!(status.label(), label);
        }
        assert!(TodoStatus::Merged.is_terminal());
        assert!(TodoStatus::Failed.is_terminal());
        assert!(!TodoStatus::Review.is_terminal());
    }

    #[test]
    fn status_words_are_translated_to_chinese() {
        for (raw, expected) in [
            ("open", "待处理"),
            ("closed", "已关闭"),
            ("merged", "已合并"),
            ("draft", "草稿"),
            ("ok", "正常"),
            ("success", "成功"),
            ("failure", "失败"),
            ("pending", "等待中"),
            ("skipped", "已跳过"),
            ("queued", "排队"),
            ("running", "运行中"),
            ("review", "待审查"),
            ("done", "已完成"),
            ("failed", "失败"),
            ("cancelled", "已取消"),
            ("unknown", "未知"),
        ] {
            assert_eq!(status_label(raw), expected, "状态 {raw} 的文案");
        }
        // 不认识的词原样保留，不把信息抹成「未知」。
        assert_eq!(status_label("waiting-review"), "waiting-review");
        assert_eq!(status_label(""), "未知");
    }

    /// 新 VM 的字段可以缺省（daemon 只推它知道的那几列）。
    #[test]
    fn new_view_models_tolerate_partial_payloads() -> Result<(), serde_json::Error> {
        let tab: BrowserTabVm = serde_json::from_str(r#"{"id":"t1"}"#)?;
        assert!(tab.title.is_empty());
        let delegation: DelegationVm = serde_json::from_str(r#"{"task_id":"k1","percent":40}"#)?;
        assert_eq!(delegation.percent, 40);
        let connection: RepoConnectionVm = serde_json::from_str(
            r#"{"id":"c1","provider":"github","owner":"Lhy723","repo":"melody-alpha"}"#,
        )?;
        assert_eq!(connection.repo, "melody-alpha");
        Ok(())
    }

    /// 数据库/运行时字段名（`cron_expr`、`title`）可以直接反序列化进 UI 模型
    /// （audit C4 / C6）。
    #[test]
    fn view_models_accept_database_field_names() -> Result<(), serde_json::Error> {
        let automation: AutomationVm = serde_json::from_str(
            r#"{"id":"a1","name":"每日构建","cron_expr":"*/5 * * * *","enabled":true}"#,
        )?;
        assert_eq!(automation.cron, "*/5 * * * *");
        assert_eq!(
            serde_json::to_value(&automation)?
                .get("cron")
                .and_then(|v| v.as_str()),
            Some("*/5 * * * *")
        );

        let hit: SearchHitVm =
            serde_json::from_str(r#"{"session_id":"s1","title":"会话标题","snippet":"片段"}"#)?;
        assert_eq!(hit.session_title, "会话标题");
        Ok(())
    }
}
