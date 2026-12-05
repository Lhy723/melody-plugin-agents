//! 数据注入（`ViewUpdate`）。
//!
//! daemon 是唯一的数据源：数据库读、ACP 流、Git 结果、PTY 事件全部在 daemon 侧
//! 翻译成这里的变体，再交给状态机。状态机收到后只做两件事：更新内存里的 VM、
//! 产出能用的局部补丁（或声明「这次必须整树重发」）。
//!
//! 为什么不用 `&mut` 直接改：UI 与 daemon 之间隔着进程边界（NDJSON），未来的回放
//! 工具与录制回放测试也依赖「一串可序列化的 Update」这个形态。

use serde::{Deserialize, Serialize};

use agents_protocol::SettingValue;

use crate::model::ViewSelectOption;

use crate::model::{
    AutomationRunVm, AutomationVm, BoardCardVm, BranchVm, BrowserAuditVm, BrowserTabVm, CheckVm,
    CustomAgentVm, DelegationVm, DiffVm, FileNodeVm, FileTabVm, IssueVm, McpServerVm, MessageVm,
    NoticeVm, OpenFileVm, PermissionVm, PullVm, RepoConnectionVm, SearchHitVm, SessionVm, SkillVm,
    TerminalPaneVm, TodoVm, TokenSummaryVm, ToolCallVm, UsageToday, WorkspaceVm,
};

