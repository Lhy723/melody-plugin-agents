//! 第五轮：浏览器 DOM / 控制台 / 截图 / CUA 与 MCP 注册表 UI。
//!
//! 每个新 `Effect` 至少一条「操作 → 发出正确意图」的用例；每个新 `ViewUpdate`
//! 至少一次「数据到达 → 界面出现」的用例；再补空态、上限裁剪、非法事件与
//! 全页面 `validate`。

mod common;

use agents_protocol::ViewNode;
use agents_ui::{
    AgentsView, ConsoleEntryVm, DomNodeVm, Effect, McpBackupVm, McpInstallPreviewVm,
    McpRegistryItemVm, ScreenshotVm, UiEvent, ViewUpdate,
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

fn select(id: &str, value: &str) -> UiEvent {
    UiEvent::SelectChanged {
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

fn list_select(id: &str, item_id: &str) -> UiEvent {
    UiEvent::ListItemSelected {
        id: id.to_string(),
        item_id: item_id.to_string(),
    }
}

fn tree_select(id: &str, node_id: &str) -> UiEvent {
    UiEvent::TreeNodeSelected {
        id: id.to_string(),
        node_id: node_id.to_string(),
    }
}

fn subtab(view: &mut AgentsView, tab_id: &str) {
    let effects = view.handle(UiEvent::TabSelected {
        id: "browser-tabs".to_string(),
        tab_id: tab_id.to_string(),
    });
    assert!(effects.is_empty(), "切浏览器子标签不该有副作用");
}

fn open_browser(view: &mut AgentsView) {
    let effects = view.handle(UiEvent::TabSelected {
        id: "center-tabs".to_string(),
        tab_id: "center-tab-browser".to_string(),
    });
    assert!(effects.is_empty(), "切中间标签不该有副作用");
}

fn open_mcp_settings(view: &mut AgentsView) {
    let effects = view.handle(click("sidebar-settings"));
    assert_eq!(effects, vec![Effect::OpenSettings]);
    let effects = view.handle(UiEvent::TabSelected {
        id: "settings-tabs".to_string(),
        tab_id: "settings-tab-mcp".to_string(),
    });
    assert!(effects.is_empty(), "切设置分区不该有副作用");
}

fn rendered(view: &AgentsView) -> ViewNode {
    let tree = view.render();
    must(tree.validate());
    tree
}

fn with_browser(view: &mut AgentsView) {
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: false,
        audit: browser_audit(),
        note: String::new(),
    });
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

fn tree_depth(nodes: &[agents_protocol::TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + tree_depth(&node.children))
        .max()
        .unwrap_or(0)
}

fn tree_node_count(nodes: &[agents_protocol::TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + tree_node_count(&node.children))
        .sum()
}

fn dom_node(id: &str, tag: &str, selector: &str, children: Vec<DomNodeVm>) -> DomNodeVm {
    DomNodeVm {
        id: id.to_string(),
        label: tag.to_string(),
        tag: tag.to_string(),
        css_selector: selector.to_string(),
        text_preview: format!("{tag} 文本"),
        children,
    }
}

// ───────────────────────── 子标签 ─────────────────────────

#[test]
fn browser_subtabs_are_always_legal() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    let tree = rendered(&view);
    let tabs = some(find(&tree, "browser-tabs"), "浏览器子标签");
    let ViewNode::Tabs { tabs, selected, .. } = tabs else {
        panic!("browser-tabs 必须是 Tabs");
    };
    assert_eq!(tabs.len(), 4);
    assert_eq!(selected.as_deref(), Some("browser-subtab-pages"));

    // 非法 id：状态不变，selected 仍然合法。
    view.handle(UiEvent::TabSelected {
        id: "browser-tabs".to_string(),
        tab_id: "browser-subtab-nope".to_string(),
    });
    let tree = rendered(&view);
    let tabs = some(find(&tree, "browser-tabs"), "浏览器子标签");
    let ViewNode::Tabs { selected, .. } = tabs else {
        panic!("browser-tabs 必须是 Tabs");
    };
    assert_eq!(selected.as_deref(), Some("browser-subtab-pages"));

    subtab(&mut view, "browser-subtab-captures");
    let tree = rendered(&view);
    let tabs = some(find(&tree, "browser-tabs"), "浏览器子标签");
    let ViewNode::Tabs { selected, .. } = tabs else {
        panic!("browser-tabs 必须是 Tabs");
    };
    assert_eq!(selected.as_deref(), Some("browser-subtab-captures"));
}

// ───────────────────────── 标签页 ─────────────────────────

#[test]
fn browser_tab_row_selection_emits_browser_select_tab() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    let tree = rendered(&view);
    let list = some(find(&tree, "browser-tab-list"), "标签页列表");
    let ViewNode::List {
        items, selected, ..
    } = list
    else {
        panic!("browser-tab-list 必须是 List");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(selected.as_deref(), Some("browser-tab-item-0"));
    assert!(items[0].title.contains("当前标签"), "{}", items[0].title);
    assert!(items[1].title.contains("后台标签"), "{}", items[1].title);

    let effects = view.handle(list_select("browser-tab-list", "browser-tab-item-1"));
    assert_eq!(
        effects,
        vec![Effect::BrowserSelectTab {
            tab_id: "tab-2".to_string()
        }]
    );
    // 本地高亮立刻移过去。
    let tree = rendered(&view);
    let list = some(find(&tree, "browser-tab-list"), "标签页列表");
    let ViewNode::List { selected, .. } = list else {
        panic!("browser-tab-list 必须是 List");
    };
    assert_eq!(selected.as_deref(), Some("browser-tab-item-1"));
}

#[test]
fn browser_tab_list_ignores_out_of_range_selection() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    assert!(view
        .handle(list_select("browser-tab-list", "browser-tab-item-99"))
        .is_empty());
    let tree = rendered(&view);
    let list = some(find(&tree, "browser-tab-list"), "标签页列表");
    let ViewNode::List { selected, .. } = list else {
        panic!("browser-tab-list 必须是 List");
    };
    assert_eq!(selected.as_deref(), Some("browser-tab-item-0"));
}

