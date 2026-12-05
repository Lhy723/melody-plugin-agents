//! Token 用量聚合、成本估算与 Canvas 图表。
//!
//! 输入是扁平的 [`UsageRow`] 列表（daemon 从 `token_usage` 表读出），输出三种聚合
//! （按日 / 按 Agent / 按模型）、KPI 总计，以及两组 `DrawCmd`：
//!
//! - [`TokenAnalytics::trend_canvas`]：按日折线图（最多 90 天）；
//! - [`TokenAnalytics::heatmap_canvas`]：近 26 周日历热力图。
//!
//! 颜色只用宿主 `ColorToken` 语义名；`hit_id` 只用合法字符（`trend-point-<n>`），
//! 且同一张画布内不重复，直接满足 `ViewNode::Canvas` 的校验。
//!
//! 价目表内置 Claude / GPT / Gemini 常见型号（USD / 百万 token），未知型号成本记 0
//! 并在结果里标成「未定价」，绝不猜价格。

use std::collections::BTreeMap;

use agents_protocol::host_api::MAX_CANVAS_COMMANDS;
use agents_protocol::{ColorToken, DrawCmd, Point};
use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Weekday};
use serde::{Deserialize, Serialize};

/// 趋势图最多画多少天（超出的旧数据只参与聚合、不参与绘图）。
pub const MAX_TREND_DAYS: usize = 90;

/// 热力图固定宽度。
pub const HEATMAP_WIDTH: f32 = 640.0;

/// 热力图固定高度。
pub const HEATMAP_HEIGHT: f32 = 180.0;

/// 热力图覆盖的周数。
pub const HEATMAP_WEEKS: usize = 26;

/// 一行 token 用量。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    /// 日期（`YYYY-MM-DD`，按本地时区）。
    pub date: String,
    /// Agent 标识。
    pub agent: String,
    /// 模型标识。
    pub model: String,
    /// 输入 token。
    #[serde(default)]
    pub input: u64,
    /// 输出 token。
    #[serde(default)]
    pub output: u64,
    /// 缓存读 token。
    #[serde(default)]
    pub cache_read: u64,
    /// 缓存写 token。
    #[serde(default)]
    pub cache_write: u64,
}

impl UsageRow {
    /// 构造一行（四类 token 全给）。
    pub fn new(
        date: impl Into<String>,
        agent: impl Into<String>,
        model: impl Into<String>,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> Self {
        Self {
            date: date.into(),
            agent: agent.into(),
            model: model.into(),
            input,
            output,
            cache_read,
            cache_write,
        }
    }

    /// 总 token。
    pub fn total_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
}

/// 单价（USD / 百万 token）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    /// 输入单价。
    pub input_per_mtok: f64,
    /// 输出单价。
    pub output_per_mtok: f64,
    /// 缓存读单价。
    pub cache_read_per_mtok: f64,
    /// 缓存写单价。
    pub cache_write_per_mtok: f64,
}

impl ModelPrice {
    /// 计算一行的成本。
    pub fn cost(&self, input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
        (input as f64 * self.input_per_mtok
            + output as f64 * self.output_per_mtok
            + cache_read as f64 * self.cache_read_per_mtok
            + cache_write as f64 * self.cache_write_per_mtok)
            / 1_000_000.0
    }
}

/// 可覆盖的价目表。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceTable {
    prices: BTreeMap<String, ModelPrice>,
}

impl PriceTable {
    /// 空表（所有模型都算「未定价」，测试用）。
    pub fn empty() -> Self {
        Self {
            prices: BTreeMap::new(),
        }
    }

