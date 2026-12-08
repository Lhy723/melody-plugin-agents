//! 第四轮：交接 / 安装 / 消息 Fork / 暂停 / 清屏的 UI 入口。
//!
//! 每个新 `Effect` 至少一条「点一下 → 发出正确的意图」用例；每个新 `ViewUpdate`
//! 至少一次「数据到达 → 界面出现」用例；再补一条「没有前置条件时按钮禁用、点了
//! 也不发意图」的边界。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{
    option, AgentsView, AutomationVm, CustomAgentVm, Effect, MessageRole, MessageVm, TodoStatus,
    TodoVm, UiEvent, ViewUpdate,
};

use common::*;

fn click(id: &str) -> UiEvent {
    UiEvent::ButtonClick { id: id.to_string() }
}

fn select(id: &str, value: &str) -> UiEvent {
    UiEvent::SelectChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

fn open_thread_tab(view: &mut AgentsView, tab: &str) {
    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: tab.to_string(),
    });
    assert!(effects.is_empty(), "切标签不该有副作用");
}

fn open_settings(view: &mut AgentsView, tab: &str) {
    let effects = view.handle(click("sidebar-settings"));
    assert_eq!(effects, vec![Effect::OpenSettings]);
    let effects = view.handle(UiEvent::TabSelected {
        id: "settings-tabs".to_string(),
        tab_id: tab.to_string(),
    });
    assert!(effects.is_empty(), "切设置分区不该有副作用");
}

fn rendered(view: &AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
}

fn button_disabled(tree: &ViewNode, id: &str) -> bool {
    match find(tree, id) {
        Some(ViewNode::Button { disabled, .. }) => *disabled,
        _ => panic!("找不到按钮 {id}"),
    }
}

fn button_tooltip(tree: &ViewNode, id: &str) -> String {
    match find(tree, id) {
        Some(ViewNode::Button { tooltip, .. }) => tooltip.clone().unwrap_or_default(),
        _ => panic!("找不到按钮 {id}"),
    }
}

fn button_loading(tree: &ViewNode, id: &str) -> bool {
    match find(tree, id) {
        Some(ViewNode::Button { loading, .. }) => *loading,
        _ => panic!("找不到按钮 {id}"),
    }
}

fn button_label(tree: &ViewNode, id: &str) -> String {
    match find(tree, id) {
        Some(ViewNode::Button { label, .. }) => label.clone(),
        _ => panic!("找不到按钮 {id}"),
    }
}

// ───────────────────────── 消息 Fork ─────────────────────────

#[test]
fn fork_button_on_a_message_emits_fork_session_at() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(
        find(&tree, "msg-fork-m1").is_some(),
        "用户消息上要有「Fork 到此」"
    );

    let effects = view.handle(click("msg-fork-m1"));
    assert_eq!(
        effects,
        vec![Effect::ForkSessionAt {
            session_id: "s1".to_string(),
            message_id: "m1".to_string(),
        }]
    );

    // 第二条消息（助手）也要能分叉，且指向自己的 id。
    let effects = view.handle(click("msg-fork-m2"));
    assert_eq!(
        effects,
        vec![Effect::ForkSessionAt {
            session_id: "s1".to_string(),
            message_id: "m2".to_string(),
        }]
    );
}

#[test]
fn fork_button_only_shows_on_user_and_assistant_messages() {
    let mut view = fixture();
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![
            user_message("m1"),
            MessageVm {
                id: "m9".to_string(),
                role: MessageRole::System,
                content: "系统提示".to_string(),
                ..MessageVm::default()
            },
            MessageVm {
                id: "m10".to_string(),
                role: MessageRole::Tool,
                content: "工具结果".to_string(),
                ..MessageVm::default()
            },
        ],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "msg-fork-m1").is_some(), "用户消息要有分叉入口");
    assert!(
        find(&tree, "msg-fork-m9").is_none(),
        "系统提示不是可续写的上下文，不该有分叉入口"
    );
    assert!(
        find(&tree, "msg-fork-m10").is_none(),
        "工具结果不该有分叉入口"
    );
    // 过期事件也不能绕过：直接点一个不存在的分叉按钮不产生副作用。
    assert!(view.handle(click("msg-fork-m9")).is_empty());
}

#[test]
fn a_stale_fork_click_for_an_unknown_node_is_ignored() {
    let mut view = fixture();
    assert!(view.handle(click("msg-fork-不存在")).is_empty());
}