// ───────────────────────── DOM 树 ─────────────────────────

#[test]
fn browser_dom_load_select_and_copy_selector() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-dom");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("还没有加载 DOM"));

    let effects = view.handle(click("browser-dom-reload"));
    assert_eq!(
        effects,
        vec![Effect::BrowserLoadDom {
            tab_id: "tab-1".to_string()
        }]
    );

    view.apply(ViewUpdate::BrowserDom {
        tab_id: "tab-1".to_string(),
        nodes: vec![dom_node(
            "root",
            "body",
            "body",
            vec![dom_node("child", "div#main", "#main", Vec::new())],
        )],
        note: "已读取 2 个节点".to_string(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("已读取 2 个节点"));
    let dom = some(find(&tree, "browser-dom-tree"), "DOM 树");
    let ViewNode::Tree {
        nodes, selected, ..
    } = dom
    else {
        panic!("browser-dom-tree 必须是 Tree");
    };
    assert_eq!(nodes.len(), 1);
    assert!(selected.is_none());
    assert!(flat_text(&tree).contains("选择一个节点查看详情"));

    let effects = view.handle(tree_select("browser-dom-tree", "browser-dom-node-1"));
    assert!(effects.is_empty(), "选中节点是纯 UI 状态");
    let tree = rendered(&view);
    let dom = some(find(&tree, "browser-dom-tree"), "DOM 树");
    let ViewNode::Tree { selected, .. } = dom else {
        panic!("browser-dom-tree 必须是 Tree");
    };
    assert_eq!(selected.as_deref(), Some("browser-dom-node-1"));
    assert!(flat_text(&tree).contains("#main"));
    assert!(flat_text(&tree).contains("div#main 文本"));

    let effects = view.handle(click("browser-dom-copy-selector"));
    assert_eq!(
        effects,
        vec![Effect::BrowserCopySelector {
            selector: "#main".to_string()
        }]
    );
}

#[test]
fn browser_dom_overflow_is_trimmed_to_depth_and_node_budget() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-dom");

    // 深度 10 的链：只应展示 8 层。
    let mut deep = dom_node("leaf-10", "span", "span", Vec::new());
    for depth in (1..10).rev() {
        deep = dom_node(
            &format!("node-{depth}"),
            "div",
            &format!(".level-{depth}"),
            vec![deep],
        );
    }
    view.apply(ViewUpdate::BrowserDom {
        tab_id: "tab-1".to_string(),
        nodes: vec![deep],
        note: String::new(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("DOM 树超出展示上限"));
    let dom = some(find(&tree, "browser-dom-tree"), "DOM 树");
    let ViewNode::Tree { nodes, .. } = dom else {
        panic!("browser-dom-tree 必须是 Tree");
    };
    assert!(tree_depth(nodes) <= 8, "深度必须 ≤ 8");
    assert!(tree_node_count(nodes) <= 300, "节点必须 ≤ 300");

    // 350 个兄弟节点（每个带一个孩子）：总节点 700，应裁到 300。
    let wide: Vec<DomNodeVm> = (0..350)
        .map(|index| {
            dom_node(
                &format!("wide-{index}"),
                "div",
                &format!(".wide-{index}"),
                vec![dom_node(
                    &format!("wide-child-{index}"),
                    "span",
                    &format!(".wide-child-{index}"),
                    Vec::new(),
                )],
            )
        })
        .collect();
    view.apply(ViewUpdate::BrowserDom {
        tab_id: "tab-1".to_string(),
        nodes: wide,
        note: String::new(),
    });
    let tree = rendered(&view);
    let dom = some(find(&tree, "browser-dom-tree"), "DOM 树");
    let ViewNode::Tree { nodes, .. } = dom else {
        panic!("browser-dom-tree 必须是 Tree");
    };
    assert_eq!(tree_node_count(nodes), 300);
}

// ───────────────────────── 控制台 ─────────────────────────

#[test]
fn browser_console_filter_refresh_and_clear() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-console");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("没有控制台记录"));

    view.apply(ViewUpdate::BrowserConsole {
        entries: vec![
            ConsoleEntryVm {
                timestamp_ms: 1_764_926_400_000,
                level: "error".to_string(),
                source: "app.js".to_string(),
                message: "未捕获的异常".to_string(),
                url: "https://example.com".to_string(),
                line: 12,
            },
            ConsoleEntryVm {
                timestamp_ms: 1_764_926_401_000,
                level: "warning".to_string(),
                source: String::new(),
                message: "不推荐用的接口".to_string(),
                url: "https://example.com/app.js".to_string(),
                line: 20,
            },
            ConsoleEntryVm {
                timestamp_ms: 1_764_926_402_000,
                level: "info".to_string(),
                source: "app.js".to_string(),
                message: "页面已就绪".to_string(),
                url: String::new(),
                line: 0,
            },
        ],
        note: "共 3 条".to_string(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("共 3 条"));
    assert!(flat_text(&tree).contains("未捕获的异常"));
    assert_eq!(console_rows(&tree), 3);

    view.handle(select("browser-console-level", "error"));
    let tree = rendered(&view);
    assert_eq!(console_rows(&tree), 1);
    assert!(flat_text(&tree).contains("未捕获的异常"));
    assert!(!flat_text(&tree).contains("不推荐用的接口"));

    let effects = view.handle(click("browser-console-refresh"));
    assert_eq!(effects, vec![Effect::BrowserRefreshConsole]);

    let effects = view.handle(click("browser-console-clear"));
    assert_eq!(effects, vec![Effect::BrowserClearConsole]);
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("没有控制台记录"));

    view.apply(ViewUpdate::BrowserConsole {
        entries: Vec::new(),
        note: String::new(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("没有控制台记录"));
}

#[test]
fn console_unknown_level_is_shown_as_other() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-console");
    view.apply(ViewUpdate::BrowserConsole {
        entries: vec![ConsoleEntryVm {
            timestamp_ms: 1_764_926_400_000,
            level: "verbose".to_string(),
            message: "细节".to_string(),
            ..ConsoleEntryVm::default()
        }],
        note: String::new(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("其他"), "{text}");
    assert!(!text.contains("verbose"), "{text}");
}

fn console_rows(tree: &ViewNode) -> usize {
    let mut rows = 0usize;
    walk_all(tree, &mut |node| {
        if let ViewNode::Table {
            headers,
            rows: table,
        } = node
        {
            if headers.first().map(String::as_str) == Some("级别") {
                rows = table.len();
            }
        }
    });
    rows
}

// ───────────────────────── 截图与 CUA ─────────────────────────

#[test]
fn browser_screenshot_capture_select_and_open() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-captures");
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("还没有截图"));

    let effects = view.handle(click("browser-shot-capture"));
    assert_eq!(
        effects,
        vec![Effect::BrowserCaptureScreenshot {
            tab_id: "tab-1".to_string()
        }]
    );

    view.apply(ViewUpdate::BrowserScreenshots {
        items: vec![
            ScreenshotVm {
                path: "/tmp/a.png".to_string(),
                file_name: "a.png".to_string(),
                bytes: 2048,
                taken_at: 1_764_926_400,
            },
            ScreenshotVm {
                path: "/tmp/b.png".to_string(),
                file_name: "b.png".to_string(),
                bytes: 4096,
                taken_at: 1_764_926_460,
            },
        ],
        note: "共 2 张".to_string(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("共 2 张"));
    let list = some(find(&tree, "browser-shot-list"), "截图列表");
    let ViewNode::List {
        items, selected, ..
    } = list
    else {
        panic!("browser-shot-list 必须是 List");
    };
    assert_eq!(items.len(), 2);
    // 列表非空时默认选第一张，「打开」不会一开始就禁用。
    assert_eq!(selected.as_deref(), Some("browser-shot-item-0"));

    let effects = view.handle(click("browser-shot-open"));
    assert_eq!(
        effects,
        vec![Effect::BrowserOpenScreenshot {
            path: "/tmp/a.png".to_string()
        }]
    );

    view.handle(list_select("browser-shot-list", "browser-shot-item-1"));
    let effects = view.handle(click("browser-shot-open"));
    assert_eq!(
        effects,
        vec![Effect::BrowserOpenScreenshot {
            path: "/tmp/b.png".to_string()
        }]
    );
}

#[test]
fn browser_capture_is_disabled_without_a_tab() {
    let mut view = fixture();
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: Vec::new(),
        cua_enabled: false,
        audit: Vec::new(),
        note: String::new(),
    });
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-captures");
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "browser-shot-capture"));
    assert!(view.handle(click("browser-shot-capture")).is_empty());
}

#[test]
fn browser_cua_type_and_key_submit() {
    let mut view = fixture();
    with_browser(&mut view);
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: true,
        audit: Vec::new(),
        note: String::new(),
    });
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-captures");

    let tree = rendered(&view);
    assert!(button_disabled(&tree, "browser-cua-submit"));
    assert!(view.handle(click("browser-cua-submit")).is_empty());

    view.handle(input("browser-cua-text", "你好，世界"));
    let effects = view.handle(click("browser-cua-submit"));
    assert_eq!(
        effects,
        vec![Effect::BrowserCuaType {
            text: "你好，世界".to_string()
        }]
    );

    view.handle(select("browser-cua-action", "key"));
    view.handle(input("browser-cua-key", "Enter"));
    let effects = view.handle(click("browser-cua-submit"));
    assert_eq!(
        effects,
        vec![Effect::BrowserCuaKey {
            key: "Enter".to_string()
        }]
    );
}

