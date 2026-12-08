//! 用户意图（`Effect`）。
//!
//! 状态机**只**产出 `Effect`：不读文件、不发网络、不起进程、不取时间。daemon 拿到
//! 这些值之后才去调 `agents-db` / `agents-acp` / `agents-git` / `agents-runtime`，
//! 再把结果以 [`crate::ViewUpdate`] 推回来。
//!
//! 这条单向链路是「UI 可单测、可回放」的全部原因：给同一个初始状态 + 同一串
//! 事件，永远得到同一串 `Effect`，不需要任何环境。

use serde::{Deserialize, Serialize};

/// 一次用户意图。
///
/// 变体名即语义，字段只放 daemon 真正需要的信息（id、路径、文本），不放 GPUI
/// 对象，也不放「UI 自己怎么想」。需要回填的可见状态一律走
/// [`crate::ViewUpdate`]。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Effect {
    /// 新建工作区（用户在模态里填了名称与根目录）。
    CreateWorkspace {
        /// 展示名称。
        name: String,
        /// 仓库根目录绝对路径。
        root_path: String,
    },
    /// 从工作区列表移除（不删磁盘文件）。
    RemoveWorkspace {
        /// 工作区 id。
        id: String,
    },
    /// 切换当前工作区。
    SelectWorkspace {
        /// 工作区 id。
        id: String,
    },
    /// 在指定工作区里新建会话。
    CreateSession {
        /// 目标工作区。
        workspace_id: String,
        /// 目标 Agent。
        agent_id: String,
    },
    /// 切换当前会话。
    SelectSession {
        /// 会话 id。
        id: String,
    },
    /// 关闭会话（结束进程并归档，不删消息）。
    CloseSession {
        /// 会话 id。
        id: String,
    },
    /// 从当前会话分叉出一个新会话。
    ForkSession {
        /// 源会话 id。
        id: String,
    },
    /// 发送一轮提示词。
    SendPrompt {
        /// 会话 id。
        session_id: String,
        /// 正文。
        text: String,
        /// 附件标识。
        attachments: Vec<String>,
        /// 模型。
        model: String,
        /// 推理强度。
        reasoning: String,
        /// 模式。
        mode: String,
    },
    /// 删除一条消息（只删本地历史，不影响已经发出的请求）。
    DeleteMessage {
        /// 会话 id。
        session_id: String,
        /// 消息 id。
        message_id: String,
    },
    /// 在运行中追加一段引导（不打断当前回合）。
    Steer {
        /// 会话 id。
        session_id: String,
        /// 追加文本。
        text: String,
    },
    /// 中止当前回合。
    CancelTurn {
        /// 会话 id。
        session_id: String,
    },
    /// 批准一条权限请求。
    ApprovePermission {
        /// 会话 id。
        session_id: String,
        /// 请求 id。
        request_id: String,
        /// 选中的决策 id。
        option_id: String,
    },
    /// 拒绝一条权限请求。
    RejectPermission {
        /// 会话 id。
        session_id: String,
        /// 请求 id。
        request_id: String,
    },
    /// 查询 `@` / `/` 提及候选。
    QueryMentions {
        /// 触发字符（`@` 或 `/`）。
        trigger: String,
        /// 触发字符之后的查询串。
        query: String,
    },
    /// 在当前会话里检索消息。
    SearchMessages {
        /// 查询串。
        query: String,
    },
    /// 跨会话 / 跨工作区检索。
    SearchAll {
        /// 查询串。
        query: String,
    },
    /// 打开文件（读入编辑器与 `code-view`）。
    OpenFile {
        /// 文件路径。
        path: String,
    },
    /// 在新的文件标签里打开一个文件（标签列表由 daemon 落库）。
    OpenFileTab {
        /// 文件路径。
        path: String,
    },
    /// 切换到一个已经打开的标签。
    ActivateFileTab {
        /// 文件路径。
        path: String,
    },
    /// 关闭一个文件标签（不删磁盘文件）。
    CloseFileTab {
        /// 文件路径。
        path: String,
    },
    /// 保存文件。
    SaveFile {
        /// 文件路径。
        path: String,
        /// 完整内容。
        content: String,
    },
    /// 在工作区里新建文件（父目录不存在时自动创建）。
    CreateFileEntry {
        /// 工作区根目录（绝对路径，daemon 会做授权校验）。
        root: String,
        /// 相对路径。
        path: String,
    },
    /// 在工作区里新建目录。
    CreateDirEntry {
        /// 工作区根目录。
        root: String,
        /// 相对路径。
        path: String,
    },
    /// 重命名文件或目录。
    RenameEntry {
        /// 工作区根目录。
        root: String,
        /// 原相对路径。
        from: String,
        /// 新相对路径。
        to: String,
    },
    /// 删除文件或目录（UI 负责二次确认）。
    DeleteEntry {
        /// 工作区根目录。
        root: String,
        /// 相对路径。
        path: String,
    },
    /// 移动文件或目录到另一个目录。
    MoveEntry {
        /// 工作区根目录。
        root: String,
        /// 源相对路径。
        from: String,
        /// 目标目录（相对路径，空串表示根目录）。
        dest_dir: String,
    },
    /// 在系统文件管理器里定位一个文件。
    RevealInFileManager {
        /// 绝对路径。
        path: String,
    },
    /// 用系统 Quick Look 预览文件。
    OpenQuickLook {
        /// 文件路径。
        path: String,
    },
    /// 用系统浏览器打开链接。
    OpenInBrowser {
        /// 完整 URL。
        url: String,
    },
    /// 暂存一个文件（逐文件列表使用）。
    GitStageFile {
        /// 仓库相对路径。
        path: String,
    },
    /// 取消暂存一个文件。
    GitUnstageFile {
        /// 仓库相对路径。
        path: String,
    },
    /// 丢弃一个文件的未暂存改动（UI 负责二次确认）。
    GitDiscardFile {
        /// 仓库相对路径。
        path: String,
    },
    /// 暂存全部改动。
    GitStageAll,
    /// 取消暂存全部改动。
    GitUnstageAll,
    /// 暂存一个文件。
    GitStage {
        /// 文件路径。
        path: String,
    },
    /// 取消暂存一个文件。
    GitUnstage {
        /// 文件路径。
        path: String,
    },
    /// 用给定提交信息提交已暂存改动。
    GitCommit {
        /// 提交信息。
        message: String,
    },
    /// 重新读取某个文件的差异。
    GitDiff {
        /// 文件路径。
        path: String,
    },
    /// 裁决一个冲突块。
    ResolveHunk {
        /// 文件路径。
        path: String,
        /// 冲突块下标。
        hunk_index: usize,
        /// 选择（`ours` / `theirs` / `both`）。
        choice: String,
    },
    /// 基于当前分支新建一个本地分支。
    CreateBranch {
        /// 新分支名。
        name: String,
    },
    /// 切换到指定分支。
    CheckoutBranch {
        /// 目标分支名。
        name: String,
    },
    /// 删除一个本地分支（当前分支由 daemon 再挡一次）。
    DeleteBranch {
        /// 目标分支名。
        name: String,
    },
    /// 为会话创建 worktree。
    CreateWorktree {
        /// 会话 id。
        session_id: String,
    },
    /// 删除 worktree 目录。
    RemoveWorktree {
        /// worktree 路径。
        path: String,
    },
    /// 创建一条待办。
    CreateTodo {
        /// 所属工作区。
        workspace_id: String,
        /// 标题。
        title: String,
        /// 提示词。
        prompt: String,
        /// 目标 Agent。
        agent_id: String,
        /// 优先级（0 低 / 1 普通 / 2 高）。
        priority: u8,
    },
    /// 运行待办（建 worktree 并起会话）。
    RunTodo {
        /// 待办 id。
        id: String,
    },
    /// 合并待办的 worktree。
    MergeTodo {
        /// 待办 id。
        id: String,
    },
    /// 取消待办。
    CancelTodo {
        /// 待办 id。
        id: String,
    },
    /// 丢弃待办：连同它的 worktree 一起删掉，不保留改动。
    DiscardTodo {
        /// 待办 id。
        id: String,
    },
    /// 刷新仓库面板（议题 / 拉取请求 / 检查）。
    RefreshRepo {
        /// 仓库连接 id。
        connection_id: String,
    },
    /// 新建议题。
    CreateIssue {
        /// 仓库连接 id。
        connection_id: String,
        /// 标题。
        title: String,
        /// 正文。
        body: String,
    },
    /// 合并拉取请求。
    MergePullRequest {
        /// 仓库连接 id。
        connection_id: String,
        /// 拉取请求编号。
        number: u64,
        /// 合并方式（`merge` / `squash` / `rebase`）。
        method: String,
    },
    /// 把议题转成待办。
    IssueToTodo {
        /// 仓库连接 id。
        connection_id: String,
        /// 议题编号。
        number: u64,
    },
    /// 给会话打标签。
    SetTag {
        /// 会话 id。
        session_id: String,
        /// 标签。
        tag: String,
    },
    /// 移除会话标签。
    RemoveTag {
        /// 会话 id。
        session_id: String,
        /// 标签。
        tag: String,
    },
    /// 新建一个 PTY 终端（pane id 由 daemon 分配并回推）。
    NewTerminal,
    /// 关闭一个终端。
    CloseTerminal {
        /// 局部 pane id。
        pane_id: String,
    },
    /// 向终端写入字节。
    ///
    /// 正常输入走宿主的 `terminal_input` 帧，不经过 UI；这个变体留给「粘贴到
    /// 指定 pane」这类由插件发起的写入。
    TerminalInput {
        /// 局部 pane id。
        pane_id: String,
        /// 原始字节。
        bytes: Vec<u8>,
    },
    /// 调整终端尺寸。
    TerminalResize {
        /// 局部 pane id。
        pane_id: String,
        /// 列数。
        cols: u16,
        /// 行数。
        rows: u16,
    },
    /// 保存一个设置项。
    SaveSetting {
        /// 设置键。
        key: String,
        /// 新值。
        value: agents_protocol::SettingValue,
    },
    /// 重新加载 Token 统计（筛选 / 翻页都走它）。
    LoadTokens {
        /// 查询条件。
        query: crate::model::TokenQuery,
    },
    /// 开关本地 HTTP 服务。
    ToggleLocalServer {
        /// 是否启用。
        enabled: bool,
    },
    /// 立即备份。
    BackupNow {
        /// 目标目录。
        path: String,
    },
    /// 从一个备份目录恢复（覆盖当前数据库，由 daemon 做二次校验）。
    RestoreBackup {
        /// 备份目录。
        path: String,
    },
    /// 立即同步某个配置。
    SyncNow {
        /// 同步配置 id。
        config_id: String,
    },
    /// 开关一条自动化。
    ToggleAutomation {
        /// 自动化 id。
        id: String,
    },
    /// 新建一个自定义 Agent（命令 + 参数 + 环境变量，由 daemon 校验可执行性）。
    CreateCustomAgent {
        /// 展示名。
        name: String,
        /// 启动命令。
        command: String,
        /// 启动参数。
        args: String,
        /// 环境变量（`KEY=VALUE`，一行一条）。
        env: String,
    },
    /// 移除一个自定义 Agent（内置预设不可删，由 daemon 再挡一次）。
    RemoveCustomAgent {
        /// Agent id。
        id: String,
    },
    /// 测试一个 Agent 能否启动（daemon 起一个空回合后立即退出）。
    TestCustomAgent {
        /// Agent id。
        id: String,
    },
    /// 为某个 Agent 安装技能。
    InstallSkill {
        /// 目标 Agent。
        agent_id: String,
        /// 技能名。
        name: String,
    },
    /// 卸载技能。
    RemoveSkill {
        /// 技能 id。
        id: String,
    },
    /// 开关技能。
    ToggleSkill {
        /// 技能 id。
        id: String,
    },
    /// 新增 MCP Server（`spec` 为 JSON 文本，由 daemon 校验并落库）。
    AddMcpServer {
        /// 规格文本。
        spec: String,
    },
    /// 移除 MCP Server。
    RemoveMcpServer {
        /// id。
        id: String,
    },
    /// 开关 MCP Server。
    ToggleMcpServer {
        /// id。
        id: String,
    },
    /// 在 MCP 注册表里搜索（`cursor` 为 `None` 表示第一页）。
    McpSearch {
        /// 查询串。
        query: String,
        /// 翻页游标（daemon 上一页回推的 `next_cursor`）。
        cursor: Option<String>,
    },
    /// 预览安装一个注册表里的 MCP Server。
    McpInstallPreview {
        /// 注册表键。
        server_key: String,
    },
    /// 确认安装一个注册表里的 MCP Server。
    McpInstallConfirm {
        /// 注册表键。
        server_key: String,
        /// 展示名（写入配置时用）。
        name: String,
    },
    /// 回滚最近一次 MCP 配置变更。
    McpRollbackLatest,
    /// 重新读取 MCP 配置备份列表。
    McpRefreshBackups,
    /// 导入历史会话（`agent_id` 为 `None` 表示所有 Agent）。
    ImportHistory {
        /// 限定 Agent；`None` 表示全部。
        agent_id: Option<String>,
    },
    /// 用模板脚手架一个新项目，并（可选）注册成工作区。
    ScaffoldProject {
        /// 模板标识（`rsc-cli` / `rust-lib` / `node-ts` / `python`）。
        template: String,
        /// 项目名。
        name: String,
        /// 父目录绝对路径。
        parent_dir: String,
        /// 完成后是否注册成工作区。
        register_workspace: bool,
    },
    /// 预览一个 Office / PDF 文件（daemon 解析成 Markdown 或表格后回推）。
    PreviewOffice {
        /// 文件路径。
        path: String,
    },
    /// 新建一个 Office 文档（`.docx` / `.xlsx` / `.pptx`）。
    CreateOfficeDocument {
        /// 目标绝对路径（扩展名决定格式，必须与 `kind` 一致）。
        path: String,
        /// 文档类型（`docx` / `xlsx` / `pptx`）。
        kind: String,
        /// 标题（docx 的一级标题 / pptx 的封面标题；xlsx 忽略）。
        title: String,
        /// 正文：docx 按空行分段、xlsx 按 CSV 行、pptx 用 `---` 分页。
        body: String,
    },
    /// 对已存在的 Office 文档做一次基础编辑并原子写回。
    EditOfficeDocument {
        /// 目标绝对路径。
        path: String,
        /// 文档类型（`docx` / `xlsx` / `pptx`）。
        kind: String,
        /// 编辑模式（`append` / `replace` / `cells` / `slide`）。
        mode: String,
        /// 编辑内容（含义随 `mode` 变化，见 daemon 的解析）。
        body: String,
    },
    /// 切换 Office 预览到某个工作表 / 页。
    PreviewOfficeSheet {
        /// 文件路径。
        path: String,
        /// 工作表名。
        sheet: String,
    },
    /// 用系统默认应用打开一个文件（绕开插件自己的预览器）。
    OpenWithSystem {
        /// 文件路径。
        path: String,
    },
    /// 重新检测可调试浏览器并刷新标签页列表。
    BrowserRefresh,
    /// 在可调试浏览器里打开一个地址。
    BrowserOpenUrl {
        /// 完整 URL。
        url: String,
    },
    /// 开关 Computer Use（允许插件代用户操作浏览器）。
    BrowserToggleComputerUse {
        /// 是否启用。
        enabled: bool,
    },
    /// 批准或拒绝一条浏览器操作（`action_id` 由 UI 在发起前生成并在确认弹窗里展示）。
    BrowserConfirmAction {
        /// 操作 id。
        action_id: String,
        /// 是否批准。
        approve: bool,
    },
    /// 选中浏览器页里的某个子标签（「标签页 / DOM 树 / 控制台 / 截图与 CUA」）。
    BrowserSelectTab {
        /// 浏览器标签页 id（不是页内子标签）。
        tab_id: String,
    },
    /// 读取某个浏览器标签页的 DOM 树。
    BrowserLoadDom {
        /// 浏览器标签页 id。
        tab_id: String,
    },
    /// 重新读取当前页面的控制台记录。
    BrowserRefreshConsole,
    /// 清空插件自己维护的控制台记录（不动浏览器侧的 console）。
    BrowserClearConsole,
    /// 截取当前浏览器标签页的可见区域。
    BrowserCaptureScreenshot {
        /// 浏览器标签页 id。
        tab_id: String,
    },
    /// 用系统预览打开一张截图。
    BrowserOpenScreenshot {
        /// 截图路径。
        path: String,
    },
    /// 通过 Computer Use 向页面输入一段文本。
    BrowserCuaType {
        /// 要输入的文本。
        text: String,
    },
    /// 通过 Computer Use 按一次键（如 `Enter` / `Meta+K`）。
    BrowserCuaKey {
        /// 键名。
        key: String,
    },
    /// 通过 Computer Use 在页面坐标处点击一次。
    BrowserCuaClick {
        /// 横坐标（页面逻辑像素）。
        x: i32,
        /// 纵坐标（页面逻辑像素）。
        y: i32,
    },
    /// 通过 Computer Use 滚动页面。
    BrowserCuaScroll {
        /// 纵向滚动量（正数向下）。
        dy: i32,
    },
    /// 把某个节点的 CSS 选择器复制到剪贴板（复制动作由 daemon 做）。
    BrowserCopySelector {
        /// CSS 选择器。
        selector: String,
    },
    /// 新建一条自动化（Cron）。
    AutomationCreate {
        /// 所属工作区。
        workspace_id: String,
        /// 名称。
        name: String,
        /// Cron 表达式。
        cron_expr: String,
        /// 提示词。
        prompt: String,
        /// 离线漏跑时是否在启动后补跑一次。
        catch_up_missed: bool,
    },
    /// 更新一条自动化（名称 / 表达式 / 提示词 / 启用 / 漏跑补跑）。
    AutomationUpdate {
        /// 自动化 id。
        id: String,
        /// 名称。
        name: String,
        /// Cron 表达式。
        cron_expr: String,
        /// 提示词。
        prompt: String,
        /// 是否启用。
        enabled: bool,
        /// 离线漏跑时是否在启动后补跑一次。
        catch_up_missed: bool,
    },
    /// 删除一条自动化。
    AutomationDelete {
        /// 自动化 id。
        id: String,
    },
    /// 立即运行一条自动化。
    AutomationRunNow {
        /// 自动化 id。
        id: String,
    },
    /// 读取一条自动化的运行历史（daemon 回推 [`crate::ViewUpdate::AutomationHistory`]）。
    RefreshAutomationHistory {
        /// 自动化 id。
        id: String,
    },
    /// 设置看板列数。
    SetBoardColumns {
        /// 列数（2 / 3 / 4）。
        columns: u8,
    },
    /// 新建仓库连接。
    RepoConnectionCreate {
        /// 服务商（`github` / `gitlab` / `gitea` / `forgejo`）。
        provider: String,
        /// 服务地址。
        base_url: String,
        /// 仓库所有者。
        owner: String,
        /// 仓库名。
        repo: String,
        /// 存放令牌的环境变量名（不传令牌本身）。
        token_env: String,
    },
    /// 测试一个仓库连接。
    RepoConnectionTest {
        /// 连接 id。
        id: String,
    },
    /// 删除一个仓库连接。
    RepoConnectionDelete {
        /// 连接 id。
        id: String,
    },
    /// 读取一个拉取请求的文件变更（daemon 回推 [`crate::ViewUpdate::RepoPullFiles`]）。
    RefreshPullRequestFiles {
        /// 仓库连接 id。
        connection_id: String,
        /// 拉取请求编号。
        number: u64,
    },
    /// 翻到仓库列表的某一页（`kind` 为 `issues` / `pulls`）。
    ///
    /// daemon 回推 [`crate::ViewUpdate::RepoPageState`] 告诉 UI 这一页之后还有没有
    /// 下一页；UI 不自己猜总数，也不缓存跨页结果。
    RefreshRepoPage {
        /// 仓库连接 id。
        connection_id: String,
        /// 列表类型（`issues` / `pulls`）。
        kind: String,
        /// 目标页码（从 1 开始）。
        page: u32,
    },
    /// 加载当前会话更早的一页消息。
    LoadEarlierMessages {
        /// 会话 id。
        session_id: String,
    },
    /// 新建一个委托任务。
    DelegateTask {
        /// 交给对方的提示词。
        prompt: String,
        /// 目标 Agent。
        agent_id: String,
        /// 目标工作区。
        workspace_id: String,
    },
    /// 取消一个委托任务。
    CancelDelegation {
        /// 任务 id。
        task_id: String,
    },
    /// 给运行中的委托追加一段引导。
    SteerDelegation {
        /// 任务 id。
        task_id: String,
        /// 追加文本。
        text: String,
    },
    /// 把当前会话交给另一个 Agent 接着做（daemon 为新 Agent 起一个会话，把上下文
    /// 摘要带过去）。
    HandoffSession {
        /// 源会话 id。
        session_id: String,
        /// 接手的目标 Agent id。
        target_agent: String,
    },
    /// 安装一个内置 Agent（写配置、校验命令可用）。
    InstallAgent {
        /// 目标 Agent id。
        agent_id: String,
    },
    /// 把一个已安装的 Agent 升级到当前版本。
    UpgradeAgent {
        /// 目标 Agent id。
        agent_id: String,
    },
    /// 以某条消息为界分叉会话：新会话只带这条及其之前的上下文。
    ForkSessionAt {
        /// 源会话 id。
        session_id: String,
        /// 分叉点消息 id。
        message_id: String,
    },
    /// 把整个会话导出成一个文件（Markdown / JSON 由 daemon 决定）。
    ExportConversation {
        /// 会话 id。
        session_id: String,
    },
    /// 暂停一条待办（不丢 worktree，只是不再往下跑）。
    PauseTodo {
        /// 待办 id。
        id: String,
    },
    /// 继续一条已暂停的待办。
    ResumeTodo {
        /// 待办 id。
        id: String,
    },
    /// 清空某个终端 pane 的可见输出（不结束进程，也不重置退出码）。
    ClearTerminal {
        /// 终端 pane 的局部 id（不带 `melody.agents:` 前缀）。
        pane_id: String,
    },
    /// 打开设置。
    OpenSettings,
    /// 关闭设置。
    CloseSettings,
    /// 请求刷新某个数据域（`workspaces` / `sessions` / `diff` / `board` / `git` …）。
    Refresh {
        /// 数据域名。
        what: String,
    },
    /// 展开文件树里的一个目录（懒加载：只读这一层）。
    LoadTreeChildren {
        /// 目录绝对路径。
        path: String,
    },
    /// 按文件名递归搜索工作区（返回只含命中链路的树）。
    SearchFiles {
        /// 查询串（空串由 UI 挡掉，不会发出来）。
        query: String,
    },
    /// 重置布局：分栏比例、动态标签与持久化的打开标签一起回到默认值。
    ResetLayout,
    /// 写入系统剪贴板（宿主 `clipboard_write`，不再依赖 `pbcopy`）。
    CopyToClipboard {
        /// 要复制的文本。
        text: String,
    },
    /// 请求宿主打开原生文件 / 目录选择器（结果经 `host_action_result` 回填）。
    PickPath {
        /// `directory` 或 `file`。
        mode: String,
        /// 面板标题。
        title: String,
        /// 选完之后要执行的动作（`workspace` / `office` / `file`）。
        purpose: String,
    },
    /// 把用户刚选定的目录加入授权目录（宿主 `authorize_dir`）。
    AuthorizeDir {
        /// 目录绝对路径。
        path: String,
        /// 授权成功后的后续动作（`workspace` / `reload`）。
        purpose: String,
    },
    /// 拖拽分栏结束：把新比例落库。
    ///
    /// UI 只负责把「用户拖到哪」算成两个比例；真正写 `workspaces.split_ratio`
    /// / `bottom_ratio` 是 daemon 的事（它才知道当前工作区 id）。
    SaveLayout {
        /// 上方水平分栏的首侧（中间区）占比。
        split_ratio: f32,
        /// 下方终端占比。
        bottom_ratio: f32,
    },
    /// 把一块内容弹成宿主的独立子窗口 / 置顶浮窗（宿主 v2 `open_window`）。
    PopOutWindow {
        /// 窗口内容。
        content: WindowContent,
        /// `true` 为置顶浮窗。
        floating: bool,
    },
    /// 收回自己弹出的子窗口（宿主 v2 `close_window`）。
    ClosePoppedWindow {
        /// 要收回的窗口内容。
        content: WindowContent,
    },
    /// 用户把一批本地路径拖进了工作区区域。
    ///
    /// 状态机不碰文件系统：目录 / 文件 / 已删除的分类交给 daemon（它才持有
    /// 授权目录与 `tokio::fs`）。这里只把宿主规范化过的路径原样带过去。
    DropPaths {
        /// 宿主规范化后的绝对路径。
        paths: Vec<String>,
    },
    /// 拖入的路径要先并入授权目录，后续读写才不会被 `Guard` 拒绝。
    AuthorizeDroppedPaths {
        /// 需要授权的路径（文件取其所在目录）。
        paths: Vec<String>,
    },
    /// 有路径没能并入附件（超长 / 超出上限），让 daemon 给用户一句中文提示。
    DroppedPathsRejected {
        /// 面向用户的原因。
        reason: String,
    },
}

