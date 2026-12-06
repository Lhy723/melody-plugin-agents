//! 数据库行 → `agents-ui` 视图模型。
//!
//! UI 只读 VM（见 `agents-ui::model` 的模块文档）：时间要格式化、状态要归一、
//! 路径要拼好，全部在 daemon 这一侧做完。这里的所有函数都是纯函数（除了
//! `format_time` 读一次本地时区），可以在没有数据库的情况下单测。

use agents_acp::{
    AgentPreset, ToolCall, ToolCallContent, ToolCallStatus as AcpToolStatus, ToolKind,
};
use agents_db::{
    Automation, CustomAgent, McpServer, Message, MessageRole, SearchHit, Session, SessionStatus,
    Skill, Todo, TodoStatus, Workspace,
};
use agents_ui::{
    AutomationVm, CustomAgentVm, McpServerVm, MessageRole as UiRole, MessageVm, SearchHitVm,
    SessionStatus as UiSessionStatus, SessionVm, SkillVm, TodoStatus as UiTodoStatus, TodoVm,
    ToolCallStatus as UiToolStatus, ToolCallVm, WorkspaceVm,
};

use crate::bus::AgentStatus;

/// 工作区行 → VM。
///
/// 三个「界面形态」字段（两个分栏比例 + 打开中的标签）原样带出去：UI 收到
/// `Workspaces` 时据此恢复版式。数据库里 `None` 的比例序列化成 0.0，UI 把
/// 0.0 解释为「没保存过」，不会把分栏压成一条线。
pub fn workspace_vm(row: &Workspace) -> WorkspaceVm {
    WorkspaceVm {
        id: row.id.clone(),
        name: row.name.clone(),
        root_path: row.root_path.clone(),
        default_agent: row.default_agent.clone().unwrap_or_default(),
        split_ratio: row.split_ratio.unwrap_or(0.0),
        bottom_ratio: row.bottom_ratio.unwrap_or(0.0),
        open_tabs: row.open_tabs(),
    }
}

/// 会话行 → VM。
pub fn session_vm(
    row: &Session,
    agent_label: &str,
    tags: Vec<String>,
    has_worktree: bool,
    history_alive: bool,
) -> SessionVm {
    SessionVm {
        id: row.id.clone(),
        workspace_id: row.workspace_id.clone(),
        agent_id: row.agent_id.clone(),
        agent_label: agent_label.to_string(),
        title: row.title.clone(),
        status: session_status(row.status),
        model: row.model.clone().unwrap_or_default(),
        reasoning: row.reasoning_effort.clone().unwrap_or_default(),
        mode: row.mode.clone().unwrap_or_default(),
        tags,
        time_label: format_time(row.updated_at),
        parent_id: row.parent_session_id.clone(),
        has_worktree,
        imported: row.external_path.is_some(),
        history_alive,
        resumable: row.acp_session_id.is_some(),
    }
}

/// 会话状态归一（唯一真源是 [`crate::status`]）。
pub fn session_status(status: SessionStatus) -> UiSessionStatus {
    crate::status::session_db_to_ui(status)
}

/// 消息行 → VM。
pub fn message_vm(row: &Message, author: &str) -> MessageVm {
    MessageVm {
        id: row.id.clone(),
        role: message_role(row.role),
        author: author.to_string(),
        time_label: format_time(row.created_at),
        content: row.content_md.clone(),
        thinking: row.thinking_md.clone().unwrap_or_default(),
        tool_calls: parse_tool_calls(row.tool_calls_json.as_deref()),
        inline_diff: first_inline_diff(row.inline_diffs_json.as_deref()),
        input_tokens: row.input_tokens.max(0) as u64,
        output_tokens: row.output_tokens.max(0) as u64,
        // 消息内的动态 UI 由上游 Agent 生成并落库；daemon 只做透传。白名单解析
        // 与降级在 `agents-ui::ui_render` 里，绝不在这里执行任何东西。
        ui_render: row.ui_render_json.clone(),
    }
}

/// 消息角色归一。
pub fn message_role(role: MessageRole) -> UiRole {
    match role {
        MessageRole::User => UiRole::User,
        MessageRole::Assistant => UiRole::Assistant,
        MessageRole::System => UiRole::System,
        MessageRole::Tool => UiRole::Tool,
    }
}

