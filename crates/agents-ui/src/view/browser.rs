//! 浏览器页：标签页 / DOM 树 / 控制台 / 截图与 CUA 四个子标签。
//!
//! 检测不到浏览器时页面不能是白板：`标签页` 子标签给一条 `Alert` 说明原因，
//! 再给「重新检测」。打开 URL 在 Computer Use 开启时必须先过确认弹窗（宿主里
//! 那一步会真的代用户操作浏览器）；确认弹窗把 `action_id` 原样展示出来，用户
//! 批准/拒绝回传的都是同一个 id，daemon 侧不会把两次点击配错。
//!
//! 两个协议层的事实决定了这里的实现方式：
//!
//! 1. `Table` 没有行点击事件，所以「选中一行」只能落在 `List` / `Tree` 上；
//! 2. `Tree` 的节点 id、文本长度、嵌套层数与整棵视图树的 id 唯一性都由宿主
//!    校验，所以 DOM 树在这里先做「深度 ≤ 8 / 节点 ≤ 300」的裁剪。

use agents_protocol::{
    ButtonStyle, ColorToken, ControlSize, ListItem, Spacing, TreeNode, ViewNode,
};

use super::*;

impl AgentsView {
    /// 当前活动的浏览器标签页 id（没有 active 标记时回落到第一个）。
    pub(crate) fn active_browser_tab_id(&self) -> Option<String> {
        self.active_browser_tab_index()
            .and_then(|index| self.browser_tabs.get(index))
            .map(|tab| tab.id.clone())
    }

    /// 当前活动标签页在列表里的下标。
    pub(crate) fn active_browser_tab_index(&self) -> Option<usize> {
        self.browser_tabs
            .iter()
            .position(|tab| tab.active)
            .or(if self.browser_tabs.is_empty() {
                None
            } else {
                Some(0)
            })
    }

    /// 当前活动标签页的 DOM 快照。
    fn current_dom(&self) -> Option<&BrowserDomState> {
        self.active_browser_tab_id()
            .and_then(|tab_id| self.browser_dom.get(&tab_id))
    }

    /// 某个树节点 id 是否存在于当前 DOM 快照里。
    pub(crate) fn dom_node_exists(&self, tree_id: &str) -> bool {
        match self.current_dom() {
            Some(state) => build_dom_tree(&state.nodes)
                .order
                .iter()
                .any(|(_, id)| id == tree_id),
            None => false,
        }
    }

    /// 当前选中节点是否还存在于当前 DOM 快照里。
    pub(crate) fn dom_node_exists_current(&self) -> bool {
        match self.browser_dom_selected.as_deref() {
            Some(selected) => self.dom_node_exists(selected),
            None => false,
        }
    }

    /// 当前选中的 DOM 节点。
    pub(crate) fn selected_dom_node(&self) -> Option<&DomNodeVm> {
        let selected = self.browser_dom_selected.as_deref()?;
        let state = self.current_dom()?;
        let tree = build_dom_tree(&state.nodes);
        tree.order
            .iter()
            .find(|(_, id)| id == selected)
            .map(|(node, _)| *node)
    }

    /// 数据刷新后把失效的选中项修好：截图路径不存在就清掉，DOM 节点不存在
    /// 就清掉，截图列表非空但没选中时默认选第一张（否则「打开」永远点不了）。
    pub(crate) fn reconcile_browser_selections(&mut self) {
        if let Some(path) = &self.browser_shot_selected {
            if !self.browser_shots.iter().any(|shot| &shot.path == path) {
                self.browser_shot_selected = None;
            }
        }
        if self.browser_shot_selected.is_none() {
            self.browser_shot_selected = self.browser_shots.first().map(|shot| shot.path.clone());
        }
        if !self.dom_node_exists_current() {
            self.browser_dom_selected = None;
        }
    }

