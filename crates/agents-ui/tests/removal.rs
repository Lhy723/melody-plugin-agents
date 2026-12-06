//! 删除与回落：删掉「当前选中项」之后，树必须仍然合法。
//!
//! 宿主的硬校验里最容易踩的一条是「`selected` 必须存在」。数据是 daemon 删的，
//! 选中状态是 UI 自己记的 —— 两者一旦不同步，整棵树就会被拒。这些用例把它们
//! 钉在一起。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{FileNodeVm, SessionVm, TerminalPaneVm, ViewUpdate};

use common::*;

#[test]
fn removing_the_selected_session_falls_back_to_a_legal_one() {
    let mut view = fixture();
    let tree = view.render();
    must(tree.validate());

    view.apply(ViewUpdate::SessionRemoved {
        id: "s1".to_string(),
    });
    assert_eq!(view.active_session_id(), Some("s2"));

    let tree = view.render();
    must(tree.validate());

    let sidebar_tree = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree {
        nodes, selected, ..
    } = sidebar_tree
    else {
        panic!("会话列表必须是 Tree");
    };
    let selected = some(selected.clone(), "会话树选中项");
    assert!(nodes[0].children.iter().any(|node| node.id == selected));
}

#[test]
fn removing_every_session_shows_the_empty_state() {
    let mut view = fixture();
    view.apply(ViewUpdate::Sessions {
        sessions: Vec::new(),
    });
    assert_eq!(view.active_session_id(), None);

    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    assert!(text.contains("暂无会话"));
    assert!(text.contains("未选择会话"));
}

#[test]
fn removing_the_active_workspace_keeps_the_select_legal() {
    let mut view = fixture();
    view.apply(ViewUpdate::WorkspaceRemoved {
        id: "w1".to_string(),
    });

    let tree = view.render();
    must(tree.validate());
    let select = some(find(&tree, "sidebar-workspace-select"), "工作区下拉");
    let ViewNode::Select {
        options, selected, ..
    } = select
    else {
        panic!("工作区必须是 Select");
    };
    let selected = some(selected.clone(), "工作区选中值");
    assert!(options.iter().any(|option| option.value == selected));
    assert_eq!(selected, "w2");
}

#[test]
fn removing_the_last_workspace_disables_the_select_instead_of_emptying_it() {
    let mut view = fixture();
    view.apply(ViewUpdate::Workspaces {
        workspaces: Vec::new(),
    });

    let tree = view.render();
    must(tree.validate());
    let select = some(find(&tree, "sidebar-workspace-select"), "工作区下拉");
    let ViewNode::Select {
        options,
        selected,
        disabled,
        ..
    } = select
    else {
        panic!("工作区必须是 Select");
    };
    assert!(*disabled, "没有工作区时下拉应禁用");
    assert_eq!(options.len(), 1, "禁用的下拉也要有一个合法占位项");
    assert_eq!(selected.as_deref(), Some("none"));
    // 会话失去归属后仍要显示，不能凭空消失。
    assert!(flat_text(&tree).contains("未归属工作区"));
}

#[test]
fn closing_the_last_terminal_renders_an_empty_state_not_illegal_tabs() {
    let mut view = fixture();
    view.apply(ViewUpdate::TerminalClosed {
        pane_id: "term-1".to_string(),
    });

    let tree = view.render();
    must(tree.validate());
    assert!(
        find(&tree, "terminal-tabs").is_none(),
        "没有 pane 时不能渲染空的 Tabs"
    );
    // 空态不再是一大张卡片，而是一条只带「新建终端」的折叠栏。
    assert!(find(&tree, "terminal-new").is_some());
    assert!(find(&tree, "terminal-clear").is_none());
    assert!(find(&tree, "terminal-close").is_none());
}

#[test]
fn closing_the_active_terminal_reselects_a_surviving_one() {
    let mut view = fixture();
    view.apply(ViewUpdate::TerminalOpened {
        pane: TerminalPaneVm {
            pane_id: "term-2".to_string(),
            title: "zsh 2".to_string(),
            cols: 100,
            rows: 30,
        },
    });
    // 新开的终端会成为当前 pane。
    let tree = view.render();
    let tabs = some(find(&tree, "terminal-tabs"), "终端标签页");
    let ViewNode::Tabs { selected, .. } = tabs else {
        panic!("终端区必须是 Tabs");
    };
    assert_eq!(selected.as_deref(), Some("term-2"));

    view.apply(ViewUpdate::TerminalClosed {
        pane_id: "term-2".to_string(),
    });
    let tree = view.render();
    must(tree.validate());
    let tabs = some(find(&tree, "terminal-tabs"), "终端标签页");
    let ViewNode::Tabs { selected, .. } = tabs else {
        panic!("终端区必须是 Tabs");
    };
    assert_eq!(selected.as_deref(), Some("term-1"));
}