// ───────────────────────── 导出 / 交接 ─────────────────────────

#[test]
fn export_button_emits_export_conversation() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(find(&tree, "conv-export").is_some());

    let effects = view.handle(click("conv-export"));
    assert_eq!(
        effects,
        vec![Effect::ExportConversation {
            session_id: "s1".to_string(),
        }]
    );
}

#[test]
fn conversation_exported_shows_the_path_in_a_notice() {
    let mut view = fixture();
    rendered(&view);
    let ops = view.apply(ViewUpdate::ConversationExported {
        path: "/Users/dev/exports/s1.md".to_string(),
        message: String::new(),
    });
    assert!(
        !ops.is_empty() || view.full_render_required(),
        "要刷新通知区"
    );
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("会话已导出"), "{text}");
    assert!(text.contains("/Users/dev/exports/s1.md"), "{text}");
}

#[test]
fn handoff_button_emits_handoff_session_with_the_selected_agent() {
    let mut view = fixture();
    view.apply(ViewUpdate::Agents {
        agents: vec![
            option("claude-code", "Claude Code"),
            option("codex", "Codex CLI"),
        ],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "conv-handoff-agent").is_some(), "要有交接下拉");

    // 默认交接到第一个 Agent。
    let effects = view.handle(click("conv-handoff"));
    assert_eq!(
        effects,
        vec![Effect::HandoffSession {
            session_id: "s1".to_string(),
            target_agent: "claude-code".to_string(),
        }]
    );

    view.handle(select("conv-handoff-agent", "codex"));
    let effects = view.handle(click("conv-handoff"));
    assert_eq!(
        effects,
        vec![Effect::HandoffSession {
            session_id: "s1".to_string(),
            target_agent: "codex".to_string(),
        }]
    );
}

#[test]
fn handoff_needs_an_active_session() {
    // 没选会话时整行交接入口都不该出现，事件也不能凭空发出去。
    let mut view = AgentsView::new(settings(), schema());
    let tree = rendered(&view);
    assert!(find(&tree, "conv-handoff").is_none());
    assert!(find(&tree, "conv-handoff-agent").is_none());
    assert!(view.handle(click("conv-handoff")).is_empty());

    // 有会话时按钮可用，且目标回落到兜底列表的第一个 Agent。
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(!button_disabled(&tree, "conv-handoff"));
    assert_eq!(
        view.handle(click("conv-handoff")),
        vec![Effect::HandoffSession {
            session_id: "s1".to_string(),
            target_agent: "claude-code".to_string(),
        }]
    );
}

#[test]
fn handoff_created_shows_an_alert_and_a_notice() {
    let mut view = fixture();
    rendered(&view);
    view.apply(ViewUpdate::HandoffCreated {
        session_id: "s9".to_string(),
        target_agent: "Codex CLI".to_string(),
        message: "已在 Codex CLI 上新开会话".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("已交接给 Codex CLI"), "{text}");
    assert!(text.contains("已在 Codex CLI 上新开会话"), "{text}");
    // 交接结果容器始终在树上（便于整块替换）。
    assert!(find(&tree, "conv-handoff-result").is_some());
}

// ───────────────────────── Agent 安装 / 升级 ─────────────────────────

fn presets() -> Vec<CustomAgentVm> {
    vec![
        CustomAgentVm {
            id: "claude-code".to_string(),
            name: "Claude Code".to_string(),
            command: "claude".to_string(),
            args: String::new(),
            env: String::new(),
            builtin: true,
            installed: false,
            version: None,
            capabilities: Vec::new(),
        },
        CustomAgentVm {
            id: "codex".to_string(),
            name: "Codex CLI".to_string(),
            command: "codex".to_string(),
            args: String::new(),
            env: String::new(),
            builtin: true,
            installed: true,
            version: Some("0.9.1".to_string()),
            capabilities: vec!["exec".to_string(), "patch".to_string()],
        },
    ]
}

#[test]
fn install_button_emits_install_agent_and_goes_loading() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    view.apply(ViewUpdate::CustomAgents { items: presets() });

    let tree = rendered(&view);
    assert_eq!(button_label(&tree, "custom-agent-install-0"), "安装");
    assert!(!button_loading(&tree, "custom-agent-install-0"));

    let effects = view.handle(click("custom-agent-install-0"));
    assert_eq!(
        effects,
        vec![Effect::InstallAgent {
            agent_id: "claude-code".to_string(),
        }]
    );
    // 本地 loading：按钮立刻禁用 + 转圈，避免连点两次安装。
    let tree = rendered(&view);
    assert!(button_loading(&tree, "custom-agent-install-0"));
    assert!(button_disabled(&tree, "custom-agent-install-0"));
}

