//! 预览页：Office / PDF 的解析结果。
//!
//! daemon 把文档解析成 Markdown（文字类）或二维表格（表格类）后推来，UI 只负责
//! 摆版式：Markdown 走 `markdown-preview` Widget，表格走宿主 `Table`。两样都有
//! 宿主的硬上限（Widget props 64 KiB、Table 12 列 200 行），超限时截断并给出
//! 中文提示，而不是让整棵树被宿主拒绝。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::*;

/// 左栏展示最近多少条消息（再多就比预览本身还占地方了）。
const OFFICE_MESSAGE_LIMIT: usize = 20;

/// 一次预览的展示状态。
#[derive(Debug, Clone, Default)]
pub(crate) struct OfficePreviewState {
    /// 文件路径。
    pub path: String,
    /// 解析器报告的类型。
    pub kind: String,
    /// 展示标题。
    pub title: String,
    /// 文档类内容。
    pub markdown: Option<String>,
    /// 表格类内容。
    pub rows: Option<Vec<Vec<String>>>,
    /// 解析器的补充说明。
    pub note: String,
    /// 可切换的工作表 / 页名（空表示只有一份内容）。
    pub sheets: Vec<String>,
    /// 当前展示的工作表。
    pub active_sheet: String,
}

/// 图片类预览的 `file:` 来源（非图片 / 路径为空时返回 `None`）。
///
/// 宿主只接受 `plugin:` / `file:` 两种前缀，且 `file:` 必须落在授权目录内；
/// 路径由 daemon 的 `Guard` 校验过，这里只负责拼前缀。
fn image_src(preview: &OfficePreviewState) -> Option<String> {
    let kind = preview.kind.trim().to_ascii_lowercase();
    let is_image = matches!(
        kind.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "image"
    );
    if !is_image || preview.path.trim().is_empty() {
        return None;
    }
    Some(format!("file:{}", preview.path.trim()))
}

