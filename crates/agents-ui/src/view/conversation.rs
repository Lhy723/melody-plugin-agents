//! 对话页：消息流 + 权限审批 + 输入区。
//!
//! 消息流用 `VirtualList(stick_to_bottom = true)`：宿主只挂载可视窗口内的子节点，
//! 2000 条消息也不会把渲染器顶爆。每条消息里的正文与思考是 `markdown-preview`
//! Widget（有 id，可被 `set_widget_props` 增量替换），工具调用与内联差异各有
//! 自己的槽位 —— 这样流式推流只需要重画一个 Widget，而不是整棵消息树。

use agents_protocol::{
    ButtonStyle, ColorToken, ControlSize, RadiusToken, Spacing, TextSize, TextStyle, TextWeight,
    ViewNode,
};

use super::delegations::delegation_tone;
use super::*;

/// 单条消息最多展开多少张工具卡（其余折叠成一行说明）。
const MAX_TOOL_CARDS: usize = 6;

/// 主对话流里最多挂几张委托进度卡（再多会挤掉消息区）。
const MAX_CONVERSATION_DELEGATIONS: usize = 4;

impl AgentsView {
    /// 对话页根节点。
    pub(crate) fn build_conversation(&self) -> ViewNode {
        let mut children = vec![
            self.build_conversation_toolbar(),
            self.build_handoff_result(),
        ];
        // 「加载更早」放在 `VirtualList` 外面：放进列表里会跟着消息一起滚走，
        // 用户往上翻到顶反而看不到它。
        if self.active_session_has_more() {
            let mut bar = vec![small_button(
                CONV_LOAD_EARLIER,
                "加载更早",
                Some("arrow-up"),
            )];
            if let Some(page) = self.active_messages_page() {
                bar.push(muted_text(format!("第 {page} 页")));
            }
            children.push(hstack(bar));
        }
        children.push(fill_box(Spacing::None, self.build_message_area()));
        // 本会话派出去的子任务直接以进度卡形式挂在对话流里：用户不必切到
        // 「委托」页才知道「我刚派出去的那个跑得怎么样」。
        children.push(self.build_delegation_cards());
        children.push(self.build_approval_panel());
        children.push(self.build_delegation_bar());
        children.push(self.build_composer());
        // 根部撑满：消息流占满中间剩余高度并独立滚动，输入卡片沉底。
        vstack_fill(Spacing::None, children)
    }

    /// 子窗口里的会话视图：消息区 + 审批 + 输入框。
    ///
    /// 不带工具条 / 标签 / 委托条：子窗口是「把这一列对话单独摆到另一块屏幕上」，
    /// 会话级操作仍留在主窗口，避免两边各有一套入口。
    pub(crate) fn build_conversation_window(&self, window_id: &str, session_id: &str) -> ViewNode {
        let draft = self
            .window_drafts
            .get(window_id)
            .cloned()
            .unwrap_or_default();
        vstack_fill(
            Spacing::None,
            vec![
                fill_box(Spacing::None, self.build_message_area_for(session_id)),
                self.build_approval_panel_for(Some(session_id)),
                self.build_composer_for(Some(session_id), &draft),
            ],
        )
    }

