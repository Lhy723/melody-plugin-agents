//! 领域模型：与 14 张表逐字段对应的行类型。
//!
//! 约定（与 `docs/04` 的 Schema 一致）：
//!
//! - **时间**一律 `i64` 毫秒 UTC 时间戳；`token_usage.date` 是「当天 00:00」的日桶，
//!   用 [`crate::day_start_ms`] 归一；
//! - **bool** 落库为 INTEGER 0/1，模型层是真正的 `bool`；
//! - **id** 是 TEXT（uuid v4，[`crate::new_id`]），不接受自增整数；
//! - **`*_json`** 保存调用方给的原始 JSON 文本，本层不重新编码 —— 存进去什么字节，
//!   取出来就是什么字节，避免「插件写入的未知字段被静默丢掉」；
//! - 所有结构体 `pub` 字段 + `Serialize`/`Deserialize`：daemon 可以直接把行塞进
//!   `ViewNode` 的 props 或推给桥接客户端，不必再手抄一遍字段。

use serde::{Deserialize, Serialize};

use crate::util::{new_id, now_ms};

/// 工作区：一个被托管的项目根目录，加上三栏布局的持久化状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    /// 主键。
    pub id: String,
    /// 展示名（默认取目录名，可改）。
    pub name: String,
    /// 项目根目录绝对路径（全局唯一，决定「同一个目录只能有一个工作区」）。
    pub root_path: String,
    /// 新建会话时的默认 Agent id。
    pub default_agent: Option<String>,
    /// 上方水平分栏比例。`None` 表示沿用宿主默认值。
    pub split_ratio: Option<f64>,
    /// 下方终端分栏比例。`None` 表示沿用宿主默认值。
    pub bottom_ratio: Option<f64>,
    /// 打开中的标签页（原样 JSON 数组，由 UI 解释）。
    pub open_tabs_json: Option<String>,
    /// 最后更新时间（毫秒）。
    pub updated_at: i64,
}

impl Workspace {
    /// 新建工作区（生成 id 与 `updated_at`）。
    pub fn new(name: impl Into<String>, root_path: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            root_path: root_path.into(),
            default_agent: None,
            split_ratio: None,
            bottom_ratio: None,
            open_tabs_json: None,
            updated_at: now_ms(),
        }
    }

    /// 解析打开中的文件标签（`open_tabs_json`）。
    ///
    /// 坏 JSON / 非字符串元素一律跳过：这一列是「界面形态缓存」，解析失败应当
    /// 退回「没有保存过标签」，而不是让整个工作区列表加载失败。
    pub fn open_tabs(&self) -> Vec<String> {
        let Some(text) = self.open_tabs_json.as_deref() else {
            return Vec::new();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return Vec::new();
        };
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 写入打开中的文件标签（序列化成 JSON 数组）。
    pub fn set_open_tabs(&mut self, tabs: &[String]) {
        self.open_tabs_json = if tabs.is_empty() {
            None
        } else {
            serde_json::to_string(tabs).ok()
        };
    }
}

/// 会话状态。运行态由 runtime 推进，存储层只负责持久化。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// 空闲，可接收新回合。
    Idle,
    /// 正在跑一个回合。
    Running,
    /// 等待用户批准工具调用。
    WaitingApproval,
    /// 上一次回合以错误结束。
    Error,
}

impl SessionStatus {
    /// 全部取值，顺序与 `docs/04` 一致。
    pub const ALL: [SessionStatus; 4] = [
        SessionStatus::Idle,
        SessionStatus::Running,
        SessionStatus::WaitingApproval,
        SessionStatus::Error,
    ];

    /// 落库字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Idle => "idle",
            SessionStatus::Running => "running",
            SessionStatus::WaitingApproval => "waiting_approval",
            SessionStatus::Error => "error",
        }
    }

    /// 从库里的字面量还原；未知值返回 `None`（由调用方转成
    /// [`crate::DbError::InvalidEnum`]，不吞掉脏数据）。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "idle" => Some(SessionStatus::Idle),
            "running" => Some(SessionStatus::Running),
            "waiting_approval" => Some(SessionStatus::WaitingApproval),
            "error" => Some(SessionStatus::Error),
            _ => None,
        }
    }

    /// 全部合法字面量，用于错误信息。
    pub const NAMES: &'static str = "idle, running, waiting_approval, error";
}