    /// 浏览器页根节点。
    pub(crate) fn build_browser_page(&self) -> ViewNode {
        // 单行工具栏：地址栏 + 纯图标动作 + CUA 安全状态；子标签单独一行。
        let mut header = vec![
            text("浏览器"),
            ViewNode::Input {
                id: BROWSER_URL.to_string(),
                value: self.browser_url.clone(),
                label: None,
                placeholder: Some("https://example.com".to_string()),
                secret: false,
            },
            icon_button(BROWSER_REFRESH, "refresh-cw", "刷新标签页"),
        ];
        header.push(ViewNode::Button {
            id: BROWSER_OPEN.to_string(),
            label: String::new(),
            style: ButtonStyle::Secondary,
            disabled: self.browser_url.trim().is_empty(),
            icon: Some("external-link".to_string()),
            tooltip: Some(if self.browser_cua {
                "Computer Use 已开启，打开前需要确认".to_string()
            } else {
                "在激活的标签页里打开".to_string()
            }),
            loading: false,
            size: ControlSize::Sm,
        });
        header.push(badge(
            if self.browser_cua {
                "CUA 已开启"
            } else {
                "CUA 只读"
            },
            if self.browser_cua {
                ColorToken::Warning
            } else {
                ColorToken::Muted
            },
        ));
        header.push(ViewNode::Spacer);
        let subtabs = BrowserSubTab::ALL
            .into_iter()
            .map(|subtab| tab(subtab.id(), subtab.label()))
            .collect();
        vstack_fill(
            Spacing::None,
            vec![
                boxed(BROWSER_HEADER, Spacing::Xs, hstack_gap(Spacing::Xs, header)),
                boxed(
                    BROWSER_SUBTABS,
                    Spacing::Xs,
                    tabs(BROWSER_TABS, subtabs, self.browser_subtab.id()),
                ),
                fill_box(Spacing::None, scroll_fill(self.build_browser_body())),
            ],
        )
    }

