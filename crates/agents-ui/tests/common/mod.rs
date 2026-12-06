//! 集成测试共用的夹具与树遍历工具。
//!
//! 每个 `tests/*.rs` 都是独立 crate，会各自 `mod common;` 一次：某个夹具文件在
//! 这个 crate 里没被用到不代表在别的 crate 里也没用，所以统一允许未使用。
#![allow(dead_code)]
//!
//! 测试同样遵守仓库红线：零 `unwrap` / `expect`。所有「取出来」都走 [`must`]，
//! 失败时打印上下文而不是靠一个 `None` 崩在无关行上。

use std::fmt::Debug;

use agents_ui::{
    AgentsView, AutomationVm, BoardCardVm, BrowserAuditVm, BrowserTabVm, CheckVm, DayUsageVm,
    DelegationVm, DiffVm, FileNodeVm, IssueVm, MessageVm, ModelUsageVm, OpenFileVm,
    PermissionOptionVm, PermissionVm, PullVm, RepoConnectionVm, SessionStatus, SessionVm,
    SettingKind, SettingSpec, SettingValue, SettingsValues, TodoStatus, TodoVm, TokenDetailVm,
    TokenFilterVm, TokenPageVm, TokenSummaryVm, ToolCallStatus, ToolCallVm, UsageToday, ViewNode,
    ViewSelectOption, ViewUpdate, WorkspaceVm, TOKEN_PAGE_SIZE,
};

/// 取 `Ok`，否则带上下文 panic。
pub fn must<T, E: Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("期望成功，实际失败：{error:?}"),
    }
}

/// 取 `Some`。
pub fn some<T>(value: Option<T>, what: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("期望存在：{what}"),
    }
}

/// 设置声明：覆盖 Bool / Number / Text / Select 四种形态。
pub fn schema() -> Vec<SettingSpec> {
    vec![
        SettingSpec::new("general.auto_start", "开机自动启动", SettingKind::Bool),
        SettingSpec::new(
            "general.concurrency",
            "并行会话上限",
            SettingKind::Number {
                min: 1.0,
                max: 16.0,
                step: 1.0,
            },
        ),
        SettingSpec::new("general.model", "默认模型", SettingKind::Text),
        SettingSpec::new(
            "general.mode",
            "默认模式",
            SettingKind::Select {
                options: vec![
                    ViewSelectOption {
                        value: "agent".to_string(),
                        label: "执行".to_string(),
                    },
                    ViewSelectOption {
                        value: "plan".to_string(),
                        label: "规划".to_string(),
                    },
                ],
            },
        ),
    ]
}

/// 落盘设置。
pub fn settings() -> SettingsValues {
    let mut values = SettingsValues::new();
    values.insert("general.auto_start", SettingValue::Bool(true));
    values.insert("general.concurrency", SettingValue::Number(4.0));
    values.insert(
        "general.model",
        SettingValue::Text("claude-sonnet".to_string()),
    );
    values.insert("general.mode", SettingValue::Text("plan".to_string()));
    values
}

/// 两个工作区。
pub fn workspaces() -> Vec<WorkspaceVm> {
    vec![
        WorkspaceVm {
            id: "w1".to_string(),
            name: "melody-alpha".to_string(),
            root_path: "/Users/dev/melody-alpha".to_string(),
            default_agent: "claude-code".to_string(),
            // 老数据没有版式列：0.0 / 空列表表示「没保存过」，恢复逻辑会跳过。
            split_ratio: 0.0,
            bottom_ratio: 0.0,
            open_tabs: Vec::new(),
        },
        WorkspaceVm {
            id: "w2".to_string(),
            name: "melody-agents".to_string(),
            root_path: "/Users/dev/melody-agents".to_string(),
            default_agent: "codex".to_string(),
            split_ratio: 0.0,
            bottom_ratio: 0.0,
            open_tabs: Vec::new(),
        },
    ]
}