/// 一次数据注入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewUpdate {
    /// 工作区列表整体替换。
    Workspaces {
        /// 新列表。
        workspaces: Vec<WorkspaceVm>,
    },
    /// 移除一个工作区。
    WorkspaceRemoved {
        /// 工作区 id。
        id: String,
    },
    /// 会话列表整体替换。
    Sessions {
        /// 新列表。
        sessions: Vec<SessionVm>,
    },
    /// 移除一个会话。
    SessionRemoved {
        /// 会话 id。
        id: String,
    },
    /// 某个会话的消息整体替换（打开会话、重试）。
    Messages {
        /// 会话 id。
        session_id: String,
        /// 全量消息。
        messages: Vec<MessageVm>,
    },
    /// 一页历史消息（`has_more` 决定对话流顶部是否还有「加载更早」）。
    ///
    /// 语义是**替换**当前会话的消息列表（daemon 负责把多页拼好后整段推来），
    /// 与 [`ViewUpdate::Messages`] 共用同一套裁剪，不在这里做时间或 I/O。
    MessagesPage {
        /// 会话 id。
        session_id: String,
        /// 这一页的页码（从 1 开始）。
        page: u32,
        /// 这一页的消息。
        messages: Vec<MessageVm>,
        /// 是否还有更早的消息。
        has_more: bool,
    },
    /// 追加一条新消息。
    MessageAppended {
        /// 会话 id。
        session_id: String,
        /// 新消息。
        message: MessageVm,
    },
    /// 正文增量（流式 Markdown）。
    ContentDelta {
        /// 会话 id。
        session_id: String,
        /// 消息 id。
        message_id: String,
        /// 追加文本。
        delta: String,
    },
    /// 思考增量。
    ThoughtDelta {
        /// 会话 id。
        session_id: String,
        /// 消息 id。
        message_id: String,
        /// 追加文本。
        delta: String,
    },
    /// 一条工具调用开始。
    ToolCallStarted {
        /// 会话 id。
        session_id: String,
        /// 消息 id。
        message_id: String,
        /// 工具调用。
        call: ToolCallVm,
    },
    /// 一条工具调用状态/输出更新（按 `call.id` 覆盖）。
    ToolCallUpdated {
        /// 会话 id。
        session_id: String,
        /// 消息 id。
        message_id: String,
        /// 工具调用。
        call: ToolCallVm,
    },
    /// 新的权限请求。
    PermissionRequested {
        /// 请求内容。
        request: PermissionVm,
    },
    /// 权限请求已解决（用户点了选项，或 Agent 撤回）。
    PermissionResolved {
        /// 请求 id。
        request_id: String,
    },
    /// 一个回合结束。
    TurnFinished {
        /// 会话 id。
        session_id: String,
    },
    /// 今日用量刷新。
    UsageUpdated {
        /// 新用量。
        today: UsageToday,
    },
    /// 终端输出（UI 只做「有新输出」标记，字节流由 daemon 直接走 `terminal_output` 帧）。
    TerminalOutput {
        /// 局部 pane id。
        pane_id: String,
        /// 字节数（不保留内容）。
        bytes: u64,
    },
    /// 新终端就绪（pane id 由 daemon 分配）。
    TerminalOpened {
        /// 终端。
        pane: TerminalPaneVm,
    },
    /// 终端关闭。
    TerminalClosed {
        /// 局部 pane id。
        pane_id: String,
    },
    /// 终端运行状态（前台是否有进程、上一条命令的退出码）。
    TerminalStatus {
        /// 局部 pane id。
        pane_id: String,
        /// 是否有进程在前台运行。
        running: bool,
        /// 上一条命令的退出码（`None` 表示还没跑过 / 未知）。
        exit_code: Option<i32>,
    },
    /// `@` 提及候选刷新。
    Mentions {
        /// 候选列表。
        suggestions: Vec<ViewSelectOption>,
    },
    /// 检索结果。
    SearchResults {
        /// 命中列表。
        hits: Vec<SearchHitVm>,
    },
    /// 文件树整体替换。
    FileTree {
        /// 根节点。
        nodes: Vec<FileNodeVm>,
    },
    /// 文件内容到达。
    FileContent {
        /// 文件。
        file: OpenFileVm,
    },
    /// 文件已保存。
    FileSaved {
        /// 路径。
        path: String,
    },
    /// 文件标签整体替换（打开 / 关闭 / 恢复工作区之后由 daemon 重发）。
    FileTabs {
        /// 标签列表（按展示顺序）。
        tabs: Vec<FileTabVm>,
        /// 当前激活的路径。
        active: Option<String>,
    },
    /// 分支列表整体替换（本地分支）。
    BranchList {
        /// 分支列表。
        items: Vec<BranchVm>,
        /// 当前分支名。
        current: String,
    },
    /// 差异更新。
    DiffUpdated {
        /// 差异。
        diff: DiffVm,
    },
    /// 仓库议题。
    RepoIssues {
        /// 仓库连接 id。
        connection_id: String,
        /// 议题列表。
        issues: Vec<IssueVm>,
    },
    /// 仓库拉取请求。
    RepoPulls {
        /// 仓库连接 id。
        connection_id: String,
        /// 拉取请求列表。
        pulls: Vec<PullVm>,
    },
    /// CI 检查结果。
    ChecksUpdated {
        /// 仓库连接 id。
        connection_id: String,
        /// 检查列表。
        checks: Vec<CheckVm>,
    },
    /// 待办列表。
    Todos {
        /// 待办列表。
        todos: Vec<TodoVm>,
    },
    /// 看板快照。
    BoardSnapshot {
        /// 卡片列表。
        cards: Vec<BoardCardVm>,
    },
    /// Token 统计。
    TokenSummary {
        /// 统计快照。
        summary: TokenSummaryVm,
    },
    /// 技能列表。
    Skills {
        /// 技能列表。
        skills: Vec<SkillVm>,
    },
    /// MCP Server 列表。
    McpServers {
        /// 服务列表。
        servers: Vec<McpServerVm>,
    },
    /// 自动化列表。
    Automations {
        /// 自动化列表。
        automations: Vec<AutomationVm>,
    },
    /// 一条自动化的运行历史（按 `automation_id` 覆盖）。
    AutomationHistory {
        /// 自动化 id。
        automation_id: String,
        /// 运行记录（daemon 决定顺序，UI 只截断条数）。
        runs: Vec<AutomationRunVm>,
    },
    /// Agent 注册表（含内置预设与自定义 Agent）整体替换。
    CustomAgents {
        /// Agent 列表。
        items: Vec<CustomAgentVm>,
    },
    /// 从备份恢复完成。
    BackupRestored {
        /// 备份目录。
        path: String,
        /// 给人看的一句话结论。
        message: String,
    },
    /// 同步目标列表（WebDAV / 备份位置）。
    SyncConfigs {
        /// 可选目标。
        configs: Vec<ViewSelectOption>,
    },
    /// 历史会话导入完成。
    HistoryImported {
        /// 导入的会话数。
        sessions: u32,
        /// 导入的消息数。
        messages: u32,
        /// 跳过的条数（重复或坏数据）。
        skipped: u32,
        /// 给人看的一句话结论。
        message: String,
    },
    /// 项目脚手架完成。
    ScaffoldFinished {
        /// 注册（或将要注册）成工作区时的 id。
        workspace_id: String,
        /// 生成的目录绝对路径。
        path: String,
        /// 给人看的一句话结论。
        message: String,
    },
    /// Office / PDF 预览结果。
    OfficePreview {
        /// 文件路径。
        path: String,
        /// 类型（`word` / `excel` / `pdf` …）。
        kind: String,
        /// 展示标题。
        title: String,
        /// 解析出的 Markdown（文档类）。
        markdown: Option<String>,
        /// 解析出的表格（表格类）。
        rows: Option<Vec<Vec<String>>>,
        /// 解析器的补充说明。
        note: String,
        /// 可切换的工作表 / 页名（空表示只有一个）。
        #[serde(default)]
        sheets: Vec<String>,
        /// 当前正在展示的工作表。
        #[serde(default)]
        active_sheet: String,
    },
    /// 浏览器快照（可用性、标签页、Computer Use 开关、审计日志）。
    BrowserState {
        /// 是否检测到可调试浏览器。
        available: bool,
        /// 标签页列表。
        tabs: Vec<BrowserTabVm>,
        /// Computer Use 是否开启。
        cua_enabled: bool,
        /// 审计日志（倒序或正序由 daemon 决定，UI 只截断条数）。
        audit: Vec<BrowserAuditVm>,
        /// 状态说明。
        note: String,
    },
    /// 仓库连接列表整体替换。
    RepoConnections {
        /// 连接列表。
        items: Vec<RepoConnectionVm>,
    },
    /// 一次仓库连接测试的结果。
    RepoConnectionTested {
        /// 连接 id。
        id: String,
        /// 是否成功。
        ok: bool,
        /// 结果说明。
        message: String,
    },
    /// 委托任务列表整体替换。
    Delegations {
        /// 任务列表。
        items: Vec<DelegationVm>,
    },
    /// 站内通知。
    Notifications {
        /// 通知列表（追加）。
        notices: Vec<NoticeVm>,
    },
    /// 一个 Agent 的安装态变化（安装 / 升级完成）。
    ///
    /// `capabilities` 是 daemon 从 Agent 自己的清单里读到的能力名；UI 只负责展示，
    /// 不按能力名做任何分支 —— 否则「加一个能力」就变成一次 UI 改动。
    AgentInstallStatus {
        /// Agent id。
        agent_id: String,
        /// 是否已安装。
        installed: bool,
        /// 已安装版本（未安装时为 `None`）。
        version: Option<String>,
        /// 能力名列表。
        capabilities: Vec<String>,
        /// 结果说明（中文，直接展示）。
        message: String,
    },
    /// 会话交接完成（daemon 已为新 Agent 建好会话）。
    HandoffCreated {
        /// 新会话 id（daemon 建的那个）。
        session_id: String,
        /// 接手的 Agent id。
        target_agent: String,
        /// 结果说明（中文）。
        message: String,
    },
    /// 会话导出完成。
    ConversationExported {
        /// 导出文件路径。
        path: String,
        /// 结果说明（中文，可为空）。
        message: String,
    },
    /// 出错。
    Error {
        /// 中文错误文案。
        message: String,
    },
    /// Agent 注册表刷新（覆盖 composer 的 Agent 下拉）。
    Agents {
        /// 可选 Agent。
        agents: Vec<ViewSelectOption>,
    },
    /// 模型列表刷新（覆盖 composer 的模型下拉）。
    Models {
        /// 可选模型。
        models: Vec<ViewSelectOption>,
    },
    /// 设置快照刷新（等价于 [`crate::AgentsView::apply_settings`]，但走数据通道）。
    Settings {
        /// 新设置值。
        values: agents_protocol::SettingsValues,
    },
    /// 单个设置项回写成功（清掉草稿里的脏标记）。
    SettingSaved {
        /// 设置键。
        key: String,
        /// 落盘后的值。
        value: SettingValue,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_round_trip_through_json() {
        let update = ViewUpdate::ContentDelta {
            session_id: "s1".to_string(),
            message_id: "m1".to_string(),
            delta: "你好".to_string(),
        };
        let encoded = serde_json::to_string(&update);
        assert!(encoded.is_ok());
        let decoded: Result<ViewUpdate, _> = serde_json::from_str(&encoded.unwrap_or_default());
        assert_eq!(decoded.ok(), Some(update));
    }

    #[test]
    fn error_update_uses_the_error_tag() {
        let encoded = serde_json::to_string(&ViewUpdate::Error {
            message: "读取失败".to_string(),
        });
        assert_eq!(
            encoded.ok().as_deref(),
            Some(r#"{"type":"error","message":"读取失败"}"#)
        );
    }
}
