//! 第三轮：把验收线列出的 P1 缺口补进 UI。
//!
//! 每条缺口至少一条「数据到达 → 界面出现 → 点击发出正确的意图」用例；
//! 每个新 `ViewUpdate` 至少一次 `validate()`，保证新页面不会因为一个悬空的
//! `selected` 或超长表格被宿主整棵拒绝。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{
    AgentsView, AutomationRunVm, BranchVm, CustomAgentVm, DelegationVm, Effect, FileTabVm,
    TodoStatus, TodoVm, UiEvent, ViewUpdate, WorkspaceVm,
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

fn textarea(id: &str, value: &str) -> UiEvent {
    UiEvent::InputChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

fn select(id: &str, value: &str) -> UiEvent {
    UiEvent::SelectChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

fn open_tab(view: &mut AgentsView, area: &str, tab: &str) {
    let effects = view.handle(UiEvent::TabSelected {
        id: area.to_string(),
        tab_id: tab.to_string(),
    });
    assert!(effects.is_empty(), "切标签不该有副作用");
}

/// 打开设置弹窗并切到某个分区。
///
/// 设置页既可以是独立页面，也可以叠成模态；模态这一版里「设置体 + 弹窗」同树，
/// 断言恢复确认框时不用渲染两次。
fn open_settings(view: &mut AgentsView, tab: &str) {
    let effects = view.handle(click("sidebar-settings"));
    assert_eq!(effects, vec![Effect::OpenSettings]);
    open_tab(view, "settings-tabs", tab);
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

fn workspace(id: &str, name: &str, split: f64, bottom: f64, tabs: &[&str]) -> WorkspaceVm {
    WorkspaceVm {
        id: id.to_string(),
        name: name.to_string(),
        root_path: format!("/Users/dev/{name}"),
        default_agent: "claude-code".to_string(),
        split_ratio: split,
        bottom_ratio: bottom,
        open_tabs: tabs.iter().map(|path| path.to_string()).collect(),
    }
}

// ───────────────────────── 布局恢复 ─────────────────────────

#[test]
fn workspaces_restore_both_split_ratios() {
    let mut view = fixture();
    view.apply(ViewUpdate::Workspaces {
        workspaces: vec![
            workspace("w1", "melody-alpha", 0.6, 0.3, &[]),
            workspace("w2", "melody-agents", 0.5, 0.5, &[]),
        ],
    });
    let tree = rendered(&view);
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { ratio, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    assert!((ratio - 0.7).abs() < 0.001, "底部占比 0.3 → 主区 0.7");
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { first, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    let ViewNode::Split { ratio, .. } = some(find(first, "content-hsplit"), "三栏 Split") else {
        panic!("三栏必须是 Split");
    };
    assert!((ratio - 0.6).abs() < 0.001, "中间区占比应恢复成 0.6");
}

#[test]
fn switching_workspace_restores_its_own_layout() {
    let mut view = fixture();
    view.apply(ViewUpdate::Workspaces {
        workspaces: vec![
            workspace("w1", "melody-alpha", 0.6, 0.3, &[]),
            workspace("w2", "melody-agents", 0.8, 0.15, &[]),
        ],
    });
    // 先切到 w2，再切回 w1：两次都应该落在各自保存的比例上。
    view.handle(select("sidebar-workspace-select", "w2"));
    let tree = rendered(&view);
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { ratio, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    assert!((ratio - 0.85).abs() < 0.001, "w2 的底部占比 0.15 → 0.85");
    let ViewNode::Split { first, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    let ViewNode::Split { ratio, .. } = some(find(first, "content-hsplit"), "三栏 Split") else {
        panic!("三栏必须是 Split");
    };
    assert!((ratio - 0.8).abs() < 0.001);

    view.handle(select("sidebar-workspace-select", "w1"));
    let tree = rendered(&view);
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { first, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    let ViewNode::Split { ratio, .. } = some(find(first, "content-hsplit"), "三栏 Split") else {
        panic!("三栏必须是 Split");
    };
    assert!((ratio - 0.6).abs() < 0.001, "切回 w1 应恢复 0.6");
}

#[test]
fn zero_ratios_mean_unset_and_never_collapse_the_layout() {
    let mut view = fixture();
    // 老数据没有这两列：0.0 不能被当成合法比例。
    view.apply(ViewUpdate::Workspaces {
        workspaces: vec![workspace("w1", "melody-alpha", 0.0, 0.0, &[])],
    });
    let tree = rendered(&view);
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { ratio, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    assert!(
        (ratio - 0.72).abs() < 0.001,
        "0.0 表示未保存，保持默认 0.72"
    );
}

// ───────────────────────── 多文件标签 ─────────────────────────

#[test]
fn file_tabs_update_replaces_the_strip() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-code");
    view.apply(ViewUpdate::FileTabs {
        tabs: vec![
            FileTabVm {
                path: "/repo/src/main.rs".to_string(),
                title: String::new(),
                dirty: true,
            },
            FileTabVm {
                path: "/repo/README.md".to_string(),
                title: "说明".to_string(),
                dirty: false,
            },
        ],
        active: Some("/repo/README.md".to_string()),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("main.rs"), "{text}");
    assert!(text.contains("说明"), "标题优先用 daemon 给的名字");
    assert!(text.contains("·"), "脏标签要带标记");
    // 活动标签用主色按钮，另一个是次要样式。
    match find(&tree, "file-tab-1") {
        Some(ViewNode::Button { style, .. }) => {
            assert_eq!(*style, agents_protocol::ButtonStyle::Primary)
        }
        _ => panic!("找不到第二个标签"),
    }
}

#[test]
fn activating_and_closing_tabs_emit_their_effects() {
    let mut view = fixture();
    view.apply(ViewUpdate::FileTabs {
        tabs: vec![
            FileTabVm {
                path: "/repo/src/main.rs".to_string(),
                title: String::new(),
                dirty: false,
            },
            FileTabVm {
                path: "/repo/README.md".to_string(),
                title: String::new(),
                dirty: false,
            },
        ],
        active: Some("/repo/README.md".to_string()),
    });
    open_tab(&mut view, "right-tabs", "right-tab-code");
    rendered(&view);

    let effects = view.handle(click("file-tab-0"));
    assert_eq!(
        effects,
        vec![Effect::ActivateFileTab {
            path: "/repo/src/main.rs".to_string()
        }]
    );

    let effects = view.handle(click("file-tab-close-1"));
    assert_eq!(
        effects,
        vec![Effect::CloseFileTab {
            path: "/repo/README.md".to_string()
        }],
        "关掉的不是活动标签时不该顺手切内容"
    );
}

#[test]
fn closing_the_last_tab_shows_an_empty_strip() {
    let mut view = fixture();
    view.apply(ViewUpdate::FileTabs {
        tabs: vec![FileTabVm {
            path: "/repo/src/main.rs".to_string(),
            title: String::new(),
            dirty: false,
        }],
        active: Some("/repo/src/main.rs".to_string()),
    });
    open_tab(&mut view, "right-tabs", "right-tab-code");
    rendered(&view);

    let effects = view.handle(click("file-tab-close-0"));
    assert_eq!(
        effects,
        vec![Effect::CloseFileTab {
            path: "/repo/src/main.rs".to_string()
        }]
    );
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("没有打开的文件标签"), "{text}");
    assert!(find(&tree, "file-tab-0").is_none());
}

#[test]
fn file_content_registers_a_tab_and_the_tree_click_opens_one() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-code");
    view.apply(ViewUpdate::FileContent {
        file: agents_ui::OpenFileVm {
            path: "/repo/README.md".to_string(),
            language: "markdown".to_string(),
            content: "# 说明".to_string(),
            dirty: false,
            editable: true,
            notice: String::new(),
            truncated: false,
        },
    });
    let tree = rendered(&view);
    // fixture 已经打开过 main.rs，新的文件追加在后面。
    let tab = some(find(&tree, "file-tab-1"), "内容到达后自动出现的标签");
    match tab {
        ViewNode::Button { tooltip, .. } => {
            assert_eq!(tooltip.as_deref(), Some("/repo/README.md"))
        }
        _ => panic!("标签必须是 Button"),
    }

    let mut fresh = fixture();
    let tree = fresh.render();
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree { nodes, .. } = files else {
        panic!("文件页必须是 Tree");
    };
    let mut stack = vec![&nodes[0]];
    let mut target = None;
    while let Some(node) = stack.pop() {
        if node.label == "README.md" {
            target = Some(node.id.clone());
        }
        for child in &node.children {
            stack.push(child);
        }
    }
    let target = some(target, "README.md 的树节点");
    let effects = fresh.handle(UiEvent::TreeNodeSelected {
        id: "right-file-tree".to_string(),
        node_id: target,
    });
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::OpenFileTab { .. })),
        "点文件必须登记标签：{effects:?}"
    );
}

#[test]
fn file_content_patches_the_tab_strip_in_place() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-code");
    rendered(&view);

    let ops = view.apply(ViewUpdate::FileContent {
        file: agents_ui::OpenFileVm {
            path: "/repo/README.md".to_string(),
            language: "markdown".to_string(),
            content: "# 说明".to_string(),
            dirty: false,
            editable: true,
            notice: String::new(),
            truncated: false,
        },
    });
    assert!(!view.take_full_render(), "内容到达不该退化成整树重发");
    assert!(
        ops.iter().any(|op| matches!(
            op,
            agents_ui::ViewPatchOp::ReplaceNode { id, .. } if id == "right-code-pane"
        )),
        "标签条必须在被替换的代码面板里：{ops:?}"
    );
    let tree = rendered(&view);
    assert!(
        find(&tree, "file-tab-1").is_some(),
        "新文件的标签要立刻出现"
    );
}

#[test]
fn read_only_file_disables_save_and_explains_why() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-code");
    view.apply(ViewUpdate::FileContent {
        file: agents_ui::OpenFileVm {
            path: "/repo/big.txt".to_string(),
            language: "text".to_string(),
            content: "a".repeat(256 * 1024),
            dirty: false,
            editable: false,
            notice: "文件超过 256 KiB，只读展示前 256 KiB".to_string(),
            truncated: true,
        },
    });
    let tree = rendered(&view);
    assert!(
        button_disabled(&tree, "right-save-file"),
        "只读文件的保存按钮必须禁用"
    );
    assert_eq!(
        button_tooltip(&tree, "right-save-file"),
        "文件超过 256 KiB，只读展示前 256 KiB",
        "tooltip 要说明为什么不能保存"
    );
    assert!(
        find(&tree, "right-file-editor").is_none(),
        "只读文件不能出现在可编辑 Textarea 里"
    );
    assert!(
        find(&tree, "right-code-view").is_some(),
        "只读文件要用 code-view 展示"
    );
    let text = flat_text(&tree);
    assert!(
        text.contains("文件超过 256 KiB，只读展示前 256 KiB"),
        "只读原因要在页面上可见：{text}"
    );

    // 即使过期事件把点击送进来，也不能产出保存意图。
    let effects = view.handle(click("right-save-file"));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::SaveFile { .. })),
        "只读时不能发 SaveFile：{effects:?}"
    );
}

