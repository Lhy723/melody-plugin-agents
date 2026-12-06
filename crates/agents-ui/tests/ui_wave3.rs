//! Wave 3 Stage 2B：新骨架、侧栏树行操作、单行筛选、Composer、逐文件 Git、
//! 多列看板与自动化双栏的 UI 契约回归测试。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{
    AutomationRunVm, BoardCardVm, Effect, GitFileStatusVm, GitStatusVm, SessionStatus, UiEvent,
    ViewPatchOp, ViewUpdate,
};
use common::*;

fn rendered(view: &agents_ui::AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
}

fn switch_center(view: &mut agents_ui::AgentsView, tab: &str) {
    view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: tab.to_string(),
    });
}

fn switch_right(view: &mut agents_ui::AgentsView, tab: &str) {
    view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: tab.to_string(),
    });
}

#[test]
fn default_view_renders_new_skeleton() {
    let view = fixture();
    let tree = rendered(&view);
    let Ok(json) = serde_json::to_value(&tree) else {
        panic!("树序列化失败");
    };
    assert_eq!(json["fill_viewport"], serde_json::json!(true));
    assert!(find(&tree, "top-nav").is_some());
    assert!(find(&tree, "sidebar-session-tree").is_some());
    assert!(find(&tree, "composer").is_some());
    assert!(find(&tree, "composer-agent").is_some());
    assert!(find(&tree, "composer-model").is_some());
    assert!(find(&tree, "composer-reasoning").is_some());
    assert!(find(&tree, "composer-mode").is_some());
}

#[test]
fn sidebar_tree_rows_expose_actions_and_context_menu() {
    let view = fixture();
    let tree = rendered(&view);
    let node = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = node else {
        panic!("sidebar-session-tree 不是 Tree");
    };
    let first = some(nodes.first(), "工作区节点");
    assert!(!first.actions.is_empty());
    assert!(!first.context_menu.is_empty());
}

#[test]
fn empty_workspace_still_renders_workspace_rows() {
    let mut view = fixture();
    view.apply(ViewUpdate::Sessions {
        sessions: Vec::new(),
    });
    let tree = rendered(&view);
    let node = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = node else {
        panic!("sidebar-session-tree 不是 Tree");
    };
    assert_eq!(nodes.len(), 2, "两个工作区分组都应保留");
    let first = some(nodes.first(), "工作区节点");
    assert!(!first.actions.is_empty(), "工作区行尾仍要能新建会话");
    assert!(!first.context_menu.is_empty(), "工作区右键菜单应保留");
    assert!(flat_text(&tree).contains("暂无会话"));
}

#[test]
fn no_matching_tag_still_renders_workspace_rows() {
    let mut view = fixture();
    // 同时选中「前端」(s1) 与「重构」(s2)：没有会话同时命中，筛选无匹配，
    // 但两个工作区分组与行尾 + 新建入口必须仍然在树上。
    view.handle(UiEvent::BoxClick {
        id: "sidebar-tag-0".to_string(),
    });
    view.handle(UiEvent::BoxClick {
        id: "sidebar-tag-2".to_string(),
    });
    let tree = rendered(&view);
    let node = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = node else {
        panic!("sidebar-session-tree 不是 Tree");
    };
    assert_eq!(nodes.len(), 2, "无匹配标签时两个工作区分组都应保留");
    assert!(nodes.iter().all(|group| !group.actions.is_empty()));
    let text = flat_text(&tree);
    assert!(text.contains("无匹配会话"), "TEXT={text}");
}

#[test]
fn board_renders_multi_column_status_cards() {
    let mut view = fixture();
    switch_center(&mut view, "center-tab-board");
    let tree = rendered(&view);
    assert!(find(&tree, "board-column-todo").is_some());
    assert!(find(&tree, "board-column-running").is_some());
    assert!(find(&tree, "board-column-waiting").is_some());
    assert!(find(&tree, "board-column-done").is_some());
    assert!(find(&tree, "board-header").is_some());
}

