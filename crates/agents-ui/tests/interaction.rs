//! 交互契约：每一个可点控件都必须产出**语义正确**的 `Effect`。
//!
//! 这里不渲染宿主，只验证「事件 → 意图」这一段：状态机收到 `UiEvent` 后应该让
//! daemon 去做什么。副作用有没有真的发生，不属于 UI 的职责。

mod common;

use agents_ui::{Effect, SettingValue, UiEvent, ViewNode, ViewUpdate};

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

fn input(id: &str, value: &str) -> UiEvent {
    UiEvent::InputChanged {
        id: id.to_string(),
        value: value.to_string(),
    }
}

#[test]
fn new_session_uses_the_active_workspace_and_agent() {
    let mut view = fixture();
    let effects = view.handle(click("sidebar-new-session"));
    assert_eq!(
        effects,
        vec![Effect::CreateSession {
            workspace_id: "w1".to_string(),
            agent_id: "claude-code".to_string(),
        }]
    );
}

#[test]
fn clicking_a_session_in_the_tree_selects_it() {
    let mut view = fixture();
    let tree = view.render();
    let node = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = node else {
        panic!("会话列表必须是 Tree");
    };
    let target = nodes[0]
        .children
        .iter()
        .find(|child| child.label.contains("补充单元测试"))
        .map(|child| child.id.clone());
    let target = some(target, "s2 的树节点");

    let effects = view.handle(UiEvent::TreeNodeSelected {
        id: "sidebar-session-tree".to_string(),
        node_id: target,
    });
    assert_eq!(
        effects,
        vec![Effect::SelectSession {
            id: "s2".to_string()
        }]
    );
    assert_eq!(view.active_session_id(), Some("s2"));
    // 切换会话后，输入区的 Agent 跟着切到该会话的 Agent。
    assert_eq!(view.composer().agent, "codex");
}

#[test]
fn tab_selection_only_changes_local_state() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-board".to_string(),
    });
    assert!(effects.is_empty());
    let tree = view.render();
    assert!(
        find(&tree, "board-column-todo").is_some(),
        "切到看板后应渲染多列看板"
    );
}

#[test]
fn composer_submit_emits_send_prompt_with_composer_settings() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::ComposerSubmitted {
        id: "composer".to_string(),
        value: "帮我把超时改成 30 秒".to_string(),
    });
    assert_eq!(
        effects,
        vec![Effect::SendPrompt {
            session_id: "s1".to_string(),
            text: "帮我把超时改成 30 秒".to_string(),
            attachments: Vec::new(),
            model: "default".to_string(),
            reasoning: "medium".to_string(),
            mode: "agent".to_string(),
        }]
    );
    // 发送/停止由宿主 MentionInput 自带，插件只多一个「引导」。
    let tree = view.render();
    assert!(find(&tree, "composer-send").is_none());
    assert!(find(&tree, "composer-steer").is_some());
    assert!(find(&tree, "composer-cancel").is_none());
}

#[test]
fn submitting_the_composer_sends_the_typed_text() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::ComposerSubmitted {
        id: "composer".to_string(),
        value: "看看 CI 为什么红".to_string(),
    });
    match effects.as_slice() {
        [Effect::SendPrompt {
            session_id, text, ..
        }] => {
            assert_eq!(session_id, "s1");
            assert_eq!(text, "看看 CI 为什么红");
        }
        other => panic!("应产生 SendPrompt，实际：{other:?}"),
    }
}

#[test]
fn while_busy_sending_steers_and_cancel_aborts() {
    let mut view = fixture();
    let first = view.handle(UiEvent::ComposerSubmitted {
        id: "composer".to_string(),
        value: "第一轮".to_string(),
    });
    assert!(matches!(first.as_slice(), [Effect::SendPrompt { .. }]));

    view.handle(input("composer", "顺便看下内存"));
    let steered = view.handle(click("composer-steer"));
    assert_eq!(
        steered,
        vec![Effect::Steer {
            session_id: "s1".to_string(),
            text: "顺便看下内存".to_string(),
        }]
    );

    let cancelled = view.handle(UiEvent::ComposerCancelled {
        id: "composer".to_string(),
    });
    assert_eq!(
        cancelled,
        vec![Effect::CancelTurn {
            session_id: "s1".to_string()
        }]
    );
}