/// 待办行 → VM。
///
/// `can_merge` 是**门禁**而不是展示：只有 `review` 状态才允许一键合进主分支。
/// 这个判定必须与 `merge_todo` 的服务器侧检查一致（两边都写，是为了防止
/// 过期事件绕过 UI 的禁用态）。
///
/// `diff_summary` 需要读 worktree 的 git 状态，属于 I/O，在 `reload_todos`
/// 里补；这里给空串。
pub fn todo_vm(row: &Todo) -> TodoVm {
    TodoVm {
        id: row.id.clone(),
        title: row.title.clone(),
        status: todo_status(row.status),
        agent_id: row.agent_id.clone().unwrap_or_default(),
        priority: u8::try_from(row.priority.clamp(0, 2)).unwrap_or(1),
        worktree_path: row.worktree_path.clone().unwrap_or_default(),
        diff_summary: String::new(),
        can_merge: matches!(row.status, TodoStatus::Review),
        paused: matches!(row.status, TodoStatus::Paused),
    }
}

/// 待办状态映射。
///
/// UI 仍是六态：UI 的 `TodoStatus::Queued` + `TodoVm::paused = true` 表示暂停，
/// 所以数据库的 `Paused` 落到 UI 侧是「排队 + 暂停标记」，而不是新增一个变体。
/// 这条映射是唯一需要改的地方；穷尽 match 让任何一边新增状态都变成编译错误。
pub fn todo_status(status: TodoStatus) -> UiTodoStatus {
    match status {
        TodoStatus::Queued | TodoStatus::Paused => UiTodoStatus::Queued,
        TodoStatus::Running => UiTodoStatus::Running,
        TodoStatus::Review => UiTodoStatus::Review,
        TodoStatus::Merged => UiTodoStatus::Merged,
        TodoStatus::Failed => UiTodoStatus::Failed,
        TodoStatus::Cancelled => UiTodoStatus::Cancelled,
    }
}

/// 自动化行 → VM。
///
/// `prompt` 从 `composer_json` 里取（编辑时回填）；`next_run_at` 由调用方用
/// `CronScheduler` 算好后传入（这个函数保持纯函数，不碰时钟）。
pub fn automation_vm(row: &Automation, next_run_at: Option<i64>, running: bool) -> AutomationVm {
    AutomationVm {
        id: row.id.clone(),
        name: row.name.clone(),
        cron: row.cron_expr.clone(),
        enabled: row.enabled,
        last_status: row.last_status.clone().unwrap_or_default(),
        prompt: composer_prompt(row.composer_json.as_deref()),
        next_run_at,
        running,
        catch_up_missed: row.catch_up_missed,
    }
}

/// 一个内置预设 → 设置页的「预设行」。
///
/// `installed` 现场探测（PATH 上有没有启动程序），`version` / `capabilities`
/// 优先读安装缓存：没有缓存时版本留空（探测一次要起子进程，不该在列表刷新里
/// 做），能力摘要直接从预设元数据推导。
pub fn builtin_agent_vm(preset: &AgentPreset, status: Option<&AgentStatus>) -> CustomAgentVm {
    let capabilities = match status {
        Some(status) if !status.capabilities.is_empty() => status.capabilities.clone(),
        _ => preset.capabilities_summary(),
    };
    CustomAgentVm {
        id: preset.id.clone(),
        name: preset.name.clone(),
        command: preset.command.clone(),
        args: preset.args.join(" "),
        env: String::new(),
        builtin: true,
        installed: status
            .map(|status| status.installed)
            .unwrap_or_else(|| preset.is_installed()),
        version: status.and_then(|status| status.version.clone()),
        capabilities,
    }
}

/// 一个数据库里的自定义 Agent → 预设行。
///
/// `preset` 是同一行经过 [`crate::adapters::preset_from_custom_row`] 转出来的
/// 预设（用来判断 `installed` 与能力摘要）；转换失败时为 `None`，此时按
/// 「未安装、无能力」展示，不阻断列表。
pub fn custom_agent_vm(
    row: &CustomAgent,
    preset: Option<&AgentPreset>,
    status: Option<&AgentStatus>,
) -> CustomAgentVm {
    let args: Vec<String> = row
        .args_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let env: std::collections::BTreeMap<String, String> = row
        .env_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let capabilities = match status {
        Some(status) if !status.capabilities.is_empty() => status.capabilities.clone(),
        _ => preset
            .map(AgentPreset::capabilities_summary)
            .unwrap_or_default(),
    };
    CustomAgentVm {
        id: row.id.clone(),
        name: row.name.clone(),
        command: row.command.clone(),
        args: args.join(" "),
        env: env
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n"),
        builtin: false,
        installed: status
            .map(|status| status.installed)
            .or_else(|| preset.map(AgentPreset::is_installed))
            .unwrap_or(false),
        version: status.and_then(|status| status.version.clone()),
        capabilities,
    }
}

