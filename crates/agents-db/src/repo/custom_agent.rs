//! 自定义 ACP Agent 仓储。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::CustomAgent;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

const COLUMNS: &str =
    "id, name, command, args_json, env_json, distribution_json, created_at, updated_at";

fn map_row(row: &Row<'_>) -> DbResult<CustomAgent> {
    Ok(CustomAgent {
        id: row.get(0)?,
        name: row.get(1)?,
        command: row.get(2)?,
        args_json: row.get(3)?,
        env_json: row.get(4)?,
        distribution_json: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// `custom_agents` 表的读写入口。
pub struct CustomAgentRepo {
    db: Db,
}

impl CustomAgentRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入自定义 Agent。
    pub fn insert(&self, agent: &CustomAgent) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO custom_agents
                     (id, name, command, args_json, env_json, distribution_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    agent.id,
                    agent.name,
                    agent.command,
                    agent.args_json,
                    agent.env_json,
                    agent.distribution_json,
                    agent.created_at,
                    agent.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<CustomAgent>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM custom_agents WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按展示名取（名字不唯一，取最早创建的一条，供「按名字启动」的旧配置兜底）。
    pub fn get_by_name(&self, name: &str) -> DbResult<Option<CustomAgent>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM custom_agents
                     WHERE name = ?1
                     ORDER BY created_at ASC, id ASC
                     LIMIT 1"
                ),
                params![name],
                map_row,
            )
        })
    }

    /// 分页列出。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<CustomAgent>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM custom_agents
                     ORDER BY name ASC, created_at ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新（id 不存在返回 `false`）。
    pub fn update(&self, agent: &CustomAgent) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE custom_agents SET
                     name = ?2, command = ?3, args_json = ?4, env_json = ?5,
                     distribution_json = ?6, created_at = ?7, updated_at = ?8
                 WHERE id = ?1",
                params![
                    agent.id,
                    agent.name,
                    agent.command,
                    agent.args_json,
                    agent.env_json,
                    agent.distribution_json,
                    agent.created_at,
                    agent.updated_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 改最后更新时间（配置热更新后由 daemon 调用）。
    pub fn touch(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE custom_agents SET updated_at = ?2 WHERE id = ?1",
                params![id, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM custom_agents WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM custom_agents", []))
    }
}