#[test]
fn a_failed_open_leaves_the_code_pane_out_of_loading() {
    let mut view = fixture();
    // 默认右抽屉在「文件」页：先点树，再切到代码页观察加载态。
    let tree = rendered(&view);
    // 找到 README.md 的树节点 id（fixture 的文件树里一定存在）。
    let target = {
        let files = some(find(&tree, "right-file-tree"), "文件树");
        let ViewNode::Tree { nodes, .. } = files else {
            panic!("文件页必须是 Tree");
        };
        let mut stack: Vec<&agents_protocol::TreeNode> = nodes.iter().collect();
        let mut target = None;
        while let Some(node) = stack.pop() {
            if node.label == "README.md" {
                target = Some(node.id.clone());
            }
            for child in &node.children {
                stack.push(child);
            }
        }
        some(target, "README.md 的树节点")
    };
    let effects = view.handle(UiEvent::TreeNodeSelected {
        id: "right-file-tree".to_string(),
        node_id: target,
    });
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::OpenFile { .. })),
        "点文件要请求打开：{effects:?}"
    );
    open_tab(&mut view, "right-tabs", "right-tab-code");
    rendered(&view);

    // daemon 拒绝打开（例如超过 5 MiB）：加载态必须结束，代码面板要重绘。
    let ops = view.apply(ViewUpdate::Error {
        message: "文件超过 5 MiB，已拒绝打开".to_string(),
    });
    assert!(
        ops.iter().any(|op| matches!(
            op,
            agents_ui::ViewPatchOp::ReplaceNode { id, .. } if id == "right-code-pane"
        )),
        "打开失败后要把代码面板从骨架屏换回来：{ops:?}"
    );
    let tree = rendered(&view);
    assert!(
        find(&tree, "right-code-view").is_some() || find(&tree, "right-file-editor").is_some(),
        "失败后应回到内容 / 空态，而不是一直停在骨架屏"
    );
}

