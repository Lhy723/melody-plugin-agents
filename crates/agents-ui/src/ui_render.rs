//! 消息内动态 UI 白名单。
//!
//! daemon 把 Agent 产出的结构化片段（`ui_render_json`）原样送进 [`crate::MessageVm`]，
//! 这里负责把它变成宿主认识的原语：`card` → `Box` + `Text`、`table` → `Table`、
//! `line-chart` / `bar-chart` → `Canvas`。**白名单之外一律不执行**：未知类型跳过并
//! 记录一条中文说明，JSON 本身坏掉时降级成 `code-block` 展示原文 —— 动态 UI 不是
//! WebView，不存在「跑一段脚本」这条路。
//!
//! # 上限
//!
//! 宿主对 `Table`（12 列 / 200 行）、`Canvas`（4096 条指令）与文本长度都有硬限制，
//! 超限会让**整棵树**被拒。这里的策略统一是「先截断、再附一条说明」：用户看到的
//! 是少了尾巴的真实数据，而不是一页渲染失败。
//!
//! 所有函数都是纯函数：不读文件、不取时间、不碰环境，同一个 JSON 永远画出同一棵树。

use agents_protocol::{
    ColorToken, DrawCmd, Point, RadiusToken, Spacing, StackAlign, StackJustify, TextSize,
    TextStyle, TextWeight, ViewNode,
};

/// 单条消息最多渲染多少个动态块。
pub(crate) const MAX_BLOCKS: usize = 8;
/// 表格列数上限（与宿主 `MAX_TABLE_COLUMNS` 对齐）。
pub(crate) const MAX_TABLE_COLUMNS: usize = 12;
/// 表格行数上限（比宿主的 200 更保守：消息流里一张 200 行的表会淹掉正文）。
pub(crate) const MAX_TABLE_ROWS: usize = 100;
/// 单元格 / 表头的字符上限。
pub(crate) const MAX_CELL_CHARS: usize = 200;
/// 图表标签数量上限。
pub(crate) const MAX_LABELS: usize = 60;
/// 折线图的 series 数量上限。
pub(crate) const MAX_SERIES: usize = 4;
/// 单个 series 的点数上限。
pub(crate) const MAX_VALUES: usize = 60;
/// 单个文本字段的字节上限。
pub(crate) const MAX_TEXT_BYTES: usize = 2 * 1024;
/// 原始 JSON 展示上限（解析失败时的降级路径）。
pub(crate) const MAX_RAW_BYTES: usize = 12 * 1024;
/// 原始 JSON 的解析上限：再大就不再尝试解析，直接按原文展示。
pub(crate) const MAX_DYNAMIC_RAW_BYTES: usize = 64 * 1024;
/// 画布尺寸（宽 × 高，逻辑像素）。
const CANVAS_WIDTH: f32 = 600.0;
const CANVAS_HEIGHT: f32 = 200.0;
/// 画布内边距（留给标签与轴）。
const CHART_PADDING: f32 = 16.0;
/// 画布指令上限（与宿主的 `MAX_CANVAS_COMMANDS` 对齐）。
const MAX_CANVAS_COMMANDS: usize = 4096;
/// 最多展示几条轴标签（首尾各一条就够定位区间）。
const MAX_AXIS_LABELS: usize = 2;

