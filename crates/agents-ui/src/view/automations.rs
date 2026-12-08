//! 自动化页：Cron 任务列表 + 新建/编辑模态 + 运行历史。
//!
//! 宿主 `Table` 的单元格只能是字符串，放不下按钮；所以页面拆成两段同一份数据：
//! 上面一张 `Table` 给「名称 / Cron / 启用 / 上次状态 / 下次运行」的横向对照，
//! 下面一行行「立即运行 / 历史 / 编辑 / 删除」给操作。两段都按**下标**取自动化，
//! id 前缀相同（`automations-run-0` 与 `automations-edit-0` 指向同一条），不会
//! 出现「表格第二行、按钮却作用在第一条」这种错位。
//!
//! 运行历史是另一个弹窗：它按 `automation_id` 存，`RefreshAutomationHistory` 只
//! 拉一条的记录，不重发整张自动化列表。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 自动化页根节点：左列表 + 右详情与执行历史。
    pub(crate) fn build_automations_page(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    AUTOMATIONS_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            text("自动化"),
                            ViewNode::Spacer,
                            ViewNode::Button {
                                id: AUTOMATIONS_NEW.to_string(),
                                label: "新建自动化".to_string(),
                                style: ButtonStyle::Primary,
                                disabled: false,
                                icon: Some("plus".to_string()),
                                tooltip: Some("用 Cron 表达式定时执行一段提示词".to_string()),
                                loading: false,
                                size: ControlSize::Sm,
                            },
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_automations_body()),
            ],
        )
    }

    /// 自动化主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_automations_body(&self) -> ViewNode {
        if self.automations.is_empty() {
            return boxed(
                AUTOMATIONS_BODY,
                Spacing::None,
                vstack_gap(
                    Spacing::Sm,
                    vec![empty(
                        "还没有自动化任务",
                        "点右上角「新建自动化」，用 Cron 定时把提示词交给 Agent",
                    )],
                ),
            );
        }
        let content = ViewNode::Split {
            fill: true,
            id: Some(AUTOMATIONS_SPLIT.to_string()),
            direction: agents_protocol::SplitDirection::Horizontal,
            resizable: true,
            first: Box::new(self.build_automation_list()),
            second: Box::new(self.build_automation_detail()),
            ratio: 0.38,
        };
        boxed(AUTOMATIONS_BODY, Spacing::None, content)
    }

    fn build_automation_list(&self) -> ViewNode {
        let selected = self.selected_automation_id();
        let mut rows: Vec<ViewNode> = Vec::new();
        for (index, automation) in self
            .automations
            .iter()
            .take(MAX_AUTOMATION_ROWS)
            .enumerate()
        {
            let mut row = vec![
                badge(
                    if automation.running {
                        "运行中"
                    } else if automation.enabled {
                        "启用"
                    } else {
                        "停用"
                    },
                    if automation.running {
                        ColorToken::Primary
                    } else if automation.enabled {
                        ColorToken::Success
                    } else {
                        ColorToken::Muted
                    },
                ),
                ViewNode::Text {
                    id: None,
                    content: crate::text::truncate_chars(&automation.name, 32),
                    style: agents_protocol::TextStyle {
                        size: agents_protocol::TextSize::Sm,
                        ..agents_protocol::TextStyle::default()
                    },
                },
                ViewNode::Spacer,
            ];
            row.push(ViewNode::Button {
                id: indexed(AUTOMATIONS_RUN_PREFIX, index),
                label: String::new(),
                style: agents_protocol::ButtonStyle::Ghost,
                disabled: automation.running,
                icon: Some("play".to_string()),
                tooltip: Some(if automation.running {
                    "该自动化正在运行".to_string()
                } else {
                    "立即运行".to_string()
                }),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            });
            row.push(icon_button(
                &indexed(AUTOMATION_TOGGLE_BTN_PREFIX, index),
                if automation.enabled { "pause" } else { "play" },
                if automation.enabled {
                    "停用这条自动化"
                } else {
                    "启用这条自动化"
                },
            ));
            row.push(icon_button(
                &indexed(AUTOMATIONS_EDIT_PREFIX, index),
                "pencil",
                "编辑",
            ));
            row.push(icon_button(
                &indexed(AUTOMATIONS_DELETE_PREFIX, index),
                "trash",
                "删除",
            ));
            let is_selected = selected.as_deref() == Some(automation.id.as_str());
            let mut node = ViewNode::Box {
                width: None,
                max_height: None,
                fill: false,
                context_menu: Vec::new(),
                id: Some(indexed(AUTOMATION_SELECT_PREFIX, index)),
                padding: Spacing::Xs,
                radius: agents_protocol::RadiusToken::Sm,
                background: is_selected.then_some(ColorToken::Surface),
                border: Some(if is_selected {
                    ColorToken::Primary
                } else {
                    ColorToken::Border
                }),
                max_width: None,
                clickable: true,
                accept_drops: false,
                child: Box::new(vstack_gap(
                    Spacing::Xs,
                    vec![
                        hstack_wrap(row),
                        muted_text(format!(
                            "{} · 下次运行 {}",
                            crate::text::truncate_chars(&automation.cron, 28),
                            next_run_label(automation)
                        )),
                    ],
                )),
            };
            if let ViewNode::Box { id, .. } = &mut node {
                *id = Some(indexed(AUTOMATION_SELECT_PREFIX, index));
            }
            rows.push(node);
        }
        if self.automations.len() > MAX_AUTOMATION_ROWS {
            rows.push(muted_text(format!(
                "另有 {} 条未展示",
                self.automations.len() - MAX_AUTOMATION_ROWS
            )));
        }
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: true,
            context_menu: Vec::new(),
            id: Some(AUTOMATIONS_LIST.to_string()),
            padding: Spacing::Xs,
            radius: agents_protocol::RadiusToken::Sm,
            background: None,
            border: Some(ColorToken::Border),
            max_width: None,
            clickable: false,
            accept_drops: false,
            child: Box::new(scroll_fill(vstack_gap(Spacing::Xs, rows))),
        }
    }

    pub(crate) fn build_automation_detail(&self) -> ViewNode {
        let Some(automation) = self.automations.iter().find(|automation| {
            Some(automation.id.as_str()) == self.selected_automation_id().as_deref()
        }) else {
            return boxed(
                AUTOMATIONS_DETAIL,
                Spacing::None,
                empty("选择一条自动化", "左侧列表里点一条查看详情与执行历史"),
            );
        };
        let index = self
            .automations
            .iter()
            .position(|item| item.id == automation.id)
            .unwrap_or(0);
        let mut children = vec![
            hstack_wrap(vec![
                text(crate::text::truncate_chars(&automation.name, 60)),
                badge(
                    if automation.running {
                        "运行中"
                    } else if automation.enabled {
                        "启用"
                    } else {
                        "停用"
                    },
                    if automation.running {
                        ColorToken::Primary
                    } else if automation.enabled {
                        ColorToken::Success
                    } else {
                        ColorToken::Muted
                    },
                ),
                ViewNode::Spacer,
            ]),
            hstack_wrap(vec![
                muted_text("Cron"),
                text(crate::text::truncate_chars(&automation.cron, 60)),
                ViewNode::Spacer,
                muted_text(next_run_label(automation)),
            ]),
            hstack_wrap(vec![
                icon_button(
                    &indexed(AUTOMATION_DETAIL_RUN_PREFIX, index),
                    "play",
                    "立即运行",
                ),
                icon_button(
                    &indexed(AUTOMATION_DETAIL_HISTORY_PREFIX, index),
                    "archive-restore",
                    "加载执行历史",
                ),
                icon_button(
                    &indexed(AUTOMATION_DETAIL_EDIT_PREFIX, index),
                    "pencil",
                    "编辑",
                ),
                icon_button(
                    &indexed(AUTOMATION_DETAIL_DELETE_PREFIX, index),
                    "trash",
                    "删除",
                ),
            ]),
        ];
        if let Some(prompt) = automation
            .prompt
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            children.push(muted_text("提示词"));
            children.push(muted_text(crate::text::truncate_chars(prompt, 600)));
        }
        children.push(divider());
        children.push(hstack(vec![text("执行历史"), ViewNode::Spacer]));
        match self.automation_history.get(&automation.id) {
            None => children.push(muted_text("点击「加载执行历史」拉取最近记录")),
            Some(runs) if runs.is_empty() => children.push(muted_text("还没有执行记录")),
            Some(runs) => {
                let rows: Vec<Vec<String>> = runs
                    .iter()
                    .take(40)
                    .map(|run| {
                        vec![
                            crate::text::truncate_chars(
                                &crate::text::format_unix_minute(run.started_at),
                                24,
                            ),
                            status_label(&run.status),
                            crate::text::truncate_chars(&run.summary, 80),
                        ]
                    })
                    .collect();
                children.push(ViewNode::Table {
                    headers: vec![
                        "开始时间".to_string(),
                        "状态".to_string(),
                        "摘要".to_string(),
                    ],
                    rows,
                });
            }
        }
        boxed(
            AUTOMATIONS_DETAIL,
            Spacing::Sm,
            scroll_fill(vstack_gap(Spacing::Xs, children)),
        )
    }

    /// 当前选中的自动化 id（失效时回落到第一条）。
    fn selected_automation_id(&self) -> Option<String> {
        self.automation_selected
            .clone()
            .filter(|id| {
                self.automations
                    .iter()
                    .any(|automation| &automation.id == id)
            })
            .or_else(|| {
                self.automations
                    .first()
                    .map(|automation| automation.id.clone())
            })
    }

    /// 新建 / 编辑自动化的模态。
    pub(crate) fn build_automation_modal(&self) -> ViewNode {
        let workspace_options: Vec<ViewSelectOption> = self
            .workspaces
            .iter()
            .take(64)
            .map(|workspace| option(workspace.id.clone(), workspace.name.clone()))
            .collect();
        let has_workspace = workspace_options
            .iter()
            .any(|option| option.value == self.automation_modal.workspace_id);
        let can_submit = !self.automation_modal.name.trim().is_empty()
            && !self.automation_modal.cron.trim().is_empty()
            && has_workspace;

        let editing = self.automation_modal.id.is_some();
        ViewNode::Modal {
            id: MODAL_AUTOMATION.to_string(),
            open: true,
            title: if editing {
                "编辑自动化".to_string()
            } else {
                "新建自动化".to_string()
            },
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    ViewNode::Input {
                        id: AUTOMATIONS_NAME.to_string(),
                        value: self.automation_modal.name.clone(),
                        label: Some("名称".to_string()),
                        placeholder: Some("例如：每日回归".to_string()),
                        secret: false,
                    },
                    ViewNode::Input {
                        id: AUTOMATIONS_CRON.to_string(),
                        value: self.automation_modal.cron.clone(),
                        label: Some("Cron 表达式".to_string()),
                        placeholder: Some("0 9 * * 1-5".to_string()),
                        secret: false,
                    },
                    ViewNode::Textarea {
                        id: AUTOMATIONS_PROMPT.to_string(),
                        value: self.automation_modal.prompt.clone(),
                        label: Some("提示词".to_string()),
                        placeholder: Some(if editing {
                            "留空表示不修改原提示词".to_string()
                        } else {
                            "到点后交给 Agent 的完整任务描述".to_string()
                        }),
                        rows: 4,
                    },
                    select(
                        AUTOMATIONS_WORKSPACE,
                        Some("工作区"),
                        workspace_options,
                        &self.automation_modal.workspace_id,
                    ),
                    // 新建时 `AutomationCreate` 没有 enabled 字段（daemon 一律落地为
                    // 启用），所以创建态固定显示「启用」，避免给出一个改了也没用的开关。
                    ViewNode::Switch {
                        id: AUTOMATIONS_ENABLED.to_string(),
                        label: "启用".to_string(),
                        value: if editing {
                            self.automation_modal.enabled
                        } else {
                            true
                        },
                        description: Some(if editing {
                            "关闭后到点也不会运行".to_string()
                        } else {
                            "新建后默认启用，创建后可随时停用".to_string()
                        }),
                    },
                    ViewNode::Switch {
                        id: AUTOMATIONS_CATCH_UP.to_string(),
                        label: "错过补跑".to_string(),
                        value: self.automation_modal.catch_up_missed,
                        description: Some(if self.automation_modal.catch_up_missed {
                            "插件离线期间错过的计划，启动后补跑一次".to_string()
                        } else {
                            "错过只写一条 skipped 审计记录，不补跑".to_string()
                        }),
                    },
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(AUTOMATIONS_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: AUTOMATIONS_CONFIRM.to_string(),
                            label: if editing {
                                "保存".to_string()
                            } else {
                                "创建".to_string()
                            },
                            style: ButtonStyle::Primary,
                            disabled: !can_submit,
                            icon: Some("check".to_string()),
                            tooltip: Some(if has_workspace {
                                "先选定工作区，任务会在它的目录里执行".to_string()
                            } else {
                                "还没有工作区，先新建一个".to_string()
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

/// 「下次运行」列：停用的自动化不会跑，直接说明，而不是显示一个过去的时刻。
fn next_run_label(automation: &AutomationVm) -> String {
    if !automation.enabled {
        return "已停用".to_string();
    }
    match automation.next_run_at {
        Some(at) => crate::text::format_unix_minute(at),
        None => "—".to_string(),
    }
}

impl AgentsView {
    /// 自动化运行历史（弹窗）。
    pub(crate) fn build_automation_history_modal(&self) -> ViewNode {
        let automation_id = self.automation_history_open.clone().unwrap_or_default();
        let name = self
            .automations
            .iter()
            .find(|automation| automation.id == automation_id)
            .map(|automation| automation.name.clone())
            .unwrap_or_default();
        let runs = self
            .automation_history
            .get(&automation_id)
            .cloned()
            .unwrap_or_default();

        let body = if runs.is_empty() {
            empty(
                "还没有运行记录",
                "点「立即运行」或等到下一次触发后，这里会出现历史",
            )
        } else {
            let headers = vec![
                "开始时间".to_string(),
                "状态".to_string(),
                "摘要".to_string(),
            ];
            let rows: Vec<Vec<String>> = runs
                .iter()
                .take(MAX_AUTOMATION_RUNS)
                .map(|run| {
                    vec![
                        crate::text::format_unix_minute(run.started_at),
                        status_label(&run.status),
                        crate::text::truncate_chars(&run.summary, 200),
                    ]
                })
                .collect();
            ViewNode::Table { headers, rows }
        };

        ViewNode::Modal {
            id: MODAL_AUTOMATION_HISTORY.to_string(),
            open: true,
            title: if name.trim().is_empty() {
                "运行历史".to_string()
            } else {
                format!("运行历史 · {}", crate::text::truncate_chars(&name, 40))
            },
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    body,
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(AUTOMATION_HISTORY_CLOSE, "关闭", Some("x")),
                    ]),
                ],
            )),
        }
    }
}