#[test]
fn browser_cua_click_and_scroll_submit() {
    let mut view = fixture();
    with_browser(&mut view);
    view.apply(ViewUpdate::BrowserState {
        available: true,
        tabs: browser_tabs(),
        cua_enabled: true,
        audit: Vec::new(),
        note: String::new(),
    });
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-captures");

    view.handle(select("browser-cua-action", "click"));
    view.handle(input("browser-cua-x", "12"));
    view.handle(input("browser-cua-y", "-8"));
    let effects = view.handle(click("browser-cua-submit"));
    assert_eq!(effects, vec![Effect::BrowserCuaClick { x: 12, y: -8 }]);

    // 非法坐标：按钮禁用，过期事件也不能发出意图。
    view.handle(input("browser-cua-y", "abc"));
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "browser-cua-submit"));
    assert!(view.handle(click("browser-cua-submit")).is_empty());

    view.handle(select("browser-cua-action", "scroll"));
    view.handle(input("browser-cua-dy", "-240"));
    let effects = view.handle(click("browser-cua-submit"));
    assert_eq!(effects, vec![Effect::BrowserCuaScroll { dy: -240 }]);
}

#[test]
fn browser_cua_submit_is_blocked_while_computer_use_is_off() {
    let mut view = fixture();
    with_browser(&mut view);
    open_browser(&mut view);
    subtab(&mut view, "browser-subtab-captures");
    // 关闭时表单不渲染，但即使旧事件带着文本回来也不发意图。
    view.handle(input("browser-cua-text", "仍然不该发出"));
    assert!(view.handle(click("browser-cua-submit")).is_empty());

    view.handle(switch("browser-cua", true));
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("输入文本"));
    let effects = view.handle(click("browser-cua-submit"));
    assert_eq!(
        effects,
        vec![Effect::BrowserCuaType {
            text: "仍然不该发出".to_string()
        }]
    );
}