/// 两个会话：一个在跑，一个空闲。
pub fn sessions() -> Vec<SessionVm> {
    vec![
        SessionVm {
            id: "s1".to_string(),
            workspace_id: "w1".to_string(),
            agent_id: "claude-code".to_string(),
            agent_label: "Claude Code".to_string(),
            title: "修复登录超时".to_string(),
            status: SessionStatus::Running,
            model: "claude-sonnet".to_string(),
            reasoning: "high".to_string(),
            mode: "agent".to_string(),
            tags: vec!["前端".to_string(), "紧急".to_string()],
            time_label: "11:20".to_string(),
            parent_id: None,
            has_worktree: false,
            imported: false,
            history_alive: false,
            resumable: false,
        },
        SessionVm {
            id: "s2".to_string(),
            workspace_id: "w1".to_string(),
            agent_id: "codex".to_string(),
            agent_label: "Codex CLI".to_string(),
            title: "补充单元测试".to_string(),
            status: SessionStatus::Idle,
            model: "default".to_string(),
            reasoning: "medium".to_string(),
            mode: "plan".to_string(),
            tags: vec!["重构".to_string()],
            time_label: "10:02".to_string(),
            parent_id: None,
            has_worktree: false,
            imported: false,
            history_alive: false,
            resumable: false,
        },
    ]
}

/// 一条带工具调用、思考与内联差异的助手消息。
pub fn assistant_message(id: &str) -> MessageVm {
    MessageVm {
        id: id.to_string(),
        role: agents_ui::MessageRole::Assistant,
        author: "Claude Code".to_string(),
        time_label: "11:21".to_string(),
        content: "已经定位到问题：`session.rs` 里的超时时间写成了毫秒。".to_string(),
        thinking: "先看堆栈，再看配置。".to_string(),
        tool_calls: vec![
            ToolCallVm {
                input_preview: None,
                output_preview: None,
                diff_path: None,
                elapsed_ms: None,
                id: "t1".to_string(),
                name: "read_file".to_string(),
                status: ToolCallStatus::Success,
                summary: "读取 crates/app/src/session.rs（120 行）".to_string(),
                elapsed_label: "12 毫秒".to_string(),
            },
            ToolCallVm {
                input_preview: None,
                output_preview: None,
                diff_path: None,
                elapsed_ms: None,
                id: "t2".to_string(),
                name: "apply_patch".to_string(),
                status: ToolCallStatus::Running,
                summary: "把 30_000 改成 30_000ms → 30".to_string(),
                elapsed_label: "—".to_string(),
            },
        ],
        inline_diff: Some(
            "--- a/session.rs\n+++ b/session.rs\n@@ -1 +1 @@\n-timeout = 30\n+timeout = 30_000\n"
                .to_string(),
        ),
        input_tokens: 1200,
        output_tokens: 340,
        ui_render: None,
    }
}

/// 一条用户消息。
pub fn user_message(id: &str) -> MessageVm {
    MessageVm {
        id: id.to_string(),
        role: agents_ui::MessageRole::User,
        author: "我".to_string(),
        time_label: "11:20".to_string(),
        content: "登录页 30 秒后必超时，帮我看下。".to_string(),
        ..MessageVm::default()
    }
}

/// 终端面板。
pub fn terminal(kind: &str, index: u32) -> agents_ui::TerminalPaneVm {
    agents_ui::TerminalPaneVm {
        pane_id: format!("term-{index}"),
        title: kind.to_string(),
        cols: 120,
        rows: 32,
    }
}

/// 文件树。
pub fn file_tree() -> Vec<FileNodeVm> {
    vec![FileNodeVm {
        path: "/repo".to_string(),
        label: "repo".to_string(),
        is_dir: true,
        expanded: true,
        children: vec![
            FileNodeVm {
                path: "/repo/src".to_string(),
                label: "src".to_string(),
                is_dir: true,
                expanded: true,
                children: vec![FileNodeVm {
                    path: "/repo/src/main.rs".to_string(),
                    label: "main.rs".to_string(),
                    is_dir: false,
                    expanded: false,
                    children: Vec::new(),
                }],
            },
            FileNodeVm {
                path: "/repo/README.md".to_string(),
                label: "README.md".to_string(),
                is_dir: false,
                expanded: false,
                children: Vec::new(),
            },
        ],
    }]
}