impl std::fmt::Display for SessionStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 一条会话。`parent_session_id` 非空表示它是某个会话 Fork 出来的子会话。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// 主键。
    pub id: String,
    /// 所属工作区。
    pub workspace_id: String,
    /// 驱动这个会话的 Agent id（内置预设或自定义 Agent）。
    pub agent_id: String,
    /// 外部 Agent 的历史文件路径（导入的历史会话才有）。
    pub external_path: Option<String>,
    /// Agent 侧的会话 id（`session/new` / `session/load` 返回；重启后续接用）。
    #[serde(default)]
    pub acp_session_id: Option<String>,
    /// 标题（列表与搜索都靠它）。
    pub title: String,
    /// 模型名。
    pub model: Option<String>,
    /// 推理强度。
    pub reasoning_effort: Option<String>,
    /// 模式（agent / plan / ask 等，由 acp 解释）。
    pub mode: Option<String>,
    /// Fork 来源会话。
    pub parent_session_id: Option<String>,
    /// 运行状态。
    pub status: SessionStatus,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 最后活动时间（毫秒），会话树按它倒序。
    pub updated_at: i64,
}

impl Session {
    /// 新建会话（`status = idle`，时间为当前时刻）。
    pub fn new(
        workspace_id: impl Into<String>,
        agent_id: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        let now = now_ms();
        Self {
            id: new_id(),
            workspace_id: workspace_id.into(),
            agent_id: agent_id.into(),
            external_path: None,
            acp_session_id: None,
            title: title.into(),
            model: None,
            reasoning_effort: None,
            mode: None,
            parent_session_id: None,
            status: SessionStatus::Idle,
            created_at: now,
            updated_at: now,
        }
    }
}

/// 消息作者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// 用户。
    User,
    /// 助手。
    Assistant,
    /// 系统提示。
    System,
    /// 工具结果。
    Tool,
}

impl MessageRole {
    /// 全部取值。
    pub const ALL: [MessageRole; 4] = [
        MessageRole::User,
        MessageRole::Assistant,
        MessageRole::System,
        MessageRole::Tool,
    ];

    /// 落库字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::System => "system",
            MessageRole::Tool => "tool",
        }
    }

    /// 从库里的字面量还原。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(MessageRole::User),
            "assistant" => Some(MessageRole::Assistant),
            "system" => Some(MessageRole::System),
            "tool" => Some(MessageRole::Tool),
            _ => None,
        }
    }

    /// 全部合法字面量，用于错误信息。
    pub const NAMES: &'static str = "user, assistant, system, tool";
}

impl std::fmt::Display for MessageRole {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 一条消息。Markdown 正文进 FTS5，其余富内容以原始 JSON 存列。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// 主键。
    pub id: String,
    /// 所属会话。
    pub session_id: String,
    /// 作者。
    pub role: MessageRole,
    /// Markdown 正文（FTS 的唯一索引入口）。
    pub content_md: String,
    /// 思考过程（可折叠展示）。
    pub thinking_md: Option<String>,
    /// 工具调用卡片（JSON 数组，原样保存）。
    pub tool_calls_json: Option<String>,
    /// 内联 diff（JSON 数组，原样保存）。
    pub inline_diffs_json: Option<String>,
    /// 结构化渲染结果（`json-render`，原样保存）。
    pub ui_render_json: Option<String>,
    /// 输入 token。
    pub input_tokens: i64,
    /// 输出 token。
    pub output_tokens: i64,
    /// 缓存读取 token。
    pub cache_read_tokens: i64,
    /// 创建时间（毫秒）。
    pub created_at: i64,
}

impl Message {
    /// 新建消息（token 计数为 0，时间取当前时刻）。
    pub fn new(
        session_id: impl Into<String>,
        role: MessageRole,
        content_md: impl Into<String>,
    ) -> Self {
        Self {
            id: new_id(),
            session_id: session_id.into(),
            role,
            content_md: content_md.into(),
            thinking_md: None,
            tool_calls_json: None,
            inline_diffs_json: None,
            ui_render_json: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            created_at: now_ms(),
        }
    }
}

/// 标签定义。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tag {
    /// 主键。
    pub id: String,
    /// 标签名（全局唯一）。
    pub name: String,
    /// 创建时间（毫秒）。
    pub created_at: i64,
}

impl Tag {
    /// 新建标签。
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            created_at: now_ms(),
        }
    }
}

