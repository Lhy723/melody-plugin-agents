//! 节点 id 的真源与生成规则。
//!
//! 宿主对 id 的硬约束（`melody-plugin-api::view`）：
//!
//! - 非空、≤ 128 字节、只含 ASCII 字母数字与 `- _ . :`；
//! - 同一棵树内**全局唯一**（`Tree` / `List` / `Tabs` / `Accordion` 的条目 id 只在
//!   各自容器内唯一）；
//! - 可拖拽的 `Split`、可点击的 `Box` 必须带 id，否则宿主无法把事件路由回来。
//!
//! 本模块把「区-功能-序号」三段式（如 `sidebar-session-12`）固化成常量与构造函数，
//! 让 id 只在一个地方拼装：事件路由按同一套前缀解析，两边不可能漂移。

/// 页面级拖放接收 id（`Page.drop_target`，独立 id，不与任何节点重名）。
pub(crate) const PAGE_DROP: &str = "page-drop";
/// 侧栏：工作区下拉。
pub(crate) const SIDEBAR_WORKSPACE_SELECT: &str = "sidebar-workspace-select";
/// 侧栏：全文检索输入框。
pub(crate) const SIDEBAR_SEARCH_INPUT: &str = "sidebar-search-input";
/// 侧栏：检索范围下拉（当前会话 / 全部）。
pub(crate) const SIDEBAR_SEARCH_SCOPE: &str = "sidebar-search-scope";
/// 侧栏：检索提交按钮。
pub(crate) const SIDEBAR_SEARCH_SUBMIT: &str = "sidebar-search-submit";
/// 侧栏：新建会话。
pub(crate) const SIDEBAR_NEW_SESSION: &str = "sidebar-new-session";
/// 侧栏：新建工作区。
pub(crate) const SIDEBAR_NEW_WORKSPACE: &str = "sidebar-new-workspace";
/// 侧栏：移除当前工作区。
pub(crate) const SIDEBAR_WORKSPACE_REMOVE: &str = "sidebar-workspace-remove";
/// 侧栏：打开设置。
pub(crate) const SIDEBAR_SETTINGS: &str = "sidebar-settings";
/// 侧栏：标签筛选胶囊前缀（后接序号）。
pub(crate) const SIDEBAR_TAG_PREFIX: &str = "sidebar-tag-";
/// 侧栏：检索命中区。
pub(crate) const SIDEBAR_HITS: &str = "sidebar-hits";
/// 侧栏：单条检索命中前缀（后接序号）。
pub(crate) const SIDEBAR_HIT_PREFIX: &str = "sidebar-hit-";
/// 侧栏：会话树。
pub(crate) const SIDEBAR_SESSION_TREE: &str = "sidebar-session-tree";
/// 侧栏：今日用量卡片。
pub(crate) const SIDEBAR_USAGE: &str = "sidebar-usage";
/// 侧栏：看板与待办入口。
pub(crate) const SIDEBAR_BOARD: &str = "sidebar-board";
/// 侧栏：重置布局（分栏比例 / 动态标签 / 持久化标签一起回到默认）。
pub(crate) const SIDEBAR_RESET_LAYOUT: &str = "sidebar-reset-layout";

// ── Wave 3 IDE 骨架 / 树行操作 ──────────────────────────────────────────────

/// 左侧栏顶部刷新（重新拉取工作区与会话）。
pub(crate) const SIDEBAR_REFRESH: &str = "sidebar-refresh";
/// 顶部导航右侧「展开 / 收起右栏」。
pub(crate) const TOP_NAV_RIGHT_TOGGLE: &str = "topnav-right-toggle";
/// 右栏头部的「收起右栏」。
pub(crate) const RIGHT_COLLAPSE: &str = "right-collapse";
/// 右栏头部容器（Tabs + 收起按钮）。
pub(crate) const RIGHT_HEADER: &str = "right-header";
/// 右栏文件页：新建文件 / 新建目录 / 刷新。
pub(crate) const RIGHT_FILE_NEW: &str = "right-file-new";
pub(crate) const RIGHT_FILE_NEW_DIR: &str = "right-file-new-dir";
pub(crate) const RIGHT_FILES_REFRESH: &str = "right-files-refresh";
/// 右栏文件页的头 / 过滤行 / 仓库页头。
pub(crate) const RIGHT_FILES_HEADER: &str = "right-files-header";
pub(crate) const RIGHT_FILE_FILTER_ROW: &str = "right-file-filter-row";
pub(crate) const RIGHT_REPO_HEADER: &str = "right-repo-header";
/// 中间区仓库页的头容器。
pub(crate) const REPO_PAGE_HEADER: &str = "repo-page-header";
/// 看板页头与「待处理」列。
pub(crate) const BOARD_HEADER: &str = "board-header";
pub(crate) const BOARD_COLUMN_TODO: &str = "board-column-todo";
pub(crate) const BOARD_TODO_CARD_PREFIX: &str = "board-todo-card-";
/// 统计页头 / 单行筛选条。
pub(crate) const TOKENS_HEADER: &str = "tokens-header";
pub(crate) const TOKENS_FILTER_ROW: &str = "tokens-filter-row";
/// 自动化页：头 / 左右栏 / 列表选中 / 启停按钮。
pub(crate) const AUTOMATIONS_HEADER: &str = "automations-header";
pub(crate) const AUTOMATIONS_SPLIT: &str = "automations-split";
pub(crate) const AUTOMATIONS_LIST: &str = "automations-list";
/// 详情栏的「立即运行」：与左列表行内按钮区分 id，避免同树重复。
pub(crate) const AUTOMATION_DETAIL_RUN_PREFIX: &str = "automation-detail-run-";
pub(crate) const AUTOMATION_DETAIL_HISTORY_PREFIX: &str = "automation-detail-history-";
pub(crate) const AUTOMATION_DETAIL_EDIT_PREFIX: &str = "automation-detail-edit-";
pub(crate) const AUTOMATION_DETAIL_DELETE_PREFIX: &str = "automation-detail-delete-";
pub(crate) const AUTOMATIONS_DETAIL: &str = "automations-detail";
pub(crate) const AUTOMATION_SELECT_PREFIX: &str = "automation-select-";
pub(crate) const AUTOMATION_TOGGLE_BTN_PREFIX: &str = "automation-toggle-btn-";
/// 预览页单行工具栏。
pub(crate) const OFFICE_TOOLBAR: &str = "office-toolbar";
/// 浏览器页单行工具栏与子标签条。
pub(crate) const BROWSER_HEADER: &str = "browser-header";
pub(crate) const BROWSER_SUBTABS: &str = "browser-subtabs";
/// 委托页：头 / 父会话 / 子会话跳转。
pub(crate) const DELEGATIONS_HEADER: &str = "delegations-header";
pub(crate) const DELEGATION_JUMP_PARENT_PREFIX: &str = "delegation-jump-parent-";
pub(crate) const DELEGATION_JUMP_CHILD_PREFIX: &str = "delegation-jump-child-";
/// 终端抽屉的折叠 / 展开。
pub(crate) const TERMINAL_TOGGLE: &str = "terminal-toggle";
/// 对话页会话头的标签开关。
pub(crate) const CONV_TAGS_TOGGLE: &str = "conv-tags-toggle";
/// 对话页委托卡片的收起 / 展开。
pub(crate) const CONV_DELEGATIONS_TOGGLE: &str = "conv-delegations-toggle";