#[test]
fn approval_options_map_to_permission_effects() {
    let mut view = fixture();
    view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });

    let tree = view.render();
    must(tree.validate());
    assert!(find(&tree, "modal-approval").is_some());

    // 第二个选项（下标 1）走「总是允许」。
    let effects = view.handle(click("approval-option-1"));
    assert_eq!(
        effects,
        vec![Effect::ApprovePermission {
            session_id: "s1".to_string(),
            request_id: "req-1".to_string(),
            option_id: "allow-always".to_string(),
        }]
    );

    let mut view = fixture();
    view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });
    let effects = view.handle(click("approval-reject"));
    assert_eq!(
        effects,
        vec![Effect::RejectPermission {
            session_id: "s1".to_string(),
            request_id: "req-1".to_string(),
        }]
    );
}

#[test]
fn mention_query_and_selection_stay_consistent() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::MentionQuery {
        id: "composer".to_string(),
        trigger: "@".to_string(),
        query: "ma".to_string(),
    });
    assert_eq!(
        effects,
        vec![Effect::QueryMentions {
            trigger: "@".to_string(),
            query: "ma".to_string(),
        }]
    );

    let effects = view.handle(UiEvent::MentionSelected {
        id: "composer".to_string(),
        value: "@main.rs".to_string(),
    });
    assert!(effects.is_empty(), "选中提及项只是改本地文本");

    // 渲染出来的 MentionInput 值必须与状态一致（不能出现「选中了但输入框还是旧值」）。
    view.handle(input("composer", "@main.rs"));
    let tree = view.render();
    let input_node = some(find(&tree, "composer"), "输入框");
    let ViewNode::MentionInput {
        value,
        submit_on_enter,
        ..
    } = input_node
    else {
        panic!("composer 必须是 MentionInput");
    };
    assert_eq!(value, "@main.rs");
    assert!(*submit_on_enter);
}

#[test]
fn workspace_select_switches_workspace() {
    let mut view = fixture();
    let effects = view.handle(select("sidebar-workspace-select", "w2"));
    assert_eq!(
        effects,
        vec![Effect::SelectWorkspace {
            id: "w2".to_string()
        }]
    );
    let tree = view.render();
    must(tree.validate());
}

#[test]
fn new_workspace_modal_collects_name_and_path() {
    let mut view = fixture();
    let effects = view.handle(click("sidebar-new-workspace"));
    assert!(effects.is_empty(), "打开模态不该直接建工作区");

    let tree = view.render();
    must(tree.validate());
    assert!(find(&tree, "modal-new-workspace").is_some());

    view.handle(input("workspace-name", "melody-plugin-notes"));
    view.handle(input("workspace-root", "/Users/dev/notes"));
    let effects = view.handle(click("workspace-create"));
    assert_eq!(
        effects,
        vec![Effect::CreateWorkspace {
            name: "melody-plugin-notes".to_string(),
            root_path: "/Users/dev/notes".to_string(),
        }]
    );
    // 创建后模态关闭。
    let tree = view.render();
    assert!(find(&tree, "modal-new-workspace").is_none());
}

#[test]
fn commit_modal_requires_a_message() {
    let mut view = fixture();
    view.handle(click("right-commit-open"));
    let blocked = view.handle(click("commit-confirm"));
    assert!(blocked.is_empty(), "空提交信息不能发 GitCommit");

    view.handle(UiEvent::TextareaChanged {
        id: "commit-message".to_string(),
        value: "修复登录超时".to_string(),
    });
    let effects = view.handle(click("commit-confirm"));
    assert_eq!(
        effects,
        vec![Effect::GitCommit {
            message: "修复登录超时".to_string()
        }]
    );
}

