//! UI 协议 V2 的第二轮：把「能力库有、UI 没入口」的 18 个动作接上真正的控件。
//!
//! 每个 `Effect` 至少一条「点一下 → 发出正确的意图」用例；每个新页面至少一次
//! `validate()`；消息分页与体量上限各钉一条边界。样式不在这里测（宿主管渲染），
//! 这里只测「状态机有没有把用户的操作翻译对」。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{AgentsView, DelegationVm, MessageVm, RepoConnectionVm, UiEvent, ViewUpdate};

use common::*;

fn click(id: &str) -> UiEvent {
    UiEvent::ButtonClick { id: id.to_string() }
}

fn input(id: &str, value: &str) -> UiEvent {
    UiEvent::InputChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

fn textarea(id: &str, value: &str) -> UiEvent {
    UiEvent::TextareaChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

fn switch(id: &str, value: bool) -> UiEvent {
    UiEvent::SwitchToggled {
        id: id.to_string(),
        value,
    }
}

fn select(id: &str, value: &str) -> UiEvent {
    UiEvent::SelectChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

/// 切到右栏「仓库」：中栏不再重复 代码 / 差异 / 仓库。
fn open_right_repo(view: &mut agents_ui::AgentsView) {
    // 管理页默认收起右栏；先点顶部图标展开，再选仓库标签。
    if find(&view.render(), "right-tabs").is_none() {
        let _ = view.handle(click("topnav-right-toggle"));
    }
    let _ = view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
}

fn open_modal_ids(tree: &ViewNode) -> Vec<String> {
    let mut modals = Vec::new();
    walk_all(tree, &mut |node| {
        if let ViewNode::Modal { id, open: true, .. } = node {
            modals.push(id.clone());
        }
    });
    modals
}

fn check_unique_ids(tree: &ViewNode) {
    let mut ids = Vec::new();
    node_ids(tree, &mut ids);
    let mut seen = std::collections::BTreeSet::new();
    for id in &ids {
        assert!(seen.insert(id.clone()), "id 重复：{id}");
    }
}

fn open_tab(view: &mut agents_ui::AgentsView, tab: &str) {
    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: tab.to_string(),
    });
    assert!(effects.is_empty(), "切标签不该有副作用");
}

fn rendered(view: &agents_ui::AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
}

// ───────────────────────── 18 个新 Effect ─────────────────────────

#[test]
fn import_history_modal_emits_import_history() {
    let mut view = fixture();
    let effects = view.handle(click("sidebar-import-history"));
    assert!(effects.is_empty(), "打开模态不该直接开始导入");
    let tree = rendered(&view);
    assert!(find(&tree, "modal-import-history").is_some());

    // 默认「全部 Agent」→ agent_id = None。
    let effects = view.handle(click("history-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::ImportHistory { agent_id: None }]
    );

    // 指定 Agent → Some(id)。
    view.handle(click("sidebar-import-history"));
    view.handle(select("history-agent", "codex"));
    let effects = view.handle(click("history-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::ImportHistory {
            agent_id: Some("codex".to_string())
        }]
    );
}

#[test]
fn scaffold_modal_emits_scaffold_project() {
    let mut view = fixture();
    view.handle(click("sidebar-new-project"));
    let tree = rendered(&view);
    assert!(find(&tree, "modal-scaffold").is_some());

    view.handle(input("scaffold-name", "melody-plugin-notes"));
    view.handle(input("scaffold-parent", "/Users/dev/Project"));
    view.handle(select("scaffold-template", "node-ts"));
    view.handle(switch("scaffold-register", false));

    let effects = view.handle(click("scaffold-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::ScaffoldProject {
            template: "node-ts".to_string(),
            name: "melody-plugin-notes".to_string(),
            parent_dir: "/Users/dev/Project".to_string(),
            register_workspace: false,
        }]
    );
    // 提交后模态关闭。
    let tree = rendered(&view);
    assert!(find(&tree, "modal-scaffold").is_none());
}

