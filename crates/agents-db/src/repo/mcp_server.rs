//! MCP Server 仓储（按 Agent 维度管理）。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::McpServer;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str =
    "id, agent_id, name, transport, command, args_json, env_json, url, enabled, source";

fn map_row(row: &Row<'_>) -> DbResult<McpServer> {
    Ok(McpServer {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        name: row.get(2)?,
        transport: row.get(3)?,
        command: row.get(4)?,
        args_json: row.get(5)?,
        env_json: row.get(6)?,
        url: row.get(7)?,
        enabled: row.get(8)?,
        source: row.get(9)?,
    })
}

/// `mcp_servers` 表的读写入口。同一 `(agent_id, name)` 只有一行。
pub struct McpServerRepo {
    db: Db,
}

impl McpServerRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入；同名同 Agent 会返回唯一约束错误。
    pub fn insert(&self, server: &McpServer) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO mcp_servers
                     (id, agent_id, name, transport, command, args_json, env_json, url, enabled, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    server.id,
                    server.agent_id,
                    server.name,
                    server.transport,
                    server.command,
                    server.args_json,
                    server.env_json,
                    server.url,
                    server.enabled,
                    server.source,
                ],
            )?;
            Ok(())
        })
    }

    /// 「安装/更新」语义：同名同 Agent 覆盖配置，保留原 id。
    pub fn upsert(&self, server: &McpServer) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO mcp_servers
                     (id, agent_id, name, transport, command, args_json, env_json, url, enabled, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (agent_id, name) DO UPDATE SET
                     transport = excluded.transport,
                     command = excluded.command,
                     args_json = excluded.args_json,
                     env_json = excluded.env_json,
                     url = excluded.url,
                     enabled = excluded.enabled,
                     source = excluded.source",
                params![
                    server.id,
                    server.agent_id,
                    server.name,
                    server.transport,
                    server.command,
                    server.args_json,
                    server.env_json,
                    server.url,
                    server.enabled,
                    server.source,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<McpServer>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM mcp_servers WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按 `(agent_id, name)` 取。
    pub fn get_by_agent_name(&self, agent_id: &str, name: &str) -> DbResult<Option<McpServer>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM mcp_servers WHERE agent_id = ?1 AND name = ?2"),
                params![agent_id, name],
                map_row,
            )
        })
    }

    /// 分页列出某个 Agent 的 MCP Server。
    pub fn list_by_agent(
        &self,
        agent_id: &str,
        offset: i64,
        limit: i64,
    ) -> DbResult<Vec<McpServer>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM mcp_servers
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
                "UPDATE mcp_servers SET enabled = ?2 WHERE id = ?1",
                params![id, enabled],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 某个 Agent 的 MCP Server 数量。
    pub fn count_by_agent(&self, agent_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM mcp_servers WHERE agent_id = ?1",
                params![agent_id],
            )
        })
    }
}
