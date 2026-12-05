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
/// 主区：中间区域的通知条。
pub(crate) const CENTER_NOTICES: &str = "center-notices";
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
/// 主区：发送按钮。
pub(crate) const COMPOSER_SEND: &str = "composer-send";
/// 主区：Steer 按钮。
pub(crate) const COMPOSER_STEER: &str = "composer-steer";
/// 主区：中止按钮。
pub(crate) const COMPOSER_CANCEL: &str = "composer-cancel";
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

/// 底部终端：区域容器（整块可替换）。
pub(crate) const TERMINAL_REGION: &str = "terminal-region";
/// 底部终端：标签页。
pub(crate) const TERMINAL_TABS: &str = "terminal-tabs";
/// 底部终端：新建。
pub(crate) const TERMINAL_NEW: &str = "terminal-new";
/// 底部终端：关闭当前。
pub(crate) const TERMINAL_CLOSE: &str = "terminal-close";
/// 底部终端：终端槽。
pub(crate) const TERMINAL_VIEW: &str = "terminal-view";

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
/// 看板页：清理待办 worktree 前缀。
pub(crate) const BOARD_TODO_CLEAN_PREFIX: &str = "board-todo-clean-";

/// 统计页：主体容器。
pub(crate) const TOKENS_BODY: &str = "tokens-body";
/// 统计页：趋势图。
pub(crate) const TOKENS_TREND: &str = "tokens-trend";
/// 统计页：热力图。
pub(crate) const TOKENS_HEATMAP: &str = "tokens-heatmap";

/// 设置：标签页。
pub(crate) const SETTINGS_TABS: &str = "settings-tabs";
/// 设置：字段前缀。
pub(crate) const SETTINGS_FIELD_PREFIX: &str = "settings-field-";
/// 设置：保存。
pub(crate) const SETTINGS_SAVE: &str = "settings-save";
/// 设置：还原。
pub(crate) const SETTINGS_RESET: &str = "settings-reset";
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
/// 设置：本地服务开关。
pub(crate) const SYNC_LOCAL_SERVER: &str = "sync-local-server";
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
