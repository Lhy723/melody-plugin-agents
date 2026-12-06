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
            fill_viewport: true,
            padding: None,
            sidebar_width: None,
            shortcuts: Vec::new(),
            sidebar: None,
            drop_target: None,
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
        let mut rows = Vec::new();
        rows.push(text("宿主托管设置"));
        rows.push(muted_text(
            "由宿主应用设置托管，请在左下角「设置 → 多智能体工作台」修改。这里只展示当前生效值。",
        ));
        if self.schema.is_empty() {
            rows.push(empty(
                "没有可配置项",
                "plugin.toml 里还没有声明 [[settings]]",
            ));
        } else {
            for spec in &self.schema {
                let value = self
                    .settings
                    .get(&spec.key)
                    .cloned()
                    .unwrap_or_else(|| spec.default_value());
                rows.push(hstack(vec![
                    text(spec.label.clone()),
                    ViewNode::Spacer,
                    badge(setting_value_label(&value), ColorToken::Muted),
                ]));
            }
        }
        rows.push(divider());
        rows.push(text("插件设置"));
        rows.push(muted_text(
            "开关和数值修改后立即保存；文本类配置输入完成后点「保存」。",
        ));
        for (index, spec) in self.private_schema.iter().enumerate() {
            let node_id = self
                .field_ids
                .get(index)
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| format!("{SETTINGS_FIELD_PREFIX}{index}"));
            rows.push(self.build_setting_field(&node_id, spec));
        }
        vstack_gap(Spacing::Sm, rows)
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
            SettingKind::Text => hstack(vec![
                ViewNode::Input {
                    id: node_id.to_string(),
                    value: value
                        .and_then(|value| value.as_text())
                        .unwrap_or_default()
                        .to_string(),
                    label: Some(spec.label.clone()),
                    placeholder: None,
                    secret: false,
                },
                small_button(
                    &format!("{SETTINGS_SAVE_PREFIX}{}", spec.key),
                    "保存",
                    Some("check"),
                ),
            ]),
            SettingKind::Select { options } => {
                let selected = value
                    .and_then(|value| value.as_text())
                    .unwrap_or_default()
                    .to_string();
                ViewNode::Select {
                    compact: false,
                    prefix: None,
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
        rows.push(muted_text(
            "启用的技能会在这个 Agent 下一次新会话/重连时写入首次上下文（名称 + 路径 + 版本）",
        ));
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
                    small_button(&indexed(SKILL_REMOVE_PREFIX, index), "卸载", Some("trash")),
                ]));
            }
        }
        vstack_gap(Spacing::Sm, rows)
    }

    fn build_mcp_section(&self) -> ViewNode {
        let mut rows: Vec<ViewNode> = Vec::new();

        // 顶部工具条：最近一次备份 + 回滚 + 刷新。回滚是「覆盖配置」级别的
        // 操作，按钮本身只负责打开二次确认弹出的模态，不会直接发意图。
        let latest = match self.mcp_backups.first() {
            Some(backup) => {
                let name = if backup.file_name.trim().is_empty() {
                    file_name(&backup.path)
                } else {
                    backup.file_name.clone()
                };
                if backup.taken_at > 0 {
                    format!(
                        "{} · {}",
                        crate::text::truncate_chars(&name, 40),
                        crate::text::format_unix_minute(backup.taken_at)
                    )
                } else {
                    crate::text::truncate_chars(&name, 40)
                }
            }
            None => "还没有备份记录".to_string(),
        };
        rows.push(hstack_wrap(vec![
            text("配置备份"),
            badge(latest, ColorToken::Muted),
            ViewNode::Spacer,
            small_button(MCP_BACKUP_ROLLBACK, "回滚上次变更", Some("rotate-ccw")),
            small_button(MCP_BACKUP_REFRESH, "刷新备份", Some("refresh-cw")),
        ]));
        if !self.mcp_backups_message.trim().is_empty() {
            rows.push(muted_text(self.mcp_backups_message.clone()));
        }
        if !self.mcp_backups.is_empty() {
            rows.push(mcp_backup_table(&self.mcp_backups));
        }
        if let Some((title, detail)) = &self.mcp_rollback_result {
            rows.push(alert(
                title.clone(),
                Some(detail.clone()),
                ColorToken::Success,
            ));
        }

        rows.push(divider());
        rows.push(text("已安装的 MCP Server"));
        rows.push(ViewNode::Textarea {
            id: MCP_SPEC.to_string(),
            value: self.mcp_spec.clone(),
            label: None,
            placeholder: Some(
                "MCP Server 规格（JSON）：{\"name\":\"...\",\"transport\":\"stdio\"|\"http\"|\"sse\",\"command\"/\"url\":\"...\"}；stdio 走 command/args，http/sse 走 url（env 当请求头）".to_string(),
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
                let mut row = vec![ViewNode::Switch {
                    id: indexed(MCP_TOGGLE_PREFIX, index),
                    label: crate::text::truncate_chars(&server.name, 40),
                    value: server.enabled,
                    description: Some(if server.note.is_empty() {
                        server.transport.clone()
                    } else {
                        format!("{} · {}", server.transport, server.note)
                    }),
                }];
                if !server.note.is_empty() {
                    row.push(badge("配置不完整", ColorToken::Warning));
                }
                row.push(ViewNode::Spacer);
                row.push(small_button(
                    &indexed(MCP_REMOVE_PREFIX, index),
                    "移除",
                    Some("trash"),
                ));
                rows.push(hstack(row));
            }
        }

        rows.push(divider());
        rows.push(text("从注册表安装"));
        let can_search = !self.mcp_registry_query.trim().is_empty();
        rows.push(hstack_wrap(vec![
            ViewNode::Input {
                id: MCP_REGISTRY_QUERY.to_string(),
                value: self.mcp_registry_query.clone(),
                label: None,
                placeholder: Some("搜索 MCP 注册表".to_string()),
                secret: false,
            },
            ViewNode::Button {
                id: MCP_REGISTRY_SEARCH.to_string(),
                label: "搜索".to_string(),
                style: ButtonStyle::Secondary,
                disabled: !can_search,
                icon: Some("search".to_string()),
                tooltip: Some(if can_search {
                    "从第一页开始搜索".to_string()
                } else {
                    "先输入关键字".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        if !self.mcp_registry_note.trim().is_empty() {
            rows.push(muted_text(self.mcp_registry_note.clone()));
        }
        if self.mcp_registry_items.is_empty() {
            rows.push(empty(
                "还没有搜索结果",
                "输入关键字后点「搜索」，安装前会先展示目标路径与权限",
            ));
        } else {
            for (index, item) in self
                .mcp_registry_items
                .iter()
                .take(MAX_MCP_REGISTRY_ROWS)
                .enumerate()
            {
                rows.push(build_mcp_registry_row(index, item));
            }
            rows.push(hstack(vec![
                muted_text(format!("共 {} 个结果", self.mcp_registry_items.len())),
                ViewNode::Spacer,
                ViewNode::Button {
                    id: MCP_REGISTRY_NEXT.to_string(),
                    label: "下一页".to_string(),
                    style: ButtonStyle::Secondary,
                    disabled: self.mcp_registry_cursor.is_none(),
                    icon: Some("chevron-right".to_string()),
                    tooltip: Some(if self.mcp_registry_cursor.is_some() {
                        "继续加载下一页结果".to_string()
                    } else {
                        "已经是最后一页".to_string()
                    }),
                    loading: false,
                    size: ControlSize::Sm,
                },
            ]));
        }
        if let Some((title, detail)) = &self.mcp_install_result {
            rows.push(alert(
                title.clone(),
                Some(detail.clone()),
                ColorToken::Success,
            ));
        }

        vstack_gap(Spacing::Sm, rows)
    }

    fn build_automations_section(&self) -> ViewNode {
        if self.automations.is_empty() {
            return empty("没有自动化任务", "创建定时任务后会显示在这里");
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
                    description: Some(
                        "默认只监听 127.0.0.1，提供 JSON API；除 /health 外都要 Bearer token"
                            .to_string(),
                    ),
                },
                // 服务起来之后把 token 亮出来：伴生 CLI / 浏览器面板要拿它配置。
                // 没起来时不给一个空框，避免用户以为「复制到了空 token」。
                ViewNode::Input {
                    id: SYNC_LOCAL_SERVER_TOKEN.to_string(),
                    value: if self.local_server_port == 0 {
                        String::new()
                    } else {
                        format!("{} · {}", self.local_server_port, self.local_server_token)
                    },
                    label: Some("访问凭据（端口 · token）".to_string()),
                    placeholder: Some(if self.local_server_port == 0 {
                        "服务未启动：打开上面的开关后这里会显示 token".to_string()
                    } else {
                        "复制给伴生 CLI / 浏览器面板".to_string()
                    }),
                    secret: false,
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

    /// 内置预设表的一行：展示字段 + 行内「安装 / 升级」按钮。
    ///
    /// 数据来自两处：有注册表时取 `custom_agents` 里的 `builtin` 行（带安装态），
    /// 没有时退回 composer 的 Agent 下拉（只有 id 与名字）。两条路径最后都归一成
    /// 这个结构，表格与按钮就不会各读一处、互相错位。
    fn preset_rows(&self) -> Vec<PresetRow> {
        let builtins: Vec<(usize, &CustomAgentVm)> = self
            .custom_agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| agent.builtin)
            .collect();
        if !builtins.is_empty() {
            return builtins
                .into_iter()
                .take(MAX_CUSTOM_AGENTS)
                .map(|(index, agent)| PresetRow {
                    name: agent.name.clone(),
                    command: agent.command.clone(),
                    install: self.agent_install_state(Some(agent), &agent.id),
                    loading: self.agent_installing(&agent.id),
                    action: indexed(CUSTOM_AGENT_INSTALL_PREFIX, index),
                })
                .collect();
        }
        self.agents
            .iter()
            .take(MAX_CUSTOM_AGENTS)
            .enumerate()
            .map(|(index, option)| PresetRow {
                name: option.label.clone(),
                // 兜底列表里没有命令，写「—」而不是编一个假命令。
                command: "—".to_string(),
                install: self.agent_install_state(None, &option.value),
                loading: self.agent_installing(&option.value),
                action: indexed(AGENT_PRESET_INSTALL_PREFIX, index),
            })
            .collect()
    }

    /// 「Agent 管理」：内置预设 + 自定义 Agent + 新建表单。
    ///
    /// 宿主 `Table` 的单元格只能是字符串，放不下按钮，所以「安装 / 升级 / 测试 /
    /// 删除」拆成表格下面的一行行操作，与自动化页同一套做法（见 `automations.rs`）。
    fn build_agents_section(&self) -> ViewNode {
        let custom: Vec<CustomAgentVm> = self
            .custom_agents
            .iter()
            .filter(|agent| !agent.builtin)
            .cloned()
            .collect();
        let presets = self.preset_rows();

        let mut rows: Vec<ViewNode> = Vec::new();
        rows.push(text("内置预设"));
        if presets.is_empty() {
            rows.push(muted_text("还没有可用的内置 Agent"));
        } else {
            rows.push(ViewNode::Table {
                headers: vec![
                    "名称".to_string(),
                    "命令".to_string(),
                    "已安装".to_string(),
                    "版本".to_string(),
                    "能力".to_string(),
                ],
                rows: presets
                    .iter()
                    .map(|row| {
                        vec![
                            crate::text::truncate_chars(&row.name, 40),
                            crate::text::truncate_chars(&row.command, 60),
                            if row.install.installed {
                                "已安装".to_string()
                            } else {
                                "未安装".to_string()
                            },
                            row.install
                                .version
                                .as_deref()
                                .map(|version| crate::text::truncate_chars(version, 32))
                                .unwrap_or_else(|| "—".to_string()),
                            capabilities_label(&row.install.capabilities),
                        ]
                    })
                    .collect(),
            });
            // 行操作与表格同序（下标都是**原始**列表位置），否则事件会打在别的行。
            for row in &presets {
                let mut actions = vec![
                    ViewNode::Text {
                        id: None,
                        content: crate::text::truncate_chars(&row.name, 32),
                        style: agents_protocol::TextStyle {
                            size: agents_protocol::TextSize::Sm,
                            ..agents_protocol::TextStyle::default()
                        },
                    },
                    ViewNode::Spacer,
                ];
                if let Some(version) = &row.install.version {
                    actions.push(muted_text(format!(
                        "版本 {}",
                        crate::text::truncate_chars(version, 24)
                    )));
                }
                actions.push(install_action(row));
                rows.push(hstack_wrap(actions));
            }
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
                        id: None,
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
                    Some("trash"),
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
                    "安装前会先跑一次启动检查".to_string()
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

/// 内置预设表的一行（展示字段 + 行内动作按钮 id）。
struct PresetRow {
    /// 展示名。
    name: String,
    /// 启动命令（兜底列表没有，写「—」）。
    command: String,
    /// 安装态。
    install: AgentInstallHint,
    /// 是否正在安装 / 升级。
    loading: bool,
    /// 行内「安装 / 升级」按钮 id。
    action: String,
}

/// 「安装 / 升级」按钮。
///
/// 未安装 → 蓝色「安装」；已安装 → 次要件「升级」。安装中按钮 loading 且禁用，
/// 避免连点发出两个安装意图。
fn install_action(row: &PresetRow) -> ViewNode {
    let installed = row.install.installed;
    ViewNode::Button {
        id: row.action.clone(),
        label: if installed { "升级" } else { "安装" }.to_string(),
        style: if installed {
            ButtonStyle::Secondary
        } else {
            ButtonStyle::Primary
        },
        disabled: row.loading,
        icon: Some(
            if installed {
                "circle-arrow-up"
            } else {
                "download"
            }
            .to_string(),
        ),
        tooltip: Some(if row.loading {
            "正在处理，请稍候".to_string()
        } else if installed {
            "检查并升级到最新版本".to_string()
        } else {
            "安装到本机".to_string()
        }),
        loading: row.loading,
        size: ControlSize::Sm,
    }
}

/// MCP 注册表里的一行结果。
///
/// `Table` 放不下「安装」按钮（宿主没有行内按钮），所以结果行用「标题 + 徽标 +
/// 按钮」的卡片式排布；这跟设置页里技能 / Agent 列表的既有做法一致。
fn build_mcp_registry_row(index: usize, item: &McpRegistryItemVm) -> ViewNode {
    let name = if item.name.trim().is_empty() {
        item.server_key.clone()
    } else {
        item.name.clone()
    };
    let mut lines: Vec<ViewNode> = vec![hstack_wrap(vec![
        text(crate::text::truncate_chars(&name, 60)),
        if item.version.trim().is_empty() {
            badge("未标注版本", ColorToken::Muted)
        } else {
            badge(
                crate::text::truncate_chars(&item.version, 24),
                ColorToken::Primary,
            )
        },
        if item.transport.trim().is_empty() {
            badge("未知传输", ColorToken::Muted)
        } else {
            badge(
                crate::text::truncate_chars(&item.transport, 24),
                ColorToken::Muted,
            )
        },
        ViewNode::Spacer,
        ViewNode::Button {
            id: indexed(MCP_REGISTRY_INSTALL_PREFIX, index),
            label: "安装".to_string(),
            style: ButtonStyle::Secondary,
            disabled: !item.installable,
            icon: Some("download".to_string()),
            tooltip: Some(if item.installable {
                "先看目标路径与权限，再确认安装".to_string()
            } else if item.note.trim().is_empty() {
                "该条目不支持一键安装".to_string()
            } else {
                crate::text::truncate_chars(&item.note, 120)
            }),
            loading: false,
            size: ControlSize::Sm,
        },
    ])];
    if !item.description.trim().is_empty() {
        lines.push(muted_text(crate::text::truncate_chars(
            &item.description,
            120,
        )));
    }
    if !item.note.trim().is_empty() {
        lines.push(muted_text(crate::text::truncate_chars(&item.note, 160)));
    }
    plain_box(Spacing::Sm, vstack_gap(Spacing::Xs, lines))
}

/// MCP 配置备份表格（最多 20 行，daemon 的顺序已由状态机按时间倒序整理）。
fn mcp_backup_table(backups: &[McpBackupVm]) -> ViewNode {
    let headers = vec!["文件名".to_string(), "时间".to_string(), "大小".to_string()];
    let rows: Vec<Vec<String>> = backups
        .iter()
        .take(MAX_MCP_BACKUPS)
        .map(|backup| {
            let name = if backup.file_name.trim().is_empty() {
                file_name(&backup.path)
            } else {
                backup.file_name.clone()
            };
            vec![
                crate::text::truncate_chars(&name, 80),
                if backup.taken_at > 0 {
                    crate::text::format_unix_minute(backup.taken_at)
                } else {
                    "—".to_string()
                },
                crate::text::format_bytes(backup.bytes),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}

/// 「能力」列：最多展示 4 项，其余折叠成「等 N 项」。
///
/// `Table` 的单元格是单行字符串：能力一多，整行会被拉宽到看不清名称列。
fn capabilities_label(capabilities: &[String]) -> String {
    if capabilities.is_empty() {
        return "—".to_string();
    }
    let shown: Vec<String> = capabilities
        .iter()
        .take(4)
        .map(|capability| crate::text::truncate_chars(capability, 16))
        .collect();
    let joined = shown.join("、");
    if capabilities.len() > shown.len() {
        format!("{joined} 等 {} 项", capabilities.len())
    } else {
        joined
    }
}

/// 只读设置值的展示文案（空文本给「未设置」，数字去掉无意义的小数位）。
fn setting_value_label(value: &agents_protocol::SettingValue) -> String {
    use agents_protocol::SettingValue;
    match value {
        SettingValue::Bool(true) => "开启".to_string(),
        SettingValue::Bool(false) => "关闭".to_string(),
        SettingValue::Number(number) => {
            if number.fract() == 0.0 {
                format!("{number:.0}")
            } else {
                format!("{number}")
            }
        }
        SettingValue::Text(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "未设置".to_string()
            } else {
                crate::text::truncate_chars(trimmed, 60)
            }
        }
    }
}