#[test]
fn office_preview_button_emits_preview_office() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-office");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("还没有预览内容"));

    view.handle(input("office-path", "/repo/季度报告.docx"));
    let effects = view.handle(click("office-preview"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::PreviewOffice {
            path: "/repo/季度报告.docx".to_string()
        }]
    );
}

#[test]
fn browser_redetect_emits_browser_refresh() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-browser");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("未检测到可调试浏览器"));

    let effects = view.handle(click("browser-redetect"));
    assert_eq!(effects, vec![agents_ui::Effect::BrowserRefresh]);
}

#[test]
fn browser_open_url_emits_browser_open_url_when_cua_is_off() {
    let mut view = fixture();
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: false,
        audit: browser_audit(),
        note: String::new(),
    });
    open_tab(&mut view, "center-tab-browser");
    rendered(&view);

    view.handle(input("browser-url", "https://example.com/new"));
    let effects = view.handle(click("browser-open"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::BrowserOpenUrl {
            url: "https://example.com/new".to_string()
        }]
    );
}

#[test]
fn browser_cua_switch_emits_toggle_computer_use() {
    let mut view = fixture();
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: false,
        audit: Vec::new(),
        note: String::new(),
    });
    open_tab(&mut view, "center-tab-browser");
    // 第五轮把 Computer Use 开关挪进了「截图与 CUA」子标签。
    view.handle(UiEvent::TabSelected {
        id: "browser-tabs".to_string(),
        tab_id: "browser-subtab-captures".to_string(),
    });
    let effects = view.handle(switch("browser-cua", true));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::BrowserToggleComputerUse { enabled: true }]
    );
}

#[test]
fn browser_open_with_cua_goes_through_the_confirmation_modal() {
    let mut view = fixture();
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: true,
        audit: browser_audit(),
        note: String::new(),
    });
    open_tab(&mut view, "center-tab-browser");
    rendered(&view);

    view.handle(input("browser-url", "https://example.com/new"));
    let effects = view.handle(click("browser-open"));
    assert!(effects.is_empty(), "CUA 开着时不能直接打开");
    let tree = rendered(&view);
    assert!(find(&tree, "modal-browser-confirm").is_some());

    let effects = view.handle(click("browser-confirm-approve"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::BrowserConfirmAction {
            action_id: "browser-open-url:https://example.com/new".to_string(),
            approve: true,
        }]
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-browser-confirm").is_none());

    // 拒绝路径：重新发起一次，点「拒绝」。
    view.handle(click("browser-open"));
    let effects = view.handle(click("browser-confirm-reject"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::BrowserConfirmAction {
            action_id: "browser-open-url:https://example.com/new".to_string(),
            approve: false,
        }]
    );

    // Esc 关闭 = 拒绝。
    view.handle(click("browser-open"));
    let effects = view.handle(UiEvent::ModalClosed {
        id: "modal-browser-confirm".to_string(),
    });
    assert_eq!(
        effects,
        vec![agents_ui::Effect::BrowserConfirmAction {
            action_id: "browser-open-url:https://example.com/new".to_string(),
            approve: false,
        }]
    );
}

#[test]
fn automation_modal_emits_create() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    open_tab(&mut view, "center-tab-automations");
    rendered(&view);

    view.handle(click("automations-new"));
    let tree = rendered(&view);
    assert!(find(&tree, "modal-automation").is_some());

    view.handle(input("automations-name", "每周依赖检查"));
    view.handle(input("automations-cron", "0 10 * * 1"));
    view.handle(textarea("automations-prompt", "检查依赖并升级小版本"));
    view.handle(select("automations-workspace", "w2"));

    let effects = view.handle(click("automations-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::AutomationCreate {
            workspace_id: "w2".to_string(),
            name: "每周依赖检查".to_string(),
            cron_expr: "0 10 * * 1".to_string(),
            prompt: "检查依赖并升级小版本".to_string(),
            catch_up_missed: false,
        }]
    );
}