#[test]
fn installed_preset_shows_upgrade_instead_of_install() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    view.apply(ViewUpdate::CustomAgents { items: presets() });

    let tree = rendered(&view);
    assert_eq!(button_label(&tree, "custom-agent-install-1"), "升级");

    let effects = view.handle(click("custom-agent-install-1"));
    assert_eq!(
        effects,
        vec![Effect::UpgradeAgent {
            agent_id: "codex".to_string(),
        }]
    );
}

#[test]
fn agent_install_status_updates_the_row_and_clears_loading() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    view.apply(ViewUpdate::CustomAgents { items: presets() });
    view.handle(click("custom-agent-install-0"));
    assert!(button_loading(&rendered(&view), "custom-agent-install-0"));

    view.apply(ViewUpdate::AgentInstallStatus {
        agent_id: "claude-code".to_string(),
        installed: true,
        version: Some("1.2.3".to_string()),
        capabilities: vec!["read_file".to_string(), "apply_patch".to_string()],
        message: "已安装 claude 1.2.3".to_string(),
    });

    let tree = rendered(&view);
    assert!(
        !button_loading(&tree, "custom-agent-install-0"),
        "状态回来后 loading 必须清掉"
    );
    assert_eq!(button_label(&tree, "custom-agent-install-0"), "升级");
    let text = flat_text(&tree);
    assert!(text.contains("1.2.3"), "版本列要刷新：{text}");
    assert!(
        text.contains("read_file、apply_patch"),
        "能力列要刷新：{text}"
    );
    assert!(
        text.contains("已安装 claude 1.2.3"),
        "结果要出现在通知里：{text}"
    );
}

#[test]
fn fallback_preset_list_can_install_from_the_agent_dropdown() {
    let mut view = fixture();
    view.apply(ViewUpdate::Agents {
        agents: vec![
            option("claude-code", "Claude Code"),
            option("codex", "Codex CLI"),
        ],
    });
    open_settings(&mut view, "settings-tab-agents");
    let tree = rendered(&view);
    assert_eq!(button_label(&tree, "agent-preset-install-1"), "安装");

    let effects = view.handle(click("agent-preset-install-1"));
    assert_eq!(
        effects,
        vec![Effect::InstallAgent {
            agent_id: "codex".to_string(),
        }]
    );
}

// ───────────────────────── 待办暂停 / 继续 ─────────────────────────

fn todo(paused: bool) -> TodoVm {
    TodoVm {
        priority: 1,

        id: "todo-1".to_string(),
        title: "补齐会话解析器".to_string(),
        status: TodoStatus::Running,
        agent_id: "claude-code".to_string(),
        worktree_path: "/tmp/wt/todo-1".to_string(),
        diff_summary: "2 个文件 +48 −6".to_string(),
        can_merge: false,
        paused,
    }
}

#[test]
fn running_todo_shows_pause_and_emits_pause_todo() {
    let mut view = fixture();
    view.apply(ViewUpdate::Todos {
        todos: vec![todo(false)],
    });
    open_thread_tab(&mut view, "center-tab-board");
    let tree = rendered(&view);
    assert!(find(&tree, "board-todo-pause-0").is_some());
    assert!(find(&tree, "board-todo-resume-0").is_none());
    assert!(!flat_text(&tree).contains("已暂停"));

    let effects = view.handle(click("board-todo-pause-0"));
    assert_eq!(
        effects,
        vec![Effect::PauseTodo {
            id: "todo-1".to_string()
        }]
    );
}

