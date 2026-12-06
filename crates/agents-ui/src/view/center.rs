//! 中间区与右抽屉共用的「代码 / 差异」两页。
//!
//! 两页在中间区和右抽屉里都要出现，所以构造时带一个 `scope` 前缀
//! （`center` / `right`），节点 id 由前缀派生。同一时刻两处可以各显示一份，
//! id 不会撞车；补丁也只替换「当前真的渲染了」的那一份。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

/// 每组差异列表的展示上限；超出部分在组尾给出提示。
const MAX_DIFF_FILES: usize = 100;
/// 差异文件列表的最大高度，避免大改动把下方 diff 区挤没。
const DIFF_FILES_MAX_HEIGHT: f32 = 240.0;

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

        let mut header = vec![self.build_path_breadcrumb(scope, &path), ViewNode::Spacer];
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
        header.push(icon_button(
            &format!("{scope}-quicklook"),
            "eye",
            "系统预览",
        ));
        if window_controls {
            header.extend(self.window_controls(&WindowContent::Editor));
        }

        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    &format!("{scope}-code-header"),
                    Spacing::Xs,
                    hstack_gap(Spacing::Xs, header),
                ),
                fill_box(Spacing::None, self.build_code_body(scope)),
            ],
        )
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

    /// 路径条：只读纯文本。宿主面包屑的中间段是响应按钮，这里没有目录跳转
    /// 语义，渲染成按钮只会给人「点了没反应」的错觉。
    fn build_path_breadcrumb(&self, scope: &str, path: &str) -> ViewNode {
        let _ = scope;
        muted_text(crate::text::truncate_chars(path, 80))
    }

    /// 差异页：紧凑工具条 + 「已暂存 / 未暂存」两区文件列表 + 选中文件差异。
    ///
    /// 列表在上、差异在下：右抽屉只有 320px 宽，左右分栏会把两边都挤成一条；
    /// 中间区全宽时上下结构同样成立。
    pub(crate) fn build_diff_pane(&self, scope: &str) -> ViewNode {
        let mut header = vec![
            select_compact(
                &format!("{scope}-diff-mode"),
                Some("视图"),
                diff_mode_options(),
                self.diff_mode.as_prop(),
            ),
            badge(
                if self.git_status.branch.trim().is_empty() {
                    "detached".to_string()
                } else {
                    self.git_status.branch.clone()
                },
                ColorToken::Muted,
            ),
            ViewNode::Spacer,
        ];
        if let Some(diff) = &self.diff {
            if diff.hunk_count > 0 {
                header.push(badge(
                    format!("{} 个冲突块", diff.hunk_count),
                    ColorToken::Warning,
                ));
            }
        }
        header.push(icon_button(
            &format!("{scope}-diff-refresh"),
            "refresh-cw",
            "刷新差异",
        ));
        header.push(icon_button(
            &format!("{scope}-stage"),
            "plus",
            "暂存全部改动",
        ));
        header.push(icon_button(
            &format!("{scope}-unstage"),
            "minus",
            "取消暂存全部改动",
        ));
        header.push(icon_button(
            &format!("{scope}-commit-open"),
            "git-commit-horizontal",
            "提交已暂存改动",
        ));

        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    &format!("{scope}-diff-header"),
                    Spacing::Xs,
                    hstack_gap(Spacing::Xs, header),
                ),
                ViewNode::Box {
                    width: None,
                    max_height: Some(DIFF_FILES_MAX_HEIGHT),
                    fill: false,
                    context_menu: Vec::new(),
                    id: Some(format!("{scope}-diff-files")),
                    padding: Spacing::Xs,
                    radius: agents_protocol::RadiusToken::None,
                    background: None,
                    border: None,
                    max_width: None,
                    clickable: false,
                    accept_drops: false,
                    child: Box::new(self.build_diff_file_lists(scope)),
                },
                fill_box(Spacing::None, self.build_diff_body(scope)),
            ],
        )
    }

    /// 「已暂存 (N)」与「未暂存 / 未跟踪 (N)」两段；每行状态码 + 路径 + 行尾操作。
    fn build_diff_file_lists(&self, scope: &str) -> ViewNode {
        let staged = &self.git_status.staged;
        let unstaged = &self.git_status.unstaged;
        if staged.is_empty() && unstaged.is_empty() {
            return muted_text("工作区没有改动");
        }
        let sections = vec![
            self.build_diff_section(scope, "已暂存", staged, 0, true),
            self.build_diff_section(scope, "未暂存 / 未跟踪", unstaged, staged.len(), false),
        ];
        ViewNode::Scroll {
            fill: false,
            child: Box::new(vstack_gap(Spacing::Xs, sections)),
        }
    }

    fn build_diff_section(
        &self,
        scope: &str,
        title: &str,
        files: &[GitFileStatusVm],
        open_offset: usize,
        staged_side: bool,
    ) -> ViewNode {
        let mut rows = vec![hstack_gap(
            Spacing::Xs,
            vec![
                text(format!("{title} ({})", files.len())),
                ViewNode::Spacer,
                // 全量暂存 / 取消暂存是工具条里的全局动作，这里只留段标题。
            ],
        )];
        if files.is_empty() {
            rows.push(muted_text("无"));
        }
        for (index, file) in files.iter().take(MAX_DIFF_FILES).enumerate() {
            let open_index = open_offset + index;
            let path = if file.path.trim().is_empty() {
                "（未命名）".to_string()
            } else {
                crate::text::truncate_chars(&file.path, 60)
            };
            let mut row = vec![
                badge(file.status.clone(), diff_status_tone(&file.status)),
                ViewNode::Button {
                    id: indexed(GIT_FILE_OPEN_PREFIX, open_index),
                    label: path,
                    style: ButtonStyle::Ghost,
                    disabled: false,
                    icon: Some("file-diff".to_string()),
                    tooltip: Some("在下方查看这个文件的差异".to_string()),
                    loading: false,
                    size: ControlSize::Sm,
                },
                ViewNode::Spacer,
            ];
            if staged_side {
                row.push(icon_button(
                    &indexed(GIT_FILE_UNSTAGE_PREFIX, index),
                    "minus",
                    "取消暂存这个文件",
                ));
            } else {
                row.push(icon_button(
                    &indexed(GIT_FILE_STAGE_PREFIX, index),
                    "plus",
                    "暂存这个文件",
                ));
                row.push(icon_button(
                    &indexed(GIT_FILE_DISCARD_PREFIX, index),
                    "trash",
                    "丢弃这个文件的未暂存改动",
                ));
            }
            rows.push(boxed(
                &format!("{scope}-diff-file-{open_index}"),
                Spacing::Xs,
                hstack_gap(Spacing::Xs, row),
            ));
        }
        if files.len() > MAX_DIFF_FILES {
            rows.push(muted_text(format!(
                "另有 {} 个未展示",
                files.len() - MAX_DIFF_FILES
            )));
        }
        boxed(
            &format!(
                "{scope}-diff-section-{}",
                if open_offset == 0 {
                    "staged"
                } else {
                    "unstaged"
                }
            ),
            Spacing::Xs,
            vstack_gap(Spacing::Xs, rows),
        )
    }

    /// 差异面板主体（带 id 的容器）。
    pub(crate) fn build_diff_body(&self, scope: &str) -> ViewNode {
        let id = format!("{scope}-diff-pane");
        let body = match &self.diff {
            None => empty("没有差异", "在上面点一个改动文件查看差异"),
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
        boxed(&id, Spacing::None, scroll_fill(body))
    }
}

/// 逐文件状态码的颜色：新增绿、删除红、修改黄、未跟踪灰。
fn diff_status_tone(status: &str) -> ColorToken {
    match status.trim() {
        "A" | "??" | "?" => ColorToken::Success,
        "D" => ColorToken::Danger,
        "M" | "R" => ColorToken::Warning,
        _ => ColorToken::Muted,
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