#[test]
fn file_saved_keeps_the_editor_enabled_and_clears_dirty() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-code");
    view.apply(ViewUpdate::FileContent {
        file: agents_ui::OpenFileVm {
            path: "/repo/src/main.rs".to_string(),
            language: "rust".to_string(),
            content: "fn main() {}\n".to_string(),
            dirty: false,
            editable: true,
            notice: String::new(),
            truncated: false,
        },
    });
    let effects = view.handle(UiEvent::TextareaChanged {
        id: "right-file-editor".to_string(),
        value: "fn main() { /* 改过 */ }\n".to_string(),
    });
    assert!(effects.is_empty(), "输入不该有副作用");
    let tree = rendered(&view);
    assert!(
        !button_disabled(&tree, "right-save-file"),
        "可编辑文件的保存按钮必须可用"
    );
    assert!(flat_text(&tree).contains("未保存"), "改过之后要有脏标记");

    let effects = view.handle(click("right-save-file"));
    assert!(
        matches!(effects.as_slice(), [Effect::SaveFile { .. }]),
        "保存按钮必须发 SaveFile：{effects:?}"
    );
    view.apply(ViewUpdate::FileSaved {
        path: "/repo/src/main.rs".to_string(),
    });
    let tree = rendered(&view);
    assert!(
        !button_disabled(&tree, "right-save-file"),
        "FileSaved 之后必须继续可编辑、可保存"
    );
    assert!(
        !flat_text(&tree).contains("未保存"),
        "FileSaved 之后脏标记要消失"
    );
}

#[test]
fn switching_workspace_rebuilds_tabs_and_reports_missing_files() {
    let mut view = fixture();
    view.apply(ViewUpdate::Workspaces {
        workspaces: vec![
            workspace("w1", "melody-alpha", 0.6, 0.3, &[]),
            workspace(
                "w2",
                "melody-agents",
                0.8,
                0.2,
                &["/repo/src/main.rs", "/repo/gone.rs"],
            ),
        ],
    });
    open_tab(&mut view, "right-tabs", "right-tab-code");
    let effects = view.handle(select("sidebar-workspace-select", "w2"));
    assert_eq!(
        effects,
        vec![Effect::SelectWorkspace {
            id: "w2".to_string()
        }]
    );

    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("main.rs"), "存在的文件要恢复成标签：{text}");
    // 标签条只有一个：`file-tab-1` 不存在，说明 gone.rs 没被塞进来。
    assert!(find(&tree, "file-tab-0").is_some());
    assert!(
        find(&tree, "file-tab-1").is_none(),
        "缺失的文件不能变成标签"
    );
    assert!(text.contains("部分标签未能恢复"), "{text}");
    assert!(text.contains("gone.rs"), "缺失清单要点名：{text}");
}

// ───────────────────────── Git 分支 ─────────────────────────

#[test]
fn branch_list_shows_the_current_branch_and_guards_deletion() {
    let mut view = fixture();
    view.apply(ViewUpdate::BranchList {
        items: vec![
            BranchVm {
                name: "main".to_string(),
                current: true,
            },
            BranchVm {
                name: "feat/ui-p1".to_string(),
                current: false,
            },
        ],
        current: "main".to_string(),
    });
    open_tab(&mut view, "right-tabs", "right-tab-repo");
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("当前分支：main"), "{text}");
    assert!(
        button_disabled(&tree, "repo-branch-delete"),
        "不能删当前分支"
    );
    assert!(
        button_disabled(&tree, "repo-branch-checkout"),
        "已经在当前分支上"
    );
}