#[test]
fn browser_cua_pending_reuses_the_confirmation_modal() {
    let mut view = fixture();
    with_browser(&mut view);
    view.apply(ViewUpdate::BrowserCuaPending {
        action_id: "cua-click:12,34".to_string(),
        description: "点击登录按钮".to_string(),
    });
    let tree = rendered(&view);
    assert!(find(&tree, "modal-browser-confirm").is_some());
    assert!(flat_text(&tree).contains("点击登录按钮"));

    let effects = view.handle(click("browser-confirm-approve"));
    assert_eq!(
        effects,
        vec![Effect::BrowserConfirmAction {
            action_id: "cua-click:12,34".to_string(),
            approve: true,
        }]
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-browser-confirm").is_none());

    view.apply(ViewUpdate::BrowserCuaPending {
        action_id: "cua-scroll:120".to_string(),
        description: "向下滚动".to_string(),
    });
    view.handle(click("browser-confirm-reject"));
    let effects = view.handle(UiEvent::ModalClosed {
        id: "modal-browser-confirm".to_string(),
    });
    // 拒绝已经关掉模态；Esc 再来一次不能凭空造出第二次回执。
    assert!(effects.is_empty());
}

// ───────────────────────── MCP 注册表 ─────────────────────────

fn registry_item(key: &str, name: &str, installable: bool) -> McpRegistryItemVm {
    McpRegistryItemVm {
        server_key: key.to_string(),
        name: name.to_string(),
        description: "一个用于测试的 MCP Server".to_string(),
        version: "1.0.0".to_string(),
        transport: "stdio".to_string(),
        installable,
        note: String::new(),
    }
}

#[test]
fn mcp_search_and_next_page_emit() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "mcp-registry-search"));
    assert!(
        find(&tree, "mcp-registry-next").is_none(),
        "空结果不显示翻页"
    );

    view.handle(input("mcp-registry-query", "file"));
    let effects = view.handle(click("mcp-registry-search"));
    assert_eq!(
        effects,
        vec![Effect::McpSearch {
            query: "file".to_string(),
            cursor: None,
        }]
    );

    view.apply(ViewUpdate::McpRegistryResults {
        items: vec![
            registry_item("fs", "文件系统", true),
            registry_item("git", "Git", true),
        ],
        next_cursor: Some("page-2".to_string()),
        note: "第 1 页".to_string(),
    });
    let tree = rendered(&view);
    assert!(flat_text(&tree).contains("第 1 页"));
    assert!(flat_text(&tree).contains("文件系统"));
    assert!(!button_disabled(&tree, "mcp-registry-next"));

    let effects = view.handle(click("mcp-registry-next"));
    assert_eq!(
        effects,
        vec![Effect::McpSearch {
            query: "file".to_string(),
            cursor: Some("page-2".to_string()),
        }]
    );

    view.apply(ViewUpdate::McpRegistryResults {
        items: vec![registry_item("search", "搜索", true)],
        next_cursor: None,
        note: "第 2 页".to_string(),
    });
    let tree = rendered(&view);
    // 翻页是追加，不是替换。
    assert!(flat_text(&tree).contains("文件系统"));
    assert!(flat_text(&tree).contains("搜索"));
    assert!(button_disabled(&tree, "mcp-registry-next"));
}