    /// 活动委托条：贴在输入框上方的一行「谁在替我干活、到哪了」。
    ///
    /// 委托出去之后用户往往还留在对话页，把进度藏进另一个标签等于让他来回切。
    /// 没有活动委托时返回 `Spacer`（空时不渲染）。
    pub(crate) fn build_delegation_bar(&self) -> ViewNode {
        let Some(delegation) = self.active_delegation() else {
            return ViewNode::Spacer;
        };
        // 排队中的条只报位次，不报进度：`percent` 是上一轮残留值，照抄会
        // 让人以为它已经在跑。
        let queued = delegation.queue_position;
        let percent = if queued.is_some() {
            0
        } else {
            delegation.percent.min(100)
        };
        let status_text = match queued {
            Some(position) => format!("排队中 #{position}"),
            None => status_label(&delegation.status),
        };
        let steer = self
            .delegation_steer
            .get(&delegation.task_id)
            .cloned()
            .unwrap_or_default();
        let steer_row = if queued.is_some() {
            hstack_wrap(vec![muted_text("排队中，暂不能追加引导")])
        } else {
            hstack_wrap(vec![
                ViewNode::Input {
                    id: CONV_DELEGATION_STEER.to_string(),
                    value: steer,
                    label: None,
                    placeholder: Some("追加引导".to_string()),
                    secret: false,
                },
                small_button(CONV_DELEGATION_STEER_SEND, "引导", Some("hand")),
            ])
        };
        let mut head = vec![
            badge(status_text, ColorToken::Primary),
            ViewNode::Text {
                id: None,
                content: format!(
                    "委托给 {}",
                    crate::text::truncate_chars(&delegation.agent, 40)
                ),
                style: TextStyle {
                    size: TextSize::Sm,
                    weight: TextWeight::Medium,
                    ..TextStyle::default()
                },
            },
        ];
        if delegation.depth > 0 {
            head.push(badge(
                format!("深度 {}", delegation.depth),
                ColorToken::Muted,
            ));
        }
        head.push(ViewNode::Spacer);
        head.push(muted_text(format!("{percent}%")));
        head.push(small_button(CONV_DELEGATION_CANCEL, "取消", Some("x")));
        let body = vstack_gap(
            Spacing::Xs,
            vec![
                hstack_wrap(head),
                ViewNode::Progress {
                    value: f32::from(percent) / 100.0,
                    label: Some(crate::text::format_percent(f32::from(percent) / 100.0)),
                },
                muted_text(crate::text::truncate_chars(&delegation.message, 120)),
                steer_row,
            ],
        );
        // 只给一个淡淡的底，暗示它是「浮在上面的一层」而不是对话流的一部分。
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: false,
            context_menu: Vec::new(),
            id: Some(CONV_DELEGATION_BAR.to_string()),
            padding: Spacing::Sm,
            radius: RadiusToken::Sm,
            background: Some(ColorToken::Surface),
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: false,
            child: Box::new(body),
        }
    }

    /// 主对话流里的委托进度卡（只含本会话派出去的子任务）。
    ///
    /// 与「委托」页的分工：这里只放**本会话**的、且还在进行中或刚结束的
    /// 那几条（最多 [`MAX_CONVERSATION_DELEGATIONS`] 条），全局总览仍在委托页。
    /// 没有可展示的委托时返回 `Spacer`，不占垂直空间。
    pub(crate) fn build_delegation_cards(&self) -> ViewNode {
        let Some(session_id) = self.active_session.as_deref() else {
            return ViewNode::Spacer;
        };
        let cards: Vec<ViewNode> = self
            .delegations
            .iter()
            .filter(|delegation| delegation.parent_session_id.as_deref() == Some(session_id))
            .take(MAX_CONVERSATION_DELEGATIONS)
            .map(|delegation| self.build_conversation_delegation_card(delegation))
            .collect();
        if cards.is_empty() {
            return ViewNode::Spacer;
        }
        let header = hstack_gap(
            Spacing::Xs,
            vec![
                text("本会话的子任务"),
                badge(format!("{}", cards.len()), ColorToken::Primary),
                ViewNode::Spacer,
                icon_button(
                    CONV_DELEGATIONS_TOGGLE,
                    if self.delegation_cards_open {
                        "chevron-up"
                    } else {
                        "chevron-down"
                    },
                    if self.delegation_cards_open {
                        "收起委托进度"
                    } else {
                        "展开委托进度"
                    },
                ),
            ],
        );
        let mut children = vec![header];
        if self.delegation_cards_open {
            children.extend(cards);
        }
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: false,
            context_menu: Vec::new(),
            id: Some(CONV_DELEGATION_CARDS.to_string()),
            padding: Spacing::Sm,
            radius: RadiusToken::Sm,
            background: Some(ColorToken::Surface),
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: false,
            child: Box::new(vstack_gap(Spacing::Xs, children)),
        }
    }

    /// 一张嵌在对话流里的委托卡：状态徽章 + 目标 Agent + 摘要 + 操作按钮。
    fn build_conversation_delegation_card(&self, delegation: &DelegationVm) -> ViewNode {
        let queued = delegation.queue_position;
        let percent = if queued.is_some() {
            0
        } else {
            delegation.percent.min(100)
        };
        let status_text = match queued {
            Some(position) => format!("排队中 #{position}"),
            None => status_label(&delegation.status),
        };
        let steer = self
            .delegation_steer
            .get(&delegation.task_id)
            .cloned()
            .unwrap_or_default();
        let mut head = vec![
            badge(status_text, delegation_tone(&delegation.status)),
            ViewNode::Text {
                id: None,
                content: crate::text::truncate_chars(&delegation.agent, 40),
                style: TextStyle {
                    size: TextSize::Sm,
                    weight: TextWeight::Medium,
                    ..TextStyle::default()
                },
            },
        ];
        if delegation.depth > 0 {
            head.push(badge(
                format!("深度 {}", delegation.depth),
                ColorToken::Muted,
            ));
        }
        head.push(ViewNode::Spacer);
        head.push(muted_text(format!("{percent}%")));

        let live = delegation.status.trim() != "done"
            && delegation.status.trim() != "failed"
            && delegation.status.trim() != "cancelled"
            && delegation.status.trim() != "interrupted";
        let mut actions = vec![ViewNode::Spacer];
        if self.delegation_child_session_id(delegation).is_some() {
            actions.push(small_button(
                &task_scoped(CONV_DELEGATION_CARD_OPEN_PREFIX, &delegation.task_id),
                "打开子会话",
                Some("external-link"),
            ));
        }
        if live {
            actions.push(ViewNode::Input {
                id: task_scoped(CONV_DELEGATION_CARD_STEER_PREFIX, &delegation.task_id),
                value: steer,
                label: None,
                placeholder: Some("追加引导".to_string()),
                secret: false,
            });
            actions.push(small_button(
                &task_scoped(CONV_DELEGATION_CARD_STEER_SEND_PREFIX, &delegation.task_id),
                "引导",
                Some("hand"),
            ));
            actions.push(small_button(
                &task_scoped(CONV_DELEGATION_CARD_CANCEL_PREFIX, &delegation.task_id),
                "取消",
                Some("x"),
            ));
        } else {
            actions.push(muted_text("已结束"));
        }

        ViewNode::Box {
            width: None,
            max_height: None,
            fill: false,
            context_menu: Vec::new(),
            id: Some(task_scoped(
                CONV_DELEGATION_CARD_PREFIX,
                &delegation.task_id,
            )),
            padding: Spacing::Xs,
            radius: RadiusToken::Sm,
            background: None,
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: false,
            child: Box::new(vstack_gap(
                Spacing::Xs,
                vec![
                    hstack_wrap(head),
                    ViewNode::Progress {
                        value: f32::from(percent) / 100.0,
                        label: Some(crate::text::format_percent(f32::from(percent) / 100.0)),
                    },
                    muted_text(crate::text::truncate_chars(&delegation.prompt, 100)),
                    muted_text(crate::text::truncate_chars(&delegation.message, 120)),
                    hstack_wrap(actions),
                ],
            )),
        }
    }

    /// 当前会话是否还有更早的消息。
    pub(crate) fn active_session_has_more(&self) -> bool {
        self.active_session
            .as_ref()
            .and_then(|session_id| self.messages_has_more.get(session_id))
            .copied()
            .unwrap_or(false)
    }

    /// 当前会话已经加载到第几页（`MessagesPage` 决定，1 起步）。
    fn active_messages_page(&self) -> Option<u32> {
        self.active_session
            .as_ref()
            .and_then(|session_id| self.messages_page.get(session_id))
            .copied()
    }

    /// 会话工具条：标题、状态、Fork / 关闭 / worktree、标签。
    fn build_conversation_toolbar(&self) -> ViewNode {
        let session = self.active_session_vm();
        let (title, status) = match session {
            Some(session) => (
                if session.title.trim().is_empty() {
                    "新会话".to_string()
                } else {
                    session.title.clone()
                },
                session.status,
            ),
            None => ("未选择会话".to_string(), SessionStatus::Idle),
        };

        let mut header = vec![
            ViewNode::Text {
                id: None,
                content: crate::text::truncate_chars(&title, 80),
                style: TextStyle {
                    size: TextSize::Sm,
                    weight: TextWeight::Medium,
                    ..TextStyle::default()
                },
            },
            badge(status.label(), status_tone(status)),
        ];
        if let Some(session) = self.active_session_vm() {
            if session.imported {
                header.push(badge(
                    if session.history_alive {
                        "历史回放 · 源可用 · 可原地续接"
                    } else {
                        "历史回放 · 源已失效 · 续接将用历史种子"
                    },
                    if session.history_alive {
                        ColorToken::Muted
                    } else {
                        ColorToken::Warning
                    },
                ));
            }
        }
        if session.is_some()
            && self
                .active_session_vm()
                .is_some_and(|session| session.parent_id.is_some())
        {
            header.push(small_button(
                CONV_BACK_TO_PARENT,
                "返回父会话",
                Some("corner-up-left"),
            ));
        }
        header.push(ViewNode::Spacer);
        if session.is_some() {
            header.push(icon_button(CONV_FORK, "git-branch", "分叉会话"));
            header.push(icon_button(CONV_WORKTREE, "folder-plus", "为会话建工作树"));
            header.push(icon_button(CONV_EXPORT, "download", "导出对话"));
            header.push(icon_button(
                CONV_TAGS_TOGGLE,
                "tags",
                if self.conv_tags_open {
                    "收起标签编辑"
                } else {
                    "编辑会话标签"
                },
            ));
            header.push(icon_button(CONV_CLOSE, "x", "关闭会话"));
        }
        if let Some(session_id) = self.active_session.clone() {
            header.extend(self.window_controls(&WindowContent::Session { session_id }));
        }

        // 交接行：选一个 Agent 把这个会话交出去。目标为 `None`（注册表还没到）
        // 时按钮禁用 —— 没有目标就没有可发的意图。
        let handoff = self.handoff_target();
        let mut handoff_row = vec![
            muted_text("交接给"),
            select(
                CONV_HANDOFF_AGENT,
                None,
                self.agents.clone(),
                handoff.as_deref().unwrap_or_default(),
            ),
            ViewNode::Button {
                id: CONV_HANDOFF.to_string(),
                label: "交接".to_string(),
                style: ButtonStyle::Secondary,
                disabled: session.is_none() || handoff.is_none(),
                icon: Some("arrow-right-left".to_string()),
                tooltip: Some(if session.is_none() {
                    "先选中一个会话".to_string()
                } else if handoff.is_none() {
                    "还没有可交接的 Agent".to_string()
                } else {
                    "让目标 Agent 接手这个会话的上下文".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            },
        ];
        if session.is_none() {
            handoff_row.clear();
        }

        let mut bars = vec![hstack(header)];
        if !handoff_row.is_empty() {
            bars.push(hstack_wrap(handoff_row));
        }
        // 标签属于某个会话：没选中会话或用户收起时整行隐藏，别让空输入框占位。
        if session.is_some() && self.conv_tags_open {
            let mut tag_row = vec![ViewNode::Input {
                id: CONV_TAG_INPUT.to_string(),
                value: self.tag_input.clone(),
                label: None,
                placeholder: Some("新标签".to_string()),
                secret: false,
            }];
            tag_row.push(small_button(CONV_TAG_ADD, "加标签", None));
            for (index, tag) in self.active_session_tags().iter().enumerate() {
                tag_row.push(badge(tag.clone(), ColorToken::Muted));
                tag_row.push(icon_button(
                    &indexed(CONV_TAG_REMOVE_PREFIX, index),
                    "x",
                    &format!("移除标签 {tag}"),
                ));
            }
            bars.push(hstack_wrap(tag_row));
        }
        boxed(CONV_TOOLBAR, Spacing::None, vstack_gap(Spacing::Xs, bars))
    }

    /// 最近一次交接的结果（成功才出现）。
    ///
    /// 容器始终在树上，这样 `HandoffCreated` 到达时可以整块替换，而不是先插入
    /// 一个新节点（插入位置在不同的渲染帧里并不稳定）。
    pub(crate) fn build_handoff_result(&self) -> ViewNode {
        let body = match &self.handoff_result {
            Some((agent, message)) => alert(
                format!("已交接给 {}", crate::text::truncate_chars(agent, 40)),
                Some(crate::text::truncate_chars(message, 240)),
                ColorToken::Success,
            ),
            None => ViewNode::Spacer,
        };
        boxed(CONV_HANDOFF_RESULT, Spacing::None, body)
    }

    /// 消息区：加载态 / 空态 / 虚拟列表。
    fn build_message_area(&self) -> ViewNode {
        let Some(session_id) = self.active_session.clone() else {
            return empty("未选择会话", "在左侧会话树里选一个，或点「会话」新建");
        };
        self.build_message_area_for(&session_id)
    }

    /// 指定会话的消息区（主窗口与子窗口共用同一份渲染）。
    pub(crate) fn build_message_area_for(&self, session_id: &str) -> ViewNode {
        let session_id = session_id.to_string();
        let messages = self.messages.get(&session_id);
        let count = messages.map(|messages| messages.len()).unwrap_or(0);

        if count == 0 {
            if self.messages_loading {
                return vstack_gap(
                    Spacing::Sm,
                    vec![
                        ViewNode::Skeleton {
                            width: None,
                            height: 18.0,
                            radius: RadiusToken::Sm,
                        },
                        ViewNode::Skeleton {
                            width: None,
                            height: 18.0,
                            radius: RadiusToken::Sm,
                        },
                        ViewNode::Skeleton {
                            width: Some(240.0),
                            height: 18.0,
                            radius: RadiusToken::Sm,
                        },
                    ],
                );
            }
            return empty("还没有消息", "在下面输入框里描述任务，回车发送");
        }

        let mut children = Vec::with_capacity(count);
        for index in 0..count {
            if let Some(node) = self.build_message_node(&session_id, index) {
                children.push(node);
            }
        }
        ViewNode::VirtualList {
            max_height: None,
            fill: true,
            id: MESSAGES.to_string(),
            stick_to_bottom: true,
            children,
        }
    }

    /// 单条消息节点（按索引取，方便「追加一条」时用下标构造）。
    pub(crate) fn build_message_node(&self, session_id: &str, index: usize) -> Option<ViewNode> {
        let message = self.messages.get(session_id)?.get(index)?;
        let key = (session_id.to_string(), message.id.clone());
        let ids = self.message_nodes.get(&key)?;
        Some(self.render_message(session_id, message, ids))
    }

    /// 这条消息是否是「当前正在生成的那一条」。
    ///
    /// 判定 = 会话在跑回合 + 它是该会话最后一条助手消息。两个条件都要，避免把
    /// 历史里的旧回复也画成「生成中」。
    fn is_streaming_message(&self, session_id: &str, message: &MessageVm) -> bool {
        if message.role != MessageRole::Assistant {
            return false;
        }
        if !self.busy.contains(session_id) {
            return false;
        }
        self.messages
            .get(session_id)
            .and_then(|messages| messages.last())
            .map(|last| last.id == message.id)
            .unwrap_or(false)
    }

    fn render_message(
        &self,
        session_id: &str,
        message: &MessageVm,
        ids: &MessageNodeIds,
    ) -> ViewNode {
        let author = if message.author.trim().is_empty() {
            message.role.label().to_string()
        } else {
            message.author.clone()
        };

        let mut head = vec![
            ViewNode::Avatar {
                name: author.clone(),
                size: 26.0,
            },
            ViewNode::Text {
                id: None,
                content: author,
                style: TextStyle {
                    size: TextSize::Sm,
                    weight: TextWeight::Medium,
                    ..TextStyle::default()
                },
            },
            ViewNode::Spacer,
            muted_text(message.time_label.clone()),
        ];
        // 流式气泡的状态行带 `Text.id`：daemon 推增量时可以直接 `ReplaceNode`
        // 这一个文本节点，不必重发整条消息。
        if self.is_streaming_message(session_id, message) {
            head.push(ViewNode::Text {
                id: Some(format!("msg-stream-{}", ids.stem())),
                content: "生成中…".to_string(),
                style: TextStyle {
                    size: TextSize::Sm,
                    weight: TextWeight::Regular,
                    ..TextStyle::default()
                },
            });
        }

        let mut body: Vec<ViewNode> = Vec::new();
        body.push(hstack(head));

        // 单条消息操作：复制 / 引用对所有消息可用；重试、编辑只对用户消息
        // 有意义（重新生成由「重试本轮」从用户输入再跑一轮完成）。
        let mut actions = vec![ViewNode::Spacer];
        let action = |prefix: &str, icon: &str, tooltip: &str| {
            icon_button(&format!("{prefix}{}", ids.stem()), icon, tooltip)
        };
        actions.push(action(MSG_COPY_PREFIX, "copy", "复制这条消息"));
        // 分叉只对用户与 Agent 的消息有意义：系统提示与工具结果不是一段可续写
        // 的上下文，拿它们当分叉点只会得到一个空会话。
        if matches!(message.role, MessageRole::User | MessageRole::Assistant) {
            actions.push(icon_button(
                &ids.fork,
                "git-branch",
                "以这条消息为界开一个新会话（只带这条及之前的内容）",
            ));
        }
        actions.push(action(MSG_QUOTE_PREFIX, "message-square", "引用到输入框"));
        if message.role == MessageRole::User {
            actions.push(action(MSG_RETRY_PREFIX, "rotate-ccw", "重试本轮"));
            actions.push(action(MSG_EDIT_PREFIX, "pencil", "编辑后重发"));
        }
        actions.push(action(MSG_DELETE_PREFIX, "trash", "删除这条消息"));
        body.push(hstack_wrap(actions));

        body.push(ViewNode::Widget {
            kind: "markdown-preview".to_string(),
            id: ids.markdown.clone(),
            props: markdown_props(&message.content),
        });

        // 动态 UI 块夹在正文与思考/工具之间：先读文字，再看结构化摘要，
        // 最后才是折叠起来的执行细节。
        if let Some(raw) = &message.ui_render {
            if let Some(node) = crate::ui_render::render(raw, ids.stem()) {
                body.push(node);
            }
        }

        if !message.thinking.trim().is_empty() {
            let expanded = self.accordion_open(&ids.thinking_accordion, "thinking");
            body.push(ViewNode::Accordion {
                id: ids.thinking_accordion.clone(),
                items: vec![accordion_item(
                    "thinking",
                    &format!("思考过程（{} 字）", message.thinking.chars().count()),
                    expanded,
                    ViewNode::Widget {
                        kind: "markdown-preview".to_string(),
                        id: ids.thinking.clone(),
                        props: markdown_props(&message.thinking),
                    },
                )],
            });
        }

        if !message.tool_calls.is_empty() {
            body.push(self.build_tool_accordion_for(message, ids));
        }

        if let Some(diff) = &message.inline_diff {
            if !diff.trim().is_empty() {
                let truncated = crate::text::truncate_bytes(
                    diff,
                    DIFF_PROP_LIMIT,
                    crate::text::DIFF_TRUNCATION_NOTICE,
                );
                body.push(ViewNode::Widget {
                    kind: "diff-view".to_string(),
                    id: ids.diff(),
                    props: serde_json::json!({
                        "diff": truncated,
                        "path": message.id,
                        "mode": "unified",
                    }),
                });
            }
        }

        boxed(&ids.node(), Spacing::Sm, vstack_gap(Spacing::Sm, body))
    }

    /// 工具调用折叠面板（单条目，内部最多 12 张卡）。
    fn build_tool_accordion_for(&self, message: &MessageVm, ids: &MessageNodeIds) -> ViewNode {
        let expanded = self.accordion_open(&ids.tool_accordion, "tools");
        let shown = message.tool_calls.len().min(MAX_TOOL_CARDS);
        let mut cards: Vec<ViewNode> = Vec::with_capacity(shown + 1);
        for (index, call) in message.tool_calls.iter().take(shown).enumerate() {
            let mut rows = vec![
                hstack(vec![
                    badge(call.status.label(), tool_tone(call.status)),
                    ViewNode::Text {
                        id: None,
                        content: crate::text::truncate_chars(&call.name, 64),
                        style: TextStyle {
                            size: TextSize::Sm,
                            weight: TextWeight::Medium,
                            ..TextStyle::default()
                        },
                    },
                    ViewNode::Spacer,
                    muted_text(call.elapsed_label.clone()),
                ]),
                muted_text(crate::text::truncate_chars(
                    &call.summary,
                    TOOL_SUMMARY_CHARS,
                )),
            ];
            if expanded {
                if let Some(preview) = call
                    .input_preview
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                {
                    rows.push(muted_text("入参"));
                    rows.push(muted_text(preview));
                }
                if let Some(preview) = call
                    .output_preview
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                {
                    rows.push(muted_text("输出"));
                    rows.push(muted_text(preview));
                }
                if let Some(path) = call
                    .diff_path
                    .as_deref()
                    .filter(|path| !path.trim().is_empty())
                {
                    rows.push(hstack(vec![
                        muted_text(path),
                        ViewNode::Spacer,
                        ViewNode::Button {
                            id: format!("{MSG_TOOL_OPEN_PREFIX}{}--{index}", ids.stem()),
                            label: "在代码页打开".to_string(),
                            style: ButtonStyle::Secondary,
                            disabled: false,
                            icon: Some("file-code".to_string()),
                            tooltip: Some(path.to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]));
                }
            }
            cards.push(plain_box(Spacing::Sm, vstack_gap(Spacing::Xs, rows)));
        }
        let hidden = message.tool_calls.len().saturating_sub(shown);
        if hidden > 0 {
            cards.push(muted_text(format!("另有 {hidden} 条工具调用未展开")));
        }
        ViewNode::Accordion {
            id: ids.tool_accordion.clone(),
            items: vec![accordion_item(
                "tools",
                &format!("工具调用（{}）", message.tool_calls.len()),
                expanded,
                vstack_gap(Spacing::Xs, cards),
            )],
        }
    }

    /// 按「消息 + 条目」重建工具面板（补丁用）。
    pub(crate) fn build_tool_accordion(&self, session_id: &str, message_id: &str) -> ViewNode {
        let key = (session_id.to_string(), message_id.to_string());
        let message = self
            .messages
            .get(session_id)
            .and_then(|messages| messages.iter().find(|message| message.id == message_id));
        match (message, self.message_nodes.get(&key)) {
            (Some(message), Some(ids)) => self.build_tool_accordion_for(message, ids),
            _ => empty("工具调用", "已结束"),
        }
    }

    fn accordion_open(&self, accordion_id: &str, item_id: &str) -> bool {
        self.expanded_accordions
            .contains(&format!("{accordion_id}/{item_id}"))
    }

    /// 权限审批占位：始终存在，便于整块替换。
    pub(crate) fn build_approval_panel(&self) -> ViewNode {
        self.build_approval_panel_for(self.active_session.as_deref())
    }

    /// 指定会话的审批占位：子窗口只显示自己会话那一份。
    pub(crate) fn build_approval_panel_for(&self, session_id: Option<&str>) -> ViewNode {
        let approval = self.approval.as_ref().filter(|approval| match session_id {
            Some(id) => approval.session_id == id,
            None => true,
        });
        let body = match approval {
            Some(approval) => {
                let mut rows = vec![hstack(vec![
                    badge(approval.kind_label(), ColorToken::Warning),
                    text(format!("待审批：{}", approval.title)),
                    ViewNode::Spacer,
                    muted_text(approval.queue_label().unwrap_or_default()),
                ])];
                if !approval.summary.trim().is_empty() {
                    rows.push(muted_text(approval.summary.clone()));
                }
                if !approval.detail.trim().is_empty() {
                    rows.push(text(approval.detail.clone()));
                }
                let mut options: Vec<ViewNode> = approval
                    .options
                    .iter()
                    .enumerate()
                    .map(|(index, option)| ViewNode::Button {
                        id: indexed(CONV_APPROVAL_OPTION_PREFIX, index),
                        label: approval_option_label(option),
                        style: if index == 0 {
                            ButtonStyle::Primary
                        } else {
                            ButtonStyle::Secondary
                        },
                        disabled: false,
                        icon: None,
                        tooltip: Some(format!("回传决策 id：{}", option.id)),
                        loading: false,
                        size: ControlSize::Sm,
                    })
                    .collect();
                options.push(ViewNode::Button {
                    id: CONV_APPROVAL_REJECT.to_string(),
                    label: "拒绝".to_string(),
                    style: ButtonStyle::Danger,
                    disabled: false,
                    icon: Some("x".to_string()),
                    tooltip: Some("拒绝后 Agent 会收到一条拒绝记录".to_string()),
                    loading: false,
                    size: ControlSize::Sm,
                });
                rows.push(hstack_wrap(options));
                vstack_gap(Spacing::Sm, rows)
            }
            None => ViewNode::Spacer,
        };
        boxed(CONV_APPROVAL, Spacing::None, body)
    }

    /// 输入区（附件芯片 + MentionInput + 四个下拉 + 动作按钮）。
    pub(crate) fn build_composer(&self) -> ViewNode {
        self.build_composer_for(self.active_session.as_deref(), &self.composer)
    }

    /// 指定会话与草稿的输入区（主窗口传 `self.composer`，子窗口传窗口草稿）。
    ///
    /// 同一套构造保证两边行为一致：拖放归并、附件上限、发送 / 引导 / 中止
    /// 的按钮态都只有一份实现。
    pub(crate) fn build_composer_for(
        &self,
        session_id: Option<&str>,
        composer: &ComposerState,
    ) -> ViewNode {
        let busy = session_id
            .map(|session| self.busy.contains(session))
            .unwrap_or(false);

        let mut children: Vec<ViewNode> = Vec::new();

        if !composer.attachments.is_empty() {
            let mut chips = Vec::new();
            for index in 0..composer.attachments.len() {
                let label = composer.attachments.get(index).cloned().unwrap_or_default();
                chips.push(badge(
                    crate::text::truncate_chars(&label, 40),
                    ColorToken::Primary,
                ));
                chips.push(icon_button(
                    &indexed(COMPOSER_ATTACHMENT_PREFIX, index),
                    "x",
                    &format!("移除附件 {label}"),
                ));
            }
            children.push(hstack_wrap(chips));
        }

        children.push(self.build_mention_input_for(composer, busy));

        // 四个下拉在输入卡片内部最底行一字排开（compact + 内联前缀），
        // 不再各占一行把 Composer 撑成一张表单。
        let mut controls = vec![
            select_compact(
                COMPOSER_AGENT,
                Some("Agent"),
                self.agents.clone(),
                &composer.agent,
            ),
            select_compact(
                COMPOSER_MODEL,
                Some("模型"),
                self.models.clone(),
                &composer.model,
            ),
            select_compact(
                COMPOSER_REASONING,
                Some("思考"),
                reasoning_options(),
                &composer.reasoning,
            ),
            select_compact(COMPOSER_MODE, Some("模式"), mode_options(), &composer.mode),
            ViewNode::Spacer,
        ];
        // 发送/停止由宿主的 MentionInput 自带（它发 ComposerSubmitted /
        // ComposerCancelled），这里不再画第二个发送按钮。忙碌时只补一个
        // 「引导」，那是宿主没有的能力。
        if busy {
            controls.push(ViewNode::Button {
                id: COMPOSER_STEER.to_string(),
                label: "引导".to_string(),
                style: ButtonStyle::Secondary,
                disabled: !composer.has_text(),
                icon: Some("hand".to_string()),
                tooltip: Some("在不打断当前回合的前提下追加一段引导".to_string()),
                loading: false,
                size: ControlSize::Sm,
            });
        }
        children.push(hstack_gap(Spacing::Xs, controls));

        // 沉底一体化卡片：外框只有一个 Box，MentionInput 用 `fused` 融进去，
        // 拖放目标也是这张卡（宿主把 `files_dropped.target_id` 回成它）。
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: false,
            context_menu: Vec::new(),
            id: Some(COMPOSER_REGION.to_string()),
            padding: Spacing::Sm,
            radius: RadiusToken::Lg,
            background: Some(ColorToken::Surface),
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: true,
            child: Box::new(vstack_gap(Spacing::Xs, children)),
        }
    }

    /// 提及输入框（补丁会整块替换它，用来更新候选列表）。
    pub(crate) fn build_mention_input(&self) -> ViewNode {
        self.build_mention_input_for(&self.composer, self.composer_busy())
    }

    fn build_mention_input_for(&self, composer: &ComposerState, busy: bool) -> ViewNode {
        ViewNode::MentionInput {
            fused: true,
            id: COMPOSER.to_string(),
            value: composer.draft.clone(),
            placeholder: Some("描述任务，@ 提及 Agent/文件/会话，/ 触发快捷命令".to_string()),
            attachments: composer.attachments.clone(),
            suggestions: self.mentions.clone(),
            submit_on_enter: true,
            busy,
            accept_drops: true,
        }
    }

    fn composer_busy(&self) -> bool {
        self.active_session
            .as_ref()
            .map(|session| self.busy.contains(session))
            .unwrap_or(false)
    }

    pub(crate) fn build_agent_select(&self) -> ViewNode {
        self.build_agent_select_for(&self.composer)
    }

    fn build_agent_select_for(&self, composer: &ComposerState) -> ViewNode {
        select_compact(
            COMPOSER_AGENT,
            Some("Agent"),
            self.agents.clone(),
            &composer.agent,
        )
    }

    pub(crate) fn build_model_select(&self) -> ViewNode {
        self.build_model_select_for(&self.composer)
    }

    fn build_model_select_for(&self, composer: &ComposerState) -> ViewNode {
        select_compact(
            COMPOSER_MODEL,
            Some("模型"),
            self.models.clone(),
            &composer.model,
        )
    }

    fn active_session_vm(&self) -> Option<&SessionVm> {
        self.active_session
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|session| &session.id == id))
    }
}

