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
///
/// 三个新增字段都是「上次退出时的界面形态」：两个分栏比例与打开的文件标签。
/// 它们由 daemon 从 `workspaces` 表读出后一并推送，切换工作区时据此恢复版式。
/// 老数据没有这三列，`serde(default)` 让旧 JSON 照常反序列化（0.0 / 空列表表示
/// 「没有保存过」，恢复逻辑会跳过而不是把分栏压成 0）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    /// 上次退出时的水平分栏比例（中间区占比，0..1）。
    #[serde(default)]
    pub split_ratio: f64,
    /// 上次退出时的底部终端占比（0..1）。
    #[serde(default)]
    pub bottom_ratio: f64,
    /// 上次退出时打开的文件标签（路径列表，按打开顺序）。
    #[serde(default)]
    pub open_tabs: Vec<String>,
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
    /// 是否是从外部历史文件导入的会话（只读回放，除非用户继续发送）。
    #[serde(default)]
    pub imported: bool,
    /// 导入源文件当前是否还在（`false` 表示源已失效，只能看库内副本）。
    #[serde(default)]
    pub history_alive: bool,
    /// 是否已经有可续接的 ACP 会话 id。
    #[serde(default)]
    pub resumable: bool,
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
    /// 耗时展示文案（如 `420 毫秒`）；`elapsed_ms` 缺失时为空串。
    #[serde(default)]
    pub elapsed_label: String,
    /// 完整入参预览（展开详情时展示，最多 4 KiB）。
    ///
    /// `summary` 只用于折叠态的一行简述，不再承担「看参数」的职责；展开后
    /// 展示这里保留的结构化/原始入参，避免 160 字截断丢内容。
    #[serde(default)]
    pub input_preview: Option<String>,
    /// 完整输出/结果预览（展开详情时展示，最多 4 KiB）。
    #[serde(default)]
    pub output_preview: Option<String>,
    /// 文件改动类工具的目标路径（供「在代码页打开」）。
    #[serde(default)]
    pub diff_path: Option<String>,
    /// 工具开始到完成的真实耗时（毫秒）。
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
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
    /// 消息内动态 UI 的原始 JSON（`{"blocks":[...]}`，由 daemon 生成）。
    ///
    /// UI 只认白名单里的四种块；解析失败 / 未知类型都在 `ui_render` 模块里
    /// 降级并给出中文说明，绝不把原始 JSON 当 HTML/JS 执行。
    #[serde(default)]
    pub ui_render: Option<String>,
}

/// 权限审批的一个选项。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOptionVm {
    /// 选项 id（回传给 Agent）。
    pub id: String,
    /// 展示文案。
    #[serde(default)]
    pub label: String,
    /// 作用域提示（如「本次」「本会话」「始终允许」）。
    #[serde(default)]
    pub scope: Option<String>,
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
    /// 审批类型：`command` / `diff` / `plan` / `url` / `other`。
    #[serde(default)]
    pub kind: String,
    /// 结构化摘要（工具种类 + 关键目标，审批卡标题下方展示）。
    #[serde(default)]
    pub summary: String,
    /// 当前待审批队列长度（含本条）。
    #[serde(default)]
    pub queued_count: u32,
    /// 可选决策。
    #[serde(default)]
    pub options: Vec<PermissionOptionVm>,
}

impl PermissionVm {
    /// 审批类型的中文标签。
    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "command" => "命令执行",
            "diff" => "文件改动",
            "plan" => "计划确认",
            "url" => "网络访问",
            _ => "权限审批",
        }
    }

    /// 队列提示：只有排队时才显示「第几条 / 共几条」。
    pub fn queue_label(&self) -> Option<String> {
        if self.queued_count > 1 {
            Some(format!("待审批队列：共 {} 条", self.queued_count))
        } else {
            None
        }
    }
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

/// 旧 daemon 不带 `editable` 字段：默认按可编辑处理，保持兼容。
fn editable_by_default() -> bool {
    true
}