#[test]
fn mcp_search_is_disabled_without_a_query() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "mcp-registry-search"));
    assert!(view.handle(click("mcp-registry-search")).is_empty());
}

#[test]
fn mcp_install_preview_modal_and_confirm() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    view.apply(ViewUpdate::McpRegistryResults {
        items: vec![registry_item("fs", "文件系统", true)],
        next_cursor: None,
        note: String::new(),
    });
    let tree = rendered(&view);
    assert!(!button_disabled(&tree, "mcp-registry-install-0"));

    let effects = view.handle(click("mcp-registry-install-0"));
    assert_eq!(
        effects,
        vec![Effect::McpInstallPreview {
            server_key: "fs".to_string()
        }]
    );

    view.apply(ViewUpdate::McpInstallPreview {
        preview: McpInstallPreviewVm {
            server_key: "fs".to_string(),
            name: "文件系统".to_string(),
            target_path: "/Users/dev/.config/mcp.json".to_string(),
            will_overwrite: true,
            transport: "stdio".to_string(),
            permission_lines: vec!["读取工作区文件".to_string(), "MCP_TOKEN".to_string()],
        },
    });
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-install-preview").is_some());
    let text = flat_text(&tree);
    assert!(text.contains("/Users/dev/.config/mcp.json"));
    assert!(text.contains("会覆盖同名配置"));
    assert!(text.contains("读取工作区文件"));

    let effects = view.handle(click("mcp-registry-install-confirm"));
    assert_eq!(
        effects,
        vec![Effect::McpInstallConfirm {
            server_key: "fs".to_string(),
            name: "文件系统".to_string(),
        }]
    );
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-install-preview").is_none());

    // 取消路径：重新打开预览，点取消只关模态，没有副作用。
    view.handle(click("mcp-registry-install-0"));
    view.apply(ViewUpdate::McpInstallPreview {
        preview: McpInstallPreviewVm {
            server_key: "fs".to_string(),
            name: "文件系统".to_string(),
            target_path: "/tmp/mcp.json".to_string(),
            ..McpInstallPreviewVm::default()
        },
    });
    assert!(view.handle(click("mcp-registry-install-cancel")).is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-install-preview").is_none());
}

