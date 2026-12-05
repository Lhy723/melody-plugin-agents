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
        modals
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
            title = format!("权限审批 · {}", approval.title);
            if !approval.detail.trim().is_empty() {
                children.push(text(approval.detail.clone()));
            }
            for (index, option) in approval.options.iter().enumerate() {
                options.push(ViewNode::Button {
                    id: indexed(APPROVAL_OPTION_PREFIX, index),
                    label: if option.label.trim().is_empty() {
                        format!("选项 {}", index + 1)
                    } else {
                        option.label.clone()
                    },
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

    fn build_new_workspace_modal(&self) -> ViewNode {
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
                        ViewNode::Spacer,
                        small_button(WORKSPACE_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: WORKSPACE_CREATE.to_string(),
                            label: "创建".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_create,
                            icon: Some("plus".to_string()),
                            tooltip: Some("daemon 会校验目录是否存在、是否可写".to_string()),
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
                            icon: Some("git-commit".to_string()),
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

    fn build_settings_modal(&self) -> ViewNode {
        ViewNode::Modal {
            id: MODAL_SETTINGS.to_string(),
            open: true,
            title: "设置".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    hstack(vec![
                        ViewNode::Text {
                            content: "插件设置".to_string(),
                            style: agents_protocol::TextStyle {
                                size: agents_protocol::TextSize::Sm,
                                color: ColorToken::Muted,
                                ..agents_protocol::TextStyle::default()
                            },
                        },
                        ViewNode::Spacer,
                        small_button(SETTINGS_CLOSE, "关闭", Some("x")),
                    ]),
                    self.build_settings_body(),
                ],
            )),
        }
    }
}