#[test]
fn branch_buttons_emit_create_checkout_and_delete() {
    let mut view = fixture();
    view.apply(ViewUpdate::BranchList {
        items: vec![
            BranchVm {
                name: "main".to_string(),
                current: true,
            },
            BranchVm {
                name: "dev".to_string(),
                current: false,
            },
        ],
        current: "main".to_string(),
    });
    open_tab(&mut view, "right-tabs", "right-tab-repo");
    rendered(&view);

    view.handle(input("repo-branch-input", "feat/new"));
    let effects = view.handle(click("repo-branch-create"));
    assert_eq!(
        effects,
        vec![Effect::CreateBranch {
            name: "feat/new".to_string()
        }]
    );

    view.handle(select("repo-branch-select", "dev"));
    let effects = view.handle(click("repo-branch-checkout"));
    assert_eq!(
        effects,
        vec![Effect::CheckoutBranch {
            name: "dev".to_string()
        }]
    );
    // 删除分支也要二次确认：点按钮只开模态。
    let effects = view.handle(click("repo-branch-delete"));
    assert!(effects.is_empty(), "确认前不能发删除意图：{effects:?}");
    assert!(find(&view.render(), "modal-confirm-delete").is_some());
    let effects = view.handle(click("confirm-delete-ok"));
    assert_eq!(
        effects,
        vec![Effect::DeleteBranch {
            name: "dev".to_string()
        }]
    );

    // 选回当前分支：切换/删除都被挡住。
    view.handle(select("repo-branch-select", "main"));
    assert!(view.handle(click("repo-branch-checkout")).is_empty());
    assert!(view.handle(click("repo-branch-delete")).is_empty());
}

// ───────────────────────── 仓库筛选 / 合并方式 ─────────────────────────

#[test]
fn repo_filters_narrow_the_issue_and_pull_tables() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-repo");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("登录页白屏"));

    view.handle(select("repo-filter-state", "closed"));
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("补充集成测试"), "{text}");
    assert!(
        !text.contains("登录页白屏"),
        "已关闭筛选不能出现 open 的议题：{text}"
    );

    view.handle(select("repo-filter-state", "all"));
    view.handle(input("repo-filter-query", "登录"));
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("登录页白屏"), "{text}");
    assert!(!text.contains("补充集成测试"), "{text}");

    // 关键词筛掉所有条目之后，下拉不能还指着一条看不见的记录。
    view.handle(input("repo-filter-query", "绝不存在的关键词"));
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("暂无议题"));
    assert!(view.handle(click("repo-merge-pr")).is_empty());
    let tree = rendered(&view);
    assert!(
        find(&tree, "modal-merge-pr").is_none(),
        "没有可合并的 PR 时不该弹确认"
    );
}

#[test]
fn merging_a_pull_requests_goes_through_a_confirm_modal_with_a_method() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-repo");
    rendered(&view);

    let effects = view.handle(click("repo-merge-pr"));
    assert!(effects.is_empty(), "先弹确认，不直接合并");
    let tree = rendered(&view);
    assert!(find(&tree, "modal-merge-pr").is_some());
    assert!(flat_text(&tree).contains("修复登录超时"));

    view.handle(select("repo-merge-method", "squash"));
    let effects = view.handle(click("repo-merge-confirm"));
    assert_eq!(
        effects,
        vec![Effect::MergePullRequest {
            connection_id: "conn-1".to_string(),
            number: 42,
            method: "squash".to_string(),
        }]
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-merge-pr").is_none(), "确认后关闭弹窗");
}

#[test]
fn cancelling_the_merge_modal_emits_nothing() {
    let mut view = fixture();
    open_tab(&mut view, "right-tabs", "right-tab-repo");
    rendered(&view);
    view.handle(click("repo-merge-pr"));
    let effects = view.handle(click("repo-merge-cancel"));
    assert!(effects.is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-merge-pr").is_none());
}

// ───────────────────────── 看板 ─────────────────────────

#[test]
fn board_column_select_emits_set_board_columns() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-board");
    let tree = rendered(&view);
    let count_columns = |tree: &ViewNode| {
        let mut columns = 0;
        walk_all(tree, &mut |node| {
            if let ViewNode::Box { id: Some(id), .. } = node {
                if id.starts_with("board-column-") {
                    columns += 1;
                }
            }
        });
        columns
    };
    assert_eq!(count_columns(&tree), 4, "默认四列");

    let effects = view.handle(select("board-columns-select", "2"));
    assert_eq!(effects, vec![Effect::SetBoardColumns { columns: 2 }]);
    let tree = rendered(&view);
    assert_eq!(count_columns(&tree), 2, "切到两列后列数必须跟着变");

    // 脏值不许把列数拼成宿主会拒绝的值。
    assert!(view.handle(select("board-columns-select", "9")).is_empty());
}

#[test]
fn board_cards_show_the_running_tool_tokens_and_recent_output() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-board");
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("apply_patch"), "{text}");
    assert!(text.contains("令牌 1.5 万"), "{text}");
    assert!(text.contains("正在改写"), "{text}");
    assert!(text.contains("42%"), "进度条要绑真实 progress：{text}");
}

// ───────────────────────── 自动化 ─────────────────────────

#[test]
fn automation_history_button_requests_and_renders_runs() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    open_tab(&mut view, "center-tabs", "center-tab-automations");
    rendered(&view);

    let effects = view.handle(click("automations-history-0"));
    assert_eq!(
        effects,
        vec![Effect::RefreshAutomationHistory {
            id: "auto-1".to_string()
        }]
    );
    // 还没拿到记录时先给空态，而不是一个空白弹窗。
    let tree = rendered(&view);
    assert!(find(&tree, "modal-automation-history").is_some());
    assert!(flat_text(&tree).contains("还没有运行记录"));

    view.apply(ViewUpdate::AutomationHistory {
        automation_id: "auto-1".to_string(),
        runs: vec![
            AutomationRunVm {
                started_at: 1_764_926_400,
                status: "success".to_string(),
                summary: "12 个用例通过".to_string(),
            },
            AutomationRunVm {
                started_at: 1_764_840_000,
                status: "failure".to_string(),
                summary: "超时".to_string(),
            },
        ],
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("2025-12-05 09:20（UTC）"), "{text}");
    assert!(text.contains("成功"), "状态词要翻成中文：{text}");
    assert!(text.contains("12 个用例通过"), "{text}");

    let effects = view.handle(click("automation-history-close"));
    assert!(effects.is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-automation-history").is_none());
}

#[test]
fn automation_rows_show_the_next_run_time() {
    let mut view = fixture();
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    open_tab(&mut view, "center-tabs", "center-tab-automations");
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("下次运行"), "{text}");
    assert!(text.contains("2025-12-08 01:00（UTC）"), "{text}");
    assert!(
        text.contains("已停用"),
        "停用的自动化不该显示下次运行时刻：{text}"
    );
}

