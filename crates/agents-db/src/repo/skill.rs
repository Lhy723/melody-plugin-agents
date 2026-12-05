//! Skill 仓储（按 Agent 维度管理）。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::Skill;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, agent_id, name, source, path, version, enabled, installed_at";

fn map_row(row: &Row<'_>) -> DbResult<Skill> {
    Ok(Skill {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        name: row.get(2)?,
        source: row.get(3)?,
        path: row.get(4)?,
        version: row.get(5)?,
        enabled: row.get(6)?,
        installed_at: row.get(7)?,
    })
}

/// `skills` 表的读写入口。同一 `(agent_id, name)` 只有一行。
pub struct SkillRepo {
    db: Db,
}

impl SkillRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入；同名同 Agent 会返回唯一约束错误。
    pub fn insert(&self, skill: &Skill) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO skills (id, agent_id, name, source, path, version, enabled, installed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    skill.id,
                    skill.agent_id,
                    skill.name,
                    skill.source,
                    skill.path,
                    skill.version,
                    skill.enabled,
                    skill.installed_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 「安装/升级」语义：同名同 Agent 覆盖来源、路径、版本、启用状态与安装时间，
    /// 但**保留原来的 id**（下游可能有引用）。
    pub fn upsert(&self, skill: &Skill) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO skills (id, agent_id, name, source, path, version, enabled, installed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (agent_id, name) DO UPDATE SET
                     source = excluded.source,
                     path = excluded.path,
                     version = excluded.version,
                     enabled = excluded.enabled,
                     installed_at = excluded.installed_at",
                params![
                    skill.id,
                    skill.agent_id,
                    skill.name,
                    skill.source,
                    skill.path,
                    skill.version,
                    skill.enabled,
                    skill.installed_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<Skill>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM skills WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按 `(agent_id, name)` 取。
    pub fn get_by_agent_name(&self, agent_id: &str, name: &str) -> DbResult<Option<Skill>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM skills WHERE agent_id = ?1 AND name = ?2"),
                params![agent_id, name],
                map_row,
            )
        })
    }

    /// 分页列出某个 Agent 的 Skill。
    pub fn list_by_agent(&self, agent_id: &str, offset: i64, limit: i64) -> DbResult<Vec<Skill>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM skills
                     WHERE agent_id = ?1
                     ORDER BY name ASC, id ASC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![agent_id, limit, offset],
                map_row,
            )
        })
    }

    /// 启用 / 停用。
    pub fn set_enabled(&self, id: &str, enabled: bool) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE skills SET enabled = ?2 WHERE id = ?1",
                params![id, enabled],
            )?;
            Ok(changed > 0)
        })
    }

    /// 卸载。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM skills WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 某个 Agent 的 Skill 数量。
    pub fn count_by_agent(&self, agent_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM skills WHERE agent_id = ?1",
                params![agent_id],
            )
        })
    }
}
