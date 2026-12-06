//! 仓储层：每个实体一个 `*Repo`，把 SQL 关在这一层里。
//!
//! 统一约定：
//!
//! - 列表方法签名一律 `(&self, …, offset: i64, limit: i64)`，参数经
//!   [`crate::checked_paging`] 校验，禁止「一次拉全表」；
//! - 排序一律显式写第二排序键（`id`/`rowid`），否则同值行在分页边界上会重复或漏；
//! - 写方法返回 `bool` 表示「是否真的动到了行」，`false` 通常等于 id 不存在；
//! - 仓储方法内部**不嵌套**调用其它仓储方法（[`crate::Db`] 的锁不可重入）。

mod automation;
mod automation_run;
mod custom_agent;
mod delegation;
mod mcp_server;
mod message;
mod repo_connection;
mod session;
mod skill;
mod sync_config;
mod tag;
mod todo;
mod token_usage;
mod workspace;

pub use automation::AutomationRepo;
pub use automation_run::AutomationRunRepo;
pub use custom_agent::CustomAgentRepo;
pub use delegation::DelegationRepo;
pub use mcp_server::McpServerRepo;
pub use message::MessageRepo;
pub use repo_connection::RepoConnectionRepo;
pub use session::SessionRepo;
pub use skill::SkillRepo;
pub use sync_config::SyncConfigRepo;
pub use tag::TagRepo;
pub use todo::TodoRepo;
pub use token_usage::{TokenFilter, TokenUsageRepo};
pub use workspace::WorkspaceRepo;

use rusqlite::{Connection, Params, Row};

use crate::error::DbResult;

/// 查询并映射第一行；没有行时返回 `None`。
pub(crate) fn query_optional<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl Fn(&Row<'_>) -> DbResult<T>,
) -> DbResult<Option<T>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params)?;
    match rows.next()? {
        Some(row) => Ok(Some(map(row)?)),
        None => Ok(None),
    }
}

/// 查询并映射全部行（分页由 SQL 的 `LIMIT/OFFSET` 负责）。
pub(crate) fn query_all<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl Fn(&Row<'_>) -> DbResult<T>,
) -> DbResult<Vec<T>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map(row)?);
    }
    Ok(out)
}

/// 查询单行单列的 `i64`（`COUNT(*)`、`SUM(...)` 之类，SQL 里请写 `COALESCE`）。
pub(crate) fn query_i64(conn: &Connection, sql: &str, params: impl Params) -> DbResult<i64> {
    Ok(conn.query_row(sql, params, |row| row.get(0))?)
}

/// 执行写语句，返回影响行数。
pub(crate) fn execute(conn: &Connection, sql: &str, params: impl Params) -> DbResult<usize> {
    Ok(conn.execute(sql, params)?)
}

/// 把库里的 TEXT 还原成枚举，失败时给出「哪个字段、什么值、合法值有哪些」。
pub(crate) fn parse_enum<T>(
    raw: String,
    field: &'static str,
    allowed: &'static str,
    parse: impl Fn(&str) -> Option<T>,
) -> DbResult<T> {
    match parse(&raw) {
        Some(value) => Ok(value),
        None => Err(crate::DbError::InvalidEnum {
            field,
            value: raw,
            allowed,
        }),
    }
}