/// To-do 队列任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// 排队中。
    Queued,
    /// 已暂停（排队中被用户挂起；**不是**「执行中挂起」，运行中的任务要先取消）。
    Paused,
    /// 执行中。
    Running,
    /// 待评审（有 diff 待合并）。
    Review,
    /// 已合并。
    Merged,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl TodoStatus {
    /// 全部取值。
    pub const ALL: [TodoStatus; 7] = [
        TodoStatus::Queued,
        TodoStatus::Paused,
        TodoStatus::Running,
        TodoStatus::Review,
        TodoStatus::Merged,
        TodoStatus::Failed,
        TodoStatus::Cancelled,
    ];

    /// 落库字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            TodoStatus::Queued => "queued",
            TodoStatus::Paused => "paused",
            TodoStatus::Running => "running",
            TodoStatus::Review => "review",
            TodoStatus::Merged => "merged",
            TodoStatus::Failed => "failed",
            TodoStatus::Cancelled => "cancelled",
        }
    }

    /// 从库里的字面量还原。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(TodoStatus::Queued),
            "paused" => Some(TodoStatus::Paused),
            "running" => Some(TodoStatus::Running),
            "review" => Some(TodoStatus::Review),
            "merged" => Some(TodoStatus::Merged),
            "failed" => Some(TodoStatus::Failed),
            "cancelled" => Some(TodoStatus::Cancelled),
            _ => None,
        }
    }

    /// 该状态是否允许流转到 `next`（[`crate::TodoRepo::transition`] 的守卫）。
    ///
    /// 只有「接下来真的可能发生的动作」才算合法：
    /// - 排队 → 开始 / 暂停 / 取消；
    /// - 暂停 → 重新排队 / 直接开始 / 取消；
    /// - 执行 → 待评审 / 失败 / 取消（**不能直接暂停**：运行中的任务要先取消，
    ///   否则进程还在跑、状态却写着「已暂停」，两边对不上）；
    /// - 待评审 → 合并 / 失败 / 打回重跑 / 取消；
    /// - 失败 → 重新排队 / 取消；
    /// - 已取消 → 重新排队；
    /// - 已合并是终态（要改只能显式 `update`）。
    pub fn can_transition_to(self, next: TodoStatus) -> bool {
        match (self, next) {
            (TodoStatus::Merged, _) => false,
            (current, target) if current == target => false,
            (
                TodoStatus::Queued,
                TodoStatus::Running | TodoStatus::Paused | TodoStatus::Cancelled,
            ) => true,
            (
                TodoStatus::Paused,
                TodoStatus::Queued | TodoStatus::Running | TodoStatus::Cancelled,
            ) => true,
            (
                TodoStatus::Running,
                TodoStatus::Review | TodoStatus::Failed | TodoStatus::Cancelled,
            ) => true,
            (
                TodoStatus::Review,
                TodoStatus::Merged
                | TodoStatus::Failed
                | TodoStatus::Running
                | TodoStatus::Cancelled,
            ) => true,
            (TodoStatus::Failed, TodoStatus::Queued | TodoStatus::Cancelled) => true,
            (TodoStatus::Cancelled, TodoStatus::Queued) => true,
            _ => false,
        }
    }

    /// 全部合法字面量，用于错误信息。
    pub const NAMES: &'static str = "queued, paused, running, review, merged, failed, cancelled";
}

impl std::fmt::Display for TodoStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// To-do 队列里的一条任务（对应一个 Worktree / 一个自动化回合）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    /// 主键。
    pub id: String,
    /// 所属工作区。
    pub workspace_id: String,
    /// 任务标题。
    pub title: String,
    /// 交给 Agent 的完整提示词。
    pub prompt: Option<String>,
    /// 指定 Agent。
    pub agent_id: Option<String>,
    /// 指定模型。
    pub model: Option<String>,
    /// 优先级（0 低 / 1 普通 / 2 高）。
    pub priority: i64,
    /// 来源引用（Issue / PR URL）。
    pub source_ref: Option<String>,
    /// 为该任务创建的 worktree 路径。
    pub worktree_path: Option<String>,
    /// 任务分支名。
    pub branch_name: Option<String>,
    /// 合并后是否删除 worktree。
    pub delete_worktree_on_merge: bool,
    /// 是否自动合并。
    pub auto_merge: bool,
    /// 当前状态。
    pub status: TodoStatus,
    /// 关联会话（跑起来后才有）。
    pub session_id: Option<String>,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 最后更新时间（毫秒）。
    pub updated_at: i64,
}

