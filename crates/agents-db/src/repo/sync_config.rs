//! WebDAV / 加密备份同步配置仓储。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::SyncConfig;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

const COLUMNS: &str = "id, provider, url, username, secret_ref, last_sync_at, metadata_json";

fn map_row(row: &Row<'_>) -> DbResult<SyncConfig> {
    Ok(SyncConfig {
        id: row.get(0)?,
        provider: row.get(1)?,
        url: row.get(2)?,
        username: row.get(3)?,
        secret_ref: row.get(4)?,
        last_sync_at: row.get(5)?,
        metadata_json: row.get(6)?,
    })
}

/// `sync_configs` 表的读写入口。
pub struct SyncConfigRepo {
    db: Db,
}

impl SyncConfigRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入配置；`(provider, url)` 重复会返回唯一约束错误。
    pub fn insert(&self, config: &SyncConfig) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO sync_configs
                     (id, provider, url, username, secret_ref, last_sync_at, metadata_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    config.id,
                    config.provider,
                    config.url,
                    config.username,
                    config.secret_ref,
                    config.last_sync_at,
                    config.metadata_json,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取。
    pub fn get(&self, id: &str) -> DbResult<Option<SyncConfig>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM sync_configs WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按 `(provider, url)` 取。
    pub fn get_by_provider_url(&self, provider: &str, url: &str) -> DbResult<Option<SyncConfig>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM sync_configs WHERE provider = ?1 AND url = ?2"),
                params![provider, url],
                map_row,
            )
        })
    }

    /// 分页列出全部同步配置。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<SyncConfig>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM sync_configs
                     ORDER BY provider ASC, url ASC, id ASC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新。
    pub fn update(&self, config: &SyncConfig) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sync_configs SET
                     provider = ?2, url = ?3, username = ?4, secret_ref = ?5,
                     last_sync_at = ?6, metadata_json = ?7
                 WHERE id = ?1",
                params![
                    config.id,
                    config.provider,
                    config.url,
                    config.username,
                    config.secret_ref,
                    config.last_sync_at,
                    config.metadata_json,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 记录一次同步完成时间（同步器跑完后调用）。
    pub fn mark_synced(&self, id: &str, last_sync_at: i64) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE sync_configs SET last_sync_at = ?2 WHERE id = ?1",
                params![id, last_sync_at],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除配置。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM sync_configs WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM sync_configs", []))
    }
}
