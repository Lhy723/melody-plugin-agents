//! 多 Agent 看板 + 待办队列。
//!
//! 看板回答的是「现在有几个 Agent 在跑、各自到哪一步」：顶部一张 `Canvas` 柱状图
//! 给总量，下面是每个会话一张卡片给细节。待办队列紧挨在看板下面 —— 两者本来就是
//! 同一条流水线（待办跑起来就变成看板上的一张卡）。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::*;

/// 看板卡片的列数。
const BOARD_COLUMNS: u8 = 3;
/// 卡片上限（`Grid` 硬上限是 120，这里按可读性再收一次）。
const MAX_CARDS: usize = 60;
/// 待办行上限。
const MAX_TODO_ROWS: usize = 20;

impl AgentsView {
    /// 看板页根节点。
    pub(crate) fn build_board(&self) -> ViewNode {
        vstack(vec![
            hstack(vec![
                text("多 Agent 并行监控"),
                ViewNode::Spacer,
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
                columns: BOARD_COLUMNS,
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
        children.push(text("待办队列"));
        children.push(self.build_todo_composer());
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
                        content: crate::text::truncate_chars(&card.title, 60),
                        style: agents_protocol::TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            weight: agents_protocol::TextWeight::Medium,
                            ..agents_protocol::TextStyle::default()
                        },
                    },
                    muted_text(crate::text::truncate_chars(&card.agent_label, 40)),
                    ViewNode::Progress {
                        value: progress,
                        label: Some(crate::text::format_percent(progress)),
                    },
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

    fn build_todo_composer(&self) -> ViewNode {
        let can_create = self.active_workspace.is_some();
        vstack_gap(
            Spacing::Xs,
            vec![
                ViewNode::Input {
                    id: BOARD_TODO_TITLE.to_string(),
                    value: self.todo_title.clone(),
                    label: None,
                    placeholder: Some("待办标题（例如：修复登录超时）".to_string()),
                    secret: false,
                },
                ViewNode::Textarea {
                    id: BOARD_TODO_PROMPT.to_string(),
                    value: self.todo_prompt.clone(),
                    label: None,
                    placeholder: Some("交给 Agent 的完整提示词".to_string()),
                    rows: 3,
                },
                hstack(vec![
                    select(
                        BOARD_TODO_AGENT,
                        None,
                        self.agents.clone(),
                        &self.todo_agent,
                    ),
                    ViewNode::Spacer,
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
        )
    }

    fn build_todo_rows(&self) -> Vec<ViewNode> {
        if self.todos.is_empty() {
            return vec![muted_text("队列为空")];
        }
        let mut rows = Vec::new();
        for (index, todo) in self.todos.iter().take(MAX_TODO_ROWS).enumerate() {
            rows.push(hstack(vec![
                badge(todo.status.label(), todo_tone(todo.status)),
                ViewNode::Text {
                    content: crate::text::truncate_chars(&todo.title, 60),
                    style: agents_protocol::TextStyle {
                        size: agents_protocol::TextSize::Sm,
                        ..agents_protocol::TextStyle::default()
                    },
                },
                ViewNode::Spacer,
                small_button(&indexed(BOARD_TODO_RUN_PREFIX, index), "运行", Some("play")),
                small_button(
                    &indexed(BOARD_TODO_MERGE_PREFIX, index),
                    "合并",
                    Some("git-merge"),
                ),
                small_button(&indexed(BOARD_TODO_CANCEL_PREFIX, index), "取消", Some("x")),
                small_button(
                    &indexed(BOARD_TODO_CLEAN_PREFIX, index),
                    "清理工作树",
                    Some("trash-2"),
                ),
            ]));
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
