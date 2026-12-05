//! 文本裁剪与数字格式化。
//!
//! 这里的每个函数都是纯函数：不读环境、不取时间、不碰文件系统。三项能力对应
//! 宿主的三条硬上限：
//!
//! - [`truncate_bytes`]：`Widget.props` 序列化后 ≤ 64 KiB（宿主在
//!   `ViewNode::validate` 里按字节算），中文一个字 3 字节，按字符数截断会超；
//! - [`truncate_chars`]：`Text` / `Input` / `Textarea` 的值按**字符数**计
//!   （`MAX_TEXT_LEN = 16 * 1024` 字符）；
//! - [`format_count`] / [`format_cost`]：把 token 数与成本写成中文短标签，
//!   避免 `1.234567e6` 这种在狭窄侧栏里必然溢出的输出。

/// 追加在截断文本末尾的中文提示。
pub(crate) const TRUNCATION_NOTICE: &str = "\n\n…（内容过长，已截断）";

/// 差异文本截断后的中文提示（带明确字节数，方便用户判断还剩多少没看到）。
pub(crate) const DIFF_TRUNCATION_NOTICE: &str = "\n\n…（差异过长，仅显示前 60 KiB）";

/// 按**字节**截断，并按需追加提示；始终落在 UTF-8 字符边界上。
pub(crate) fn truncate_bytes(text: &str, limit: usize, notice: &str) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + notice.len());
    out.push_str(&text[..end]);
    out.push_str(notice);
    out
}

/// 按**字符数**截断，超出时追加单行省略号（不换行，避免撑高输入框）。
pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// token 数的中文短标签：超过一万走「万」，否则原样。
pub(crate) fn format_count(value: u64) -> String {
    if value >= 10_000 {
        let wan = value as f64 / 10_000.0;
        format!("{wan:.1} 万")
    } else {
        format!("{value}")
    }
}

/// 美元成本，保留两位小数。
pub(crate) fn format_cost(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    format!("${value:.2}")
}

/// 把 Unix 秒格式化成 `YYYY-MM-DD HH:MM`（UTC）。
///
/// 纯整数运算：**不读系统时钟**，也不猜时区。daemon 送来的是 Unix 秒，展示层
/// 只把它翻成可读的绝对时刻，并显式标注 UTC —— 把 UTC 当本地时间渲染，会让
/// 「下次运行」在用户眼里永远差几个小时。
pub(crate) fn format_unix_minute(seconds: i64) -> String {
    const SECONDS_PER_DAY: i64 = 86_400;
    let days = seconds.div_euclid(SECONDS_PER_DAY);
    let rest = seconds.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = rest / 3_600;
    let minute = (rest % 3_600) / 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}（UTC）")
}

/// 「自 1970-01-01 起的天数」→ 公历年月日（Howard Hinnant 的 `civil_from_days`）。
///
/// 只用整数除法与取余，没有闰年表也没有查表数组；对负数（1970 年之前）同样成立。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// 把 Unix 毫秒格式化成 `YYYY-MM-DD HH:MM:SS（UTC）`。
pub(crate) fn format_unix_millis(milliseconds: i64) -> String {
    const SECONDS_PER_DAY: i64 = 86_400;
    let seconds = milliseconds.div_euclid(1_000);
    let days = seconds.div_euclid(SECONDS_PER_DAY);
    let rest = seconds.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = rest / 3_600;
    let minute = (rest % 3_600) / 60;
    let second = rest % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}（UTC）")
}

/// 字节数写成人类可读的短标签（B / KiB / MiB）。
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        return format!("{bytes} B");
    }
    if value < KIB * KIB {
        return format!("{:.1} KiB", value / KIB);
    }
    format!("{:.1} MiB", value / (KIB * KIB))
}

/// 百分比（0..=100 的入参按四舍五入取整），用于卡片上的进度文案。
pub(crate) fn format_percent(ratio: f32) -> String {
    if !ratio.is_finite() {
        return "—".to_string();
    }
    let clamped = ratio.clamp(0.0, 1.0);
    let percent = (clamped * 100.0).round();
    format!("{percent:.0}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_truncation_keeps_utf8_boundaries() {
        // 中文每字 3 字节，限 7 字节时只能留下 2 个字（6 字节）。
        let text = "一二三四";
        let out = truncate_bytes(text, 7, "…");
        assert!(out.starts_with("一二"));
        assert!(out.ends_with('…'));
        // 结果本身必须是合法 UTF-8（String 保证），且不 panic。
        assert_eq!(out, "一二…");
    }

    #[test]
    fn byte_truncation_is_a_noop_below_the_limit() {
        assert_eq!(truncate_bytes("短文", 64, "…"), "短文");
    }

    #[test]
    fn char_truncation_counts_characters_not_bytes() {
        let text = "一二三四五";
        assert_eq!(truncate_chars(text, 3), "一二…");
        assert_eq!(truncate_chars("abc", 3), "abc");
    }

    #[test]
    fn unix_seconds_become_a_readable_utc_stamp() {
        assert_eq!(format_unix_minute(0), "1970-01-01 00:00（UTC）");
        // 2025-12-05 09:20 UTC（与 `date -u -r 1764926400` 对齐）。
        assert_eq!(format_unix_minute(1_764_926_400), "2025-12-05 09:20（UTC）");
        // 跨年：2030-01-01 00:00 UTC。
        assert_eq!(format_unix_minute(1_893_456_000), "2030-01-01 00:00（UTC）");
        // 闰日：2024-02-29 12:00 UTC。
        assert_eq!(format_unix_minute(1_709_208_000), "2024-02-29 12:00（UTC）");
        // 1970 年之前也要落在合法日期上，而不是回落成 1970。
        assert_eq!(format_unix_minute(-1), "1969-12-31 23:59（UTC）");
    }

    #[test]
    fn counts_and_costs_are_human_readable() {
        assert_eq!(format_count(9_999), "9999");
        assert_eq!(format_count(12_340), "1.2 万");
        assert_eq!(format_cost(0.5), "$0.50");
        assert_eq!(format_cost(f64::NAN), "—");
        assert_eq!(format_percent(0.426), "43%");
        assert_eq!(format_percent(f32::NAN), "—");
    }
}
