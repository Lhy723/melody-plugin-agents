//! 5 段 Cron 调度（Automations）。
//!
//! 用户只写标准 5 段表达式（`分 时 日 月 周`）；内部给 `cron` crate 补一个
//! 「秒 = 0」的前缀，避免把 6 段/7 段语法泄漏到 UI。
//!
//! 调度语义刻意做成**只看当前分钟窗口**（`[now-60s, now]`）：
//! - daemon 离线期间错过的计划直接跳过（docs/07 §3.11），不补跑；
//! - 同一分钟内重复调用 [`CronScheduler::due`] 不会重复触发，因为调用方在运行后
//!   会 [`CronScheduler::mark_run`]，`last_run_ms` 把窗口左界推到上次运行之后；
//! - 时区按构造时的本地偏移解释（`FixedOffset`）。跨 DST 需要重建调度器——这一点
//!   写在类型注释里，而不是假装支持。

use std::collections::BTreeMap;
use std::str::FromStr;

use chrono::{DateTime, FixedOffset, Local, TimeZone};
use cron::Schedule;
use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};

/// 调度窗口长度：60 秒。`due()` 只在这个窗口内寻找触发点。
pub const DUE_WINDOW_MS: i64 = 60_000;

/// 一条自动化任务的定义（对应 `automations` 表）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationSpec {
    /// 自动化 id。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 5 段 Cron 表达式。
    pub cron_expr: String,
    /// 是否启用。
    pub enabled: bool,
    /// 上次运行时间（毫秒时间戳）。
    pub last_run_ms: Option<i64>,
}

impl AutomationSpec {
    /// 新建一条启用的自动化。
    pub fn new(id: impl Into<String>, cron_expr: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            cron_expr: cron_expr.into(),
            enabled: true,
            last_run_ms: None,
        }
    }

    /// 设置展示名。
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// 设置启用状态。
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

struct Entry {
    spec: AutomationSpec,
    schedule: Schedule,
}

/// Cron 调度器。
///
/// 内部按 id 排序存放（`BTreeMap`），因此 [`CronScheduler::due`] 的输出顺序稳定，
/// 便于 daemon 写运行历史时做幂等。
pub struct CronScheduler {
    zone: FixedOffset,
    entries: BTreeMap<String, Entry>,
}

impl CronScheduler {
    /// 使用本机当前偏移构造。
    pub fn new() -> Self {
        Self {
            zone: *Local::now().offset(),
            entries: BTreeMap::new(),
        }
    }

    /// 使用指定固定偏移构造（测试与「按某个时区解释」的场景）。
    pub fn with_offset(zone: FixedOffset) -> Self {
        Self {
            zone,
            entries: BTreeMap::new(),
        }
    }

    /// 当前解释时区。
    pub fn zone(&self) -> FixedOffset {
        self.zone
    }

