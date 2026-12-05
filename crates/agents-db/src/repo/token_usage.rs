//! token 用量仓储与聚合。
//!
//! `date` 一律按「当天 00:00 UTC」的日桶存（写入时用 [`crate::day_start_ms`] 归一），
//! 这样 `GROUP BY date` 就是按天聚合，不需要在 SQL 里做日期运算。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::{TokenSummary, TokenUsage, UsageBucket};
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::{checked_paging, date_key, day_start_ms, DAY_MS};
use crate::Db;

const COLUMNS: &str = "id, date, workspace_id, agent_id, model, session_id, input_tokens, \
                       output_tokens, cache_read, cache_write, estimated_cost_usd";

/// 聚合查询的公共投影（6 列，顺序与 [`TokenSummary`] 的字段一致）。
const SUMMARY_PROJECTION: &str = "COALESCE(SUM(input_tokens), 0), \
                                  COALESCE(SUM(output_tokens), 0), \
                                  COALESCE(SUM(cache_read), 0), \
                                  COALESCE(SUM(cache_write), 0), \
                                  COALESCE(SUM(estimated_cost_usd), 0.0), \
                                  COUNT(*)";

fn map_row(row: &Row<'_>) -> DbResult<TokenUsage> {
    Ok(TokenUsage {
        id: row.get(0)?,
        date: row.get(1)?,
        workspace_id: row.get(2)?,
        agent_id: row.get(3)?,
        model: row.get(4)?,
        session_id: row.get(5)?,
        input_tokens: row.get(6)?,
        output_tokens: row.get(7)?,
        cache_read: row.get(8)?,
        cache_write: row.get(9)?,
        estimated_cost_usd: row.get(10)?,
    })
}

/// 从 `offset` 开始读 6 列汇总（0..=5 或 1..=6，取决于查询是否带分组键）。
fn map_summary(row: &Row<'_>, offset: usize) -> DbResult<TokenSummary> {
    Ok(TokenSummary {
        input_tokens: row.get(offset)?,
        output_tokens: row.get(offset + 1)?,
        cache_read: row.get(offset + 2)?,
        cache_write: row.get(offset + 3)?,
        estimated_cost_usd: row.get(offset + 4)?,
        records: row.get(offset + 5)?,
    })
}

/// `token_usage` 表的读写入口。
pub struct TokenUsageRepo {
    db: Db,
}

impl TokenUsageRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 追加一条用量记录。
    ///
    /// `date` 会被归一到当天 00:00（UTC），保证按天聚合不会因为「同一天不同时刻」
    /// 被拆成多桶。
    pub fn insert(&self, usage: &TokenUsage) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO token_usage
                     (id, date, workspace_id, agent_id, model, session_id, input_tokens,
                      output_tokens, cache_read, cache_write, estimated_cost_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    usage.id,
                    day_start_ms(usage.date),
                    usage.workspace_id,
                    usage.agent_id,
                    usage.model,
                    usage.session_id,
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read,
                    usage.cache_write,
                    usage.estimated_cost_usd,
                ],
            )?;
            Ok(())
        })
    }

    /// [`TokenUsageRepo::insert`] 的别名：语义就是「追加一笔账」。
    pub fn append_usage(&self, usage: &TokenUsage) -> DbResult<()> {
        self.insert(usage)
    }

    /// 按 id 取一条用量记录。
    pub fn get(&self, id: &str) -> DbResult<Option<TokenUsage>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM token_usage WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 分页列出原始用量记录（按日期倒序，同日按 id 稳定排序）。
    pub fn list_page(&self, offset: i64, limit: i64) -> DbResult<Vec<TokenUsage>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM token_usage
                     ORDER BY date DESC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 删除一条记录。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM token_usage WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 全库汇总。
    pub fn summary(&self) -> DbResult<TokenSummary> {
        self.db.with_conn(|conn| {
            let sql = format!("SELECT {SUMMARY_PROJECTION} FROM token_usage");
            // 聚合查询恒返回一行；`None` 只是理论上不可能的分支，按零值处理。
            let summary = query_optional(conn, &sql, [], |row| map_summary(row, 0))?;
            Ok(summary.unwrap_or_else(TokenSummary::zero))
        })
    }

    /// 按日聚合（`from_ms` / `to_ms` 都会被归一到日桶，闭区间）。
    ///
    /// 分组键是 `YYYY-MM-DD`，因此可以直接当图表 X 轴。
    pub fn summary_by_day(&self, from_ms: i64, to_ms: i64) -> DbResult<Vec<UsageBucket>> {
        let from = day_start_ms(from_ms);
        let to = day_start_ms(to_ms);
        self.db.with_conn(|conn| {
            let sql = format!(
                "SELECT CAST(date / {DAY_MS} AS INTEGER) AS bucket, {SUMMARY_PROJECTION}
                 FROM token_usage
                 WHERE date >= ?1 AND date <= ?2
                 GROUP BY bucket
                 ORDER BY bucket ASC"
            );
            query_all(conn, &sql, params![from, to], |row| {
                let bucket: i64 = row.get(0)?;
                Ok(UsageBucket {
                    key: date_key(bucket * DAY_MS),
                    summary: map_summary(row, 1)?,
                })
            })
        })
    }

    /// 按 Agent 聚合（`agent_id` 为 NULL 的记录归到空字符串的桶）。
    pub fn summary_by_agent(&self) -> DbResult<Vec<UsageBucket>> {
        self.grouped_by("COALESCE(agent_id, '')")
    }

    /// 按模型聚合（`model` 为 NULL 的记录归到空字符串的桶）。
    pub fn summary_by_model(&self) -> DbResult<Vec<UsageBucket>> {
        self.grouped_by("COALESCE(model, '')")
    }

    /// 按工作区聚合。
    pub fn summary_by_workspace(&self) -> DbResult<Vec<UsageBucket>> {
        self.grouped_by("COALESCE(workspace_id, '')")
    }

    /// 记录总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM token_usage", []))
    }

    /// 通用「按某一列的字符串值分组」聚合。
    ///
    /// `key_sql` 只会传本文件里的常量表达式（不是用户输入），因此拼进 SQL 是安全的；
    /// 需要用户可控的过滤条件时请走参数绑定。
    fn grouped_by(&self, key_sql: &str) -> DbResult<Vec<UsageBucket>> {
        self.db.with_conn(|conn| {
            let sql = format!(
                "SELECT {key_sql} AS bucket, {SUMMARY_PROJECTION}
                 FROM token_usage
                 GROUP BY bucket
                 ORDER BY bucket ASC"
            );
            query_all(conn, &sql, [], |row| {
                Ok(UsageBucket {
                    key: row.get(0)?,
                    summary: map_summary(row, 1)?,
                })
            })
        })
    }
}