/// 从 `composer_json` 里取 prompt（坏 JSON / 缺字段时给 `None`）。
pub fn composer_prompt(composer_json: Option<&str>) -> Option<String> {
    let text = composer_json?;
    let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
    value
        .get("prompt")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

/// 技能行 → VM。
pub fn skill_vm(row: &Skill) -> SkillVm {
    SkillVm {
        id: row.id.clone(),
        name: row.name.clone(),
        agent_id: row.agent_id.clone(),
        enabled: row.enabled,
    }
}

/// MCP Server 行 → VM。
pub fn mcp_vm(row: &McpServer) -> McpServerVm {
    McpServerVm {
        id: row.id.clone(),
        name: row.name.clone(),
        transport: row.transport.clone(),
        enabled: row.enabled,
        // 三种形态都会注入（stdio 走 command/args/env，http/sse 走 url/headers）。
        // 配置缺关键字段时明确标出来 —— 那种行会被注入层跳过。
        note: mcp_note(row),
    }
}

/// MCP 行的一句话补充说明（空串表示「配置完整，可注入」）。
fn mcp_note(row: &McpServer) -> String {
    let transport = row.transport.trim().to_ascii_lowercase();
    match transport.as_str() {
        "stdio" => {
            let has_command = row
                .command
                .as_deref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
            if has_command {
                String::new()
            } else {
                "缺少 command，不会注入".to_string()
            }
        }
        "http" | "sse" => {
            let has_url = row
                .url
                .as_deref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
            if has_url {
                String::new()
            } else {
                "缺少 url，不会注入".to_string()
            }
        }
        other => format!("未知传输方式 `{other}`，不会注入"),
    }
}

/// 检索命中 → VM。
pub fn search_hit_vm(hit: &SearchHit) -> SearchHitVm {
    SearchHitVm {
        session_id: hit.session_id.clone(),
        session_title: hit.title.clone(),
        snippet: hit.snippet.clone(),
    }
}

/// 展开详情里入参/出参预览的上限（字符数）。
pub const TOOL_PREVIEW_CHARS: usize = 4096;

/// ACP 工具调用 → VM。
pub fn tool_call_vm(call: &ToolCall) -> ToolCallVm {
    ToolCallVm {
        id: call.tool_call_id.clone(),
        name: call.title.clone(),
        status: tool_status(&call.status),
        summary: summarize_tool(&call.raw_input, &call.raw_output, &call.title),
        elapsed_label: String::new(),
        input_preview: preview_json(&call.raw_input),
        output_preview: preview_json(&call.raw_output),
        diff_path: diff_path_for(call),
        elapsed_ms: None,
    }
}

/// 工具入参/出参的完整预览：优先结构化缩进 JSON，超长再截断到 4 KiB。
pub fn preview_json(value: &Option<serde_json::Value>) -> Option<String> {
    let value = value.as_ref()?;
    let text = serde_json::to_string_pretty(value)
        .ok()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| value.to_string());
    if text.trim().is_empty() {
        None
    } else {
        Some(truncate_chars(&text, TOOL_PREVIEW_CHARS))
    }
}

/// 文件改动类工具的目标路径。
///
/// ACP 的 `diff` 内容自带路径；编辑/删除/移动类工具退回到 `locations[0]`。
/// 其它工具（读文件、搜索、执行命令）不产生可跳转的「改动文件」。
pub fn diff_path_for(call: &ToolCall) -> Option<String> {
    if let Some(path) = call.content.iter().find_map(|content| match content {
        ToolCallContent::Diff { path, .. } => Some(path.clone()),
        _ => None,
    }) {
        if !path.trim().is_empty() {
            return Some(path);
        }
    }
    if matches!(
        call.kind,
        ToolKind::Edit | ToolKind::Delete | ToolKind::Move
    ) {
        return call
            .locations
            .first()
            .map(|location| location.path.clone())
            .filter(|path| !path.trim().is_empty());
    }
    None
}