#[test]
fn refreshing_the_tree_drops_a_selection_that_no_longer_exists() {
    let mut view = fixture();
    let tree = view.render();
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree { nodes, .. } = files else {
        panic!("文件页必须是 Tree");
    };
    let mut stack = vec![&nodes[0]];
    let mut main_id = None;
    while let Some(node) = stack.pop() {
        if node.label == "main.rs" {
            main_id = Some(node.id.clone());
        }
        for child in &node.children {
            stack.push(child);
        }
    }
    let main_id = some(main_id, "main.rs 节点");
    view.handle(agents_ui::UiEvent::TreeNodeSelected {
        id: "right-file-tree".to_string(),
        node_id: main_id,
    });

    // 新树里没有 main.rs（文件被删了）。
    view.apply(ViewUpdate::FileTree {
        nodes: vec![FileNodeVm {
            path: "/repo".to_string(),
            label: "repo".to_string(),
            is_dir: true,
            expanded: true,
            children: vec![FileNodeVm {
                path: "/repo/README.md".to_string(),
                label: "README.md".to_string(),
                is_dir: false,
                expanded: false,
                children: Vec::new(),
            }],
        }],
    });

    let tree = view.render();
    must(tree.validate());
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree { selected, .. } = files else {
        panic!("文件页必须是 Tree");
    };
    assert!(selected.is_none(), "被删掉的节点不能继续被选中");
}

#[test]
fn refreshing_the_tree_keeps_the_selection_on_the_same_path() {
    let mut view = fixture();
    let tree = view.render();
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree { nodes, .. } = files else {
        panic!("文件页必须是 Tree");
    };
    let mut stack = vec![&nodes[0]];
    let mut main_id = None;
    while let Some(node) = stack.pop() {
        if node.label == "main.rs" {
            main_id = Some(node.id.clone());
        }
        for child in &node.children {
            stack.push(child);
        }
    }
    view.handle(agents_ui::UiEvent::TreeNodeSelected {
        id: "right-file-tree".to_string(),
        node_id: some(main_id, "main.rs 节点"),
    });

    // 文件树里多了一个文件，节点 id 会整体重排；选中项必须还落在 main.rs 上。
    let mut nodes = file_tree();
    if let Some(root) = nodes.first_mut() {
        root.children.push(FileNodeVm {
            path: "/repo/extra.rs".to_string(),
            label: "extra.rs".to_string(),
            is_dir: false,
            expanded: false,
            children: Vec::new(),
        });
    }
    view.apply(ViewUpdate::FileTree { nodes });

    let tree = view.render();
    must(tree.validate());
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree {
        nodes, selected, ..
    } = files
    else {
        panic!("文件页必须是 Tree");
    };
    let selected = some(selected.clone(), "文件选中项");
    let mut stack = vec![&nodes[0]];
    let mut label = None;
    while let Some(node) = stack.pop() {
        if node.id == selected {
            label = Some(node.label.clone());
        }
        for child in &node.children {
            stack.push(child);
        }
    }
    assert_eq!(label.as_deref(), Some("main.rs"));
}

#[test]
fn removing_a_session_drops_its_messages_and_stops_delta_patching() {
    let mut view = fixture();
    let _ = view.render();
    view.apply(ViewUpdate::SessionRemoved {
        id: "s1".to_string(),
    });
    let _ = view.take_full_render();

    // 会话没了，迟到的增量只能触发整树重发 —— 不能 panic，也不能发无效补丁。
    let ops = view.apply(ViewUpdate::ContentDelta {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        delta: "迟到的增量".to_string(),
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());

    let tree = view.render();
    must(tree.validate());
}

#[test]
fn duplicate_session_ids_do_not_break_the_tree() {
    let mut view = fixture();
    let mut duplicated = sessions();
    if let Some(first) = duplicated.first().cloned() {
        duplicated.push(SessionVm {
            id: first.id.clone(),
            title: "重复 id 的会话".to_string(),
            ..first
        });
    }
    view.apply(ViewUpdate::Sessions {
        sessions: duplicated,
    });
    let tree = view.render();
    must(tree.validate());
}