/// 差异快照。
pub fn diff() -> DiffVm {
    DiffVm {
        path: "/repo/src/main.rs".to_string(),
        diff: "@@ -1,3 +1,3 @@\n-fn main() {}\n+fn main() { println!(\"hi\"); }\n".to_string(),
        hunk_count: 1,
    }
}

/// 议题。
pub fn issues() -> Vec<IssueVm> {
    vec![
        IssueVm {
            number: 7,
            title: "登录页白屏".to_string(),
            state: "open".to_string(),
            assignee: "lhy".to_string(),
            labels: vec!["缺陷".to_string()],
        },
        IssueVm {
            number: 8,
            title: "补充集成测试".to_string(),
            state: "closed".to_string(),
            assignee: "alma".to_string(),
            labels: vec!["测试".to_string(), "缺陷".to_string()],
        },
    ]
}

/// 拉取请求。
pub fn pulls() -> Vec<PullVm> {
    vec![PullVm {
        number: 42,
        title: "修复登录超时".to_string(),
        state: "open".to_string(),
        branch: "fix/login-timeout".to_string(),
        url: "https://example.com/pr/42".to_string(),
        mergeable: true,
    }]
}

/// CI 检查。
pub fn checks() -> Vec<CheckVm> {
    vec![
        CheckVm {
            name: "格式与测试".to_string(),
            conclusion: "success".to_string(),
        },
        CheckVm {
            name: "打包".to_string(),
            conclusion: "failure".to_string(),
        },
    ]
}

/// 待办：一条已进入审查、允许合并的（最能跑通「合并」路径）。
pub fn todos() -> Vec<TodoVm> {
    vec![TodoVm {
        priority: 1,

        id: "todo-1".to_string(),
        title: "补齐会话解析器".to_string(),
        status: TodoStatus::Review,
        agent_id: "claude-code".to_string(),
        worktree_path: "/tmp/wt/todo-1".to_string(),
        diff_summary: "2 个文件 +48 −6".to_string(),
        can_merge: true,
        paused: false,
    }]
}

/// 看板卡片。
pub fn board() -> Vec<BoardCardVm> {
    vec![BoardCardVm {
        session_id: "s1".to_string(),
        title: "修复登录超时".to_string(),
        agent_label: "Claude Code".to_string(),
        status: SessionStatus::Running,
        progress: 0.42,
        elapsed_label: "2 分 10 秒".to_string(),
        current_tool: "apply_patch".to_string(),
        tokens: 15_200,
        recent: "正在改写 crates/app/src/session.rs".to_string(),
    }]
}

/// Token 统计。
pub fn tokens() -> TokenSummaryVm {
    let days: Vec<DayUsageVm> = (0..30)
        .map(|index| DayUsageVm {
            date_label: format!("12-{:02}", index + 1),
            input_tokens: 1_000 + index as u64 * 120,
            output_tokens: 400 + index as u64 * 30,
            cache_tokens: 800,
            cost_usd: 0.12,
        })
        .collect();
    TokenSummaryVm {
        days,
        models: vec![ModelUsageVm {
            model: "claude-sonnet".to_string(),
            input_tokens: 32_000,
            output_tokens: 9_000,
            cache_tokens: 7_000,
            cost_usd: 1.23,
        }],
        total_input: 32_000,
        total_output: 9_000,
        total_cache: 7_000,
        total_cost_usd: 1.23,
        note: String::new(),
        details: (0..3)
            .map(|index| TokenDetailVm {
                date_label: format!("12-{:02}", index + 1),
                agent: "claude-code".to_string(),
                model: "claude-sonnet".to_string(),
                input_tokens: 1_000 + index as u64 * 120,
                output_tokens: 400,
                cache_tokens: 800,
                cost_usd: 0.12,
            })
            .collect(),
        page: TokenPageVm {
            page: 1,
            page_size: TOKEN_PAGE_SIZE,
            total_rows: 3,
            total_pages: 1,
        },
        filter: TokenFilterVm {
            workspaces: vec![ViewSelectOption {
                value: "w1".to_string(),
                label: "示例工作区".to_string(),
            }],
            agents: vec![ViewSelectOption {
                value: "claude-code".to_string(),
                label: "claude-code".to_string(),
            }],
            models: vec![ViewSelectOption {
                value: "claude-sonnet".to_string(),
                label: "claude-sonnet".to_string(),
            }],
            workspace_id: String::new(),
            agent_id: String::new(),
            model: String::new(),
            range: "30d".to_string(),
        },
    }
}