/// 当前打开的文件。
///
/// `Default` 表示「没有打开文件」（`editable=false`）；反序列化时缺省
/// `editable` 由 [`editable_by_default`] 补成 `true`，两者语义不同。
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
    /// daemon 判定是否允许编辑保存（大文件 / 非 UTF-8 为 `false`）。
    ///
    /// `serde` 默认 `true`：旧版本 daemon 的 `FileContent` 里没有这个字段，
    /// 不能因为升级 UI 就把正常文件全变成只读。
    #[serde(default = "editable_by_default")]
    pub editable: bool,
    /// 只读原因（「文件过大，仅显示前 256 KiB」之类）；可编辑时为空。
    #[serde(default)]
    pub notice: String,
    /// 内容是否被截断（只展示前 256 KiB）。
    #[serde(default)]
    pub truncated: bool,
}

impl OpenFileVm {
    /// 宿主 `CodeEditor` 接受 256 KiB 字符；超过就只能只读展示，否则宿主会
    /// 直接拒绝整棵树。daemon 显式标了 `editable=false`（大文件 / 非 UTF-8）
    /// 时同样只读 —— 那类内容截断过，保存回去会覆盖掉文件尾部。
    pub fn is_read_only(&self) -> bool {
        !self.editable || self.content.chars().count() > EDITABLE_CHAR_LIMIT
    }

    /// 只读原因（没有 `notice` 时给一句兜底文案）。
    pub fn read_only_reason(&self) -> String {
        if !self.notice.is_empty() {
            self.notice.clone()
        } else {
            "当前文件只读，无法保存".to_string()
        }
    }
}

/// 可编辑文本的字符上限（与宿主 `MAX_CODE_EDITOR_LEN` = 256 KiB 对齐）。
pub const EDITABLE_CHAR_LIMIT: usize = 256 * 1024;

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
    /// 标签（用于客户端筛选；标签文案来自平台，本身不翻译）。
    #[serde(default)]
    pub labels: Vec<String>,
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

/// 一个拉取请求里的单个文件变更。
///
/// `status` 是平台原始值（`added` / `modified` / `removed` / `renamed` …），
/// 展示前过 [`status_label`] 的同表翻译；`old_path` 只在重命名时出现。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeVm {
    /// 新路径。
    #[serde(default)]
    pub path: String,
    /// 旧路径（重命名时由平台给出）。
    #[serde(default)]
    pub old_path: Option<String>,
    /// 变更类型（平台原始值）。
    #[serde(default)]
    pub status: String,
    /// 新增行数。
    #[serde(default)]
    pub additions: u64,
    /// 删除行数。
    #[serde(default)]
    pub deletions: u64,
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
    /// 优先级（0 低 / 1 普通 / 2 高）。
    #[serde(default)]
    pub priority: u8,
    /// worktree 路径。
    #[serde(default)]
    pub worktree_path: String,
    /// 改动摘要（daemon 用 `git diff --stat` 折算好的一句话）。
    #[serde(default)]
    pub diff_summary: String,
    /// 是否允许合并。
    ///
    /// 由 daemon 判定（只有 `review` 且门禁通过才是真），UI 不猜：猜错的代价是
    /// 让一个还没审查的改动被一键合进主分支。
    #[serde(default)]
    pub can_merge: bool,
    /// 是否已暂停。
    ///
    /// 暂停只表示「不再往下跑」：worktree、改动、排队位置都保留。合并 / 丢弃
    /// 的规则不受它影响 —— 已暂停的改动照样可以审查合并，也可以丢弃。
    #[serde(default)]
    pub paused: bool,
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
    /// 当前正在执行/最近一次执行的工具名。
    #[serde(default)]
    pub current_tool: String,
    /// 本回合已消耗的 token。
    #[serde(default)]
    pub tokens: u64,
    /// 最近一段输出（daemon 已裁成一行摘要）。
    #[serde(default)]
    pub recent: String,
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

/// Token 筛选里「全部」的占位值。
///
/// 宿主拒绝空 `value` 的选项，所以下拉里不能用空串表示「不限」；查询条件里
/// 仍然是空串，两者在视图层转换。
pub const TOKEN_FILTER_ALL: &str = "__all__";

/// Token 明细表每页条数。
///
/// daemon 的分页查询与 UI 的「共 N 页」都用它：两边各写一个数字迟早会不一致
/// （界面显示 50 条、SQL 只取 20 条）。
pub const TOKEN_PAGE_SIZE: u32 = 50;