#[test]
fn automation_edit_prefills_and_emits_update() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    open_tab(&mut view, "center-tab-automations");
    rendered(&view);

    let effects = view.handle(click("automations-edit-0"));
    assert!(effects.is_empty());
    let tree = rendered(&view);
    let name = some(find(&tree, "automations-name"), "名称输入框");
    let ViewNode::Input { value, .. } = name else {
        panic!("名称必须是 Input");
    };
    assert_eq!(value, "每日回归", "编辑时必须带出原名称");
    let cron = some(find(&tree, "automations-cron"), "Cron 输入框");
    let ViewNode::Input { value, .. } = cron else {
        panic!("Cron 必须是 Input");
    };
    assert_eq!(value, "0 9 * * 1-5");
    let enabled = some(find(&tree, "automations-enabled"), "启用开关");
    assert!(matches!(enabled, ViewNode::Switch { value: true, .. }));
    // 提示词也要回填：编辑时看到空白的提示词框，用户会以为原来的提示词丢了。
    let prompt = some(find(&tree, "automations-prompt"), "提示词输入框");
    let ViewNode::Textarea { value, .. } = prompt else {
        panic!("提示词必须是 Textarea");
    };
    assert_eq!(value, "跑完整回归并汇总失败用例");

    view.handle(input("automations-name", "每日回归（改）"));
    let effects = view.handle(click("automations-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::AutomationUpdate {
            id: "auto-1".to_string(),
            name: "每日回归（改）".to_string(),
            cron_expr: "0 9 * * 1-5".to_string(),
            prompt: "跑完整回归并汇总失败用例".to_string(),
            enabled: true,
            catch_up_missed: true,
        }]
    );
}

#[test]
fn automation_row_actions_emit_run_and_delete() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    open_tab(&mut view, "center-tab-automations");
    rendered(&view);

    let effects = view.handle(click("automations-run-1"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::AutomationRunNow {
            id: "auto-2".to_string()
        }]
    );
    let effects = view.handle(click("automations-delete-0"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::AutomationDelete {
            id: "auto-1".to_string()
        }]
    );
}

#[test]
fn repo_connection_form_emits_create_with_provider_defaults() {
    // 表单只在「一个连接都没有」时出现，所以从空装配开始。
    let mut view = agents_ui::AgentsView::new(settings(), schema());
    open_right_repo(&mut view);
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("还没有连接仓库"));

    // 切服务商时地址与令牌变量名跟着换成该服务商的默认值。
    view.handle(select("repo-connect-provider", "gitlab"));
    view.handle(input("repo-connect-owner", "lhy"));
    view.handle(input("repo-connect-repo", "melody-notes"));

    let effects = view.handle(click("repo-connect-submit"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::RepoConnectionCreate {
            provider: "gitlab".to_string(),
            base_url: "https://gitlab.com".to_string(),
            owner: "lhy".to_string(),
            repo: "melody-notes".to_string(),
            token_env: "GITLAB_TOKEN".to_string(),
        }]
    );
}

#[test]
fn repo_connection_card_emits_test_and_delete() {
    let mut view = fixture();
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    open_right_repo(&mut view);
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("Lhy723/melody-alpha"), "{text}");
    assert!(text.contains("正常"), "状态必须翻成中文：{text}");

    let effects = view.handle(click("repo-test-0"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::RepoConnectionTest {
            id: "conn-1".to_string()
        }]
    );
    let effects = view.handle(click("repo-delete-0"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::RepoConnectionDelete {
            id: "conn-1".to_string()
        }]
    );
}

#[test]
fn load_earlier_button_emits_load_earlier_messages() {
    let mut view = fixture();
    view.apply(ViewUpdate::MessagesPage {
        session_id: "s1".to_string(),
        page: 2,
        messages: vec![user_message("m0"), user_message("m1")],
        has_more: true,
    });
    let tree = rendered(&view);
    assert!(find(&tree, "conv-load-earlier").is_some());

    let effects = view.handle(click("conv-load-earlier"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::LoadEarlierMessages {
            session_id: "s1".to_string()
        }]
    );
}

