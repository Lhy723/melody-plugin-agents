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

use crate::effect::WindowContent;
use crate::model::ViewSelectOption;

use crate::model::{
    AutomationRunVm, AutomationVm, BoardCardVm, BranchVm, BrowserAuditVm, BrowserTabVm, CheckVm,
    CommitVm, ConsoleEntryVm, CustomAgentVm, DelegationVm, DiffVm, DomNodeVm, FileNodeVm,
    FileTabVm, GitStatusVm, IssueVm, McpBackupVm, McpInstallPreviewVm, McpRegistryItemVm,
    McpServerVm, MessageVm, NoticeVm, OpenFileVm, PermissionVm, PullVm, RepoConnectionVm,
    ScreenshotVm, SearchHitVm, SessionVm, SkillVm, TerminalPaneVm, TodoVm, TokenSummaryVm,
    ToolCallVm, UsageToday, WorkspaceVm, WorktreeVm,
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
    /// 选中一个工作区（插件侧新建/切换后同步给 UI）。
    WorkspaceSelected {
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
    /// 某个目录的懒加载结果（按路径合并进当前树）。
    TreeChildren {
        /// 被展开的目录绝对路径。
        path: String,
        /// 这一层的子节点。
        nodes: Vec<FileNodeVm>,
    },
    /// 宿主原生选择器选定的路径（回填到对应的输入框）。
    PickedPath {
        /// 用途：`workspace_form` / `office` / `workspace`。
        purpose: String,
        /// 绝对路径。
        path: String,
    },
    /// 文件名搜索结果（只含命中链路的树）。
    FileSearchResults {
        /// 触发这次搜索的查询串（UI 用它丢弃过期结果）。
        query: String,
        /// 匹配的树。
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
    /// 逐文件 Git 状态。
    GitStatus {
        /// 已暂存 + 未暂存两份列表。
        status: GitStatusVm,
    },
    /// Worktree 列表。
    Worktrees {
        /// 全部 Worktree。
        items: Vec<WorktreeVm>,
    },
    /// 分支列表整体替换（本地分支）。
    BranchList {
        /// 分支列表。
        items: Vec<BranchVm>,
        /// 当前分支名。
        current: String,
    },
    /// 最近提交历史（Git 面板展示最近 20 条）。
    Commits {
        /// 提交列表（daemon 决定顺序）。
        items: Vec<CommitVm>,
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
    /// 一个拉取请求的文件变更（按编号覆盖当前打开的文件面板）。
    RepoPullFiles {
        /// 拉取请求编号。
        number: u64,
        /// 文件列表。
        files: Vec<crate::model::FileChangeVm>,
    },
    /// 仓库列表翻页结果。
    ///
    /// `has_more` 为真表示这一页之后还有内容；UI 只用它推 `Pagination` 的
    /// 页数，不维护总数。
    RepoPageState {
        /// 列表类型（`issues` / `pulls`）。
        kind: String,
        /// 当前页（从 1 开始）。
        page: u32,
        /// 是否还有下一页。
        has_more: bool,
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
    /// MCP 注册表搜索结果（`next_cursor` 为空表示没有下一页）。
    McpRegistryResults {
        /// 结果（追加还是替换由 UI 的翻页意图决定）。
        items: Vec<McpRegistryItemVm>,
        /// 下一页游标。
        next_cursor: Option<String>,
        /// 补充说明（中文，直接展示）。
        note: String,
    },
    /// 一次 MCP 安装预览。
    McpInstallPreview {
        /// 预览内容。
        preview: McpInstallPreviewVm,
    },
    /// 一个 MCP Server 安装完成。
    McpInstalled {
        /// 展示名。
        name: String,
        /// 落盘的配置文件路径。
        path: String,
        /// 结果说明（中文）。
        message: String,
    },
    /// MCP 配置备份列表。
    McpBackups {
        /// 备份列表（daemon 决定顺序，UI 只按时间展示最近一条并截断行数）。
        items: Vec<McpBackupVm>,
        /// 补充说明（中文）。
        message: String,
    },
    /// MCP 配置回滚完成。
    McpRolledBack {
        /// 回滚到的备份路径。
        path: String,
        /// 结果说明（中文）。
        message: String,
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
    /// 某个浏览器标签页的 DOM 树。
    BrowserDom {
        /// 浏览器标签页 id。
        tab_id: String,
        /// DOM 根节点列表。
        nodes: Vec<DomNodeVm>,
        /// 补充说明（中文）。
        note: String,
    },
    /// 当前页面的控制台记录。
    BrowserConsole {
        /// 记录列表。
        entries: Vec<ConsoleEntryVm>,
        /// 补充说明（中文）。
        note: String,
    },
    /// 截图列表。
    BrowserScreenshots {
        /// 截图列表。
        items: Vec<ScreenshotVm>,
        /// 补充说明（中文）。
        note: String,
    },
    /// 一条 Computer Use 操作等待确认。
    ///
    /// UI 把它放进现有的浏览器确认弹窗：批准 / 拒绝回传同一个 `action_id`，
    /// daemon 侧不会把两次点击配错。
    BrowserCuaPending {
        /// 操作 id。
        action_id: String,
        /// 操作说明（中文）。
        description: String,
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
    /// 本地 HTTP 服务的访问凭据（服务未启动时 `port == 0`、`token` 为空）。
    ///
    /// 这条更新只走插件与宿主之间的私有管道（不进日志、不进 `/health`），
    /// 设置页据此把 token 展示给用户，供伴生 CLI / 浏览器面板配置使用。
    LocalServerToken {
        /// 实际端口（0 = 服务未启动）。
        port: u16,
        /// 访问 token。
        token: String,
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
    /// 插件弹出的子窗口注册表（daemon 是唯一权威：开窗 / 关窗 / 宿主回收都经它）。
    PoppedWindows {
        /// 当前仍然开着的子窗口。
        windows: Vec<PoppedWindow>,
    },
}

/// 一个仍然开着的子窗口。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoppedWindow {
    /// 宿主窗口 id（`win-N`，宿主用它路由 `update_window` / `window_closed`）。
    pub window_id: String,
    /// 窗口内容。
    pub content: WindowContent,
    /// 是否是置顶浮窗。
    pub floating: bool,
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
    fn browser_and_mcp_updates_round_trip_through_json() {
        let updates = vec![
            ViewUpdate::BrowserDom {
                tab_id: "page-1".to_string(),
                nodes: vec![DomNodeVm {
                    id: "root".to_string(),
                    label: "body".to_string(),
                    tag: "body".to_string(),
                    css_selector: "body".to_string(),
                    text_preview: "你好".to_string(),
                    children: vec![DomNodeVm {
                        id: "child".to_string(),
                        tag: "div".to_string(),
                        ..DomNodeVm::default()
                    }],
                }],
                note: "已读取 2 个节点".to_string(),
            },
            ViewUpdate::BrowserConsole {
                entries: vec![ConsoleEntryVm {
                    timestamp_ms: 1_764_926_400_000,
                    level: "error".to_string(),
                    source: "app.js".to_string(),
                    message: "boom".to_string(),
                    url: "https://example.com".to_string(),
                    line: 12,
                }],
                note: String::new(),
            },
            ViewUpdate::BrowserScreenshots {
                items: vec![ScreenshotVm {
                    path: "/tmp/shot.png".to_string(),
                    file_name: "shot.png".to_string(),
                    bytes: 2048,
                    taken_at: 1_764_926_400,
                }],
                note: "共 1 张".to_string(),
            },
            ViewUpdate::BrowserCuaPending {
                action_id: "cua-click:12,34".to_string(),
                description: "点击登录按钮".to_string(),
            },
            ViewUpdate::McpRegistryResults {
                items: vec![McpRegistryItemVm {
                    server_key: "filesystem".to_string(),
                    name: "文件系统".to_string(),
                    description: "读写本地文件".to_string(),
                    version: "1.0.0".to_string(),
                    transport: "stdio".to_string(),
                    installable: true,
                    note: String::new(),
                }],
                next_cursor: Some("page-2".to_string()),
                note: String::new(),
            },
            ViewUpdate::McpInstallPreview {
                preview: McpInstallPreviewVm {
                    server_key: "filesystem".to_string(),
                    name: "文件系统".to_string(),
                    target_path: "/tmp/mcp.json".to_string(),
                    will_overwrite: true,
                    transport: "stdio".to_string(),
                    permission_lines: vec!["允许读取工作区".to_string()],
                },
            },
            ViewUpdate::McpInstalled {
                name: "文件系统".to_string(),
                path: "/tmp/mcp.json".to_string(),
                message: "已写入".to_string(),
            },
            ViewUpdate::McpBackups {
                items: vec![McpBackupVm {
                    path: "/tmp/backup-1.json".to_string(),
                    file_name: "backup-1.json".to_string(),
                    taken_at: 1_764_926_400,
                    bytes: 512,
                }],
                message: String::new(),
            },
            ViewUpdate::McpRolledBack {
                path: "/tmp/backup-1.json".to_string(),
                message: "已回滚".to_string(),
            },
        ];
        for update in updates {
            let encoded = match serde_json::to_string(&update) {
                Ok(encoded) => encoded,
                Err(error) => panic!("Update 必须可序列化：{error}"),
            };
            let decoded: Result<ViewUpdate, _> = serde_json::from_str(&encoded);
            assert_eq!(decoded.ok(), Some(update));
        }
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