/// 子窗口里显示什么。
///
/// 只描述**哪一种**内容，不携带路径 / 会话快照本身：窗口视图每次都由当前状态
/// 重渲染，弹出的那一刻与之后的状态永远一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WindowContent {
    /// 一个会话的完整对话（消息流 + 审批 + 输入框），与主窗口共享同一份状态。
    Session {
        /// 会话 id。
        session_id: String,
    },
    /// 中间区的文件 / 预览面板（跟随当前打开的文件）。
    Editor,
    /// 底部终端区（跟随当前 pane）。
    Terminal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_round_trip_through_json() {
        let effect = Effect::SendPrompt {
            session_id: "s1".to_string(),
            text: "你好".to_string(),
            attachments: vec!["file:a.md".to_string()],
            model: "default".to_string(),
            reasoning: "high".to_string(),
            mode: "agent".to_string(),
        };
        let encoded = serde_json::to_string(&effect);
        assert!(encoded.is_ok(), "Effect 必须可序列化");
        let decoded: Result<Effect, _> = serde_json::from_str(&encoded.unwrap_or_default());
        assert_eq!(decoded.ok(), Some(effect));
    }

    #[test]
    fn new_terminal_is_a_unit_variant() {
        let encoded = serde_json::to_string(&Effect::NewTerminal);
        assert_eq!(encoded.ok().as_deref(), Some(r#"{"type":"new_terminal"}"#));
    }

    #[test]
    fn browser_and_mcp_effects_round_trip_through_json() {
        // daemon 侧按同一份字段名反序列化：名字一改就是跨进程的静默失配，
        // 所以每个新变体都在这里钉死往返。
        let effects = vec![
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
        ];
        for effect in effects {
            let encoded = match serde_json::to_string(&effect) {
                Ok(encoded) => encoded,
                Err(error) => panic!("Effect 必须可序列化：{error}"),
            };
            let decoded: Result<Effect, _> = serde_json::from_str(&encoded);
            assert_eq!(decoded.ok(), Some(effect));
        }
    }

    #[test]
    fn repo_paging_effects_round_trip_through_json() {
        // daemon 侧按同一份字段名反序列化：`kind` / `page` 一改就是跨进程的
        // 静默失配，所以两个新意图都在这里钉死往返。
        let effects = vec![
            Effect::RefreshPullRequestFiles {
                connection_id: "conn-1".to_string(),
                number: 42,
            },
            Effect::RefreshRepoPage {
                connection_id: "conn-1".to_string(),
                kind: "issues".to_string(),
                page: 3,
            },
        ];
        for effect in effects {
            let encoded = match serde_json::to_string(&effect) {
                Ok(encoded) => encoded,
                Err(error) => panic!("Effect 必须可序列化：{error}"),
            };
            let decoded: Result<Effect, _> = serde_json::from_str(&encoded);
            assert_eq!(decoded.ok(), Some(effect));
        }
    }

    #[test]
    fn session_entry_effects_round_trip_through_json() {
        // 交接 / 安装 / 分叉 / 导出 / 暂停 / 清屏：daemon 侧按同一份字段名反序列化，
        // 名字一改就是跨进程的静默失配，所以在这里钉死往返。
        let effects = vec![
            Effect::HandoffSession {
                session_id: "s1".to_string(),
                target_agent: "codex".to_string(),
            },
            Effect::InstallAgent {
                agent_id: "claude-code".to_string(),
            },
            Effect::UpgradeAgent {
                agent_id: "claude-code".to_string(),
            },
            Effect::ForkSessionAt {
                session_id: "s1".to_string(),
                message_id: "m2".to_string(),
            },
            Effect::ExportConversation {
                session_id: "s1".to_string(),
            },
            Effect::PauseTodo {
                id: "todo-1".to_string(),
            },
            Effect::ResumeTodo {
                id: "todo-1".to_string(),
            },
            Effect::ClearTerminal {
                pane_id: "term-1".to_string(),
            },
        ];
        for effect in effects {
            let encoded = match serde_json::to_string(&effect) {
                Ok(encoded) => encoded,
                Err(error) => panic!("Effect 必须可序列化：{error}"),
            };
            let decoded: Result<Effect, _> = serde_json::from_str(&encoded);
            assert_eq!(decoded.ok(), Some(effect));
        }
    }
}
