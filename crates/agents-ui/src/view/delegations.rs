//! 委托页：把一段提示词交给另一个 Agent，在指定工作区里独立执行。
//!
//! 每张卡片自带「进度 + 最新回执 + 引导输入 + 取消」，因为委托的典型用法就是
//! 「派出去之后盯着进度、中途补一句」。进度条只吃 0..=1 的有限数：`percent` 是
//! `u8`，这里先夹到 100 再除以 100，宿主不会因为一个 255 拒绝整棵树。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 委托页根节点。
    pub(crate) fn build_delegations_page(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    DELEGATIONS_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            text("委托"),
                            ViewNode::Spacer,
                            icon_button(DELEGATIONS_NEW, "plus", "新建委托"),
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_delegations_body()),
            ],
        )
    }

    /// 委托主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_delegations_body(&self) -> ViewNode {
        let body = if self.delegations.is_empty() {
            vstack_gap(
                Spacing::Sm,
                vec![empty(
                    "还没有委托",
                    "新建委托，让另一个 Agent 在指定工作区里执行任务",
                )],
            )
        } else {
            let cards: Vec<ViewNode> = self
                .delegations
                .iter()
                .take(MAX_DELEGATIONS)
                .enumerate()
                .map(|(index, delegation)| self.build_delegation_card(index, delegation))
                .collect();
            let mut children = cards;
            if self.delegations.len() > MAX_DELEGATIONS {
                children.push(muted_text(format!(
                    "另有 {} 个委托未展示",
                    self.delegations.len() - MAX_DELEGATIONS
                )));
            }
            vstack_gap(Spacing::Sm, children)
        };
        boxed(DELEGATIONS_BODY, Spacing::None, scroll_fill(body))
    }

    fn build_delegation_card(&self, index: usize, delegation: &DelegationVm) -> ViewNode {
        // 排队中的委托不报运行进度：`percent` 还是上一轮的残留值，照抄会让
        // 用户以为它已经在跑。进度条统一压在 0，等 daemon 推 running 再走。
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
                style: agents_protocol::TextStyle {
                    size: agents_protocol::TextSize::Sm,
                    weight: agents_protocol::TextWeight::Medium,
                    ..agents_protocol::TextStyle::default()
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
        head.push(muted_text(crate::text::truncate_chars(
            &delegation.task_id,
            24,
        )));
        if delegation.parent_session_id.is_some() {
            head.push(icon_button(
                &indexed(DELEGATION_JUMP_PARENT_PREFIX, index),
                "corner-up-left",
                "跳到发起委托的会话",
            ));
        }
        head.push(icon_button(
            &indexed(DELEGATION_JUMP_CHILD_PREFIX, index),
            "corner-down-right",
            "跳到子会话",
        ));

        // 排队时没有「正在执行的回合」可插话：Steer 输入换成一行说明，
        // 取消仍然可用（排队任务也能撤掉）。
        let actions = if queued.is_some() {
            hstack_wrap(vec![
                muted_text("排队中，暂不能追加引导"),
                ViewNode::Spacer,
                small_button(&indexed(DELEGATION_CANCEL_PREFIX, index), "取消", Some("x")),
            ])
        } else {
            hstack_wrap(vec![
                ViewNode::Input {
                    id: indexed(DELEGATION_STEER_PREFIX, index),
                    value: steer,
                    label: None,
                    placeholder: Some("追加引导".to_string()),
                    secret: false,
                },
                small_button(
                    &indexed(DELEGATION_STEER_SEND_PREFIX, index),
                    "引导",
                    Some("hand"),
                ),
                small_button(&indexed(DELEGATION_CANCEL_PREFIX, index), "取消", Some("x")),
            ])
        };

        boxed(
            &indexed(DELEGATION_ROW_PREFIX, index),
            Spacing::Sm,
            vstack_gap(
                Spacing::Xs,
                vec![
                    hstack(head),
                    muted_text(crate::text::truncate_chars(&delegation.prompt, 160)),
                    ViewNode::Progress {
                        value: f32::from(percent) / 100.0,
                        label: Some(format!("{percent}%")),
                    },
                    muted_text(crate::text::truncate_chars(&delegation.message, 120)),
                    actions,
                ],
            ),
        )
    }

    /// 新建委托的模态。
    pub(crate) fn build_delegation_modal(&self) -> ViewNode {
        let workspace_options: Vec<ViewSelectOption> = self
            .workspaces
            .iter()
            .take(64)
            .map(|workspace| option(workspace.id.clone(), workspace.name.clone()))
            .collect();
        let has_agent = self
            .agents
            .iter()
            .any(|option| option.value == self.delegation_modal.agent);
        let has_workspace = workspace_options
            .iter()
            .any(|option| option.value == self.delegation_modal.workspace_id);
        let can_submit =
            has_agent && has_workspace && !self.delegation_modal.prompt.trim().is_empty();

        ViewNode::Modal {
            id: MODAL_DELEGATION.to_string(),
            open: true,
            title: "新建委托".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    select(
                        DELEGATION_AGENT,
                        Some("目标 Agent"),
                        self.agents.clone(),
                        &self.delegation_modal.agent,
                    ),
                    select(
                        DELEGATION_WORKSPACE,
                        Some("工作区"),
                        workspace_options,
                        &self.delegation_modal.workspace_id,
                    ),
                    ViewNode::Textarea {
                        id: DELEGATION_PROMPT.to_string(),
                        value: self.delegation_modal.prompt.clone(),
                        label: Some("提示词".to_string()),
                        placeholder: Some("交给对方的完整任务描述".to_string()),
                        rows: 5,
                    },
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(DELEGATION_MODAL_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: DELEGATION_CONFIRM.to_string(),
                            label: "派出".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_submit,
                            icon: Some("send".to_string()),
                            tooltip: Some(if has_workspace && has_agent {
                                "对方会在自己的工作区里独立执行".to_string()
                            } else {
                                "先选一个 Agent 与工作区".to_string()
                            }),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }
}

pub(super) fn delegation_tone(status: &str) -> ColorToken {
    match status.trim().to_ascii_lowercase().as_str() {
        "done" | "success" => ColorToken::Success,
        "failed" | "error" => ColorToken::Danger,
        "running" | "queued" | "pending" => ColorToken::Primary,
        "cancelled" | "canceled" | "skipped" => ColorToken::Muted,
        _ => ColorToken::Muted,
    }
}
