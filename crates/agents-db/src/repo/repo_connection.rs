//! 仓库连接仓储（GitHub / GitLab / Gitea / Forgejo）。
//!
//! 这张表刻意**不挂工作区外键**：仓库绑定是账号级配置，跨工作区复用，
//! 删工作区不该把它一起带走。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::RepoConnection;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, provider, base_url, token_ref, owner, repo, created_at";

fn map_row(row: &Row<'_>) -> DbResult<RepoConnection> {
    Ok(RepoConnection {
        id: row.get(0)?,
        provider: row.get(1)?,
        base_url: row.get(2)?,
        token_ref: row.get(3)?,
        owner: row.get(4)?,
        repo: row.get(5)?,
        created_at: row.get(6)?,
    })
}

/// `repo_connections` 表的读写入口。
pub struct RepoConnectionRepo {
    db: Db,
}

impl RepoConnectionRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入绑定；`(provider, base_url, owner, repo)` 重复会返回唯一约束错误。
    pub fn insert(&self, connection: &RepoConnection) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO repo_connections
                     (id, provider, base_url, token_ref, owner, repo, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    connection.id,
                    connection.provider,
                    connection.base_url,
                    connection.token_ref,
                    connection.owner,
                    connection.repo,
                    connection.created_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<RepoConnection>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM repo_connections WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按「平台 + 实例 + owner + repo」取（面板打开时的定点查询）。
    pub fn get_by_binding(
        &self,
        provider: &str,
        base_url: &str,
        owner: &str,
        repo: &str,
    ) -> DbResult<Option<RepoConnection>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM repo_connections
                     WHERE provider = ?1 AND base_url = ?2 AND owner = ?3 AND repo = ?4"
                ),
                params![provider, base_url, owner, repo],
                map_row,
            )
        })
    }

    /// 分页列出全部绑定。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<RepoConnection>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM repo_connections
                     ORDER BY provider ASC, owner ASC, repo ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 更新绑定（换 token 引用、改地址）。
    pub fn update(&self, connection: &RepoConnection) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE repo_connections SET
                     provider = ?2, base_url = ?3, token_ref = ?4, owner = ?5, repo = ?6,
                     created_at = ?7
                 WHERE id = ?1",
                params![
                    connection.id,
                    connection.provider,
                    connection.base_url,
                    connection.token_ref,
                    connection.owner,
                    connection.repo,
                    connection.created_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除绑定。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "DELETE FROM repo_connections WHERE id = ?1",
                params![id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM repo_connections", []))
    }
}