#[test]
fn delegation_modal_emits_delegate_task() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    open_tab(&mut view, "center-tab-delegations");
    rendered(&view);

    view.handle(click("delegations-new"));
    let tree = rendered(&view);
    assert!(find(&tree, "modal-delegation").is_some());

    view.handle(select("delegation-agent", "codex"));
    view.handle(select("delegation-workspace", "w2"));
    view.handle(textarea("delegation-prompt", "把会话解析器补完"));

    let effects = view.handle(click("delegation-confirm"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::DelegateTask {
            prompt: "把会话解析器补完".to_string(),
            agent_id: "codex".to_string(),
            workspace_id: "w2".to_string(),
        }]
    );
}

#[test]
fn delegation_card_emits_cancel_and_steer() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("Codex CLI"));
    assert!(text.contains("运行中"), "状态必须翻成中文：{text}");
    assert!(text.contains("40%"), "进度条要带百分比：{text}");

    let effects = view.handle(click("delegation-cancel-0"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::CancelDelegation {
            task_id: "task-1".to_string()
        }]
    );

    // 空文本不产生引导。
    let blocked = view.handle(click("delegation-steer-send-0"));
    assert!(blocked.is_empty(), "空引导不该发给 daemon");
    view.handle(input("delegation-steer-0", "先看 session.rs"));
    let effects = view.handle(click("delegation-steer-send-0"));
    assert_eq!(
        effects,
        vec![agents_ui::Effect::SteerDelegation {
            task_id: "task-1".to_string(),
            text: "先看 session.rs".to_string(),
        }]
    );
}

// ───────────────────────── 分页与裁剪 ─────────────────────────

#[test]
fn messages_page_replaces_the_list_and_toggles_the_load_earlier_button() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(
        find(&tree, "conv-load-earlier").is_none(),
        "没有更早的消息时不该出现按钮"
    );

    view.apply(ViewUpdate::MessagesPage {
        session_id: "s1".to_string(),
        page: 2,
        messages: vec![user_message("m0"), user_message("m1"), user_message("m2")],
        has_more: true,
    });
    let tree = rendered(&view);
    let list = some(find(&tree, "messages"), "消息列表");
    let ViewNode::VirtualList { children, .. } = list else {
        panic!("消息区必须是 VirtualList");
    };
    assert_eq!(children.len(), 3, "MessagesPage 必须替换整个列表");
    let text = flat_text(&tree);
    assert!(text.contains("第 2 页"), "要显示当前页：{text}");

    // Messages 仍是旧语义：全量替换，分页状态归零。
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![user_message("m9")],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "conv-load-earlier").is_none());
    let list = some(find(&tree, "messages"), "消息列表");
    let ViewNode::VirtualList { children, .. } = list else {
        panic!("消息区必须是 VirtualList");
    };
    assert_eq!(children.len(), 1);
}

#[test]
fn message_body_is_trimmed_to_the_tree_budget() {
    let mut view = fixture();
    let calls: Vec<agents_ui::ToolCallVm> = (0..9)
        .map(|index| agents_ui::ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: format!("c{index}"),
            name: "read_file".to_string(),
            status: agents_ui::ToolCallStatus::Success,
            summary: "长".repeat(500),
            elapsed_label: "1 毫秒".to_string(),
        })
        .collect();
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![MessageVm {
            id: "m-big".to_string(),
            content: "字".repeat(20 * 1024),
            thinking: "思".repeat(20 * 1024),
            tool_calls: calls,
            ..MessageVm::default()
        }],
    });

    let tree = rendered(&view);
    let markdown = some(find(&tree, "msg-md-m-big"), "正文 Widget");
    let ViewNode::Widget { props, .. } = markdown else {
        panic!("正文必须是 Widget");
    };
    let body = props
        .get("markdown")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(
        body.len() <= 12 * 1024 + 64,
        "正文必须裁到 12 KiB，实际 {} 字节",
        body.len()
    );
    assert!(body.ends_with("（内容过长，已截断）"), "必须带中文截断提示");

    let thinking = some(find(&tree, "msg-think-md-m-big"), "思考 Widget");
    let ViewNode::Widget { props, .. } = thinking else {
        panic!("思考必须是 Widget");
    };
    let thought = props
        .get("markdown")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(
        thought.len() <= 6 * 1024 + 64,
        "思考必须裁到 6 KiB，实际 {} 字节",
        thought.len()
    );
    assert!(thought.ends_with("（内容过长，已截断）"));

    let text = flat_text(&tree);
    assert!(text.contains("另有 3 条工具调用未展开"), "工具卡最多 6 张");
    assert!(
        !text.contains(&"长".repeat(201)),
        "工具卡摘要必须裁到 200 字符"
    );
}

