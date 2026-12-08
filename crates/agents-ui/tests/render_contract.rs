//! 渲染契约：结构、空态、上限、纯函数性、id 与选项合法性。
//!
//! 每一条都对着宿主 `ViewNode::validate` 的真实规则写 —— 宿主拒绝整棵树时不会
//! 告诉你「哪一条不合法」，所以这里必须先把规则逐条钉死。

mod common;

use agents_protocol::{ColorToken, SplitDirection, ViewNode};
use agents_ui::{AgentsView, MessageVm, PageId, ToolCallStatus, ToolCallVm, ViewUpdate};

use common::*;

#[test]
fn initial_render_is_a_valid_tree() {
    let view = AgentsView::default();
    let tree = view.render();
    must(tree.validate());
}

#[test]
fn fixture_render_is_a_valid_tree() {
    let view = fixture();
    let tree = view.render();
    must(tree.validate());
}

#[test]
fn root_is_page_and_content_is_the_three_column_split() {
    let view = fixture();
    let tree = view.render();

    let ViewNode::Page {
        sidebar,
        content,
        fill_viewport,
        padding,
        sidebar_width,
        ..
    } = &tree
    else {
        panic!("根节点必须是 Page");
    };
    assert!(sidebar.is_some(), "侧栏不能是 None（三栏骨架的第一栏）");
    assert!(*fill_viewport, "IDE 骨架必须撑满宿主视口");
    assert_eq!(*padding, Some(0.0), "撑满视口后不应再有外框 padding");
    assert_eq!(*sidebar_width, Some(260.0));

    let ViewNode::Split {
        id,
        direction,
        first,
        ..
    } = content.as_ref()
    else {
        panic!("有终端时 content 必须是纵向 Split");
    };
    assert_eq!(id.as_deref(), Some("content-vsplit"));
    assert_eq!(*direction, SplitDirection::Vertical);

    // 顶部导航固定在主区最上方，下面才是可收展的三栏。
    assert!(find(first, "top-nav").is_some(), "必须有顶部导航");
    let ViewNode::Split {
        id: inner_id,
        direction: inner_direction,
        second: drawer,
        ratio,
        ..
    } = some(find(first, "content-hsplit"), "水平三栏 Split")
    else {
        panic!("主区必须有水平 Split");
    };
    assert_eq!(inner_id.as_deref(), Some("content-hsplit"));
    assert_eq!(*inner_direction, SplitDirection::Horizontal);
    assert!((*ratio - 0.72).abs() < 0.001, "默认右抽屉占比 0.28");
    assert!(find(drawer, "right-tabs").is_some());
    assert!(find(first, "center-tabs").is_some());
}

#[test]
fn terminal_second_pane_is_a_prefixed_widget() {
    let view = fixture();
    let tree = view.render();

    let ViewNode::Page { content, .. } = &tree else {
        panic!("根节点必须是 Page");
    };
    let ViewNode::Split { second, .. } = content.as_ref() else {
        panic!("content 必须是 Split");
    };
    // 底部是终端区，终端槽的 pane_id 必须带插件前缀。
    let widget = some(find(second, "terminal-view"), "terminal 槽");
    let ViewNode::Widget { kind, props, .. } = widget else {
        panic!("terminal 必须是 Widget");
    };
    assert_eq!(kind, "terminal");
    assert_eq!(
        props.get("pane_id").and_then(|value| value.as_str()),
        Some("melody.agents:term-1")
    );
}

#[test]
fn empty_state_never_leaves_a_blank_screen() {
    let view = AgentsView::default();
    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    for expected in ["暂无会话", "未选择会话", "没有文件"] {
        assert!(
            text.contains(expected),
            "空态里应有「{expected}」，实际：{text}"
        );
    }
    // 没有终端时底部是一条折叠栏：只保留「终端」标题与「新建终端」。
    assert!(find(&tree, "terminal-new").is_some());
    assert!(find(&tree, "terminal-clear").is_none());
}

