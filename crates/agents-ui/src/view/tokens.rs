//! Token 用量与成本分析。
//!
//! 两张真实绘制的 `Canvas`：一张按天的趋势柱状图、一张 7×24 的活动热力图，
//! 指令全部由 [`crate::canvas`] 从 `TokenSummaryVm` 算出来（不是 daemon 塞进来
//! 的死图，也不是占位符）。下面的表格给「按模型」的明细。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

/// 趋势图宽度。
const TREND_WIDTH: f32 = 640.0;
/// 趋势图高度。
const TREND_HEIGHT: f32 = 140.0;
/// 热力图宽度。
const HEATMAP_WIDTH: f32 = 640.0;
/// 热力图高度。
const HEATMAP_HEIGHT: f32 = 168.0;

impl AgentsView {
    /// 统计页根节点。
    pub(crate) fn build_tokens(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    TOKENS_HEADER,
                    Spacing::Xs,
                    hstack_gap(Spacing::Xs, vec![text("统计"), ViewNode::Spacer]),
                ),
                boxed(TOKENS_FILTER_ROW, Spacing::Xs, self.build_tokens_filters()),
                fill_box(Spacing::None, scroll_fill(self.build_tokens_body())),
            ],
        )
    }

    /// 筛选条：工作区 / Agent / 模型 / 时间范围。
    ///
    /// 候选值来自 daemon 的 `DISTINCT` 结果，第一项固定是「全部」。
    fn build_tokens_filters(&self) -> ViewNode {
        let filter = &self.tokens.filter;
        let with_all = |options: &[ViewSelectOption], label: &str| {
            let mut values = vec![option(TOKEN_FILTER_ALL, format!("全部{label}"))];
            values.extend(options.iter().cloned());
            values
        };
        let ranges = vec![
            option("7d", "近 7 天"),
            option("30d", "近 30 天"),
            option("90d", "近 90 天"),
            option("all", "全部"),
        ];
        hstack_gap(
            Spacing::Xs,
            vec![
                select_compact(
                    TOKENS_FILTER_WORKSPACE,
                    Some("工作区"),
                    with_all(&filter.workspaces, "工作区"),
                    TokenQuery::selection_value(&filter.workspace_id),
                ),
                select_compact(
                    TOKENS_FILTER_AGENT,
                    Some("Agent"),
                    with_all(&filter.agents, "Agent"),
                    TokenQuery::selection_value(&filter.agent_id),
                ),
                select_compact(
                    TOKENS_FILTER_MODEL,
                    Some("模型"),
                    with_all(&filter.models, "模型"),
                    TokenQuery::selection_value(&filter.model),
                ),
                select_compact(TOKENS_FILTER_RANGE, Some("时间"), ranges, &filter.range),
                ViewNode::Spacer,
            ],
        )
    }

    /// 统计主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_tokens_body(&self) -> ViewNode {
        let summary = &self.tokens;
        let mut children: Vec<ViewNode> = Vec::new();

        children.push(ViewNode::Grid {
            columns: 4,
            gap: Spacing::Sm,
            children: vec![
                stat_card("输入", crate::text::format_count(summary.total_input)),
                stat_card("输出", crate::text::format_count(summary.total_output)),
                stat_card("缓存", crate::text::format_count(summary.total_cache)),
                stat_card("成本", crate::text::format_cost(summary.total_cost_usd)),
            ],
        });

        if !summary.note.trim().is_empty() {
            // 「未定价」是一个会让人误读成本的坑：明确说出来，别让 0 美元
            // 看起来像「这个月没花钱」。
            children.push(muted_text(crate::text::truncate_chars(&summary.note, 200)));
        }

        children.push(ViewNode::Canvas {
            id: TOKENS_TREND.to_string(),
            width: TREND_WIDTH,
            height: TREND_HEIGHT,
            commands: crate::canvas::token_trend_commands(&summary.days, TREND_WIDTH, TREND_HEIGHT),
        });

        children.push(text("按模型"));
        if summary.models.is_empty() {
            children.push(empty("暂无模型用量", "跑一个回合后这里会出现明细"));
        } else {
            children.push(ViewNode::Table {
                headers: vec![
                    "模型".to_string(),
                    "输入".to_string(),
                    "输出".to_string(),
                    "缓存".to_string(),
                    "成本".to_string(),
                ],
                rows: summary
                    .models
                    .iter()
                    .take(200)
                    .map(|model| {
                        vec![
                            crate::text::truncate_chars(&model.model, 64),
                            crate::text::format_count(model.input_tokens),
                            crate::text::format_count(model.output_tokens),
                            crate::text::format_count(model.cache_tokens),
                            crate::text::format_cost(model.cost_usd),
                        ]
                    })
                    .collect(),
            });
        }

        children.push(self.build_tokens_details());

        children.push(text("活动热力图"));
        children.push(ViewNode::Canvas {
            id: TOKENS_HEATMAP.to_string(),
            width: HEATMAP_WIDTH,
            height: HEATMAP_HEIGHT,
            commands: crate::canvas::token_heatmap_commands(
                &summary.days,
                HEATMAP_WIDTH,
                HEATMAP_HEIGHT,
            ),
        });

        boxed(
            TOKENS_BODY,
            Spacing::None,
            vstack_gap(Spacing::Sm, children),
        )
    }
}