/// 树节点行尾动作 id（宿主回 `TreeNodeAction.action_id`）。
pub(crate) const TREE_ACTION_NEW_SESSION: &str = "new-session";
pub(crate) const TREE_ACTION_PIN: &str = "pin";
pub(crate) const TREE_ACTION_UNPIN: &str = "unpin";
pub(crate) const TREE_ACTION_CLOSE_SESSION: &str = "close-session";
pub(crate) const TREE_ACTION_REVEAL: &str = "reveal";
pub(crate) const TREE_ACTION_REMOVE_WORKSPACE: &str = "remove-workspace";
pub(crate) const TREE_ACTION_FILE_NEW: &str = "file-new";
pub(crate) const TREE_ACTION_FILE_NEW_DIR: &str = "file-new-dir";
pub(crate) const TREE_ACTION_FILE_RENAME: &str = "file-rename";
pub(crate) const TREE_ACTION_FILE_DELETE: &str = "file-delete";

/// 会话 / 工作区树右键菜单项 id。
pub(crate) const CTX_NEW_SESSION: &str = "ctx-new-session";
pub(crate) const CTX_REVEAL_WORKSPACE: &str = "ctx-reveal-workspace";
pub(crate) const CTX_REMOVE_WORKSPACE: &str = "ctx-remove-workspace";
pub(crate) const CTX_POPOUT_SESSION: &str = "ctx-popout-session";
pub(crate) const CTX_FORK_SESSION: &str = "ctx-fork-session";
pub(crate) const CTX_DELETE_SESSION: &str = "ctx-delete-session";
pub(crate) const CTX_PIN_SESSION: &str = "ctx-pin-session";
/// 侧栏：工作区分组节点前缀。
pub(crate) const SIDEBAR_GROUP_PREFIX: &str = "sidebar-group-";
/// 侧栏：会话节点前缀。
pub(crate) const SIDEBAR_SESSION_PREFIX: &str = "sidebar-session-";

/// 主区：外层垂直分栏（上主区 / 下终端）。
pub(crate) const CONTENT_VSPLIT: &str = "content-vsplit";
/// 主区：内层水平分栏（中间 / 右抽屉）。
pub(crate) const CONTENT_HSPLIT: &str = "content-hsplit";
/// 主区：中间标签页。
pub(crate) const CENTER_TABS: &str = "center-tabs";
/// 骨架顶部导航条（7 个主视图 Tab + 右栏开关）。
pub(crate) const TOP_NAV: &str = "top-nav";
/// 主区：中间区域的通知条。
pub(crate) const CENTER_NOTICES: &str = "center-notices";
/// 主区：单条通知的关闭按钮前缀（后接通知 id，含 `notice-` 前缀之外的部分）。
pub(crate) const DISMISS_NOTICE_PREFIX: &str = "notice-dismiss-";
/// 主区：对话页的消息虚拟列表。
pub(crate) const MESSAGES: &str = "messages";
/// 主区：权限审批占位容器（始终存在，便于整块替换）。
pub(crate) const CONV_APPROVAL: &str = "conv-approval";
/// 主区：对话工具栏。
pub(crate) const CONV_TOOLBAR: &str = "conv-toolbar";
/// 主区：对话输入区容器。
pub(crate) const COMPOSER_REGION: &str = "composer-region";
/// 主区：对话输入框。
pub(crate) const COMPOSER: &str = "composer";
/// 主区：Steer 按钮。
pub(crate) const COMPOSER_STEER: &str = "composer-steer";
/// 主区：Agent 选择。
pub(crate) const COMPOSER_AGENT: &str = "composer-agent";
/// 主区：模型选择。
pub(crate) const COMPOSER_MODEL: &str = "composer-model";
/// 主区：推理强度选择。
pub(crate) const COMPOSER_REASONING: &str = "composer-reasoning";
/// 主区：模式选择。
pub(crate) const COMPOSER_MODE: &str = "composer-mode";
/// 主区：附件芯片前缀。
pub(crate) const COMPOSER_ATTACHMENT_PREFIX: &str = "composer-attachment-";

/// 主区：会话标签输入框。
pub(crate) const CONV_TAG_INPUT: &str = "conv-tag-input";
/// 主区：添加会话标签。
pub(crate) const CONV_TAG_ADD: &str = "conv-tag-add";
/// 主区：移除会话标签前缀（后接序号）。
pub(crate) const CONV_TAG_REMOVE_PREFIX: &str = "conv-tag-remove-";
/// 主区：Fork 当前会话。
pub(crate) const CONV_FORK: &str = "conv-fork";
/// 主区：关闭当前会话。
pub(crate) const CONV_CLOSE: &str = "conv-close";
/// 主区：为当前会话创建 worktree。
pub(crate) const CONV_WORKTREE: &str = "conv-worktree";
/// 主区：导出当前会话。
pub(crate) const CONV_EXPORT: &str = "conv-export";
/// 主区：交接目标 Agent 下拉。
pub(crate) const CONV_HANDOFF_AGENT: &str = "conv-handoff-agent";
/// 主区：把会话交接出去。
pub(crate) const CONV_HANDOFF: &str = "conv-handoff";
/// 对话页：把当前会话弹成宿主的独立子窗口。
pub(crate) const CONV_POPOUT: &str = "conv-popout";
/// 对话页：把当前会话弹成置顶浮窗。
pub(crate) const CONV_FLOAT: &str = "conv-float";
/// 对话页：收回当前会话的子窗口（已弹出时取代上面两个按钮）。
pub(crate) const CONV_RECALL: &str = "conv-recall";
/// 主区：交接结果提示容器（始终存在，便于整块替换）。
pub(crate) const CONV_HANDOFF_RESULT: &str = "conv-handoff-result";
/// 主区：单条消息「从这里分叉」按钮前缀（后接消息节点段）。
pub(crate) const MSG_FORK_PREFIX: &str = "msg-fork-";

/// 中间区：代码面板容器。
pub(crate) const CENTER_CODE_PANE: &str = "center-code-pane";
/// 中间区：`code-view` 槽。
pub(crate) const CENTER_CODE_VIEW: &str = "center-code-view";
/// 中间区：可编辑文件内容。
pub(crate) const CENTER_FILE_EDITOR: &str = "center-file-editor";
/// 中间区：保存文件。
pub(crate) const CENTER_SAVE_FILE: &str = "center-save-file";
/// 中间区：Quick Look 预览。
pub(crate) const CENTER_QUICKLOOK: &str = "center-quicklook";
/// 中间区：差异面板容器。
pub(crate) const CENTER_DIFF_PANE: &str = "center-diff-pane";
/// 中间区：差异模式。
pub(crate) const CENTER_DIFF_MODE: &str = "center-diff-mode";
/// 中间区：重新读取差异。
pub(crate) const CENTER_DIFF_REFRESH: &str = "center-diff-refresh";
/// 中间区：`diff-view` 槽。
pub(crate) const CENTER_DIFF_VIEW: &str = "center-diff-view";
/// 中间区：暂存。
pub(crate) const CENTER_STAGE: &str = "center-stage";
/// 中间区：取消暂存。
pub(crate) const CENTER_UNSTAGE: &str = "center-unstage";
/// 中间区：打开提交模态。
pub(crate) const CENTER_COMMIT_OPEN: &str = "center-commit-open";