    /// 浏览器主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_browser_body(&self) -> ViewNode {
        let body = match self.browser_subtab {
            BrowserSubTab::Pages => self.build_browser_pages_tab(),
            BrowserSubTab::Dom => self.build_browser_dom_tab(),
            BrowserSubTab::Console => self.build_browser_console_tab(),
            BrowserSubTab::Captures => self.build_browser_captures_tab(),
        };
        boxed(BROWSER_BODY, Spacing::None, body)
    }

    // ───────────────────────── 标签页 ─────────────────────────

    fn build_browser_pages_tab(&self) -> ViewNode {
        if !self.browser_available {
            return vstack_gap(
                Spacing::Sm,
                vec![
                    alert(
                        "未检测到可调试浏览器",
                        Some(if self.browser_note.trim().is_empty() {
                            "请先启动带调试端口的 Chrome 或 Edge，然后点「重新检测」。".to_string()
                        } else {
                            self.browser_note.clone()
                        }),
                        ColorToken::Warning,
                    ),
                    hstack(vec![small_button(
                        BROWSER_REDETECT,
                        "重新检测",
                        Some("search"),
                    )]),
                ],
            );
        }

        let mut children: Vec<ViewNode> = Vec::new();
        if !self.browser_note.trim().is_empty() {
            children.push(muted_text(self.browser_note.clone()));
        }
        children.push(text("标签页"));
        if self.browser_tabs.is_empty() {
            children.push(muted_text("没有打开的标签页"));
        } else {
            // Table 没有行点击事件；标签列表要「点一行切过去」，只能用 List。
            // 选中态由 `selected` 表达，标题 / 地址 / 前后台状态放进两行文本。
            let items: Vec<ListItem> = self
                .browser_tabs
                .iter()
                .take(MAX_TABLE_ROWS)
                .enumerate()
                .map(|(index, browser_tab)| {
                    let title = if browser_tab.title.trim().is_empty() {
                        browser_tab.url.clone()
                    } else {
                        browser_tab.title.clone()
                    };
                    // 列表项只有 title 会进无障碍文本，前后台状态放进标题里，
                    // 子标题留给地址 —— 否则读屏用户听不到哪个是当前标签。
                    let title = format!(
                        "{}（{}）",
                        crate::text::truncate_chars(&title, 80),
                        if browser_tab.active {
                            "当前标签"
                        } else {
                            "后台标签"
                        }
                    );
                    ListItem {
                        id: format!("{BROWSER_TAB_ITEM_PREFIX}{index}"),
                        title,
                        subtitle: Some(crate::text::truncate_chars(&browser_tab.url, 120)),
                        icon: Some("globe".to_string()),
                    }
                })
                .collect();
            let selected = self
                .active_browser_tab_index()
                .map(|index| format!("{BROWSER_TAB_ITEM_PREFIX}{index}"));
            children.push(ViewNode::List {
                id: BROWSER_TAB_LIST.to_string(),
                items,
                selected,
            });
        }

        children.push(divider());
        children.push(text(format!(
            "审计日志（最近 {} 条）",
            MAX_BROWSER_AUDIT_ROWS
        )));
        if self.browser_audit.is_empty() {
            children.push(muted_text("还没有操作记录"));
        } else {
            children.push(browser_audit_table(&self.browser_audit));
        }

        vstack_gap(Spacing::Sm, children)
    }

    // ───────────────────────── DOM 树 ─────────────────────────

    fn build_browser_dom_tab(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if !self.browser_available {
            children.push(alert(
                "未检测到可调试浏览器",
                Some("连上浏览器后才能读取 DOM 树。".to_string()),
                ColorToken::Warning,
            ));
        }

        let can_reload = self.active_browser_tab_id().is_some();
        children.push(hstack(vec![
            text("DOM 树"),
            ViewNode::Spacer,
            ViewNode::Button {
                id: BROWSER_DOM_RELOAD.to_string(),
                label: "重新加载".to_string(),
                style: ButtonStyle::Secondary,
                disabled: !can_reload,
                icon: Some("refresh-cw".to_string()),
                tooltip: Some(if can_reload {
                    "重新读取当前标签页的 DOM".to_string()
                } else {
                    "先选中一个标签页".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));

        let Some(state) = self.current_dom() else {
            children.push(empty(
                "还没有加载 DOM",
                "点「重新加载」读取当前标签页的 DOM 树",
            ));
            return vstack_gap(Spacing::Sm, children);
        };

        if !state.note.trim().is_empty() {
            children.push(muted_text(state.note.clone()));
        }

        let built = build_dom_tree_for(&state.nodes, Some(&self.browser_dom_expanded));
        if built.truncated {
            children.push(alert(
                "DOM 树超出展示上限",
                Some(format!(
                    "只展示前 {MAX_DOM_TREE_NODES} 个节点、最多 {MAX_DOM_TREE_DEPTH} 层；完整内容请在浏览器里查看。"
                )),
                ColorToken::Warning,
            ));
        }
        if built.nodes.is_empty() {
            children.push(empty(
                "这个页面没有可展示的 DOM 节点",
                "页面可能还没加载完，重新加载一次试试",
            ));
            return vstack_gap(Spacing::Sm, children);
        }

        let selected = self
            .browser_dom_selected
            .clone()
            .filter(|selected| built.order.iter().any(|(_, id)| id == selected));
        children.push(ViewNode::Tree {
            id: BROWSER_DOM_TREE.to_string(),
            nodes: built.nodes,
            selected,
        });

        match self.selected_dom_node() {
            Some(node) => {
                let selector = node.css_selector.clone();
                let mut detail: Vec<ViewNode> = vec![hstack_wrap(vec![
                    badge(
                        if node.tag.trim().is_empty() {
                            "节点".to_string()
                        } else {
                            node.tag.clone()
                        },
                        ColorToken::Primary,
                    ),
                    ViewNode::Spacer,
                    ViewNode::Button {
                        id: BROWSER_DOM_COPY_SELECTOR.to_string(),
                        label: "复制选择器".to_string(),
                        style: ButtonStyle::Secondary,
                        disabled: selector.trim().is_empty(),
                        icon: Some("copy".to_string()),
                        tooltip: Some(if selector.trim().is_empty() {
                            "这个节点没有可复制的选择器".to_string()
                        } else {
                            "把 CSS 选择器复制到剪贴板".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                ])];
                detail.push(muted_text("选择器"));
                detail.push(text(if selector.trim().is_empty() {
                    "—".to_string()
                } else {
                    crate::text::truncate_chars(&selector, 300)
                }));
                detail.push(muted_text("文本预览"));
                detail.push(text(if node.text_preview.trim().is_empty() {
                    "（没有文本）".to_string()
                } else {
                    crate::text::truncate_chars(&node.text_preview, 500)
                }));
                children.push(boxed(
                    BROWSER_DOM_DETAIL,
                    Spacing::Sm,
                    vstack_gap(Spacing::Xs, detail),
                ));
            }
            None => children.push(muted_text("选择一个节点查看详情")),
        }

        vstack_gap(Spacing::Sm, children)
    }

    // ───────────────────────── 控制台 ─────────────────────────

    fn build_browser_console_tab(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if !self.browser_available {
            children.push(alert(
                "未检测到可调试浏览器",
                Some("连上浏览器后才能读取控制台记录。".to_string()),
                ColorToken::Warning,
            ));
        }

        children.push(hstack_wrap(vec![
            select(
                BROWSER_CONSOLE_LEVEL,
                Some("级别"),
                console_level_options(),
                &self.browser_console_level,
            ),
            small_button(BROWSER_CONSOLE_REFRESH, "刷新", Some("refresh-cw")),
            small_button(BROWSER_CONSOLE_CLEAR, "清空", Some("trash")),
        ]));
        if !self.browser_console_note.trim().is_empty() {
            children.push(muted_text(self.browser_console_note.clone()));
        }

        let visible: Vec<&ConsoleEntryVm> = self
            .browser_console
            .iter()
            .filter(|entry| console_level_matches(&entry.level, &self.browser_console_level))
            .take(MAX_CONSOLE_ROWS)
            .collect();
        if visible.is_empty() {
            children.push(empty(
                "没有控制台记录",
                "点「刷新」读取当前页面的 console 输出",
            ));
        } else {
            children.push(console_table(&visible));
        }

        vstack_gap(Spacing::Sm, children)
    }

    // ───────────────────────── 截图与 CUA ─────────────────────────

    fn build_browser_captures_tab(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if !self.browser_available {
            children.push(alert(
                "未检测到可调试浏览器",
                Some("连上浏览器后才能截取页面。".to_string()),
                ColorToken::Warning,
            ));
        }

        let can_capture = self.browser_available && self.active_browser_tab_id().is_some();
        children.push(hstack(vec![
            text("截图"),
            ViewNode::Spacer,
            ViewNode::Button {
                id: BROWSER_SHOT_CAPTURE.to_string(),
                label: "截取当前页".to_string(),
                style: ButtonStyle::Primary,
                disabled: !can_capture,
                icon: Some("camera".to_string()),
                tooltip: Some(if can_capture {
                    "把当前标签页的可见区域存成图片".to_string()
                } else {
                    "先选中一个标签页并连上浏览器".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        if !self.browser_shots_note.trim().is_empty() {
            children.push(muted_text(self.browser_shots_note.clone()));
        }

        if self.browser_shots.is_empty() {
            children.push(empty(
                "还没有截图",
                "点「截取当前页」保存一张，之后可以在这里预览",
            ));
        } else {
            let items: Vec<ListItem> = self
                .browser_shots
                .iter()
                .take(MAX_SCREENSHOTS)
                .enumerate()
                .map(|(index, shot)| {
                    let title = if shot.file_name.trim().is_empty() {
                        file_name(&shot.path)
                    } else {
                        shot.file_name.clone()
                    };
                    let time = if shot.taken_at > 0 {
                        crate::text::format_unix_minute(shot.taken_at)
                    } else {
                        "时间未知".to_string()
                    };
                    ListItem {
                        id: format!("{BROWSER_SHOT_ITEM_PREFIX}{index}"),
                        title: crate::text::truncate_chars(&title, 80),
                        subtitle: Some(format!(
                            "{} · {time}",
                            crate::text::format_bytes(shot.bytes)
                        )),
                        icon: Some("image".to_string()),
                    }
                })
                .collect();
            let selected = self.browser_shot_selected.as_ref().and_then(|path| {
                self.browser_shots
                    .iter()
                    .position(|shot| &shot.path == path)
                    .map(|index| format!("{BROWSER_SHOT_ITEM_PREFIX}{index}"))
            });
            children.push(ViewNode::List {
                id: BROWSER_SHOT_LIST.to_string(),
                items,
                selected,
            });
            // 选中截图后直接内嵌预览（宿主 `Image` 的 `file:` 授权路径），
            // 「用系统预览打开」保留为需要放大 / 标注时的补充入口。
            if let Some(path) = self.browser_shot_selected.as_deref() {
                if !path.trim().is_empty() {
                    children.push(ViewNode::Image {
                        id: Some(BROWSER_SHOT_IMAGE.to_string()),
                        src: format!("file:{}", path.trim()),
                        alt: Some("浏览器截图".to_string()),
                        width: None,
                        height: None,
                        fit: agents_protocol::host_api::ImageFit::Contain,
                        radius: agents_protocol::RadiusToken::Sm,
                    });
                }
            }
            children.push(hstack(vec![
                ViewNode::Spacer,
                ViewNode::Button {
                    id: BROWSER_SHOT_OPEN.to_string(),
                    label: "用系统预览打开".to_string(),
                    style: ButtonStyle::Secondary,
                    disabled: self.browser_shot_selected.is_none(),
                    icon: Some("external-link".to_string()),
                    tooltip: Some(if self.browser_shot_selected.is_some() {
                        "交给系统默认看图应用打开".to_string()
                    } else {
                        "先选中一张截图".to_string()
                    }),
                    loading: false,
                    size: ControlSize::Sm,
                },
            ]));
        }

        children.push(divider());
        children.push(text("Computer Use"));
        children.push(ViewNode::Switch {
            id: BROWSER_CUA.to_string(),
            label: "Computer Use".to_string(),
            value: self.browser_cua,
            description: Some("允许插件代你点击与输入，每次操作都要确认".to_string()),
        });
        if self.browser_cua {
            children.push(self.build_cua_form());
        } else {
            children.push(muted_text("开启后才能代你输入文本、按键、点击与滚动。"));
        }

        vstack_gap(Spacing::Sm, children)
    }

    fn build_cua_form(&self) -> ViewNode {
        let action = self.browser_cua_action.as_str();
        let mut children: Vec<ViewNode> = vec![select(
            BROWSER_CUA_ACTION,
            Some("动作"),
            console_action_options(),
            action,
        )];

        let (disabled, tooltip): (bool, String) = match action {
            "type" => {
                children.push(ViewNode::Input {
                    id: BROWSER_CUA_TEXT.to_string(),
                    value: self.browser_cua_text.clone(),
                    label: Some("要输入的文本".to_string()),
                    placeholder: Some("输入一段文本".to_string()),
                    secret: false,
                });
                (
                    self.browser_cua_text.trim().is_empty(),
                    "先输入要发送的文本".to_string(),
                )
            }
            "key" => {
                children.push(ViewNode::Input {
                    id: BROWSER_CUA_KEY.to_string(),
                    value: self.browser_cua_key.clone(),
                    label: Some("按键".to_string()),
                    placeholder: Some("例如：Enter / Meta+K".to_string()),
                    secret: false,
                });
                (
                    self.browser_cua_key.trim().is_empty(),
                    "先输入一个键名".to_string(),
                )
            }
            "click" => {
                children.push(hstack_wrap(vec![
                    ViewNode::Input {
                        id: BROWSER_CUA_X.to_string(),
                        value: self.browser_cua_x.clone(),
                        label: Some("横坐标".to_string()),
                        placeholder: Some("0".to_string()),
                        secret: false,
                    },
                    ViewNode::Input {
                        id: BROWSER_CUA_Y.to_string(),
                        value: self.browser_cua_y.clone(),
                        label: Some("纵坐标".to_string()),
                        placeholder: Some("0".to_string()),
                        secret: false,
                    },
                ]));
                let invalid = self.browser_cua_x.trim().parse::<i32>().is_err()
                    || self.browser_cua_y.trim().parse::<i32>().is_err();
                (
                    invalid,
                    if invalid {
                        "横纵坐标必须是整数".to_string()
                    } else {
                        "在页面坐标处点击一次".to_string()
                    },
                )
            }
            "scroll" => {
                children.push(ViewNode::Input {
                    id: BROWSER_CUA_DY.to_string(),
                    value: self.browser_cua_dy.clone(),
                    label: Some("滚动量".to_string()),
                    placeholder: Some("正数向下，负数向上".to_string()),
                    secret: false,
                });
                let invalid = self.browser_cua_dy.trim().parse::<i32>().is_err();
                (
                    invalid,
                    if invalid {
                        "滚动量必须是整数".to_string()
                    } else {
                        "正数向下滚，负数向上滚".to_string()
                    },
                )
            }
            _ => (true, "先选择一个动作".to_string()),
        };

        children.push(hstack(vec![
            ViewNode::Spacer,
            ViewNode::Button {
                id: BROWSER_CUA_SUBMIT.to_string(),
                label: "执行".to_string(),
                style: ButtonStyle::Primary,
                disabled,
                icon: Some("play".to_string()),
                tooltip: Some(tooltip),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        children.push(muted_text("每一步执行前都会弹出确认，确认后才会操作页面。"));
        vstack_gap(Spacing::Sm, children)
    }

    /// 浏览器操作确认弹窗（打开 URL 与 CUA 动作共用）。
    pub(crate) fn build_browser_confirm_modal(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if let Some(confirm) = &self.browser_confirm {
            children.push(muted_text("操作 id"));
            children.push(text(crate::text::truncate_chars(&confirm.action_id, 120)));
            if !confirm.description.trim().is_empty() {
                children.push(text(confirm.description.clone()));
            }
        } else {
            children.push(muted_text("没有待确认的操作"));
        }
        children.push(hstack(vec![
            ViewNode::Spacer,
            ViewNode::Button {
                id: BROWSER_CONFIRM_REJECT.to_string(),
                label: "拒绝".to_string(),
                style: ButtonStyle::Danger,
                disabled: false,
                icon: Some("x".to_string()),
                tooltip: Some("拒绝后这次操作不会发生".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
            ViewNode::Button {
                id: BROWSER_CONFIRM_APPROVE.to_string(),
                label: "批准".to_string(),
                style: ButtonStyle::Primary,
                disabled: false,
                icon: Some("check".to_string()),
                tooltip: Some("确认后会真的执行这一步".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));

        ViewNode::Modal {
            id: MODAL_BROWSER_CONFIRM.to_string(),
            open: self.browser_confirm.is_some(),
            title: "确认浏览器操作".to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }
}

fn console_level_options() -> Vec<ViewSelectOption> {
    vec![
        option("all", "全部"),
        option("error", "错误"),
        option("warning", "警告"),
        option("log", "日志"),
    ]
}

fn console_action_options() -> Vec<ViewSelectOption> {
    vec![
        option("type", "输入文本"),
        option("key", "按键"),
        option("click", "点击"),
        option("scroll", "滚动"),
    ]
}

/// 级别筛选：`日志` 兜住 log / info / debug 这类「非错误、非警告」的输出。
fn console_level_matches(level: &str, selected: &str) -> bool {
    let level = level.trim();
    match selected {
        "error" => level.eq_ignore_ascii_case("error"),
        "warning" => level.eq_ignore_ascii_case("warning") || level.eq_ignore_ascii_case("warn"),
        "log" => {
            !level.eq_ignore_ascii_case("error")
                && !level.eq_ignore_ascii_case("warning")
                && !level.eq_ignore_ascii_case("warn")
        }
        _ => true,
    }
}

/// 控制台级别翻成中文（未知级别统一显示「其他」）。
fn console_level_label(level: &str) -> &'static str {
    if level.eq_ignore_ascii_case("error") {
        "错误"
    } else if level.eq_ignore_ascii_case("warning") || level.eq_ignore_ascii_case("warn") {
        "警告"
    } else if level.eq_ignore_ascii_case("info") {
        "信息"
    } else if level.eq_ignore_ascii_case("debug") {
        "调试"
    } else if level.eq_ignore_ascii_case("log") {
        "日志"
    } else {
        "其他"
    }
}

fn console_table(entries: &[&ConsoleEntryVm]) -> ViewNode {
    let headers = vec![
        "级别".to_string(),
        "时间".to_string(),
        "来源".to_string(),
        "消息".to_string(),
    ];
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            let time = if entry.timestamp_ms > 0 {
                console_short_time(entry.timestamp_ms)
            } else {
                "—".to_string()
            };
            let source = if !entry.source.trim().is_empty() {
                entry.source.clone()
            } else if !entry.url.trim().is_empty() {
                if entry.line > 0 {
                    format!("{}:{}", entry.url, entry.line)
                } else {
                    entry.url.clone()
                }
            } else {
                "—".to_string()
            };
            vec![
                console_level_label(&entry.level).to_string(),
                time,
                crate::text::truncate_chars(&source, 80),
                crate::text::truncate_chars(&entry.message, 500),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}

/// 控制台表格里的时间：`HH:MM:SS（UTC）` 就够短，完整日期在日志正文里。
fn console_short_time(timestamp_ms: i64) -> String {
    let full = crate::text::format_unix_millis(timestamp_ms);
    // `YYYY-MM-DD HH:MM:SS（UTC）` → 取日期后的时间部分。
    match full.find(' ') {
        Some(index) => full
            .chars()
            .skip(index + 1)
            .take(8)
            .collect::<String>()
            .to_string(),
        None => full,
    }
}

/// DOM 树的构建结果：裁剪后的树 + 「树节点 id → VM 节点」的对照表。
struct DomTreeBuild<'a> {
    nodes: Vec<TreeNode>,
    order: Vec<(&'a DomNodeVm, String)>,
    truncated: bool,
}

fn build_dom_tree(nodes: &[DomNodeVm]) -> DomTreeBuild<'_> {
    build_dom_tree_for(nodes, None)
}

fn build_dom_tree_for<'a>(
    nodes: &'a [DomNodeVm],
    expanded: Option<&BTreeMap<String, bool>>,
) -> DomTreeBuild<'a> {
    let mut next_id = 0usize;
    let mut order: Vec<(&DomNodeVm, String)> = Vec::new();
    let mut truncated = false;
    let built = build_dom_level(nodes, 1, expanded, &mut next_id, &mut order, &mut truncated);
    DomTreeBuild {
        nodes: built,
        order,
        truncated,
    }
}

fn build_dom_level<'a>(
    nodes: &'a [DomNodeVm],
    depth: usize,
    expanded: Option<&BTreeMap<String, bool>>,
    next_id: &mut usize,
    order: &mut Vec<(&'a DomNodeVm, String)>,
    truncated: &mut bool,
) -> Vec<TreeNode> {
    let mut out = Vec::new();
    for node in nodes {
        if *next_id >= MAX_DOM_TREE_NODES {
            *truncated = true;
            break;
        }
        let id = format!("browser-dom-node-{}", *next_id);
        *next_id += 1;
        order.push((node, id.clone()));
        let children = if depth < MAX_DOM_TREE_DEPTH {
            build_dom_level(
                &node.children,
                depth + 1,
                expanded,
                next_id,
                order,
                truncated,
            )
        } else {
            if !node.children.is_empty() {
                *truncated = true;
            }
            Vec::new()
        };
        let label = if node.label.trim().is_empty() {
            node.tag.clone()
        } else {
            node.label.clone()
        };
        let label = if label.trim().is_empty() {
            "节点".to_string()
        } else {
            crate::text::truncate_chars(&label, 80)
        };
        // 前两层默认展开；用户手动折叠 / 展开过的节点以记忆为准。
        let is_expanded = expanded
            .and_then(|map| map.get(&id))
            .copied()
            .unwrap_or(depth <= 2);
        out.push(TreeNode {
            id,
            label,
            icon: Some("file-code".to_string()),
            expanded: is_expanded,
            children,
            badge: None,
            actions: Vec::new(),
            context_menu: Vec::new(),
        });
    }
    out
}

fn browser_audit_table(audit: &[BrowserAuditVm]) -> ViewNode {
    let headers = vec!["时间".to_string(), "动作".to_string(), "结果".to_string()];
    let rows: Vec<Vec<String>> = audit
        .iter()
        .take(MAX_BROWSER_AUDIT_ROWS)
        .map(|entry| {
            vec![
                crate::text::truncate_chars(&entry.at, 24),
                crate::text::truncate_chars(&entry.action, 80),
                status_label(&entry.result),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}
