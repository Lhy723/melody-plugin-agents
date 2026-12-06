//! 第六轮：消息内动态 UI 白名单、PR 文件与标签/分页、Office 并排、委托排队。
//!
//! 每个新 Effect 至少一条「操作 → 发出正确意图」的用例；每个新 `ViewUpdate`
//! 至少一条「数据到达 → 界面出现」的用例；再补空态、上限截断与全页面 `validate`。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{
    AgentsView, DelegationVm, Effect, FileChangeVm, MessageVm, PageId, UiEvent, ViewUpdate,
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

fn open_tab(view: &mut AgentsView, tab_id: &str) {
    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: tab_id.to_string(),
    });
    assert!(effects.is_empty(), "切中间标签不该有副作用");
}

fn rendered(view: &AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
}

fn message_with_ui(id: &str, ui: &str) -> MessageVm {
    MessageVm {
        id: id.to_string(),
        role: agents_ui::MessageRole::Assistant,
        author: "Claude Code".to_string(),
        content: "这是正文。".to_string(),
        thinking: "先看数据。".to_string(),
        ui_render: Some(ui.to_string()),
        ..MessageVm::default()
    }
}

fn apply_ui(view: &mut AgentsView, id: &str, ui: &str) {
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![user_message("m1"), message_with_ui(id, ui)],
    });
}

fn canvas_of<'a>(node: &'a ViewNode, id: &str) -> Option<&'a ViewNode> {
    find(node, id)
}

fn table_rows_at(node: &ViewNode, needle: &str) -> usize {
    let mut count = 0;
    walk_all(node, &mut |node| {
        if let ViewNode::Table { rows, .. } = node {
            for row in rows {
                if row.iter().any(|cell| cell.contains(needle)) {
                    count += 1;
                }
            }
        }
    });
    count
}

fn find_progress(node: &ViewNode) -> Option<f32> {
    let mut value = None;
    walk_all(node, &mut |node| {
        if let ViewNode::Progress {
            value: progress, ..
        } = node
        {
            value = Some(*progress);
        }
    });
    value
}

// ───────────────────── 1. 动态 UI 白名单 ─────────────────────

#[test]
fn card_block_renders_into_the_message() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"card","title":"构建结果","body":"全部通过","footer":"刚刚"}]}"#,
    );
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("构建结果"), "卡片标题必须出现在消息里");
    assert!(text.contains("全部通过"));
}

#[test]
fn table_block_renders_as_a_host_table() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"table","headers":["名称","数量"],"rows":[["测试","12"],["构建","3"]]}]}"#,
    );
    let tree = rendered(&view);
    assert_eq!(table_rows_at(&tree, "测试"), 1, "表格行必须渲染");
    assert_eq!(table_rows_at(&tree, "构建"), 1);
}

#[test]
fn line_chart_block_draws_a_canvas_inside_the_budget() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"line-chart","title":"延迟","labels":["1 月","2 月"],
            "series":[{"name":"p50","values":[10,20]},{"name":"p95","values":[30,45]}]}]}"#,
    );
    let tree = rendered(&view);
    let canvas = some(canvas_of(&tree, "m2-ui-0"), "折线图画布");
    match canvas {
        ViewNode::Canvas {
            width,
            height,
            commands,
            ..
        } => {
            assert_eq!((*width, *height), (600.0, 200.0));
            assert!(!commands.is_empty(), "必须画网格与折线");
            assert!(commands.len() <= 4096, "指令数不得超过宿主的画布预算");
        }
        other => panic!("折线图必须是 Canvas，实际：{other:?}"),
    }
}

#[test]
fn bar_chart_block_draws_a_canvas() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"bar-chart","title":"每天提交","labels":["一","二"],"values":[3,5]}]}"#,
    );
    let tree = rendered(&view);
    let canvas = some(canvas_of(&tree, "m2-ui-0"), "柱状图画布");
    let ViewNode::Canvas { commands, .. } = canvas else {
        panic!("柱状图必须是 Canvas");
    };
    assert!(commands
        .iter()
        .any(|command| matches!(command, agents_protocol::DrawCmd::Rect { .. })));
}

#[test]
fn unknown_block_type_is_skipped_with_a_note() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"video","src":"x"}]}"#,
    );
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("未知块类型"), "未知类型要给中文说明");
    assert!(!text.contains("\"video\""), "未知块不能被原样渲染");
}

#[test]
fn broken_json_falls_back_to_a_code_block() {
    let mut view = fixture();
    apply_ui(&mut view, "m2", "{不是 JSON");
    let tree = rendered(&view);
    let widget = some(find(&tree, "m2-ui-raw"), "降级的 code-block");
    match widget {
        ViewNode::Widget { kind, props, .. } => {
            assert_eq!(kind, "code-block");
            assert!(props.get("code").is_some());
        }
        other => panic!("解析失败必须降级成 code-block，实际：{other:?}"),
    }
    assert!(flat_text(&tree).contains("解析失败"));
}