/// 两条自动化（一条成功、一条失败）。
pub fn automations() -> Vec<AutomationVm> {
    vec![
        AutomationVm {
            id: "auto-1".to_string(),
            name: "每日回归".to_string(),
            cron: "0 9 * * 1-5".to_string(),
            enabled: true,
            last_status: "success".to_string(),
            prompt: Some("跑完整回归并汇总失败用例".to_string()),
            // 2025-12-08 01:00 UTC。
            next_run_at: Some(1_765_155_600),
            running: false,
            catch_up_missed: true,
        },
        AutomationVm {
            id: "auto-2".to_string(),
            name: "夜间构建".to_string(),
            cron: "0 2 * * *".to_string(),
            enabled: false,
            last_status: "failure".to_string(),
            prompt: None,
            next_run_at: None,
            running: false,
            catch_up_missed: false,
        },
    ]
}

/// 一个已连接的仓库。
pub fn repo_connections() -> Vec<RepoConnectionVm> {
    vec![RepoConnectionVm {
        id: "conn-1".to_string(),
        provider: "github".to_string(),
        base_url: "https://github.com".to_string(),
        owner: "Lhy723".to_string(),
        repo: "melody-alpha".to_string(),
        status: "ok".to_string(),
    }]
}

/// 一个运行中的委托。
pub fn delegations() -> Vec<DelegationVm> {
    vec![DelegationVm {
        session_id: None,

        task_id: "task-1".to_string(),
        agent: "Codex CLI".to_string(),
        prompt: "补齐会话解析器的单元测试".to_string(),
        percent: 40,
        message: "正在读取 src/session.rs".to_string(),
        status: "running".to_string(),
        depth: 1,
        queue_position: None,
        parent_session_id: None,
    }]
}

/// 两个浏览器标签页。
pub fn browser_tabs() -> Vec<BrowserTabVm> {
    vec![
        BrowserTabVm {
            id: "tab-1".to_string(),
            title: "Melody".to_string(),
            url: "https://example.com/melody".to_string(),
            active: true,
        },
        BrowserTabVm {
            id: "tab-2".to_string(),
            title: "文档".to_string(),
            url: "https://example.com/docs".to_string(),
            active: false,
        },
    ]
}

/// 两条浏览器审计日志（结果词故意用英文，验证渲染时会翻成中文）。
pub fn browser_audit() -> Vec<BrowserAuditVm> {
    vec![
        BrowserAuditVm {
            at: "12:01".to_string(),
            action: "打开链接".to_string(),
            result: "ok".to_string(),
        },
        BrowserAuditVm {
            at: "12:02".to_string(),
            action: "点击按钮".to_string(),
            result: "failure".to_string(),
        },
    ]
}

/// 权限请求。
pub fn permission() -> PermissionVm {
    PermissionVm {
        session_id: "s1".to_string(),
        kind: "command".to_string(),
        summary: "执行 cargo test".to_string(),
        queued_count: 1,
        request_id: "req-1".to_string(),
        title: "执行命令".to_string(),
        detail: "cargo test --workspace".to_string(),
        options: vec![
            PermissionOptionVm {
                id: "allow-once".to_string(),
                label: "允许一次".to_string(),
                scope: Some("本次".to_string()),
            },
            PermissionOptionVm {
                id: "allow-always".to_string(),
                label: "总是允许".to_string(),
                scope: Some("本会话".to_string()),
            },
        ],
    }
}

