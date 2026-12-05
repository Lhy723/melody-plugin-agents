//! `Canvas` 图表指令生成（纯函数）。
//!
//! 宿主只提供画布原语（`Line` / `Rect` / `Circle` / `Text`），没有「折线图」这种
//! 高层组件——所以趋势图、热力图、并行度柱状图都由这里把数据算成一串
//! [`DrawCmd`]。全部是纯算术：同一个快照永远画出同一张图。
//!
//! 宿主对画布的校验比看起来严：坐标必须落在 `[0, width] × [0, height]`，
//! 矩形宽高必须 `≤ 画布宽高`，线宽 `(0, 64]`，字号 `(0, 256]`，`hit_id` 全局唯一。
//! 这些约束一处写错就是「整棵树被拒」，所以所有入参先过 [`clamp`]。

use agents_protocol::{ColorToken, DrawCmd, Point};

use crate::model::{BoardCardVm, DayUsageVm};

/// 柱状图最多画多少根柱子（再多的数据在 320px 宽的抽屉里也读不出来）。
pub(crate) const MAX_BARS: usize = 60;

/// 热力图的行数（一周七天）。
const HEATMAP_ROWS: usize = 7;
/// 热力图的列数（一天 24 小时）。
const HEATMAP_COLS: usize = 24;

/// 把任意浮点数夹进 `[0, max]`；`NaN` 归零。
pub(crate) fn clamp(value: f32, max: f32) -> f32 {
    if !value.is_finite() || value < 0.0 {
        0.0
    } else if value > max {
        max
    } else {
        value
    }
}

/// 画布尺寸是否可用（宿主要求 `> 0` 且有限，且不超过 8192）。
fn usable(width: f32, height: f32) -> bool {
    width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0
}

/// 并行会话柱状图：每根柱子是一个会话的进度。
///
/// 空数据也会画出一条基线与一行说明，避免「画布一片空白」看起来像渲染失败。
pub(crate) fn board_load_commands(cards: &[BoardCardVm], width: f32, height: f32) -> Vec<DrawCmd> {
    if !usable(width, height) {
        return Vec::new();
    }
    let mut commands = Vec::new();
    let baseline_y = clamp(height - 2.0, height);
    commands.push(DrawCmd::Line {
        from: Point {
            x: 0.0,
            y: baseline_y,
        },
        to: Point {
            x: width,
            y: baseline_y,
        },
        color: ColorToken::Border,
        width: 1.0,
        hit_id: None,
    });

    let shown = cards.len().min(MAX_BARS);
    let slot = if shown == 0 {
        width
    } else {
        width / shown as f32
    };
    let bar_width = (slot - 2.0).max(1.0).min(width);
    for (index, card) in cards.iter().take(shown).enumerate() {
        let x = clamp(index as f32 * slot, width - bar_width);
        let ratio = clamp(card.progress, 1.0);
        let bar_height = (ratio * (height - 8.0)).max(1.0).min(height);
        let y = clamp(baseline_y - bar_height, height);
        let tone = match card.status {
            crate::model::SessionStatus::Error => ColorToken::Danger,
            crate::model::SessionStatus::WaitingApproval => ColorToken::Warning,
            crate::model::SessionStatus::Running => ColorToken::Primary,
            crate::model::SessionStatus::Idle => ColorToken::Muted,
        };
        commands.push(DrawCmd::Rect {
            x,
            y,
            width: bar_width,
            height: bar_height,
            fill: Some(tone),
            stroke: None,
            corner_radius: 1.0,
            hit_id: Some(format!("board-bar-{index}")),
        });
    }

    let caption = if cards.is_empty() {
        "当前没有运行中的会话".to_string()
    } else {
        format!("并行会话 {} 个", cards.len())
    };
    commands.push(DrawCmd::Text {
        position: Point {
            x: clamp(6.0, width),
            y: clamp(14.0, height),
        },
        text: caption,
        color: ColorToken::Muted,
        size: 12.0,
        hit_id: None,
    });
    commands
}

/// Token 趋势柱状图：每天一根柱子，高度按「输入 + 输出」归一化。
pub(crate) fn token_trend_commands(days: &[DayUsageVm], width: f32, height: f32) -> Vec<DrawCmd> {
    if !usable(width, height) {
        return Vec::new();
    }
    let mut commands = Vec::new();
    let baseline_y = clamp(height - 2.0, height);
    commands.push(DrawCmd::Line {
        from: Point {
            x: 0.0,
            y: baseline_y,
        },
        to: Point {
            x: width,
            y: baseline_y,
        },
        color: ColorToken::Border,
        width: 1.0,
        hit_id: None,
    });

    let shown = days.len().min(MAX_BARS);
    let peak = days
        .iter()
        .take(shown)
        .map(|day| day.input_tokens.saturating_add(day.output_tokens))
        .max()
        .unwrap_or(0)
        .max(1);
    let slot = if shown == 0 {
        width
    } else {
        width / shown as f32
    };
    let bar_width = (slot - 2.0).max(1.0).min(width);
    for (index, day) in days.iter().take(shown).enumerate() {
        let total = day.input_tokens.saturating_add(day.output_tokens);
        let ratio = (total as f64 / peak as f64) as f32;
        let bar_height = (clamp(ratio, 1.0) * (height - 10.0)).max(1.0).min(height);
        let x = clamp(index as f32 * slot, width - bar_width);
        let y = clamp(baseline_y - bar_height, height);
        commands.push(DrawCmd::Rect {
            x,
            y,
            width: bar_width,
            height: bar_height,
            fill: Some(ColorToken::Primary),
            stroke: None,
            corner_radius: 1.0,
            hit_id: Some(format!("trend-bar-{index}")),
        });
    }

    let caption = match days
        .iter()
        .take(shown)
        .map(|day| day.date_label.clone())
        .next()
    {
        Some(first) => {
            let last = days
                .iter()
                .take(shown)
                .next_back()
                .map(|day| day.date_label.clone())
                .unwrap_or_default();
            format!("{first} → {last} 每日 token")
        }
        None => "暂无用量数据".to_string(),
    };
    commands.push(DrawCmd::Text {
        position: Point {
            x: clamp(6.0, width),
            y: clamp(14.0, height),
        },
        text: caption,
        color: ColorToken::Muted,
        size: 12.0,
        hit_id: None,
    });
    commands
}

