//! 设置页与设置弹窗。
//!
//! 同一份表单既作为独立页面（`render_page(PageId::Settings)`）出现，也作为
//! `Modal` 叠在主界面上，两者共用 [`AgentsView::build_settings_body`]：一份实现，
//! 不会出现「页面里能改、弹窗里改不了」这种两套逻辑的漂移。
//!
//! 字段形态完全由 [`SettingSpec`] 决定，不按 `key` 名字写死 —— daemon 加一个
//! 设置项只需要多推一条 spec，UI 不用改。

use agents_protocol::{ColorToken, Spacing, ViewNode};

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
                    if automation.last_status.is_empty() {
                        "未运行".to_string()
                    } else {
                        crate::text::truncate_chars(&automation.last_status, 16)
                    },
                    ColorToken::Muted,
                ),
            ]));
        }
        vstack_gap(Spacing::Sm, rows)
    }

    fn build_sync_section(&self) -> ViewNode {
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
}