/// 一条用量明细（Token 页的表格行）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenDetailVm {
    /// 日期展示文案（`MM-DD`）。
    #[serde(default)]
    pub date_label: String,
    /// Agent 展示名（未知时回落到 id）。
    #[serde(default)]
    pub agent: String,
    /// 模型名。
    #[serde(default)]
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
    /// 成本（美元）。
    #[serde(default)]
    pub cost_usd: f64,
}

/// Token 页当前的查询条件（筛选 + 页码）。
///
/// UI 保存它、daemon 读它：两边用同一个类型，避免「界面选了 30 天、SQL 还在按
/// 全部时间算」这种口径漂移。空串一律表示「不限」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenQuery {
    /// 工作区 id（空 = 全部）。
    pub workspace_id: String,
    /// Agent id（空 = 全部）。
    pub agent_id: String,
    /// 模型名（空 = 全部）。
    pub model: String,
    /// 时间范围（`7d` / `30d` / `90d` / `all`）。
    pub range: String,
    /// 当前页（1 起）。
    pub page: u32,
}

impl Default for TokenQuery {
    fn default() -> Self {
        Self {
            workspace_id: String::new(),
            agent_id: String::new(),
            model: String::new(),
            range: "30d".to_string(),
            page: 1,
        }
    }
}

impl TokenQuery {
    /// 时间范围对应的天数（`all` 返回 `None` = 不限）。
    pub fn range_days(&self) -> Option<i64> {
        match self.range.trim() {
            "7d" => Some(7),
            "30d" => Some(30),
            "90d" => Some(90),
            _ => None,
        }
    }

    /// 时间范围的中文标签。
    pub fn range_label(&self) -> &'static str {
        match self.range.trim() {
            "7d" => "近 7 天",
            "90d" => "近 90 天",
            "all" => "全部",
            _ => "近 30 天",
        }
    }

    /// 改筛选条件时把页码拉回第 1 页（否则会停在一个已经不存在的页上）。
    pub fn with_page(&self, page: u32) -> Self {
        Self {
            page: page.max(1),
            ..self.clone()
        }
    }

    /// 把下拉里选到的原始值转成查询条件值（`__all__` → 空串）。
    pub fn normalize_selection(value: &str) -> String {
        if value == TOKEN_FILTER_ALL {
            String::new()
        } else {
            value.to_string()
        }
    }

    /// 把查询条件值转成下拉能显示的值（空串 → `__all__`）。
    pub fn selection_value(value: &str) -> &str {
        if value.is_empty() {
            TOKEN_FILTER_ALL
        } else {
            value
        }
    }
}

/// 明细表的分页状态（1 起）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenPageVm {
    /// 当前页（1 起）。
    #[serde(default)]
    pub page: u32,
    /// 每页条数。
    #[serde(default)]
    pub page_size: u32,
    /// 命中总条数。
    #[serde(default)]
    pub total_rows: i64,
    /// 总页数（`total_rows == 0` 时为 1，界面显示「第 1 / 1 页」）。
    #[serde(default)]
    pub total_pages: u32,
}

/// Token 页的筛选候选值与当前选中值。
///
/// 候选值由 daemon 从真实数据里 `DISTINCT` 出来：写死一份 Agent / 模型清单
/// 会在用户装了自定义 Agent 后立刻对不上。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenFilterVm {
    /// 工作区候选。
    #[serde(default)]
    pub workspaces: Vec<ViewSelectOption>,
    /// Agent 候选。
    #[serde(default)]
    pub agents: Vec<ViewSelectOption>,
    /// 模型候选。
    #[serde(default)]
    pub models: Vec<ViewSelectOption>,
    /// 当前选中的工作区（空串 = 全部）。
    #[serde(default)]
    pub workspace_id: String,
    /// 当前选中的 Agent（空串 = 全部）。
    #[serde(default)]
    pub agent_id: String,
    /// 当前选中的模型（空串 = 全部）。
    #[serde(default)]
    pub model: String,
    /// 当前选中的时间范围（`7d` / `30d` / `90d` / `all`）。
    #[serde(default)]
    pub range: String,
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
    /// 一句补充说明（如「有 2 个模型未定价，成本按 0 计」）。
    ///
    /// 由 daemon 判定并给出：UI 不能靠 `total_cost_usd == 0.0` 反推「没花钱」，
    /// 那既可能是真的用了免费模型，也可能是压根没有价格表。
    #[serde(default)]
    pub note: String,
    /// 明细行（当前筛选 + 当前页）。
    #[serde(default)]
    pub details: Vec<TokenDetailVm>,
    /// 明细分页状态。
    #[serde(default)]
    pub page: TokenPageVm,
    /// 筛选候选值与当前选中值。
    #[serde(default)]
    pub filter: TokenFilterVm,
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
    /// 注入说明（空串 = 配置完整可注入；否则说明缺了什么字段）。
    #[serde(default)]
    pub note: String,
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
    /// 到点后交给 Agent 的提示词（编辑时回填）。
    #[serde(default)]
    pub prompt: Option<String>,
    /// 下次运行时刻（Unix 秒，UTC）。
    #[serde(default)]
    pub next_run_at: Option<i64>,
    /// 是否正在运行（手动触发或到点触发都算）。
    ///
    /// 运行中的自动化不能再「立即运行」：连点两次等于在同一份工作区里并行跑两遍
    /// 同一段提示词，产物会互相覆盖。
    #[serde(default)]
    pub running: bool,
    /// 离线漏跑时是否在启动后补跑一次（默认 false：只写 `skipped` 审计记录）。
    #[serde(default)]
    pub catch_up_missed: bool,
}

