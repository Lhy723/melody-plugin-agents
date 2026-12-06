//! P0 闭环的界面契约：懒加载文件树、动态标签、布局重置、历史徽章与提交历史。

mod common;

use agents_ui::{
    CommitVm, Effect, FileNodeVm, SessionStatus, SessionVm, UiEvent, ViewNode, ViewUpdate,
};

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

/// 在 `Tree` 里按文案找节点 id。
fn tree_node_id(tree: &ViewNode, tree_id: &str, needle: &str) -> String {
    let node = some(find(tree, tree_id), tree_id);
    let ViewNode::Tree { nodes, .. } = node else {
        panic!("{tree_id} 必须是 Tree");
    };
    fn walk(nodes: &[agents_protocol::TreeNode], needle: &str) -> Option<String> {
        for node in nodes {
            if node.label.contains(needle) {
                return Some(node.id.clone());
            }
            if let Some(found) = walk(&node.children, needle) {
                return Some(found);
            }
        }
        None
    }
    some(walk(nodes, needle), needle)
}

fn center_tabs(tree: &ViewNode) -> (&[agents_protocol::TabSpec], String) {
    let node = some(find(tree, "center-tabs"), "center-tabs");
    let ViewNode::Tabs { tabs, selected, .. } = node else {
        panic!("center-tabs 必须是 Tabs");
    };
    (tabs, some(selected.clone(), "center-tabs.selected"))
}

fn leaf_dir(path: &str, label: &str) -> FileNodeVm {
    FileNodeVm {
        path: path.to_string(),
        label: label.to_string(),
        is_dir: true,
        expanded: false,
        children: Vec::new(),
    }
}

#[test]
fn expanding_a_directory_requests_only_that_level() {
    let mut view = fixture();
    view.apply(ViewUpdate::FileTree {
        nodes: vec![FileNodeVm {
            path: "/repo".to_string(),
            label: "repo".to_string(),
            is_dir: true,
            expanded: true,
            children: vec![leaf_dir("/repo/src", "src")],
        }],
    });
    let tree = view.render();
    let node = tree_node_id(&tree, "right-file-tree", "src");

    let effects = view.handle(UiEvent::TreeNodeToggled {
        id: "right-file-tree".to_string(),
        node_id: node,
        expanded: true,
    });
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::LoadTreeChildren { path } if path == "/repo/src"
        )),
        "第一次展开必须向 daemon 要这一层：{effects:?}"
    );

    view.apply(ViewUpdate::TreeChildren {
        path: "/repo/src".to_string(),
        nodes: vec![FileNodeVm {
            path: "/repo/src/main.rs".to_string(),
            label: "main.rs".to_string(),
            is_dir: false,
            expanded: false,
            children: Vec::new(),
        }],
    });
    let tree = view.render();
    assert!(flat_text(&tree).contains("main.rs"), "子节点要立刻出现");
}

#[test]
fn file_filter_uses_server_search_results() {
    let mut view = fixture();
    view.apply(ViewUpdate::FileTree {
        nodes: vec![FileNodeVm {
            path: "/repo".to_string(),
            label: "repo".to_string(),
            is_dir: true,
            expanded: true,
            children: vec![
                leaf_dir("/repo/src", "src"),
                FileNodeVm {
                    path: "/repo/README.md".to_string(),
                    label: "README.md".to_string(),
                    is_dir: false,
                    expanded: false,
                    children: Vec::new(),
                },
            ],
        }],
    });

    let effects = view.handle(input("right-file-filter", "main"));
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::SearchFiles { query } if query == "main"
        )),
        "过滤输入必须触发服务端搜索：{effects:?}"
    );
    view.apply(ViewUpdate::FileSearchResults {
        query: "main".to_string(),
        nodes: vec![FileNodeVm {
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
        }],
    });
    let tree = view.render();
    let text = flat_text(&tree);
    assert!(text.contains("main.rs"), "{text}");
    assert!(
        !text.contains("README.md"),
        "搜索结果之外的条目不能出现：{text}"
    );

    // 清空过滤：搜索结果的「没有匹配」不能继续占着面板。
    let _ = view.handle(input("right-file-filter", ""));
    let tree = view.render();
    assert!(flat_text(&tree).contains("README.md"));
}

#[test]
fn session_selection_opens_a_closable_center_tab_and_close_returns_to_conversation() {
    let mut view = fixture();
    let tree = view.render();
    let node = tree_node_id(&tree, "sidebar-session-tree", "修复登录超时");
    let _ = view.handle(UiEvent::TreeNodeSelected {
        id: "sidebar-session-tree".to_string(),
        node_id: node,
    });

    let tree = view.render();
    let (tabs, selected) = center_tabs(&tree);
    let dynamic = some(
        tabs.iter().find(|tab| tab.label.contains("修复登录超时")),
        "动态会话标签",
    );
    assert!(dynamic.closable, "会话标签必须可关闭");
    assert_eq!(selected, dynamic.id, "选中会话时该标签成为当前页");
    let tab_id = dynamic.id.clone();

    let effects = view.handle(UiEvent::TabClosed {
        id: "center-tabs".to_string(),
        tab_id: tab_id.clone(),
    });
    assert!(effects.is_empty(), "关标签只是视图动作：{effects:?}");
    let tree = view.render();
    let (tabs, selected) = center_tabs(&tree);
    assert!(
        tabs.iter().all(|tab| tab.id != tab_id),
        "关闭后标签必须消失"
    );
    assert_eq!(selected, "center-tab-conversation", "焦点回到对话页");
}

