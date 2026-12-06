//! 模态框：权限审批、新建工作区、提交、新建议题、设置、自动化、委托、浏览器确认、
//! 新建项目、导入历史。
//!
//! 宿主把 `Modal` 画在窗口坐标系里的最上层（`deferred` + `snap_to_window`），
//! 所以节点挂在哪一层不影响它的视觉位置，只影响校验树里的路径。这里统一挂在
//! 中间区 `VStack` 的末尾：结构上离使用它的页面最近，又不会打断三栏骨架。
//!
//! 每个模态只在「打开」时才进树；关闭 = 从树里消失，而不是留一个 `open: false`
//! 的空壳 —— 否则每开一次模态就会在树上多留一个永远不用的节点。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 当前应该出现的全部模态。
    pub(crate) fn build_modals(&self) -> Vec<ViewNode> {
        let mut modals = Vec::new();
        if self.approval.is_some() {
            modals.push(self.build_approval_modal());
        }
        if self.new_workspace.open {
            modals.push(self.build_new_workspace_modal());
        }
        if self.commit.open {
            modals.push(self.build_commit_modal());
        }
        if self.issue.open {
            modals.push(self.build_issue_modal());
        }
        if self.file_op.is_some() {
            modals.push(self.build_file_op_modal());
        }
        if self.board_todo_open {
            modals.push(self.build_todo_modal());
        }
        if self.settings_open {
            modals.push(self.build_settings_modal());
        }
        if self.automation_modal.open {
            modals.push(self.build_automation_modal());
        }
        if self.delegation_modal.open {
            modals.push(self.build_delegation_modal());
        }
        if self.browser_confirm.is_some() {
            modals.push(self.build_browser_confirm_modal());
        }
        if self.scaffold.open {
            modals.push(self.build_scaffold_modal());
        }
        if self.import.open {
            modals.push(self.build_import_modal());
        }
        if self.merge_open {
            modals.push(self.build_merge_modal());
        }
        if self.automation_history_open.is_some() {
            modals.push(self.build_automation_history_modal());
        }
        if self.restore_confirm {
            modals.push(self.build_restore_modal());
        }
        if self.mcp_install_preview.is_some() {
            modals.push(self.build_mcp_install_modal());
        }
        if self.office_new.open {
            modals.push(self.build_office_new_modal());
        }
        if self.mcp_rollback_confirm {
            modals.push(self.build_mcp_rollback_modal());
        }
        if self.pr_files.is_some() {
            modals.push(self.build_pr_files_modal());
        }
        if self.confirm_delete.is_some() {
            modals.push(self.build_confirm_delete_modal());
        }
        // 最后防线：状态机已保证同时最多一个弹窗，但任何遗漏的路径都不该让
        // 两层 Modal 叠在一起（列表顺序即优先级：审批 > 本地弹窗）。
        modals.truncate(1);
        modals
    }

    /// 删除分支 / Worktree 的二次确认。
    ///
    /// 两种动作都不可逆（分支删除会让未合并提交变成悬空对象，Worktree 删除会
    /// 丢掉未提交改动），所以按钮点下去只打开这个模态，确认后才发 Effect。
    fn build_confirm_delete_modal(&self) -> ViewNode {
        let Some(confirm) = &self.confirm_delete else {
            return ViewNode::Spacer;
        };
        let (title, warning) = match &confirm.target {
            DeleteTarget::Branch(_) => (
                "删除分支",
                "未合并的分支会被 Git 拒绝；已合并分支删除后无法从界面恢复。",
            ),
            DeleteTarget::GitFile(_) => (
                "丢弃改动",
                "这个文件的未暂存改动会被永久丢弃，无法找回；已暂存的内容不受影响。",
            ),
            DeleteTarget::Worktree(_) => (
                "删除 Worktree",
                "目录会被递归删除，里面未提交的改动无法找回。",
            ),
            DeleteTarget::Message { .. } => (
                "删除消息",
                "这条消息会从会话历史中删除，无法恢复；已经发生的执行不会被撤销。",
            ),
            DeleteTarget::File(_) => (
                "删除文件",
                "文件或目录会被删除，无法从回收站恢复；未提交的改动也会一起消失。",
            ),
            DeleteTarget::Todo(_) => (
                "丢弃改动",
                "该待办 worktree 里的未提交改动会被永久丢弃，worktree 与分支也会删除，无法找回。",
            ),
        };
        let children = vec![
            alert(
                "这个操作不可撤销",
                Some(warning.to_string()),
                ColorToken::Danger,
            ),
            muted_text("目标"),
            text(crate::text::truncate_chars(&confirm.label, 200)),
            hstack(vec![
                ViewNode::Spacer,
                small_button(CONFIRM_DELETE_CANCEL, "取消", None),
                ViewNode::Button {
                    id: CONFIRM_DELETE_OK.to_string(),
                    label: "确认删除".to_string(),
                    style: ButtonStyle::Danger,
                    disabled: false,
                    icon: Some("trash".to_string()),
                    tooltip: Some("确认后立即执行".to_string()),
                    loading: false,
                    size: ControlSize::Sm,
                },
            ]),
        ];
        ViewNode::Modal {
            id: MODAL_CONFIRM_DELETE.to_string(),
            open: true,
            title: title.to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    /// 拉取请求文件变更：路径 / 状态 / 增删行数，空态与失败态各有说明。
    pub(crate) fn build_pr_files_modal(&self) -> ViewNode {
        let Some(state) = &self.pr_files else {
            // 只有面板存在时才会进树；这里返回占位而不是一个 `#0` 的空模态，
            // 免得「关闭」与迟到回执同帧时把面板又画回来。
            return ViewNode::Spacer;
        };
        let (number, loading, error, files) = (
            state.number,
            state.loading,
            state.error.clone(),
            state.files.clone(),
        );
        let mut children: Vec<ViewNode> = Vec::new();
        if loading {
            children.push(muted_text("正在读取文件变更…"));
            children.push(ViewNode::Skeleton {
                width: None,
                height: 18.0,
                radius: agents_protocol::RadiusToken::Sm,
            });
        } else if let Some(error) = error {
            children.push(alert("读取失败", Some(error), ColorToken::Danger));
        } else if files.is_empty() {
            children.push(empty("没有文件变更", "这个拉取请求没有改动任何文件"));
        } else {
            children.push(muted_text(format!("共 {} 个文件", files.len())));
            children.push(pr_files_table(&files));
            if files.len() > MAX_TABLE_ROWS {
                children.push(alert(
                    "文件过多，已截断",
                    Some(format!("只展示前 {MAX_TABLE_ROWS} 个文件。")),
                    ColorToken::Warning,
                ));
            }
        }
        ViewNode::Modal {
            id: MODAL_PR_FILES.to_string(),
            open: true,
            title: format!("拉取请求 #{number} 的文件"),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    /// MCP Server 安装预览：先把目标路径、覆盖风险与权限摊开，再让用户确认。
    fn build_mcp_install_modal(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if let Some(preview) = &self.mcp_install_preview {
            children.push(hstack_wrap(vec![
                text(crate::text::truncate_chars(&preview.name, 60)),
                badge(
                    if preview.transport.trim().is_empty() {
                        "未知传输".to_string()
                    } else {
                        preview.transport.clone()
                    },
                    ColorToken::Primary,
                ),
            ]));
            children.push(muted_text("注册表键"));
            children.push(text(crate::text::truncate_chars(&preview.server_key, 160)));
            children.push(muted_text("目标配置文件"));
            children.push(text(crate::text::truncate_chars(&preview.target_path, 300)));
            if preview.will_overwrite {
                children.push(alert(
                    "会覆盖同名配置",
                    Some("目标文件里已有同名 MCP Server，确认后旧配置会被替换。".to_string()),
                    ColorToken::Warning,
                ));
            }
            if preview.permission_lines.is_empty() {
                children.push(muted_text("没有额外权限或环境变量。"));
            } else {
                children.push(muted_text("将授予的权限 / 需要的环境变量"));
                for line in preview.permission_lines.iter().take(24) {
                    children.push(text(crate::text::truncate_chars(line, 160)));
                }
            }
        }
        children.push(hstack(vec![
            ViewNode::Spacer,
            small_button(MCP_INSTALL_CANCEL, "取消", None),
            ViewNode::Button {
                id: MCP_INSTALL_CONFIRM.to_string(),
                label: "确认安装".to_string(),
                style: ButtonStyle::Primary,
                disabled: false,
                icon: Some("download".to_string()),
                tooltip: Some("写入前会再备份一次现有配置".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        ViewNode::Modal {
            id: MODAL_MCP_INSTALL_PREVIEW.to_string(),
            open: true,
            title: "安装 MCP Server".to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    /// MCP 配置回滚的二次确认。
    fn build_mcp_rollback_modal(&self) -> ViewNode {
        let mut children = vec![alert(
            "回滚会覆盖当前 MCP 配置",
            Some("先把当前配置备份一次，再恢复到最近一份备份。".to_string()),
            ColorToken::Warning,
        )];
        if let Some(backup) = self.mcp_backups.first() {
            children.push(muted_text("将回滚到"));
            children.push(text(format!(
                "{} · {}",
                crate::text::truncate_chars(&backup.file_name, 80),
                if backup.taken_at > 0 {
                    crate::text::format_unix_minute(backup.taken_at)
                } else {
                    "时间未知".to_string()
                }
            )));
        } else {
            children.push(muted_text("还没有读取到备份；找不到备份时会拒绝。"));
        }
        children.push(hstack(vec![
            ViewNode::Spacer,
            small_button(MCP_ROLLBACK_CANCEL, "取消", None),
            ViewNode::Button {
                id: MCP_ROLLBACK_CONFIRM.to_string(),
                label: "确认回滚".to_string(),
                style: ButtonStyle::Danger,
                disabled: false,
                icon: Some("rotate-ccw".to_string()),
                tooltip: Some("恢复最近一次 MCP 配置备份".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        ViewNode::Modal {
            id: MODAL_MCP_ROLLBACK.to_string(),
            open: true,
            title: "回滚 MCP 配置".to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    /// 合并拉取请求的确认弹窗（含合并方式）。
    ///
    /// 合并不可逆，所以不提供「点一下就合」的快捷路径：先看清编号与方式，再确认。
    fn build_merge_modal(&self) -> ViewNode {
        let target = self.pull_select.and_then(|number| {
            self.pulls
                .iter()
                .find(|pull| pull.number == number)
                .map(|pull| (pull.number, pull.title.clone(), pull.branch.clone()))
        });
        let mut children: Vec<ViewNode> = Vec::new();
        match &target {
            Some((number, title, branch)) => {
                children.push(text(format!(
                    "#{number} {}",
                    crate::text::truncate_chars(title, 80)
                )));
                children.push(muted_text(format!(
                    "源分支：{}",
                    crate::text::truncate_chars(branch, 60)
                )));
            }
            None => children.push(muted_text("还没有选中拉取请求")),
        }
        children.push(select(
            REPO_MERGE_METHOD,
            Some("合并方式"),
            merge_method_options(),
            &self.merge_method,
        ));
        children.push(muted_text("合并后源分支不会自动删除，需要时请手动清理。"));
        children.push(hstack(vec![
            ViewNode::Spacer,
            small_button(REPO_MERGE_CANCEL, "取消", None),
            ViewNode::Button {
                id: REPO_MERGE_CONFIRM.to_string(),
                label: "确认合并".to_string(),
                style: ButtonStyle::Primary,
                disabled: target.is_none(),
                icon: Some("git-merge".to_string()),
                tooltip: Some("按选中的方式合并到目标分支".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
        ViewNode::Modal {
            id: MODAL_MERGE_PR.to_string(),
            open: true,
            title: "合并拉取请求".to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    /// 从备份恢复的二次确认。
    fn build_restore_modal(&self) -> ViewNode {
        ViewNode::Modal {
            id: MODAL_RESTORE_BACKUP.to_string(),
            open: true,
            title: "从备份恢复".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    alert(
                        "这会覆盖当前数据",
                        Some(format!(
                            "将从 {} 读回会话、待办与设置；恢复前建议先做一次备份。",
                            crate::text::truncate_chars(self.restore_path.trim(), 120)
                        )),
                        ColorToken::Warning,
                    ),
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(RESTORE_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: RESTORE_CONFIRM.to_string(),
                            label: "确认恢复".to_string(),
                            style: ButtonStyle::Danger,
                            disabled: self.restore_path.trim().is_empty(),
                            icon: Some("archive-restore".to_string()),
                            tooltip: Some("覆盖当前数据库后重启读取".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }

    /// 权限审批弹窗。
    ///
    /// 决策按钮放在这里而不是对话流的 `Alert` 里：同一份选项不能同时出现在两处，
    /// 否则 id 重复，宿主会拒绝整棵树。
    pub(crate) fn build_approval_modal(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        let mut title = "权限审批".to_string();
        let mut options: Vec<ViewNode> = Vec::new();

        if let Some(approval) = &self.approval {
            title = format!("{} · {}", approval.kind_label(), approval.title);
            children.push(hstack(vec![
                badge(approval.kind_label(), ColorToken::Warning),
                muted_text(approval.summary.clone()),
                ViewNode::Spacer,
                muted_text(approval.queue_label().unwrap_or_default()),
            ]));
            if !approval.detail.trim().is_empty() {
                children.push(text(approval.detail.clone()));
            }
            for (index, option) in approval.options.iter().enumerate() {
                options.push(ViewNode::Button {
                    id: indexed(APPROVAL_OPTION_PREFIX, index),
                    label: super::conversation::approval_option_label(option),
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
                });
            }
        } else {
            children.push(muted_text("没有待审批的请求"));
        }

        options.push(ViewNode::Button {
            id: APPROVAL_REJECT.to_string(),
            label: "拒绝".to_string(),
            style: ButtonStyle::Danger,
            disabled: false,
            icon: Some("x".to_string()),
            tooltip: Some("拒绝后 Agent 会收到一条拒绝记录".to_string()),
            loading: false,
            size: ControlSize::Sm,
        });
        children.push(hstack_wrap(options));

        ViewNode::Modal {
            id: MODAL_APPROVAL.to_string(),
            open: self.approval.is_some(),
            title,
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    pub(crate) fn build_new_workspace_modal(&self) -> ViewNode {
        let can_create = !self.new_workspace.name.trim().is_empty()
            && !self.new_workspace.root.trim().is_empty();
        ViewNode::Modal {
            id: MODAL_NEW_WORKSPACE.to_string(),
            open: true,
            title: "新建工作区".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    ViewNode::Input {
                        id: WORKSPACE_NAME.to_string(),
                        value: self.new_workspace.name.clone(),
                        label: Some("名称".to_string()),
                        placeholder: Some("例如：melody-alpha".to_string()),
                        secret: false,
                    },
                    ViewNode::Input {
                        id: WORKSPACE_ROOT.to_string(),
                        value: self.new_workspace.root.clone(),
                        label: Some("根目录".to_string()),
                        placeholder: Some("/Users/you/Project/repo".to_string()),
                        secret: false,
                    },
                    hstack(vec![
                        small_button(WORKSPACE_PICK, "选择目录…", Some("folder-open")),
                        ViewNode::Spacer,
                        small_button(WORKSPACE_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: WORKSPACE_CREATE.to_string(),
                            label: "创建".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_create,
                            icon: Some("plus".to_string()),
                            tooltip: Some("会校验目录是否存在、是否可写".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }

    fn build_commit_modal(&self) -> ViewNode {
        let can_commit = !self.commit.message.trim().is_empty();
        ViewNode::Modal {
            id: MODAL_COMMIT.to_string(),
            open: true,
            title: "提交改动".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    ViewNode::Textarea {
                        id: COMMIT_MESSAGE.to_string(),
                        value: self.commit.message.clone(),
                        label: None,
                        placeholder: Some("一句话说清这次改了什么".to_string()),
                        rows: 4,
                    },
                    muted_text("只提交已暂存的文件；未暂存的改动不会进入这次提交。"),
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(COMMIT_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: COMMIT_CONFIRM.to_string(),
                            label: "提交".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_commit,
                            icon: Some("git-commit-horizontal".to_string()),
                            tooltip: Some("执行 git commit".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }

    fn build_issue_modal(&self) -> ViewNode {
        let can_create = !self.issue.title.trim().is_empty() && self.repo_connection.is_some();
        ViewNode::Modal {
            id: MODAL_ISSUE.to_string(),
            open: true,
            title: "新建议题".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    ViewNode::Input {
                        id: ISSUE_TITLE.to_string(),
                        value: self.issue.title.clone(),
                        label: Some("标题".to_string()),
                        placeholder: Some("例如：登录页在 Safari 下白屏".to_string()),
                        secret: false,
                    },
                    ViewNode::Textarea {
                        id: ISSUE_BODY.to_string(),
                        value: self.issue.body.clone(),
                        label: None,
                        placeholder: Some("复现步骤、期望行为、实际行为".to_string()),
                        rows: 6,
                    },
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(ISSUE_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: ISSUE_CREATE.to_string(),
                            label: "创建".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_create,
                            icon: Some("plus".to_string()),
                            tooltip: Some("在已连接的仓库里创建".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }

    /// 文件操作弹窗：新建 / 重命名 / 移动到目录。
    fn build_file_op_modal(&self) -> ViewNode {
        let Some(draft) = &self.file_op else {
            return ViewNode::Spacer;
        };
        let mut children = vec![
            muted_text("路径都相对当前工作区；越界或绝对路径会被拒绝。"),
            ViewNode::Input {
                id: FILE_OP_PATH.to_string(),
                value: draft.path.clone(),
                label: Some(match draft.kind {
                    FileOpKind::NewFile => "文件路径".to_string(),
                    FileOpKind::NewDir => "目录路径".to_string(),
                    FileOpKind::Rename | FileOpKind::Move => "源路径".to_string(),
                }),
                placeholder: Some("例如 src/main.rs".to_string()),
                secret: false,
            },
        ];
        if matches!(draft.kind, FileOpKind::Rename | FileOpKind::Move) {
            children.push(ViewNode::Input {
                id: FILE_OP_TARGET.to_string(),
                value: draft.target.clone(),
                label: Some(if draft.kind == FileOpKind::Rename {
                    "新路径".to_string()
                } else {
                    "目标目录".to_string()
                }),
                placeholder: Some(if draft.kind == FileOpKind::Rename {
                    "例如 src/lib.rs".to_string()
                } else {
                    "例如 src".to_string()
                }),
                secret: false,
            });
        }
        children.push(hstack(vec![
            ViewNode::Spacer,
            small_button(FILE_OP_CANCEL, "取消", Some("x")),
            ViewNode::Button {
                id: FILE_OP_OK.to_string(),
                label: draft.kind.title().to_string(),
                style: agents_protocol::ButtonStyle::Primary,
                disabled: draft.path.trim().is_empty()
                    || (matches!(draft.kind, FileOpKind::Rename | FileOpKind::Move)
                        && draft.target.trim().is_empty()),
                icon: None,
                tooltip: None,
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
        ]));
        ViewNode::Modal {
            id: MODAL_FILE_OP.to_string(),
            open: true,
            title: draft.kind.title().to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }

    fn build_settings_modal(&self) -> ViewNode {
        // 关闭只靠宿主 Modal 自带的右上角 ×（会发 ModalClosed）；
        // 这里再画一个「关闭」按钮就是重复入口。
        ViewNode::Modal {
            id: MODAL_SETTINGS.to_string(),
            open: true,
            title: "设置".to_string(),
            child: Box::new(self.build_settings_body()),
        }
    }
}

/// 文件变更表：路径 / 状态 / 增 / 删。
fn pr_files_table(files: &[FileChangeVm]) -> ViewNode {
    let headers = vec![
        "路径".to_string(),
        "状态".to_string(),
        "+".to_string(),
        "−".to_string(),
    ];
    let rows: Vec<Vec<String>> = files
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|file| {
            let path = match &file.old_path {
                Some(old) if !old.trim().is_empty() && old != &file.path => format!(
                    "{} → {}",
                    crate::text::truncate_chars(old, 60),
                    crate::text::truncate_chars(&file.path, 60)
                ),
                _ => crate::text::truncate_chars(&file.path, 120),
            };
            vec![
                path,
                status_label(&file.status),
                file.additions.to_string(),
                file.deletions.to_string(),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}