impl AgentsView {
    /// 明细表 + 分页控制。
    ///
    /// 表格只放当前页的行（每页 [`TOKEN_PAGE_SIZE`] 条）；总数与页码在下面的
    /// 一行里，翻页按钮到边界时禁用而不是消失 —— 消失会让布局跳一下。
    fn build_tokens_details(&self) -> ViewNode {
        let summary = &self.tokens;
        let page = &summary.page;
        let total_pages = page.total_pages.max(1);
        let current = page.page.max(1);
        let mut children: Vec<ViewNode> = vec![hstack(vec![
            text("用量明细"),
            ViewNode::Spacer,
            muted_text(format!("共 {} 条", page.total_rows)),
        ])];
        if summary.details.is_empty() {
            children.push(empty(
                "没有符合条件的用量",
                "换个筛选条件，或跑一个回合后再看",
            ));
        } else {
            children.push(ViewNode::Table {
                headers: vec![
                    "日期".to_string(),
                    "Agent".to_string(),
                    "模型".to_string(),
                    "输入".to_string(),
                    "输出".to_string(),
                    "缓存".to_string(),
                    "成本".to_string(),
                ],
                rows: summary
                    .details
                    .iter()
                    .map(|row| {
                        vec![
                            row.date_label.clone(),
                            crate::text::truncate_chars(&row.agent, 32),
                            crate::text::truncate_chars(&row.model, 32),
                            crate::text::format_count(row.input_tokens),
                            crate::text::format_count(row.output_tokens),
                            crate::text::format_count(row.cache_tokens),
                            crate::text::format_cost(row.cost_usd),
                        ]
                    })
                    .collect(),
            });
        }
        children.push(hstack_wrap(vec![
            ViewNode::Button {
                id: TOKENS_PREV.to_string(),
                label: "上一页".to_string(),
                style: ButtonStyle::Secondary,
                disabled: current <= 1,
                icon: Some("chevron-left".to_string()),
                tooltip: Some("上一页".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
            muted_text(format!("第 {current} / {total_pages} 页")),
            ViewNode::Button {
                id: TOKENS_NEXT.to_string(),
                label: "下一页".to_string(),
                style: ButtonStyle::Secondary,
                disabled: current >= total_pages,
                icon: Some("chevron-right".to_string()),
                tooltip: Some("下一页".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
            ViewNode::Spacer,
            muted_text(format!("每页 {} 条", page.page_size)),
        ]));
        vstack_gap(Spacing::Sm, children)
    }
}

fn stat_card(label: &str, value: String) -> ViewNode {
    ViewNode::Card {
        title: Some(label.to_string()),
        child: Box::new(ViewNode::Text {
            id: None,
            content: value,
            style: agents_protocol::TextStyle {
                size: agents_protocol::TextSize::Xl,
                weight: agents_protocol::TextWeight::Semibold,
                color: ColorToken::Foreground,
                ..agents_protocol::TextStyle::default()
            },
        }),
    }
}