/// 审批类型：`command` / `diff` / `plan` / `url` / `other`。
///
/// 由工具种类 + 标题关键词决定，供审批卡按类型渲染图标与结论文案。
pub fn approval_kind(call: Option<&ToolCall>, title: &str, detail: &str) -> String {
    if call
        .map(|call| {
            call.content
                .iter()
                .any(|content| matches!(content, ToolCallContent::Diff { .. }))
        })
        .unwrap_or(false)
    {
        return "diff".to_string();
    }
    let kind = call.map(|call| &call.kind);
    let kind = match kind {
        Some(ToolKind::Execute) => "command",
        Some(ToolKind::Edit | ToolKind::Delete | ToolKind::Move) => "diff",
        Some(ToolKind::Fetch) => "url",
        _ => "other",
    };
    if kind != "other" {
        return kind.to_string();
    }
    let haystack = format!("{title} {detail}").to_lowercase();
    if haystack.contains("plan") || haystack.contains("计划") {
        return "plan".to_string();
    }
    if haystack.contains("http://") || haystack.contains("https://") || haystack.contains("url") {
        return "url".to_string();
    }
    if haystack.contains(" command") || haystack.contains("命令") || haystack.contains("shell") {
        return "command".to_string();
    }
    if haystack.contains("diff") || haystack.contains("patch") || haystack.contains("文件改动")
    {
        return "diff".to_string();
    }
    "other".to_string()
}

/// 毫秒耗时 → 中文展示文案。
pub fn format_elapsed(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} 毫秒")
    } else {
        format!("{:.1} 秒", ms as f64 / 1000.0)
    }
}

/// 工具种类的中文名（审批摘要用）。
pub fn tool_kind_label(kind: &ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "读取",
        ToolKind::Edit => "修改",
        ToolKind::Delete => "删除",
        ToolKind::Move => "移动",
        ToolKind::Search => "搜索",
        ToolKind::Execute => "执行命令",
        ToolKind::Think => "思考",
        ToolKind::Fetch => "抓取网页",
        ToolKind::SwitchMode => "切换模式",
        ToolKind::Other | ToolKind::Unknown(_) => "工具",
    }
}

/// ACP 工具状态归一。
pub fn tool_status(status: &AcpToolStatus) -> UiToolStatus {
    match status {
        AcpToolStatus::Pending | AcpToolStatus::InProgress | AcpToolStatus::Unknown(_) => {
            UiToolStatus::Running
        }
        AcpToolStatus::Completed => UiToolStatus::Success,
        AcpToolStatus::Failed => UiToolStatus::Failed,
    }
}

/// 工具调用的一行摘要：优先展示输入参数，其次输出，最后退回标题。
fn summarize_tool(
    raw_input: &Option<serde_json::Value>,
    raw_output: &Option<serde_json::Value>,
    title: &str,
) -> String {
    if let Some(input) = raw_input {
        let text = compact_json(input);
        if !text.is_empty() {
            return truncate_chars(&text, 160);
        }
    }
    if let Some(output) = raw_output {
        let text = compact_json(output);
        if !text.is_empty() {
            return truncate_chars(&text, 160);
        }
    }
    truncate_chars(title, 160)
}

fn compact_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// 解析 `tool_calls_json`（原样 JSON 数组）为 VM 列表；坏数据按空处理。
pub fn parse_tool_calls(raw: Option<&str>) -> Vec<ToolCallVm> {
    let Some(text) = raw else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| serde_json::from_value::<ToolCallVm>(item.clone()).ok())
        .collect()
}

/// 从 `inline_diffs_json` 里取第一段 diff 文本（界面一次只内联一段）。
fn first_inline_diff(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let items = value.as_array()?;
    let first = items.first()?;
    first.as_str().map(str::to_string).or_else(|| {
        first
            .get("diff")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    })
}

/// 把毫秒时间戳格式化成「今天 HH:MM，否则 MM-DD」。
pub fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(utc) = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms) else {
        return String::new();
    };
    let local = Local.from_utc_datetime(&utc.naive_utc());
    let now = Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m-%d").to_string()
    }
}

