//! 多 Agent 看板 + 待办队列。
//!
//! 看板回答的是「现在有几个 Agent 在跑、各自到哪一步」：按会话状态分列，每列
//! 独立滚动；待办队列固定在第一列 —— 两者本来就是同一条流水线（待办跑起来就
//! 变成看板上的一张卡）。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::*;

/// 卡片上限（`Grid` 硬上限是 120，这里按可读性再收一次）。
const MAX_CARDS: usize = 60;
/// 待办行上限。
const MAX_TODO_ROWS: usize = 20;

impl AgentsView {
    /// 看板页根节点：单行工具条 + 全宽多列看板。
    pub(crate) fn build_board(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    BOARD_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            text("看板"),
                            ViewNode::Spacer,
                            select_compact(
                                BOARD_COLUMNS_SELECT,
                                Some("列数"),
                                board_column_options(),
                                &self.board_columns.to_string(),
                            ),
                            icon_button(BOARD_REFRESH, "refresh-cw", "刷新看板"),
                            ViewNode::Button {
                                id: BOARD_TODO_OPEN.to_string(),
                                label: "新建待办".to_string(),
                                style: agents_protocol::ButtonStyle::Primary,
                                disabled: false,
                                icon: Some("plus".to_string()),
                                tooltip: Some("把一条任务排进待办队列".to_string()),
                                loading: false,
                                size: agents_protocol::ControlSize::Sm,
                            },
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_board_body()),
            ],
        )
    }

    /// 看板主体：待处理 + 运行中 / 待确认·出错 / 已完成。
    ///
    /// 「出错」永远并入「待确认」列，不单独占列：2/3/4 列下都保证 Error
    /// 会话可见，且列数仍与 `board_columns` 一致。
    pub(crate) fn build_board_body(&self) -> ViewNode {
        let columns = usize::from(self.board_columns.clamp(2, 4));
        let mut children: Vec<ViewNode> = vec![self.build_todo_column()];
        match columns {
            2 => children.push(self.build_session_column(
                &[
                    SessionStatus::Running,
                    SessionStatus::WaitingApproval,
                    SessionStatus::Error,
                ],
                "运行中 / 待确认 / 出错",
                "mixed",
            )),
            3 => {
                children.push(self.build_session_column(
                    &[SessionStatus::Running],
                    "运行中",
                    "running",
                ));
                children.push(self.build_session_column(
                    &[SessionStatus::WaitingApproval, SessionStatus::Error],
                    "待确认 / 出错",
                    "waiting",
                ));
            }
            _ => {
                children.push(self.build_session_column(
                    &[SessionStatus::Running],
                    "运行中",
                    "running",
                ));
                children.push(self.build_session_column(
                    &[SessionStatus::WaitingApproval, SessionStatus::Error],
                    "待确认 / 出错",
                    "waiting",
                ));
                children.push(self.build_session_column(&[SessionStatus::Idle], "已完成", "done"));
            }
        }
        boxed(BOARD_BODY, Spacing::Xs, hstack_fill(children))
    }

    /// 一列：标题 + 完整总数 + 出错数 + 独立滚动卡片列。
    fn build_board_column(
        &self,
        id: &str,
        title: &str,
        count: usize,
        error_count: usize,
        cards: Vec<ViewNode>,
    ) -> ViewNode {
        let body = if cards.is_empty() {
            empty("暂无卡片", "")
        } else {
            scroll_fill(vstack_gap(Spacing::Xs, cards))
        };
        let mut head = vec![text(title), badge(format!("{count}"), ColorToken::Muted)];
        if error_count > 0 {
            head.push(badge(format!("{error_count} 出错"), ColorToken::Danger));
        }
        head.push(ViewNode::Spacer);
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: true,
            context_menu: Vec::new(),
            id: Some(id.to_string()),
            padding: Spacing::Xs,
            radius: agents_protocol::RadiusToken::Sm,
            background: Some(ColorToken::Surface),
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: false,
            child: Box::new(vstack_fill(
                Spacing::Xs,
                vec![hstack_gap(Spacing::Xs, head), fill_box(Spacing::None, body)],
            )),
        }
    }

    fn build_todo_column(&self) -> ViewNode {
        let total = self.todos.len();
        let mut cards: Vec<ViewNode> = self
            .todos
            .iter()
            .take(MAX_TODO_ROWS)
            .enumerate()
            .map(|(index, todo)| self.build_todo_card(index, todo))
            .collect();
        if total > cards.len() {
            cards.push(muted_text(format!("另有 {} 条未展示", total - cards.len())));
        }
        self.build_board_column(BOARD_COLUMN_TODO, "待处理", total, 0, cards)
    }

    fn build_session_column(&self, statuses: &[SessionStatus], title: &str, key: &str) -> ViewNode {
        let total = self
            .board
            .iter()
            .filter(|card| statuses.contains(&card.status))
            .count();
        let error_count = if statuses.contains(&SessionStatus::Error) {
            self.board
                .iter()
                .filter(|card| card.status == SessionStatus::Error)
                .count()
        } else {
            0
        };
        let mut cards: Vec<ViewNode> = self
            .board
            .iter()
            .enumerate()
            .filter(|(_, card)| statuses.contains(&card.status))
            .take(MAX_CARDS)
            .map(|(index, card)| self.build_board_card(index, card))
            .collect();
        if total > cards.len() {
            cards.push(muted_text(format!("另有 {} 条未展示", total - cards.len())));
        }
        self.build_board_column(
            &format!("board-column-{key}"),
            title,
            total,
            error_count,
            cards,
        )
    }

    fn build_todo_card(&self, index: usize, todo: &TodoVm) -> ViewNode {
        let mut head = vec![badge(todo.status.label(), todo_tone(todo.status))];
        if todo.paused {
            head.push(badge("已暂停", ColorToken::Warning));
        }
        match todo.priority {
            2 => head.push(badge("高", ColorToken::Danger)),
            0 => head.push(badge("低", ColorToken::Muted)),
            _ => {}
        }
        let mut actions = vec![
            icon_button(&indexed(BOARD_TODO_RUN_PREFIX, index), "play", "立即运行"),
            icon_button(
                &indexed(
                    if todo.paused {
                        BOARD_TODO_RESUME_PREFIX
                    } else {
                        BOARD_TODO_PAUSE_PREFIX
                    },
                    index,
                ),
                if todo.paused { "play" } else { "pause" },
                if todo.paused { "继续" } else { "暂停" },
            ),
            ViewNode::Button {
                id: indexed(BOARD_TODO_MERGE_PREFIX, index),
                label: String::new(),
                style: agents_protocol::ButtonStyle::Ghost,
                disabled: !todo.can_merge,
                icon: Some("git-merge".to_string()),
                tooltip: Some(if todo.can_merge {
                    "把 worktree 里的改动合并回当前分支".to_string()
                } else {
                    "需进入 review 状态".to_string()
                }),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
            icon_button(&indexed(BOARD_TODO_CANCEL_PREFIX, index), "x", "取消待办"),
            icon_button(
                &indexed(BOARD_TODO_CLEAN_PREFIX, index),
                "trash-2",
                "清理工作树",
            ),
            icon_button(
                &indexed(BOARD_TODO_DISCARD_PREFIX, index),
                "eraser",
                "丢弃改动（需确认）",
            ),
        ];
        actions.push(ViewNode::Spacer);
        boxed(
            &indexed(BOARD_TODO_CARD_PREFIX, index),
            Spacing::Xs,
            vstack_gap(
                Spacing::Xs,
                vec![
                    hstack_wrap(head),
                    ViewNode::Text {
                        id: None,
                        content: crate::text::truncate_chars(&todo.title, 60),
                        style: agents_protocol::TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            ..agents_protocol::TextStyle::default()
                        },
                    },
                    muted_text(crate::text::truncate_chars(&todo.diff_summary, 120)),
                    hstack_wrap(actions),
                ],
            ),
        )
    }

    fn build_board_card(&self, index: usize, card: &BoardCardVm) -> ViewNode {
        let progress = if card.progress.is_finite() {
            card.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        boxed(
            &indexed(BOARD_CARD_PREFIX, index),
            Spacing::Sm,
            vstack_gap(
                Spacing::Xs,
                vec![
                    hstack(vec![
                        badge(card.status.label(), board_tone(card.status)),
                        ViewNode::Spacer,
                        muted_text(card.elapsed_label.clone()),
                    ]),
                    ViewNode::Text {
                        id: None,
                        content: crate::text::truncate_chars(&card.title, 60),
                        style: agents_protocol::TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            weight: agents_protocol::TextWeight::Medium,
                            ..agents_protocol::TextStyle::default()
                        },
                    },
                    muted_text(crate::text::truncate_chars(&card.agent_label, 40)),
                    hstack_wrap(vec![
                        // 没有工具在跑时给一句「空闲」，不要让这一行空着，
                        // 否则卡片高度会随状态跳来跳去。
                        badge(
                            if card.current_tool.trim().is_empty() {
                                "空闲".to_string()
                            } else {
                                crate::text::truncate_chars(&card.current_tool, 32)
                            },
                            ColorToken::Muted,
                        ),
                        muted_text(format!("令牌 {}", crate::text::format_count(card.tokens))),
                    ]),
                    ViewNode::Progress {
                        value: progress,
                        label: Some(crate::text::format_percent(progress)),
                    },
                    muted_text(crate::text::truncate_chars(&card.recent, 96)),
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            icon_button(
                                &indexed(BOARD_CARD_FOCUS_PREFIX, index),
                                "crosshair",
                                "跳到这个会话",
                            ),
                            icon_button(
                                &indexed(BOARD_CARD_CANCEL_PREFIX, index),
                                "square",
                                "中止这一轮",
                            ),
                            ViewNode::Spacer,
                        ],
                    ),
                ],
            ),
        )
    }

    /// 「新建待办」弹窗：标题 / 提示词 / Agent / 工作区 / 优先级。
    pub(crate) fn build_todo_modal(&self) -> ViewNode {
        let mut workspace_options = self
            .workspaces
            .iter()
            .map(|workspace| agents_protocol::ViewSelectOption {
                value: workspace.id.clone(),
                label: workspace.name.clone(),
            })
            .collect::<Vec<_>>();
        if workspace_options.is_empty() {
            workspace_options.push(agents_protocol::ViewSelectOption {
                value: self.todo_workspace.clone(),
                label: "未选择工作区".to_string(),
            });
        }
        let can_create = self.active_workspace.is_some() || !self.todo_workspace.trim().is_empty();
        let child = vstack_gap(
            Spacing::Sm,
            vec![
                ViewNode::Input {
                    id: BOARD_TODO_TITLE.to_string(),
                    value: self.todo_title.clone(),
                    label: Some("标题".to_string()),
                    placeholder: Some("例如：修复登录超时".to_string()),
                    secret: false,
                },
                ViewNode::Textarea {
                    id: BOARD_TODO_PROMPT.to_string(),
                    value: self.todo_prompt.clone(),
                    label: Some("提示词".to_string()),
                    placeholder: Some("交给 Agent 的完整提示词".to_string()),
                    rows: 4,
                },
                select(
                    BOARD_TODO_AGENT,
                    Some("Agent"),
                    self.agents.clone(),
                    &self.todo_agent,
                ),
                select(
                    BOARD_TODO_WORKSPACE,
                    Some("工作区"),
                    workspace_options,
                    &self.todo_workspace,
                ),
                select(
                    BOARD_TODO_PRIORITY,
                    Some("优先级"),
                    priority_options(),
                    &self.todo_priority,
                ),
                hstack(vec![
                    ViewNode::Spacer,
                    small_button(BOARD_TODO_CANCEL_MODAL, "取消", Some("x")),
                    ViewNode::Button {
                        id: BOARD_TODO_CREATE.to_string(),
                        label: "创建待办".to_string(),
                        style: agents_protocol::ButtonStyle::Primary,
                        disabled: !can_create || self.todo_title.trim().is_empty(),
                        icon: Some("plus".to_string()),
                        tooltip: Some(if can_create {
                            "创建后可以在 worktree 里独立执行".to_string()
                        } else {
                            "先选择一个工作区".to_string()
                        }),
                        loading: false,
                        size: agents_protocol::ControlSize::Sm,
                    },
                ]),
            ],
        );
        ViewNode::Modal {
            id: MODAL_BOARD_TODO.to_string(),
            open: self.board_todo_open,
            title: "新建待办".to_string(),
            child: Box::new(child),
        }
    }
}

fn board_tone(status: SessionStatus) -> ColorToken {
    match status {
        SessionStatus::Idle => ColorToken::Muted,
        SessionStatus::Running => ColorToken::Primary,
        SessionStatus::WaitingApproval => ColorToken::Warning,
        SessionStatus::Error => ColorToken::Danger,
    }
}

fn todo_tone(status: TodoStatus) -> ColorToken {
    match status {
        TodoStatus::Queued => ColorToken::Muted,
        TodoStatus::Running => ColorToken::Primary,
        // 待审查不是「成功」：改动还没合入，给一个提醒色。
        TodoStatus::Review => ColorToken::Warning,
        TodoStatus::Merged => ColorToken::Success,
        TodoStatus::Failed => ColorToken::Danger,
        TodoStatus::Cancelled => ColorToken::Muted,
    }
}

fn priority_options() -> Vec<agents_protocol::ViewSelectOption> {
    vec![
        agents_protocol::ViewSelectOption {
            value: "0".to_string(),
            label: "低".to_string(),
        },
        agents_protocol::ViewSelectOption {
            value: "1".to_string(),
            label: "普通".to_string(),
        },
        agents_protocol::ViewSelectOption {
            value: "2".to_string(),
            label: "高".to_string(),
        },
    ]
}
