//! 侧栏（`Page::sidebar`）。
//!
//! Codeg 风格左栏：单行图标头 → 独立检索框 → 紧凑作用域筛选 → 多工作区会话
//! 折叠树（节点自带状态角标、行尾操作与右键菜单）→ 贴底精简用量栏。侧栏宽度
//! 由宿主 `Page.sidebar_width` 固定（260px），整列只滚动会话树本身。

use agents_protocol::{
    ButtonStyle, ColorToken, ControlSize, RadiusToken, Spacing, TextSize, TextStyle, TextWeight,
    TreeNode, ViewNode,
};

use super::*;

impl AgentsView {
    /// 侧栏根节点（固定宽度列，内部纵向撑满）。
    pub(crate) fn build_sidebar(&self) -> ViewNode {
        vstack_fill(
            Spacing::Sm,
            vec![
                self.build_sidebar_header(),
                // 检索框独占整行：不再和下拉挤在一行被截断。
                ViewNode::Input {
                    id: SIDEBAR_SEARCH_INPUT.to_string(),
                    value: self.search.clone(),
                    label: None,
                    placeholder: Some("检索会话与消息".to_string()),
                    secret: false,
                },
                self.build_sidebar_filters(),
                self.build_search_hits(),
                // 会话树占满剩余高度并独立滚动；顶部操作栏与底部用量栏始终可见。
                scroll_fill(self.build_session_tree()),
                divider(),
                self.build_sidebar_footer(),
            ],
        )
    }

    /// 顶部紧凑单行头：标题 + 一排纯图标操作（全部带 tooltip）。
    fn build_sidebar_header(&self) -> ViewNode {
        hstack_gap(
            Spacing::Xs,
            vec![
                ViewNode::Text {
                    id: None,
                    content: "多智能体工作台".to_string(),
                    style: TextStyle {
                        size: TextSize::Sm,
                        weight: TextWeight::Medium,
                        color: ColorToken::Foreground,
                        ..TextStyle::default()
                    },
                },
                ViewNode::Spacer,
                icon_button(SIDEBAR_NEW_SESSION, "plus", "在当前工作区新建会话"),
                icon_button(SIDEBAR_PICK_WORKSPACE, "folder-plus", "添加目录工作区"),
                icon_button(SIDEBAR_NEW_PROJECT, "package-plus", "新建项目"),
                icon_button(SIDEBAR_IMPORT_HISTORY, "archive-restore", "导入历史会话"),
                icon_button(SIDEBAR_REFRESH, "refresh-cw", "刷新工作区与会话"),
                icon_button(SIDEBAR_SETTINGS, "settings", "设置"),
            ],
        )
    }

    /// 检索作用域 + 标签筛选（单行紧凑下拉，标签胶囊换行在下）。
    fn build_sidebar_filters(&self) -> ViewNode {
        let mut rows = vec![hstack_gap(
            Spacing::Xs,
            vec![
                select_compact(
                    SIDEBAR_SEARCH_SCOPE,
                    Some("范围"),
                    search_scope_options(),
                    self.search_scope.as_value(),
                ),
                ViewNode::Spacer,
                small_button(SIDEBAR_SEARCH_SUBMIT, "检索", Some("search")),
            ],
        )];
        let chips = self.build_tag_chips();
        if !chips.is_empty() {
            rows.push(hstack_wrap(chips));
        }
        vstack_gap(Spacing::Xs, rows)
    }

    /// 检索命中面板（始终存在以便整块替换）。
    pub(crate) fn build_search_hits(&self) -> ViewNode {
        let body = if self.hits.is_empty() {
            ViewNode::Spacer
        } else {
            let mut rows = Vec::new();
            for (index, hit) in self.hits.iter().take(5).enumerate() {
                rows.push(clickable_box(
                    &indexed(SIDEBAR_HIT_PREFIX, index),
                    Spacing::Sm,
                    vstack_gap(
                        Spacing::Xs,
                        vec![
                            text(hit.session_title.clone()),
                            muted_text(crate::text::truncate_chars(&hit.snippet, 120)),
                        ],
                    ),
                ));
            }
            vstack_gap(Spacing::Xs, rows)
        };
        boxed(SIDEBAR_HITS, Spacing::None, body)
    }