#[test]
fn too_many_blocks_are_truncated_with_a_note() {
    let mut view = fixture();
    let blocks: Vec<String> = (0..12)
        .map(|index| format!("{{\"type\":\"card\",\"title\":\"第 {index} 张\"}}"))
        .collect();
    let ui = format!("{{\"blocks\":[{}]}}", blocks.join(","));
    apply_ui(&mut view, "m2", &ui);
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("只展示前 8 个"));
    assert!(!text.contains("第 11 张"), "第 9 张之后不该再渲染");
}

#[test]
fn dynamic_blocks_sit_between_markdown_and_thinking() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[{"type":"card","title":"摘要"}]}"#,
    );
    let tree = rendered(&view);
    let message = some(find(&tree, "msg-m2"), "消息节点");
    let ViewNode::Box { child, .. } = message else {
        panic!("消息必须是容器");
    };
    let ViewNode::VStack { children, .. } = child.as_ref() else {
        panic!("消息内部必须是 VStack");
    };
    let markdown_at = children
        .iter()
        .position(|node| matches!(node, ViewNode::Widget { id, .. } if id == "msg-md-m2"));
    let thinking_at = children
        .iter()
        .position(|node| matches!(node, ViewNode::Accordion { .. }));
    let dynamic_at = children
        .iter()
        .position(|node| matches!(node, ViewNode::VStack { .. }));
    let (markdown_at, thinking_at, dynamic_at) = (
        some(markdown_at, "正文位置"),
        some(thinking_at, "思考位置"),
        some(dynamic_at, "动态块位置"),
    );
    assert!(
        markdown_at < dynamic_at && dynamic_at < thinking_at,
        "顺序必须是 正文 → 动态块 → 思考折叠"
    );
}

// ───────────────── 2. PR 文件 + Issue 标签/分页 ─────────────────

#[test]
fn pull_row_files_button_opens_the_modal_and_fills_the_table() {
    let mut view = repo_view();
    let tree = rendered(&view);
    assert!(
        find(&tree, "repo-pr-files-42").is_some(),
        "PR 行要有「文件」按钮"
    );

    let effects = view.handle(click("repo-pr-files-42"));
    assert_eq!(
        effects,
        vec![Effect::RefreshPullRequestFiles {
            connection_id: "conn-1".to_string(),
            number: 42,
        }]
    );

    view.apply(ViewUpdate::RepoPullFiles {
        number: 42,
        files: vec![
            FileChangeVm {
                path: "src/session.rs".to_string(),
                old_path: None,
                status: "modified".to_string(),
                additions: 3,
                deletions: 1,
            },
            FileChangeVm {
                path: "src/login.rs".to_string(),
                old_path: Some("src/auth.rs".to_string()),
                status: "renamed".to_string(),
                additions: 0,
                deletions: 0,
            },
        ],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "modal-pr-files").is_some());
    let text = flat_text(&tree);
    assert!(text.contains("src/session.rs"));
    assert!(text.contains("修改"), "状态必须翻成中文");
    assert!(text.contains("重命名"));
    assert!(
        text.contains("src/auth.rs → src/login.rs"),
        "重命名要显示旧路径"
    );
}