impl Todo {
    /// 新建任务（`status = queued`，两个开关默认关闭）。
    pub fn new(workspace_id: impl Into<String>, title: impl Into<String>) -> Self {
        let now = now_ms();
        Self {
            id: new_id(),
            workspace_id: workspace_id.into(),
            title: title.into(),
            prompt: None,
            agent_id: None,
            model: None,
            priority: 1,
            source_ref: None,
            worktree_path: None,
            branch_name: None,
            delete_worktree_on_merge: false,
            auto_merge: false,
            status: TodoStatus::Queued,
            session_id: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// Cron 自动化任务。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Automation {
    /// 主键。
    pub id: String,
    /// 所属工作区。
    pub workspace_id: String,
    /// 展示名。
    pub name: String,
    /// cron 表达式（5 或 6 段，由 runtime 解析）。
    pub cron_expr: String,
    /// 待发送内容（Composer 序列化结果，原样 JSON）。
    pub composer_json: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 上次触发时间（毫秒）。
    pub last_run_at: Option<i64>,
    /// 上次触发结果（`ok` / 错误摘要）。
    pub last_status: Option<String>,
    /// 错过计划点后是否在启动时补跑一次（默认 false：只写 `skipped` 审计记录）。
    #[serde(default)]
    pub catch_up_missed: bool,
}

impl Automation {
    /// 新建自动化（默认启用）。
    pub fn new(
        workspace_id: impl Into<String>,
        name: impl Into<String>,
        cron_expr: impl Into<String>,
    ) -> Self {
        Self {
            id: new_id(),
            workspace_id: workspace_id.into(),
            name: name.into(),
            cron_expr: cron_expr.into(),
            composer_json: None,
            enabled: true,
            last_run_at: None,
            last_status: None,
            catch_up_missed: false,
        }
    }
}

/// 一条 token 用量记录。
///
/// `date` 是「当天 00:00 UTC」的毫秒值（日桶），不是精确时间点：本表只做聚合，
/// 精确到毫秒的时序在 `messages.created_at` 里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// 主键。
    pub id: String,
    /// 日桶（当天 00:00 的毫秒时间戳）。
    pub date: i64,
    /// 所属工作区。
    pub workspace_id: Option<String>,
    /// Agent id。
    pub agent_id: Option<String>,
    /// 模型名。
    pub model: Option<String>,
    /// 关联会话。
    pub session_id: Option<String>,
    /// 输入 token。
    pub input_tokens: i64,
    /// 输出 token。
    pub output_tokens: i64,
    /// 缓存读取 token。
    pub cache_read: i64,
    /// 缓存写入 token。
    pub cache_write: i64,
    /// 估算成本（美元）。
    pub estimated_cost_usd: f64,
}

impl TokenUsage {
    /// 新建一条零值用量记录，日期归一到 `date_ms` 所在的那一天。
    pub fn new(date_ms: i64) -> Self {
        Self {
            id: new_id(),
            date: crate::util::day_start_ms(date_ms),
            workspace_id: None,
            agent_id: None,
            model: None,
            session_id: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read: 0,
            cache_write: 0,
            estimated_cost_usd: 0.0,
        }
    }
}

/// 自定义 ACP Agent（用户自己贴进来的命令）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomAgent {
    /// 主键。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 可执行文件。
    pub command: String,
    /// 启动参数（JSON 数组，原样保存）。
    pub args_json: Option<String>,
    /// 环境变量（JSON 对象，原样保存）。
    pub env_json: Option<String>,
    /// 分发信息（npm / 二进制下载，JSON，原样保存）。
    pub distribution_json: Option<String>,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 最后更新时间（毫秒）。
    pub updated_at: i64,
}