// ───────────────────────── 中文状态 ─────────────────────────

#[test]
fn rendered_status_words_are_chinese_on_every_new_page() {
    let mut view = fixture();
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: false,
        audit: browser_audit(),
        note: String::new(),
    });

    let mut all = String::new();
    for tab in [
        "center-tab-automations",
        "center-tab-delegations",
        "center-tab-browser",
        "center-tab-board",
    ] {
        open_tab(&mut view, tab);
        let tree = rendered(&view);
        all.push_str(&flat_text(&tree));
        all.push('\n');
    }

    // 右抽屉的仓库页与设置里的自动化列表也走同一张映射表。
    open_right_repo(&mut view);
    let tree = rendered(&view);
    all.push_str(&flat_text(&tree));
    view.handle(UiEvent::TabSelected {
        id: "settings-tabs".to_string(),
        tab_id: "settings-tab-automations".to_string(),
    });
    let settings = view.render_page(agents_ui::PageId::Settings);
    must(settings.validate());
    all.push_str(&flat_text(&settings));

    for word in [
        "open",
        "closed",
        "merged",
        "draft",
        "success",
        "failure",
        "pending",
        "skipped",
        "queued",
        "running",
        "review",
        "done",
        "failed",
        "cancelled",
        "unknown",
    ] {
        assert!(
            !all.contains(word),
            "渲染结果里出现英文状态值 `{word}`：{all}"
        );
    }
    // 正向对照：中文标签确实在。
    for expected in ["待处理", "已关闭", "成功", "失败", "运行中", "正常"] {
        assert!(all.contains(expected), "缺少中文状态「{expected}」");
    }
}

// ───────────────────────── 页面完整性与空态 ─────────────────────────

#[test]
fn every_new_page_renders_a_valid_tree_with_a_legal_tab() {
    let cases = [
        ("center-tab-automations", "还没有自动化任务"),
        ("center-tab-office", "还没有预览内容"),
        ("center-tab-browser", "未检测到可调试浏览器"),
        ("center-tab-delegations", "还没有委托"),
    ];
    for (tab_id, empty_copy) in cases {
        let mut view = AgentsView::default();
        open_tab(&mut view, tab_id);
        let tree = rendered(&view);
        let tabs = some(find(&tree, "center-tabs"), "中间标签页");
        let ViewNode::Tabs { tabs, selected, .. } = tabs else {
            panic!("center-tabs 必须是 Tabs");
        };
        let selected = some(selected.clone(), "选中的标签");
        assert!(tabs.iter().any(|spec| spec.id == selected));
        assert_eq!(selected, tab_id);
        assert!(
            flat_text(&tree).contains(empty_copy),
            "{tab_id} 的空态应有「{empty_copy}」"
        );
    }
}