    /// 校验并解析一个 5 段表达式。
    pub fn parse(expr: &str) -> RuntimeResult<Schedule> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(RuntimeError::Cron(format!(
                "Cron 表达式必须是 5 段（分 时 日 月 周），`{expr}` 实际是 {} 段",
                fields.len()
            )));
        }
        let normalized = format!("0 {}", fields.join(" "));
        Schedule::from_str(&normalized)
            .map_err(|error| RuntimeError::Cron(format!("Cron 表达式非法 `{expr}`：{error}")))
    }

    /// 新增或替换一条自动化。id 为空、表达式非法都会被拒绝。
    pub fn upsert(&mut self, spec: AutomationSpec) -> RuntimeResult<()> {
        if spec.id.trim().is_empty() {
            return Err(RuntimeError::Cron("自动化 id 不能为空".to_string()));
        }
        let schedule = Self::parse(&spec.cron_expr)?;
        self.entries
            .insert(spec.id.clone(), Entry { spec, schedule });
        Ok(())
    }

    /// 删除一条自动化。
    pub fn remove(&mut self, id: &str) -> bool {
        self.entries.remove(id).is_some()
    }

    /// 启用/停用。
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> RuntimeResult<bool> {
        let Some(entry) = self.entries.get_mut(id) else {
            return Ok(false);
        };
        entry.spec.enabled = enabled;
        Ok(true)
    }

    /// 记录一次运行（daemon 在真正触发后调用，用于去重）。
    pub fn mark_run(&mut self, id: &str, now_ms: i64) -> bool {
        let Some(entry) = self.entries.get_mut(id) else {
            return false;
        };
        entry.spec.last_run_ms = Some(now_ms);
        true
    }

    /// 列出全部自动化（按 id 排序）。
    pub fn list(&self) -> Vec<&AutomationSpec> {
        self.entries.values().map(|entry| &entry.spec).collect()
    }

    /// 取一条自动化。
    pub fn get(&self, id: &str) -> Option<&AutomationSpec> {
        self.entries.get(id).map(|entry| &entry.spec)
    }

    /// 返回到期的自动化 id（已过滤停用项与本次窗口内已运行的项）。
    pub fn due(&self, now_ms: i64) -> Vec<String> {
        let mut due = Vec::new();
        for entry in self.entries.values() {
            if !entry.spec.enabled {
                continue;
            }
            let window_start = now_ms.saturating_sub(DUE_WINDOW_MS);
            let lower = match entry.spec.last_run_ms {
                Some(last) if last >= window_start => last.saturating_add(1),
                _ => window_start,
            };
            let Some(start) = self.to_local(lower) else {
                continue;
            };
            let Some(next) = entry.schedule.after(&start).next() else {
                continue;
            };
            if next.timestamp_millis() <= now_ms {
                due.push(entry.spec.id.clone());
            }
        }
        due
    }

    /// 下一次运行时间（严格晚于 `now_ms`，停用项返回 `None`）。
    pub fn next_run_after(&self, id: &str, now_ms: i64) -> Option<i64> {
        let entry = self.entries.get(id)?;
        if !entry.spec.enabled {
            return None;
        }
        let start = self.to_local(now_ms)?;
        entry
            .schedule
            .after(&start)
            .next()
            .map(|next| next.timestamp_millis())
    }

    fn to_local(&self, ms: i64) -> Option<DateTime<FixedOffset>> {
        let utc = DateTime::from_timestamp_millis(ms)?;
        Some(utc.with_timezone(&self.zone))
    }

    /// 把毫秒时间戳转成「本地墙上时间」文本（日志用）。
    pub fn describe(&self, ms: i64) -> String {
        match self.to_local(ms) {
            Some(local) => local.format("%Y-%m-%d %H:%M:%S %:z").to_string(),
            None => format!("{ms}（非法时间戳）"),
        }
    }
}