    /// 内置常见型号。
    pub fn with_builtin() -> Self {
        let mut table = Self::empty();
        let mut add = |model: &str, input: f64, output: f64, cache_read: f64, cache_write: f64| {
            table.prices.insert(
                model.to_string(),
                ModelPrice {
                    input_per_mtok: input,
                    output_per_mtok: output,
                    cache_read_per_mtok: cache_read,
                    cache_write_per_mtok: cache_write,
                },
            );
        };
        add("claude-opus-4-1", 15.0, 75.0, 1.5, 18.75);
        add("claude-sonnet-4-5", 3.0, 15.0, 0.3, 3.75);
        add("claude-haiku-3-5", 0.8, 4.0, 0.08, 1.0);
        add("gpt-5", 1.25, 10.0, 0.125, 1.25);
        add("gpt-4.1", 2.0, 8.0, 0.5, 2.0);
        add("gpt-4o", 2.5, 10.0, 1.25, 2.5);
        add("gemini-2.5-pro", 1.25, 10.0, 0.31, 1.25);
        add("gemini-2.5-flash", 0.3, 2.5, 0.075, 0.3);
        table
    }

    /// 覆盖/新增一个型号。
    pub fn set(&mut self, model: impl Into<String>, price: ModelPrice) {
        self.prices.insert(model.into(), price);
    }

    /// 精确查价。
    pub fn get(&self, model: &str) -> Option<&ModelPrice> {
        self.prices.get(model)
    }

    /// 宽松查价：先精确匹配，再接受「版本后缀」的确定性前缀——
    /// `gpt-4o-2024-11-20` 与 `claude-sonnet-4-5@20250929` 归一到内置条目，
    /// 但 `gpt-4o-mini` 这种**不同型号**不会被误认成 `gpt-4o`。
    pub fn resolve(&self, model: &str) -> Option<&ModelPrice> {
        if let Some(price) = self.prices.get(model) {
            return Some(price);
        }
        self.prices
            .iter()
            .filter(|(key, _)| {
                model
                    .strip_prefix(key.as_str())
                    .map(is_version_suffix)
                    .unwrap_or(false)
            })
            .max_by_key(|(key, _)| key.len())
            .map(|(_, price)| price)
    }

    /// 全部已定价型号。
    pub fn models(&self) -> Vec<&str> {
        self.prices.keys().map(String::as_str).collect()
    }
}

/// 后缀是否只是「版本/日期」标记（`-2024-11-20`、`-v1`、`@20250929`、`:beta`）。
fn is_version_suffix(suffix: &str) -> bool {
    if suffix.is_empty() {
        return false;
    }
    if let Some(rest) = suffix.strip_prefix('@') {
        return !rest.is_empty();
    }
    if let Some(rest) = suffix.strip_prefix(':') {
        return !rest.is_empty();
    }
    if let Some(rest) = suffix.strip_prefix('-') {
        return rest
            .chars()
            .next()
            .map(|ch| ch.is_ascii_digit())
            .unwrap_or(false);
    }
    false
}

impl Default for PriceTable {
    fn default() -> Self {
        Self::with_builtin()
    }
}

/// 一个聚合桶。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// 聚合键（日期 / Agent / 模型）。
    pub key: String,
    /// 输入 token。
    pub input: u64,
    /// 输出 token。
    pub output: u64,
    /// 缓存读。
    pub cache_read: u64,
    /// 缓存写。
    pub cache_write: u64,
    /// 估算成本（USD）。
    pub cost_usd: f64,
    /// 该桶里没有定价的模型。
    pub unpriced_models: Vec<String>,
}

impl UsageBucket {
    fn empty(key: &str) -> Self {
        Self {
            key: key.to_string(),
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: 0.0,
            unpriced_models: Vec::new(),
        }
    }

    /// 总 token。
    pub fn total_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// 缓存命中率：`cache_read / (input + cache_read)`，分母为 0 时返回 0。
    pub fn cache_hit_rate(&self) -> f64 {
        let denominator = self.input.saturating_add(self.cache_read);
        if denominator == 0 {
            0.0
        } else {
            self.cache_read as f64 / denominator as f64
        }
    }

    /// 是否全部未定价。
    pub fn is_unpriced(&self) -> bool {
        !self.unpriced_models.is_empty() && self.cost_usd == 0.0
    }
}

