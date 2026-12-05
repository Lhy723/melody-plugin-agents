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
    fn counts_and_costs_are_human_readable() {
        assert_eq!(format_count(9_999), "9999");
        assert_eq!(format_count(12_340), "1.2 万");
        assert_eq!(format_cost(0.5), "$0.50");
        assert_eq!(format_cost(f64::NAN), "—");
        assert_eq!(format_percent(0.426), "43%");
        assert_eq!(format_percent(f32::NAN), "—");
    }
}