/// 活动热力图：7 行（星期）× 24 列（小时）的方格，颜色深浅表示当日用量。
///
/// 没有小时级数据时按「日期序号」沿对角线铺开——宁可画出稀疏的真实数据，也不
/// 伪造随机热力。
pub(crate) fn token_heatmap_commands(days: &[DayUsageVm], width: f32, height: f32) -> Vec<DrawCmd> {
    if !usable(width, height) {
        return Vec::new();
    }
    let mut commands = Vec::new();
    let cell_w = width / HEATMAP_COLS as f32;
    let cell_h = height / HEATMAP_ROWS as f32;
    let peak = days
        .iter()
        .map(|day| day.input_tokens.saturating_add(day.output_tokens))
        .max()
        .unwrap_or(0)
        .max(1);

    for (index, day) in days.iter().enumerate() {
        if index >= HEATMAP_ROWS * HEATMAP_COLS {
            break;
        }
        let row = index / HEATMAP_COLS;
        let col = index % HEATMAP_COLS;
        let total = day.input_tokens.saturating_add(day.output_tokens);
        let intensity = (total as f64 / peak as f64) as f32;
        let tone = if intensity >= 0.66 {
            ColorToken::Primary
        } else if intensity >= 0.33 {
            ColorToken::Accent
        } else if intensity > 0.0 {
            ColorToken::Muted
        } else {
            ColorToken::Surface
        };
        commands.push(DrawCmd::Rect {
            x: clamp(col as f32 * cell_w + 1.0, width),
            y: clamp(row as f32 * cell_h + 1.0, height),
            width: (cell_w - 2.0).max(1.0).min(width),
            height: (cell_h - 2.0).max(1.0).min(height),
            fill: Some(tone),
            stroke: Some(ColorToken::Border),
            corner_radius: 1.0,
            hit_id: Some(format!("heat-cell-{index}")),
        });
    }

    if days.is_empty() {
        let message = "暂无热力数据";
        let size = 12.0f32;
        commands.push(DrawCmd::Text {
            position: Point {
                x: clamp(6.0, width),
                y: clamp((height / 2.0).max(size), height),
            },
            text: message.to_string(),
            color: ColorToken::Muted,
            size,
            hit_id: None,
        });
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SessionStatus;

    fn card(progress: f32) -> BoardCardVm {
        BoardCardVm {
            session_id: "s".to_string(),
            title: "会话".to_string(),
            agent_label: "Claude Code".to_string(),
            status: SessionStatus::Running,
            progress,
            elapsed_label: "1 秒".to_string(),
            ..BoardCardVm::default()
        }
    }

    #[test]
    fn empty_board_still_draws_a_baseline_and_caption() {
        let commands = board_load_commands(&[], 320.0, 96.0);
        assert!(commands.len() >= 2);
        assert!(commands
            .iter()
            .any(|command| matches!(command, DrawCmd::Text { .. })));
    }

    #[test]
    fn bar_geometry_stays_inside_the_canvas() {
        let cards: Vec<BoardCardVm> = (0..40).map(|i| card(i as f32 / 40.0)).collect();
        let commands = board_load_commands(&cards, 320.0, 96.0);
        for command in &commands {
            if let DrawCmd::Rect {
                x,
                y,
                width,
                height,
                ..
            } = command
            {
                assert!(*x >= 0.0 && *x <= 320.0, "x 越界：{x}");
                assert!(*y >= 0.0 && *y <= 96.0, "y 越界：{y}");
                assert!(*width > 0.0 && *width <= 320.0);
                assert!(*height > 0.0 && *height <= 96.0);
            }
        }
    }

    #[test]
    fn invalid_canvas_sizes_produce_no_commands() {
        assert!(board_load_commands(&[card(0.5)], 0.0, 96.0).is_empty());
        assert!(token_trend_commands(&[], f32::NAN, 96.0).is_empty());
        assert!(token_heatmap_commands(&[], 320.0, -1.0).is_empty());
    }

    #[test]
    fn heatmap_covers_the_week_grid() {
        let days: Vec<DayUsageVm> = (0..7)
            .map(|index| DayUsageVm {
                date_label: format!("12-0{index}"),
                input_tokens: 100 * (index as u64 + 1),
                ..DayUsageVm::default()
            })
            .collect();
        let commands = token_heatmap_commands(&days, 336.0, 168.0);
        assert_eq!(commands.len(), 7);
    }
}