/// 把 `YYYY-MM-DD` 转成趋势图的 `MM-DD` 标签。
pub fn day_label(key: &str) -> String {
    let mut parts = key.split('-');
    let _year = parts.next();
    let month = parts.next().unwrap_or_default();
    let day = parts.next().unwrap_or_default();
    if month.is_empty() || day.is_empty() {
        key.to_string()
    } else {
        format!("{month}-{day}")
    }
}

/// 逐条裁剪一条消息，保证单条消息不会撑爆整树预算。
///
/// 三处上限与 UI 的裁剪保持一致：正文 12 KiB、思考 6 KiB、工具卡 6 张。截断
/// 一定带一句中文提示 —— 「内容突然少了一截」比「明确说明被截断」难解释得多。
pub fn trim_message_vm(message: &mut MessageVm) {
    let limit = crate::app::MESSAGE_TOOL_LIMIT;
    let tool_note = if message.tool_calls.len() > limit {
        let hidden = message.tool_calls.len() - limit;
        message.tool_calls.truncate(limit);
        Some(format!("（另有 {hidden} 张工具卡因过长未展示）"))
    } else {
        None
    };
    // 先给工具卡说明留出位置，再裁正文：否则 12 KiB 的截断会把说明一起切掉。
    let reserve = tool_note.as_ref().map(|note| note.len() + 2).unwrap_or(0);
    trim_text_to_bytes(
        &mut message.content,
        crate::app::MESSAGE_CONTENT_LIMIT.saturating_sub(reserve),
        "内容过长，已截断",
    );
    if let Some(note) = tool_note {
        message.content.push_str("\n\n");
        message.content.push_str(&note);
    }
    trim_text_to_bytes(
        &mut message.thinking,
        crate::app::MESSAGE_THINKING_LIMIT,
        "思考过程过长，已截断",
    );
    if let Some(diff) = message.inline_diff.as_mut() {
        trim_text_to_bytes(diff, crate::app::MESSAGE_THINKING_LIMIT, "差异过长，已截断");
    }
}

/// 按 UTF-8 字符边界截断，并追加一句说明。
fn trim_text_to_bytes(text: &mut String, limit: usize, note: &str) {
    if text.len() <= limit {
        return;
    }
    let mut cut = truncate_bytes(text, limit);
    cut.push_str("\n\n…（");
    cut.push_str(note);
    cut.push('）');
    *text = cut;
}