#[test]
fn center_tab_selection_is_always_legal() {
    let mut view = fixture();
    for tab in [
        "center-tab-board",
        "center-tab-tokens",
        "center-tab-conversation",
    ] {
        let effects = view.handle(agents_ui::UiEvent::TabSelected {
            id: "center-tabs".to_string(),
            tab_id: tab.to_string(),
        });
        assert!(effects.is_empty(), "纯 UI 切换不该产生副作用");
        let tree = view.render();
        must(tree.validate());
        let tabs = some(find(&tree, "center-tabs"), "center-tabs");
        let ViewNode::Tabs { tabs, selected, .. } = tabs else {
            panic!("center-tabs 必须是 Tabs");
        };
        let selected = some(selected.clone(), "center-tabs 的 selected");
        assert!(
            tabs.iter().any(|spec| spec.id == selected),
            "selected 必须是已存在的标签：{selected}"
        );
    }
}

#[test]
fn virtual_list_drops_the_oldest_message_at_the_cap() {
    let mut view = AgentsView::new(settings(), schema());
    view.apply(ViewUpdate::Workspaces {
        workspaces: workspaces(),
    });
    view.apply(ViewUpdate::Sessions {
        sessions: sessions(),
    });
    let messages: Vec<MessageVm> = (0..2001)
        .map(|index| MessageVm {
            id: format!("m{index}"),
            content: format!("第 {index} 条"),
            ..MessageVm::default()
        })
        .collect();
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages,
    });

    let tree = view.render();
    must(tree.validate());
    let list = some(find(&tree, "messages"), "messages 虚拟列表");
    let ViewNode::VirtualList { children, .. } = list else {
        panic!("消息区必须是 VirtualList");
    };
    assert_eq!(children.len(), 2000, "虚拟列表必须裁到 2000 条");
    assert!(
        find(&tree, "msg-md-m0").is_none(),
        "第 2001 条进入时必须裁掉最旧的那条"
    );
    assert!(find(&tree, "msg-md-m1").is_some());
    assert!(find(&tree, "msg-md-m2000").is_some());
}

#[test]
fn board_page_renders_status_columns() {
    let mut view = fixture();
    view.handle(agents_ui::UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-board".to_string(),
    });
    let tree = view.render();
    must(tree.validate());

    assert!(find(&tree, "board-header").is_some());
    for id in ["board-column-todo", "board-column-running"] {
        assert!(find(&tree, id).is_some(), "看板缺少状态列 {id}");
    }
    assert!(
        find(&tree, "board-load").is_none(),
        "看板已改为真实多列卡片，不应再有旧 Canvas"
    );
}

#[test]
fn tokens_page_has_a_trend_and_a_heatmap() {
    let mut view = fixture();
    view.handle(agents_ui::UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-tokens".to_string(),
    });
    let tree = view.render();
    must(tree.validate());

    for id in ["tokens-trend", "tokens-heatmap"] {
        let canvas = some(find(&tree, id), id);
        let ViewNode::Canvas { commands, .. } = canvas else {
            panic!("{id} 必须是 Canvas");
        };
        assert!(!commands.is_empty());
        assert!(commands.len() <= 4096);
    }
    // 按模型的表格存在。
    let text = flat_text(&tree);
    assert!(text.contains("claude-sonnet"));
}

#[test]
fn settings_page_renders_every_declared_field_kind() {
    let view = fixture();
    let tree = view.render_page(PageId::Settings);
    must(tree.validate());

    // 宿主托管的字段只读展示，不再渲染可编辑表单。
    assert!(find(&tree, "settings-field-general.auto_start").is_none());
    assert!(flat_text(&tree).contains("由宿主应用设置托管"));
    // 插件私有字段仍然是可编辑控件，改完立即落盘。
    assert!(matches!(
        find(&tree, "settings-field-default_workspace"),
        Some(ViewNode::Input { .. })
    ));
    assert!(matches!(
        find(&tree, "settings-field-max_parallel"),
        Some(ViewNode::Slider { .. })
    ));
    assert!(
        find(&tree, "settings-field-git_provider").is_none(),
        "仓库连接由 SQLite 独立管理，设置页不该再有无效控件"
    );
    assert!(matches!(
        find(&tree, "settings-field-board_columns"),
        Some(ViewNode::Slider { .. })
    ));
    assert!(matches!(
        find(&tree, "settings-field-max_delegation_depth"),
        Some(ViewNode::Slider { .. })
    ));
}