/// 右抽屉：文件面板容器。
pub(crate) const RIGHT_FILES_BODY: &str = "right-files-body";
/// 右抽屉：代码面板容器。
pub(crate) const RIGHT_CODE_PANE: &str = "right-code-pane";
/// 右抽屉：`code-view` 槽。
pub(crate) const RIGHT_CODE_VIEW: &str = "right-code-view";
/// 右抽屉：可编辑文件内容。
pub(crate) const RIGHT_FILE_EDITOR: &str = "right-file-editor";
/// 右抽屉：保存文件。
pub(crate) const RIGHT_SAVE_FILE: &str = "right-save-file";
/// 右抽屉：Quick Look 预览。
pub(crate) const RIGHT_QUICKLOOK: &str = "right-quicklook";
/// 右抽屉：差异面板容器。
pub(crate) const RIGHT_DIFF_PANE: &str = "right-diff-pane";
/// 右抽屉：差异模式。
pub(crate) const RIGHT_DIFF_MODE: &str = "right-diff-mode";
/// 右抽屉：重新读取差异。
pub(crate) const RIGHT_DIFF_REFRESH: &str = "right-diff-refresh";
/// 右抽屉：`diff-view` 槽。
pub(crate) const RIGHT_DIFF_VIEW: &str = "right-diff-view";
/// 右抽屉：暂存。
pub(crate) const RIGHT_STAGE: &str = "right-stage";
/// 右抽屉：取消暂存。
pub(crate) const RIGHT_UNSTAGE: &str = "right-unstage";
/// 右抽屉：打开提交模态。
pub(crate) const RIGHT_COMMIT_OPEN: &str = "right-commit-open";
/// 右抽屉：仓库面板容器。
pub(crate) const REPO_BODY: &str = "repo-body";

/// 右抽屉「代码」页：文件标签条容器。
pub(crate) const RIGHT_FILE_TABS: &str = "right-file-tabs";
/// 右抽屉「代码」页：单个文件标签前缀（后接序号）。
pub(crate) const FILE_TAB_PREFIX: &str = "file-tab-";
/// 右抽屉「代码」页：关闭某个文件标签前缀（后接序号）。
pub(crate) const FILE_TAB_CLOSE_PREFIX: &str = "file-tab-close-";

/// 仓库页：分支选择下拉。
pub(crate) const REPO_BRANCH_SELECT: &str = "repo-branch-select";
/// 仓库页：新分支名输入框。
pub(crate) const REPO_BRANCH_INPUT: &str = "repo-branch-input";
/// 仓库页：新建分支。
pub(crate) const REPO_BRANCH_CREATE: &str = "repo-branch-create";
/// 仓库页：切换分支。
pub(crate) const REPO_BRANCH_CHECKOUT: &str = "repo-branch-checkout";
/// 仓库页：删除分支。
pub(crate) const REPO_BRANCH_DELETE: &str = "repo-branch-delete";

/// 右抽屉仓库面板：议题 / 拉取请求状态筛选。
pub(crate) const REPO_FILTER_STATE: &str = "repo-filter-state";
/// 右抽屉仓库面板：议题 / 拉取请求关键词筛选。
pub(crate) const REPO_FILTER_QUERY: &str = "repo-filter-query";
/// 右抽屉仓库面板：议题标签筛选。
pub(crate) const REPO_LABEL_FILTER: &str = "repo-filter-label";
/// 仓库页：议题标签筛选（与右抽屉共用同一份状态，id 不同以免同屏撞车）。
pub(crate) const REPO_PAGE_LABEL_FILTER: &str = "repo-page-label";
/// 仓库页：PR 行内「文件」按钮前缀（后接拉取请求编号）。
pub(crate) const REPO_PULL_FILES_PREFIX: &str = "repo-pr-files-";
/// 右抽屉仓库面板：PR 行内「文件」按钮前缀（后接拉取请求编号）。
pub(crate) const RIGHT_PULL_FILES_PREFIX: &str = "right-pr-files-";
/// 模态：拉取请求文件变更。
pub(crate) const MODAL_PR_FILES: &str = "modal-pr-files";
/// 中间区动态标签：会话前缀。
pub(crate) const CENTER_DYNAMIC_SESSION_PREFIX: &str = "center-dyn-session-";
/// 中间区动态标签：文件前缀。
pub(crate) const CENTER_DYNAMIC_FILE_PREFIX: &str = "center-dyn-file-";
/// 模态：删除分支 / Worktree 的二次确认。
pub(crate) const MODAL_CONFIRM_DELETE: &str = "modal-confirm-delete";
/// 模态：确认删除。
pub(crate) const CONFIRM_DELETE_OK: &str = "confirm-delete-ok";
/// 模态：取消删除。
pub(crate) const CONFIRM_DELETE_CANCEL: &str = "confirm-delete-cancel";
/// 仓库页：议题分页。
pub(crate) const REPO_ISSUES_PAGE: &str = "repo-issues-page";
/// 仓库页：拉取请求分页。
pub(crate) const REPO_PULLS_PAGE: &str = "repo-pulls-page";
/// 模态：合并拉取请求确认。
pub(crate) const MODAL_MERGE_PR: &str = "modal-merge-pr";
/// 模态：合并方式下拉。
pub(crate) const REPO_MERGE_METHOD: &str = "repo-merge-method";
/// 模态：确认合并。
pub(crate) const REPO_MERGE_CONFIRM: &str = "repo-merge-confirm";
/// 模态：取消合并。
pub(crate) const REPO_MERGE_CANCEL: &str = "repo-merge-cancel";

/// 自动化页：行内「历史」前缀。
pub(crate) const AUTOMATIONS_HISTORY_PREFIX: &str = "automations-history-";
/// 模态：自动化运行历史。
pub(crate) const MODAL_AUTOMATION_HISTORY: &str = "modal-automation-history";
/// 模态：关闭运行历史。
pub(crate) const AUTOMATION_HISTORY_CLOSE: &str = "automation-history-close";

/// 设置：备份恢复目录。
pub(crate) const SYNC_RESTORE_PATH: &str = "sync-restore-path";
/// 设置：从备份恢复（打开确认）。
pub(crate) const SYNC_RESTORE_OPEN: &str = "sync-restore-open";
/// 模态：从备份恢复确认。
pub(crate) const MODAL_RESTORE_BACKUP: &str = "modal-restore-backup";
/// 模态：确认恢复。
pub(crate) const RESTORE_CONFIRM: &str = "restore-confirm";
/// 模态：取消恢复。
pub(crate) const RESTORE_CANCEL: &str = "restore-cancel";
/// 设置：恢复结果提示容器。
pub(crate) const RESTORE_RESULT: &str = "restore-result";

/// 设置：自定义 Agent 名称。
pub(crate) const CUSTOM_AGENT_NAME: &str = "custom-agent-name";
/// 设置：自定义 Agent 命令。
pub(crate) const CUSTOM_AGENT_COMMAND: &str = "custom-agent-command";
/// 设置：自定义 Agent 参数。
pub(crate) const CUSTOM_AGENT_ARGS: &str = "custom-agent-args";
/// 设置：自定义 Agent 环境变量。
pub(crate) const CUSTOM_AGENT_ENV: &str = "custom-agent-env";
/// 设置：新建自定义 Agent。
pub(crate) const CUSTOM_AGENT_CREATE: &str = "custom-agent-create";
/// 设置：测试 Agent 前缀。
pub(crate) const CUSTOM_AGENT_TEST_PREFIX: &str = "custom-agent-test-";
/// 设置：移除 Agent 前缀。
pub(crate) const CUSTOM_AGENT_REMOVE_PREFIX: &str = "custom-agent-remove-";
/// 设置：安装 / 升级内置预设前缀（后接 `custom_agents` 的原始下标）。
///
/// 与 [`CUSTOM_AGENT_TEST_PREFIX`] 同序：内置预设与自定义 Agent 共用一张表，
/// 下标必须取原始列表的位置，否则事件会打在别的行上。
pub(crate) const CUSTOM_AGENT_INSTALL_PREFIX: &str = "custom-agent-install-";
/// 设置：安装 / 升级预设前缀（后接 `agents` 下拉列表下标）。
///
/// daemon 还没推注册表时，预设表退回「composer 的 Agent 下拉」，那一份列表
/// 与 `custom_agents` 不是同一个数组，所以另起一个前缀，避免下标串台。
pub(crate) const AGENT_PRESET_INSTALL_PREFIX: &str = "agent-preset-install-";