/// KPI 总计。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    /// 行数。
    pub rows: usize,
    /// 输入 token。
    pub input: u64,
    /// 输出 token。
    pub output: u64,
    /// 缓存读。
    pub cache_read: u64,
    /// 缓存写。
    pub cache_write: u64,
    /// 估算成本（USD）。
    pub cost_usd: f64,
    /// 未定价模型。
    pub unpriced_models: Vec<String>,
}

impl UsageTotals {
    /// 总 token。
    pub fn total_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// 缓存命中率。
    pub fn cache_hit_rate(&self) -> f64 {
        let denominator = self.input.saturating_add(self.cache_read);
        if denominator == 0 {
            0.0
        } else {
            self.cache_read as f64 / denominator as f64
        }
    }
}

/// Token 分析器。
#[derive(Debug, Clone)]
pub struct TokenAnalytics {
    rows: Vec<UsageRow>,
    prices: PriceTable,
}

impl TokenAnalytics {
    /// 用显式价目表构造。
    pub fn new(rows: Vec<UsageRow>, prices: PriceTable) -> Self {
        Self { rows, prices }
    }

    /// 用内置价目表构造。
    pub fn with_builtin_prices(rows: Vec<UsageRow>) -> Self {
        Self::new(rows, PriceTable::with_builtin())
    }

    /// 原始行。
    pub fn rows(&self) -> &[UsageRow] {
        &self.rows
    }

    /// 价目表。
    pub fn prices(&self) -> &PriceTable {
        &self.prices
    }

    /// 全部聚合里的未定价模型（去重、排序）。
    pub fn unpriced_models(&self) -> Vec<String> {
        let mut set = BTreeMap::new();
        for row in &self.rows {
            if self.prices.resolve(&row.model).is_none() {
                set.insert(row.model.clone(), ());
            }
        }
        set.into_keys().collect()
    }

    /// KPI 总计。
    pub fn totals(&self) -> UsageTotals {
        let mut totals = UsageTotals {
            rows: self.rows.len(),
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: 0.0,
            unpriced_models: Vec::new(),
        };
        let mut unpriced = BTreeMap::new();
        for row in &self.rows {
            totals.input = totals.input.saturating_add(row.input);
            totals.output = totals.output.saturating_add(row.output);
            totals.cache_read = totals.cache_read.saturating_add(row.cache_read);
            totals.cache_write = totals.cache_write.saturating_add(row.cache_write);
            match self.prices.resolve(&row.model) {
                Some(price) => {
                    totals.cost_usd +=
                        price.cost(row.input, row.output, row.cache_read, row.cache_write);
                }
                None => {
                    unpriced.insert(row.model.clone(), ());
                }
            }
        }
        totals.unpriced_models = unpriced.into_keys().collect();
        totals
    }

    /// 按日聚合（键按 `YYYY-MM-DD` 字典序，就是时间序）。
    pub fn by_day(&self) -> Vec<UsageBucket> {
        self.aggregate(|row| row.date.clone())
    }

    /// 按 Agent 聚合。
    pub fn by_agent(&self) -> Vec<UsageBucket> {
        self.aggregate(|row| row.agent.clone())
    }

    /// 按模型聚合。
    pub fn by_model(&self) -> Vec<UsageBucket> {
        self.aggregate(|row| row.model.clone())
    }

    fn aggregate<F>(&self, key_of: F) -> Vec<UsageBucket>
    where
        F: Fn(&UsageRow) -> String,
    {
        let mut buckets: BTreeMap<String, UsageBucket> = BTreeMap::new();
        for row in &self.rows {
            let key = key_of(row);
            let bucket = buckets
                .entry(key.clone())
                .or_insert_with(|| UsageBucket::empty(&key));
            bucket.input = bucket.input.saturating_add(row.input);
            bucket.output = bucket.output.saturating_add(row.output);
            bucket.cache_read = bucket.cache_read.saturating_add(row.cache_read);
            bucket.cache_write = bucket.cache_write.saturating_add(row.cache_write);
            match self.prices.resolve(&row.model) {
                Some(price) => {
                    bucket.cost_usd +=
                        price.cost(row.input, row.output, row.cache_read, row.cache_write);
                }
                None => {
                    if !bucket.unpriced_models.contains(&row.model) {
                        bucket.unpriced_models.push(row.model.clone());
                    }
                }
            }
        }
        buckets.into_values().collect()
    }