#[test]
fn render_is_pure_and_repeatable() {
    let view = fixture();
    let first = view.render();
    let second = view.render();
    assert_eq!(first, second, "同一状态渲染两次必须完全相同");

    let page_a = view.render_page(PageId::Board);
    let page_b = view.render_page(PageId::Board);
    assert_eq!(page_a, page_b);
}

#[test]
fn sidebar_groups_sessions_by_workspace_and_shows_status() {
    let view = fixture();
    let tree = view.render();
    let sidebar_tree = some(find(&tree, "sidebar-session-tree"), "会话树");
    let ViewNode::Tree {
        nodes, selected, ..
    } = sidebar_tree
    else {
        panic!("会话列表必须是 Tree");
    };
    assert_eq!(nodes.len(), 2, "侧栏根级展示全部工作区");
    let group = some(
        nodes.iter().find(|node| node.label == "melody-alpha"),
        "w1 工作区分组",
    );
    assert!(group.id.starts_with("sidebar-group-"));
    assert_eq!(group.children.len(), 2);
    assert_eq!(
        group.children[0].badge.as_deref(),
        Some("运行中"),
        "运行中的会话要在行尾角标标出来"
    );
    let selected = some(selected.clone(), "会话树选中项");
    assert!(group.children.iter().any(|node| node.id == selected));
}

#[test]
fn tool_calls_fold_after_six_and_inline_diffs_are_truncated() {
    let mut view = AgentsView::new(settings(), schema());
    view.apply(ViewUpdate::Workspaces {
        workspaces: workspaces(),
    });
    view.apply(ViewUpdate::Sessions {
        sessions: sessions(),
    });
    let calls: Vec<ToolCallVm> = (0..9)
        .map(|index| ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: format!("c{index}"),
            name: "read_file".to_string(),
            status: ToolCallStatus::Success,
            summary: format!("读取第 {index} 个文件"),
            elapsed_label: "1 毫秒".to_string(),
        })
        .collect();
    view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![MessageVm {
            id: "m-heavy".to_string(),
            content: "正文".to_string(),
            tool_calls: calls,
            inline_diff: Some("a".repeat(100_000)),
            ..MessageVm::default()
        }],
    });

    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    assert!(
        text.contains("另有 3 条工具调用未展开"),
        "超过 6 条工具调用必须折叠（单条消息的卡片上限是 6）"
    );

    let diff_widget = some(find(&tree, "msg-diff-m-heavy"), "内联差异");
    let ViewNode::Widget { props, .. } = diff_widget else {
        panic!("内联差异必须是 Widget");
    };
    let diff = props
        .get("diff")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(diff.contains("差异过长"), "超长差异必须给出截断提示");
    assert!(diff.len() <= 60 * 1024 + 64);
}

#[test]
fn node_ids_are_unique_and_use_the_host_charset() {
    let view = fixture();
    let tree = view.render();
    let mut ids = Vec::new();
    node_ids(&tree, &mut ids);
    assert!(!ids.is_empty());

    let mut seen = std::collections::BTreeSet::new();
    for id in &ids {
        assert!(
            id.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':')),
            "id 含非法字符：{id}"
        );
        assert!(id.len() <= 128, "id 超长：{id}");
        assert!(seen.insert(id.clone()), "id 重复：{id}");
    }
}

