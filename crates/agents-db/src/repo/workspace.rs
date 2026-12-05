//! 工作区仓储。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::model::Workspace;
use crate::repo::{execute, query_all, query_i64, query_optional};
use crate::util::{checked_paging, now_ms};
use crate::Db;

const COLUMNS: &str =
    "id, name, root_path, default_agent, split_ratio, bottom_ratio, open_tabs_json, updated_at";

fn map_row(row: &Row<'_>) -> DbResult<Workspace> {
    Ok(Workspace {
        id: row.get(0)?,
        name: row.get(1)?,
        root_path: row.get(2)?,
        default_agent: row.get(3)?,
        split_ratio: row.get(4)?,
        bottom_ratio: row.get(5)?,
        open_tabs_json: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// `workspaces` 表的读写入口。
pub struct WorkspaceRepo {
    db: Db,
}

impl WorkspaceRepo {
    /// 绑定一个数据库句柄（`Db` 是 `Clone` 的，仓储之间各自持有克隆即可）。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入工作区；`root_path` 重复会返回唯一约束错误。
    pub fn insert(&self, workspace: &Workspace) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO workspaces
                     (id, name, root_path, default_agent, split_ratio, bottom_ratio, open_tabs_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    workspace.id,
                    workspace.name,
                    workspace.root_path,
                    workspace.default_agent,
                    workspace.split_ratio,
                    workspace.bottom_ratio,
                    workspace.open_tabs_json,
                    workspace.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按 id 取工作区。
    pub fn get(&self, id: &str) -> DbResult<Option<Workspace>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM workspaces WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 按根目录取工作区（导入目录时用来判重）。
    pub fn get_by_root_path(&self, root_path: &str) -> DbResult<Option<Workspace>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM workspaces WHERE root_path = ?1"),
                params![root_path],
                map_row,
            )
        })
    }

    /// 分页列出工作区（按最后更新时间倒序）。
    pub fn list(&self, offset: i64, limit: i64) -> DbResult<Vec<Workspace>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM workspaces
                     ORDER BY updated_at DESC, id DESC
                     LIMIT ?1 OFFSET ?2"
                ),
                params![limit, offset],
                map_row,
            )
        })
    }

    /// 全量覆盖更新（id 不存在时返回 `false`）。
    pub fn update(&self, workspace: &Workspace) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE workspaces SET
                     name = ?2, root_path = ?3, default_agent = ?4, split_ratio = ?5,
                     bottom_ratio = ?6, open_tabs_json = ?7, updated_at = ?8
                 WHERE id = ?1",
                params![
                    workspace.id,
                    workspace.name,
                    workspace.root_path,
                    workspace.default_agent,
                    workspace.split_ratio,
                    workspace.bottom_ratio,
                    workspace.open_tabs_json,
                    workspace.updated_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 只更新三栏布局状态（UI 拖动分栏后调用，避免整行覆盖丢并发修改）。
    pub fn update_layout(
        &self,
        id: &str,
        split_ratio: Option<f64>,
        bottom_ratio: Option<f64>,
        open_tabs_json: Option<&str>,
    ) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE workspaces SET
                     split_ratio = ?2, bottom_ratio = ?3, open_tabs_json = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![id, split_ratio, bottom_ratio, open_tabs_json, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 只更新打开中的文件标签（`open_tabs_json`）。
    ///
    /// 与 [`WorkspaceRepo::update_layout`] 分开：那个函数会把三个列一起写，
    /// 传 `None` 等于把分栏比例清成 NULL。标签的增删不该顺手抹掉用户拖好的分栏。
    pub fn set_open_tabs(&self, id: &str, open_tabs_json: Option<&str>) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE workspaces SET open_tabs_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, open_tabs_json, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除工作区（会话/待办/自动化/用量按外键级联，仓库连接不受影响）。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM workspaces WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 工作区总数。
    pub fn count(&self) -> DbResult<i64> {
        self.db
            .with_conn(|conn| query_i64(conn, "SELECT COUNT(*) FROM workspaces", []))
    }
}
