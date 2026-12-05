//! 与 SQLite 无关的纯函数工具：时间戳、id、分页参数、日期桶换算。
//!
//! 全部是纯函数，单元测试不需要数据库，也不引入 `chrono` / `time` 这类额外依赖：
//! 本层只需要「毫秒时间戳 ↔ `YYYY-MM-DD` 日期桶」这一件事，用 Howard Hinnant 的
//! civil-from-days / days-from-civil 算法足够，且行为与 UTC 严格一致。

use crate::error::DbError;

/// 一天的毫秒数（UTC）。
pub const DAY_MS: i64 = 86_400_000;

/// 单次分页查询允许的最大条数。
///
/// 存在的意义是挡住 `limit = -1` 这类「一次拉全表」的调用：列表查询必须分页，
/// 全表加载在会话数上万时会把 sidecar 的内存打爆。
pub const MAX_PAGE_LIMIT: i64 = 500;

/// 当前 UTC 毫秒时间戳。
///
/// 系统时钟早于 1970（或 `duration_since` 溢出）时返回 0 而不是 panic：
/// 存储层不接受因时钟问题把整个进程拖垮。
pub fn now_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// 新的实体 id（uuid v4 小写带连字符）。
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 校验分页参数，返回 `(offset, limit)`。
///
/// `limit == 0` 与负数一律报错而不是静默返回空列表：调用方把 0 传进来通常意味着
/// 「页面大小没算出来」，静默返回空会被误读成「没有数据」。
pub fn checked_paging(offset: i64, limit: i64) -> Result<(i64, i64), DbError> {
    if offset < 0 || limit <= 0 || limit > MAX_PAGE_LIMIT {
        return Err(DbError::InvalidPaging {
            offset,
            limit,
            max: MAX_PAGE_LIMIT,
        });
    }
    Ok((offset, limit))
}

/// 把毫秒时间戳向下取整到 UTC 当天 00:00 的毫秒值。
pub fn day_start_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS) * DAY_MS
}

/// 把毫秒时间戳格式化成 UTC 日期 `YYYY-MM-DD`（用作 `token_usage.date` 的聚合键）。
pub fn date_key(ms: i64) -> String {
    let (year, month, day) = civil_from_days(ms.div_euclid(DAY_MS));
    format!("{year:04}-{month:02}-{day:02}")
}

/// 把 `YYYY-MM-DD` 解析成 UTC 当天 00:00 的毫秒时间戳。
pub fn date_key_to_day_start(key: &str) -> Result<i64, DbError> {
    let invalid = || DbError::InvalidDate {
        value: key.to_string(),
    };
    let mut parts = key.split('-');
    let year: i64 = parts
        .next()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    let month: u32 = parts
        .next()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    let day: u32 = parts
        .next()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(invalid());
    }
    Ok(days_from_civil(year, month, day) * DAY_MS)
}

/// 自 1970-01-01 起的天数 → `(年, 月, 日)`（UT）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // 把纪元移到 0000-03-01，让闰年落在 400 年周期的末尾，消掉分支。
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]，3 月为 0
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// `(年, 月, 日)`（UT）→ 自 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400; // [0, 399]
    let month_prime = if month > 2 { month - 3 } else { month + 9 } as i64; // [0, 11]
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1; // [0, 365]
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_key_matches_known_epochs() -> Result<(), DbError> {
        assert_eq!(date_key(0), "1970-01-01");
        assert_eq!(date_key(DAY_MS), "1970-01-02");
        // 2000-02-29 是闰日：这一天出错就说明闰年分支写错了。
        assert_eq!(date_key(11_016 * DAY_MS), "2000-02-29");
        assert_eq!(date_key(20_792 * DAY_MS), "2026-12-05");
        Ok(())
    }

    #[test]
    fn date_key_roundtrips_through_day_start() -> Result<(), DbError> {
        for key in ["1970-01-01", "2000-02-29", "2024-03-01", "2026-12-05"] {
            let ms = date_key_to_day_start(key)?;
            assert_eq!(ms % DAY_MS, 0, "{key} 必须落在当天 00:00");
            assert_eq!(date_key(ms), key);
            assert_eq!(day_start_ms(ms + 12_345), ms);
        }
        Ok(())
    }

    #[test]
    fn date_key_rejects_broken_dates() {
        for bad in [
            "",
            "2026-12",
            "2026-13-01",
            "2026-12-32",
            "2026-12-05-x",
            "abc",
        ] {
            assert!(
                matches!(date_key_to_day_start(bad), Err(DbError::InvalidDate { .. })),
                "{bad} 应当被判非法"
            );
        }
    }

    #[test]
    fn checked_paging_rejects_full_table_scans() {
        assert!(checked_paging(0, 1).is_ok());
        assert!(checked_paging(0, MAX_PAGE_LIMIT).is_ok());
        for (offset, limit) in [(-1, 10), (0, 0), (0, -5), (0, MAX_PAGE_LIMIT + 1)] {
            assert!(
                checked_paging(offset, limit).is_err(),
                "{offset}/{limit} 应当被拒绝"
            );
        }
    }

    #[test]
    fn ids_are_unique_and_36_bytes() {
        let a = new_id();
        let b = new_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
    }
}