#[test]
fn selecting_a_file_in_the_tree_opens_it() {
    let mut view = fixture();
    let tree = view.render();
    let files = some(find(&tree, "right-file-tree"), "文件树");
    let ViewNode::Tree { nodes, .. } = files else {
        panic!("文件页必须是 Tree");
    };
    let mut stack = vec![&nodes[0]];
    let mut target = None;
    while let Some(node) = stack.pop() {
        if node.label == "main.rs" {
            target = Some(node.id.clone());
        }
        for child in &node.children {
            stack.push(child);
        }
    }
    let target = some(target, "main.rs 的树节点");

    let effects = view.handle(UiEvent::TreeNodeSelected {
        id: "right-file-tree".to_string(),
        node_id: target,
    });
    // 点文件 = 读内容 + 登记标签；两条意图都发给 daemon（标签是「用户刚点了
    // 哪个文件」这件事本身，不该等文件读完才出现）。
    assert_eq!(
        effects,
        vec![
            Effect::OpenFile {
                path: "/repo/src/main.rs".to_string()
            },
            Effect::OpenFileTab {
                path: "/repo/src/main.rs".to_string()
            },
        ]
    );
}

#[test]
fn resolving_a_hunk_reports_the_file_and_choice() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::WidgetEvent {
        id: "right-diff-view".to_string(),
        kind: "diff-view".to_string(),
        event: "resolve_hunk".to_string(),
        payload: serde_json::json!({ "hunk_index": 0, "choice": "theirs" }),
    });
    assert_eq!(
        effects,
        vec![Effect::ResolveHunk {
            path: "/repo/src/main.rs".to_string(),
            hunk_index: 0,
            choice: "theirs".to_string(),
        }]
    );
}

#[test]
fn terminal_buttons_create_and_close_panes() {
    let mut view = fixture();
    let effects = view.handle(click("terminal-new"));
    assert_eq!(effects, vec![Effect::NewTerminal]);

    let effects = view.handle(click("terminal-close"));
    assert_eq!(
        effects,
        vec![Effect::CloseTerminal {
            pane_id: "term-1".to_string()
        }]
    );
    // 本地已经先移除，渲染时不会出现悬空的 Tabs。
    let tree = view.render();
    must(tree.validate());
    assert!(find(&tree, "terminal-tabs").is_none());
}

#[test]
fn editing_a_setting_saves_immediately_without_a_save_button() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::SliderChanged {
        id: "settings-field-max_parallel".to_string(),
        value: 8.0,
    });
    assert_eq!(
        effects,
        vec![Effect::SaveSetting {
            key: "max_parallel".to_string(),
            value: SettingValue::Number(8.0),
        }]
    );

    let tree = view.render();
    assert!(find(&tree, "settings-save").is_none());
    assert!(find(&tree, "settings-reset").is_none());
}

#[test]
fn text_settings_are_saved_on_submit_not_on_every_keystroke() {
    let mut view = fixture();
    assert!(
        view.handle(input("settings-field-default_workspace", "/Users/me/co"))
            .is_empty(),
        "逐字符输入不能触发 SaveSetting"
    );
    let tree = view.render();
    let effects = view.handle(click("settings-save-default_workspace"));
    assert_eq!(
        effects,
        vec![Effect::SaveSetting {
            key: "default_workspace".to_string(),
            value: SettingValue::Text("/Users/me/co".to_string()),
        }],
        "文本输入不应在每次 InputChanged 时落盘，点保存才提交：{}",
        flat_text(&tree)
    );
}

#[test]
fn board_cards_and_todos_emit_their_effects() {
    let mut view = fixture();

    assert_eq!(view.handle(click("board-todo-open")), Vec::<Effect>::new());
    let tree = view.render();
    assert!(find(&tree, "modal-board-todo").is_some());
    view.handle(input("board-todo-title", "补齐会话解析器"));
    view.handle(select("board-todo-priority", "2"));
    let effects = view.handle(click("board-todo-create"));
    assert_eq!(
        effects,
        vec![Effect::CreateTodo {
            workspace_id: "w1".to_string(),
            title: "补齐会话解析器".to_string(),
            prompt: String::new(),
            agent_id: "claude-code".to_string(),
            priority: 2,
        }]
    );
    assert!(find(&view.render(), "modal-board-todo").is_none());

    let effects = view.handle(click("board-todo-run-0"));
    assert_eq!(
        effects,
        vec![Effect::RunTodo {
            id: "todo-1".to_string()
        }]
    );
    let effects = view.handle(click("board-todo-merge-0"));
    assert_eq!(
        effects,
        vec![Effect::MergeTodo {
            id: "todo-1".to_string()
        }]
    );
    let effects = view.handle(click("board-todo-cancel-0"));
    assert_eq!(
        effects,
        vec![Effect::CancelTodo {
            id: "todo-1".to_string()
        }]
    );

    let effects = view.handle(click("board-card-focus-0"));
    assert_eq!(
        effects,
        vec![Effect::SelectSession {
            id: "s1".to_string()
        }]
    );
    let effects = view.handle(click("board-card-cancel-0"));
    assert_eq!(
        effects,
        vec![Effect::CancelTurn {
            session_id: "s1".to_string()
        }]
    );
}