/// 预览页：工作表下拉。
pub(crate) const OFFICE_SHEET: &str = "office-sheet";
/// 预览页：用系统应用打开。
pub(crate) const OFFICE_OPEN_SYSTEM: &str = "office-open-system";
/// 预览页：重新解析当前文件。
pub(crate) const OFFICE_REFRESH: &str = "office-refresh";
/// 预览页：对话与预览的并排分栏。
pub(crate) const OFFICE_SPLIT: &str = "office-split";
/// 预览页：左栏的最近消息列表。
pub(crate) const OFFICE_MESSAGES: &str = "office-messages";

/// 看板页：列数下拉。
pub(crate) const BOARD_COLUMNS_SELECT: &str = "board-columns-select";
/// 看板页：待办丢弃前缀。
pub(crate) const BOARD_TODO_DISCARD_PREFIX: &str = "board-todo-discard-";

/// 对话页：活动委托条容器。
pub(crate) const CONV_DELEGATION_BAR: &str = "conv-delegation-bar";
/// 对话页：委托条上的 Steer 输入框。
pub(crate) const CONV_DELEGATION_STEER: &str = "conv-delegation-steer";
/// 对话页：委托条上的 Steer 发送。
pub(crate) const CONV_DELEGATION_STEER_SEND: &str = "conv-delegation-steer-send";
/// 对话页：委托条上的取消。
pub(crate) const CONV_DELEGATION_CANCEL: &str = "conv-delegation-cancel";
/// 对话页：嵌进主对话流的委托进度卡容器。
pub(crate) const CONV_DELEGATION_CARDS: &str = "conv-delegation-cards";
/// 对话页：进度卡容器前缀（`conv-delegation-card-<task_id>`）。
pub(crate) const CONV_DELEGATION_CARD_PREFIX: &str = "conv-delegation-card-";
/// 对话页：进度卡上的引导输入前缀。
pub(crate) const CONV_DELEGATION_CARD_STEER_PREFIX: &str = "conv-delegation-card-steer-";
/// 对话页：进度卡上的引导发送前缀。
pub(crate) const CONV_DELEGATION_CARD_STEER_SEND_PREFIX: &str = "conv-delegation-card-steer-send-";
/// 对话页：进度卡上的取消前缀。
pub(crate) const CONV_DELEGATION_CARD_CANCEL_PREFIX: &str = "conv-delegation-card-cancel-";

/// 底部终端：当前 pane 的运行状态容器。
pub(crate) const TERMINAL_STATUS: &str = "terminal-status";

/// 右抽屉：标签页。
pub(crate) const RIGHT_TABS: &str = "right-tabs";
/// 右抽屉：文件过滤输入框。
pub(crate) const RIGHT_FILE_FILTER: &str = "right-file-filter";
/// 右抽屉：文件树。
pub(crate) const RIGHT_FILE_TREE: &str = "right-file-tree";
/// 右抽屉：文件树节点前缀。
pub(crate) const RIGHT_FILE_PREFIX: &str = "right-file-";
/// 右抽屉：仓库面板刷新。
pub(crate) const REPO_REFRESH: &str = "repo-refresh";
/// 右抽屉：新建议题。
pub(crate) const REPO_NEW_ISSUE: &str = "repo-new-issue";
/// 右抽屉：议题选择（用于转为待办）。
pub(crate) const REPO_ISSUE_SELECT: &str = "repo-issue-select";
/// 右抽屉：议题转待办。
pub(crate) const REPO_ISSUE_TO_TODO: &str = "repo-issue-to-todo";
/// 右抽屉：拉取请求选择（用于合并）。
pub(crate) const REPO_PR_SELECT: &str = "repo-pr-select";
/// 右抽屉：合并拉取请求。
pub(crate) const REPO_MERGE_PR: &str = "repo-merge-pr";
/// 右抽屉：在浏览器打开选中的拉取请求。
pub(crate) const REPO_OPEN_PR: &str = "repo-open-pr";

/// 自动化页：主体容器（整块可替换）。
pub(crate) const AUTOMATIONS_BODY: &str = "automations-body";
/// 自动化页：新建按钮。
pub(crate) const AUTOMATIONS_NEW: &str = "automations-new";
/// 自动化页：行内「立即运行」前缀。
pub(crate) const AUTOMATIONS_RUN_PREFIX: &str = "automations-run-";
/// 自动化页：行内「编辑」前缀。
pub(crate) const AUTOMATIONS_EDIT_PREFIX: &str = "automations-edit-";
/// 自动化页：行内「删除」前缀。
pub(crate) const AUTOMATIONS_DELETE_PREFIX: &str = "automations-delete-";
/// 模态：新建 / 编辑自动化。
pub(crate) const MODAL_AUTOMATION: &str = "modal-automation";
/// 模态：自动化名称。
pub(crate) const AUTOMATIONS_NAME: &str = "automations-name";
/// 模态：Cron 表达式。
pub(crate) const AUTOMATIONS_CRON: &str = "automations-cron";
/// 模态：提示词。
pub(crate) const AUTOMATIONS_PROMPT: &str = "automations-prompt";
/// 模态：所属工作区。
pub(crate) const AUTOMATIONS_WORKSPACE: &str = "automations-workspace";
/// 模态：启用开关。
pub(crate) const AUTOMATIONS_ENABLED: &str = "automations-enabled";
/// 模态：离线漏跑补跑开关。
pub(crate) const AUTOMATIONS_CATCH_UP: &str = "automations-catch-up";
/// 模态：保存。
pub(crate) const AUTOMATIONS_CONFIRM: &str = "automations-confirm";
/// 模态：取消。
pub(crate) const AUTOMATIONS_CANCEL: &str = "automations-cancel";

/// 仓库页：主体容器（整块可替换）。
pub(crate) const REPO_PAGE_BODY: &str = "repo-page-body";
/// 仓库页：服务商下拉。
pub(crate) const REPO_CONNECT_PROVIDER: &str = "repo-connect-provider";
/// 仓库页：服务地址。
pub(crate) const REPO_CONNECT_BASE_URL: &str = "repo-connect-base-url";
/// 仓库页：所有者。
pub(crate) const REPO_CONNECT_OWNER: &str = "repo-connect-owner";
/// 仓库页：仓库名。
pub(crate) const REPO_CONNECT_REPO: &str = "repo-connect-repo";
/// 仓库页：令牌环境变量名。
pub(crate) const REPO_CONNECT_TOKEN_ENV: &str = "repo-connect-token-env";
/// 仓库页：连接前先测试。
pub(crate) const REPO_CONNECT_TEST_FIRST: &str = "repo-connect-test-first";
/// 仓库页：建立连接。
pub(crate) const REPO_CONNECT_SUBMIT: &str = "repo-connect-submit";
/// 仓库页：测试连接前缀。
pub(crate) const REPO_TEST_PREFIX: &str = "repo-test-";
/// 仓库页：删除连接前缀。
pub(crate) const REPO_DELETE_PREFIX: &str = "repo-delete-";

