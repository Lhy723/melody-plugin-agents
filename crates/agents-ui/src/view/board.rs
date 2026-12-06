//! 多 Agent 看板 + 待办队列。
//!
//! 看板回答的是「现在有几个 Agent 在跑、各自到哪一步」：顶部一张 `Canvas` 柱状图
//! 给总量，下面是每个会话一张卡片给细节。待办队列紧挨在看板下面 —— 两者本来就是
//! 同一条流水线（待办跑起来就变成看板上的一张卡）。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::*;

/// 卡片上限（`Grid` 硬上限是 120，这里按可读性再收一次）。
const MAX_CARDS: usize = 60;
/// 待办行上限。
const MAX_TODO_ROWS: usize = 20;

impl AgentsView {
    /// 看板页根节点。
    pub(crate) fn build_board(&self) -> ViewNode {
        vstack(vec![
            hstack_wrap(vec![
                text("多 Agent 并行监控"),
                ViewNode::Spacer,
                select(
                    BOARD_COLUMNS_SELECT,
                    Some("列数"),
                    board_column_options(),
                    &self.board_columns.to_string(),
                ),
                small_button(BOARD_REFRESH, "刷新", Some("refresh-cw")),
            ]),
            self.build_board_body(),
        ])
    }

    /// 看板主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_board_body(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();

        let load = crate::canvas::board_load_commands(&self.board, 640.0, 96.0);
        children.push(ViewNode::Canvas {
            id: "board-load".to_string(),
            width: 640.0,
            height: 96.0,
            commands: load,
        });

        if self.board.is_empty() {
            children.push(empty(
                "暂无运行中的会话",
                "在对话页发一条消息，这里就会出现对应的进度卡",
            ));
        } else {
            let cards: Vec<ViewNode> = self
                .board
                .iter()
                .take(MAX_CARDS)
                .enumerate()
                .map(|(index, card)| self.build_board_card(index, card))
                .collect();
            children.push(ViewNode::Grid {
                columns: self.board_columns,
                gap: Spacing::Sm,
                children: cards,
            });
            if self.board.len() > MAX_CARDS {
                children.push(muted_text(format!(
                    "另有 {} 个会话未展示",
                    self.board.len() - MAX_CARDS
                )));
            }
        }

        children.push(divider());
        children.push(hstack(vec![
            text("待办队列"),
            ViewNode::Spacer,
            small_button(BOARD_TODO_OPEN, "新建待办", Some("plus")),
        ]));
        children.extend(self.build_todo_rows());

        boxed(BOARD_BODY, Spacing::None, vstack_gap(Spacing::Sm, children))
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
                    hstack(vec![
                        small_button(
                            &indexed(BOARD_CARD_FOCUS_PREFIX, index),
                            "聚焦",
                            Some("crosshair"),
                        ),
                        small_button(
                            &indexed(BOARD_CARD_CANCEL_PREFIX, index),
                            "中止",
                            Some("square"),
                        ),
                    ]),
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

    fn build_todo_rows(&self) -> Vec<ViewNode> {
        if self.todos.is_empty() {
            return vec![muted_text("队列为空")];
        }
        let mut rows = Vec::new();
        for (index, todo) in self.todos.iter().take(MAX_TODO_ROWS).enumerate() {
            // 暂停与状态是两条轴：已暂停的待办仍可能是「待审查」，所以标一个
            // 独立的角标，而不是把 status 换成一个叫「已暂停」的假状态。
            let mut status_row = vec![badge(todo.status.label(), todo_tone(todo.status))];
            if todo.paused {
                status_row.push(badge("已暂停", ColorToken::Warning));
            }
            match todo.priority {
                2 => status_row.push(badge("高优先级", ColorToken::Danger)),
                0 => status_row.push(badge("低优先级", ColorToken::Muted)),
                _ => {}
            }
            let pause_action = if todo.paused {
                small_button(
                    &indexed(BOARD_TODO_RESUME_PREFIX, index),
                    "继续",
                    Some("play"),
                )
            } else {
                small_button(
                    &indexed(BOARD_TODO_PAUSE_PREFIX, index),
                    "暂停",
                    Some("pause"),
                )
            };
            let mut lead = status_row;
            lead.push(ViewNode::Text {
                id: None,
                content: crate::text::truncate_chars(&todo.title, 60),
                style: agents_protocol::TextStyle {
                    size: agents_protocol::TextSize::Sm,
                    ..agents_protocol::TextStyle::default()
                },
            });
            lead.push(ViewNode::Spacer);
            lead.push(small_button(
                &indexed(BOARD_TODO_RUN_PREFIX, index),
                "运行",
                Some("play"),
            ));
            lead.push(pause_action);
            // 合并按钮的可用性完全来自 daemon 的 `can_merge`：UI 不按状态猜，
            // 猜错就是把一个还没审查的改动合进主分支。暂停不影响合并 / 丢弃。
            lead.push(ViewNode::Button {
                id: indexed(BOARD_TODO_MERGE_PREFIX, index),
                label: "合并".to_string(),
                style: agents_protocol::ButtonStyle::Secondary,
                disabled: !todo.can_merge,
                icon: Some("git-merge".to_string()),
                tooltip: Some(if todo.can_merge {
                    "把 worktree 里的改动合并回当前分支".to_string()
                } else {
                    "需进入 review 状态".to_string()
                }),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            });
            lead.push(small_button(
                &indexed(BOARD_TODO_CANCEL_PREFIX, index),
                "取消",
                Some("x"),
            ));
            lead.push(small_button(
                &indexed(BOARD_TODO_CLEAN_PREFIX, index),
                "清理工作树",
                Some("trash"),
            ));
            lead.push(small_button(
                &indexed(BOARD_TODO_DISCARD_PREFIX, index),
                "丢弃",
                Some("trash"),
            ));
            let mut lines = vec![hstack(lead)];
            if !todo.diff_summary.trim().is_empty() {
                lines.push(muted_text(crate::text::truncate_chars(
                    &todo.diff_summary,
                    120,
                )));
            }
            rows.push(vstack_gap(Spacing::Xs, lines));
        }
        if self.todos.len() > MAX_TODO_ROWS {
            rows.push(muted_text(format!(
                "另有 {} 条待办",
                self.todos.len() - MAX_TODO_ROWS
            )));
        }
        rows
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