#[test]
fn every_select_tabs_and_tree_selection_is_legal() {
    for page in [
        PageId::Conversation,
        PageId::Board,
        PageId::Tokens,
        PageId::Settings,
    ] {
        let view = fixture();
        let tree = view.render_page(page);
        must(tree.validate());

        walk_all(&tree, &mut |node| match node {
            ViewNode::Select {
                id,
                options,
                selected,
                ..
            } => {
                assert!(!options.is_empty(), "{id} 的选项不能为空");
                let mut values = std::collections::BTreeSet::new();
                for option in options {
                    assert!(!option.value.is_empty(), "{id} 的选项 value 不能为空");
                    assert!(
                        values.insert(option.value.clone()),
                        "{id} 的选项 value 重复"
                    );
                }
                if let Some(selected) = selected {
                    assert!(
                        values.contains(selected),
                        "{id} 的 selected 悬空：{selected}"
                    );
                }
            }
            ViewNode::Tabs { id, tabs, selected } => {
                assert!(!tabs.is_empty(), "{id} 至少要有一个标签");
                if let Some(selected) = selected {
                    assert!(
                        tabs.iter().any(|spec| &spec.id == selected),
                        "{id} 的 selected 悬空：{selected}"
                    );
                }
            }
            ViewNode::Tree {
                id,
                nodes,
                selected,
            } => {
                let mut ids = std::collections::BTreeSet::new();
                collect_tree_ids(nodes, &mut ids);
                if let Some(selected) = selected {
                    assert!(ids.contains(selected), "{id} 的 selected 悬空：{selected}");
                }
            }
            ViewNode::Table { headers, rows } => {
                for row in rows {
                    assert_eq!(row.len(), headers.len(), "表格每行列数必须与表头一致");
                }
            }
            _ => {}
        });
    }
}

fn collect_tree_ids(
    nodes: &[agents_protocol::TreeNode],
    out: &mut std::collections::BTreeSet<String>,
) {
    for node in nodes {
        out.insert(node.id.clone());
        collect_tree_ids(&node.children, out);
    }
}

#[test]
fn error_notice_uses_the_danger_tone() {
    let mut view = fixture();
    view.apply(ViewUpdate::Error {
        message: "读取文件失败".to_string(),
    });
    let tree = view.render();
    must(tree.validate());
    // 错误收敛成一条可关闭的横排通知：危险色挂在徽标上，而不是旧的双写横幅。
    let mut tones = Vec::new();
    walk_all(&tree, &mut |node| {
        if let ViewNode::Badge { tone, .. } = node {
            tones.push(*tone);
        }
    });
    assert!(tones.contains(&ColorToken::Danger));
    assert!(flat_text(&tree).contains("读取文件失败"));
    assert!(find(&tree, "center-notices").is_some());
}

// ───────────────────── Token 页筛选与分页 ─────────────────────

fn open_tokens(view: &mut AgentsView) {
    view.handle(agents_ui::UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-tokens".to_string(),
    });
}

#[test]
fn token_filters_emit_a_load_with_the_selected_dimension() {
    let mut view = fixture();
    view.apply(ViewUpdate::TokenSummary { summary: tokens() });
    open_tokens(&mut view);
    let tree = view.render();
    must(tree.validate());

    for id in [
        "tokens-filter-workspace",
        "tokens-filter-agent",
        "tokens-filter-model",
        "tokens-filter-range",
    ] {
        assert!(find(&tree, id).is_some(), "{id} 必须渲染出来");
    }

    // 选工作区：发出带该工作区、页码回到 1 的查询。
    let effects = view.handle(agents_ui::UiEvent::SelectChanged {
        id: "tokens-filter-workspace".to_string(),
        value: "w1".to_string(),
    });
    assert_eq!(
        effects,
        vec![agents_ui::Effect::LoadTokens {
            query: agents_ui::TokenQuery {
                workspace_id: "w1".to_string(),
                page: 1,
                ..agents_ui::TokenQuery::default()
            }
        }]
    );

    // 「全部」占位值翻译回空串（宿主不接受空 value）。
    let effects = view.handle(agents_ui::UiEvent::SelectChanged {
        id: "tokens-filter-workspace".to_string(),
        value: agents_ui::TOKEN_FILTER_ALL.to_string(),
    });
    assert_eq!(
        effects,
        vec![agents_ui::Effect::LoadTokens {
            query: agents_ui::TokenQuery {
                workspace_id: String::new(),
                page: 1,
                ..agents_ui::TokenQuery::default()
            }
        }]
    );
}