/// 预览页：主体容器（整块可替换）。
pub(crate) const OFFICE_BODY: &str = "office-body";
/// 预览页：路径输入框。
pub(crate) const OFFICE_PATH: &str = "office-path";
/// 预览页：预览按钮。
pub(crate) const OFFICE_PREVIEW: &str = "office-preview";
/// 预览页：Markdown 槽。
pub(crate) const OFFICE_MARKDOWN: &str = "office-markdown";

/// 浏览器页：主体容器（整块可替换）。
pub(crate) const BROWSER_BODY: &str = "browser-body";
/// 浏览器页：页内子标签（标签页 / DOM 树 / 控制台 / 截图与 CUA）。
pub(crate) const BROWSER_TABS: &str = "browser-tabs";
/// 浏览器页：`标签页` 子标签 id。
pub(crate) const BROWSER_SUBTAB_PAGES: &str = "browser-subtab-pages";
/// 浏览器页：`DOM 树` 子标签 id。
pub(crate) const BROWSER_SUBTAB_DOM: &str = "browser-subtab-dom";
/// 浏览器页：`控制台` 子标签 id。
pub(crate) const BROWSER_SUBTAB_CONSOLE: &str = "browser-subtab-console";
/// 浏览器页：`截图与 CUA` 子标签 id。
pub(crate) const BROWSER_SUBTAB_CAPTURES: &str = "browser-subtab-captures";
/// 浏览器页：可选中标签列表。
pub(crate) const BROWSER_TAB_LIST: &str = "browser-tab-list";
/// 浏览器页：标签列表项前缀。
pub(crate) const BROWSER_TAB_ITEM_PREFIX: &str = "browser-tab-item-";
/// 浏览器页：DOM 树。
pub(crate) const BROWSER_DOM_TREE: &str = "browser-dom-tree";
/// 浏览器页：重新加载 DOM。
pub(crate) const BROWSER_DOM_RELOAD: &str = "browser-dom-reload";
/// 浏览器页：选中节点详情容器。
pub(crate) const BROWSER_DOM_DETAIL: &str = "browser-dom-detail";
/// 浏览器页：复制选择器。
pub(crate) const BROWSER_DOM_COPY_SELECTOR: &str = "browser-dom-copy-selector";
/// 浏览器页：控制台级别筛选。
pub(crate) const BROWSER_CONSOLE_LEVEL: &str = "browser-console-level";
/// 浏览器页：刷新控制台。
pub(crate) const BROWSER_CONSOLE_REFRESH: &str = "browser-console-refresh";
/// 浏览器页：清空控制台。
pub(crate) const BROWSER_CONSOLE_CLEAR: &str = "browser-console-clear";
/// 浏览器页：截取当前页。
pub(crate) const BROWSER_SHOT_CAPTURE: &str = "browser-shot-capture";
/// 浏览器页：截图列表。
pub(crate) const BROWSER_SHOT_LIST: &str = "browser-shot-list";
/// 浏览器页：截图列表项前缀。
pub(crate) const BROWSER_SHOT_ITEM_PREFIX: &str = "browser-shot-item-";
/// 浏览器页：用系统预览打开截图。
pub(crate) const BROWSER_SHOT_OPEN: &str = "browser-shot-open";
/// 浏览器页：CUA 动作。
pub(crate) const BROWSER_CUA_ACTION: &str = "browser-cua-action";
/// 浏览器页：CUA 输入文本。
pub(crate) const BROWSER_CUA_TEXT: &str = "browser-cua-text";
/// 浏览器页：CUA 按键。
pub(crate) const BROWSER_CUA_KEY: &str = "browser-cua-key";
/// 浏览器页：CUA 点击横坐标。
pub(crate) const BROWSER_CUA_X: &str = "browser-cua-x";
/// 浏览器页：CUA 点击纵坐标。
pub(crate) const BROWSER_CUA_Y: &str = "browser-cua-y";
/// 浏览器页：CUA 滚动量。
pub(crate) const BROWSER_CUA_DY: &str = "browser-cua-dy";
/// 浏览器页：CUA 提交。
pub(crate) const BROWSER_CUA_SUBMIT: &str = "browser-cua-submit";
/// 浏览器页：重新检测。
pub(crate) const BROWSER_REDETECT: &str = "browser-redetect";
/// 浏览器页：URL 输入框。
pub(crate) const BROWSER_URL: &str = "browser-url";
/// 浏览器页：打开 URL。
pub(crate) const BROWSER_OPEN: &str = "browser-open";
/// 浏览器页：刷新标签页。
pub(crate) const BROWSER_REFRESH: &str = "browser-refresh";
/// 浏览器页：Computer Use 开关。
pub(crate) const BROWSER_CUA: &str = "browser-cua";
/// 模态：浏览器操作确认。
pub(crate) const MODAL_BROWSER_CONFIRM: &str = "modal-browser-confirm";
/// 模态：批准浏览器操作。
pub(crate) const BROWSER_CONFIRM_APPROVE: &str = "browser-confirm-approve";
/// 模态：拒绝浏览器操作。
pub(crate) const BROWSER_CONFIRM_REJECT: &str = "browser-confirm-reject";

/// 委托页：主体容器（整块可替换）。
pub(crate) const DELEGATIONS_BODY: &str = "delegations-body";
/// 委托页：新建委托。
pub(crate) const DELEGATIONS_NEW: &str = "delegations-new";
/// 委托页：卡片节点前缀。
pub(crate) const DELEGATION_ROW_PREFIX: &str = "delegation-row-";
/// 委托页：Steer 输入框前缀。
pub(crate) const DELEGATION_STEER_PREFIX: &str = "delegation-steer-";
/// 委托页：Steer 发送前缀。
pub(crate) const DELEGATION_STEER_SEND_PREFIX: &str = "delegation-steer-send-";
/// 委托页：取消前缀。
pub(crate) const DELEGATION_CANCEL_PREFIX: &str = "delegation-cancel-";
/// 模态：新建委托。
pub(crate) const MODAL_DELEGATION: &str = "modal-delegation";
/// 模态：委托目标 Agent。
pub(crate) const DELEGATION_AGENT: &str = "delegation-agent";
/// 模态：委托目标工作区。
pub(crate) const DELEGATION_WORKSPACE: &str = "delegation-workspace";
/// 模态：委托提示词。
pub(crate) const DELEGATION_PROMPT: &str = "delegation-prompt";
/// 模态：提交委托。
pub(crate) const DELEGATION_CONFIRM: &str = "delegation-confirm";
/// 模态：取消委托。
pub(crate) const DELEGATION_MODAL_CANCEL: &str = "delegation-modal-cancel";