#[test]
fn paused_todo_shows_resume_badge_and_emits_resume_todo() {
    let mut view = fixture();
    view.apply(ViewUpdate::Todos {
        todos: vec![todo(true)],
    });
    open_thread_tab(&mut view, "center-tab-board");
    let tree = rendered(&view);
    assert!(find(&tree, "board-todo-resume-0").is_some());
    assert!(find(&tree, "board-todo-pause-0").is_none());
    let text = flat_text(&tree);
    assert!(text.contains("已暂停"), "{text}");
    // 暂停不影响合并 / 丢弃：按钮还在，规则也不变。
    assert!(find(&tree, "board-todo-discard-0").is_some());

    let effects = view.handle(click("board-todo-resume-0"));
    assert_eq!(
        effects,
        vec![Effect::ResumeTodo {
            id: "todo-1".to_string()
        }]
    );
    // 暂停中的「暂停」是过期事件，不能把状态再翻一遍。
    assert!(view.handle(click("board-todo-pause-0")).is_empty());
}

// ───────────────────────── 自动化运行中 ─────────────────────────

#[test]
fn running_automation_disables_run_now() {
    let mut view = fixture();
    let mut items: Vec<AutomationVm> = automations();
    if let Some(first) = items.first_mut() {
        first.running = true;
    }
    view.apply(ViewUpdate::Automations { automations: items });
    open_thread_tab(&mut view, "center-tab-automations");
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "automations-run-0"));
    assert_eq!(
        button_tooltip(&tree, "automations-run-0"),
        "该自动化正在运行"
    );
    assert!(view.handle(click("automations-run-0")).is_empty());
    // 没在跑的那条仍然可以点。
    assert!(!button_disabled(&tree, "automations-run-1"));
}

// ───────────────────────── 终端清屏 ─────────────────────────

#[test]
fn clear_terminal_emits_clear_terminal_with_the_active_pane() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(!button_disabled(&tree, "terminal-clear"));

    let effects = view.handle(click("terminal-clear"));
    assert_eq!(
        effects,
        vec![Effect::ClearTerminal {
            pane_id: "term-1".to_string(),
        }]
    );
}

#[test]
fn clear_terminal_is_hidden_without_a_pane() {
    let mut view = AgentsView::new(settings(), schema());
    let tree = rendered(&view);
    // 没有终端时整块收成一条折叠栏：清屏/关闭这类按钮直接不渲染。
    assert!(find(&tree, "terminal-clear").is_none());
    assert!(find(&tree, "terminal-close").is_none());
    assert!(view.handle(click("terminal-clear")).is_empty());
}

// ───────────────────────── 兼容旧载荷 ─────────────────────────

#[test]
fn legacy_payloads_without_the_new_fields_still_deserialize() {
    // daemon 老版本的 JSON 里没有这些字段：`#[serde(default)]` 必须让它们照常
    // 反序列化，否则一次升级会让整个侧栏渲染不出来。
    let agent: CustomAgentVm = must(serde_json::from_str(
        r#"{"id":"claude-code","name":"Claude Code","command":"claude","builtin":true}"#,
    ));
    assert!(!agent.installed);
    assert!(agent.version.is_none());
    assert!(agent.capabilities.is_empty());

    let todo: TodoVm = must(serde_json::from_str(
        r#"{"id":"todo-1","status":"running"}"#,
    ));
    assert!(!todo.paused);

    let automation: AutomationVm = must(serde_json::from_str(
        r#"{"id":"auto-1","name":"每日回归","cron":"0 9 * * 1-5"}"#,
    ));
    assert!(!automation.running);
}

// ───────────────────────── 全页面校验 ─────────────────────────

#[test]
fn every_page_still_validates_after_the_new_entrypoints() {
    let mut view = fixture();
    view.apply(ViewUpdate::Agents {
        agents: vec![
            option("claude-code", "Claude Code"),
            option("codex", "Codex CLI"),
        ],
    });
    view.apply(ViewUpdate::CustomAgents { items: presets() });
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    view.apply(ViewUpdate::Todos {
        todos: vec![todo(true)],
    });
    view.apply(ViewUpdate::HandoffCreated {
        session_id: "s9".to_string(),
        target_agent: "Codex CLI".to_string(),
        message: "已交接".to_string(),
    });
    view.apply(ViewUpdate::ConversationExported {
        path: "/tmp/s1.md".to_string(),
        message: "导出 42 条消息".to_string(),
    });
    view.handle(click("custom-agent-install-0"));

    let tree = rendered(&view);
    assert!(find(&tree, "conv-handoff-result").is_some());
    assert!(find(&tree, "conv-export").is_some());
    // 设置页也走一遍完整校验：安装行 / 能力列都在里面。
    open_settings(&mut view, "settings-tab-agents");
    rendered(&view);
}

// ───────────────────────── 单条消息操作 ─────────────────────────