// ───────────────────────── 备份恢复 ─────────────────────────

#[test]
fn restore_backup_needs_a_second_confirmation_and_reports_the_result() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-sync");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("备份与恢复"));
    assert!(
        button_disabled(&tree, "sync-restore-open"),
        "没有路径时不能恢复"
    );

    view.handle(input("sync-restore-path", "/Users/dev/Backups/2026-12-05"));
    let effects = view.handle(click("sync-restore-open"));
    assert!(effects.is_empty(), "先弹确认");
    let tree = rendered(&view);
    assert!(find(&tree, "modal-restore-backup").is_some());
    assert!(flat_text(&tree).contains("覆盖当前数据"));

    let effects = view.handle(click("restore-confirm"));
    assert_eq!(
        effects,
        vec![Effect::RestoreBackup {
            path: "/Users/dev/Backups/2026-12-05".to_string()
        }]
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-restore-backup").is_none());

    view.apply(ViewUpdate::BackupRestored {
        path: "/Users/dev/Backups/2026-12-05".to_string(),
        message: "恢复了 42 个会话".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("恢复了 42 个会话"), "{text}");
    assert!(text.contains("备份已恢复"), "{text}");
}

// ───────────────────────── 自定义 Agent ─────────────────────────

fn custom_agents() -> Vec<CustomAgentVm> {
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
            id: "local-1".to_string(),
            name: "本地小模型".to_string(),
            command: "ollama".to_string(),
            args: "run qwen2.5-coder".to_string(),
            env: "OLLAMA_HOST=127.0.0.1".to_string(),
            builtin: false,
            installed: false,
            version: None,
            capabilities: Vec::new(),
        },
    ]
}

#[test]
fn custom_agents_tables_refresh_from_the_update() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    view.apply(ViewUpdate::CustomAgents {
        items: custom_agents(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("内置预设"), "{text}");
    assert!(text.contains("自定义 Agent"), "{text}");
    assert!(text.contains("Claude Code"), "{text}");
    assert!(text.contains("本地小模型"), "{text}");
    assert!(text.contains("ollama"), "{text}");
    assert!(text.contains("run qwen2.5-coder"), "{text}");
}

#[test]
fn custom_agent_create_test_and_remove_emit_their_effects() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    view.apply(ViewUpdate::CustomAgents {
        items: custom_agents(),
    });
    rendered(&view);

    view.handle(input("custom-agent-name", "本地小模型二号"));
    view.handle(input("custom-agent-command", "llama-server"));
    view.handle(input("custom-agent-args", "--port 8080"));
    view.handle(input("custom-agent-env", "A=1"));
    let effects = view.handle(click("custom-agent-create"));
    assert_eq!(
        effects,
        vec![Effect::CreateCustomAgent {
            name: "本地小模型二号".to_string(),
            command: "llama-server".to_string(),
            args: "--port 8080".to_string(),
            env: "A=1".to_string(),
        }]
    );

    // 第 1 项是内置预设（测试可以，删除不行）；第 2 项才是自定义的。
    let effects = view.handle(click("custom-agent-test-0"));
    assert_eq!(
        effects,
        vec![Effect::TestCustomAgent {
            id: "claude-code".to_string()
        }]
    );
    assert!(view.handle(click("custom-agent-remove-0")).is_empty());
    let effects = view.handle(click("custom-agent-remove-1"));
    assert_eq!(
        effects,
        vec![Effect::RemoveCustomAgent {
            id: "local-1".to_string()
        }]
    );
}

#[test]
fn custom_agent_form_needs_a_name_and_a_command() {
    let mut view = fixture();
    open_settings(&mut view, "settings-tab-agents");
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "custom-agent-create"));

    view.handle(input("custom-agent-name", "只有名字"));
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "custom-agent-create"));

    view.handle(input("custom-agent-command", "only-name"));
    let tree = rendered(&view);
    assert!(!button_disabled(&tree, "custom-agent-create"));
}

// ───────────────────────── Office 预览 ─────────────────────────

fn office_preview(view: &mut AgentsView) {
    view.apply(ViewUpdate::OfficePreview {
        path: "/repo/数据.xlsx".to_string(),
        kind: "excel".to_string(),
        title: "数据".to_string(),
        markdown: None,
        rows: Some(vec![
            vec!["月份".to_string(), "收入".to_string()],
            vec!["1".to_string(), "100".to_string()],
        ]),
        note: String::new(),
        sheets: vec!["汇总".to_string(), "明细".to_string()],
        active_sheet: "汇总".to_string(),
    });
}

#[test]
fn office_sheet_switch_and_system_open_emit_their_effects() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-office");
    office_preview(&mut view);
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("汇总"), "{text}");
    assert!(find(&tree, "office-sheet").is_some(), "多工作表时要有下拉");

    let effects = view.handle(select("office-sheet", "明细"));
    assert_eq!(
        effects,
        vec![Effect::PreviewOfficeSheet {
            path: "/repo/数据.xlsx".to_string(),
            sheet: "明细".to_string(),
        }]
    );

    let effects = view.handle(click("office-open-system"));
    assert_eq!(
        effects,
        vec![Effect::OpenWithSystem {
            path: "/repo/数据.xlsx".to_string()
        }]
    );
}