impl AgentsView {
    /// 预览页根节点：左侧对话、右侧预览，一边看文档一边看 Agent 的说明。
    pub(crate) fn build_office_page(&self) -> ViewNode {
        let can_preview = !self.office_path.trim().is_empty();
        // 「刷新」对的是当前已经解析过的文件；还没预览过时才回落到输入框。
        let refresh_path = self
            .office
            .as_ref()
            .map(|preview| preview.path.clone())
            .filter(|path| !path.trim().is_empty())
            .unwrap_or_else(|| self.office_path.trim().to_string());
        let can_refresh = !refresh_path.trim().is_empty();
        let top = hstack_wrap(vec![
            ViewNode::Input {
                id: OFFICE_PATH.to_string(),
                value: self.office_path.clone(),
                label: None,
                placeholder: Some("Office / PDF 文件路径".to_string()),
                secret: false,
            },
            ViewNode::Button {
                id: OFFICE_PICK.to_string(),
                label: "选择文件".to_string(),
                style: agents_protocol::ButtonStyle::Ghost,
                disabled: false,
                icon: Some("folder-open".to_string()),
                tooltip: Some("用系统选择器挑一个 Office / PDF / 图片".to_string()),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
            ViewNode::Button {
                id: OFFICE_PREVIEW.to_string(),
                label: "预览".to_string(),
                style: agents_protocol::ButtonStyle::Secondary,
                disabled: !can_preview,
                icon: Some("eye".to_string()),
                tooltip: Some("解析后在这里以 Markdown 或表格展示".to_string()),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
            ViewNode::Button {
                id: OFFICE_REFRESH.to_string(),
                label: "刷新".to_string(),
                style: agents_protocol::ButtonStyle::Ghost,
                disabled: !can_refresh,
                icon: Some("refresh-cw".to_string()),
                tooltip: Some(if can_refresh {
                    "重新解析当前文件（内容可能已被外部修改）".to_string()
                } else {
                    "先选一个文件或输入路径".to_string()
                }),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
        ]);

        let mut right: Vec<ViewNode> = Vec::new();
        let sheets = self
            .office
            .as_ref()
            .map(|preview| preview.sheets.clone())
            .unwrap_or_default();
        let active_sheet = self
            .office
            .as_ref()
            .map(|preview| preview.active_sheet.clone())
            .unwrap_or_default();
        // 只有多份内容时才出现「工作表」下拉：只有一个 sheet 的文档摆一个
        // 只有一个选项的下拉，只是多一处要点的控件。
        if sheets.len() > 1 {
            // 宿主要求选项 value 非空、不重复、≤256 字符：解析器吐出来的表名
            // 不受我们控制，脏值在这里挡掉，别等到整棵树被拒。
            let mut seen = std::collections::BTreeSet::new();
            let options: Vec<ViewSelectOption> = sheets
                .iter()
                .filter(|sheet| !sheet.trim().is_empty())
                .filter(|sheet| seen.insert(sheet.as_str()))
                .take(agents_protocol::host_api::MAX_VIEW_SELECT_OPTIONS)
                .map(|sheet| {
                    option(
                        crate::text::truncate_chars(sheet, 120),
                        crate::text::truncate_chars(sheet, 32),
                    )
                })
                .collect();
            if options.len() > 1 {
                right.push(select(OFFICE_SHEET, Some("工作表"), options, &active_sheet));
            }
        }
        right.push(hstack_wrap(vec![
            ViewNode::Button {
                id: OFFICE_OPEN_SYSTEM.to_string(),
                label: "用系统应用打开".to_string(),
                style: agents_protocol::ButtonStyle::Ghost,
                // 解析器打不开的格式（透视表、宏）最终还是要交给原生应用。
                disabled: refresh_path.trim().is_empty(),
                icon: Some("external-link".to_string()),
                tooltip: Some("交给系统默认应用，插件不再解析".to_string()),
                loading: false,
                size: agents_protocol::ControlSize::Sm,
            },
            ViewNode::Spacer,
        ]));
        right.push(self.build_office_body());

        ViewNode::VStack {
            gap: agents_protocol::Spacing::Sm,
            align: agents_protocol::StackAlign::Stretch,
            justify: agents_protocol::StackJustify::Start,
            children: vec![
                top,
                ViewNode::Split {
                    id: Some(OFFICE_SPLIT.to_string()),
                    direction: agents_protocol::SplitDirection::Horizontal,
                    // 并排只为「一边看一边读」，比例固定 55%，不提供拖拽 ——
                    // 拖拽只对持久化布局有意义，这里没有可存的列。
                    resizable: false,
                    first: Box::new(self.build_office_messages()),
                    second: Box::new(vstack_gap(agents_protocol::Spacing::Xs, right)),
                    ratio: 0.55,
                },
            ],
        }
    }

    /// 左栏：当前会话最近 20 条消息的只读紧凑列表。
    pub(crate) fn build_office_messages(&self) -> ViewNode {
        let body = match self.active_session.clone() {
            None => empty(
                "未选择会话",
                "选中一个会话后，这里显示它最近的消息，方便对照预览",
            ),
            Some(session_id) => {
                let messages = self
                    .messages
                    .get(&session_id)
                    .map(|messages| messages.as_slice())
                    .unwrap_or(&[]);
                if messages.is_empty() {
                    empty("还没有消息", "当前会话的最近消息会显示在这里")
                } else {
                    let recent: Vec<&MessageVm> =
                        messages.iter().rev().take(OFFICE_MESSAGE_LIMIT).collect();
                    let mut children = vec![hstack(vec![
                        text("最近消息"),
                        ViewNode::Spacer,
                        muted_text(format!("{} 条", recent.len())),
                    ])];
                    for message in recent.into_iter().rev() {
                        let author = if message.author.trim().is_empty() {
                            message.role.label().to_string()
                        } else {
                            message.author.clone()
                        };
                        let content = if message.content.trim().is_empty() {
                            message.thinking.clone()
                        } else {
                            message.content.clone()
                        };
                        children.push(plain_box(
                            agents_protocol::Spacing::Xs,
                            vstack_gap(
                                agents_protocol::Spacing::Xs,
                                vec![
                                    hstack(vec![
                                        badge(
                                            message.role.label(),
                                            match message.role {
                                                MessageRole::User => ColorToken::Primary,
                                                MessageRole::Assistant => ColorToken::Success,
                                                _ => ColorToken::Muted,
                                            },
                                        ),
                                        ViewNode::Text {
                                            id: None,
                                            content: crate::text::truncate_chars(&author, 24),
                                            style: agents_protocol::TextStyle {
                                                size: agents_protocol::TextSize::Sm,
                                                weight: agents_protocol::TextWeight::Medium,
                                                ..agents_protocol::TextStyle::default()
                                            },
                                        },
                                        ViewNode::Spacer,
                                        muted_text(message.time_label.clone()),
                                    ]),
                                    muted_text(crate::text::truncate_chars(&content, 140)),
                                ],
                            ),
                        ));
                    }
                    vstack_gap(agents_protocol::Spacing::Xs, children)
                }
            }
        };
        boxed(OFFICE_MESSAGES, agents_protocol::Spacing::Sm, body)
    }

    /// 预览主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_office_body(&self) -> ViewNode {
        let body = match &self.office {
            None => empty(
                "还没有预览内容",
                "从文件树选择 Office/PDF 文件预览，也可以在上方直接输入路径",
            ),
            Some(preview) => {
                let title = if preview.title.trim().is_empty() {
                    preview.path.clone()
                } else {
                    preview.title.clone()
                };
                let mut header = vec![
                    text(crate::text::truncate_chars(&title, 80)),
                    badge(office_kind_label(&preview.kind), ColorToken::Primary),
                ];
                if !preview.active_sheet.trim().is_empty() {
                    header.push(badge(
                        crate::text::truncate_chars(&preview.active_sheet, 32),
                        ColorToken::Muted,
                    ));
                }
                header.push(ViewNode::Spacer);
                header.push(muted_text(crate::text::truncate_chars(&preview.path, 80)));
                let mut children = vec![hstack_wrap(header)];

                // 图片类文件（png / jpg / pdf 缩略图）直接用宿主 `Image` 内嵌，
                // 比「列一行路径 + 用系统应用打开」有用得多。
                if let Some(src) = image_src(preview) {
                    children.push(ViewNode::Image {
                        id: Some(OFFICE_IMAGE.to_string()),
                        src,
                        alt: Some(title.clone()),
                        width: None,
                        height: None,
                        fit: agents_protocol::host_api::ImageFit::Contain,
                        radius: agents_protocol::RadiusToken::Sm,
                    });
                }

                if let Some(markdown) = &preview.markdown {
                    if !markdown.trim().is_empty() {
                        children.push(ViewNode::Widget {
                            kind: "markdown-preview".to_string(),
                            id: OFFICE_MARKDOWN.to_string(),
                            props: serde_json::json!({
                                "markdown": crate::text::truncate_bytes(
                                    markdown,
                                    MARKDOWN_PROP_LIMIT,
                                    crate::text::TRUNCATION_NOTICE,
                                ),
                                "wrap": true,
                            }),
                        });
                    }
                }

                if let Some(rows) = &preview.rows {
                    children.push(office_table(rows));
                }

                if markdown_missing(preview) && preview.rows.is_none() {
                    children.push(empty(
                        "没有可展示的内容",
                        "解析器没有返回正文或表格，看看下面的说明",
                    ));
                }

                if !preview.note.trim().is_empty() {
                    children.push(alert(
                        "解析说明",
                        Some(preview.note.clone()),
                        ColorToken::Primary,
                    ));
                }

                vstack_gap(Spacing::Sm, children)
            }
        };
        boxed(OFFICE_BODY, Spacing::None, body)
    }
}

/// 文档类预览既没有正文、也没有表格时，页面不能只剩一个标题。
fn markdown_missing(preview: &OfficePreviewState) -> bool {
    preview
        .markdown
        .as_ref()
        .map(|markdown| markdown.trim().is_empty())
        .unwrap_or(true)
}

/// 二维表格 → 宿主 `Table`（12 列 / 200 行以内，超限截断并说明）。
fn office_table(rows: &[Vec<String>]) -> ViewNode {
    if rows.is_empty() {
        return muted_text("预览里没有数据行");
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    if columns == 0 {
        return muted_text("预览里没有数据行");
    }
    let columns = columns.min(MAX_TABLE_COLUMNS);
    // 表格数据本身没有表头，合成一列中文表头比「把第一行数据当表头」更诚实：
    // 用户的表头行会被原样当成第一行数据展示，不会被吃掉。
    let headers: Vec<String> = (1..=columns).map(|index| format!("列 {index}")).collect();
    let shown: Vec<Vec<String>> = rows
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|row| {
            (0..columns)
                .map(|index| {
                    row.get(index)
                        .map(|cell| crate::text::truncate_chars(cell, 200))
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect();

    let mut children = Vec::new();
    if rows.len() > MAX_TABLE_ROWS || rows.iter().map(Vec::len).max().unwrap_or(0) > columns {
        children.push(alert(
            "表格过大，已截断",
            Some(format!(
                "只展示前 {MAX_TABLE_ROWS} 行、{MAX_TABLE_COLUMNS} 列。"
            )),
            ColorToken::Warning,
        ));
    }
    children.push(ViewNode::Table {
        headers,
        rows: shown,
    });
    vstack_gap(Spacing::Xs, children)
}

/// 预览类型的中文标签。
fn office_kind_label(kind: &str) -> String {
    match kind.trim().to_ascii_lowercase().as_str() {
        "word" | "doc" | "docx" => "文档".to_string(),
        "excel" | "xls" | "xlsx" | "csv" => "表格".to_string(),
        "pdf" => "PDF".to_string(),
        "powerpoint" | "ppt" | "pptx" => "演示".to_string(),
        "" => "未知类型".to_string(),
        other => other.to_string(),
    }
}