#[test]
fn message_actions_cover_copy_retry_edit_quote_and_delete() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(find(&tree, "msg-copy-m1").is_some());
    assert!(find(&tree, "msg-retry-m1").is_some());
    assert!(find(&tree, "msg-edit-m1").is_some());
    assert!(find(&tree, "msg-quote-m1").is_some());
    assert!(find(&tree, "msg-delete-m1").is_some());
    // 助手消息不提供「重试本轮 / 编辑重发」（重发的是用户那一轮）。
    assert!(find(&tree, "msg-retry-m2").is_none());
    assert!(find(&tree, "msg-copy-m2").is_some());

    assert_eq!(
        view.handle(click("msg-copy-m1")),
        vec![Effect::CopyToClipboard {
            text: "登录页 30 秒后必超时，帮我看下。".to_string(),
        }]
    );
    assert!(view.handle(click("msg-quote-m1")).is_empty());
    assert!(view.handle(click("msg-edit-m1")).is_empty());

    let retry = view.handle(click("msg-retry-m1"));
    assert_eq!(retry.len(), 1);
    match &retry[0] {
        Effect::SendPrompt {
            session_id, text, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(text, "登录页 30 秒后必超时，帮我看下。");
        }
        other => panic!("重试应重发原文，实际 {other:?}"),
    }

    // 删除先弹确认，确认后才发 Effect。
    assert!(view.handle(click("msg-delete-m1")).is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-confirm-delete").is_some());
    assert_eq!(
        view.handle(click("confirm-delete-ok")),
        vec![Effect::DeleteMessage {
            session_id: "s1".to_string(),
            message_id: "m1".to_string(),
        }]
    );
}

// ───────────────────────── 委托直达子会话 ─────────────────────────

#[test]
fn delegation_card_opens_the_child_session_and_can_return_to_parent() {
    let mut view = fixture();
    let mut items = sessions();
    if let Some(child) = items.iter_mut().find(|session| session.id == "s2") {
        child.parent_id = Some("s1".to_string());
    }
    view.apply(ViewUpdate::Sessions { sessions: items });
    let delegation = agents_ui::DelegationVm {
        task_id: "task-7".to_string(),
        agent: "Codex CLI".to_string(),
        prompt: "修登录超时".to_string(),
        percent: 40,
        message: "正在定位".to_string(),
        status: "running".to_string(),
        depth: 0,
        queue_position: None,
        session_id: Some("s2".to_string()),
        parent_session_id: Some("s1".to_string()),
    };
    view.apply(ViewUpdate::Delegations {
        items: vec![delegation],
    });
    let tree = rendered(&view);
    assert!(
        find(&tree, "conv-delegation-open-task-7").is_some(),
        "委托卡片要有打开子会话入口"
    );
    assert_eq!(
        view.handle(click("conv-delegation-open-task-7")),
        vec![Effect::SelectSession {
            id: "s2".to_string(),
        }]
    );

    let tree = rendered(&view);
    assert!(
        find(&tree, "conv-back-to-parent").is_some(),
        "进入子会话后要能返回父会话"
    );
    assert_eq!(
        view.handle(click("conv-back-to-parent")),
        vec![Effect::SelectSession {
            id: "s1".to_string(),
        }]
    );
}

#[test]
fn expanded_tool_cards_show_full_payloads_and_open_the_changed_file() {
    let mut view = fixture();
    let mut message = assistant_message("m1");
    if let Some(tool) = message.tool_calls.first_mut() {
        tool.input_preview = Some("{\"path\":\"crates/app/src/session.rs\"}".to_string());
        tool.output_preview = Some("120 行源码".to_string());
        tool.diff_path = Some("crates/app/src/session.rs".to_string());
    }
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![message],
    });
    view.handle(UiEvent::AccordionToggled {
        id: "msg-tools-m1".to_string(),
        item_id: "tools".to_string(),
        expanded: true,
    });
    let tree = view.render();
    let text = flat_text(&tree);
    assert!(text.contains("入参"));
    assert!(text.contains("crates/app/src/session.rs"));
    assert!(text.contains("输出"));
    assert!(text.contains("120 行源码"));
    assert_eq!(
        view.handle(click("msg-tool-open-m1--0")),
        vec![Effect::OpenFileTab {
            path: "crates/app/src/session.rs".to_string()
        }]
    );
}