#[test]
fn office_hides_the_sheet_select_for_single_sheet_documents() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-office");
    view.apply(ViewUpdate::OfficePreview {
        path: "/repo/季度报告.docx".to_string(),
        kind: "word".to_string(),
        title: "季度报告".to_string(),
        markdown: Some("# 结论".to_string()),
        rows: None,
        note: String::new(),
        sheets: vec!["正文".to_string()],
        active_sheet: "正文".to_string(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "office-sheet").is_none());
}

// ───────────────────────── 待办 ─────────────────────────

#[test]
fn a_todo_that_is_not_in_review_cannot_be_merged() {
    let mut view = fixture();
    view.apply(ViewUpdate::Todos {
        todos: vec![TodoVm {
            priority: 1,

            id: "todo-9".to_string(),
            title: "还没审查的改动".to_string(),
            status: TodoStatus::Running,
            agent_id: "claude-code".to_string(),
            worktree_path: "/tmp/wt/todo-9".to_string(),
            diff_summary: "1 个文件 +12 −0".to_string(),
            can_merge: false,
            paused: false,
        }],
    });
    open_tab(&mut view, "center-tabs", "center-tab-board");
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "board-todo-merge-0"));
    assert_eq!(
        button_tooltip(&tree, "board-todo-merge-0"),
        "需进入 review 状态"
    );
    assert!(view.handle(click("board-todo-merge-0")).is_empty());
    assert!(
        flat_text(&tree).contains("1 个文件 +12 −0"),
        "要显示改动摘要"
    );
}

#[test]
fn discarding_a_todo_requires_confirmation_then_emits_discard_todo() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-board");
    rendered(&view);
    // 丢弃会强删 worktree 与分支，先弹二次确认，不再点一下就执行。
    assert!(view.handle(click("board-todo-discard-0")).is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-confirm-delete").is_some());
    let effects = view.handle(click("confirm-delete-ok"));
    assert_eq!(
        effects,
        vec![Effect::DiscardTodo {
            id: "todo-1".to_string()
        }]
    );
}

// ───────────────────────── 委托条 ─────────────────────────

#[test]
fn the_delegation_bar_only_shows_a_running_delegation() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(
        find(&tree, "conv-delegation-bar").is_none(),
        "没有活动委托时不该渲染委托条"
    );

    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(find(&tree, "conv-delegation-bar").is_some());
    assert!(text.contains("委托给 Codex CLI"), "{text}");
    assert!(text.contains("正在读取 src/session.rs"), "{text}");
    assert!(text.contains("40%"), "{text}");
}

#[test]
fn the_delegation_bar_can_steer_and_cancel() {
    let mut view = fixture();
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "conv-delegation-steer").is_some());

    view.handle(input("conv-delegation-steer", "跳过 e2e"));
    let effects = view.handle(click("conv-delegation-steer-send"));
    assert_eq!(
        effects,
        vec![Effect::SteerDelegation {
            task_id: "task-1".to_string(),
            text: "跳过 e2e".to_string(),
        }]
    );

    let effects = view.handle(click("conv-delegation-cancel"));
    assert_eq!(
        effects,
        vec![Effect::CancelDelegation {
            task_id: "task-1".to_string()
        }]
    );
}

// ───────────────────────── 终端状态 ─────────────────────────

