//! 实机 GUI 缺陷的回归测试：重绘推送、单弹窗、通知、布局、图标与 Tab 收敛。
//!
//! 这一组用例只走公开 API（`handle` / `apply` / `render`），断言的是「用户点下去
//! 之后宿主真的能收到新画面」，而不是内部字段怎么变。

mod common;

use agents_ui::{AgentsView, Effect, UiEvent, ViewUpdate};

use common::*;

fn click(id: &str) -> UiEvent {
    UiEvent::ButtonClick { id: id.to_string() }
}

fn rendered(view: &AgentsView) -> serde_json::Value {
    let tree = view.render();
    must(tree.validate());
    must(serde_json::to_value(&tree))
}

/// 深度优先收集所有 `"type" == kind` 的节点。
fn collect<'a>(node: &'a serde_json::Value, kind: &str, out: &mut Vec<&'a serde_json::Value>) {
    match node {
        serde_json::Value::Object(map) => {
            if map.get("type").and_then(serde_json::Value::as_str) == Some(kind) {
                out.push(node);
            }
            for value in map.values() {
                collect(value, kind, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect(item, kind, out);
            }
        }
        _ => {}
    }
}

fn nodes<'a>(tree: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    let mut out = Vec::new();
    collect(tree, kind, &mut out);
    out
}

fn text_of(tree: &serde_json::Value) -> String {
    tree.to_string()
}

#[test]
fn every_local_event_marks_the_view_dirty() {
    let mut view = fixture();
    assert!(!view.take_full_render(), "夹具应已清掉整树标记");
    let events = vec![
        click("sidebar-board"),
        UiEvent::TabSelected {
            id: "center-tabs".to_string(),
            tab_id: "center-tab-board".to_string(),
        },
        UiEvent::InputChanged {
            id: "sidebar-search".to_string(),
            value: "abc".to_string(),
        },
        UiEvent::SwitchToggled {
            id: "settings-general-auto-start".to_string(),
            value: true,
        },
        UiEvent::SelectChanged {
            id: "composer-mode".to_string(),
            value: "agent".to_string(),
        },
        UiEvent::BoxClick {
            id: "sidebar-tag-some".to_string(),
        },
        UiEvent::ModalClosed {
            id: "modal-settings".to_string(),
        },
        UiEvent::ComposerSubmitted {
            id: "composer".to_string(),
            value: "跑一下测试".to_string(),
        },
    ];
    for event in events {
        let _ = view.handle(event.clone());
        assert!(
            view.take_full_render(),
            "事件 {event:?} 改了本地状态却没请求重绘，宿主画面不会更新"
        );
    }

    // 只读查询不该白白重发整树（候选词每次输入都会触发）。
    let _ = view.handle(UiEvent::MentionQuery {
        id: "composer".to_string(),
        trigger: "@".to_string(),
        query: "ma".to_string(),
    });
    assert!(!view.take_full_render(), "候选词查询不应该整树重绘");
}

#[test]
fn at_most_one_modal_renders_and_modal_closed_redraws() {
    let mut view = fixture();
    let effects = view.handle(click("sidebar-settings"));
    assert_eq!(effects, vec![Effect::OpenSettings]);
    let _ = view.handle(click("sidebar-new-workspace"));
    let _ = view.handle(click("sidebar-new-project"));
    let _ = view.handle(click("sidebar-import-history"));

    let tree = rendered(&view);
    let modals = nodes(&tree, "modal");
    assert_eq!(modals.len(), 1, "任意时刻只允许渲染一个弹窗：{tree:?}");
    assert_eq!(
        modals[0].get("id").and_then(serde_json::Value::as_str),
        Some("modal-import-history"),
        "后打开的弹窗应顶掉先打开的"
    );

    let _ = view.take_full_render();
    let _ = view.handle(UiEvent::ModalClosed {
        id: "modal-import-history".to_string(),
    });
    assert!(view.take_full_render(), "ModalClosed 必须请求重绘");
    let tree = rendered(&view);
    assert!(
        nodes(&tree, "modal").is_empty(),
        "关闭后不应残留弹窗：{tree:?}"
    );
}

