//! 会话仓储。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::{Session, SessionStatus};
use crate::repo::{execute, parse_enum, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

pub(crate) const COLUMNS: &str =
    "id, workspace_id, agent_id, external_path, acp_session_id, title, model, \
                       reasoning_effort, mode, parent_session_id, status, created_at, updated_at";

pub(crate) fn map_row(row: &Row<'_>) -> DbResult<Session> {
    Ok(Session {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        agent_id: row.get(2)?,
        external_path: row.get(3)?,
        acp_session_id: row.get(4)?,
        title: row.get(5)?,
        model: row.get(6)?,
        reasoning_effort: row.get(7)?,
        mode: row.get(8)?,
        parent_session_id: row.get(9)?,
        status: parse_enum(
            row.get(10)?,
            "sessions.status",
            SessionStatus::NAMES,
            SessionStatus::parse,
        )?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

/// `sessions` 表的读写入口。
pub struct SessionRepo {
    db: Db,
}

impl SessionRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入会话；`workspace_id` 不存在会返回外键错误。
    pub fn insert(&self, session: &Session) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO sessions
                     (id, workspace_id, agent_id, external_path, acp_session_id, title, model,
                      reasoning_effort, mode, parent_session_id, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    session.id,
                    session.workspace_id,
                    session.agent_id,
                    session.external_path,
                    session.acp_session_id,
                    session.title,
                    session.model,
                    session.reasoning_effort,
                    session.mode,
                    session.parent_session_id,
                    session.status.as_str(),
                    session.created_at,
                    session.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取会话。
    pub fn get(&self, id: &str) -> DbResult<Option<Session>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM sessions WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按外部历史文件路径找会话（导入去重用）。
    ///
    /// 同一个文件理论上只会导入一次，但历史版本/手工操作可能留下重复行；这里
    /// 取「最近活动」的那一行，让调用方拿到最合理的去重目标。
    pub fn get_by_external_path(&self, path: &str) -> DbResult<Option<Session>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     WHERE external_path = ?1
                     ORDER BY updated_at DESC, id DESC
                     LIMIT 1"
                ),
                params![path],
                map_row,
            )
        })
    }

    /// 分页列出某个 Agent 的会话（按最后活动时间倒序）。
    ///
    /// 与 `list_by_workspace` 同一套分页约定；`agent_id` 是内置预设或自定义
    /// Agent 的 id，不做大小写折叠（id 本身就区分大小写）。
    pub fn list_by_agent(&self, agent_id: &str, offset: i64, limit: i64) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     WHERE agent_id = ?1
                     ORDER BY updated_at DESC, id DESC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![agent_id, limit, offset],
                map_row,
            )
        })
    }

    /// 列出带 `external_path` 的会话（历史导入的增量判定用）。
    ///
    /// 只返回「从外部导入」的行：`external_path` 是导入的去重键，也是增量扫描
    /// 里「源文件 → 上次导入时间」的映射来源。
    pub fn list_external(&self, offset: i64, limit: i64) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     WHERE external_path IS NOT NULL AND external_path <> ''
                     ORDER BY updated_at ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 分页列出全部会话（按最后活动时间倒序）。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     ORDER BY updated_at DESC, id DESC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 分页列出某个工作区的会话（走 `(workspace_id, updated_at DESC)` 索引）。
    pub fn list_by_workspace(
        &self,
        workspace_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     WHERE workspace_id = ?1
                     ORDER BY updated_at DESC, id DESC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![workspace_id, limit, offset],
                map_row,
            )
        })
    }

    /// 分页列出某个会话 Fork 出来的子会话（多 Agent 委托树）。
    pub fn list_children(
        &self,
        parent_session_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sessions
                     WHERE parent_session_id = ?1
                     ORDER BY created_at ASC, id ASC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![parent_session_id, limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新（id 不存在时返回 `false`）。
    pub fn update(&self, session: &Session) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sessions SET
                     workspace_id = ?2, agent_id = ?3, external_path = ?4,
                     acp_session_id = ?5, title = ?6, model = ?7, reasoning_effort = ?8,
                     mode = ?9, parent_session_id = ?10, status = ?11, created_at = ?12,
                     updated_at = ?13
                 WHERE id = ?1",
                params![
                    session.id,
                    session.workspace_id,
                    session.agent_id,
                    session.external_path,
                    session.acp_session_id,
                    session.title,
                    session.model,
                    session.reasoning_effort,
                    session.mode,
                    session.parent_session_id,
                    session.status.as_str(),
                    session.created_at,
                    session.updated_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 写入 Agent 侧的会话 id（首次 `session/new` 或 `session/load` 之后）。
    ///
    /// 单独一条 UPDATE：发消息路径不应该顺带改写标题/模型，否则一次普通发送
    /// 就会把并发中的重命名覆盖掉。
    pub fn set_acp_session_id(&self, id: &str, acp_session_id: Option<&str>) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sessions SET acp_session_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, acp_session_id, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 只推进运行状态，并顺手把 `updated_at` 推到当前时刻（会话树据此排序）。
    pub fn update_status(&self, id: &str, status: SessionStatus) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sessions SET status = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, status.as_str(), now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 改标题（FTS 里的 title 由 `sessions_title_after_update` 触发器同步重建）。
    pub fn rename(&self, id: &str, title: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, title, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 只更新模型/推理强度/模式（会话工具条上切换时调用）。
    pub fn update_runtime(
        &self,
        id: &str,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        mode: Option<&str>,
    ) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sessions SET
                     model = ?2, reasoning_effort = ?3, mode = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![id, model, reasoning_effort, mode, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除会话（消息、标签关联、用量按外键级联；子会话的 parent 置空）。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM sessions WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 会话总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM sessions", []))
    }

    /// 某个工作区下的会话数。
    pub fn count_by_workspace(&self, workspace_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM sessions WHERE workspace_id = ?1",
                params![workspace_id],
            )
        })
    }
}
