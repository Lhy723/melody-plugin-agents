//! To-do 队列仓储（含状态机守卫）。

use rusqlite::{params, Row};

use crate::error::{DbError, DbResult};
use crate::model::{Todo, TodoStatus};
use crate::repo::{execute, parse_enum, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

const COLUMNS: &str = "id, workspace_id, title, prompt, agent_id, model, source_ref, \
                       worktree_path, branch_name, delete_worktree_on_merge, auto_merge, \
                       status, session_id, created_at, updated_at";

fn map_row(row: &Row<'_>) -> DbResult<Todo> {
    Ok(Todo {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        title: row.get(2)?,
        prompt: row.get(3)?,
        agent_id: row.get(4)?,
        model: row.get(5)?,
        source_ref: row.get(6)?,
        worktree_path: row.get(7)?,
        branch_name: row.get(8)?,
        delete_worktree_on_merge: row.get(9)?,
        auto_merge: row.get(10)?,
        status: parse_enum(
            row.get(11)?,
            "todos.status",
            TodoStatus::NAMES,
            TodoStatus::parse,
        )?,
        session_id: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
    })
}

/// `todos` 表的读写入口。
pub struct TodoRepo {
    db: Db,
}

impl TodoRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入任务（`workspace_id` 不存在会返回外键错误）。
    pub fn insert(&self, todo: &Todo) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO todos
                     (id, workspace_id, title, prompt, agent_id, model, source_ref, worktree_path,
                      branch_name, delete_worktree_on_merge, auto_merge, status, session_id,
                      created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    todo.id,
                    todo.workspace_id,
                    todo.title,
                    todo.prompt,
                    todo.agent_id,
                    todo.model,
                    todo.source_ref,
                    todo.worktree_path,
                    todo.branch_name,
                    todo.delete_worktree_on_merge,
                    todo.auto_merge,
                    todo.status.as_str(),
                    todo.session_id,
                    todo.created_at,
                    todo.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取任务。
    pub fn get(&self, id: &str) -> DbResult<Option<Todo>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM todos WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按工作区分页列出任务，可按状态过滤（`None` = 全部）。
    ///
    /// 排序按 `created_at ASC`：队列是「先来先跑」，倒序会让队列看起来在乱跳。
    pub fn list_by_workspace(
        &self,
        workspace_id: &str,
        status: Option<TodoStatus>,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Todo>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        let status = status.map(TodoStatus::as_str);
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM todos
                     WHERE workspace_id = ?1 AND (?2 IS NULL OR status = ?2)
                     ORDER BY created_at ASC, id ASC
                     LIMIT ?3 OFFSET ?4"
                ),
                params![workspace_id, status, limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新（任务详情面板保存时用）。
    pub fn update(&self, todo: &Todo) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE todos SET
                     workspace_id = ?2, title = ?3, prompt = ?4, agent_id = ?5, model = ?6,
                     source_ref = ?7, worktree_path = ?8, branch_name = ?9,
                     delete_worktree_on_merge = ?10, auto_merge = ?11, status = ?12,
                     session_id = ?13, created_at = ?14, updated_at = ?15
                 WHERE id = ?1",
                params![
                    todo.id,
                    todo.workspace_id,
                    todo.title,
                    todo.prompt,
                    todo.agent_id,
                    todo.model,
                    todo.source_ref,
                    todo.worktree_path,
                    todo.branch_name,
                    todo.delete_worktree_on_merge,
                    todo.auto_merge,
                    todo.status.as_str(),
                    todo.session_id,
                    todo.created_at,
                    todo.updated_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 受状态机保护的状态流转。
    ///
    /// 读取当前状态、校验 [`TodoStatus::can_transition_to`]、写入新状态在**同一个
    /// IMMEDIATE 事务**里完成：后到的 worker 在 BEGIN 处排队，拿到锁时读到的是最新
    /// 状态，不会出现「两个 worker 都把 `queued` 推进成 `running`」的丢更新。
    ///
    /// - 目标状态与当前相同：`Ok(false)`（幂等，不报错）；
    /// - 非法流转：[`DbError::InvalidTransition`]；
    /// - 任务不存在：`Ok(false)`。
    pub fn transition(&self, id: &str, next: TodoStatus) -> DbResult<bool> {
        self.db.with_tx_immediate(|tx| {
            let Some(raw) = query_optional(
                tx,
                "SELECT status FROM todos WHERE id = ?1",
                params![id],
                |row| Ok(row.get::<_, String>(0)?),
            )?
            else {
                return Ok(false);
            };
            let current = parse_enum(raw, "todos.status", TodoStatus::NAMES, TodoStatus::parse)?;
            if current == next {
                return Ok(false);
            }
            if !current.can_transition_to(next) {
                return Err(DbError::InvalidTransition {
                    from: current.as_str(),
                    to: next.as_str(),
                });
            }
            let changed = execute(
                tx,
                "UPDATE todos SET status = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, next.as_str(), now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除任务。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM todos WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 某个工作区的任务数（可按状态过滤）。
    pub fn count_by_workspace(
        &self,
        workspace_id: &str,
        status: Option<TodoStatus>,
    ) -> DbResult<i64> {
        let status = status.map(TodoStatus::as_str);
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM todos
                 WHERE workspace_id = ?1 AND (?2 IS NULL OR status = ?2)",
                params![workspace_id, status],
            )
        })
    }
}
