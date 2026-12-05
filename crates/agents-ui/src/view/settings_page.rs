//! 设置页与设置弹窗。
//!
//! 同一份表单既作为独立页面（`render_page(PageId::Settings)`）出现，也作为
//! `Modal` 叠在主界面上，两者共用 [`AgentsView::build_settings_body`]：一份实现，
//! 不会出现「页面里能改、弹窗里改不了」这种两套逻辑的漂移。
//!
//! 字段形态完全由 [`SettingSpec`] 决定，不按 `key` 名字写死 —— daemon 加一个
//! 设置项只需要多推一条 spec，UI 不用改。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 独立设置页。
    pub(crate) fn build_settings_page(&self) -> ViewNode {
        ViewNode::Page {
            sidebar: None,
            content: Box::new(vstack(vec![
                hstack(vec![
                    text("设置"),
                    ViewNode::Spacer,
                    small_button(SETTINGS_CLOSE, "关闭", Some("x")),
                ]),
                self.build_settings_body(),
            ])),
        }
    }

    /// 设置主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_settings_body(&self) -> ViewNode {
        let tab_specs: Vec<agents_protocol::TabSpec> = SettingsTab::ALL
            .into_iter()
            .map(|section| tab(section.id(), section.label()))
            .collect();

        let mut children = vec![tabs(SETTINGS_TABS, tab_specs, self.settings_tab.id())];
        children.push(match self.settings_tab {
            SettingsTab::General => self.build_general_section(),
            SettingsTab::Skills => self.build_skills_section(),
            SettingsTab::Mcp => self.build_mcp_section(),
            SettingsTab::Agents => self.build_agents_section(),
            SettingsTab::Automations => self.build_automations_section(),
            SettingsTab::Sync => self.build_sync_section(),
        });

        boxed(SETTINGS_BODY, Spacing::None, vstack(children))
    }

    fn build_general_section(&self) -> ViewNode {
        if self.schema.is_empty() {
            return empty("没有可配置项", "plugin.toml 里还没有声明 [[settings]]");
        }
        let mut fields = Vec::new();
        for (index, spec) in self.schema.iter().enumerate() {
            let node_id = self
                .field_ids
                .get(index)
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| format!("{SETTINGS_FIELD_PREFIX}{index}"));
            fields.push(self.build_setting_field(&node_id, spec));
        }
        fields.push(hstack(vec![
            ViewNode::Spacer,
            small_button(SETTINGS_RESET, "还原", Some("rotate-ccw")),
            ViewNode::Button {
                id: SETTINGS_SAVE.to_string(),
                label: "保存".to_string(),
                style: agents_protocol::ButtonStyle::Primary,
                disabled: !self.settings_dirty,
                icon: Some("save".to_string()),
                tooltip: Some(if self.settings_dirty {
                    "只提交改动过的键".to_string()
                } else {
                    "没有改动".to_string()
                }),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
        ]));
        vstack(fields)
    }

    fn build_setting_field(&self, node_id: &str, spec: &SettingSpec) -> ViewNode {
        let value = self.draft.get(&spec.key);
        match &spec.kind {
            SettingKind::Bool => ViewNode::Switch {
                id: node_id.to_string(),
                label: spec.label.clone(),
                value: value.and_then(|value| value.as_bool()).unwrap_or(false),
                description: None,
            },
            SettingKind::Number { .. } => {
                let (min, max, step) = spec.number_bounds().unwrap_or((0.0, 100.0, 1.0));
                let current = value
                    .and_then(|value| value.as_number())
                    .unwrap_or(min)
                    .clamp(min, max) as f32;
                // `f64 → f32` 溢出会变 inf，宿主的 Slider 会直接拒绝整棵树。
                // 声明写得再离谱也不能让页面白屏，这里退化成 0..100。
                let (min, max, step) = if (min as f32).is_finite()
                    && (max as f32).is_finite()
                    && (step as f32).is_finite()
                {
                    (min, max, step)
                } else {
                    (0.0, 100.0, 1.0)
                };
                let current = if current.is_finite() {
                    current.clamp(min as f32, max as f32)
                } else {
                    min as f32
                };
                vstack_gap(
                    Spacing::Xs,
                    vec![
                        muted_text(format!("{}（{min} ~ {max}，步长 {step}）", spec.label)),
                        ViewNode::Slider {
                            id: node_id.to_string(),
                            label: String::new(),
                            value: current,
                            min: min as f32,
                            max: max as f32,
                            step: step as f32,
                        },
                    ],
                )
            }
            SettingKind::Text => ViewNode::Input {
                id: node_id.to_string(),
                value: value
                    .and_then(|value| value.as_text())
                    .unwrap_or_default()
                    .to_string(),
                label: Some(spec.label.clone()),
                placeholder: None,
                secret: false,
            },
            SettingKind::Select { options } => {
                let selected = value
                    .and_then(|value| value.as_text())
                    .unwrap_or_default()
                    .to_string();
                ViewNode::Select {
                    id: node_id.to_string(),
                    label: Some(spec.label.clone()),
                    placeholder: None,
                    options: options.clone(),
                    selected: options
                        .iter()
                        .find(|option| option.value == selected)
                        .map(|option| option.value.clone()),
                    disabled: false,
                }
            }
        }
    }

    fn build_skills_section(&self) -> ViewNode {
        let mut rows: Vec<ViewNode> = Vec::new();
        rows.push(hstack(vec![
            ViewNode::Input {
                id: SKILLS_NAME.to_string(),
                value: self.skill_name.clone(),
                label: None,
                placeholder: Some("技能名（如 code-review）".to_string()),
                secret: false,
            },
            select(SKILLS_AGENT, None, self.agents.clone(), &self.skill_agent),
            small_button(SKILLS_INSTALL, "安装", Some("download")),
        ]));
        if self.skills.is_empty() {
            rows.push(empty("还没有安装技能", "输入技能名并选择目标 Agent"));
        } else {
            for (index, skill) in self.skills.iter().take(48).enumerate() {
                rows.push(hstack(vec![
                    ViewNode::Switch {
                        id: indexed(SKILL_TOGGLE_PREFIX, index),
                        label: crate::text::truncate_chars(&skill.name, 40),
                        value: skill.enabled,
                        description: Some(format!("Agent：{}", skill.agent_id)),
                    },
                    ViewNode::Spacer,
                    small_button(
                        &indexed(SKILL_REMOVE_PREFIX, index),
                        "卸载",
                        Some("trash-2"),
                    ),
                ]));
            }
        }
        vstack_gap(Spacing::Sm, rows)
    }

    fn build_mcp_section(&self) -> ViewNode {
        let mut rows: Vec<ViewNode> = Vec::new();
        rows.push(ViewNode::Textarea {
            id: MCP_SPEC.to_string(),
            value: self.mcp_spec.clone(),
            label: None,
            placeholder: Some(
                "MCP Server 规格（JSON）：{\"name\":\"...\",\"transport\":\"stdio\"}".to_string(),
            ),
            rows: 4,
        });
        rows.push(hstack(vec![
            ViewNode::Spacer,
            small_button(MCP_ADD, "新增", Some("plus")),
        ]));
        if self.mcp.is_empty() {
            rows.push(empty("还没有 MCP Server", "粘贴规格 JSON 后点「新增」"));
        } else {
            for (index, server) in self.mcp.iter().take(48).enumerate() {
                rows.push(hstack(vec![
                    ViewNode::Switch {
                        id: indexed(MCP_TOGGLE_PREFIX, index),
                        label: crate::text::truncate_chars(&server.name, 40),
                        value: server.enabled,
                        description: Some(server.transport.clone()),
                    },
                    ViewNode::Spacer,
                    small_button(&indexed(MCP_REMOVE_PREFIX, index), "移除", Some("trash-2")),
                ]));
            }
        }
        vstack_gap(Spacing::Sm, rows)
    }

    fn build_automations_section(&self) -> ViewNode {
        if self.automations.is_empty() {
            return empty("没有自动化任务", "在 daemon 里创建 Cron 任务后会显示在这里");
        }
        let mut rows = Vec::new();
        for (index, automation) in self.automations.iter().take(48).enumerate() {
            rows.push(hstack(vec![
                ViewNode::Switch {
                    id: indexed(AUTOMATION_TOGGLE_PREFIX, index),
                    label: crate::text::truncate_chars(&automation.name, 40),
                    value: automation.enabled,
                    description: Some(format!("Cron：{}", automation.cron)),
                },
                ViewNode::Spacer,
                badge(
                    if automation.last_status.trim().is_empty() {
                        "未运行".to_string()
                    } else {
                        status_label(&automation.last_status)
                    },
                    ColorToken::Muted,
                ),
            ]));
        }
        vstack_gap(Spacing::Sm, rows)
    }

    fn build_sync_section(&self) -> ViewNode {
        let can_restore = !self.restore_path.trim().is_empty();
        vstack_gap(
            Spacing::Sm,
            vec![
                ViewNode::Switch {
                    id: SYNC_LOCAL_SERVER.to_string(),
                    label: "本地接口服务".to_string(),
                    value: self.local_server,
                    description: Some("仅监听 127.0.0.1，提供 JSON API".to_string()),
                },
                ViewNode::Input {
                    id: SYNC_BACKUP_PATH.to_string(),
                    value: self.backup_path.clone(),
                    label: Some("备份目录".to_string()),
                    placeholder: Some("/Users/you/Backups/melody-agents".to_string()),
                    secret: false,
                },
                hstack(vec![
                    ViewNode::Spacer,
                    small_button(SYNC_BACKUP, "立即备份", Some("archive")),
                ]),
                divider(),
                text("备份与恢复"),
                ViewNode::Input {
                    id: SYNC_RESTORE_PATH.to_string(),
                    value: self.restore_path.clone(),
                    label: Some("恢复来源".to_string()),
                    placeholder: Some("选一个备份目录，先确认再覆盖".to_string()),
                    secret: false,
                },
                hstack(vec![
                    ViewNode::Spacer,
                    ViewNode::Button {
                        id: SYNC_RESTORE_OPEN.to_string(),
                        label: "从备份恢复".to_string(),
                        style: ButtonStyle::Danger,
                        disabled: !can_restore,
                        icon: Some("archive-restore".to_string()),
                        tooltip: Some(if can_restore {
                            "会覆盖当前数据库，需要二次确认".to_string()
                        } else {
                            "先填一个备份目录".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                ]),
                self.build_restore_result(),
                divider(),
                hstack(vec![
                    select(
                        SYNC_CONFIG,
                        Some("同步目标"),
                        self.sync_configs.clone(),
                        &self.sync_config,
                    ),
                    small_button(SYNC_NOW, "立即同步", Some("refresh-cw")),
                ]),
            ],
        )
    }

    /// 恢复结果提示（成功后才出现）。
    fn build_restore_result(&self) -> ViewNode {
        let body = match &self.restore_result {
            Some((path, message)) => alert(
                "备份已恢复",
                Some(format!(
                    "{}\n来源：{}",
                    crate::text::truncate_chars(message, 240),
                    crate::text::truncate_chars(path, 120)
                )),
                ColorToken::Success,
            ),
            None => ViewNode::Spacer,
        };
        boxed(RESTORE_RESULT, Spacing::None, body)
    }

    /// 「Agent 管理」：内置预设 + 自定义 Agent + 新建表单。
    ///
    /// 宿主 `Table` 的单元格只能是字符串，放不下按钮，所以「测试 / 删除」拆成
    /// 表格下面的一行行操作，与自动化页同一套做法（见 `automations.rs`）。
    fn build_agents_section(&self) -> ViewNode {
        let builtin: Vec<CustomAgentVm> = self
            .custom_agents
            .iter()
            .filter(|agent| agent.builtin)
            .cloned()
            .collect();
        let custom: Vec<CustomAgentVm> = self
            .custom_agents
            .iter()
            .filter(|agent| !agent.builtin)
            .cloned()
            .collect();

        let mut rows: Vec<ViewNode> = Vec::new();
        rows.push(text("内置预设"));
        if builtin.is_empty() {
            // daemon 还没推注册表时也要有内容：兜底列表来自 model，
            // 命令列写「—」而不是编一个假命令。
            let fallback_rows: Vec<Vec<String>> = self
                .agents
                .iter()
                .take(MAX_CUSTOM_AGENTS)
                .map(|option| {
                    vec![
                        crate::text::truncate_chars(&option.label, 40),
                        "—".to_string(),
                        "内置".to_string(),
                    ]
                })
                .collect();
            if fallback_rows.is_empty() {
                rows.push(muted_text("还没有可用的内置 Agent"));
            } else {
                rows.push(ViewNode::Table {
                    headers: vec!["名称".to_string(), "命令".to_string(), "来源".to_string()],
                    rows: fallback_rows,
                });
            }
        } else {
            rows.push(ViewNode::Table {
                headers: vec!["名称".to_string(), "命令".to_string(), "来源".to_string()],
                rows: builtin
                    .iter()
                    .take(MAX_CUSTOM_AGENTS)
                    .map(|agent| {
                        vec![
                            crate::text::truncate_chars(&agent.name, 40),
                            crate::text::truncate_chars(&agent.command, 60),
                            "内置".to_string(),
                        ]
                    })
                    .collect(),
            });
        }

        rows.push(divider());
        rows.push(text("自定义 Agent"));
        if custom.is_empty() {
            rows.push(muted_text("还没有自定义 Agent，用下面的表单加一个"));
        } else {
            rows.push(ViewNode::Table {
                headers: vec!["名称".to_string(), "命令".to_string()],
                rows: custom
                    .iter()
                    .take(MAX_CUSTOM_AGENTS)
                    .map(|agent| {
                        vec![
                            crate::text::truncate_chars(&agent.name, 40),
                            crate::text::truncate_chars(&agent.command, 60),
                        ]
                    })
                    .collect(),
            });
            // 行操作与表格同序，但 id 里的序号是**原始列表下标** —— 事件回来时
            // 只能按原始列表定位，用过滤后的下标会打在内置预设上。
            for (index, agent) in self
                .custom_agents
                .iter()
                .enumerate()
                .filter(|(_, agent)| !agent.builtin)
                .take(MAX_CUSTOM_AGENTS)
            {
                let mut actions = vec![
                    ViewNode::Text {
                        content: crate::text::truncate_chars(&agent.name, 32),
                        style: agents_protocol::TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            ..agents_protocol::TextStyle::default()
                        },
                    },
                    ViewNode::Spacer,
                ];
                if !agent.args.trim().is_empty() {
                    actions.push(muted_text(format!(
                        "参数 {}",
                        crate::text::truncate_chars(&agent.args, 40)
                    )));
                }
                actions.push(small_button(
                    &indexed(CUSTOM_AGENT_TEST_PREFIX, index),
                    "测试",
                    Some("plug"),
                ));
                actions.push(small_button(
                    &indexed(CUSTOM_AGENT_REMOVE_PREFIX, index),
                    "删除",
                    Some("trash-2"),
                ));
                rows.push(hstack_wrap(actions));
            }
        }

        rows.push(divider());
        rows.push(text("新建自定义 Agent"));
        rows.push(hstack_wrap(vec![
            ViewNode::Input {
                id: CUSTOM_AGENT_NAME.to_string(),
                value: self.custom_agent_name.clone(),
                label: None,
                placeholder: Some("名称（如：本地小模型）".to_string()),
                secret: false,
            },
            ViewNode::Input {
                id: CUSTOM_AGENT_COMMAND.to_string(),
                value: self.custom_agent_command.clone(),
                label: None,
                placeholder: Some("命令（如：ollama）".to_string()),
                secret: false,
            },
        ]));
        rows.push(hstack_wrap(vec![
            ViewNode::Input {
                id: CUSTOM_AGENT_ARGS.to_string(),
                value: self.custom_agent_args.clone(),
                label: None,
                placeholder: Some("参数（如：run qwen2.5-coder）".to_string()),
                secret: false,
            },
            ViewNode::Input {
                id: CUSTOM_AGENT_ENV.to_string(),
                value: self.custom_agent_env.clone(),
                label: None,
                placeholder: Some("环境变量（KEY=VALUE，一行一条）".to_string()),
                secret: false,
            },
        ]));
        let can_create = !self.custom_agent_name.trim().is_empty()
            && !self.custom_agent_command.trim().is_empty();
        rows.push(hstack(vec![
            ViewNode::Spacer,
            ViewNode::Button {
                id: CUSTOM_AGENT_CREATE.to_string(),
                label: "添加".to_string(),
                style: ButtonStyle::Primary,
                disabled: !can_create,
                icon: Some("plus".to_string()),
                tooltip: Some(if can_create {
                    "daemon 会先跑一次启动检查".to_string()
                } else {
                    "名称与命令都不能为空".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        vstack_gap(Spacing::Sm, rows)
    }
}