/// 一个打开的文件标签。
///
/// 标签是「用户的工作现场」，与 [`OpenFileVm`] 分开：`open_file` 是当前正在看的
/// 那一份内容，标签列表是顶上一排 chip。关掉一个标签不等于关掉文件，切换标签
/// 才会触发一次 `ActivateFileTab` 去把内容换过来。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTabVm {
    /// 文件路径（标签的唯一键）。
    pub path: String,
    /// 展示标题（daemon 可以给更短的名字；为空时取路径的文件名）。
    #[serde(default)]
    pub title: String,
    /// 是否有未保存改动。
    #[serde(default)]
    pub dirty: bool,
}

impl FileTabVm {
    /// 标签上实际显示的短标题。
    pub fn display_title(&self) -> String {
        if self.title.trim().is_empty() {
            file_name(&self.path)
        } else {
            self.title.clone()
        }
    }
}

/// 路径的文件名部分（没有分隔符时原样返回）。
pub fn file_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => trimmed.to_string(),
    }
}

/// 一条 Git 提交（Git 面板的「最近提交」）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitVm {
    /// 完整 sha。
    pub sha: String,
    /// 短 sha（7 位）。
    #[serde(default)]
    pub short_sha: String,
    /// 提交标题（单行）。
    #[serde(default)]
    pub summary: String,
    /// 作者名。
    #[serde(default)]
    pub author: String,
    /// 作者时间（daemon 已格式化）。
    #[serde(default)]
    pub time: String,
}

/// 一个本地分支。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchVm {
    /// 分支名。
    pub name: String,
    /// 是否是当前分支。
    #[serde(default)]
    pub current: bool,
}

/// 一个改动文件的 Git 状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileStatusVm {
    /// 仓库相对路径。
    pub path: String,
    /// 状态码：`M` / `A` / `D` / `R` / `?` 等。
    #[serde(default)]
    pub status: String,
    /// 重命名前的路径。
    #[serde(default)]
    pub old_path: Option<String>,
    /// 新增行数（拿不到时为空）。
    #[serde(default)]
    pub additions: Option<u64>,
    /// 删除行数（拿不到时为空）。
    #[serde(default)]
    pub deletions: Option<u64>,
    /// 是否是合并冲突文件（冲突路径禁止丢弃改动）。
    #[serde(default)]
    pub conflicted: bool,
}

/// 工作区逐文件 Git 状态：已暂存与未暂存/未跟踪两份列表。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusVm {
    /// 当前分支名（分离 HEAD 时为空）。
    #[serde(default)]
    pub branch: String,
    /// 已暂存的文件。
    #[serde(default)]
    pub staged: Vec<GitFileStatusVm>,
    /// 未暂存 / 未跟踪的文件。
    #[serde(default)]
    pub unstaged: Vec<GitFileStatusVm>,
}

impl GitStatusVm {
    /// 是否没有任何改动。
    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty()
    }
}