#[test]
fn pr_files_modal_has_an_empty_state() {
    let mut view = repo_view();
    view.handle(click("repo-pr-files-42"));
    view.apply(ViewUpdate::RepoPullFiles {
        number: 42,
        files: Vec::new(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("没有文件变更"));
}

#[test]
fn pr_files_modal_shows_the_error_state() {
    let mut view = repo_view();
    view.handle(click("repo-pr-files-42"));
    view.apply(ViewUpdate::Error {
        message: "接口限流，请稍后再试".to_string(),
    });
    let tree = rendered(&view);
    assert!(
        find(&tree, "modal-pr-files").is_some(),
        "失败时模态不能消失"
    );
    assert!(flat_text(&tree).contains("接口限流"));
    assert!(flat_text(&tree).contains("读取失败"));
}

#[test]
fn closing_the_pr_files_modal_clears_late_results() {
    let mut view = repo_view();
    view.handle(click("repo-pr-files-42"));
    let effects = view.handle(UiEvent::ModalClosed {
        id: "modal-pr-files".to_string(),
    });
    assert!(effects.is_empty(), "关闭面板不该有副作用");
    // 迟到的回执：面板已经关了，不能被它重新打开。
    view.apply(ViewUpdate::RepoPullFiles {
        number: 42,
        files: vec![FileChangeVm {
            path: "a.rs".to_string(),
            ..FileChangeVm::default()
        }],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "modal-pr-files").is_none());
}

#[test]
fn label_filter_narrows_the_issue_table() {
    let mut view = repo_view();
    let effects = view.handle(select("repo-page-label", "测试"));
    assert!(effects.is_empty(), "纯客户端筛选不该发请求");
    let tree = rendered(&view);
    assert_eq!(table_rows_at(&tree, "补充集成测试"), 1);
    assert_eq!(
        table_rows_at(&tree, "登录页白屏"),
        0,
        "没有该标签的议题要被筛掉"
    );

    view.handle(select("repo-filter-label", "缺陷"));
    let tree = rendered(&view);
    assert_eq!(table_rows_at(&tree, "登录页白屏"), 1);
    assert_eq!(table_rows_at(&tree, "补充集成测试"), 1);
}

#[test]
fn stale_label_filter_falls_back_to_all() {
    let mut view = repo_view();
    view.handle(select("repo-page-label", "测试"));
    // 新数据里已经没有「测试」标签：筛选必须回落，否则永远为空。
    let mut fresh = issues();
    for issue in &mut fresh {
        issue.labels.clear();
    }
    view.apply(ViewUpdate::RepoIssues {
        connection_id: "conn-1".to_string(),
        issues: fresh,
    });
    let tree = rendered(&view);
    assert_eq!(table_rows_at(&tree, "补充集成测试"), 1);
    let select_node = some(find(&tree, "repo-page-label"), "标签下拉");
    match select_node {
        ViewNode::Select { selected, .. } => assert_eq!(selected.as_deref(), Some("all")),
        other => panic!("标签筛选必须是下拉，实际：{other:?}"),
    }
}

#[test]
fn pagination_shows_the_next_page_only_when_has_more() {
    let mut view = repo_view();
    view.apply(ViewUpdate::RepoPageState {
        kind: "issues".to_string(),
        page: 2,
        has_more: true,
    });
    let tree = rendered(&view);
    match some(find(&tree, "repo-issues-page"), "议题分页") {
        ViewNode::Pagination {
            page, page_count, ..
        } => {
            assert_eq!(*page, 2);
            assert_eq!(*page_count, 3, "还有下一页时页数至少是当前页 + 1");
        }
        other => panic!("议题列表必须有分页，实际：{other:?}"),
    }

    view.apply(ViewUpdate::RepoPageState {
        kind: "issues".to_string(),
        page: 2,
        has_more: false,
    });
    let tree = rendered(&view);
    match some(find(&tree, "repo-issues-page"), "议题分页") {
        ViewNode::Pagination { page_count, .. } => assert_eq!(*page_count, 2),
        other => panic!("议题列表必须有分页，实际：{other:?}"),
    }
}

#[test]
fn page_changed_emits_a_refresh_and_shows_loading() {
    let mut view = repo_view();
    let effects = view.handle(UiEvent::PageChanged {
        id: "repo-issues-page".to_string(),
        page: 2,
    });
    assert_eq!(
        effects,
        vec![Effect::RefreshRepoPage {
            connection_id: "conn-1".to_string(),
            kind: "issues".to_string(),
            page: 2,
        }]
    );
    let tree = rendered(&view);
    assert!(
        flat_text(&tree).contains("正在加载第 2 页"),
        "加载中要整块替掉分页，避免重复点击"
    );
    assert!(find(&tree, "repo-issues-page").is_none());

    view.apply(ViewUpdate::RepoPageState {
        kind: "issues".to_string(),
        page: 2,
        has_more: false,
    });
    let tree = rendered(&view);
    assert!(
        find(&tree, "repo-issues-page").is_some(),
        "回执到达后分页要恢复"
    );
}

// ───────────────────── 3. Office 并排 ─────────────────────

/// 已连接仓库、并停在「仓库」页的视图。
///
/// 没有连接时仓库页只渲染连接表单，PR 行 / 标签 / 分页都不在树上。
fn repo_view() -> AgentsView {
    let mut view = fixture();
    view.apply(ViewUpdate::RepoConnections {
        items: repo_connections(),
    });
    // 仓库页在右栏（中栏不再重复放 代码/差异/仓库）。
    let _ = view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
    view
}

fn apply_office_preview(view: &mut AgentsView) {
    view.apply(ViewUpdate::OfficePreview {
        path: "/docs/quarter.xlsx".to_string(),
        kind: "excel".to_string(),
        title: "季度数据".to_string(),
        markdown: Some("# 概览".to_string()),
        rows: Some(vec![vec!["收入".to_string(), "120".to_string()]]),
        note: String::new(),
        sheets: vec!["Sheet1".to_string(), "Sheet2".to_string()],
        active_sheet: "Sheet1".to_string(),
    });
}

#[test]
fn office_page_is_a_split_with_messages_left_and_preview_right() {
    let mut view = fixture();
    apply_office_preview(&mut view);
    open_tab(&mut view, "center-tab-office");
    let tree = rendered(&view);
    let split = some(find(&tree, "office-split"), "Office 并排分栏");
    let ViewNode::Split {
        direction,
        ratio,
        first,
        second,
        ..
    } = split
    else {
        panic!("预览页必须是分栏");
    };
    assert_eq!(*direction, agents_protocol::SplitDirection::Horizontal);
    assert!((*ratio - 0.55).abs() < f32::EPSILON);
    assert!(
        find(first, "office-messages").is_some(),
        "左栏是当前会话的最近消息"
    );
    assert!(find(second, "office-body").is_some(), "右栏是预览");
    assert!(
        find(second, "office-sheet").is_some(),
        "多工作表时右栏要有切换"
    );
    let left_text = flat_text(first);
    assert!(left_text.contains("最近消息"));
    assert!(
        left_text.contains("登录页 30 秒后必超时"),
        "左栏要带真实消息"
    );
}

#[test]
fn office_left_column_has_an_empty_state_without_a_session() {
    let mut view = AgentsView::default();
    open_tab(&mut view, "center-tab-office");
    let tree = rendered(&view);
    let left = some(find(&tree, "office-messages"), "左栏");
    assert!(flat_text(left).contains("未选择会话"));
}

#[test]
fn office_refresh_uses_the_previewed_path_and_disables_when_empty() {
    let mut view = fixture();
    open_tab(&mut view, "center-tab-office");
    let tree = rendered(&view);
    match some(find(&tree, "office-refresh"), "刷新按钮") {
        ViewNode::Button { disabled, .. } => assert!(*disabled, "没有路径时刷新禁用"),
        other => panic!("刷新必须是按钮，实际：{other:?}"),
    }

    apply_office_preview(&mut view);
    let effects = view.handle(click("office-refresh"));
    assert_eq!(
        effects,
        vec![Effect::PreviewOffice {
            path: "/docs/quarter.xlsx".to_string(),
        }]
    );
}

// ───────────────────── 4. 委托排队 / 深度 ─────────────────────

fn queued_delegation() -> DelegationVm {
    DelegationVm {
        session_id: None,

        task_id: "task-9".to_string(),
        agent: "Codex CLI".to_string(),
        prompt: "排队中的任务".to_string(),
        percent: 40,
        message: "等待并发名额".to_string(),
        status: "queued".to_string(),
        depth: 2,
        queue_position: Some(3),
        parent_session_id: None,
    }
}

#[test]
fn queued_delegation_shows_position_and_zero_progress() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: vec![queued_delegation()],
    });
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("排队中 #3"), "排队要显示位次");
    let card = some(find(&tree, "delegation-row-0"), "委托卡片");
    assert_eq!(find_progress(card), Some(0.0), "排队时进度条必须压到 0");
    assert!(
        find(card, "delegation-steer-0").is_none(),
        "排队时不能追加引导"
    );
    assert!(
        find(card, "delegation-cancel-0").is_some(),
        "排队中的任务仍然可以取消"
    );
}