/// 侧栏：新建项目。
pub(crate) const SIDEBAR_NEW_PROJECT: &str = "sidebar-new-project";
/// 侧栏：导入历史。
pub(crate) const SIDEBAR_IMPORT_HISTORY: &str = "sidebar-import-history";
/// 模态：新建项目。
pub(crate) const MODAL_SCAFFOLD: &str = "modal-scaffold";
/// 模态：模板下拉。
pub(crate) const SCAFFOLD_TEMPLATE: &str = "scaffold-template";
/// 模态：项目名。
pub(crate) const SCAFFOLD_NAME: &str = "scaffold-name";
/// 模态：父目录。
pub(crate) const SCAFFOLD_PARENT: &str = "scaffold-parent";
/// 模态：完成后注册工作区。
pub(crate) const SCAFFOLD_REGISTER: &str = "scaffold-register";
/// 模态：创建项目。
pub(crate) const SCAFFOLD_CONFIRM: &str = "scaffold-confirm";
/// 模态：取消。
pub(crate) const SCAFFOLD_CANCEL: &str = "scaffold-cancel";
/// 模态：导入历史。
pub(crate) const MODAL_IMPORT_HISTORY: &str = "modal-import-history";
/// 模态：导入来源 Agent。
pub(crate) const HISTORY_AGENT: &str = "history-agent";
/// 模态：开始导入。
pub(crate) const HISTORY_CONFIRM: &str = "history-confirm";
/// 模态：取消导入。
pub(crate) const HISTORY_CANCEL: &str = "history-cancel";

/// 对话页：加载更早的消息。
pub(crate) const CONV_LOAD_EARLIER: &str = "conv-load-earlier";

/// 底部终端：区域容器（整块可替换）。
pub(crate) const TERMINAL_REGION: &str = "terminal-region";
/// 底部终端：标签页。
pub(crate) const TERMINAL_TABS: &str = "terminal-tabs";
/// 底部终端：新建。
pub(crate) const TERMINAL_NEW: &str = "terminal-new";
/// 底部终端：关闭当前。
pub(crate) const TERMINAL_CLOSE: &str = "terminal-close";
/// 底部终端：清空当前 pane 的可见输出。
pub(crate) const TERMINAL_CLEAR: &str = "terminal-clear";
/// 底部终端：终端槽。
pub(crate) const TERMINAL_VIEW: &str = "terminal-view";
/// 底部终端：弹成独立子窗口。
pub(crate) const TERMINAL_POPOUT: &str = "terminal-popout";
/// 底部终端：弹成置顶浮窗。
pub(crate) const TERMINAL_FLOAT: &str = "terminal-float";
/// 底部终端：收回子窗口。
pub(crate) const TERMINAL_RECALL: &str = "terminal-recall";
/// 文件 / 预览面板：弹成独立子窗口。
pub(crate) const FILE_POPOUT: &str = "file-popout";
/// 文件 / 预览面板：弹成置顶浮窗。
pub(crate) const FILE_FLOAT: &str = "file-float";
/// 文件 / 预览面板：收回子窗口。
pub(crate) const FILE_RECALL: &str = "file-recall";
/// 右抽屉文件区的「独立窗口」按钮：中心代码面板与文件区可能同屏，id 必须分开。
pub(crate) const FILES_POPOUT: &str = "files-popout";
/// 右抽屉文件区的「置顶浮窗」按钮。
pub(crate) const FILES_FLOAT: &str = "files-float";
/// 右抽屉文件区的「收回窗口」按钮。
pub(crate) const FILES_RECALL: &str = "files-recall";
/// 子窗口标题条上的「收回」按钮（子窗口是独立的树，id 可以复用）。
pub(crate) const WINDOW_RECALL: &str = "window-recall";

/// 看板页：主体容器。
pub(crate) const BOARD_BODY: &str = "board-body";
/// 看板页：刷新。
pub(crate) const BOARD_REFRESH: &str = "board-refresh";
/// 看板页：待办标题。
pub(crate) const BOARD_TODO_TITLE: &str = "board-todo-title";
/// 看板页：待办提示词。
pub(crate) const BOARD_TODO_PROMPT: &str = "board-todo-prompt";
/// 看板页：待办 Agent 选择。
pub(crate) const BOARD_TODO_AGENT: &str = "board-todo-agent";
/// 看板页：创建待办。
pub(crate) const BOARD_TODO_CREATE: &str = "board-todo-create";
pub(crate) const BOARD_TODO_OPEN: &str = "board-todo-open";
pub(crate) const BOARD_TODO_CANCEL_MODAL: &str = "board-todo-cancel-modal";
pub(crate) const BOARD_TODO_WORKSPACE: &str = "board-todo-workspace";
pub(crate) const BOARD_TODO_PRIORITY: &str = "board-todo-priority";
pub(crate) const MODAL_BOARD_TODO: &str = "modal-board-todo";
/// 看板页：卡片节点前缀。
pub(crate) const BOARD_CARD_PREFIX: &str = "board-card-";
/// 看板页：卡片聚焦前缀。
pub(crate) const BOARD_CARD_FOCUS_PREFIX: &str = "board-card-focus-";
/// 看板页：卡片中止前缀。
pub(crate) const BOARD_CARD_CANCEL_PREFIX: &str = "board-card-cancel-";
/// 看板页：待办运行前缀。
pub(crate) const BOARD_TODO_RUN_PREFIX: &str = "board-todo-run-";
/// 看板页：待办合并前缀。
pub(crate) const BOARD_TODO_MERGE_PREFIX: &str = "board-todo-merge-";
/// 看板页：待办取消前缀。
pub(crate) const BOARD_TODO_CANCEL_PREFIX: &str = "board-todo-cancel-";
/// 看板页：待办暂停前缀。
pub(crate) const BOARD_TODO_PAUSE_PREFIX: &str = "board-todo-pause-";
/// 看板页：待办继续前缀。
pub(crate) const BOARD_TODO_RESUME_PREFIX: &str = "board-todo-resume-";
/// 看板页：清理待办 worktree 前缀。
pub(crate) const BOARD_TODO_CLEAN_PREFIX: &str = "board-todo-clean-";

/// 统计页：主体容器。
pub(crate) const TOKENS_BODY: &str = "tokens-body";
/// 统计页：趋势图。
pub(crate) const TOKENS_TREND: &str = "tokens-trend";
/// 统计页：热力图。
pub(crate) const TOKENS_HEATMAP: &str = "tokens-heatmap";
/// 统计页：工作区筛选。
pub(crate) const TOKENS_FILTER_WORKSPACE: &str = "tokens-filter-workspace";
/// 统计页：Agent 筛选。
pub(crate) const TOKENS_FILTER_AGENT: &str = "tokens-filter-agent";
/// 统计页：模型筛选。
pub(crate) const TOKENS_FILTER_MODEL: &str = "tokens-filter-model";
/// 统计页：时间范围筛选。
pub(crate) const TOKENS_FILTER_RANGE: &str = "tokens-filter-range";
/// 统计页：明细上一页。
pub(crate) const TOKENS_PREV: &str = "tokens-prev";
/// 统计页：明细下一页。
pub(crate) const TOKENS_NEXT: &str = "tokens-next";

