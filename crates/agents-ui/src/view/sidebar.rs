//! 侧栏（`Page::sidebar`）。
//!
//! 结构对齐 Codeg 左栏：工作区下拉 → 检索行 → 标签胶囊 → 分组会话树 → 用量与
//! 看板入口。侧栏是宿主给的固定宽度列（默认 240px），所以这里只用「单列 + 一行
//! 若干小控件」的版式，不放大表格。

use agents_protocol::{
    ColorToken, Spacing, StackAlign, StackJustify, TextStyle, TreeNode, ViewNode,
};

use super::*;

impl AgentsView {
    /// 侧栏根节点。
    pub(crate) fn build_sidebar(&self) -> ViewNode {
        ViewNode::VStack {
            gap: Spacing::Sm,
            align: StackAlign::Stretch,
            justify: StackJustify::Start,
            children: vec![
                hstack(vec![
                    self.build_workspace_select(),
                    ViewNode::Button {
                        id: SIDEBAR_WORKSPACE_REMOVE.to_string(),
                        label: String::new(),
                        style: agents_protocol::ButtonStyle::Ghost,
                        disabled: self.active_workspace.is_none(),
                        icon: Some("trash".to_string()),
                        tooltip: Some("从列表移除当前工作区（不删磁盘文件）".to_string()),
                        loading: false,
                        size: agents_protocol::ControlSize::Sm,
                    },
                ]),
                hstack(vec![
                    ViewNode::Input {
                        id: SIDEBAR_SEARCH_INPUT.to_string(),
                        value: self.search.clone(),
                        label: None,
                        placeholder: Some("检索会话与消息".to_string()),
                        secret: false,
                    },
                    select(
                        SIDEBAR_SEARCH_SCOPE,
                        None,
                        search_scope_options(),
                        self.search_scope.as_value(),
                    ),
                    icon_button(SIDEBAR_SEARCH_SUBMIT, "search", "检索"),
                ]),
                self.build_search_hits(),
                hstack(vec![
                    small_button(SIDEBAR_NEW_SESSION, "会话", Some("plus")),
                    small_button(SIDEBAR_NEW_WORKSPACE, "工作区", Some("folder-plus")),
                    // 原生目录选择：宿主 `pick_path` → `authorize_dir`，免手输路径。
                    small_button(SIDEBAR_PICK_WORKSPACE, "选目录", Some("folder-open")),
                    icon_button(SIDEBAR_SETTINGS, "settings", "设置"),
                ]),
                // 这两个入口都会在磁盘上留痕（生成目录 / 写入历史），所以都弹模态。
                hstack_wrap(vec![
                    small_button(SIDEBAR_NEW_PROJECT, "新建项目", Some("package-plus")),
                    small_button(SIDEBAR_IMPORT_HISTORY, "导入历史", Some("archive-restore")),
                ]),
                self.build_tag_chips(),
                self.build_session_tree(),
                divider(),
                self.build_usage_card(),
                hstack(vec![
                    small_button(SIDEBAR_BOARD, "看板与待办", Some("layout-dashboard")),
                    small_button(SIDEBAR_RESET_LAYOUT, "重置布局", Some("rotate-ccw")),
                ]),
            ],
        }
    }

    /// 工作区下拉。
    ///
    /// 没有任何工作区时也保留 `Select`（禁用一个只有占位项的版本），而不是换成
    /// `Empty`：侧栏第一行的位置感不能因为数据为空就跳变，否则用户每加一个
    /// 工作区，整列都会往下挪一格。
    fn build_workspace_select(&self) -> ViewNode {
        if self.workspaces.is_empty() {
            return ViewNode::Select {
                id: SIDEBAR_WORKSPACE_SELECT.to_string(),
                label: None,
                placeholder: Some("选择工作区".to_string()),
                options: vec![option(NO_WORKSPACE_VALUE, "尚未添加工作区")],
                selected: Some(NO_WORKSPACE_VALUE.to_string()),
                disabled: true,
            };
        }
        let options: Vec<ViewSelectOption> = self
            .workspaces
            .iter()
            .map(|workspace| option(workspace.id.clone(), workspace.name.clone()))
            .collect();
        let selected = self.active_workspace.clone().unwrap_or_else(|| {
            options
                .first()
                .map(|option| option.value.clone())
                .unwrap_or_default()
        });
        select(SIDEBAR_WORKSPACE_SELECT, None, options, &selected)
    }