/// 某个 Agent 下安装的 Skill 包。
impl CustomAgent {
    /// 新建自定义 Agent（`args_json` / `env_json` / `distribution_json` 留空，由调用方填）。
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        let now = now_ms();
        Self {
            id: new_id(),
            name: name.into(),
            command: command.into(),
            args_json: None,
            env_json: None,
            distribution_json: None,
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    /// 主键。
    pub id: String,
    /// 所属 Agent（`builtin` 表示内置专家/科研 Skill）。
    pub agent_id: String,
    /// Skill 名（同一 Agent 下唯一）。
    pub name: String,
    /// 来源（registry / 本地路径 / 内置）。
    pub source: Option<String>,
    /// 安装路径。
    pub path: Option<String>,
    /// 版本。
    pub version: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 安装时间（毫秒）。
    pub installed_at: i64,
}

/// 某个 Agent 下配置的 MCP Server。
impl Skill {
    /// 新建 Skill 记录（默认启用，安装时间取当前时刻）。
    pub fn new(agent_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            agent_id: agent_id.into(),
            name: name.into(),
            source: None,
            path: None,
            version: None,
            enabled: true,
            installed_at: now_ms(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    /// 主键。
    pub id: String,
    /// 所属 Agent。
    pub agent_id: String,
    /// Server 名（同一 Agent 下唯一）。
    pub name: String,
    /// 传输方式：`stdio` / `sse` / `http`。
    pub transport: String,
    /// stdio 的可执行文件。
    pub command: Option<String>,
    /// 启动参数（JSON 数组）。
    pub args_json: Option<String>,
    /// 环境变量（JSON 对象）。
    pub env_json: Option<String>,
    /// sse / http 的地址。
    pub url: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 来源（手动 / registry 条目）。
    pub source: Option<String>,
}

/// 代码托管平台的仓库绑定。
///
/// 这张表**不挂工作区外键**：同一个 GitHub 仓库可以被多个工作区复用，
/// 删工作区不该把用户攒下来的连接配置一起删掉。
impl McpServer {
    /// 新建 MCP Server 记录（默认启用）。
    pub fn new(
        agent_id: impl Into<String>,
        name: impl Into<String>,
        transport: impl Into<String>,
    ) -> Self {
        Self {
            id: new_id(),
            agent_id: agent_id.into(),
            name: name.into(),
            transport: transport.into(),
            command: None,
            args_json: None,
            env_json: None,
            url: None,
            enabled: true,
            source: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoConnection {
    /// 主键。
    pub id: String,
    /// `github` / `gitlab` / `gitea` / `forgejo`。
    pub provider: String,
    /// 实例地址（自建 Gitea 才有意义）。
    pub base_url: String,
    /// Token 在宿主密钥库里的引用名（**不存明文**）。
    pub token_ref: Option<String>,
    /// 仓库 owner。
    pub owner: String,
    /// 仓库名。
    pub repo: String,
    /// 创建时间（毫秒）。
    pub created_at: i64,
}

/// WebDAV / 加密备份的同步配置。
impl RepoConnection {
    /// 新建仓库绑定（`token_ref` 由调用方在拿到密钥引用后填）。
    pub fn new(
        provider: impl Into<String>,
        base_url: impl Into<String>,
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            id: new_id(),
            provider: provider.into(),
            base_url: base_url.into(),
            token_ref: None,
            owner: owner.into(),
            repo: repo.into(),
            created_at: now_ms(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    /// 主键。
    pub id: String,
    /// 同步协议（当前只有 `webdav`）。
    pub provider: String,
    /// 服务地址。
    pub url: String,
    /// 用户名。
    pub username: Option<String>,
    /// 密码/密钥在宿主密钥库里的引用名（**不存明文**）。
    pub secret_ref: Option<String>,
    /// 上次同步时间（毫秒）。
    pub last_sync_at: Option<i64>,
    /// 额外元数据（加密参数、远端目录等，原样 JSON）。
    pub metadata_json: Option<String>,
}

impl SyncConfig {
    /// 新建同步配置（`username` / `secret_ref` / `metadata_json` 留空，由调用方填）。
    pub fn new(provider: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            provider: provider.into(),
            url: url.into(),
            username: None,
            secret_ref: None,
            last_sync_at: None,
            metadata_json: None,
        }
    }
}

/// 一次自动化的运行记录（`automation_runs` 表）。
///
/// 状态词表与 UI 的 `AutomationRunVm.status` 共用：`running`（进行中）、
/// `success`（成功）、`failed`（失败）。开跑时先插 `running`，结束时就地更新
/// —— 这样即使进程在回合中途崩溃，历史里也会留下一条「还在跑」的记录，
/// 而不是整条消失。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRun {
    /// 主键。
    pub id: String,
    /// 所属自动化。
    pub automation_id: String,
    /// 这次触发起的会话（起会话失败时为 `None`）。
    pub session_id: Option<String>,
    /// 开始时刻（毫秒）。
    pub started_at: i64,
    /// 结束时刻（毫秒；仍在跑时为 `None`）。
    pub finished_at: Option<i64>,
    /// `running` / `success` / `failed`。
    pub status: String,
    /// 一句话摘要（给人看：失败原因、会话 id）。
    pub summary: Option<String>,
}

impl AutomationRun {
    /// 新建一条「进行中」的运行记录。
    pub fn new_running(automation_id: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            automation_id: automation_id.into(),
            session_id: None,
            started_at: now_ms(),
            finished_at: None,
            status: "running".to_string(),
            summary: None,
        }
    }
}

/// 一条全文检索命中。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// 命中的消息 id。
    pub message_id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 会话标题（原文，不是索引里的切分形态）。
    pub title: String,
    /// 高亮摘要，命中片段被 [`crate::SNIPPET_OPEN`] / [`crate::SNIPPET_CLOSE`] 包住。
    pub snippet: String,
    /// 消息创建时间（毫秒）。
    pub created_at: i64,
}

/// token 用量聚合结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenSummary {
    /// 输入 token 合计。
    pub input_tokens: i64,
    /// 输出 token 合计。
    pub output_tokens: i64,
    /// 缓存读取合计。
    pub cache_read: i64,
    /// 缓存写入合计。
    pub cache_write: i64,
    /// 估算成本合计（美元）。
    pub estimated_cost_usd: f64,
    /// 参与聚合的记录条数。
    pub records: i64,
}

impl TokenSummary {
    /// 全零汇总（空表时返回它，而不是 `None`）。
    pub fn zero() -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            cache_read: 0,
            cache_write: 0,
            estimated_cost_usd: 0.0,
            records: 0,
        }
    }
}

/// 按某个维度分组后的用量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// 分组键：按日聚合时是 `YYYY-MM-DD`，按 Agent/模型聚合时是 id/名字
    /// （原值为 NULL 时是空字符串）。
    pub key: String,
    /// 该组的汇总。
    pub summary: TokenSummary,
}