/// 设置：标签页。
pub(crate) const SETTINGS_TABS: &str = "settings-tabs";
/// 设置：字段前缀。
pub(crate) const SETTINGS_FIELD_PREFIX: &str = "settings-field-";
/// 文本类插件设置的手动提交按钮（避免逐字符落盘）。
pub(crate) const SETTINGS_SAVE_PREFIX: &str = "settings-save-";
/// 设置：关闭。
pub(crate) const SETTINGS_CLOSE: &str = "settings-close";
/// 设置：技能安装名。
pub(crate) const SKILLS_NAME: &str = "skills-name";
/// 设置：技能安装目标 Agent。
pub(crate) const SKILLS_AGENT: &str = "skills-agent";
/// 设置：安装技能。
pub(crate) const SKILLS_INSTALL: &str = "skills-install";
/// 设置：设置表单主体（整块可替换）。
pub(crate) const SETTINGS_BODY: &str = "settings-body";
/// 设置：技能开关前缀。
pub(crate) const SKILL_TOGGLE_PREFIX: &str = "skill-toggle-";
/// 设置：技能卸载前缀。
pub(crate) const SKILL_REMOVE_PREFIX: &str = "skill-remove-";
/// 设置：MCP 开关前缀。
pub(crate) const MCP_TOGGLE_PREFIX: &str = "mcp-toggle-";
/// 设置：MCP 移除前缀。
pub(crate) const MCP_REMOVE_PREFIX: &str = "mcp-remove-";
/// 设置：自动化开关前缀。
pub(crate) const AUTOMATION_TOGGLE_PREFIX: &str = "automation-toggle-";
/// 设置：MCP 规格文本。
pub(crate) const MCP_SPEC: &str = "mcp-spec";
/// 设置：新增 MCP。
pub(crate) const MCP_ADD: &str = "mcp-add";
/// 设置：MCP 注册表搜索框。
pub(crate) const MCP_REGISTRY_QUERY: &str = "mcp-registry-query";
/// 设置：MCP 注册表搜索。
pub(crate) const MCP_REGISTRY_SEARCH: &str = "mcp-registry-search";
/// 设置：MCP 注册表下一页。
pub(crate) const MCP_REGISTRY_NEXT: &str = "mcp-registry-next";
/// 设置：MCP 注册表安装按钮前缀。
pub(crate) const MCP_REGISTRY_INSTALL_PREFIX: &str = "mcp-registry-install-";
/// 模态：MCP 安装预览。
pub(crate) const MODAL_MCP_INSTALL_PREVIEW: &str = "modal-mcp-install-preview";
/// 模态：MCP 安装确认。
pub(crate) const MCP_INSTALL_CONFIRM: &str = "mcp-registry-install-confirm";
/// 模态：MCP 安装取消。
pub(crate) const MCP_INSTALL_CANCEL: &str = "mcp-registry-install-cancel";
/// 设置：MCP 备份刷新。
pub(crate) const MCP_BACKUP_REFRESH: &str = "mcp-backup-refresh";
/// 设置：MCP 回滚上次变更。
pub(crate) const MCP_BACKUP_ROLLBACK: &str = "mcp-backup-rollback";
/// 模态：MCP 回滚确认。
pub(crate) const MODAL_MCP_ROLLBACK: &str = "modal-mcp-rollback";
/// 模态：MCP 回滚确认按钮。
pub(crate) const MCP_ROLLBACK_CONFIRM: &str = "mcp-backup-rollback-confirm";
/// 模态：MCP 回滚取消按钮。
pub(crate) const MCP_ROLLBACK_CANCEL: &str = "mcp-backup-rollback-cancel";
/// 设置：本地服务开关。
pub(crate) const SYNC_LOCAL_SERVER: &str = "sync-local-server";
/// 设置：本地服务 token 复制按钮。
pub(crate) const SYNC_LOCAL_SERVER_TOKEN: &str = "sync-local-server-token";
/// 设置：备份目录。
pub(crate) const SYNC_BACKUP_PATH: &str = "sync-backup-path";
/// 设置：立即备份。
pub(crate) const SYNC_BACKUP: &str = "sync-backup";
/// 设置：同步配置选择。
pub(crate) const SYNC_CONFIG: &str = "sync-config";
/// 设置：立即同步。
pub(crate) const SYNC_NOW: &str = "sync-now";

/// 模态：新建工作区。
pub(crate) const MODAL_NEW_WORKSPACE: &str = "modal-new-workspace";
/// 模态：工作区名称。
pub(crate) const WORKSPACE_NAME: &str = "workspace-name";
/// 模态：工作区根目录。
pub(crate) const WORKSPACE_ROOT: &str = "workspace-root";
/// 模态：确认新建工作区。
pub(crate) const WORKSPACE_CREATE: &str = "workspace-create";
/// 模态：取消新建工作区。
pub(crate) const WORKSPACE_CANCEL: &str = "workspace-cancel";

/// 模态：提交。
pub(crate) const MODAL_COMMIT: &str = "modal-commit";
/// 模态：提交信息。
pub(crate) const COMMIT_MESSAGE: &str = "commit-message";
/// 模态：确认提交。
pub(crate) const COMMIT_CONFIRM: &str = "commit-confirm";
/// 模态：取消提交。
pub(crate) const COMMIT_CANCEL: &str = "commit-cancel";

/// 模态：新建议题。
pub(crate) const MODAL_ISSUE: &str = "modal-issue";
/// 模态：议题标题。
pub(crate) const ISSUE_TITLE: &str = "issue-title";
/// 模态：议题正文。
pub(crate) const ISSUE_BODY: &str = "issue-body";
/// 模态：提交议题。
pub(crate) const ISSUE_CREATE: &str = "issue-create";
/// 模态：取消议题。
pub(crate) const ISSUE_CANCEL: &str = "issue-cancel";

/// 模态：权限审批。
pub(crate) const MODAL_APPROVAL: &str = "modal-approval";
/// 模态：权限选项前缀（后接序号）。
pub(crate) const APPROVAL_OPTION_PREFIX: &str = "approval-option-";
/// 对话内审批面板的选项前缀：与弹窗分开，避免同一请求在树上出现重复 id。
pub(crate) const CONV_APPROVAL_OPTION_PREFIX: &str = "conv-approval-option-";
pub(crate) const CONV_APPROVAL_REJECT: &str = "conv-approval-reject";
/// 单条消息操作（后缀是消息节点 stem）。
pub(crate) const MSG_COPY_PREFIX: &str = "msg-copy-";
pub(crate) const MSG_RETRY_PREFIX: &str = "msg-retry-";
pub(crate) const MSG_EDIT_PREFIX: &str = "msg-edit-";
pub(crate) const MSG_QUOTE_PREFIX: &str = "msg-quote-";
pub(crate) const MSG_DELETE_PREFIX: &str = "msg-delete-";
/// 委托卡片 / 委托页：打开子会话。
pub(crate) const CONV_DELEGATION_CARD_OPEN_PREFIX: &str = "conv-delegation-open-";
pub(crate) const DELEGATION_OPEN_PREFIX: &str = "delegation-open-";
/// 对话工具栏：返回父会话。
pub(crate) const CONV_BACK_TO_PARENT: &str = "conv-back-to-parent";
/// 逐文件暂存 / 取消暂存 / 丢弃改动。
pub(crate) const GIT_STAGE_ALL: &str = "git-stage-all";
pub(crate) const GIT_UNSTAGE_ALL: &str = "git-unstage-all";
pub(crate) const GIT_FILE_OPEN_PREFIX: &str = "git-file-open-";
pub(crate) const GIT_FILE_STAGE_PREFIX: &str = "git-file-stage-";
pub(crate) const GIT_FILE_UNSTAGE_PREFIX: &str = "git-file-unstage-";
pub(crate) const GIT_FILE_DISCARD_PREFIX: &str = "git-file-discard-";
/// Worktree 列表：打开 / 删除。
pub(crate) const WORKTREE_OPEN_PREFIX: &str = "worktree-open-";
pub(crate) const WORKTREE_REMOVE_PREFIX: &str = "worktree-remove-";
/// 工具调用详情里的「在代码页打开」按钮（`msg-tool-open-<stem>--<index>`）。
pub(crate) const MSG_TOOL_OPEN_PREFIX: &str = "msg-tool-open-";
/// 模态：拒绝。
pub(crate) const APPROVAL_REJECT: &str = "approval-reject";