#[test]
fn terminal_status_shows_running_then_the_exit_code() {
    let mut view = fixture();
    view.apply(ViewUpdate::TerminalStatus {
        pane_id: "term-1".to_string(),
        running: true,
        exit_code: None,
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("运行中"));

    view.apply(ViewUpdate::TerminalStatus {
        pane_id: "term-1".to_string(),
        running: false,
        exit_code: Some(1),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("已退出（1）"), "{text}");
}

// ───────────────────────── 汇总 ─────────────────────────

#[test]
fn every_p1_surface_renders_a_valid_tree_with_every_modal_open() {
    let mut view = fixture();
    view.apply(ViewUpdate::Workspaces {
        workspaces: vec![workspace(
            "w1",
            "melody-alpha",
            0.65,
            0.2,
            &["/repo/src/main.rs"],
        )],
    });
    view.apply(ViewUpdate::FileTabs {
        tabs: vec![FileTabVm {
            path: "/repo/src/main.rs".to_string(),
            title: String::new(),
            dirty: true,
        }],
        active: Some("/repo/src/main.rs".to_string()),
    });
    view.apply(ViewUpdate::BranchList {
        items: vec![BranchVm {
            name: "main".to_string(),
            current: true,
        }],
        current: "main".to_string(),
    });
    view.apply(ViewUpdate::Automations {
        automations: automations(),
    });
    view.apply(ViewUpdate::CustomAgents {
        items: custom_agents(),
    });
    view.apply(ViewUpdate::Delegations {
        items: delegations(),
    });
    view.apply(ViewUpdate::TerminalStatus {
        pane_id: "term-1".to_string(),
        running: true,
        exit_code: None,
    });
    office_preview(&mut view);

    view.handle(click("repo-merge-pr"));
    view.handle(click("automations-history-0"));
    view.handle(input("sync-restore-path", "/tmp/backup"));
    view.handle(click("sync-restore-open"));
    view.handle(click("automations-edit-0"));

    for tab in [
        "center-tab-conversation",
        "center-tab-board",
        "center-tab-automations",
        "center-tab-repo",
        "center-tab-office",
    ] {
        open_tab(&mut view, "center-tabs", tab);
        let tree = rendered(&view);
        assert!(tree.validate().is_ok());
    }
    for tab in ["right-tab-files", "right-tab-code", "right-tab-repo"] {
        open_tab(&mut view, "right-tabs", tab);
        rendered(&view);
    }
    open_tab(&mut view, "settings-tabs", "settings-tab-agents");
    rendered(&view);
    open_tab(&mut view, "settings-tabs", "settings-tab-sync");
    rendered(&view);
    // 设置弹窗里的两个新分区各渲染一次（弹窗已由上面的 sidebar-settings 打开）。
    open_settings(&mut view, "settings-tab-agents");
    rendered(&view);
}

#[test]
fn new_view_models_tolerate_partial_payloads() -> Result<(), serde_json::Error> {
    let tab: FileTabVm = serde_json::from_str(r#"{"path":"/repo/a.rs"}"#)?;
    assert_eq!(tab.display_title(), "a.rs");
    assert!(!tab.dirty);

    let branch: BranchVm = serde_json::from_str(r#"{"name":"main"}"#)?;
    assert!(!branch.current);

    let run: AutomationRunVm = serde_json::from_str(r#"{"started_at":0,"status":"ok"}"#)?;
    assert!(run.summary.is_empty());

    let agent: CustomAgentVm = serde_json::from_str(r#"{"id":"a1","name":"本地"}"#)?;
    assert!(!agent.builtin);

    let workspace: WorkspaceVm =
        serde_json::from_str(r#"{"id":"w1","name":"仓库","root_path":"/r"}"#)?;
    assert!(workspace.open_tabs.is_empty());
    assert_eq!(workspace.split_ratio, 0.0);

    let update: ViewUpdate = serde_json::from_str(
        r#"{"type":"terminal_status","pane_id":"term-1","running":false,"exit_code":0}"#,
    )?;
    assert!(matches!(
        update,
        ViewUpdate::TerminalStatus {
            exit_code: Some(0),
            ..
        }
    ));
    Ok(())
}

#[test]
fn new_effects_round_trip_through_json() -> Result<(), serde_json::Error> {
    for effect in [
        Effect::DiscardTodo {
            id: "t1".to_string(),
        },
        Effect::CreateBranch {
            name: "feat/x".to_string(),
        },
        Effect::CheckoutBranch {
            name: "main".to_string(),
        },
        Effect::DeleteBranch {
            name: "old".to_string(),
        },
        Effect::OpenFileTab {
            path: "/a.rs".to_string(),
        },
        Effect::ActivateFileTab {
            path: "/a.rs".to_string(),
        },
        Effect::CloseFileTab {
            path: "/a.rs".to_string(),
        },
        Effect::CreateCustomAgent {
            name: "本地".to_string(),
            command: "ollama".to_string(),
            args: "run".to_string(),
            env: "A=1".to_string(),
        },
        Effect::RemoveCustomAgent {
            id: "a1".to_string(),
        },
        Effect::TestCustomAgent {
            id: "a1".to_string(),
        },
        Effect::RestoreBackup {
            path: "/tmp/b".to_string(),
        },
        Effect::RefreshAutomationHistory {
            id: "auto-1".to_string(),
        },
        Effect::PreviewOfficeSheet {
            path: "/x.xlsx".to_string(),
            sheet: "汇总".to_string(),
        },
        Effect::OpenWithSystem {
            path: "/x.pdf".to_string(),
        },
        Effect::SetBoardColumns { columns: 4 },
        Effect::MergePullRequest {
            connection_id: "c1".to_string(),
            number: 7,
            method: "rebase".to_string(),
        },
    ] {
        let encoded = serde_json::to_string(&effect)?;
        let decoded: Effect = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, effect);
    }
    Ok(())
}

// ───────────────────── 对话流里的委托进度卡 ─────────────────────

/// 本会话派出去的一条委托（`parent_session_id` 指向当前活动会话）。
fn session_delegation(parent: Option<&str>, task_id: &str, status: &str) -> DelegationVm {
    DelegationVm {
        session_id: None,

        task_id: task_id.to_string(),
        agent: "Codex CLI".to_string(),
        prompt: "补齐会话解析器的单元测试".to_string(),
        percent: 40,
        message: "正在读取 src/session.rs".to_string(),
        status: status.to_string(),
        depth: 0,
        queue_position: None,
        parent_session_id: parent.map(str::to_string),
    }
}

#[test]
fn conversation_shows_progress_cards_for_this_sessions_delegations() {
    let mut view = fixture();
    let tree = rendered(&view);
    assert!(
        find(&tree, "conv-delegation-cards").is_none(),
        "没有委托时不该渲染卡片区"
    );

    let session_id = some(view.active_session_id(), "夹具里应当有一个活动会话");
    view.apply(ViewUpdate::Delegations {
        items: vec![
            session_delegation(Some(session_id), "task-1", "running"),
            session_delegation(None, "task-2", "running"),
            session_delegation(Some("other-session"), "task-3", "done"),
        ],
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(find(&tree, "conv-delegation-cards").is_some());
    assert!(
        find(&tree, "conv-delegation-card-task-1").is_some(),
        "本会话的委托要有卡片：{text}"
    );
    assert!(
        find(&tree, "conv-delegation-card-task-2").is_none(),
        "别的会话 / 无父会话的委托不该出现在本会话的对话流里"
    );
    assert!(find(&tree, "conv-delegation-card-task-3").is_none());
    assert!(text.contains("本会话的子任务"), "{text}");
}

#[test]
fn conversation_cards_steer_and_cancel_by_task_id() {
    let mut view = fixture();
    let session_id = some(view.active_session_id(), "夹具里应当有一个活动会话");
    view.apply(ViewUpdate::Delegations {
        items: vec![
            session_delegation(Some(session_id), "task-1", "running"),
            session_delegation(Some(session_id), "task-2", "running"),
        ],
    });
    rendered(&view);

    view.handle(input("conv-delegation-card-steer-task-2", "换个方向"));
    let effects = view.handle(click("conv-delegation-card-steer-send-task-2"));
    assert_eq!(
        effects,
        vec![Effect::SteerDelegation {
            task_id: "task-2".to_string(),
            text: "换个方向".to_string(),
        }],
        "按 task_id 寻址：引导只能发给输入的那一条"
    );

    let effects = view.handle(click("conv-delegation-card-cancel-task-1"));
    assert_eq!(
        effects,
        vec![Effect::CancelDelegation {
            task_id: "task-1".to_string()
        }]
    );
}

#[test]
fn finished_delegation_card_hides_actions() {
    let mut view = fixture();
    let session_id = some(view.active_session_id(), "夹具里应当有一个活动会话");
    view.apply(ViewUpdate::Delegations {
        items: vec![session_delegation(Some(session_id), "task-1", "done")],
    });
    let tree = rendered(&view);
    assert!(find(&tree, "conv-delegation-card-task-1").is_some());
    assert!(
        find(&tree, "conv-delegation-card-cancel-task-1").is_none(),
        "已结束的委托不该还能取消"
    );
    assert!(flat_text(&tree).contains("已结束"));
}

// ───────────────────── Office 新建 / 编辑工作流 ─────────────────────

#[test]
fn office_new_modal_creates_a_document_with_the_selected_kind() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-office");
    let effects = view.handle(click("office-new"));
    assert!(effects.is_empty(), "打开模态不该有副作用");

    let tree = rendered(&view);
    assert!(find(&tree, "modal-office-new").is_some());
    assert!(find(&tree, "office-new-path").is_some());

    // 换类型会把扩展名一起改掉，用户不用手改路径。
    view.handle(input("office-new-path", "/tmp/报表.docx"));
    view.handle(select("office-new-kind", "xlsx"));
    let tree = rendered(&view);
    // 分隔符由平台决定（Windows 上 `Path` 会把 `/` 归一成 `\\`），这里只钉住扩展名。
    match some(find(&tree, "office-new-path"), "路径输入框") {
        ViewNode::Input { value, .. } => {
            assert!(
                value.ends_with("报表.xlsx"),
                "换类型要同步改扩展名：{value}"
            );
            assert!(!value.contains(".docx"), "旧扩展名要消失：{value}");
        }
        _ => panic!("路径必须是 Input"),
    }

    view.handle(input("office-new-title", "季度报表"));
    view.handle(textarea("office-new-body", "月份,收入\n一月,1200"));
    let effects = view.handle(click("office-new-create"));
    match effects.as_slice() {
        [Effect::CreateOfficeDocument {
            path,
            kind,
            title,
            body,
        }] => {
            assert!(path.ends_with("报表.xlsx"), "{path}");
            assert_eq!(kind, "xlsx");
            assert_eq!(title, "季度报表");
            assert_eq!(body, "月份,收入\n一月,1200");
        }
        other => panic!("应只发一个创建效果：{other:?}"),
    }
    assert!(
        find(&rendered(&view), "modal-office-new").is_none(),
        "提交后模态要收起"
    );
}

#[test]
fn office_new_modal_rejects_mismatched_extension_and_empty_content() {
    let mut view = fixture();
    open_tab(&mut view, "center-tabs", "center-tab-office");
    view.handle(click("office-new"));
    view.handle(input("office-new-path", "/tmp/文档.docx"));
    // 只有路径、没有内容：创建按钮必须禁用，点了也没效果。
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "office-new-create"));
    assert!(view.handle(click("office-new-create")).is_empty());

    // 有内容但扩展名与类型不符：同样不提交。
    view.handle(input("office-new-title", "标题"));
    view.handle(select("office-new-kind", "xlsx"));
    // 换类型会把路径改成 .xlsx，这里再手动改回不一致的扩展名。
    view.handle(input("office-new-path", "/tmp/文档.docx"));
    let tree = rendered(&view);
    assert!(
        button_disabled(&tree, "office-new-create"),
        "扩展名与类型不一致时不能提交"
    );
    assert!(view.handle(click("office-new-create")).is_empty());
}

#[test]
fn office_editor_only_appears_for_writable_office_formats() {
    let mut view = fixture();
    view.apply(ViewUpdate::OfficePreview {
        path: "/tmp/合同.docx".to_string(),
        kind: "word".to_string(),
        title: "合同".to_string(),
        markdown: Some("第一段".to_string()),
        rows: None,
        note: String::new(),
        sheets: Vec::new(),
        active_sheet: String::new(),
    });
    open_tab(&mut view, "center-tabs", "center-tab-office");
    let tree = rendered(&view);
    assert!(find(&tree, "office-editor").is_some());
    assert!(find(&tree, "office-edit-mode").is_some());

    view.handle(textarea("office-edit-body", "追加的一段"));
    let effects = view.handle(click("office-edit-apply"));
    assert_eq!(
        effects,
        vec![Effect::EditOfficeDocument {
            path: "/tmp/合同.docx".to_string(),
            kind: "docx".to_string(),
            mode: "append".to_string(),
            body: "追加的一段".to_string(),
        }]
    );

    // PDF 不可写：编辑区整个消失。
    view.apply(ViewUpdate::OfficePreview {
        path: "/tmp/说明.pdf".to_string(),
        kind: "pdf".to_string(),
        title: "说明".to_string(),
        markdown: Some("正文".to_string()),
        rows: None,
        note: String::new(),
        sheets: Vec::new(),
        active_sheet: String::new(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "office-editor").is_none(), "PDF 不该出现编辑区");
}