#[test]
fn repo_panel_actions_use_the_connected_repo() {
    let mut view = fixture();

    let effects = view.handle(click("repo-refresh"));
    assert_eq!(
        effects,
        vec![
            Effect::RefreshRepo {
                connection_id: "conn-1".to_string()
            },
            Effect::Refresh {
                what: "git".to_string()
            }
        ]
    );

    // 合并要先弹确认：点按钮本身没有副作用，确认后才带合并方式提交。
    let effects = view.handle(click("repo-merge-pr"));
    assert!(effects.is_empty(), "合并前必须先弹确认");
    let effects = view.handle(click("repo-merge-confirm"));
    assert_eq!(
        effects,
        vec![Effect::MergePullRequest {
            connection_id: "conn-1".to_string(),
            number: 42,
            method: "merge".to_string(),
        }]
    );

    let effects = view.handle(click("repo-open-pr"));
    assert_eq!(
        effects,
        vec![Effect::OpenInBrowser {
            url: "https://example.com/pr/42".to_string()
        }]
    );

    let effects = view.handle(click("repo-issue-to-todo"));
    assert_eq!(
        effects,
        vec![Effect::IssueToTodo {
            connection_id: "conn-1".to_string(),
            number: 7,
        }]
    );
}

#[test]
fn resizing_the_split_round_trips_through_the_ratio() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::SplitResized {
        id: "content-vsplit".to_string(),
        ratio: 0.6,
    });
    // 拖拽结束要把新比例落库：daemon 收到 SaveLayout 后写
    // `workspaces.split_ratio` / `bottom_ratio` 并回填工作区列表。
    assert_eq!(
        effects,
        vec![Effect::SaveLayout {
            split_ratio: 0.72,
            bottom_ratio: 1.0 - 0.6_f32,
        }]
    );

    let tree = view.render();
    let ViewNode::Page { content, .. } = &tree else {
        panic!("根必须是 Page");
    };
    let ViewNode::Split { ratio, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    assert!((*ratio - 0.6).abs() < 0.001, "拖拽后主区占比应为 0.6");
}

#[test]
fn dismissing_the_approval_modal_rejects_the_request() {
    let mut view = fixture();
    view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });
    let effects = view.handle(UiEvent::ModalClosed {
        id: "modal-approval".to_string(),
    });
    assert_eq!(
        effects,
        vec![Effect::RejectPermission {
            session_id: "s1".to_string(),
            request_id: "req-1".to_string(),
        }]
    );
    let tree = view.render();
    assert!(find(&tree, "modal-approval").is_none());
}

#[test]
fn tag_chips_really_filter_the_session_tree() {
    let mut view = fixture();
    // 三个标签（前端 / 紧急 / 重构）各自只挂在一个会话上，所以点任意一个胶囊，
    // 结果都应当恰好剩一个会话 —— 这样断言不依赖标签的排序。
    let effects = view.handle(UiEvent::BoxClick {
        id: "sidebar-tag-0".to_string(),
    });
    assert!(effects.is_empty());

    let tree = view.render();
    must(tree.validate());
    let sessions = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = sessions else {
        panic!("会话树必须是 Tree");
    };
    let labels: Vec<String> = nodes[0]
        .children
        .iter()
        .map(|node| node.label.clone())
        .collect();
    assert_eq!(labels.len(), 1, "只有带该标签的会话应留下：{labels:?}");

    // 再点一次取消筛选。
    view.handle(UiEvent::BoxClick {
        id: "sidebar-tag-0".to_string(),
    });
    let tree = view.render();
    let sessions = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree { nodes, .. } = sessions else {
        panic!("会话树必须是 Tree");
    };
    assert_eq!(nodes[0].children.len(), 2);
}