    /// 按日折线图。`width`/`height` 会被夹到宿主允许的范围内。
    pub fn trend_canvas(&self, width: f32, height: f32) -> Vec<DrawCmd> {
        let width = clamp_dimension(width, 160.0);
        let height = clamp_dimension(height, 100.0);
        let buckets = self.by_day();
        let mut commands = Vec::new();
        commands.push(DrawCmd::Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
            fill: Some(ColorToken::Surface),
            stroke: Some(ColorToken::Border),
            corner_radius: 6.0,
            hit_id: None,
        });
        if buckets.is_empty() {
            commands.push(DrawCmd::Text {
                position: Point {
                    x: 16.0,
                    y: height / 2.0,
                },
                text: "暂无 Token 用量数据".to_string(),
                color: ColorToken::Muted,
                size: 13.0,
                hit_id: None,
            });
            return commands;
        }

        let start = buckets.len().saturating_sub(MAX_TREND_DAYS);
        let buckets = &buckets[start..];
        let pad_left = 56.0_f32.min(width * 0.28);
        let pad_right = 16.0;
        let pad_top = 20.0;
        let pad_bottom = 28.0;
        let plot_width = (width - pad_left - pad_right).max(10.0);
        let plot_height = (height - pad_top - pad_bottom).max(10.0);
        let raw_max = buckets
            .iter()
            .map(UsageBucket::total_tokens)
            .max()
            .unwrap_or(0);
        let max_total = raw_max.max(1) as f64;

        for step in 0..=4u32 {
            let ratio = step as f32 / 4.0;
            let y = pad_top + plot_height * ratio;
            commands.push(DrawCmd::Line {
                from: Point { x: pad_left, y },
                to: Point {
                    x: width - pad_right,
                    y,
                },
                color: ColorToken::Border,
                width: 1.0,
                hit_id: None,
            });
            let value = (max_total * (1.0 - ratio as f64)) as u64;
            commands.push(DrawCmd::Text {
                position: Point { x: 6.0, y: y - 4.0 },
                text: compact_tokens(value),
                color: ColorToken::Muted,
                size: 10.0,
                hit_id: None,
            });
        }

        let step_x = if buckets.len() > 1 {
            plot_width / (buckets.len() - 1) as f32
        } else {
            0.0
        };
        let points: Vec<Point> = buckets
            .iter()
            .enumerate()
            .map(|(index, bucket)| {
                let x = pad_left + step_x * index as f32;
                let ratio = bucket.total_tokens() as f32 / max_total as f32;
                let y = pad_top + plot_height - ratio * plot_height;
                Point { x, y }
            })
            .collect();

        for pair in points.windows(2) {
            commands.push(DrawCmd::Line {
                from: pair[0],
                to: pair[1],
                color: ColorToken::Primary,
                width: 2.0,
                hit_id: None,
            });
        }
        for (index, point) in points.iter().enumerate() {
            commands.push(DrawCmd::Circle {
                center: *point,
                radius: 3.0,
                fill: Some(ColorToken::Primary),
                stroke: None,
                hit_id: Some(format!("trend-point-{index}")),
            });
        }