impl Default for CronScheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// 便捷构造：把 `chrono` 的本地时间打包成毫秒时间戳。
pub fn local_ms(zone: FixedOffset, naive: chrono::NaiveDateTime) -> Option<i64> {
    zone.from_local_datetime(&naive)
        .single()
        .map(|value| value.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn zone() -> Result<FixedOffset, Box<dyn std::error::Error>> {
        FixedOffset::east_opt(8 * 3600).ok_or_else(|| "时区偏移非法".into())
    }

    fn at(
        zone: FixedOffset,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        let date = NaiveDate::from_ymd_opt(2026, month, day).ok_or("日期非法")?;
        let naive = date.and_hms_opt(hour, minute, second).ok_or("时间非法")?;
        local_ms(zone, naive).ok_or_else(|| "本地时间落入 DST 空档".into())
    }

    #[test]
    fn five_field_expression_fires_across_minutes() -> Result<(), Box<dyn std::error::Error>> {
        let zone = zone()?;
        let mut scheduler = CronScheduler::with_offset(zone);
        scheduler.upsert(AutomationSpec::new("nightly", "*/5 * * * *"))?;

        assert!(scheduler.due(at(zone, 12, 1, 12, 4, 0)?).is_empty());
        let first = at(zone, 12, 1, 12, 5, 0)?;
        assert_eq!(scheduler.due(first), vec!["nightly".to_string()]);
        assert!(scheduler.mark_run("nightly", first));

        // 同一分钟内再问：已被 last_run 去重。
        assert!(scheduler.due(at(zone, 12, 1, 12, 5, 30)?).is_empty());
        // 下一个 5 分钟点。
        assert_eq!(
            scheduler.due(at(zone, 12, 1, 12, 10, 0)?),
            vec!["nightly".to_string()]
        );
        Ok(())
    }

    #[test]
    fn hourly_expression_crosses_hour_boundary() -> Result<(), Box<dyn std::error::Error>> {
        let zone = zone()?;
        let mut scheduler = CronScheduler::with_offset(zone);
        scheduler.upsert(AutomationSpec::new("hourly", "0 * * * *"))?;

        assert!(scheduler.due(at(zone, 12, 1, 12, 59, 30)?).is_empty());
        let top = at(zone, 12, 1, 13, 0, 0)?;
        assert_eq!(scheduler.due(top), vec!["hourly".to_string()]);
        scheduler.mark_run("hourly", top);
        assert!(scheduler.due(at(zone, 12, 1, 13, 30, 0)?).is_empty());
        assert_eq!(
            scheduler.next_run_after("hourly", at(zone, 12, 1, 13, 30, 0)?),
            Some(at(zone, 12, 1, 14, 0, 0)?)
        );
        Ok(())
    }

    #[test]
    fn timezone_changes_wall_clock_interpretation() -> Result<(), Box<dyn std::error::Error>> {
        let east8 = zone()?;
        let utc = FixedOffset::east_opt(0).ok_or("UTC 偏移非法")?;
        let mut east = CronScheduler::with_offset(east8);
        let mut utc_scheduler = CronScheduler::with_offset(utc);
        east.upsert(AutomationSpec::new("nine", "0 9 * * *"))?;
        utc_scheduler.upsert(AutomationSpec::new("nine", "0 9 * * *"))?;

        // UTC 01:00 == 东八区 09:00。
        let instant = at(utc, 12, 1, 1, 0, 0)?;
        assert_eq!(east.due(instant), vec!["nine".to_string()]);
        assert!(utc_scheduler.due(instant).is_empty());
        assert_eq!(
            utc_scheduler.next_run_after("nine", instant),
            Some(at(utc, 12, 1, 9, 0, 0)?)
        );
        Ok(())
    }

    #[test]
    fn invalid_expressions_are_rejected_with_field_count() -> Result<(), Box<dyn std::error::Error>>
    {
        let four = CronScheduler::parse("0 0 * *")
            .err()
            .ok_or("4 段必须被拒绝")?;
        assert!(four.to_string().contains("5 段"), "实际：{four}");
        let six = CronScheduler::parse("0 0 0 * * *")
            .err()
            .ok_or("6 段必须被拒绝")?;
        assert!(six.to_string().contains("6 段"), "实际：{six}");
        let garbage = CronScheduler::parse("nope nope nope nope nope")
            .err()
            .ok_or("非法字段必须被拒绝")?;
        assert!(
            garbage.to_string().contains("Cron 表达式非法"),
            "实际：{garbage}"
        );

        let mut scheduler = CronScheduler::with_offset(zone()?);
        assert!(scheduler
            .upsert(AutomationSpec::new("", "* * * * *"))
            .is_err());
        assert!(scheduler
            .upsert(AutomationSpec::new("bad", "99 99 99 99 99"))
            .is_err());
        Ok(())
    }

    #[test]
    fn disabled_automation_is_never_due_and_has_no_next_run(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let zone = zone()?;
        let mut scheduler = CronScheduler::with_offset(zone);
        scheduler.upsert(AutomationSpec::new("off", "* * * * *").enabled(false))?;
        let instant = at(zone, 12, 1, 8, 30, 0)?;
        assert!(scheduler.due(instant).is_empty());
        assert!(scheduler.next_run_after("off", instant).is_none());
        assert!(scheduler.set_enabled("off", true)?);
        assert_eq!(scheduler.due(instant), vec!["off".to_string()]);
        assert!(!scheduler.set_enabled("missing", true)?);
        Ok(())
    }

    #[test]
    fn missed_schedules_are_skipped_not_backfilled() -> Result<(), Box<dyn std::error::Error>> {
        let zone = zone()?;
        let mut scheduler = CronScheduler::with_offset(zone);
        scheduler.upsert(AutomationSpec::new("five", "*/5 * * * *"))?;
        // 上次运行 12:00，daemon 在 12:37 才醒：12:05/10/…/35 都已错过，不补跑。
        let last = at(zone, 12, 1, 12, 0, 0)?;
        scheduler.mark_run("five", last);
        assert!(scheduler.due(at(zone, 12, 1, 12, 37, 0)?).is_empty());
        // 12:40 正好命中窗口。
        assert_eq!(
            scheduler.due(at(zone, 12, 1, 12, 40, 0)?),
            vec!["five".to_string()]
        );
        Ok(())
    }
}
