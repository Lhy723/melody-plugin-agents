//! 自动化页：Cron 任务列表 + 新建/编辑模态。
//!
//! 宿主 `Table` 的单元格只能是字符串，放不下按钮；所以页面拆成两段同一份数据：
//! 上面一张 `Table` 给「名称 / Cron / 启用 / 上次状态」的横向对照，下面一行行
//! 「立即运行 / 编辑 / 删除」给操作。两段都按**下标**取自动化，id 前缀相同
//! （`automations-run-0` 与 `automations-edit-0` 指向同一条），不会出现
//! 「表格第二行、按钮却作用在第一条」这种错位。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 自动化页根节点。
    pub(crate) fn build_automations_page(&self) -> ViewNode {
        let mut header = vec![text("定时把提示词交给 Agent 执行"), ViewNode::Spacer];
        if !self.automations.is_empty() {
            header.push(small_button(AUTOMATIONS_NEW, "新建自动化", Some("plus")));
        }
        vstack(vec![hstack(header), self.build_automations_body()])
    }

    /// 自动化主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_automations_body(&self) -> ViewNode {
        let body = if self.automations.is_empty() {
            vstack_gap(
                Spacing::Sm,
                vec![
                    empty(
                        "还没有自动化任务",
                        "用 Cron 表达式定时把一段提示词交给 Agent 执行",
                    ),
                    hstack(vec![small_button(
                        AUTOMATIONS_NEW,
                        "新建自动化",
                        Some("plus"),
                    )]),
                ],
            )
        } else {
            vstack_gap(
                Spacing::Sm,
                vec![
                    automation_table(&self.automations),
                    muted_text("行操作"),
                    vstack_gap(Spacing::Xs, self.build_automation_actions()),
                ],
            )
        };
        boxed(AUTOMATIONS_BODY, Spacing::None, body)
    }

    fn build_automation_actions(&self) -> Vec<ViewNode> {
        let mut rows = Vec::new();
        for (index, automation) in self
            .automations
            .iter()
            .take(MAX_AUTOMATION_ROWS)
            .enumerate()
        {
            rows.push(hstack(vec![
                badge(
                    if automation.enabled {
                        "启用"
                    } else {
                        "停用"
                    },
                    if automation.enabled {
                        ColorToken::Success
                    } else {
                        ColorToken::Muted
                    },
                ),
                ViewNode::Text {
                    content: crate::text::truncate_chars(&automation.name, 40),
                    style: agents_protocol::TextStyle {
                        size: agents_protocol::TextSize::Sm,
                        ..agents_protocol::TextStyle::default()
                    },
                },
                ViewNode::Spacer,
                small_button(
                    &indexed(AUTOMATIONS_RUN_PREFIX, index),
                    "立即运行",
                    Some("play"),
                ),
                small_button(
                    &indexed(AUTOMATIONS_EDIT_PREFIX, index),
                    "编辑",
                    Some("pencil"),
                ),
                small_button(
                    &indexed(AUTOMATIONS_DELETE_PREFIX, index),
                    "删除",
                    Some("trash-2"),
                ),
            ]));
        }
        if self.automations.len() > MAX_AUTOMATION_ROWS {
            rows.push(muted_text(format!(
                "另有 {} 条自动化未展示",
                self.automations.len() - MAX_AUTOMATION_ROWS
            )));
        }
        rows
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
                                "先选定工作区，daemon 会在它的目录里执行".to_string()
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

fn automation_table(automations: &[AutomationVm]) -> ViewNode {
    let headers = vec![
        "名称".to_string(),
        "Cron".to_string(),
        "启用".to_string(),
        "上次状态".to_string(),
    ];
    let rows: Vec<Vec<String>> = automations
        .iter()
        .take(MAX_AUTOMATION_ROWS)
        .map(|automation| {
            vec![
                crate::text::truncate_chars(&automation.name, 40),
                crate::text::truncate_chars(&automation.cron, 40),
                if automation.enabled {
                    "启用".to_string()
                } else {
                    "停用".to_string()
                },
                if automation.last_status.trim().is_empty() {
                    "未运行".to_string()
                } else {
                    status_label(&automation.last_status)
                },
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}