/// 一个 Worktree。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeVm {
    /// 绝对路径。
    pub path: String,
    /// 分支名（分离 HEAD 或 bare 时为空）。
    #[serde(default)]
    pub branch: String,
    /// 是否主工作区。
    #[serde(default)]
    pub is_main: bool,
    /// 是否有未提交改动。
    #[serde(default)]
    pub dirty: bool,
}

/// 一次自动化的运行记录。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRunVm {
    /// 开始时刻（Unix 秒，UTC）。
    #[serde(default)]
    pub started_at: i64,
    /// 结果（`success` / `failure` …，展示前过 [`status_label`]）。
    #[serde(default)]
    pub status: String,
    /// 一句话摘要。
    #[serde(default)]
    pub summary: String,
}

/// 一个自定义 Agent（`builtin` 为真时是内置预设）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomAgentVm {
    /// id。
    pub id: String,
    /// 展示名。
    #[serde(default)]
    pub name: String,
    /// 启动命令。
    #[serde(default)]
    pub command: String,
    /// 启动参数。
    #[serde(default)]
    pub args: String,
    /// 追加的环境变量（`KEY=VALUE` 一行一条）。
    #[serde(default)]
    pub env: String,
    /// 是否是内置预设（内置项只能测，不能改/删）。
    #[serde(default)]
    pub builtin: bool,
    /// 是否已装到本机。
    ///
    /// 内置预设是「可以选，但不一定装好了」：没装的时候点「安装」才会把命令
    /// 落到配置里，装好之后才能在会话里真正拉起进程。
    #[serde(default)]
    pub installed: bool,
    /// 已安装版本（未安装时为 `None`）。
    #[serde(default)]
    pub version: Option<String>,
    /// 能力名列表（daemon 从 Agent 自己的清单里读，UI 只展示）。
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// 「预设 Agent 行」的历史名字。
///
/// 内部一直没有独立的 `AgentVm` 类型：预设行就是 [`CustomAgentVm`]（`builtin`
/// 为真那一批）。这个别名只是把两侧的称呼对齐，免得 daemon 侧再抄一份结构体。
pub type AgentVm = CustomAgentVm;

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

/// DOM 树上的一个节点。
///
/// `children` 是递归结构，daemon 只负责把浏览器 DevTools 协议里的节点翻成这棵
/// 树；深度与总量的展示上限由 UI 在渲染时夹取（宿主对 `Tree` 的嵌套层数与
/// 文本长度都有硬限制）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomNodeVm {
    /// 浏览器侧节点 id（只在同一份文档内唯一）。
    #[serde(default)]
    pub id: String,
    /// 展示文案（通常是标签名 + 关键属性）。
    #[serde(default)]
    pub label: String,
    /// 标签名（`div` / `span` …）。
    #[serde(default)]
    pub tag: String,
    /// CSS 选择器（「复制选择器」原样发回 daemon）。
    #[serde(default)]
    pub css_selector: String,
    /// 文本预览（已由 daemon 截断过一次，UI 再按展示宽度截断）。
    #[serde(default)]
    pub text_preview: String,
    /// 子节点。
    #[serde(default)]
    pub children: Vec<DomNodeVm>,
}

/// 控制台里的一条记录。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntryVm {
    /// 发生时刻（Unix 毫秒，UTC）。
    #[serde(default)]
    pub timestamp_ms: i64,
    /// 级别（`error` / `warning` / `log` …，展示前由 UI 翻成中文）。
    #[serde(default)]
    pub level: String,
    /// 来源（脚本名 / 模块名，可为空）。
    #[serde(default)]
    pub source: String,
    /// 正文（UI 按 500 字符截断）。
    #[serde(default)]
    pub message: String,
    /// 页面地址。
    #[serde(default)]
    pub url: String,
    /// 行号（0 表示未知）。
    #[serde(default)]
    pub line: i64,
}

/// 一张浏览器截图。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotVm {
    /// 磁盘绝对路径（「用系统预览打开」原样发回 daemon）。
    #[serde(default)]
    pub path: String,
    /// 文件名（为空时取路径最后一段）。
    #[serde(default)]
    pub file_name: String,
    /// 字节数。
    #[serde(default)]
    pub bytes: u64,
    /// 截取时刻（Unix 秒，UTC）。
    #[serde(default)]
    pub taken_at: i64,
}

