//! Token 用量与成本分析。
//!
//! 两张真实绘制的 `Canvas`：一张按天的趋势柱状图、一张 7×24 的活动热力图，
//! 指令全部由 [`crate::canvas`] 从 `TokenSummaryVm` 算出来（不是 daemon 塞进来
//! 的死图，也不是占位符）。下面的表格给「按模型」的明细。

use agents_protocol::{ColorToken, Spacing, ViewNode};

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
        vstack(vec![
            hstack(vec![
                text("Token 用量与成本"),
                ViewNode::Spacer,
                muted_text("数据由 daemon 聚合，界面只负责画图"),
            ]),
            self.build_tokens_body(),
        ])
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