/// 按字符（不是字节）截断，附带省略号。
pub fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// 按**字节**截断到最近的 UTF-8 字符边界。
///
/// 差异文本的预算（60 KiB）是字节预算：宿主 `diff-view` 的 props 上限按
/// 序列化后的字节算，用 `truncate_chars` 会把中文差异截得过短、把 ASCII
/// 差异截得过长。这里保证不切断多字节字符。
pub fn truncate_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_maps_one_to_one() {
        assert_eq!(session_status(SessionStatus::Idle), UiSessionStatus::Idle);
        assert_eq!(
            session_status(SessionStatus::WaitingApproval),
            UiSessionStatus::WaitingApproval
        );
    }

    #[test]
    fn every_todo_status_maps_one_to_one() {
        // db 是七态（多一个 paused），UI 仍是六态：暂停 = 排队 + paused 标记。
        // 这个断言逐项钉住映射，防止某一侧悄悄改名。
        for (db, ui) in [
            (TodoStatus::Queued, UiTodoStatus::Queued),
            (TodoStatus::Paused, UiTodoStatus::Queued),
            (TodoStatus::Running, UiTodoStatus::Running),
            (TodoStatus::Review, UiTodoStatus::Review),
            (TodoStatus::Merged, UiTodoStatus::Merged),
            (TodoStatus::Failed, UiTodoStatus::Failed),
            (TodoStatus::Cancelled, UiTodoStatus::Cancelled),
        ] {
            assert_eq!(todo_status(db), ui, "待办状态映射不一致：{db}");
        }
    }

    #[test]
    fn paused_todo_is_queued_plus_a_flag() {
        let workspace = "w".to_string();
        let mut todo = Todo::new(workspace, "暂停的任务");
        todo.status = TodoStatus::Paused;
        let vm = todo_vm(&todo);
        assert_eq!(vm.status, UiTodoStatus::Queued);
        assert!(vm.paused, "暂停必须落在 paused 标记上");
        assert!(!vm.can_merge);

        todo.status = TodoStatus::Queued;
        let vm = todo_vm(&todo);
        assert!(!vm.paused, "正常排队不能带暂停标记");
    }

    #[test]
    fn custom_agent_vm_uses_install_cache() -> Result<(), Box<dyn std::error::Error>> {
        // `/bin/sh` 在 Windows 上不存在；测试二进制本身两边都在。
        let binary = std::env::current_exe()?.to_string_lossy().to_string();
        let row = CustomAgent::new("本地助手", binary.as_str());
        let preset = crate::adapters::preset_from_custom_row(&row).ok();
        let status = AgentStatus {
            installed: true,
            version: Some("1.2.3".to_string()),
            capabilities: vec!["stdio ACP（子进程 JSON-RPC）".to_string()],
        };
        let vm = custom_agent_vm(&row, preset.as_ref(), Some(&status));
        assert!(!vm.builtin);
        assert!(vm.installed);
        assert_eq!(vm.version.as_deref(), Some("1.2.3"));
        assert_eq!(vm.capabilities.len(), 1);

        let vm = custom_agent_vm(&row, preset.as_ref(), None);
        assert!(
            vm.version.is_none(),
            "没有缓存时版本留空，不在列表刷新里起进程"
        );
        assert!(
            vm.capabilities.iter().any(|item| item.contains("二进制")),
            "能力摘要应来自预设元数据：{:?}",
            vm.capabilities
        );
        assert!(vm.installed, "本机一定存在当前的测试二进制");
        Ok(())
    }

    #[test]
    fn todo_status_json_uses_the_six_state_vocabulary() -> Result<(), serde_json::Error> {
        for text in [
            "queued",
            "running",
            "review",
            "merged",
            "failed",
            "cancelled",
        ] {
            let encoded = format!("{text:?}");
            let decoded: UiTodoStatus = serde_json::from_str(&encoded)?;
            assert_eq!(serde_json::to_string(&decoded)?, encoded);
        }
        Ok(())
    }

    #[test]
    fn tool_status_maps_acp_to_ui() {
        assert_eq!(tool_status(&AcpToolStatus::Pending), UiToolStatus::Running);
        assert_eq!(
            tool_status(&AcpToolStatus::InProgress),
            UiToolStatus::Running
        );
        assert_eq!(
            tool_status(&AcpToolStatus::Completed),
            UiToolStatus::Success
        );
        assert_eq!(tool_status(&AcpToolStatus::Failed), UiToolStatus::Failed);
        assert_eq!(
            tool_status(&AcpToolStatus::Unknown("weird".to_string())),
            UiToolStatus::Running
        );
    }

    fn tool_call(
        kind: ToolKind,
        raw_input: Option<serde_json::Value>,
        content: Vec<ToolCallContent>,
    ) -> ToolCall {
        ToolCall {
            tool_call_id: "call-1".to_string(),
            title: "执行命令".to_string(),
            kind,
            status: AcpToolStatus::InProgress,
            content,
            locations: Vec::new(),
            raw_input,
            raw_output: None,
            raw: serde_json::Value::Null,
        }
    }

    #[test]
    fn tool_vm_keeps_full_input_and_output_previews() {
        let long = "x".repeat(500);
        let call = tool_call(
            ToolKind::Execute,
            Some(serde_json::json!({ "command": long })),
            Vec::new(),
        );
        let vm = tool_call_vm(&call);
        let preview = vm.input_preview.as_deref().unwrap_or_default();
        assert!(preview.len() > 500, "预览不应再被 160 字截断：{preview}");
        assert!(preview.contains(&"x".repeat(500)));
        // 折叠态摘要仍保持短小，避免一条消息撑爆列表。
        assert!(vm.summary.chars().count() <= 200);

        let mut completed = tool_call(ToolKind::Read, None, Vec::new());
        completed.raw_output = Some(serde_json::json!({ "content": "输出正文" }));
        let vm = tool_call_vm(&completed);
        assert!(vm
            .output_preview
            .as_deref()
            .is_some_and(|text| text.contains("输出正文")));
    }

    #[test]
    fn diff_tool_calls_carry_the_target_path() {
        let call = tool_call(
            ToolKind::Edit,
            None,
            vec![ToolCallContent::Diff {
                path: "src/main.rs".to_string(),
                old_text: None,
                new_text: "fn main() {}".to_string(),
            }],
        );
        assert_eq!(
            tool_call_vm(&call).diff_path.as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(approval_kind(Some(&call), "编辑", ""), "diff");

        let command = tool_call(ToolKind::Execute, None, Vec::new());
        assert_eq!(approval_kind(Some(&command), "运行命令", ""), "command");
        assert_eq!(approval_kind(None, "计划确认", ""), "plan");
    }

    #[test]
    fn elapsed_labels_are_human_readable() {
        assert_eq!(format_elapsed(0), "0 毫秒");
        assert_eq!(format_elapsed(999), "999 毫秒");
        assert_eq!(format_elapsed(1500), "1.5 秒");
    }

    #[test]
    fn tool_calls_parse_from_json_array() -> Result<(), Box<dyn std::error::Error>> {
        let raw = serde_json::json!([
            {"id": "t1", "name": "read_file", "status": "success", "summary": "a.rs"}
        ]);
        let calls = parse_tool_calls(Some(&raw.to_string()));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].status, UiToolStatus::Success);
        assert!(parse_tool_calls(Some("not-json")).is_empty());
        Ok(())
    }

    #[test]
    fn day_labels_drop_the_year() {
        assert_eq!(day_label("2026-12-05"), "12-05");
        assert_eq!(day_label("bad"), "bad");
    }

    #[test]
    fn truncation_counts_chars_not_bytes() {
        assert_eq!(truncate_chars("你好世界", 2), "你好…");
        assert_eq!(truncate_chars("ab", 2), "ab");
    }

    #[test]
    fn message_trimming_respects_all_three_limits() {
        let mut message = MessageVm {
            id: "m".to_string(),
            content: "汉".repeat(4 * 1024),
            thinking: "思".repeat(4 * 1024),
            tool_calls: (0..10)
                .map(|index| ToolCallVm {
                    input_preview: None,
                    output_preview: None,
                    diff_path: None,
                    elapsed_ms: None,
                    id: format!("t{index}"),
                    name: "read".to_string(),
                    ..Default::default()
                })
                .collect(),
            inline_diff: Some("+".repeat(20 * 1024)),
            ..Default::default()
        };
        trim_message_vm(&mut message);
        assert!(
            message.content.len() <= crate::app::MESSAGE_CONTENT_LIMIT + 64,
            "正文超限：{}",
            message.content.len()
        );
        assert!(message.content.contains("已截断"), "要带中文提示");
        assert!(
            message.thinking.len() <= crate::app::MESSAGE_THINKING_LIMIT + 64,
            "思考超限：{}",
            message.thinking.len()
        );
        assert_eq!(message.tool_calls.len(), crate::app::MESSAGE_TOOL_LIMIT);
        assert!(message.content.contains("工具卡"), "工具卡截断也要说明");
        let diff = message.inline_diff.unwrap_or_default();
        assert!(diff.len() <= crate::app::MESSAGE_THINKING_LIMIT + 64);
    }

    #[test]
    fn message_vm_passes_the_ui_render_json_through() {
        let mut row = Message::new("s1", MessageRole::Assistant, "看这个");
        row.ui_render_json = Some(r#"{"blocks":[{"type":"card","title":"构建"}]}"#.to_string());
        let vm = message_vm(&row, "Claude");
        assert_eq!(
            vm.ui_render.as_deref(),
            Some(r#"{"blocks":[{"type":"card","title":"构建"}]}"#),
            "daemon 只透传原始 JSON，解析与降级在 UI"
        );

        // 没有动态 UI 的消息保持 None（不能让 UI 看到空串）。
        row.ui_render_json = None;
        assert!(message_vm(&row, "Claude").ui_render.is_none());
    }

    #[test]
    fn message_trimming_leaves_short_messages_alone() {
        let mut message = MessageVm {
            id: "m".to_string(),
            content: "短".to_string(),
            thinking: "想法".to_string(),
            ..Default::default()
        };
        trim_message_vm(&mut message);
        assert_eq!(message.content, "短");
        assert_eq!(message.thinking, "想法");
    }

    #[test]
    fn byte_truncation_stops_on_a_char_boundary() {
        let text = "汉".repeat(100);
        let cut = truncate_bytes(&text, 10);
        assert!(cut.len() <= 10);
        assert_eq!(cut, "汉汉汉");
        assert_eq!(truncate_bytes("abc", 10), "abc");
    }
}