#[test]
fn new_pages_keep_node_ids_unique_even_with_every_modal_open() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: true,
        audit: browser_audit(),
        note: String::new(),
    });
    // 任意时刻只有一个弹窗：逐个打开、检查 id 唯一、再关掉。
    let cases = [
        ("sidebar-new-project", "modal-scaffold"),
        ("sidebar-import-history", "modal-import-history"),
        ("delegations-new", "modal-delegation"),
        ("automations-new", "modal-automation"),
    ];
    for (open_id, modal_id) in cases {
        let _ = view.handle(click(open_id));
        let tree = rendered(&view);
        check_unique_ids(&tree);
        let modals = open_modal_ids(&tree);
        assert_eq!(
            modals.len(),
            1,
            "同时只允许一个弹窗：{open_id}，实际 {modals:?}"
        );
        assert!(find(&tree, modal_id).is_some(), "缺少模态 {modal_id}");
        let _ = view.handle(UiEvent::ModalClosed {
            id: modal_id.to_string(),
        });
    }

    view.handle(input("browser-url", "https://example.com/new"));
    view.handle(click("browser-open"));
    let tree = rendered(&view);
    check_unique_ids(&tree);
    assert!(find(&tree, "modal-browser-confirm").is_some());
}

// ───────────────────────── 数据注入 ─────────────────────────