/// 一条委托任务的持久化记录（`delegations` 表）。
///
/// 与 `agents-daemon` 的进程内表一一对应，但多存两样东西：`parent_session_id`
/// （发起委托的会话，UI 主对话流据此把子任务挂回原会话）和 `result_summary`
/// （Agent 最终回了什么）。`status` 是自由字符串，daemon 负责落终态，
/// 重启恢复时把仍在 `queued` / `running` 的行改写成 `interrupted`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delegation {
    /// 主键（`delegation-<n>` 或桥接入口给的任务 id）。
    pub id: String,
    /// 发起委托的会话（桥接直发时为 `None`）。
    pub parent_session_id: Option<String>,
    /// 目标工作区。
    pub workspace_id: Option<String>,
    /// 目标 Agent id。
    pub target_agent: String,
    /// 目标 Agent 展示名（快照：Agent 被卸载后历史仍可读）。
    pub agent_name: String,
    /// 交给对方的提示词。
    pub prompt: String,
    /// `queued` / `running` / `done` / `failed` / `cancelled` / `interrupted`。
    pub status: String,
    /// 嵌套深度。
    pub depth: i64,
    /// 进度 0..=100。
    pub percent: i64,
    /// 最新一条回执。
    pub message: Option<String>,
    /// Agent 最终输出摘要（成功时）。
    pub result_summary: Option<String>,
    /// 失败原因（失败 / 中断时）。
    pub error: Option<String>,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 最后更新时间（毫秒）。
    pub updated_at: i64,
}

impl Delegation {
    /// 新建一条「排队中」的委托。
    pub fn new(
        id: impl Into<String>,
        target_agent: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        let now = now_ms();
        Self {
            id: id.into(),
            parent_session_id: None,
            workspace_id: None,
            target_agent: target_agent.into(),
            agent_name: String::new(),
            prompt: prompt.into(),
            status: "queued".to_string(),
            depth: 0,
            percent: 0,
            message: None,
            result_summary: None,
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// 是否已经结束（终态）。
    pub fn terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "done" | "failed" | "cancelled" | "interrupted"
        )
    }

    /// 是否仍是「排队 / 运行」这类未结束的活体状态（重启恢复时要把它们标成中断）。
    pub fn live(&self) -> bool {
        !self.terminal()
    }
}