#[test]
fn delegation_depth_badge_is_rendered() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: vec![queued_delegation()],
    });
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("深度 2"));
}

#[test]
fn running_delegation_keeps_the_steer_input() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    open_tab(&mut view, "center-tab-delegations");
    let tree = rendered(&view);
    let card = some(find(&tree, "delegation-row-0"), "委托卡片");
    assert!(find(card, "delegation-steer-0").is_some());
    assert!(flat_text(card).contains("运行中"));
}

// ───────────────────── 全页面校验 ─────────────────────

#[test]
fn every_page_validates_with_the_new_blocks() {
    let mut view = fixture();
    apply_ui(
        &mut view,
        "m2",
        r#"{"blocks":[
            {"type":"card","title":"摘要","body":"两行"},
            {"type":"table","headers":["A","B"],"rows":[["1","2"]]},
            {"type":"line-chart","title":"趋势","labels":["一","二"],"series":[{"name":"s","values":[1,2]}]},
            {"type":"bar-chart","title":"分布","labels":["一"],"values":[9]}
        ]}"#,
    );
    apply_office_preview(&mut view);
    view.apply(ViewUpdate::RepoPageState {
        kind: "pulls".to_string(),
        page: 1,
        has_more: true,
    });
    view.handle(click("repo-pr-files-42"));
    for page in [
        PageId::Conversation,
        PageId::Code,
        PageId::Diff,
        PageId::Board,
        PageId::Tokens,
        PageId::Settings,
    ] {
        let tree = view.render_page(page);
        must(tree.validate());
    }
    // 默认整树（预览 / 委托在中间标签里，仓库在右栏）。
    for tab in [
        "center-tab-office",
        "center-tab-delegations",
        "center-tab-conversation",
    ] {
        open_tab(&mut view, tab);
        let tree = view.render();
        must(tree.validate());
    }
}