/// 完整夹具：两个工作区、两个会话、消息、终端、文件、差异、仓库、看板、统计。
pub fn fixture() -> AgentsView {
    let mut view = AgentsView::new(settings(), schema());
    view.apply(ViewUpdate::Workspaces {
        workspaces: workspaces(),
    });
    view.apply(ViewUpdate::Sessions {
        sessions: sessions(),
    });
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![user_message("m1"), assistant_message("m2")],
    });
    view.apply(ViewUpdate::Messages {
        session_id: "s2".to_string(),
        messages: vec![user_message("m3")],
    });
    view.apply(ViewUpdate::TerminalOpened {
        pane: terminal("zsh 1", 1),
    });
    view.apply(ViewUpdate::FileTree { nodes: file_tree() });
    view.apply(ViewUpdate::FileContent {
        file: OpenFileVm {
            path: "/repo/src/main.rs".to_string(),
            language: "rust".to_string(),
            content: "fn main() {}\n".to_string(),
            dirty: false,
            editable: true,
            notice: String::new(),
            truncated: false,
        },
    });
    view.apply(ViewUpdate::DiffUpdated { diff: diff() });
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    view.apply(ViewUpdate::RepoIssues {
        connection_id: "conn-1".to_string(),
        issues: issues(),
    });
    view.apply(ViewUpdate::RepoPulls {
        connection_id: "conn-1".to_string(),
        pulls: pulls(),
    });
    view.apply(ViewUpdate::ChecksUpdated {
        connection_id: "conn-1".to_string(),
        checks: checks(),
    });
    view.apply(ViewUpdate::Todos { todos: todos() });
    view.apply(ViewUpdate::BoardSnapshot { cards: board() });
    view.apply(ViewUpdate::TokenSummary { summary: tokens() });
    view.apply(ViewUpdate::UsageUpdated {
        today: UsageToday {
            input_tokens: 12_000,
            output_tokens: 4_000,
            cache_tokens: 3_000,
        },
    });
    let _ = view.take_full_render();
    view
}

// ───────────────────────── 树遍历 ─────────────────────────

/// 深度优先收集所有**节点级** id（不含 Tab / Tree 节点 / List 项等局部 id）。
pub fn node_ids(node: &ViewNode, out: &mut Vec<String>) {
    match node {
        ViewNode::VStack { children, .. }
        | ViewNode::HStack { children, .. }
        | ViewNode::Grid { children, .. } => {
            for child in children {
                node_ids(child, out);
            }
        }
        ViewNode::VirtualList { id, children, .. } => {
            out.push(id.clone());
            for child in children {
                node_ids(child, out);
            }
        }
        ViewNode::Box { id, child, .. } => {
            if let Some(id) = id {
                out.push(id.clone());
            }
            node_ids(child, out);
        }
        ViewNode::Split {
            id, first, second, ..
        } => {
            if let Some(id) = id {
                out.push(id.clone());
            }
            node_ids(first, out);
            node_ids(second, out);
        }
        ViewNode::Scroll { child, .. } | ViewNode::Card { child, .. } => node_ids(child, out),
        ViewNode::Transition { child, .. } => node_ids(child, out),
        ViewNode::Page {
            sidebar, content, ..
        } => {
            if let Some(sidebar) = sidebar {
                node_ids(sidebar, out);
            }
            node_ids(content, out);
        }
        ViewNode::Modal { id, child, .. } => {
            out.push(id.clone());
            node_ids(child, out);
        }
        ViewNode::Accordion { id, items } => {
            out.push(id.clone());
            for item in items {
                node_ids(&item.content, out);
            }
        }
        ViewNode::Presence { id, child, .. } => {
            out.push(id.clone());
            node_ids(child, out);
        }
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
        | ViewNode::Canvas { id, .. } => out.push(id.clone()),
        ViewNode::Spacer
        | ViewNode::Divider
        | ViewNode::Text { .. }
        | ViewNode::Image { .. }
        | ViewNode::Badge { .. }
        | ViewNode::Icon { .. }
        | ViewNode::Progress { .. }
        | ViewNode::Empty { .. }
        | ViewNode::Alert { .. }
        | ViewNode::Avatar { .. }
        | ViewNode::Skeleton { .. }
        | ViewNode::Table { .. } => {}
    }
}