/// 注册表里的一个 MCP Server。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRegistryItemVm {
    /// 注册表键（安装预览 / 安装确认都用它定位）。
    #[serde(default)]
    pub server_key: String,
    /// 展示名。
    #[serde(default)]
    pub name: String,
    /// 简介（UI 按 120 字符截断）。
    #[serde(default)]
    pub description: String,
    /// 版本。
    #[serde(default)]
    pub version: String,
    /// 传输方式（`stdio` / `http` …）。
    #[serde(default)]
    pub transport: String,
    /// 是否支持一键安装。
    #[serde(default)]
    pub installable: bool,
    /// 补充说明（不可安装的原因等）。
    #[serde(default)]
    pub note: String,
}

/// 一次 MCP Server 安装预览。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpInstallPreviewVm {
    /// 注册表键。
    #[serde(default)]
    pub server_key: String,
    /// 展示名（确认安装时一起回传）。
    #[serde(default)]
    pub name: String,
    /// 将要写入的配置文件路径。
    #[serde(default)]
    pub target_path: String,
    /// 是否覆盖已有同名配置。
    #[serde(default)]
    pub will_overwrite: bool,
    /// 传输方式。
    #[serde(default)]
    pub transport: String,
    /// 将授予的权限 / 环境变量键名（只展示键名，不展示值）。
    #[serde(default)]
    pub permission_lines: Vec<String>,
}

/// 一份 MCP 配置备份。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBackupVm {
    /// 备份路径。
    #[serde(default)]
    pub path: String,
    /// 文件名。
    #[serde(default)]
    pub file_name: String,
    /// 备份时刻（Unix 秒，UTC）。
    #[serde(default)]
    pub taken_at: i64,
    /// 字节数。
    #[serde(default)]
    pub bytes: u64,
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
    /// 嵌套深度（0 = 主会话直接委托；上限 2 层，防止指数级拉起）。
    #[serde(default)]
    pub depth: u8,
    /// 超出并发上限时的排队位次（1 起步；`None` 表示没在排队）。
    #[serde(default)]
    pub queue_position: Option<u32>,
    /// 委托实际执行所在的子会话 id（历史记录恢复后可能为空）。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 发起委托的会话（`None` = 桥接入口直发或历史记录缺父会话）。
    ///
    /// 对话页按它筛出「本会话派出去的子任务」，把进度卡嵌进主对话流。
    #[serde(default)]
    pub parent_session_id: Option<String>,
}

/// 把 daemon 送来的英文状态词翻成中文。
///
/// 仓库议题/PR、CI 检查、自动化、委托的状态都是**自由字符串**（不同 provider
/// 用词不同），直接渲染会在中文界面里露出 `open` / `merged` / `queued`。这里
/// 是唯一一张映射表：认识的词翻成中文，不认识的按原样保留 —— 宁可露出原始值，
/// 也不要把「已拒绝」显示成「未知」。
pub fn status_label(raw: &str) -> String {
    let key = raw.trim();
    // 带原因的状态值（daemon 可能写成 `failed: …`、`skipped（…）`）：前缀按下面
    // 的映射表翻译，原因原样保留 —— 否则中文界面里会漏出英文状态词。
    if let Some(reason) = status_reason(key, "failed:") {
        return join_status_reason("失败", reason);
    }
    if let Some(reason) = status_reason(key, "skipped") {
        return join_status_reason("已跳过", reason);
    }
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
        "added" => "新增",
        "modified" => "修改",
        "removed" | "deleted" => "删除",
        "renamed" => "重命名",
        "copied" => "复制",
        // GitHub / Gitea 的 PR 文件状态里还有这两种（纯内容或模式变更），
        // 平台原样返回，必须在展示层翻成中文。
        "changed" => "变更",
        "unchanged" => "未变更",
        "cancelled" | "canceled" => "已取消",
        "unknown" | "" => "未知",
        _ => return key.to_string(),
    };
    label.to_string()
}

/// `key` 以 `prefix`（ASCII、大小写不敏感）开头且紧跟的字符不是标识符字符时，
/// 返回原始大小写的后缀；`prefix` 后面还有字母/数字/下划线（例如
/// `skipped_lines`）就不算状态前缀。
fn status_reason<'a>(key: &'a str, prefix: &str) -> Option<&'a str> {
    let lowered = key.to_ascii_lowercase();
    let rest_lower = lowered.strip_prefix(prefix)?;
    let rest = &key[key.len() - rest_lower.len()..];
    match rest.chars().next() {
        None => Some(""),
        Some(ch) if !ch.is_ascii_alphanumeric() && ch != '_' => Some(rest.trim()),
        _ => None,
    }
}