    /// 标签胶囊：可点击切换筛选。
    fn build_tag_chips(&self) -> Vec<ViewNode> {
        let tags = self.all_tags();
        let mut chips = Vec::new();
        for (index, tag) in tags.iter().enumerate() {
            let selected = self.tag_selected.contains(tag);
            let tone = if selected {
                ColorToken::Primary
            } else {
                ColorToken::Muted
            };
            chips.push(ViewNode::Box {
                width: None,
                max_height: None,
                fill: false,
                context_menu: Vec::new(),
                id: Some(indexed(SIDEBAR_TAG_PREFIX, index)),
                padding: Spacing::None,
                radius: RadiusToken::Full,
                background: None,
                border: None,
                max_width: None,
                clickable: true,
                accept_drops: false,
                child: Box::new(badge(tag.clone(), tone)),
            });
        }
        chips
    }

    /// 多工作区 / 会话折叠树（节点自带角标、行尾操作与右键菜单）。
    fn build_session_tree(&self) -> ViewNode {
        if self.workspaces.is_empty() && self.sessions.is_empty() {
            return empty(
                "暂无会话",
                "点左栏的 folder-plus 添加目录工作区后即可新建会话",
            );
        }

        let visible: Vec<&SessionVm> = self
            .sessions
            .iter()
            .filter(|session| {
                // 多选标签取交集：选中「前端 + 重构」时没有会话同时命中，
                // 空树仍然保留工作区分组，用户可继续在行尾 + 新建会话。
                self.tag_selected.is_empty()
                    || self
                        .tag_selected
                        .iter()
                        .all(|tag| session.tags.contains(tag))
            })
            .collect();

        let mut used: BTreeSet<String> = self.session_node_ids.clone();
        let mut groups: Vec<TreeNode> = Vec::new();
        for workspace in &self.workspaces {
            let mut sessions: Vec<&SessionVm> = visible
                .iter()
                .filter(|session| session.workspace_id == workspace.id)
                .copied()
                .collect();
            // 置顶会话排在组内最前。
            sessions.sort_by_key(|session| !self.pinned_sessions.contains(&session.id));
            let children: Vec<TreeNode> = sessions
                .iter()
                .map(|session| self.build_session_tree_node(session, &mut used))
                .collect();
            let group_id = unique_id(SIDEBAR_GROUP_PREFIX, &workspace.id, &mut used);
            // 分组默认展开：会话树是侧栏的主要信息，收起来等于把它藏了。
            let expanded = self.tree_expanded.get(&group_id).copied().unwrap_or(true);
            let mut node = tree_node(
                group_id,
                workspace.name.clone(),
                Some("folder"),
                expanded,
                children,
            );
            if self.active_workspace.as_deref() == Some(workspace.id.as_str()) {
                node.badge = Some("当前".to_string());
            }
            node.actions = vec![tree_action(
                TREE_ACTION_NEW_SESSION,
                "plus",
                Some("在这个工作区新建会话"),
            )];
            node.context_menu = vec![
                menu_item(CTX_NEW_SESSION, "新建会话", false),
                menu_item(
                    CTX_REVEAL_WORKSPACE,
                    "在访达中显示",
                    workspace.root_path.trim().is_empty(),
                ),
                menu_item(CTX_REMOVE_WORKSPACE, "移除工作区", false),
            ];
            groups.push(node);
        }

        // 会话所属工作区可能已被移除（daemon 还没推送新的工作区列表），这些
        // 会话不能凭空消失，挂到一个「其他」分组里。
        let orphaned: Vec<&SessionVm> = visible
            .iter()
            .filter(|session| {
                !self
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.id == session.workspace_id)
            })
            .copied()
            .collect();
        if !orphaned.is_empty() {
            let children = orphaned
                .iter()
                .map(|session| self.build_session_tree_node(session, &mut used))
                .collect();
            groups.push(tree_node(
                unique_id(SIDEBAR_GROUP_PREFIX, "orphaned", &mut used),
                "未归属工作区",
                Some("folder"),
                true,
                children,
            ));
        }