fn status_tone(status: SessionStatus) -> ColorToken {
    match status {
        SessionStatus::Idle => ColorToken::Muted,
        SessionStatus::Running => ColorToken::Primary,
        SessionStatus::WaitingApproval => ColorToken::Warning,
        SessionStatus::Error => ColorToken::Danger,
    }
}

fn tool_tone(status: ToolCallStatus) -> ColorToken {
    match status {
        ToolCallStatus::Running => ColorToken::Primary,
        ToolCallStatus::Success => ColorToken::Success,
        ToolCallStatus::Failed => ColorToken::Danger,
        ToolCallStatus::Rejected => ColorToken::Warning,
    }
}

impl AgentsView {
    /// 队首审批结束后，把队列里的下一条顶上来并刷新计数。
    pub(crate) fn advance_approval(&mut self) {
        if self.approval.is_none() && !self.approval_queue.is_empty() {
            self.approval = Some(self.approval_queue.remove(0));
        }
        self.sync_approval_counts();
    }

    /// 队列计数写回每一条审批请求：队首是「共 N 条」，越靠后剩余越少。
    pub(crate) fn sync_approval_counts(&mut self) {
        let total = self.approval_queue.len() + usize::from(self.approval.is_some());
        if let Some(approval) = self.approval.as_mut() {
            approval.queued_count = u32::try_from(total).unwrap_or(u32::MAX);
        }
        for (index, approval) in self.approval_queue.iter_mut().enumerate() {
            let remaining = total.saturating_sub(index + 1);
            approval.queued_count = u32::try_from(remaining).unwrap_or(u32::MAX);
        }
    }
}

/// 审批选项按钮的文案：展示名 + 作用域提示。
pub(crate) fn approval_option_label(option: &PermissionOptionVm) -> String {
    let label = if option.label.trim().is_empty() {
        "允许".to_string()
    } else {
        option.label.clone()
    };
    match option.scope.as_deref() {
        Some(scope) if !scope.trim().is_empty() => format!("{label}（{}）", scope.trim()),
        _ => label,
    }
}