/// 前序遍历每个节点（含容器本身）。
pub fn walk_all<F: FnMut(&ViewNode)>(node: &ViewNode, visit: &mut F) {
    visit(node);
    match node {
        ViewNode::VStack { children, .. }
        | ViewNode::HStack { children, .. }
        | ViewNode::Grid { children, .. }
        | ViewNode::VirtualList { children, .. } => {
            for child in children {
                walk_all(child, visit);
            }
        }
        ViewNode::Box { child, .. }
        | ViewNode::Scroll { child, .. }
        | ViewNode::Card { child, .. }
        | ViewNode::Transition { child, .. }
        | ViewNode::Presence { child, .. } => walk_all(child, visit),
        ViewNode::Split { first, second, .. } => {
            walk_all(first, visit);
            walk_all(second, visit);
        }
        ViewNode::Page {
            sidebar, content, ..
        } => {
            if let Some(sidebar) = sidebar {
                walk_all(sidebar, visit);
            }
            walk_all(content, visit);
        }
        ViewNode::Modal { child, .. } => walk_all(child, visit),
        ViewNode::Accordion { items, .. } => {
            for item in items {
                walk_all(&item.content, visit);
            }
        }
        _ => {}
    }
}

/// 按 id 查找节点。
pub fn find<'a>(node: &'a ViewNode, id: &str) -> Option<&'a ViewNode> {
    if node_id_of(node).map(|value| value == id).unwrap_or(false) {
        return Some(node);
    }
    match node {
        ViewNode::VStack { children, .. }
        | ViewNode::HStack { children, .. }
        | ViewNode::Grid { children, .. }
        | ViewNode::VirtualList { children, .. } => {
            for child in children {
                if let Some(found) = find(child, id) {
                    return Some(found);
                }
            }
        }
        ViewNode::Box { child, .. } => return find(child, id),
        ViewNode::Split { first, second, .. } => {
            return find(first, id).or_else(|| find(second, id));
        }
        ViewNode::Scroll { child, .. } | ViewNode::Card { child, .. } => return find(child, id),
        ViewNode::Transition { child, .. } => return find(child, id),
        ViewNode::Page {
            sidebar, content, ..
        } => {
            let left = sidebar.as_ref().and_then(|node| find(node, id));
            return left.or_else(|| find(content, id));
        }
        ViewNode::Modal { child, .. } => return find(child, id),
        ViewNode::Accordion { items, .. } => {
            for item in items {
                if let Some(found) = find(&item.content, id) {
                    return Some(found);
                }
            }
        }
        ViewNode::Presence { child, .. } => return find(child, id),
        _ => {}
    }
    None
}

/// 节点自身的 id（若有）。
pub fn node_id_of(node: &ViewNode) -> Option<&str> {
    match node {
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
        | ViewNode::Canvas { id, .. }
        | ViewNode::VirtualList { id, .. }
        | ViewNode::Accordion { id, .. }
        | ViewNode::Modal { id, .. }
        | ViewNode::Presence { id, .. } => Some(id),
        ViewNode::Box { id, .. } | ViewNode::Split { id, .. } => id.as_deref(),
        _ => None,
    }
}