#[test]
fn filtering_by_a_tag_with_no_sessions_shows_an_explained_empty_state() {
    let mut view = fixture();
    view.handle(UiEvent::BoxClick {
        id: "sidebar-tag-1".to_string(),
    });
    // 标签还在，但把所有会话删掉 → 筛选条件失效，应回落到「暂无会话」。
    view.apply(ViewUpdate::Sessions {
        sessions: Vec::new(),
    });
    let tree = view.render();
    must(tree.validate());
    assert!(flat_text(&tree).contains("暂无会话"));
}

#[test]
fn workspace_diff_and_worktree_cleanup_are_reachable() {
    let mut view = fixture();

    let effects = view.handle(click("sidebar-workspace-remove"));
    assert_eq!(
        effects,
        vec![Effect::RemoveWorkspace {
            id: "w1".to_string()
        }]
    );

    let effects = view.handle(click("right-diff-refresh"));
    assert_eq!(
        effects,
        vec![Effect::GitDiff {
            path: "/repo/src/main.rs".to_string()
        }]
    );

    // 删除 Worktree 必须先弹二次确认，不能点一下就直接删。
    let effects = view.handle(click("board-todo-clean-0"));
    assert!(effects.is_empty(), "确认前不能发删除意图：{effects:?}");
    let tree = view.render();
    assert!(
        find(&tree, "modal-confirm-delete").is_some(),
        "必须弹出删除确认模态"
    );
    let effects = view.handle(click("confirm-delete-ok"));
    assert_eq!(
        effects,
        vec![Effect::RemoveWorktree {
            path: "/tmp/wt/todo-1".to_string()
        }]
    );
}

#[test]
fn code_view_add_to_chat_appends_an_attachment() {
    let mut view = fixture();
    let effects = view.handle(UiEvent::WidgetEvent {
        id: "center-code-view".to_string(),
        kind: "code-view".to_string(),
        event: "add_to_chat".to_string(),
        payload: serde_json::json!({ "path": "src/main.rs", "from": 3, "to": 9 }),
    });
    assert!(effects.is_empty());
    assert_eq!(
        view.composer().attachments,
        vec!["file:src/main.rs:3-9".to_string()]
    );
    let tree = view.render();
    assert!(
        flat_text(&tree).contains("file:src/main.rs:3-9"),
        "附件芯片要出现在输入区"
    );
}

#[test]
fn approval_panel_is_structured_and_shows_the_queue_length() {
    let mut view = fixture();
    view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });
    let mut second = permission();
    second.request_id = "req-2".to_string();
    second.title = "写入 src/main.rs".to_string();
    second.kind = "diff".to_string();
    second.summary = "修改：src/main.rs".to_string();
    view.apply(ViewUpdate::PermissionRequested { request: second });

    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    for expected in [
        "文件改动",
        "写入 src/main.rs",
        "修改：src/main.rs",
        "允许一次",
        "本会话",
        "待审批队列：共 2 条",
    ] {
        assert!(text.contains(expected), "审批详情缺少 {expected}：{text}");
    }

    // 点击的是当前请求（req-2）的选项，队列里的 req-1 不应被误批。
    assert_eq!(
        view.handle(click("approval-option-0")),
        vec![Effect::ApprovePermission {
            session_id: "s1".to_string(),
            request_id: "req-2".to_string(),
            option_id: "allow-once".to_string(),
        }]
    );
    let tree = view.render();
    assert!(flat_text(&tree).contains("执行命令"));
}

