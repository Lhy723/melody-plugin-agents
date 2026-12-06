//! Wave 3 Stage 2B：新骨架、侧栏树行操作、单行筛选、Composer、逐文件 Git、
//! 多列看板与自动化双栏的 UI 契约回归测试。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{AutomationRunVm, Effect, UiEvent, ViewUpdate};
use common::*;

fn rendered(view: &agents_ui::AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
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
fn board_renders_multi_column_status_cards() {
    let mut view = fixture();
    view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-board".to_string(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "board-column-todo").is_some());
    assert!(find(&tree, "board-column-running").is_some());
    assert!(find(&tree, "board-column-waiting").is_some());
    assert!(find(&tree, "board-column-done").is_some());
    assert!(find(&tree, "board-header").is_some());
}

#[test]
fn diff_renders_staged_and_unstaged_file_sections() {
    let mut view = fixture();
    view.apply(ViewUpdate::GitStatus {
        status: agents_ui::GitStatusVm {
            branch: "main".to_string(),
            staged: vec![agents_ui::GitFileStatusVm {
                path: "src/a.rs".to_string(),
                status: "M".to_string(),
                ..Default::default()
            }],
            unstaged: vec![agents_ui::GitFileStatusVm {
                path: "src/b.rs".to_string(),
                status: "M".to_string(),
                ..Default::default()
            }],
        },
    });
    view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-diff".to_string(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "right-diff-section-staged").is_some());
    assert!(find(&tree, "right-diff-section-unstaged").is_some());
}

#[test]
fn automations_render_two_pane_list_and_detail() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    view.apply(ViewUpdate::AutomationHistory {
        automation_id: "a1".to_string(),
        runs: vec![AutomationRunVm {
            started_at: 0,
            status: "success".to_string(),
            summary: "完成".to_string(),
        }],
    });
    view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-automations".to_string(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "automations-list").is_some());
    assert!(find(&tree, "automations-detail").is_some());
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