#[test]
fn file_tab_is_closable_and_can_be_activated() {
    let mut view = fixture();
    let tree = view.render();
    let (tabs, selected) = center_tabs(&tree);
    assert_eq!(
        selected, "center-tab-conversation",
        "打开文件不该抢走对话页"
    );
    let file_tab = some(
        tabs.iter().find(|tab| tab.label == "main.rs"),
        "动态文件标签",
    );
    assert!(file_tab.closable);
    let tab_id = file_tab.id.clone();

    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: tab_id.clone(),
    });
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::ActivateFileTab { path } if path == "/repo/src/main.rs")),
        "切到文件标签要重新读该文件：{effects:?}"
    );
    let tree = view.render();
    let (_, selected) = center_tabs(&tree);
    assert_eq!(selected, tab_id);
}

#[test]
fn reset_layout_closes_dynamic_tabs_and_persists_the_default() {
    let mut view = fixture();
    let effects = view.handle(click("sidebar-reset-layout"));
    assert!(
        effects.contains(&Effect::ResetLayout),
        "重置布局必须落到 daemon 才能清掉持久化版式：{effects:?}"
    );
    let tree = view.render();
    let (tabs, selected) = center_tabs(&tree);
    assert!(tabs.iter().all(|tab| !tab.closable), "动态标签已清空");
    assert_eq!(selected, "center-tab-conversation");
}

#[test]
fn imported_session_shows_source_state_and_continue_semantics() {
    let mut view = fixture();
    let mut imported = sessions();
    if let Some(session) = imported.first_mut() {
        session.status = SessionStatus::Idle;
        session.imported = true;
        session.history_alive = false;
        session.resumable = false;
    }
    view.apply(ViewUpdate::Sessions { sessions: imported });
    let tree = view.render();
    let node = tree_node_id(&tree, "sidebar-session-tree", "修复登录超时");
    let _ = view.handle(UiEvent::TreeNodeSelected {
        id: "sidebar-session-tree".to_string(),
        node_id: node,
    });

    let tree = view.render();
    let text = flat_text(&tree);
    assert!(text.contains("历史回放 · 源已失效"), "{text}");
    assert!(text.contains("续接将用历史种子"), "{text}");

    let mut resumed = sessions();
    if let Some(session) = resumed.first_mut() {
        session.imported = true;
        session.history_alive = true;
        session.resumable = true;
    }
    view.apply(ViewUpdate::Sessions { sessions: resumed });
    let text = flat_text(&view.render());
    assert!(text.contains("历史回放 · 源可用"), "{text}");
    assert!(text.contains("可原地续接"), "{text}");
}

#[test]
fn git_panel_shows_recent_commits() {
    let mut view = fixture();
    view.apply(ViewUpdate::Commits {
        items: vec![
            CommitVm {
                sha: "0123456789abcdef".to_string(),
                short_sha: "0123456".to_string(),
                summary: "修复登录超时".to_string(),
                author: "lhy".to_string(),
                time: "2026-12-06 10:00".to_string(),
            },
            CommitVm {
                sha: "fedcba9876543210".to_string(),
                short_sha: "fedcba9".to_string(),
                summary: "补充单元测试".to_string(),
                author: "alma".to_string(),
                time: "2026-12-05 18:30".to_string(),
            },
        ],
    });
    // 仓库页已从中间区移到右栏，避免与右栏标签重复。
    let _ = view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
    let tree = view.render();
    let text = flat_text(&tree);
    assert!(text.contains("0123456"), "{text}");
    assert!(text.contains("修复登录超时"), "{text}");
    assert!(text.contains("2026-12-06 10:00"), "{text}");
}

/// 会话标签在会话消失后不能留在中间区（否则点开是一个空壳）。
#[test]
fn removed_session_prunes_its_center_tab() {
    let mut view = fixture();
    let tree = view.render();
    let node = tree_node_id(&tree, "sidebar-session-tree", "补充单元测试");
    let _ = view.handle(UiEvent::TreeNodeSelected {
        id: "sidebar-session-tree".to_string(),
        node_id: node,
    });
    let tree = view.render();
    let (tabs, _) = center_tabs(&tree);
    assert!(tabs.iter().any(|tab| tab.closable));

    let remaining: Vec<SessionVm> = sessions()
        .into_iter()
        .filter(|session| session.id != "s2")
        .collect();
    view.apply(ViewUpdate::Sessions {
        sessions: remaining,
    });
    let tree = view.render();
    let (tabs, selected) = center_tabs(&tree);
    assert!(
        tabs.iter().all(|tab| !tab.label.contains("补充单元测试")),
        "会话消失后它的标签也要消失"
    );
    assert_eq!(selected, "center-tab-conversation");
}