#[test]
fn per_file_git_status_actions_are_reachable_from_the_repo_page() {
    let mut view = fixture();
    view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
    view.apply(ViewUpdate::GitStatus {
        status: agents_ui::GitStatusVm {
            branch: "main".to_string(),
            staged: vec![agents_ui::GitFileStatusVm {
                path: "src/main.rs".to_string(),
                status: "M".to_string(),
                ..agents_ui::GitFileStatusVm::default()
            }],
            unstaged: vec![
                agents_ui::GitFileStatusVm {
                    path: "README.md".to_string(),
                    status: "M".to_string(),
                    ..agents_ui::GitFileStatusVm::default()
                },
                agents_ui::GitFileStatusVm {
                    path: "草稿.txt".to_string(),
                    status: "?".to_string(),
                    ..agents_ui::GitFileStatusVm::default()
                },
            ],
        },
    });
    let tree = view.render();
    must(tree.validate());
    for id in [
        "git-stage-all",
        "git-unstage-all",
        "git-file-stage-0",
        "git-file-unstage-0",
        "git-file-discard-0",
    ] {
        assert!(find(&tree, id).is_some(), "仓库页缺少 {id}");
    }
    assert_eq!(
        view.handle(click("git-file-stage-0")),
        vec![Effect::GitStageFile {
            path: "README.md".to_string()
        }]
    );
    assert_eq!(
        view.handle(click("git-file-unstage-0")),
        vec![Effect::GitUnstageFile {
            path: "src/main.rs".to_string()
        }]
    );
    assert_eq!(
        view.handle(click("git-stage-all")),
        vec![Effect::GitStageAll]
    );
    assert_eq!(
        view.handle(click("git-unstage-all")),
        vec![Effect::GitUnstageAll]
    );

    assert!(view.handle(click("git-file-discard-0")).is_empty());
    let tree = view.render();
    assert!(find(&tree, "modal-confirm-delete").is_some());
    assert_eq!(
        view.handle(click("confirm-delete-ok")),
        vec![Effect::GitDiscardFile {
            path: "README.md".to_string()
        }]
    );
}

#[test]
fn conflicted_git_files_cannot_be_discarded_from_the_repo_page() {
    let mut view = fixture();
    view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
    view.apply(ViewUpdate::GitStatus {
        status: agents_ui::GitStatusVm {
            branch: "main".to_string(),
            staged: Vec::new(),
            unstaged: vec![agents_ui::GitFileStatusVm {
                path: "README.md".to_string(),
                status: "U".to_string(),
                conflicted: true,
                ..agents_ui::GitFileStatusVm::default()
            }],
        },
    });
    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    assert!(text.contains("冲突文件请先解决冲突"), "{text}");
    match find(&tree, "git-file-discard-0") {
        Some(ViewNode::Button { disabled, .. }) => assert!(*disabled),
        other => panic!("冲突文件必须渲染禁用按钮：{other:?}"),
    }
    assert!(view.handle(click("git-file-discard-0")).is_empty());
}

#[test]
fn worktree_list_shows_dirty_state_and_removal_goes_through_confirmation() {
    let mut view = fixture();
    view.handle(UiEvent::TabSelected {
        id: "right-tabs".to_string(),
        tab_id: "right-tab-repo".to_string(),
    });
    view.apply(ViewUpdate::Worktrees {
        items: vec![
            agents_ui::WorktreeVm {
                path: "/repo".to_string(),
                branch: "main".to_string(),
                is_main: true,
                dirty: false,
            },
            agents_ui::WorktreeVm {
                path: "/repo/.worktrees/agent-1".to_string(),
                branch: "agents/session-1".to_string(),
                is_main: false,
                dirty: true,
            },
        ],
    });
    let tree = view.render();
    let text = flat_text(&tree);
    assert!(text.contains("主工作区"));
    assert!(text.contains("有未提交改动"));
    assert!(find(&tree, "worktree-open-1").is_some());
    assert!(find(&tree, "worktree-remove-1").is_some());

    assert_eq!(
        view.handle(click("worktree-open-1")),
        vec![Effect::RevealInFileManager {
            path: "/repo/.worktrees/agent-1".to_string()
        }]
    );
    assert!(view.handle(click("worktree-remove-1")).is_empty());
    let tree = view.render();
    assert!(find(&tree, "modal-confirm-delete").is_some());
    assert_eq!(
        view.handle(click("confirm-delete-ok")),
        vec![Effect::RemoveWorktree {
            path: "/repo/.worktrees/agent-1".to_string()
        }]
    );
}