#[test]
fn board_includes_error_sessions_and_column_overflow_hint() {
    let mut view = fixture();
    let mut cards: Vec<BoardCardVm> = Vec::new();
    for index in 0..61 {
        let mut card = some(board().into_iter().next(), "看板卡片");
        card.session_id = format!("error-{index}");
        card.title = format!("出错会话 {index}");
        card.status = SessionStatus::Error;
        cards.push(card);
    }
    view.apply(ViewUpdate::BoardSnapshot { cards });
    switch_center(&mut view, "center-tab-board");
    let tree = rendered(&view);
    assert!(
        find(&tree, "board-column-waiting").is_some(),
        "出错会话必须出现在待确认列"
    );
    assert!(
        find(&tree, "board-column-error").is_none(),
        "出错并入待确认列，不单独占一列"
    );
    let text = flat_text(&tree);
    assert!(text.contains("61 出错"), "{text}");
    assert!(text.contains("另有 1 条未展示"), "{text}");
}

#[test]
fn board_todo_discard_requires_confirmation() {
    let mut view = fixture();
    switch_center(&mut view, "center-tab-board");
    let effects = view.handle(UiEvent::ButtonClick {
        id: "board-todo-discard-0".to_string(),
    });
    assert!(
        effects.is_empty(),
        "点丢弃只打开确认弹窗，不能直接发 DiscardTodo"
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-confirm-delete").is_some());
    let effects = view.handle(UiEvent::ButtonClick {
        id: "confirm-delete-ok".to_string(),
    });
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::DiscardTodo { id } if id == "todo-1"
    )));
}

#[test]
fn diff_renders_staged_and_unstaged_file_sections() {
    let mut view = fixture();
    view.apply(ViewUpdate::GitStatus {
        status: GitStatusVm {
            branch: "main".to_string(),
            staged: vec![GitFileStatusVm {
                path: "src/a.rs".to_string(),
                status: "M".to_string(),
                ..Default::default()
            }],
            unstaged: vec![GitFileStatusVm {
                path: "src/b.rs".to_string(),
                status: "M".to_string(),
                ..Default::default()
            }],
        },
    });
    switch_right(&mut view, "right-tab-diff");
    let tree = rendered(&view);
    assert!(find(&tree, "right-diff-section-staged").is_some());
    assert!(find(&tree, "right-diff-section-unstaged").is_some());
}

#[test]
fn diff_file_list_caps_large_changes() {
    let mut view = fixture();
    let staged: Vec<GitFileStatusVm> = (0..101)
        .map(|index| GitFileStatusVm {
            path: format!("src/file-{index}.rs"),
            status: "M".to_string(),
            ..Default::default()
        })
        .collect();
    view.apply(ViewUpdate::GitStatus {
        status: GitStatusVm {
            branch: "main".to_string(),
            staged,
            unstaged: Vec::new(),
        },
    });
    switch_right(&mut view, "right-tab-diff");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("另有 1 个未展示"));
}

#[test]
fn automation_history_refreshes_the_selected_detail() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    switch_center(&mut view, "center-tab-automations");
    let before = rendered(&view);
    assert!(find(&before, "automations-list").is_some());
    assert!(find(&before, "automations-detail").is_some());
    assert!(flat_text(&before).contains("点击「加载执行历史」"));

    let effects = view.handle(UiEvent::BoxClick {
        id: "automation-select-0".to_string(),
    });
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::RefreshAutomationHistory { id } if id == "auto-1"
    )));
    // 点选会改变选中态并置「需整树重发」；daemon 先重绘再异步回填历史，
    // 这里复现同一时序，确保历史到达时命中 `automations-detail` 补丁。
    let _ = rendered(&view);

    let ops = view.apply(ViewUpdate::AutomationHistory {
        automation_id: "auto-1".to_string(),
        runs: vec![AutomationRunVm {
            started_at: 0,
            status: "success".to_string(),
            summary: "完成".to_string(),
        }],
    });
    assert!(
        ops.iter().any(|op| matches!(
            op,
            ViewPatchOp::ReplaceNode { id, .. } if id.as_str() == "automations-detail"
        )),
        "OPS={ops:?}"
    );
    let after = rendered(&view);
    let text = flat_text(&after);
    assert!(text.contains("完成"), "{text}");
    assert!(!text.contains("点击「加载执行历史」"), "{text}");
}

#[test]
fn automation_toggle_button_emits_toggle_effect() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    let effects = view.handle(UiEvent::ButtonClick {
        id: "automation-toggle-btn-0".to_string(),
    });
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::ToggleAutomation { id } if id == "auto-1"
    )));
}