        // 筛选可能把当前会话藏起来；`Tree.selected` 指向不存在的节点会被宿主
        // 整树拒收，因此只有选中项仍在可见树里时才带上它。
        let selected = self
            .active_session
            .as_ref()
            .filter(|id| visible.iter().any(|session| &session.id == *id))
            .and_then(|id| self.session_nodes.get(id))
            .cloned();
        let tree = ViewNode::Tree {
            id: SIDEBAR_SESSION_TREE.to_string(),
            nodes: groups,
            selected,
        };
        if visible.is_empty() {
            let hint = if self.sessions.is_empty() {
                "暂无会话：点工作区行尾的 + 新建会话"
            } else {
                "无匹配会话：换一个标签，或点工作区行尾的 + 新建会话"
            };
            vstack_gap(Spacing::Xs, vec![tree, muted_text(hint)])
        } else {
            tree
        }
    }

    /// 单个会话节点：状态角标 + 行尾置顶 / 关闭 + 右键菜单。
    fn build_session_tree_node(
        &self,
        session: &SessionVm,
        used: &mut BTreeSet<String>,
    ) -> TreeNode {
        let node_id = self
            .session_nodes
            .get(&session.id)
            .cloned()
            .unwrap_or_else(|| unique_id(SIDEBAR_SESSION_PREFIX, &session.id, used));
        let pinned = self.pinned_sessions.contains(&session.id);
        let mut node = tree_node(
            node_id.clone(),
            session_tree_label(session),
            Some(if pinned { "pin" } else { "message-square" }),
            self.tree_expanded.get(&node_id).copied().unwrap_or(false),
            Vec::new(),
        );
        node.badge = session_badge(session, pinned);
        node.actions = vec![
            tree_action(
                if pinned {
                    TREE_ACTION_UNPIN
                } else {
                    TREE_ACTION_PIN
                },
                if pinned { "pin-off" } else { "pin" },
                Some(if pinned {
                    "取消置顶"
                } else {
                    "置顶会话"
                }),
            ),
            tree_action(TREE_ACTION_CLOSE_SESSION, "x", Some("关闭会话")),
        ];
        node.context_menu = vec![
            menu_item(CTX_POPOUT_SESSION, "独立窗口", false),
            menu_item(CTX_FORK_SESSION, "分叉会话", false),
            menu_item(
                CTX_PIN_SESSION,
                if pinned {
                    "取消置顶"
                } else {
                    "置顶会话"
                },
                false,
            ),
            menu_item(CTX_DELETE_SESSION, "关闭会话", false),
        ];
        node
    }

    /// 用量文本（`UsageUpdated` 会按 id 局部替换）。
    pub(crate) fn build_usage_card(&self) -> ViewNode {
        let usage = &self.usage_today;
        ViewNode::Text {
            id: Some(SIDEBAR_USAGE.to_string()),
            content: format!(
                "今日 {} 入 / {} 出",
                crate::text::format_count(usage.input_tokens),
                crate::text::format_count(usage.output_tokens)
            ),
            style: TextStyle {
                size: TextSize::Sm,
                color: ColorToken::Muted,
                ..TextStyle::default()
            },
        }
    }

    /// 贴底精简用量 / 布局栏。
    fn build_sidebar_footer(&self) -> ViewNode {
        // 工作区切换保留成紧凑下拉：树是按工作区分组展开的，但「切当前工作区」
        // 仍需要一个明确的入口（会话、文件树、终端都跟着它走）。
        let options: Vec<ViewSelectOption> = if self.workspaces.is_empty() {
            vec![option("none", "未选择工作区")]
        } else {
            self.workspaces
                .iter()
                .map(|workspace| option(workspace.id.clone(), workspace.name.clone()))
                .collect()
        };
        vstack_gap(
            Spacing::Xs,
            vec![
                select_compact_disabled(
                    SIDEBAR_WORKSPACE_SELECT,
                    Some("工作区"),
                    options,
                    self.active_workspace.as_deref().unwrap_or(""),
                    self.workspaces.is_empty(),
                ),
                hstack_gap(
                    Spacing::Xs,
                    vec![
                        self.build_usage_card(),
                        ViewNode::Button {
                            id: SIDEBAR_RESET_LAYOUT.to_string(),
                            label: String::new(),
                            style: ButtonStyle::Ghost,
                            disabled: false,
                            icon: Some("rotate-ccw".to_string()),
                            tooltip: Some("重置布局与分栏比例".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ],
                ),
            ],
        )
    }
}

/// 会话在树上的标题：导入态交给 badge，标题独占整行宽度。
fn session_tree_label(session: &SessionVm) -> String {
    let title = if session.title.trim().is_empty() {
        "新会话"
    } else {
        session.title.as_str()
    };
    crate::text::truncate_chars(title, 40)
}

/// 会话状态角标：运行态优先，其次置顶 / 历史。
fn session_badge(session: &SessionVm, pinned: bool) -> Option<String> {
    match session.status {
        SessionStatus::Running => Some("运行中".to_string()),
        SessionStatus::WaitingApproval => Some("待审批".to_string()),
        SessionStatus::Error => Some("出错".to_string()),
        SessionStatus::Idle if pinned => Some("置顶".to_string()),
        SessionStatus::Idle if session.imported && !session.history_alive => {
            Some("历史 · 源失效".to_string())
        }
        SessionStatus::Idle if session.imported => Some("历史 · 源可用".to_string()),
        SessionStatus::Idle => None,
    }
}
