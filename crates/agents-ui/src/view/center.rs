//! 中间区与右抽屉共用的「代码 / 差异」两页。
//!
//! 两页在中间区和右抽屉里都要出现，所以构造时带一个 `scope` 前缀
//! （`center` / `right`），节点 id 由前缀派生。同一时刻两处可以各显示一份，
//! id 不会撞车；补丁也只替换「当前真的渲染了」的那一份。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 代码页：路径条 + 保存/预览 + 编辑器（或只读 code-view）。
    ///
    /// `window_controls` 只在主窗口的中间区为真：同一棵树里右抽屉可能也有一份
    /// 代码页，两处的「弹出」按钮必须落在不同的 id 空间里，否则事件来源会串。
    pub(crate) fn build_code_pane(&self, scope: &str, window_controls: bool) -> ViewNode {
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
        // 只读文件（大文件 / 非 UTF-8）不允许保存：按钮禁用，tooltip 说明原因。
        let save_enabled = self
            .open_file
            .as_ref()
            .map(|file| !file.is_read_only())
            .unwrap_or(false);
        let save_tooltip = match &self.open_file {
            None => "没有打开的文件".to_string(),
            Some(file) if file.is_read_only() => file.read_only_reason(),
            Some(_) => "写回磁盘".to_string(),
        };
        header.push(save_button(scope, save_enabled, &save_tooltip));
        header.push(small_button(
            &format!("{scope}-quicklook"),
            "预览",
            Some("eye"),
        ));
        if window_controls {
            header.extend(self.window_controls(&WindowContent::Editor));
        }

        vstack(vec![hstack(header), self.build_code_body(scope)])
    }

    /// 文件标签条：一排 chip（文件名 + 关闭）。
    ///
    /// 容器始终存在（空态也占位），这样「标签被关完」时用户看到的是一句解释，
    /// 而不是代码页凭空少了一行。
    pub(crate) fn build_file_tab_strip(&self) -> ViewNode {
        let body = if self.file_tabs.is_empty() {
            empty(
                "没有打开的文件标签",
                "在「文件」页点一个文件，这里会出现标签",
            )
        } else {
            let mut chips: Vec<ViewNode> = Vec::with_capacity(self.file_tabs.len() * 2);
            for (index, tab) in self.file_tabs.iter().take(MAX_FILE_TABS).enumerate() {
                let active = self.active_file_tab.as_deref() == Some(tab.path.as_str());
                let title = crate::text::truncate_chars(&tab.display_title(), 28);
                chips.push(ViewNode::Button {
                    id: indexed(FILE_TAB_PREFIX, index),
                    label: if tab.dirty {
                        format!("{title} ·")
                    } else {
                        title
                    },
                    style: if active {
                        ButtonStyle::Primary
                    } else {
                        ButtonStyle::Ghost
                    },
                    disabled: false,
                    icon: None,
                    tooltip: Some(tab.path.clone()),
                    loading: false,
                    size: ControlSize::Sm,
                });
                chips.push(icon_button(
                    &indexed(FILE_TAB_CLOSE_PREFIX, index),
                    "x",
                    &format!("关闭标签 {}", tab.display_title()),
                ));
            }
            hstack_wrap(chips)
        };
        boxed(RIGHT_FILE_TABS, Spacing::None, body)
    }

    /// 代码面板主体（带 id 的容器，补丁整块替换它）。
    ///
    /// 右抽屉的标签条放在**这个容器内部**：`FileContent` 到达时补丁只替换
    /// `{scope}-code-pane`，标签条要是摆在容器外面，新文件读完标签也不会出现。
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
                        "只读展示",
                        Some(file.read_only_reason()),
                        ColorToken::Warning,
                    ),
                    ViewNode::Widget {
                        kind: "code-view".to_string(),
                        id: format!("{scope}-code-view"),
                        props: code_props(file, READ_ONLY_CHARS),
                    },
                ],
            ),
            // 可编辑代码视图：宿主 `CodeEditor` 上限 256 KiB 字符（Textarea 只有
            // 16 KiB），失焦 / 保存时回传 `code_editor_changed` / `code_editor_save`。
            // 超过 256 KiB 的文件在打开阶段就被标成只读（见 files::open_text），
            // 不会走到这条分支。
            Some(file) => ViewNode::CodeEditor {
                id: format!("{scope}-file-editor"),
                value: file.content.clone(),
                language: Some(file.language.clone()).filter(|value| !value.is_empty()),
                read_only: false,
                rows: 18,
                line_numbers: true,
            },
        };
        // 右抽屉是「多文件工作区」：顶上一排标签，点一个切一个。中间区不再
        // 重复一份 —— 两处同 id 会被宿主整棵拒掉。
        let body = if scope == "right" {
            vstack_gap(Spacing::Xs, vec![self.build_file_tab_strip(), body])
        } else {
            body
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
            small_button(
                &format!("{scope}-commit-open"),
                "提交",
                Some("git-commit-horizontal"),
            ),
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

/// 只读展示时的字符上限。
///
/// `code-view` 的 props 有 64 KiB 上限（整帧 4 MiB，但单个 Widget props 更紧），
/// 所以只读预览按 12 KiB 字符截断 —— 与可编辑上限（256 KiB）是两件事，显式分开。
const READ_ONLY_CHARS: usize = 12 * 1024;

/// 保存按钮：没有打开文件 / 文件只读时禁用，tooltip 说明原因。
fn save_button(scope: &str, enabled: bool, tooltip: &str) -> ViewNode {
    ViewNode::Button {
        id: format!("{scope}-save-file"),
        label: "保存".to_string(),
        style: ButtonStyle::Secondary,
        disabled: !enabled,
        icon: Some("save".to_string()),
        tooltip: Some(tooltip.to_string()),
        loading: false,
        size: ControlSize::Sm,
    }
}