        if let Some(first) = buckets.first() {
            commands.push(DrawCmd::Text {
                position: Point {
                    x: pad_left,
                    y: height - 14.0,
                },
                text: first.key.clone(),
                color: ColorToken::Muted,
                size: 10.0,
                hit_id: None,
            });
        }
        if buckets.len() > 1 {
            if let Some(last) = buckets.last() {
                let anchor = (width - pad_right - 60.0).max(pad_left);
                commands.push(DrawCmd::Text {
                    position: Point {
                        x: anchor,
                        y: height - 14.0,
                    },
                    text: last.key.clone(),
                    color: ColorToken::Muted,
                    size: 10.0,
                    hit_id: None,
                });
            }
        }
        commands.truncate(MAX_CANVAS_COMMANDS);
        commands
    }

    /// 近 26 周日历热力图（7 行 × 26 列，固定 640×180）。
    pub fn heatmap_canvas(&self) -> Vec<DrawCmd> {
        let buckets = self.by_day();
        let mut commands = Vec::new();
        commands.push(DrawCmd::Rect {
            x: 0.0,
            y: 0.0,
            width: HEATMAP_WIDTH,
            height: HEATMAP_HEIGHT,
            fill: Some(ColorToken::Surface),
            stroke: Some(ColorToken::Border),
            corner_radius: 6.0,
            hit_id: None,
        });
        commands.push(DrawCmd::Text {
            position: Point { x: 12.0, y: 16.0 },
            text: format!("近 {HEATMAP_WEEKS} 周活动热力图"),
            color: ColorToken::Foreground,
            size: 12.0,
            hit_id: None,
        });

        let Some(last_date) = buckets
            .iter()
            .filter_map(|bucket| parse_date(&bucket.key))
            .max()
        else {
            commands.push(DrawCmd::Text {
                position: Point {
                    x: 12.0,
                    y: HEATMAP_HEIGHT / 2.0,
                },
                text: "暂无活动记录".to_string(),
                color: ColorToken::Muted,
                size: 12.0,
                hit_id: None,
            });
            return commands;
        };

        // 起点对齐到周一，往前推 HEATMAP_WEEKS 周。
        let weeks = HEATMAP_WEEKS as i64;
        let aligned_start =
            last_date - ChronoDuration::days(last_date.weekday().num_days_from_monday() as i64);
        let start = aligned_start - ChronoDuration::days((weeks - 1) * 7);

        let by_date: BTreeMap<String, u64> = buckets
            .iter()
            .map(|bucket| (bucket.key.clone(), bucket.total_tokens()))
            .collect();
        let max_daily = by_date.values().copied().max().unwrap_or(0).max(1);

        let cell = 14.0_f32;
        let gap = 3.0_f32;
        let origin_x = 44.0_f32;
        let origin_y = 28.0_f32;

        for week in 0..weeks {
            for day in 0..7i64 {
                let date = start + ChronoDuration::days(week * 7 + day);
                if date > last_date {
                    continue;
                }
                let key = date.format("%Y-%m-%d").to_string();
                let tokens = by_date.get(&key).copied().unwrap_or(0);
                let level = heat_level(tokens, max_daily);
                let x = origin_x + week as f32 * (cell + gap);
                let y = origin_y + day as f32 * (cell + gap);
                commands.push(DrawCmd::Rect {
                    x,
                    y,
                    width: cell,
                    height: cell,
                    fill: Some(level),
                    stroke: None,
                    corner_radius: 3.0,
                    hit_id: Some(format!("heat-cell-{week}-{day}")),
                });
            }
        }

        for (label, row) in [("周一", 0usize), ("周三", 2), ("周五", 4)] {
            commands.push(DrawCmd::Text {
                position: Point {
                    x: 6.0,
                    y: origin_y + row as f32 * (cell + gap) + 10.0,
                },
                text: label.to_string(),
                color: ColorToken::Muted,
                size: 10.0,
                hit_id: None,
            });
        }

        commands.truncate(MAX_CANVAS_COMMANDS);
        commands
    }
}

fn clamp_dimension(value: f32, minimum: f32) -> f32 {
    if !value.is_finite() {
        return minimum;
    }
    value.clamp(minimum, agents_protocol::host_api::MAX_CANVAS_DIMENSION)
}

fn parse_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

fn heat_level(tokens: u64, max_daily: u64) -> ColorToken {
    if tokens == 0 {
        return ColorToken::Surface;
    }
    let ratio = tokens as f64 / max_daily as f64;
    if ratio < 0.25 {
        ColorToken::Muted
    } else if ratio < 0.6 {
        ColorToken::Accent
    } else {
        ColorToken::Primary
    }
}

fn compact_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