/// 渲染一条消息的动态块。
///
/// `stem` 是消息节点 id 段（`msg-md-<stem>` 里的 `<stem>`）：`Canvas` / `Widget`
/// 需要全局唯一 id，必须挂在消息自己的命名空间下，不能各写一套。
/// 返回 `None` 表示这条消息没有可展示的动态块（空串 / 空 `blocks`）。
pub(crate) fn render(raw: &str, stem: &str) -> Option<ViewNode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if raw.len() > MAX_DYNAMIC_RAW_BYTES {
        return Some(fallback(raw, stem, "动态块超过 64 KiB，按原文展示"));
    }
    let parsed: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return Some(fallback(raw, stem, "动态块 JSON 解析失败，按原文展示")),
    };
    let Some(blocks) = parsed.get("blocks").and_then(|value| value.as_array()) else {
        return Some(fallback(raw, stem, "动态块缺少 blocks 数组，按原文展示"));
    };
    if blocks.is_empty() {
        return None;
    }

    let mut notes = Notes::default();
    if blocks.len() > MAX_BLOCKS {
        notes.add(format!(
            "动态块共 {} 个，只展示前 {MAX_BLOCKS} 个",
            blocks.len()
        ));
    }
    let mut children: Vec<ViewNode> = Vec::new();
    for (index, block) in blocks.iter().take(MAX_BLOCKS).enumerate() {
        let canvas_id = format!("{stem}-ui-{index}");
        if let Some(node) = render_block(block, &canvas_id, &mut notes) {
            children.push(node);
        }
    }
    if children.is_empty() {
        children.push(empty("没有可展示的动态块", "块类型都不在白名单内"));
    }
    if let Some(note) = notes.finish() {
        children.push(ViewNode::Alert {
            title: "动态块已调整".to_string(),
            description: Some(note),
            tone: ColorToken::Warning,
        });
    }
    Some(stack(Spacing::Sm, children))
}

/// 收集「截断 / 跳过」的说明。
///
/// 去重 + 上限 8 条：一张表里 50 行超长单元格不该生成 50 行说明。
#[derive(Debug, Default)]
struct Notes {
    lines: Vec<String>,
}

impl Notes {
    fn add(&mut self, line: String) {
        if self.lines.len() < 8 && !self.lines.contains(&line) {
            self.lines.push(line);
        }
    }

    fn finish(self) -> Option<String> {
        if self.lines.is_empty() {
            None
        } else {
            Some(self.lines.join("\n"))
        }
    }
}

fn render_block(block: &serde_json::Value, canvas_id: &str, notes: &mut Notes) -> Option<ViewNode> {
    let kind = block
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    match kind {
        "card" => render_card(block, notes),
        "table" => render_table(block, notes),
        "line-chart" => render_line_chart(block, canvas_id, notes),
        "bar-chart" => render_bar_chart(block, canvas_id, notes),
        other => {
            let label = if other.trim().is_empty() {
                "缺少 type".to_string()
            } else {
                format!(
                    "未知块类型「{}」",
                    crate::text::truncate_chars(other.trim(), 24)
                )
            };
            notes.add(format!("{label}，已跳过"));
            None
        }
    }
}

/// JSON 解析失败 / 结构不认识时的降级：原文进 `code-block`，附一句中文说明。
fn fallback(raw: &str, stem: &str, hint: &str) -> ViewNode {
    let code = crate::text::truncate_bytes(raw, MAX_RAW_BYTES, "\n…（原始 JSON 过长，已截断）");
    stack(
        Spacing::Xs,
        vec![
            ViewNode::Widget {
                kind: "code-block".to_string(),
                id: format!("{stem}-ui-raw"),
                props: serde_json::json!({
                    "code": code,
                    "language": "json",
                }),
            },
            muted(hint),
        ],
    )
}

// ───────────────────────────── 四种块 ─────────────────────────────

fn render_card(block: &serde_json::Value, notes: &mut Notes) -> Option<ViewNode> {
    let title = field_text(block.get("title"), notes);
    let body = field_text(block.get("body"), notes);
    let footer = field_text(block.get("footer"), notes);
    if title.is_empty() && body.is_empty() && footer.is_empty() {
        notes.add("卡片没有内容，已跳过".to_string());
        return None;
    }
    let mut children = Vec::new();
    if !title.is_empty() {
        children.push(text_node(
            &title,
            TextSize::Base,
            TextWeight::Medium,
            ColorToken::Foreground,
        ));
    }
    if !body.is_empty() {
        children.push(text_node(
            &body,
            TextSize::Sm,
            TextWeight::Regular,
            ColorToken::Foreground,
        ));
    }
    if !footer.is_empty() {
        children.push(muted(&footer));
    }
    Some(ViewNode::Box {
        width: None,
        max_height: None,
        fill: false,
        context_menu: Vec::new(),
        id: None,
        padding: Spacing::Sm,
        radius: RadiusToken::Sm,
        background: Some(ColorToken::Surface),
        border: Some(ColorToken::Border),
        max_width: None,
        clickable: false,
        accept_drops: false,
        child: Box::new(stack(Spacing::Xs, children)),
    })
}