/// 拼「中文状态 + 原因」：原因本身带中文括号时直接接上，否则用冒号分隔。
fn join_status_reason(label: &str, reason: &str) -> String {
    if reason.is_empty() {
        return label.to_string();
    }
    if reason.starts_with('（') || reason.starts_with('(') {
        format!("{label}{reason}")
    } else {
        format!("{label}：{reason}")
    }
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
    /// 唯一 id（渲染关闭按钮与 `dismiss_notice` 动作都靠它）。
    #[serde(default)]
    pub id: String,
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

/// 看板列数选项（宿主 `Grid` 允许 1..=6，这里按可读性只给三档）。
pub fn board_column_options() -> Vec<ViewSelectOption> {
    vec![
        option("2", "两列"),
        option("3", "三列"),
        option("4", "四列"),
    ]
}

/// 默认看板列数。
pub const DEFAULT_BOARD_COLUMNS: u8 = 4;

/// 拉取请求的合并方式（值必须与 daemon 的 `merge` / `squash` / `rebase` 对齐）。
pub fn merge_method_options() -> Vec<ViewSelectOption> {
    vec![
        option("merge", "合并提交"),
        option("squash", "压缩为一个提交"),
        option("rebase", "变基"),
    ]
}

/// 默认合并方式。
pub const DEFAULT_MERGE_METHOD: &str = "merge";

/// 仓库筛选项（对议题与拉取请求共用一套词表）。
pub fn repo_filter_options() -> Vec<ViewSelectOption> {
    vec![
        option("all", "全部"),
        option("open", "打开"),
        option("closed", "已关闭"),
        option("merged", "已合并"),
    ]
}

/// 默认仓库筛选。
pub const DEFAULT_REPO_FILTER: &str = "all";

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
            editable: true,
            content: "a".repeat(EDITABLE_CHAR_LIMIT),
            ..OpenFileVm::default()
        };
        assert!(!file.is_read_only());
        file.content.push('b');
        assert!(file.is_read_only());
    }

    #[test]
    fn daemon_read_only_flag_wins_over_content_length() {
        let file = OpenFileVm {
            editable: false,
            content: "short".to_string(),
            notice: "文件超过 256 KiB，只读展示前 256 KiB".to_string(),
            ..OpenFileVm::default()
        };
        assert!(file.is_read_only());
        assert_eq!(
            file.read_only_reason(),
            "文件超过 256 KiB，只读展示前 256 KiB"
        );
    }

    #[test]
    fn legacy_file_content_without_editable_stays_editable() {
        let json = r#"{
            "type": "file_content",
            "file": {
                "path": "/repo/a.rs",
                "language": "rust",
                "content": "fn a() {}",
                "dirty": false
            }
        }"#;
        let update: crate::ViewUpdate =
            serde_json::from_str(json).unwrap_or_else(|error| panic!("旧载荷必须能解析：{error}"));
        let crate::ViewUpdate::FileContent { file } = update else {
            panic!("必须是 FileContent");
        };
        assert!(file.editable, "旧 daemon 不带 editable 时应默认可编辑");
        assert!(!file.is_read_only());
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
            ("changed", "变更"),
            ("unchanged", "未变更"),
            ("unknown", "未知"),
        ] {
            assert_eq!(status_label(raw), expected, "状态 {raw} 的文案");
        }
        // 不认识的词原样保留，不把信息抹成「未知」。
        assert_eq!(status_label("waiting-review"), "waiting-review");
        assert_eq!(status_label(""), "未知");
        // 带原因的状态：前缀翻中文，原因保留，不能漏出英文状态词。
        assert_eq!(
            status_label("skipped（上一轮仍在运行）"),
            "已跳过（上一轮仍在运行）"
        );
        assert_eq!(
            status_label("failed: 会话没能启动 Agent"),
            "失败：会话没能启动 Agent"
        );
        assert_eq!(status_label("FAILED:"), "失败");
        // 只是前缀相同的标识符不能被当成状态词。
        assert_eq!(status_label("skipped_lines"), "skipped_lines");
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