    /// 检索命中面板（始终存在以便整块替换）。
    pub(crate) fn build_search_hits(&self) -> ViewNode {
        let body = if self.hits.is_empty() {
            ViewNode::Spacer
        } else {
            let mut rows = Vec::new();
            for (index, hit) in self.hits.iter().take(6).enumerate() {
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
    fn build_tag_chips(&self) -> ViewNode {
        let tags = self.all_tags();
        if tags.is_empty() {
            return muted_text("暂无标签");
        }
        let mut chips = Vec::new();
        for (index, tag) in tags.iter().enumerate() {
            let selected = self.tag_selected.contains(tag);
            let tone = if selected {
                ColorToken::Primary
            } else {
                ColorToken::Muted
            };
            chips.push(ViewNode::Box {
                context_menu: Vec::new(),
                id: Some(indexed(SIDEBAR_TAG_PREFIX, index)),
                padding: Spacing::None,
                radius: agents_protocol::RadiusToken::Full,
                background: None,
                border: None,
                max_width: None,
                clickable: true,
                accept_drops: false,
                child: Box::new(badge(tag.clone(), tone)),
            });
        }
        hstack_wrap(chips)
    }

    /// 分组会话树。
    ///
    /// 选了标签胶囊之后只显示带这些标签的会话 —— 胶囊点了必须真的筛，不能只是
    /// 换个颜色。筛选后一条都不剩时给 `Empty`，并提示怎么取消。
    fn build_session_tree(&self) -> ViewNode {
        if self.sessions.is_empty() {
            return empty("暂无会话", "点「会话」按钮在当前工作区新开一个");
        }

        let visible: Vec<&SessionVm> = self
            .sessions
            .iter()
            .filter(|session| {
                self.tag_selected.is_empty()
                    || session
                        .tags
                        .iter()
                        .any(|tag| self.tag_selected.contains(tag))
            })
            .collect();
        if visible.is_empty() {
            return empty("没有匹配标签的会话", "再点一次标签胶囊可以取消筛选");
        }

        let mut used: BTreeSet<String> = BTreeSet::new();
        let mut groups: Vec<TreeNode> = Vec::new();
        for workspace in &self.workspaces {
            let sessions: Vec<&SessionVm> = visible
                .iter()
                .filter(|session| session.workspace_id == workspace.id)
                .copied()
                .collect();
            if sessions.is_empty() {
                continue;
            }
            let children: Vec<TreeNode> = sessions
                .iter()
                .map(|session| {
                    let node_id =
                        self.session_nodes
                            .get(&session.id)
                            .cloned()
                            .unwrap_or_else(|| {
                                unique_id(SIDEBAR_SESSION_PREFIX, &session.id, &mut used)
                            });
                    TreeNode {
                        id: node_id.clone(),
                        label: session_tree_label(session),
                        icon: Some("message-square".to_string()),
                        expanded: self.tree_expanded.get(&node_id).copied().unwrap_or(false),
                        children: Vec::new(),
                    }
                })
                .collect();
            let group_id = unique_id(SIDEBAR_GROUP_PREFIX, &workspace.id, &mut used);
            // 分组默认展开：会话树是侧栏的主要信息，收起来等于把它藏了。
            let expanded = self.tree_expanded.get(&group_id).copied().unwrap_or(true);
            groups.push(TreeNode {
                id: group_id,
                label: workspace.name.clone(),
                icon: Some("folder".to_string()),
                expanded,
                children,
            });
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
                .map(|session| {
                    let node_id =
                        self.session_nodes
                            .get(&session.id)
                            .cloned()
                            .unwrap_or_else(|| {
                                unique_id(SIDEBAR_SESSION_PREFIX, &session.id, &mut used)
                            });
                    TreeNode {
                        id: node_id.clone(),
                        label: session_tree_label(session),
                        icon: Some("message-square".to_string()),
                        expanded: self.tree_expanded.get(&node_id).copied().unwrap_or(false),
                        children: Vec::new(),
                    }
                })
                .collect();
            groups.push(TreeNode {
                id: unique_id(SIDEBAR_GROUP_PREFIX, "orphaned", &mut used),
                label: "未归属工作区".to_string(),
                icon: Some("folder".to_string()),
                expanded: true,
                children,
            });
        }

        let selected = self
            .active_session
            .as_ref()
            .and_then(|id| self.session_nodes.get(id))
            .cloned()
            .filter(|node| {
                groups
                    .iter()
                    .any(|group| group.children.iter().any(|child| &child.id == node))
            });

        ViewNode::Tree {
            id: SIDEBAR_SESSION_TREE.to_string(),
            nodes: groups,
            selected,
        }
    }

    /// 今日用量卡片。
    pub(crate) fn build_usage_card(&self) -> ViewNode {
        let usage = &self.usage_today;
        boxed(
            SIDEBAR_USAGE,
            Spacing::Sm,
            vstack_gap(
                Spacing::Xs,
                vec![
                    ViewNode::Text {
                        id: None,
                        content: "今日用量".to_string(),
                        style: TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            weight: agents_protocol::TextWeight::Medium,
                            color: ColorToken::Foreground,
                            ..TextStyle::default()
                        },
                    },
                    muted_text(format!(
                        "输入 {} · 输出 {}",
                        crate::text::format_count(usage.input_tokens),
                        crate::text::format_count(usage.output_tokens)
                    )),
                    muted_text(format!(
                        "缓存 {}",
                        crate::text::format_count(usage.cache_tokens)
                    )),
                ],
            ),
        )
    }
}

/// 没有说话区时下拉里的占位值（必须非空，宿主会拒绝空 `value`）。
pub(crate) const NO_WORKSPACE_VALUE: &str = "none";

/// 会话在树上的文案：忙碌态直接写进标签。
///
/// `TreeNode` 没有角标字段（宿主的角标只挂在 `Tabs` / `Badge` 上），所以状态用
/// 文案后缀表达，而不是伪造一个并不存在的字段。
fn session_tree_label(session: &SessionVm) -> String {
    let title = if session.title.trim().is_empty() {
        "新会话"
    } else {
        session.title.as_str()
    };
    let mut suffix: Vec<&str> = Vec::new();
    if session.status != SessionStatus::Idle {
        suffix.push(session.status.label());
    }
    if session.imported {
        suffix.push(if session.history_alive {
            "历史"
        } else {
            "历史·源失效"
        });
    }
    if suffix.is_empty() {
        crate::text::truncate_chars(title, 40)
    } else {
        format!(
            "{} · {}",
            crate::text::truncate_chars(title, 32),
            suffix.join(" · ")
        )
    }
}
