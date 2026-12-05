//! 自动化运行历史仓储。
//!
//! 写入只有两种形态：开跑时 [`AutomationRunRepo::insert_running`]（整行插入），
//! 结束时 [`AutomationRunRepo::finish`]（就地更新状态 / 结束时间 / 摘要）。
//! 这样「进行中」的记录从第一刻就存在，进程崩溃也不会让这次触发凭空消失。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::AutomationRun;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, automation_id, session_id, started_at, finished_at, status, summary";

fn map_row(row: &Row<'_>) -> DbResult<AutomationRun> {
    Ok(AutomationRun {
        id: row.get(0)?,
        automation_id: row.get(1)?,
        session_id: row.get(2)?,
        started_at: row.get(3)?,
        finished_at: row.get(4)?,
        status: row.get(5)?,
        summary: row.get(6)?,
    })
}

/// `automation_runs` 表的读写入口。
pub struct AutomationRunRepo {
    db: Db,
}

impl AutomationRunRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入一条「进行中」的记录。
    pub fn insert_running(&self, run: &AutomationRun) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO automation_runs
                     (id, automation_id, session_id, started_at, finished_at, status, summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    run.id,
                    run.automation_id,
                    run.session_id,
                    run.started_at,
                    run.finished_at,
                    run.status,
                    run.summary,
                ],
            )?;
            Ok(())
        })
    }

    /// 回填会话 id（会话建出来之后调用；失败时保持 NULL）。
    pub fn attach_session(&self, id: &str, session_id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automation_runs SET session_id = ?2 WHERE id = ?1",
                params![id, session_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 结束一次运行：写终态、结束时刻与摘要。
    pub fn finish(
        &self,
        id: &str,
        status: &str,
        summary: &str,
        finished_at: i64,
    ) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE automation_runs SET status = ?2, summary = ?3, finished_at = ?4
                 WHERE id = ?1",
                params![id, status, summary, finished_at],
            )?;
            Ok(changed > 0)
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<AutomationRun>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM automation_runs WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 某条自动化的最近若干次运行（新的在前）。
    pub fn list_recent(&self, automation_id: &str, limit: i64) -> DbResult<Vec<AutomationRun>> {
        let (_, limit) = checked_paging(0, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM automation_runs
                     WHERE automation_id = ?1
                     ORDER BY started_at DESC, id DESC
                     LIMIT ?2 OFFSET 0"
                ),
                params![automation_id, limit],
                map_row,
            )
        })
    }

    /// 某条自动化的运行条数。
    pub fn count_by_automation(&self, automation_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM automation_runs WHERE automation_id = ?1",
                params![automation_id],
            )
        })
    }

    /// 删除某条自动化的全部历史（自动化本身被删时由调用方决定是否保留）。
    pub fn delete_by_automation(&self, automation_id: &str) -> DbResult<usize> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "DELETE FROM automation_runs WHERE automation_id = ?1",
                params![automation_id],
            )
        })
    }
}