/// 向下取整到周一（测试与 UI 分组用）。
pub fn week_start(date: NaiveDate) -> NaiveDate {
    date - ChronoDuration::days(date.weekday().num_days_from_monday() as i64)
}

/// 星期几的中文短名。
pub fn weekday_label(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_protocol::ViewNode;

    fn sample_rows() -> Vec<UsageRow> {
        vec![
            UsageRow::new(
                "2026-12-01",
                "claude",
                "claude-sonnet-4-5",
                1_000,
                500,
                2_000,
                100,
            ),
            UsageRow::new("2026-12-01", "codex", "gpt-5", 800, 400, 0, 0),
            UsageRow::new(
                "2026-12-02",
                "claude",
                "claude-sonnet-4-5",
                2_000,
                1_000,
                4_000,
                200,
            ),
            UsageRow::new(
                "2026-12-02",
                "mystery",
                "totally-unknown-model",
                10,
                10,
                0,
                0,
            ),
        ]
    }

    #[test]
    fn aggregate_by_day_and_agent_and_model() -> Result<(), Box<dyn std::error::Error>> {
        let analytics = TokenAnalytics::with_builtin_prices(sample_rows());
        let days = analytics.by_day();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].key, "2026-12-01");
        assert_eq!(
            days[0].total_tokens(),
            1_000 + 500 + 2_000 + 100 + 800 + 400
        );
        assert_eq!(days[1].key, "2026-12-02");

        let agents = analytics.by_agent();
        assert_eq!(agents.len(), 3);
        let claude = agents
            .iter()
            .find(|bucket| bucket.key == "claude")
            .ok_or("缺少 claude 桶")?;
        assert_eq!(claude.input, 3_000);
        assert_eq!(claude.cache_read, 6_000);
        assert!(claude.cache_hit_rate() > 0.6);

        let models = analytics.by_model();
        assert_eq!(models.len(), 3);
        assert!(models
            .iter()
            .find(|bucket| bucket.key == "totally-unknown-model")
            .ok_or("缺少未知模型桶")?
            .is_unpriced());

        let totals = analytics.totals();
        assert_eq!(totals.rows, 4);
        assert_eq!(
            totals.total_tokens(),
            1_000 + 500 + 2_000 + 100 + 800 + 400 + 2_000 + 1_000 + 4_000 + 200 + 10 + 10
        );
        assert!(totals.cost_usd > 0.0);
        assert_eq!(
            totals.unpriced_models,
            vec!["totally-unknown-model".to_string()]
        );
        assert_eq!(
            analytics.unpriced_models(),
            vec!["totally-unknown-model".to_string()]
        );
        Ok(())
    }

    #[test]
    fn cost_uses_per_model_prices_and_prefix_matching() -> Result<(), Box<dyn std::error::Error>> {
        let prices = PriceTable::with_builtin();
        let sonnet = prices.get("claude-sonnet-4-5").ok_or("缺少 sonnet 价目")?;
        let expected = (1_000_000.0 * 3.0 + 0.0 + 0.0 + 0.0) / 1_000_000.0;
        assert!((sonnet.cost(1_000_000, 0, 0, 0) - expected).abs() < 1e-9);

        // 带日期后缀的型号按最长前缀落回内置条目。
        assert_eq!(
            prices
                .resolve("gpt-4o-2024-11-20")
                .map(|price| price.input_per_mtok),
            Some(2.5)
        );
        assert!(
            prices.resolve("gpt-4o-mini").is_none(),
            "不能误把 mini 当成 4o"
        );

        let analytics = TokenAnalytics::new(
            vec![UsageRow::new(
                "2026-12-01",
                "a",
                "gpt-4o-2024-11-20",
                1_000_000,
                0,
                0,
                0,
            )],
            prices,
        );
        let totals = analytics.totals();
        assert!((totals.cost_usd - 2.5).abs() < 1e-9);
        assert!(totals.unpriced_models.is_empty());
        Ok(())
    }

    #[test]
    fn unknown_model_is_zero_cost_and_marked() -> Result<(), Box<dyn std::error::Error>> {
        let analytics = TokenAnalytics::new(
            vec![UsageRow::new(
                "2026-12-01",
                "a",
                "no-such-model",
                1_000_000,
                1_000_000,
                0,
                0,
            )],
            PriceTable::with_builtin(),
        );
        let totals = analytics.totals();
        assert_eq!(totals.cost_usd, 0.0);
        assert_eq!(totals.unpriced_models, vec!["no-such-model".to_string()]);
        let model = analytics.by_model();
        assert!(model[0].is_unpriced());
        Ok(())
    }

    #[test]
    fn trend_canvas_is_valid_and_within_budget() -> Result<(), Box<dyn std::error::Error>> {
        // 120 天：绘图只取最近 90 天，但聚合仍是全量。
        let mut rows = Vec::new();
        for day in 0..120u32 {
            let date = NaiveDate::from_ymd_opt(2026, 8, 1).ok_or("日期非法")?
                + ChronoDuration::days(day as i64);
            rows.push(UsageRow::new(
                date.format("%Y-%m-%d").to_string(),
                "claude",
                "claude-sonnet-4-5",
                1_000 + day as u64 * 10,
                500,
                100,
                10,
            ));
        }
        let analytics = TokenAnalytics::with_builtin_prices(rows);
        assert_eq!(analytics.by_day().len(), 120);

        let commands = analytics.trend_canvas(880.0, 240.0);
        assert!(commands.len() <= MAX_CANVAS_COMMANDS);
        assert!(commands.len() >= 90, "至少要有 90 个数据点");
        let node = ViewNode::Canvas {
            id: "token-trend-1".to_string(),
            width: 880.0,
            height: 240.0,
            commands,
        };
        node.validate()?;
        Ok(())
    }

    #[test]
    fn empty_trend_canvas_still_renders_a_hint() -> Result<(), Box<dyn std::error::Error>> {
        let analytics = TokenAnalytics::with_builtin_prices(Vec::new());
        let commands = analytics.trend_canvas(320.0, 120.0);
        assert_eq!(commands.len(), 2, "背景 + 空态提示");
        let node = ViewNode::Canvas {
            id: "token-trend-empty".to_string(),
            width: 320.0,
            height: 120.0,
            commands,
        };
        node.validate()?;
        Ok(())
    }

    #[test]
    fn heatmap_canvas_is_valid_and_within_budget() -> Result<(), Box<dyn std::error::Error>> {
        let analytics = TokenAnalytics::with_builtin_prices(sample_rows());
        let commands = analytics.heatmap_canvas();
        assert!(commands.len() <= MAX_CANVAS_COMMANDS);
        assert!(commands.len() > 20, "必须有网格单元");
        let node = ViewNode::Canvas {
            id: "token-heatmap-1".to_string(),
            width: HEATMAP_WIDTH,
            height: HEATMAP_HEIGHT,
            commands,
        };
        node.validate()?;
        Ok(())
    }

    #[test]
    fn heatmap_handles_empty_data() -> Result<(), Box<dyn std::error::Error>> {
        let analytics = TokenAnalytics::with_builtin_prices(Vec::new());
        let commands = analytics.heatmap_canvas();
        assert_eq!(commands.len(), 3, "背景 + 标题 + 空态提示");
        let node = ViewNode::Canvas {
            id: "token-heatmap-empty".to_string(),
            width: HEATMAP_WIDTH,
            height: HEATMAP_HEIGHT,
            commands,
        };
        node.validate()?;
        Ok(())
    }

    #[test]
    fn week_helpers_are_consistent() -> Result<(), Box<dyn std::error::Error>> {
        let date = NaiveDate::from_ymd_opt(2026, 12, 5).ok_or("日期非法")?; // 周六
        assert_eq!(
            week_start(date),
            NaiveDate::from_ymd_opt(2026, 11, 30).ok_or("日期非法")?
        );
        assert_eq!(weekday_label(date.weekday()), "周六");
        Ok(())
    }
}