#[test]
fn scaffold_finished_and_history_imported_show_alerts() {
    let mut view = fixture();
    view.apply(ViewUpdate::ScaffoldFinished {
        workspace_id: "w1".to_string(),
        path: "/Users/dev/Project/melody-plugin-notes".to_string(),
        message: "已生成模板".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("项目已创建"));
    assert!(
        text.contains("/Users/dev/Project/melody-plugin-notes"),
        "Alert 里必须带上生成路径：{text}"
    );

    view.apply(ViewUpdate::HistoryImported {
        sessions: 3,
        messages: 120,
        skipped: 4,
        message: String::new(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("导入 3 个会话、120 条消息，跳过 4 条"));
}

#[test]
fn office_preview_renders_markdown_tables_and_notes() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-office");
    view.apply(ViewUpdate::OfficePreview {
        path: "/repo/季度报告.docx".to_string(),
        kind: "word".to_string(),
        title: "季度报告".to_string(),
        markdown: Some("# 结论\n\n增长 12%".to_string()),
        rows: None,
        note: "页眉页脚已忽略".to_string(),
        sheets: Vec::new(),
        active_sheet: String::new(),
    });
    let tree = rendered(&view);
    let widget = some(find(&tree, "office-markdown"), "Markdown 槽");
    let ViewNode::Widget { kind, props, .. } = widget else {
        panic!("预览正文必须是 Widget");
    };
    assert_eq!(kind, "markdown-preview");
    assert!(props
        .get("markdown")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .contains("增长 12%"));
    let text = flat_text(&tree);
    assert!(text.contains("文档"), "类型要翻成中文");
    assert!(text.contains("页眉页脚已忽略"));

    // 表格类：15 列 → 裁到 12 列并给出提示。
    let wide: Vec<Vec<String>> = (0..3)
        .map(|row| (0..15).map(|column| format!("R{row}C{column}")).collect())
        .collect();
    view.apply(ViewUpdate::OfficePreview {
        path: "/repo/数据.xlsx".to_string(),
        kind: "excel".to_string(),
        title: "数据".to_string(),
        markdown: None,
        rows: Some(wide),
        note: String::new(),
        sheets: vec!["汇总".to_string(), "明细".to_string()],
        active_sheet: "汇总".to_string(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("表格过大，已截断"));
    let mut tables = 0usize;
    walk_all(&tree, &mut |node| {
        if let ViewNode::Table { headers, rows } = node {
            tables += 1;
            assert_eq!(headers.len(), 12, "表头最多 12 列");
            for row in rows {
                assert_eq!(row.len(), 12, "每行列数必须与表头一致");
            }
        }
    });
    assert_eq!(tables, 1);
}

#[test]
fn browser_state_drives_tabs_audit_and_computer_use() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-browser");

    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: true,
        audit: browser_audit(),
        note: "已连接 Chrome 141".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("Melody"));
    assert!(text.contains("当前标签"));
    assert!(text.contains("后台标签"));
    assert!(text.contains("已连接 Chrome 141"));
    // 审计结果走 status_label。
    assert!(text.contains("正常"));
    assert!(text.contains("失败"));

    // Computer Use 开关在「截图与 CUA」子标签里。
    view.handle(UiEvent::TabSelected {
        id: "browser-tabs".to_string(),
        tab_id: "browser-subtab-captures".to_string(),
    });
    let tree = rendered(&view);
    let cua = some(find(&tree, "browser-cua"), "Computer Use 开关");
    assert!(matches!(cua, ViewNode::Switch { value: true, .. }));

    view.apply(ViewUpdate::BrowserState {
        available: false,
        tabs: Vec::new(),
        cua_enabled: false,
        audit: Vec::new(),
        note: "没有找到调试端口".to_string(),
    });
    // 重新检测入口仍在「标签页」子标签。
    view.handle(UiEvent::TabSelected {
        id: "browser-tabs".to_string(),
        tab_id: "browser-subtab-pages".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("未检测到可调试浏览器"));
    assert!(text.contains("没有找到调试端口"));
    assert!(find(&tree, "browser-redetect").is_some());
}

#[test]
fn repo_connection_test_result_and_tables_show_up() {
    let mut view = fixture();
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    view.apply(ViewUpdate::RepoConnectionTested {
        id: "conn-1".to_string(),
        ok: false,
        message: "令牌缺少 issues 权限".to_string(),
    });
    open_right_repo(&mut view);
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("连接失败"));
    assert!(text.contains("令牌缺少 issues 权限"));

    // 议题 / PR 表格里的状态列是中文。
    let mut cells = Vec::new();
    walk_all(&tree, &mut |node| {
        if let ViewNode::Table { rows, .. } = node {
            for row in rows {
                cells.push(row.join("|"));
            }
        }
    });
    let joined = cells.join("\n");
    assert!(joined.contains("待处理"), "议题状态要翻成中文：{joined}");
    assert!(joined.contains("已关闭"));
    assert!(!joined.contains("|open"), "不能露出原始状态：{joined}");

    // 连接列表为空 → 回到表单。
    view.apply(ViewUpdate::RepoConnections { items: Vec::new() });
    let tree = rendered(&view);
    assert!(find(&tree, "repo-connect-submit").is_some());
}

#[test]
fn empty_automation_and_delegation_pages_offer_the_create_action() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-automations");
    let tree = rendered(&view);
    assert!(find(&tree, "automations-new").is_some());

    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    assert!(find(&tree, "delegations-new").is_some());
}

#[test]
fn dashboard_tables_stay_within_the_host_limits() {
    // 构造超过上限的数据，确认渲染没有被宿主拒绝（Table 的行列上限由渲染层挡）。
    let mut view = fixture();
    let many: Vec<DelegationVm> = (0..60)
        .map(|index| DelegationVm {
            session_id: None,

            task_id: format!("task-{index}"),
            agent: "Claude Code".to_string(),
            prompt: "提示".repeat(400),
            percent: 255,
            message: "回执".repeat(400),
            status: "queued".to_string(),
            depth: 0,
            queue_position: None,
            parent_session_id: None,
        })
        .collect();
    view.apply(ViewUpdate::Delegations { items: many });
    view.apply(ViewUpdate::RepoConnections {
        items: (0..40)
            .map(|index| RepoConnectionVm {
                id: format!("conn-{index}"),
                provider: "github".to_string(),
                base_url: "https://github.com".to_string(),
                owner: "lhy".to_string(),
                repo: format!("repo-{index}"),
                status: "unknown".to_string(),
            })
            .collect(),
    });
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("另有 20 个委托未展示"));

    open_right_repo(&mut view);
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("未知"));
    // 60 个委托里的进度是 255，进度条必须夹到 100%。
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    let mut progress = 0usize;
    walk_all(&tree, &mut |node| {
        if let ViewNode::Progress { value, label } = node {
            progress += 1;
            assert!(*value >= 0.0 && *value <= 1.0, "进度必须在 0..=1：{value}");
            assert_eq!(label.as_deref(), Some("100%"));
        }
    });
    assert!(progress > 0);
}
