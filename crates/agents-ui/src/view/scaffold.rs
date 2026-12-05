//! 侧栏的两个「重」入口：新建项目（脚手架）与导入历史。
//!
//! 两个动作都会在磁盘上留下痕迹（生成目录 / 写入历史会话），所以都必须先弹模态
//! 把参数收齐、把后果说清楚，再由 daemon 执行；UI 侧只发一条 `Effect`。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

/// 「全部 Agent」的选项值。
///
/// 宿主的 `Select` 要求选项 `value` 非空，所以「全部」不能用空串表达；这里用
/// 一个哨兵值，提交时再翻成 `agent_id: None`。
pub(crate) const IMPORT_ALL_AGENTS: &str = "all";

/// 模板选项（`value` 与 daemon 的脚手架实现一一对应）。
const SCAFFOLD_TEMPLATES: [(&str, &str); 4] = [
    ("rsc-cli", "Rust CLI"),
    ("rust-lib", "Rust 库"),
    ("node-ts", "Node + TypeScript"),
    ("python", "Python"),
];

impl AgentsView {
    /// 新建项目模态。
    pub(crate) fn build_scaffold_modal(&self) -> ViewNode {
        let has_template = SCAFFOLD_TEMPLATES
            .iter()
            .any(|(value, _)| *value == self.scaffold.template);
        let can_submit = has_template
            && !self.scaffold.name.trim().is_empty()
            && !self.scaffold.parent_dir.trim().is_empty();
        ViewNode::Modal {
            id: MODAL_SCAFFOLD.to_string(),
            open: true,
            title: "新建项目".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    select(
                        SCAFFOLD_TEMPLATE,
                        Some("模板"),
                        scaffold_template_options(),
                        &self.scaffold.template,
                    ),
                    ViewNode::Input {
                        id: SCAFFOLD_NAME.to_string(),
                        value: self.scaffold.name.clone(),
                        label: Some("名称".to_string()),
                        placeholder: Some("例如：melody-plugin-notes".to_string()),
                        secret: false,
                    },
                    ViewNode::Input {
                        id: SCAFFOLD_PARENT.to_string(),
                        value: self.scaffold.parent_dir.clone(),
                        label: Some("父目录".to_string()),
                        placeholder: Some("/Users/you/Project".to_string()),
                        secret: false,
                    },
                    ViewNode::Switch {
                        id: SCAFFOLD_REGISTER.to_string(),
                        label: "完成后注册为工作区".to_string(),
                        value: self.scaffold.register_workspace,
                        description: Some("生成成功后直接用这个目录建一个工作区".to_string()),
                    },
                    muted_text("daemon 只在父目录下新建「名称」这一层，不会覆盖已有目录。"),
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(SCAFFOLD_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: SCAFFOLD_CONFIRM.to_string(),
                            label: "创建".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_submit,
                            icon: Some("folder-plus".to_string()),
                            tooltip: Some(if can_submit {
                                "生成模板文件并按开关决定是否注册工作区".to_string()
                            } else {
                                "模板、名称与父目录都要填".to_string()
                            }),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }

    /// 导入历史模态。
    pub(crate) fn build_import_modal(&self) -> ViewNode {
        // 宿主的 `Select` 最多 64 个选项；「全部」占一个，剩下留给 Agent 注册表。
        let mut options = vec![option(IMPORT_ALL_AGENTS, "全部 Agent")];
        options.extend(self.agents.iter().take(63).cloned());
        let can_import = options
            .iter()
            .any(|option| option.value == self.import.agent);
        ViewNode::Modal {
            id: MODAL_IMPORT_HISTORY.to_string(),
            open: true,
            title: "导入历史".to_string(),
            child: Box::new(vstack_gap(
                Spacing::Sm,
                vec![
                    alert(
                        "会读取哪些内容",
                        Some(
                            "从已安装 Agent 的历史目录读取会话与消息；重复的会话会被跳过，不会覆盖本地记录。"
                                .to_string(),
                        ),
                        ColorToken::Primary,
                    ),
                    select(
                        HISTORY_AGENT,
                        Some("来源 Agent"),
                        options,
                        &self.import.agent,
                    ),
                    hstack(vec![
                        ViewNode::Spacer,
                        small_button(HISTORY_CANCEL, "取消", None),
                        ViewNode::Button {
                            id: HISTORY_CONFIRM.to_string(),
                            label: "开始导入".to_string(),
                            style: ButtonStyle::Primary,
                            disabled: !can_import,
                            icon: Some("download".to_string()),
                            tooltip: Some("导入完成后会用通知汇总会话 / 消息 / 跳过数".to_string()),
                            loading: false,
                            size: ControlSize::Sm,
                        },
                    ]),
                ],
            )),
        }
    }
}

/// 模板选项。
pub(crate) fn scaffold_template_options() -> Vec<ViewSelectOption> {
    SCAFFOLD_TEMPLATES
        .iter()
        .map(|(value, label)| option(*value, *label))
        .collect()
}
