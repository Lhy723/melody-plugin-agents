//! 委托任务仓储（持久化 + 重启恢复）。
//!
//! 写入口径刻意分成三种，避免调用方自己拼 SQL：
//!
//! - [`DelegationRepo::insert`]：登记新任务（`queued`）；
//! - [`DelegationRepo::touch`]：更新状态 / 进度 / 回执（运行中高频调用，只改
//!   `status` / `percent` / `message` / `updated_at`）；
//! - [`DelegationRepo::finish`]：写终态，同时把结果摘要与错误分开落库。
//!
//! [`DelegationRepo::recover_interrupted`] 是启动路径：把库里仍然 `queued` /
//! `running` 的行改写成 `interrupted`（进程已经不在，它们不可能还活着），并
//! 返回被改写的行数供日志使用。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::Delegation;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

const COLUMNS: &str = "id, parent_session_id, workspace_id, target_agent, agent_name, prompt, \
                       status, depth, percent, message, result_summary, error, created_at, \
                       updated_at";

/// 未结束的状态（重启时一律改写为 `interrupted`）。
const LIVE_STATUSES: &str = "('queued', 'running', 'pending')";

fn map_row(row: &Row<'_>) -> DbResult<Delegation> {
    Ok(Delegation {
        id: row.get(0)?,
        parent_session_id: row.get(1)?,
        workspace_id: row.get(2)?,
        target_agent: row.get(3)?,
        agent_name: row.get(4)?,
        prompt: row.get(5)?,
        status: row.get(6)?,
        depth: row.get(7)?,
        percent: row.get(8)?,
        message: row.get(9)?,
        result_summary: row.get(10)?,
        error: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

/// `delegations` 表的读写入口。
#[derive(Clone)]
pub struct DelegationRepo {
    db: Db,
}

impl DelegationRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 登记一条新委托。
    pub fn insert(&self, delegation: &Delegation) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO delegations
                     (id, parent_session_id, workspace_id, target_agent, agent_name, prompt,
                      status, depth, percent, message, result_summary, error, created_at,
                      updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    delegation.id,
                    delegation.parent_session_id,
                    delegation.workspace_id,
                    delegation.target_agent,
                    delegation.agent_name,
                    delegation.prompt,
                    delegation.status,
                    delegation.depth,
                    delegation.percent,
                    delegation.message,
                    delegation.result_summary,
                    delegation.error,
                    delegation.created_at,
                    delegation.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 写入或覆盖（运行态同步用：一次 `push` 把整张表对齐到库里）。
    pub fn upsert(&self, delegation: &Delegation) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO delegations
                     (id, parent_session_id, workspace_id, target_agent, agent_name, prompt,
                      status, depth, percent, message, result_summary, error, created_at,
                      updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(id) DO UPDATE SET
                     parent_session_id = excluded.parent_session_id,
                     workspace_id = excluded.workspace_id,
                     target_agent = excluded.target_agent,
                     agent_name = excluded.agent_name,
                     prompt = excluded.prompt,
                     status = excluded.status,
                     depth = excluded.depth,
                     percent = excluded.percent,
                     message = excluded.message,
                     result_summary = excluded.result_summary,
                     error = excluded.error,
                     updated_at = excluded.updated_at",
                params![
                    delegation.id,
                    delegation.parent_session_id,
                    delegation.workspace_id,
                    delegation.target_agent,
                    delegation.agent_name,
                    delegation.prompt,
                    delegation.status,
                    delegation.depth,
                    delegation.percent,
                    delegation.message,
                    delegation.result_summary,
                    delegation.error,
                    delegation.created_at,
                    delegation.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<Delegation>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM delegations WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 更新运行态（状态 / 进度 / 回执）。已终态的行不会被改写。
    pub fn touch(&self, id: &str, status: &str, percent: i64, message: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE delegations
                 SET status = ?2, percent = ?3, message = ?4, updated_at = ?5
                 WHERE id = ?1 AND status NOT IN ('done', 'failed', 'cancelled', 'interrupted')",
                params![id, status, percent.clamp(0, 100), message, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 写终态（`done` / `failed` / `cancelled` / `interrupted`）。
    pub fn finish(
        &self,
        id: &str,
        status: &str,
        message: &str,
        result_summary: Option<&str>,
        error: Option<&str>,
    ) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE delegations
                 SET status = ?2,
                     percent = CASE WHEN ?2 = 'done' THEN 100 ELSE percent END,
                     message = ?3, result_summary = ?4, error = ?5, updated_at = ?6
                 WHERE id = ?1",
                params![id, status, message, result_summary, error, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 按父会话列出（新的在前），用于主对话流的进度卡。
    pub fn list_by_parent(
        &self,
        parent_session_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Delegation>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM delegations
                     WHERE parent_session_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![parent_session_id, limit, offset],
                map_row,
            )
        })
    }

    /// 分页列出全部委托（全局总览用，新的在前）。
    pub fn list_page(&self, offset: i64, limit: i64) -> DbResult<Vec<Delegation>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM delegations
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 最近的若干条（启动恢复用：只要未结束的行）。
    pub fn list_live(&self, limit: i64) -> DbResult<Vec<Delegation>> {
        let (_, limit) = checked_paging(0, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM delegations
                     WHERE status IN {LIVE_STATUSES}
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?1 OFFSET 0"
                ),
                params![limit],
                map_row,
            )
        })
    }

    /// 启动恢复：把仍在 `queued` / `running` 的行改写成 `interrupted`。
    ///
    /// 返回被改写的行数。`error` 写入固定原因，UI 不必再猜「为什么它停在运行中」。
    pub fn recover_interrupted(&self) -> DbResult<usize> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                &format!(
                    "UPDATE delegations
                     SET status = 'interrupted',
                         message = '插件进程重启，任务已中断',
                         error = '插件进程重启，任务已中断',
                         updated_at = ?1
                     WHERE status IN {LIVE_STATUSES}"
                ),
                params![now_ms()],
            )?;
            Ok(changed)
        })
    }

    /// 清理超量的历史：只保留最近 `keep` 条终态记录。
    ///
    /// 活体记录一律保留（哪怕很旧）—— 它们还要被恢复流程处理。
    pub fn prune_terminal(&self, keep: i64) -> DbResult<usize> {
        let keep = keep.max(0);
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                &format!(
                    "DELETE FROM delegations
                     WHERE status NOT IN {LIVE_STATUSES}
                       AND id NOT IN (
                           SELECT id FROM delegations
                           WHERE status NOT IN {LIVE_STATUSES}
                           ORDER BY created_at DESC, id DESC
                           LIMIT ?1
                       )"
                ),
                params![keep],
            )?;
            Ok(changed)
        })
    }

    /// 总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM delegations", []))
    }

    /// 某父会话下的委托条数。
    pub fn count_by_parent(&self, parent_session_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM delegations WHERE parent_session_id = ?1",
                params![parent_session_id],
            )
        })
    }

    /// 删除一条（测试与「清空历史」用）。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM delegations WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }
}