fn render_table(block: &serde_json::Value, notes: &mut Notes) -> Option<ViewNode> {
    let mut headers = string_list(block.get("headers"));
    if headers.is_empty() {
        notes.add("表格缺少表头，已跳过".to_string());
        return None;
    }
    if headers.len() > MAX_TABLE_COLUMNS {
        notes.add(format!("表格超过 {MAX_TABLE_COLUMNS} 列，已截断"));
        headers.truncate(MAX_TABLE_COLUMNS);
    }
    for header in &mut headers {
        *header = crate::text::truncate_chars(header, MAX_CELL_CHARS);
    }

    let raw_rows = match block.get("rows").and_then(|value| value.as_array()) {
        Some(rows) => rows,
        None => {
            notes.add("表格缺少 rows 数组，已跳过".to_string());
            return None;
        }
    };
    if raw_rows.len() > MAX_TABLE_ROWS {
        notes.add(format!("表格超过 {MAX_TABLE_ROWS} 行，已截断"));
    }
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(raw_rows.len().min(MAX_TABLE_ROWS));
    let mut cell_trimmed = false;
    for raw_row in raw_rows.iter().take(MAX_TABLE_ROWS) {
        let mut cells: Vec<String> = raw_row
            .as_array()
            .map(|cells| {
                cells
                    .iter()
                    .take(headers.len())
                    .map(|cell| {
                        let text = cell_text(cell);
                        if text.chars().count() > MAX_CELL_CHARS {
                            cell_trimmed = true;
                        }
                        crate::text::truncate_chars(&text, MAX_CELL_CHARS)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // 宿主要求每一行的列数与表头严格一致：短了补空、长了截掉。
        if cells.len() < headers.len() {
            cells.resize(headers.len(), String::new());
        }
        rows.push(cells);
    }
    if cell_trimmed {
        notes.add(format!("单元格超过 {MAX_CELL_CHARS} 字符，已截断"));
    }
    Some(ViewNode::Table { headers, rows })
}

fn render_line_chart(
    block: &serde_json::Value,
    canvas_id: &str,
    notes: &mut Notes,
) -> Option<ViewNode> {
    let title = field_text(block.get("title"), notes);
    let labels = chart_labels(block, notes);
    let series = chart_series(block, notes);

    let mut children: Vec<ViewNode> = Vec::new();
    if !title.is_empty() {
        children.push(text_node(
            &title,
            TextSize::Base,
            TextWeight::Medium,
            ColorToken::Foreground,
        ));
    }
    if series.iter().all(|(_, values)| values.is_empty()) {
        children.push(empty("折线图暂无数据", "series 里没有可绘制的数值"));
        return Some(stack(Spacing::Xs, children));
    }
    let commands = line_commands(&series, &labels);
    children.push(ViewNode::Canvas {
        id: canvas_id.to_string(),
        width: CANVAS_WIDTH,
        height: CANVAS_HEIGHT,
        commands,
    });
    Some(stack(Spacing::Xs, children))
}

fn render_bar_chart(
    block: &serde_json::Value,
    canvas_id: &str,
    notes: &mut Notes,
) -> Option<ViewNode> {
    let title = field_text(block.get("title"), notes);
    let labels = chart_labels(block, notes);
    if block
        .get("values")
        .and_then(|value| value.as_array())
        .map(|values| values.len() > MAX_VALUES)
        .unwrap_or(false)
    {
        notes.add(format!("柱状图数据点超过 {MAX_VALUES} 个，已截断"));
    }
    let values = number_list(block.get("values"), MAX_VALUES);

    let mut children: Vec<ViewNode> = Vec::new();
    if !title.is_empty() {
        children.push(text_node(
            &title,
            TextSize::Base,
            TextWeight::Medium,
            ColorToken::Foreground,
        ));
    }
    if values.is_empty() {
        children.push(empty("柱状图暂无数据", "values 里没有可绘制的数值"));
        return Some(stack(Spacing::Xs, children));
    }
    let commands = bar_commands(&values, &labels);
    children.push(ViewNode::Canvas {
        id: canvas_id.to_string(),
        width: CANVAS_WIDTH,
        height: CANVAS_HEIGHT,
        commands,
    });
    Some(stack(Spacing::Xs, children))
}

// ───────────────────────────── 图表指令 ─────────────────────────────

/// 网格 + 坐标轴（所有图表共用）。
fn chart_frame() -> Vec<DrawCmd> {
    let mut commands = Vec::new();
    let left = CHART_PADDING;
    let right = CANVAS_WIDTH - CHART_PADDING;
    let top = CHART_PADDING;
    let bottom = CANVAS_HEIGHT - CHART_PADDING;
    // 4 条水平网格线 + 底部基线。
    for step in 0..=4u8 {
        let y = top + (bottom - top) * f32::from(step) / 4.0;
        commands.push(DrawCmd::Line {
            from: Point { x: left, y },
            to: Point { x: right, y },
            color: ColorToken::Border,
            width: 1.0,
            hit_id: None,
        });
    }
    // 左侧纵轴。
    commands.push(DrawCmd::Line {
        from: Point { x: left, y: top },
        to: Point { x: left, y: bottom },
        color: ColorToken::Border,
        width: 1.0,
        hit_id: None,
    });
    commands
}

fn series_color(index: usize) -> ColorToken {
    match index {
        0 => ColorToken::Primary,
        1 => ColorToken::Accent,
        2 => ColorToken::Success,
        3 => ColorToken::Danger,
        _ => ColorToken::Muted,
    }
}

fn line_commands(series: &[(String, Vec<f64>)], labels: &[String]) -> Vec<DrawCmd> {
    let mut commands = chart_frame();
    let usable_w = CANVAS_WIDTH - 2.0 * CHART_PADDING;
    let usable_h = CANVAS_HEIGHT - 2.0 * CHART_PADDING;
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for (_, values) in series {
        for value in values {
            min = min.min(*value);
            max = max.max(*value);
        }
    }
    if !min.is_finite() || !max.is_finite() {
        return commands;
    }
    if (max - min).abs() < f64::EPSILON {
        // 一条水平线：给它一点上下余量，否则所有点都压在基线上。
        let pad = max.abs().max(1.0) * 0.1;
        min -= pad;
        max += pad;
    }
    let range = max - min;
    let x_of = |index: usize, len: usize| -> f32 {
        let ratio = if len <= 1 {
            0.5
        } else {
            index as f32 / (len - 1) as f32
        };
        CHART_PADDING + ratio * usable_w
    };
    let y_of = |value: f64| -> f32 {
        let ratio = ((value - min) / range) as f32;
        CANVAS_HEIGHT - CHART_PADDING - ratio.clamp(0.0, 1.0) * usable_h
    };

    for (index, (_, values)) in series.iter().enumerate() {
        let color = series_color(index);
        let mut previous: Option<Point> = None;
        for (point_index, value) in values.iter().enumerate() {
            let point = Point {
                x: x_of(point_index, values.len()),
                y: y_of(*value),
            };
            if let Some(from) = previous {
                commands.push(DrawCmd::Line {
                    from,
                    to: point,
                    color,
                    width: 1.5,
                    hit_id: None,
                });
            }
            commands.push(DrawCmd::Circle {
                center: point,
                radius: 2.5,
                fill: Some(color),
                stroke: None,
                hit_id: None,
            });
            previous = Some(point);
        }
    }
    commands.extend(axis_label_commands(labels));
    commands.truncate(MAX_CANVAS_COMMANDS);
    commands
}

fn bar_commands(values: &[f64], labels: &[String]) -> Vec<DrawCmd> {
    let mut commands = chart_frame();
    let usable_w = CANVAS_WIDTH - 2.0 * CHART_PADDING;
    let usable_h = CANVAS_HEIGHT - 2.0 * CHART_PADDING;
    let peak = values.iter().fold(0.0f64, |acc, value| acc.max(*value));
    let denominator = if peak > 0.0 { peak } else { 1.0 };
    let slot = usable_w / values.len().max(1) as f32;
    let bar_width = (slot - 2.0).clamp(1.0, CANVAS_WIDTH);
    for (index, value) in values.iter().enumerate() {
        if !value.is_finite() || *value <= 0.0 {
            continue;
        }
        let ratio = (*value / denominator) as f32;
        let height = (ratio.clamp(0.0, 1.0) * usable_h).clamp(1.0, CANVAS_HEIGHT);
        let x = (CHART_PADDING + index as f32 * slot).min(CANVAS_WIDTH - bar_width);
        let y = (CANVAS_HEIGHT - CHART_PADDING - height).max(0.0);
        commands.push(DrawCmd::Rect {
            x,
            y,
            width: bar_width,
            height,
            fill: Some(ColorToken::Primary),
            stroke: None,
            corner_radius: 1.0,
            hit_id: None,
        });
    }
    commands.extend(axis_label_commands(labels));
    commands.truncate(MAX_CANVAS_COMMANDS);
    commands
}

/// 首尾两条横轴标签（足够定位区间，又不会在 600px 里挤成一团）。
fn axis_label_commands(labels: &[String]) -> Vec<DrawCmd> {
    let mut commands = Vec::new();
    if labels.is_empty() {
        return commands;
    }
    let mut shown: Vec<(usize, &String)> = Vec::new();
    if labels.len() > MAX_AXIS_LABELS {
        shown.push((0, &labels[0]));
        if let Some(last) = labels.last() {
            shown.push((labels.len() - 1, last));
        }
    } else {
        shown.extend(labels.iter().enumerate());
    }
    shown.truncate(MAX_AXIS_LABELS);
    for (index, label) in shown {
        let ratio = if labels.len() <= 1 {
            0.0
        } else {
            index as f32 / (labels.len() - 1) as f32
        };
        let x =
            (CHART_PADDING + ratio * (CANVAS_WIDTH - 2.0 * CHART_PADDING)).min(CANVAS_WIDTH - 8.0);
        commands.push(DrawCmd::Text {
            position: Point {
                x,
                y: CANVAS_HEIGHT - 2.0,
            },
            text: crate::text::truncate_chars(label, 16),
            color: ColorToken::Muted,
            size: 10.0,
            hit_id: None,
        });
    }
    commands
}

// ───────────────────────────── 取值工具 ─────────────────────────────

fn stack(gap: Spacing, children: Vec<ViewNode>) -> ViewNode {
    ViewNode::VStack {
        fill: false,
        gap,
        align: StackAlign::Stretch,
        justify: StackJustify::Start,
        children,
    }
}

fn text_node(content: &str, size: TextSize, weight: TextWeight, tone: ColorToken) -> ViewNode {
    ViewNode::Text {
        id: None,
        content: content.to_string(),
        style: TextStyle {
            color: tone,
            size,
            weight,
            ..TextStyle::default()
        },
    }
}

fn muted(content: &str) -> ViewNode {
    text_node(
        content,
        TextSize::Sm,
        TextWeight::Regular,
        ColorToken::Muted,
    )
}

fn empty(title: &str, description: &str) -> ViewNode {
    ViewNode::Empty {
        title: title.to_string(),
        description: Some(description.to_string()),
    }
}

/// 读一个文本字段：字符串原样，标量转字符串；超过 2 KiB 截断并记 note。
fn field_text(value: Option<&serde_json::Value>, notes: &mut Notes) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let raw = match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => return String::new(),
        // 非字符串标量走与单元格同一套转写：布尔值落成「是 / 否」，
        // 不会在中文卡片里露出 `true`。
        other => cell_text(other),
    };
    if raw.len() > MAX_TEXT_BYTES {
        notes.add(format!("文本超过 {} KiB，已截断", MAX_TEXT_BYTES / 1024));
    }
    crate::text::truncate_bytes(&raw, MAX_TEXT_BYTES, "…（已截断）")
}

/// 读一个字符串数组；非字符串元素按标量转写。
fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    match value.and_then(|value| value.as_array()) {
        Some(items) => items.iter().map(cell_text).collect(),
        None => Vec::new(),
    }
}

fn chart_labels(block: &serde_json::Value, notes: &mut Notes) -> Vec<String> {
    let mut labels = string_list(block.get("labels"));
    if labels.len() > MAX_LABELS {
        notes.add(format!("图表标签超过 {MAX_LABELS} 个，已截断"));
        labels.truncate(MAX_LABELS);
    }
    labels
}

/// `series: [{name, values}]` → `[(name, values)]`，数量与点数都过上限。
fn chart_series(block: &serde_json::Value, notes: &mut Notes) -> Vec<(String, Vec<f64>)> {
    let items = match block.get("series").and_then(|value| value.as_array()) {
        Some(items) => items,
        None => return Vec::new(),
    };
    if items.len() > MAX_SERIES {
        notes.add(format!("折线图超过 {MAX_SERIES} 条序列，已截断"));
    }
    let mut out = Vec::new();
    for item in items.iter().take(MAX_SERIES) {
        let name = item
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        if item
            .get("values")
            .and_then(|value| value.as_array())
            .map(|values| values.len() > MAX_VALUES)
            .unwrap_or(false)
        {
            notes.add(format!("折线图数据点超过 {MAX_VALUES} 个，已截断"));
        }
        out.push((name, number_list(item.get("values"), MAX_VALUES)));
    }
    out
}

/// 数值数组：非有限数直接丢弃，超出上限截断并记 note。
fn number_list(value: Option<&serde_json::Value>, limit: usize) -> Vec<f64> {
    let items = match value.and_then(|value| value.as_array()) {
        Some(items) => items,
        None => return Vec::new(),
    };
    let mut out: Vec<f64> = Vec::with_capacity(items.len().min(limit));
    for item in items.iter().take(limit) {
        let number = item.as_f64().or_else(|| {
            item.as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        });
        if let Some(number) = number {
            if number.is_finite() {
                out.push(number);
            }
        }
    }
    out
}

/// 单元格取值：字符串原样；数字去掉无意义的小数位；布尔转中文；对象/数组转 JSON。
fn cell_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(flag) => {
            if *flag {
                "是".to_string()
            } else {
                "否".to_string()
            }
        }
        serde_json::Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(unsigned) = number.as_u64() {
                unsigned.to_string()
            } else {
                let float = number.as_f64().unwrap_or_default();
                if float.fract().abs() < f64::EPSILON {
                    format!("{float:.0}")
                } else {
                    float.to_string()
                }
            }
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(node: &ViewNode) {
        if let Err(error) = node.validate() {
            panic!("动态 UI 树不合法：{error:?}");
        }
    }

    #[test]
    fn card_renders_title_body_and_footer() {
        let node = render(
            r#"{"blocks":[{"type":"card","title":"构建结果","body":"全部通过","footer":"刚刚"}]}"#,
            "m1",
        );
        let node = match node {
            Some(node) => node,
            None => panic!("卡片必须渲染"),
        };
        validate(&node);
        let mut texts = Vec::new();
        collect_text(&node, &mut texts);
        assert!(texts.iter().any(|text| text == "构建结果"));
    }

    #[test]
    fn table_pads_short_rows_to_header_width() {
        let node = match render(
            r#"{"blocks":[{"type":"table","headers":["名称","数量","状态"],"rows":[["a","1"]]}]}"#,
            "m1",
        ) {
            Some(node) => node,
            None => panic!("表格必须渲染"),
        };
        validate(&node);
        let mut found = false;
        walk(&node, &mut |node| {
            if let ViewNode::Table { headers, rows } = node {
                found = true;
                assert_eq!(headers.len(), 3);
                assert_eq!(rows.first().map(Vec::len), Some(3));
            }
        });
        assert!(found, "必须渲染成 Table");
    }

    #[test]
    fn line_chart_draws_a_canvas_and_stays_in_budget() {
        let node = match render(
            r#"{"blocks":[{"type":"line-chart","title":"延迟","labels":["1 月","2 月"],
                "series":[{"name":"p50","values":[10,20]},{"name":"p95","values":[30,45]}]}]}"#,
            "m1",
        ) {
            Some(node) => node,
            None => panic!("折线图必须渲染"),
        };
        validate(&node);
        walk(&node, &mut |node| {
            if let ViewNode::Canvas {
                width,
                height,
                commands,
                ..
            } = node
            {
                assert_eq!((*width, *height), (600.0, 200.0));
                assert!(!commands.is_empty() && commands.len() <= MAX_CANVAS_COMMANDS);
            }
        });
    }

    #[test]
    fn bar_chart_draws_a_canvas() {
        let node = match render(
            r#"{"blocks":[{"type":"bar-chart","title":"每天","labels":["一","二"],"values":[3,5]}]}"#,
            "m1",
        ) {
            Some(node) => node,
            None => panic!("柱状图必须渲染"),
        };
        validate(&node);
    }

    #[test]
    fn unknown_block_is_skipped_with_a_note() {
        let node = match render(r#"{"blocks":[{"type":"video","src":"x"}]}"#, "m1") {
            Some(node) => node,
            None => panic!("必须给出说明，而不是空白"),
        };
        validate(&node);
        let mut texts = Vec::new();
        collect_text(&node, &mut texts);
        assert!(texts.iter().any(|text| text.contains("未知块类型")));
    }

    #[test]
    fn broken_json_falls_back_to_a_code_block() {
        let node = match render("{不是 JSON", "m1") {
            Some(node) => node,
            None => panic!("解析失败必须降级"),
        };
        validate(&node);
        let mut kinds = Vec::new();
        walk(&node, &mut |node| {
            if let ViewNode::Widget { kind, .. } = node {
                kinds.push(kind.clone());
            }
        });
        assert_eq!(kinds, vec!["code-block".to_string()]);
    }

    #[test]
    fn oversize_blocks_are_truncated_with_a_note() {
        let mut blocks = Vec::new();
        for index in 0..12 {
            blocks.push(format!("{{\"type\":\"card\",\"title\":\"第 {index} 张\"}}"));
        }
        let raw = format!("{{\"blocks\":[{}]}}", blocks.join(","));
        let node = match render(&raw, "m1") {
            Some(node) => node,
            None => panic!("必须渲染"),
        };
        validate(&node);
        let mut texts = Vec::new();
        collect_text(&node, &mut texts);
        assert!(texts.iter().any(|text| text.contains("只展示前 8 个")));
        assert!(!texts.iter().any(|text| text == "第 11 张"));
    }

    #[test]
    fn empty_blocks_render_nothing() {
        assert!(render("", "m1").is_none());
        assert!(render(r#"{"blocks":[]}"#, "m1").is_none());
        assert!(render("   ", "m1").is_none());
    }

    fn walk<F: FnMut(&ViewNode)>(node: &ViewNode, visit: &mut F) {
        visit(node);
        match node {
            ViewNode::VStack { children, .. } | ViewNode::HStack { children, .. } => {
                for child in children {
                    walk(child, visit);
                }
            }
            ViewNode::Box { child, .. } => walk(child, visit),
            ViewNode::Split { first, second, .. } => {
                walk(first, visit);
                walk(second, visit);
            }
            _ => {}
        }
    }

    fn collect_text(node: &ViewNode, out: &mut Vec<String>) {
        walk(node, &mut |node| match node {
            ViewNode::Text { content, .. } => out.push(content.clone()),
            ViewNode::Alert {
                title, description, ..
            } => {
                out.push(title.clone());
                if let Some(description) = description {
                    out.push(description.clone());
                }
            }
            _ => {}
        });
    }
}