#[test]
fn mcp_install_is_disabled_when_not_installable() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    let mut item = registry_item("remote", "远程服务", false);
    item.note = "需要手动配置访问令牌".to_string();
    view.apply(ViewUpdate::McpRegistryResults {
        items: vec![item],
        next_cursor: None,
        note: String::new(),
    });
    let tree = rendered(&view);
    assert!(button_disabled(&tree, "mcp-registry-install-0"));
    assert_eq!(
        button_tooltip(&tree, "mcp-registry-install-0"),
        "需要手动配置访问令牌"
    );
    assert!(view.handle(click("mcp-registry-install-0")).is_empty());
}

#[test]
fn mcp_installed_and_rolled_back_show_results() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    view.apply(ViewUpdate::McpInstalled {
        name: "文件系统".to_string(),
        path: "/tmp/mcp.json".to_string(),
        message: "已写入 1 个 Server".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("已安装 文件系统"));
    assert!(text.contains("已写入 1 个 Server"));

    view.apply(ViewUpdate::McpRolledBack {
        path: "/tmp/backup-1.json".to_string(),
        message: "已恢复".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("已回滚配置"));
    assert!(text.contains("已恢复"));
}

#[test]
fn mcp_rollback_requires_confirmation() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    assert!(view.handle(click("mcp-backup-rollback")).is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-rollback").is_some());

    assert!(view.handle(click("mcp-backup-rollback-cancel")).is_empty());
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-rollback").is_none());

    view.handle(click("mcp-backup-rollback"));
    let effects = view.handle(click("mcp-backup-rollback-confirm"));
    assert_eq!(effects, vec![Effect::McpRollbackLatest]);
    let tree = rendered(&view);
    assert!(find(&tree, "modal-mcp-rollback").is_none());
}

#[test]
fn mcp_backups_refresh_and_recent_time() {
    let mut view = fixture();
    open_mcp_settings(&mut view);
    let effects = view.handle(click("mcp-backup-refresh"));
    assert_eq!(effects, vec![Effect::McpRefreshBackups]);

    // 故意乱序：状态机要按时间倒序排，且只展示最近 20 条。
    let mut items: Vec<McpBackupVm> = (0..25)
        .map(|index| McpBackupVm {
            path: format!("/tmp/backup-{index}.json"),
            file_name: format!("backup-{index}.json"),
            taken_at: 1_764_926_400 + index as i64 * 60,
            bytes: 512 + index as u64,
        })
        .collect();
    items.rotate_left(7);
    view.apply(ViewUpdate::McpBackups {
        items,
        message: "共 25 份备份".to_string(),
    });
    let tree = rendered(&view);
    let text = flat_text(&tree);
    assert!(text.contains("共 25 份备份"));
    // 最新一份是 24 分钟后那个：工具条与表格第一行都能看到它。
    assert!(text.contains("backup-24.json"), "{text}");
    assert_eq!(backup_rows(&tree), 20);
    // 最旧的一批已经被表格裁掉。
    assert!(!text.contains("backup-0.json"), "{text}");
    assert!(!text.contains("backup-4.json"), "{text}");
}

fn backup_rows(tree: &ViewNode) -> usize {
    let mut rows = 0usize;
    walk_all(tree, &mut |node| {
        if let ViewNode::Table {
            headers,
            rows: table,
        } = node
        {
            if headers.first().map(String::as_str) == Some("文件名") {
                rows = table.len();
            }
        }
    });
    rows
}

// ───────────────────────── 兼容旧载荷 ─────────────────────────

#[test]
fn legacy_payloads_without_the_new_fields_still_deserialize() {
    let dom: DomNodeVm = must(serde_json::from_str(r#"{"id":"n1"}"#));
    assert!(dom.children.is_empty());
    let entry: ConsoleEntryVm = must(serde_json::from_str(r#"{"level":"error"}"#));
    assert_eq!(entry.timestamp_ms, 0);
    let shot: ScreenshotVm = must(serde_json::from_str(r#"{"path":"/tmp/a.png"}"#));
    assert_eq!(shot.bytes, 0);
    let item: McpRegistryItemVm = must(serde_json::from_str(r#"{"server_key":"fs"}"#));
    assert!(!item.installable);
    let preview: McpInstallPreviewVm = must(serde_json::from_str(r#"{"server_key":"fs"}"#));
    assert!(!preview.will_overwrite);
    let backup: McpBackupVm = must(serde_json::from_str(r#"{"path":"/tmp/b.json"}"#));
    assert_eq!(backup.bytes, 0);
}

// ───────────────────────── 全页面校验 ─────────────────────────

#[test]
fn every_page_still_validates_with_browser_and_mcp_data() {
    let mut view = fixture();
    with_browser(&mut view);
    view.apply(ViewUpdate::BrowserDom {
        tab_id: "tab-1".to_string(),
        nodes: vec![dom_node("root", "body", "body", Vec::new())],
        note: String::new(),
    });
    view.apply(ViewUpdate::BrowserConsole {
        entries: vec![ConsoleEntryVm {
            timestamp_ms: 1_764_926_400_000,
            level: "log".to_string(),
            message: "你好".to_string(),
            ..ConsoleEntryVm::default()
        }],
        note: String::new(),
    });
    view.apply(ViewUpdate::BrowserScreenshots {
        items: vec![ScreenshotVm {
            path: "/tmp/a.png".to_string(),
            file_name: "a.png".to_string(),
            bytes: 1024,
            taken_at: 1_764_926_400,
        }],
        note: String::new(),
    });
    view.apply(ViewUpdate::McpRegistryResults {
        items: vec![registry_item("fs", "文件系统", true)],
        next_cursor: Some("page-2".to_string()),
        note: String::new(),
    });
    view.apply(ViewUpdate::McpBackups {
        items: vec![McpBackupVm {
            path: "/tmp/b.json".to_string(),
            file_name: "b.json".to_string(),
            taken_at: 1_764_926_400,
            bytes: 256,
        }],
        message: String::new(),
    });

    open_browser(&mut view);
    for tab in [
        "browser-subtab-pages",
        "browser-subtab-dom",
        "browser-subtab-console",
        "browser-subtab-captures",
    ] {
        subtab(&mut view, tab);
        rendered(&view);
    }

    open_mcp_settings(&mut view);
    rendered(&view);
}