#[test]
fn settings_modal_has_no_duplicate_close_button() {
    let mut view = fixture();
    let _ = view.handle(click("sidebar-settings"));
    let tree = rendered(&view);
    let settings = some(tree_modal(&tree, "modal-settings"), "设置弹窗应该渲染出来");
    let text = text_of(settings);
    assert!(
        !text.contains("settings-close"),
        "设置弹窗里不应再有第二个关闭按钮：{text}"
    );
}

fn tree_modal<'a>(tree: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
    nodes(tree, "modal")
        .into_iter()
        .find(|modal| modal.get("id").and_then(serde_json::Value::as_str) == Some(id))
}

#[test]
fn notices_are_deduped_capped_and_dismissable() {
    let mut view = fixture();
    let notice = |title: &str, body: &str| agents_ui::NoticeVm {
        id: String::new(),
        level: agents_ui::NoticeLevel::Warning,
        title: title.to_string(),
        body: body.to_string(),
    };
    view.apply(ViewUpdate::Notifications {
        notices: vec![
            notice("同一条", "同样的正文"),
            notice("同一条", "同样的正文"),
        ],
    });
    view.apply(ViewUpdate::Notifications {
        notices: vec![
            notice("第二条", "b"),
            notice("第三条", "c"),
            notice("第四条", "d"),
        ],
    });
    let tree = rendered(&view);
    let bars: Vec<&serde_json::Value> = nodes(&tree, "box")
        .into_iter()
        .filter(|node| {
            node.get("id")
                .and_then(serde_json::Value::as_str)
                .map(|id| id.starts_with("notice-bar-"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(bars.len(), 2, "顶部最多两条通知：{tree:?}");
    let text = text_of(&tree);
    assert!(text.contains("第三条"), "新通知不能被旧的挤掉：{text}");
    assert!(text.contains("第四条"));

    // 关掉第一条：只剩一条，且必须请求重绘。
    let _ = view.take_full_render();
    let _ = view.handle(click("notice-dismiss-notice-3"));
    assert!(view.take_full_render(), "关闭通知必须重绘");
    let tree = rendered(&view);
    let text = text_of(&tree);
    assert!(!text.contains("第三条"), "被关掉的通知还在：{text}");
    assert!(text.contains("第四条"));
}

#[test]
fn errors_are_reported_once() {
    let mut view = fixture();
    view.apply(ViewUpdate::Error {
        message: "启动 Agent 失败".to_string(),
    });
    let tree = rendered(&view);
    let text = text_of(&tree);
    assert_eq!(
        text.matches("启动 Agent 失败").count(),
        1,
        "同一个错误只应出现一次：{text}"
    );
    assert!(!text.contains("操作失败"), "不应再叠第二条错误横幅：{text}");
}

#[test]
fn composer_has_no_duplicate_send_button_and_hides_tags_without_session() {
    let view = AgentsView::default();
    let tree = rendered(&view);
    let text = text_of(&tree);
    assert!(
        !text.contains("composer-send"),
        "宿主 MentionInput 已自带发送按钮：{text}"
    );
    assert!(!text.contains("composer-cancel"), "停止按钮同样由宿主提供");
    assert!(
        !text.contains("conv-tag-input"),
        "没有选中会话时标签行应整行隐藏"
    );

    let view = fixture();
    let tree = rendered(&view);
    assert!(
        text_of(&tree).contains("conv-tag-input"),
        "选中会话后标签行应回来"
    );
}

#[test]
fn terminal_region_collapses_and_expands() {
    let mut view = AgentsView::default();
    let tree = view.render();
    assert!(
        find(&tree, "content-vsplit").is_none(),
        "没有终端时不应有纵向 Split"
    );
    assert!(
        find(&tree, "terminal-new").is_some(),
        "折叠栏要保留新建入口"
    );
    assert!(
        find(&tree, "terminal-clear").is_none(),
        "没有终端时不该有清屏按钮"
    );
    assert!(
        find(&tree, "terminal-close").is_none(),
        "没有终端时不该有关闭按钮"
    );

    view.apply(ViewUpdate::TerminalOpened {
        pane: terminal("zsh 1", 1),
    });
    let tree = view.render();
    must(tree.validate());
    assert!(
        find(&tree, "content-vsplit").is_some(),
        "有终端时要展开底部面板"
    );
    assert!(find(&tree, "terminal-clear").is_some());

    view.apply(ViewUpdate::TerminalClosed {
        pane_id: "term-1".to_string(),
    });
    let tree = view.render();
    assert!(
        find(&tree, "content-vsplit").is_none(),
        "关掉最后一个终端应折叠回去"
    );
    assert!(find(&tree, "terminal-new").is_some());
}

#[test]
fn every_select_selected_value_exists() {
    let mut view = fixture();
    // 触发一轮下拉与弹窗，确保四个 Select（Agent/模型/思考/模式）都在树里。
    let _ = view.handle(UiEvent::SelectChanged {
        id: "composer-mode".to_string(),
        value: "plan".to_string(),
    });
    let tree = rendered(&view);
    let selects = nodes(&tree, "select");
    assert!(!selects.is_empty(), "对话页应有下拉框");
    for select in selects {
        let Some(selected) = select.get("selected").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let options = some(
            select.get("options").and_then(serde_json::Value::as_array),
            "select 必有 options",
        );
        assert!(
            options.iter().any(|option| {
                option.get("value").and_then(serde_json::Value::as_str) == Some(selected)
            }),
            "select {} 的 selected={selected} 不在选项里：{select:?}",
            select
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?")
        );
    }
}

#[test]
fn center_strip_drops_tabs_that_duplicate_the_right_panel() {
    let view = fixture();
    let tree = rendered(&view);
    let strip = nodes(&tree, "tabs")
        .into_iter()
        .find(|tabs| tabs.get("id").and_then(serde_json::Value::as_str) == Some("center-tabs"));
    let strip = some(strip, "中栏标签条");
    let ids: Vec<&str> = some(
        strip.get("tabs").and_then(serde_json::Value::as_array),
        "tabs 必有列表",
    )
    .iter()
    .filter_map(|tab| tab.get("id").and_then(serde_json::Value::as_str))
    .collect();
    for duplicate in ["center-tab-code", "center-tab-diff", "center-tab-repo"] {
        assert!(
            !ids.contains(&duplicate),
            "{duplicate} 与右栏重复，不该出现在中栏：{ids:?}"
        );
    }
    assert!(ids.contains(&"center-tab-conversation"));
    let selected = some(
        strip.get("selected").and_then(serde_json::Value::as_str),
        "中栏必有选中标签",
    );
    assert!(ids.contains(&selected), "选中项必须仍在列表里：{ids:?}");

    // 右栏那份保持完整。
    let right = nodes(&tree, "tabs")
        .into_iter()
        .find(|tabs| tabs.get("id").and_then(serde_json::Value::as_str) == Some("right-tabs"));
    let right = some(right, "右栏标签条");
    let right_ids: Vec<&str> = some(
        right.get("tabs").and_then(serde_json::Value::as_array),
        "tabs 必有列表",
    )
    .iter()
    .filter_map(|tab| tab.get("id").and_then(serde_json::Value::as_str))
    .collect();
    for id in [
        "right-tab-files",
        "right-tab-code",
        "right-tab-diff",
        "right-tab-repo",
    ] {
        assert!(right_ids.contains(&id), "右栏缺少 {id}：{right_ids:?}");
    }
}

#[test]
fn icons_are_lucide_kebab_case() {
    // 本仓只允许标准 Lucide 名字（宿主对未知名字直接画成拼图）。
    fn icons<'a>(node: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match node {
            serde_json::Value::Object(map) => {
                if let Some(icon) = map.get("icon").and_then(serde_json::Value::as_str) {
                    out.push(icon);
                }
                for value in map.values() {
                    icons(value, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    icons(item, out);
                }
            }
            _ => {}
        }
    }

    let view = fixture();
    let tree = rendered(&view);
    let mut values = Vec::new();
    icons(&tree, &mut values);
    assert!(!values.is_empty(), "夹具里应该有图标");
    for name in values {
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "图标名必须是 kebab-case：{name}"
        );
        for bad in ["trash-2", "git-commit", "arrow-up-circle", "history"] {
            assert_ne!(name, bad, "无效 Lucide 图标名：{name}");
        }
    }
}