#[test]
fn token_pagination_clamps_to_the_real_page_count() {
    let mut view = fixture();
    let mut summary = tokens();
    summary.page = agents_ui::TokenPageVm {
        page: 2,
        page_size: agents_ui::TOKEN_PAGE_SIZE,
        total_rows: 120,
        total_pages: 3,
    };
    summary.filter.workspace_id = "w1".to_string();
    view.apply(ViewUpdate::TokenSummary { summary });
    open_tokens(&mut view);
    let tree = view.render();
    must(tree.validate());
    let text = flat_text(&tree);
    assert!(text.contains("第 2 / 3 页"), "{text}");
    assert!(text.contains("共 120 条"), "{text}");

    let effects = view.handle(agents_ui::UiEvent::ButtonClick {
        id: "tokens-next".to_string(),
    });
    assert_eq!(
        effects,
        vec![agents_ui::Effect::LoadTokens {
            query: agents_ui::TokenQuery {
                workspace_id: "w1".to_string(),
                page: 3,
                ..agents_ui::TokenQuery::default()
            }
        }]
    );

    // 上一页从刚翻到的第 3 页回到第 2 页（不是直接跳回第 1 页）。
    let effects = view.handle(agents_ui::UiEvent::ButtonClick {
        id: "tokens-prev".to_string(),
    });
    assert_eq!(
        effects,
        vec![agents_ui::Effect::LoadTokens {
            query: agents_ui::TokenQuery {
                workspace_id: "w1".to_string(),
                page: 2,
                ..agents_ui::TokenQuery::default()
            }
        }]
    );
}

#[test]
fn token_page_buttons_are_disabled_at_the_edges() {
    let mut view = fixture();
    let mut summary = tokens();
    summary.page = agents_ui::TokenPageVm {
        page: 1,
        page_size: agents_ui::TOKEN_PAGE_SIZE,
        total_rows: 10,
        total_pages: 1,
    };
    view.apply(ViewUpdate::TokenSummary { summary });
    open_tokens(&mut view);
    let tree = view.render();
    must(tree.validate());
    for id in ["tokens-prev", "tokens-next"] {
        match some(find(&tree, id), id) {
            ViewNode::Button { disabled, .. } => assert!(*disabled, "{id} 在边界上要禁用"),
            _ => panic!("{id} 必须是 Button"),
        }
    }
    // 禁用状态下点击不产生查询（页面不会因为一次无效点击重新聚合）。
    let effects = view.handle(agents_ui::UiEvent::ButtonClick {
        id: "tokens-next".to_string(),
    });
    assert!(effects.is_empty(), "{effects:?}");
}

// ───────────────────── 本地服务 token 展示 ─────────────────────

#[test]
fn local_server_token_is_shown_only_while_the_service_runs() {
    let mut view = fixture();
    // 设置页默认停在「通用」；切到「同步」分区才看得到本地服务那一段。
    view.handle(agents_ui::UiEvent::TabSelected {
        id: "settings-tabs".to_string(),
        tab_id: "settings-tab-sync".to_string(),
    });
    let tree = view.render_page(PageId::Settings);
    must(tree.validate());
    match some(find(&tree, "sync-local-server-token"), "token 输入框") {
        ViewNode::Input { value, .. } => {
            assert!(value.is_empty(), "服务未启动时不该显示 token：{value}")
        }
        _ => panic!("token 必须是 Input"),
    }

    view.apply(ViewUpdate::LocalServerToken {
        port: 8790,
        token: "abc123".to_string(),
    });
    let tree = view.render_page(PageId::Settings);
    must(tree.validate());
    match some(find(&tree, "sync-local-server-token"), "token 输入框") {
        ViewNode::Input { value, .. } => {
            assert!(value.contains("8790"), "{value}");
            assert!(value.contains("abc123"), "{value}");
        }
        _ => panic!("token 必须是 Input"),
    }

    view.apply(ViewUpdate::LocalServerToken {
        port: 0,
        token: String::new(),
    });
    let tree = view.render_page(PageId::Settings);
    must(tree.validate());
    match some(find(&tree, "sync-local-server-token"), "token 输入框") {
        ViewNode::Input { value, .. } => assert!(value.is_empty(), "关掉后要清空：{value}"),
        _ => panic!("token 必须是 Input"),
    }
}
