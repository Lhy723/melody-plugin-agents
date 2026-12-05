//! 标签仓储（标签定义 + 会话多对多关联）。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::{Session, Tag};
use crate::repo::session::{map_row as map_session_row, COLUMNS as SESSION_COLUMNS};
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, name, created_at";

fn map_row(row: &Row<'_>) -> DbResult<Tag> {
    Ok(Tag {
        id: row.get(0)?,
        name: row.get(1)?,
        created_at: row.get(2)?,
    })
}

/// `tags` 与 `session_tags` 的读写入口。
pub struct TagRepo {
    db: Db,
}

impl TagRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 新建标签；同名会返回唯一约束错误（由调用方决定是报错还是改用
    /// [`TagRepo::get_by_name`] 复用已有标签）。
    pub fn insert(&self, tag: &Tag) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO tags (id, name, created_at) VALUES (?1, ?2, ?3)",
                params![tag.id, tag.name, tag.created_at],
            )?;
            Ok(())
        })
    }

    /// 按 id 取标签。
    pub fn get(&self, id: &str) -> DbResult<Option<Tag>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM tags WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按名字取标签。
    pub fn get_by_name(&self, name: &str) -> DbResult<Option<Tag>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM tags WHERE name = ?1"),
                params![name],
                map_row,
            )
        })
    }

    /// 「取已有的，没有就建」——标签胶囊输入框的标准动作。
    ///
    /// 走 IMMEDIATE 事务：两个输入框同时提交同名标签时，后到的那个会先排队，
    /// 拿到锁后读到已存在的行，而不是撞 UNIQUE 约束。
    pub fn get_or_create(&self, name: &str) -> DbResult<Tag> {
        self.db.with_tx_immediate(|tx| {
            if let Some(existing) = query_optional(
                tx,
                &format!("SELECT {COLUMNS} FROM tags WHERE name = ?1"),
                params![name],
                map_row,
            )? {
                return Ok(existing);
            }
            let tag = Tag::new(name);
            execute(
                tx,
                "INSERT INTO tags (id, name, created_at) VALUES (?1, ?2, ?3)",
                params![tag.id, tag.name, tag.created_at],
            )?;
            Ok(tag)
        })
    }

    /// 分页列出标签（按名字排序，方便做胶囊列表）。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<Tag>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM tags
                     ORDER BY name ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 重命名标签（同名冲突会返回唯一约束错误）。
    pub fn rename(&self, id: &str, name: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE tags SET name = ?2 WHERE id = ?1",
                params![id, name],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除标签（`session_tags` 里的关联按外键级联清理）。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM tags WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 给会话打标签；重复打同一个标签是幂等的（返回 `false`）。
    pub fn attach(&self, session_id: &str, tag_id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "INSERT OR IGNORE INTO session_tags (session_id, tag_id) VALUES (?1, ?2)",
                params![session_id, tag_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 摘掉标签；关联不存在返回 `false`。
    pub fn detach(&self, session_id: &str, tag_id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "DELETE FROM session_tags WHERE session_id = ?1 AND tag_id = ?2",
                params![session_id, tag_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 某个会话的全部标签。
    pub fn list_of_session(&self, session_id: &str) -> DbResult<Vec<Tag>> {
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM tags
                     JOIN session_tags ON session_tags.tag_id = tags.id
                     WHERE session_tags.session_id = ?1
                     ORDER BY tags.name ASC"
                ),
                params![session_id],
                map_row,
            )
        })
    }

    /// 按标签过滤会话（会话树左侧点胶囊时用），按最后活动时间倒序。
    pub fn list_sessions_with_tag(
        &self,
        tag_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<Session>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions
                     JOIN session_tags ON session_tags.session_id = sessions.id
                     WHERE session_tags.tag_id = ?1
                     ORDER BY sessions.updated_at DESC, sessions.id DESC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![tag_id, limit, offset],
                map_session_row,
            )
        })
    }

    /// 带某个标签的会话数。
    pub fn count_sessions_with_tag(&self, tag_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM session_tags WHERE tag_id = ?1",
                params![tag_id],
            )
        })
    }

    /// 标签总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM tags", []))
    }
}