/// 模态：设置。
pub(crate) const MODAL_SETTINGS: &str = "modal-settings";

/// 一个 id 段（自带连字符的段）的最大长度，保证 `前缀 + 段` 不超过 128 字节。
const MAX_SEGMENT_CHARS: usize = 48;

/// 把任意字符串压成一个合法的 id 段：非法字符换成 `-`，超长截断。
///
/// 宿主只接受 `[A-Za-z0-9._:-]`，而会话 / 消息 id 由 ACP 与数据库生成，形态不受
/// 我们控制（可能是 UUID、带冒号的复合键、甚至含中文）。统一在这里压平，别处
/// 不再各自处理。
pub(crate) fn sanitize_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SEGMENT_CHARS));
    for ch in raw.chars() {
        if out.chars().count() >= MAX_SEGMENT_CHARS {
            break;
        }
        let keep = ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':');
        out.push(if keep { ch } else { '-' });
    }
    if out.is_empty() {
        "x".to_string()
    } else {
        out
    }
}

/// 在 `used` 里登记一个唯一 id；冲突时追加 `-2`、`-3`……
///
/// 同名冲突只可能来自「两个原始 id 被压成同一段」（如 `a:b` 与 `a-b`），概率极低，
/// 但一旦发生，重复 id 会让宿主直接拒绝整棵树，所以必须挡住。
pub(crate) fn unique_id(
    prefix: &str,
    raw: &str,
    used: &mut std::collections::BTreeSet<String>,
) -> String {
    let base = format!("{prefix}{}", sanitize_segment(raw));
    if used.insert(base.clone()) {
        return base;
    }
    let mut index = 2u32;
    loop {
        let candidate = format!("{base}-{index}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

// ── 宿主 v2 协议：快捷键 / 右键菜单 / 剪贴板 ──────────────────────────────

/// 快捷键：清空当前终端（`cmd+shift+k`；`cmd+k` 留给宿主命令面板）。
pub(crate) const SHORTCUT_TERMINAL_CLEAR: &str = "shortcut-terminal-clear";
/// 快捷键：新建会话（`cmd+n`）。
pub(crate) const SHORTCUT_NEW_SESSION: &str = "shortcut-new-session";
/// 快捷键：重置布局（`cmd+shift+r`）。
pub(crate) const SHORTCUT_RESET_LAYOUT: &str = "shortcut-reset-layout";
/// 右键菜单项：复制路径。
pub(crate) const CONTEXT_COPY_PATH: &str = "context-copy-path";
pub(crate) const CONTEXT_NEW_FILE: &str = "context-new-file";
pub(crate) const CONTEXT_NEW_DIR: &str = "context-new-dir";
pub(crate) const CONTEXT_RENAME: &str = "context-rename";
pub(crate) const CONTEXT_MOVE: &str = "context-move";
pub(crate) const CONTEXT_DELETE: &str = "context-delete";
pub(crate) const CONTEXT_REVEAL: &str = "context-reveal";
pub(crate) const MODAL_FILE_OP: &str = "modal-file-op";
pub(crate) const FILE_OP_PATH: &str = "file-op-path";
pub(crate) const FILE_OP_TARGET: &str = "file-op-target";
pub(crate) const FILE_OP_OK: &str = "file-op-ok";
pub(crate) const FILE_OP_CANCEL: &str = "file-op-cancel";
/// Office 预览：内嵌图片节点。
pub(crate) const OFFICE_IMAGE: &str = "office-image";
/// 浏览器截图：内嵌预览节点。
pub(crate) const BROWSER_SHOT_IMAGE: &str = "browser-shot-image";
/// 侧栏：用宿主原生选择器挑选工作区目录。
pub(crate) const SIDEBAR_PICK_WORKSPACE: &str = "sidebar-pick-workspace";
/// 预览页：用宿主原生选择器挑文件。
pub(crate) const OFFICE_PICK: &str = "office-pick";
/// 预览页：打开「新建 Office 文档」模态。
pub(crate) const OFFICE_NEW: &str = "office-new";
/// 新建模态：容器。
pub(crate) const MODAL_OFFICE_NEW: &str = "modal-office-new";
/// 新建模态：保存路径。
pub(crate) const OFFICE_NEW_PATH: &str = "office-new-path";
/// 新建模态：文档类型（docx / xlsx / pptx）。
pub(crate) const OFFICE_NEW_KIND: &str = "office-new-kind";
/// 新建模态：标题。
pub(crate) const OFFICE_NEW_TITLE: &str = "office-new-title";
/// 新建模态：正文（段落 / CSV / 幻灯片）。
pub(crate) const OFFICE_NEW_BODY: &str = "office-new-body";
/// 新建模态：创建按钮。
pub(crate) const OFFICE_NEW_CREATE: &str = "office-new-create";
/// 新建模态：取消按钮。
pub(crate) const OFFICE_NEW_CANCEL: &str = "office-new-cancel";
/// 预览页：编辑区容器。
pub(crate) const OFFICE_EDITOR: &str = "office-editor";
/// 预览页：编辑模式（追加 / 替换 / 写单元格 / 改页）。
pub(crate) const OFFICE_EDIT_MODE: &str = "office-edit-mode";
/// 预览页：编辑正文。
pub(crate) const OFFICE_EDIT_BODY: &str = "office-edit-body";
/// 预览页：应用编辑。
pub(crate) const OFFICE_EDIT_APPLY: &str = "office-edit-apply";
/// 新建工作区模态：用宿主原生选择器挑根目录。
pub(crate) const WORKSPACE_PICK: &str = "workspace-pick";

/// 按任务 id 生成 id（`prefix` 自带结尾连字符）。
///
/// 委托卡按 **task_id** 而不是列表下标寻址：委托列表会随新任务插入而整体
/// 前移，用下标会让「点了 A 的取消，取消了 B」。
pub(crate) fn task_scoped(prefix: &str, task_id: &str) -> String {
    format!("{prefix}{}", sanitize_segment(task_id))
}

/// 按序号生成 id（`prefix` 自带结尾连字符）。
pub(crate) fn indexed(prefix: &str, index: usize) -> String {
    format!("{prefix}{index}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn segments_are_flattened_into_the_host_charset() {
        assert_eq!(sanitize_segment("abc-123_x.y:z"), "abc-123_x.y:z");
        // 中 / 文 / 空格 各压成一个 `-`，`id` 原样保留。
        assert_eq!(sanitize_segment("中文 id"), "---id");
        assert_eq!(sanitize_segment(""), "x");
    }

    #[test]
    fn overlong_segments_are_cut_to_the_budget() {
        let raw = "a".repeat(200);
        let segment = sanitize_segment(&raw);
        assert_eq!(segment.chars().count(), MAX_SEGMENT_CHARS);
    }

    #[test]
    fn collisions_get_a_numeric_suffix() {
        // `/` 与 `?` 都会被压成 `-`，于是两个不同的原始 id 撞到同一个段。
        let mut used = BTreeSet::new();
        let first = unique_id("msg-", "a/b", &mut used);
        let second = unique_id("msg-", "a?b", &mut used);
        assert_eq!(first, "msg-a-b");
        assert_eq!(second, "msg-a-b-2");
        assert_ne!(first, second);
    }
}
