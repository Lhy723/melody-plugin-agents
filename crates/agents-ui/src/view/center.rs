//! 中间区与右抽屉共用的「代码 / 差异」两页。
//!
//! 两页在中间区和右抽屉里都要出现，所以构造时带一个 `scope` 前缀
//! （`center` / `right`），节点 id 由前缀派生。同一时刻两处可以各显示一份，
//! id 不会撞车；补丁也只替换「当前真的渲染了」的那一份。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 代码页：路径条 + 保存/预览 + 编辑器（或只读 code-view）。
    pub(crate) fn build_code_pane(&self, scope: &str) -> ViewNode {
        let path = self
            .open_file
            .as_ref()
            .map(|file| file.path.clone())
            .unwrap_or_else(|| "未打开文件".to_string());
        let dirty = self
            .open_file
            .as_ref()
            .map(|file| file.dirty)
            .unwrap_or(false);

        let mut header = vec![
            muted_text(crate::text::truncate_chars(&path, 80)),
            ViewNode::Spacer,
        ];
        if dirty {
            header.push(badge("未保存", ColorToken::Warning));
        }
        header.push(save_button(scope, self.open_file.is_some()));
        header.push(small_button(
            &format!("{scope}-quicklook"),
            "预览",
            Some("eye"),
        ));

        vstack(vec![hstack(header), self.build_code_body(scope)])
    }

    /// 代码面板主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_code_body(&self, scope: &str) -> ViewNode {
        let id = format!("{scope}-code-pane");
        let body = match &self.open_file {
            None => {
                if self.file_loading {
                    vstack_gap(
                        Spacing::Xs,
                        vec![
                            ViewNode::Skeleton {
                                width: None,
                                height: 16.0,
                                radius: agents_protocol::RadiusToken::Sm,
                            },
                            ViewNode::Skeleton {
                                width: None,
                                height: 16.0,
                                radius: agents_protocol::RadiusToken::Sm,
                            },
                            ViewNode::Skeleton {
                                width: Some(200.0),
                                height: 16.0,
                                radius: agents_protocol::RadiusToken::Sm,
                            },
                        ],
                    )
                } else {
                    empty("未打开文件", "在「文件」页里点一个文件试试")
                }
            }
            Some(file) if file.is_read_only() => vstack_gap(
                Spacing::Xs,
                vec![
                    alert(
                        "文件较大，只读展示",
                        Some(format!(
                            "宿主可编辑文本上限是 {} 字符，完整内容请用「预览」查看。",
                            EDITABLE_CHAR_LIMIT
                        )),
                        ColorToken::Warning,
                    ),
                    ViewNode::Widget {
                        kind: "code-view".to_string(),
                        id: format!("{scope}-code-view"),
                        props: code_props(file, READ_ONLY_CHARS),
                    },
                ],
            ),
            Some(file) => ViewNode::Textarea {
                id: format!("{scope}-file-editor"),
                value: file.content.clone(),
                label: None,
                placeholder: None,
                rows: 18,
            },
        };
        boxed(&id, Spacing::None, body)
    }

    /// 差异页：模式下拉 + 暂存/提交 + `diff-view`。
    pub(crate) fn build_diff_pane(&self, scope: &str) -> ViewNode {
        let mut header = vec![
            select(
                &format!("{scope}-diff-mode"),
                None,
                diff_mode_options(),
                self.diff_mode.as_prop(),
            ),
            ViewNode::Spacer,
            small_button(
                &format!("{scope}-diff-refresh"),
                "刷新差异",
                Some("refresh-cw"),
            ),
            small_button(&format!("{scope}-stage"), "暂存", Some("plus")),
            small_button(&format!("{scope}-unstage"), "取消暂存", Some("minus")),
            small_button(&format!("{scope}-commit-open"), "提交", Some("git-commit")),
        ];
        if let Some(diff) = &self.diff {
            if diff.hunk_count > 0 {
                header.push(badge(
                    format!("{} 个冲突块", diff.hunk_count),
                    ColorToken::Warning,
                ));
            }
        }
        vstack(vec![hstack_wrap(header), self.build_diff_body(scope)])
    }

    /// 差异面板主体（带 id 的容器）。
    pub(crate) fn build_diff_body(&self, scope: &str) -> ViewNode {
        let id = format!("{scope}-diff-pane");
        let body = match &self.diff {
            None => empty("没有差异", "在「文件」页选中一个改动文件后点「刷新差异」"),
            Some(diff) if diff.diff.trim().is_empty() => {
                empty("这个文件没有差异", "工作区已干净，或该文件还没产生改动")
            }
            Some(diff) => {
                let mut children = vec![muted_text(format!(
                    "{} · {} 行",
                    crate::text::truncate_chars(&diff.path, 80),
                    diff.diff.lines().count()
                ))];
                if diff_needs_truncation(diff) {
                    children.push(alert(
                        "差异过长，已截断",
                        Some("只渲染前 60 KiB，剩余部分请在系统编辑器里查看。".to_string()),
                        ColorToken::Warning,
                    ));
                }
                children.push(ViewNode::Widget {
                    kind: "diff-view".to_string(),
                    id: format!("{scope}-diff-view"),
                    props: diff_props(diff, self.diff_mode),
                });
                vstack_gap(Spacing::Xs, children)
            }
        };
        boxed(&id, Spacing::None, body)
    }
}

/// `code-view` 的 props（内容按宿主的 16 KiB 字符上限裁剪）。
fn code_props(file: &OpenFileVm, limit: usize) -> serde_json::Value {
    serde_json::json!({
        "code": crate::text::truncate_chars(&file.content, limit),
        "language": file.language,
        "path": file.path,
    })
}

/// 只读展示时的字符上限（与宿主 `MAX_TEXT_LEN` 一致；显式命名避免和
/// 「可编辑上限」在调用点读起来像同一件事）。
const READ_ONLY_CHARS: usize = EDITABLE_CHAR_LIMIT;

/// 保存按钮：没有打开文件时禁用。
fn save_button(scope: &str, enabled: bool) -> ViewNode {
    ViewNode::Button {
        id: format!("{scope}-save-file"),
        label: "保存".to_string(),
        style: ButtonStyle::Secondary,
        disabled: !enabled,
        icon: Some("save".to_string()),
        tooltip: Some("写回磁盘".to_string()),
        loading: false,
        size: ControlSize::Sm,
    }
}
