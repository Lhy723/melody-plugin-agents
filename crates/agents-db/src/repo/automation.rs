//! Cron 自动化仓储。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::Automation;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, workspace_id, name, cron_expr, composer_json, enabled, last_run_at, \
                       last_status, catch_up_missed";

fn map_row(row: &Row<'_>) -> DbResult<Automation> {
    Ok(Automation {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        name: row.get(2)?,
        cron_expr: row.get(3)?,
        composer_json: row.get(4)?,
        enabled: row.get(5)?,
        last_run_at: row.get(6)?,
        last_status: row.get(7)?,
        catch_up_missed: row.get(8)?,
    })
}

/// `automations` 表的读写入口。
pub struct AutomationRepo {
    db: Db,
}

impl AutomationRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 新建自动化。
    pub fn insert(&self, automation: &Automation) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO automations
                     (id, workspace_id, name, cron_expr, composer_json, enabled, last_run_at,
                      last_status, catch_up_missed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    automation.id,
                    automation.workspace_id,
                    automation.name,
                    automation.cron_expr,
                    automation.composer_json,
                    automation.enabled,
                    automation.last_run_at,
                    automation.last_status,
                    automation.catch_up_missed,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取自动化。
    pub fn get(&self, id: &str) -> DbResult<Option<Automation>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM automations WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按工作区分页列出。
    pub fn list_by_workspace(
        &self,
        workspace_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Automation>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM automations
                     WHERE workspace_id = ?1
                     ORDER BY name ASC, id ASC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![workspace_id, limit, offset],
                map_row,
            )
        })
    }

    /// 分页列出**已启用**的自动化（调度器每轮只关心这些）。
    pub fn list_enabled(&self, offset: i64, limit: i64) -> DbResult<Vec<Automation>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM automations
                     WHERE enabled = 1
                     ORDER BY last_run_at ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新。
    pub fn update(&self, automation: &Automation) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automations SET
                     workspace_id = ?2, name = ?3, cron_expr = ?4, composer_json = ?5,
                     enabled = ?6, last_run_at = ?7, last_status = ?8, catch_up_missed = ?9
                 WHERE id = ?1",
                params![
                    automation.id,
                    automation.workspace_id,
                    automation.name,
                    automation.cron_expr,
                    automation.composer_json,
                    automation.enabled,
                    automation.last_run_at,
                    automation.last_status,
                    automation.catch_up_missed,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 设置漏跑补跑开关。
    pub fn set_catch_up_missed(&self, id: &str, catch_up_missed: bool) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automations SET catch_up_missed = ?2 WHERE id = ?1",
                params![id, catch_up_missed],
            )?;
            Ok(changed > 0)
        })
    }

    /// 开关自动化。
    pub fn set_enabled(&self, id: &str, enabled: bool) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automations SET enabled = ?2 WHERE id = ?1",
                params![id, enabled],
            )?;
            Ok(changed > 0)
        })
    }

    /// 记录一次触发结果（调度器在每次跑完后调用）。
    pub fn mark_run(&self, id: &str, last_run_at: i64, last_status: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automations SET last_run_at = ?2, last_status = ?3 WHERE id = ?1",
                params![id, last_run_at, last_status],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除自动化。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM automations WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 某个工作区的自动化数量。
    pub fn count_by_workspace(&self, workspace_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM automations WHERE workspace_id = ?1",
                params![workspace_id],
            )
        })
    }
}