/// 收集所有面向用户的文案（用于「全中文」扫描）。
pub fn ui_copy(node: &ViewNode, out: &mut Vec<String>) {
    match node {
        ViewNode::VStack { children, .. }
        | ViewNode::HStack { children, .. }
        | ViewNode::Grid { children, .. }
        | ViewNode::VirtualList { children, .. } => {
            for child in children {
                ui_copy(child, out);
            }
        }
        ViewNode::Box { child, .. }
        | ViewNode::Scroll { child, .. }
        | ViewNode::Transition { child, .. }
        | ViewNode::Presence { child, .. } => ui_copy(child, out),
        ViewNode::Card { title, child } => {
            if let Some(title) = title {
                out.push(title.clone());
            }
            ui_copy(child, out);
        }
        ViewNode::Split { first, second, .. } => {
            ui_copy(first, out);
            ui_copy(second, out);
        }
        ViewNode::Page {
            sidebar, content, ..
        } => {
            if let Some(sidebar) = sidebar {
                ui_copy(sidebar, out);
            }
            ui_copy(content, out);
        }
        ViewNode::Modal { title, child, .. } => {
            out.push(title.clone());
            ui_copy(child, out);
        }
        ViewNode::Accordion { items, .. } => {
            for item in items {
                out.push(item.title.clone());
                ui_copy(&item.content, out);
            }
        }
        ViewNode::Text { content, .. } => out.push(content.clone()),
        ViewNode::Image { alt, .. } => {
            if let Some(alt) = alt {
                out.push(alt.clone());
            }
        }
        ViewNode::CodeEditor { value, .. } => out.push(value.clone()),
        ViewNode::Badge { label, .. } => out.push(label.clone()),
        ViewNode::Progress { label, .. } => {
            if let Some(label) = label {
                out.push(label.clone());
            }
        }
        ViewNode::Empty { title, description } => {
            out.push(title.clone());
            if let Some(description) = description {
                out.push(description.clone());
            }
        }
        ViewNode::Button { label, tooltip, .. } => {
            out.push(label.clone());
            if let Some(tooltip) = tooltip {
                out.push(tooltip.clone());
            }
        }
        ViewNode::Input {
            label, placeholder, ..
        }
        | ViewNode::Textarea {
            label, placeholder, ..
        } => {
            if let Some(label) = label {
                out.push(label.clone());
            }
            if let Some(placeholder) = placeholder {
                out.push(placeholder.clone());
            }
        }
        ViewNode::MentionInput { placeholder, .. } => {
            if let Some(placeholder) = placeholder {
                out.push(placeholder.clone());
            }
        }
        ViewNode::Switch {
            label, description, ..
        } => {
            out.push(label.clone());
            if let Some(description) = description {
                out.push(description.clone());
            }
        }
        ViewNode::Tabs { tabs, .. } => {
            for tab in tabs {
                out.push(tab.label.clone());
            }
        }
        ViewNode::List { items, .. } => {
            for item in items {
                out.push(item.title.clone());
            }
        }
        ViewNode::Tree { nodes, .. } => collect_tree_copy(nodes, out),
        ViewNode::Checkbox { label, .. } => out.push(label.clone()),
        ViewNode::Select { label, options, .. } => {
            if let Some(label) = label {
                out.push(label.clone());
            }
            for option in options {
                out.push(option.label.clone());
            }
        }
        ViewNode::Slider { label, .. } => out.push(label.clone()),
        ViewNode::Breadcrumb { items, .. } => {
            for item in items {
                out.push(item.label.clone());
            }
        }
        ViewNode::Alert {
            title, description, ..
        } => {
            out.push(title.clone());
            if let Some(description) = description {
                out.push(description.clone());
            }
        }
        ViewNode::Skeleton { .. } | ViewNode::Avatar { .. } => {}
        ViewNode::Table { headers, rows } => {
            out.extend(headers.iter().cloned());
            for row in rows {
                out.extend(row.iter().cloned());
            }
        }
        ViewNode::Spacer
        | ViewNode::Divider
        | ViewNode::Icon { .. }
        | ViewNode::Canvas { .. }
        | ViewNode::Widget { .. }
        | ViewNode::Pagination { .. } => {}
    }
}

fn collect_tree_copy(nodes: &[agents_protocol::TreeNode], out: &mut Vec<String>) {
    for node in nodes {
        out.push(node.label.clone());
        // 树节点的角标就是用户可见的状态文案，平铺文本必须带上它，
        // 否则「运行中 / 待审批 / 历史回放」这类断言会漏掉。
        if let Some(badge) = &node.badge {
            out.push(badge.clone());
        }
        collect_tree_copy(&node.children, out);
    }
}

/// 整棵树拼成一段文本（用于子串断言）。
pub fn flat_text(node: &ViewNode) -> String {
    let mut copy = Vec::new();
    ui_copy(node, &mut copy);
    copy.join("\n")
}
