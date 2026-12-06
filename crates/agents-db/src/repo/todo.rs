//! To-do 队列仓储（含状态机守卫）。

use rusqlite::{params, Row};

use crate::error::{DbError, DbResult};
use crate::model::{Todo, TodoStatus};
use crate::repo::{execute, parse_enum, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

const COLUMNS: &str = "id, workspace_id, title, prompt, agent_id, model, priority, source_ref, \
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
        priority: row.get(6)?,
        source_ref: row.get(7)?,
        worktree_path: row.get(8)?,
        branch_name: row.get(9)?,
        delete_worktree_on_merge: row.get(10)?,
        auto_merge: row.get(11)?,
        status: parse_enum(
            row.get(12)?,
            "todos.status",
            TodoStatus::NAMES,
            TodoStatus::parse,
        )?,
        session_id: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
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
                     (id, workspace_id, title, prompt, agent_id, model, priority, source_ref,
                      worktree_path, branch_name, delete_worktree_on_merge, auto_merge, status,
                      session_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    todo.id,
                    todo.workspace_id,
                    todo.title,
                    todo.prompt,
                    todo.agent_id,
                    todo.model,
                    todo.priority,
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
                     priority = ?7, source_ref = ?8, worktree_path = ?9, branch_name = ?10,
                     delete_worktree_on_merge = ?11, auto_merge = ?12, status = ?13,
                     session_id = ?14, created_at = ?15, updated_at = ?16
                 WHERE id = ?1",
                params![
                    todo.id,
                    todo.workspace_id,
                    todo.title,
                    todo.prompt,
                    todo.agent_id,
                    todo.model,
                    todo.priority,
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

    /// 把所有「执行中」的任务退回「排队中」，返回被改动的条数。
    ///
    /// 用途：daemon 重启后，上一次进程留下的 `running` 已经没有对应的子进程，
    /// 不收回就会永远卡在「执行中」。状态与 `updated_at` 在同一条 UPDATE 里改，
    /// 要么全改要么全不改；其它状态（含 `paused` / `review`）一律不碰。
    pub fn requeue_running(&self) -> DbResult<usize> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "UPDATE todos SET status = ?1, updated_at = ?2 WHERE status = ?3",
                params![
                    TodoStatus::Queued.as_str(),
                    now_ms(),
                    TodoStatus::Running.as_str()
                ],
            )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Workspace;

    fn memory_db() -> DbResult<Db> {
        let db = Db::open_in_memory()?;
        db.migrate()?;
        Ok(db)
    }

    fn workspace(db: &Db) -> DbResult<Workspace> {
        let workspace = Workspace::new("待办", "/tmp/todos");
        crate::repo::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
        Ok(workspace)
    }

    #[test]
    fn paused_state_transitions_follow_the_queue_rules() {
        assert_eq!(TodoStatus::ALL.len(), 7);
        assert_eq!(TodoStatus::Paused.as_str(), "paused");
        assert_eq!(TodoStatus::parse("paused"), Some(TodoStatus::Paused));
        assert!(TodoStatus::NAMES.contains("paused"));

        assert!(TodoStatus::Queued.can_transition_to(TodoStatus::Paused));
        assert!(TodoStatus::Paused.can_transition_to(TodoStatus::Queued));
        assert!(TodoStatus::Paused.can_transition_to(TodoStatus::Running));
        assert!(TodoStatus::Paused.can_transition_to(TodoStatus::Cancelled));

        // 运行中不能直接暂停（要先取消），暂停态也不能直接跳终态。
        assert!(!TodoStatus::Running.can_transition_to(TodoStatus::Paused));
        assert!(!TodoStatus::Paused.can_transition_to(TodoStatus::Paused));
        assert!(!TodoStatus::Paused.can_transition_to(TodoStatus::Merged));
        assert!(!TodoStatus::Paused.can_transition_to(TodoStatus::Review));
        assert!(!TodoStatus::Merged.can_transition_to(TodoStatus::Paused));
        assert!(!TodoStatus::Failed.can_transition_to(TodoStatus::Paused));
        assert!(!TodoStatus::Cancelled.can_transition_to(TodoStatus::Paused));
    }

    #[test]
    fn paused_is_persisted_and_running_cannot_pause() -> Result<(), Box<dyn std::error::Error>> {
        let db = memory_db()?;
        let workspace = workspace(&db)?;
        let repo = TodoRepo::new(db.clone());

        let todo = Todo::new(workspace.id.clone(), "可以暂停");
        repo.insert(&todo)?;

        assert!(repo.transition(&todo.id, TodoStatus::Paused)?);
        assert_eq!(
            repo.get(&todo.id)?.map(|row| row.status),
            Some(TodoStatus::Paused)
        );

        assert!(repo.transition(&todo.id, TodoStatus::Running)?);
        let error = repo
            .transition(&todo.id, TodoStatus::Paused)
            .err()
            .ok_or("运行中的任务不允许暂停")?;
        assert!(
            error.to_string().contains("不能从 running 流转到 paused"),
            "实际错误：{error}"
        );
        assert_eq!(
            repo.get(&todo.id)?.map(|row| row.status),
            Some(TodoStatus::Running),
            "被拒绝的流转不能改状态"
        );
        Ok(())
    }

    #[test]
    fn requeue_running_only_touches_running_rows() -> Result<(), Box<dyn std::error::Error>> {
        let db = memory_db()?;
        let workspace = workspace(&db)?;
        let repo = TodoRepo::new(db.clone());

        let queued = Todo::new(workspace.id.clone(), "排队");
        let running = Todo::new(workspace.id.clone(), "执行中");
        let paused = Todo::new(workspace.id.clone(), "暂停");
        let review = Todo::new(workspace.id.clone(), "待评审");
        let merged = Todo::new(workspace.id.clone(), "已合并");
        for todo in [&queued, &running, &paused, &review, &merged] {
            repo.insert(todo)?;
        }
        repo.transition(&running.id, TodoStatus::Running)?;
        repo.transition(&paused.id, TodoStatus::Paused)?;
        repo.transition(&review.id, TodoStatus::Running)?;
        repo.transition(&review.id, TodoStatus::Review)?;
        repo.transition(&merged.id, TodoStatus::Running)?;
        repo.transition(&merged.id, TodoStatus::Review)?;
        repo.transition(&merged.id, TodoStatus::Merged)?;

        assert_eq!(repo.requeue_running()?, 1, "只应改掉唯一一条 running");

        assert_eq!(
            repo.get(&queued.id)?.map(|row| row.status),
            Some(TodoStatus::Queued)
        );
        assert_eq!(
            repo.get(&running.id)?.map(|row| row.status),
            Some(TodoStatus::Queued),
            "running 必须退回 queued"
        );
        assert_eq!(
            repo.get(&paused.id)?.map(|row| row.status),
            Some(TodoStatus::Paused),
            "paused 不能被重启恢复顺手放出来"
        );
        assert_eq!(
            repo.get(&review.id)?.map(|row| row.status),
            Some(TodoStatus::Review)
        );
        assert_eq!(
            repo.get(&merged.id)?.map(|row| row.status),
            Some(TodoStatus::Merged)
        );

        assert_eq!(repo.requeue_running()?, 0, "没有 running 时是幂等的");
        Ok(())
    }
}
