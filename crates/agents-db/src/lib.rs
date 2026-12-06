//! `melody.agents` 的存储层：SQLite（WAL + FTS5）终态 Schema、原子迁移与仓储。
//!
//! 这一层只做三件事：
//!
//! 1. **连接与运行时参数**：[`Db::open`] / [`Db::open_in_memory`] 建连接，并强制
//!    `journal_mode = WAL`、`foreign_keys = ON`、`busy_timeout = 5000`；
//! 2. **迁移**：[`Db::migrate`] 把 14 张业务表 + `schema_migrations` 一次建齐，
//!    幂等且原子（详见 [`schema`] 的模块文档）；
//! 3. **仓储**：每个实体一个 `*Repo`，列表查询一律分页，消息检索走 FTS5。
//!
//! 它不解析业务 JSON（`*_json` 列原样存取）、不调度、不打印日志。
//!
//! # 用法
//!
//! ```no_run
//! use agents_db::{Db, DbError, MessageRepo, MessageRole, SessionRepo, Session, Workspace, WorkspaceRepo};
//!
//! # fn main() -> Result<(), DbError> {
//! let db = Db::open(std::path::Path::new("/tmp/agents.db"))?;
//! db.migrate()?;
//!
//! let workspaces = WorkspaceRepo::new(db.clone());
//! let sessions = SessionRepo::new(db.clone());
//! let messages = MessageRepo::new(db.clone());
//!
//! let workspace = Workspace::new("melody-alpha", "/Users/me/Project/melody-alpha");
//! workspaces.insert(&workspace)?;
//! let session = Session::new(workspace.id.clone(), "claude-code", "修一下登录崩溃");
//! sessions.insert(&session)?;
//! messages.insert(&agents_db::Message::new(
//!     session.id.clone(),
//!     MessageRole::User,
//!     "登录页点提交没有任何反应",
//! ))?;
//!
//! for hit in messages.search("登录", 10)? {
//!     println!("{} -> {}", hit.title, hit.snippet);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # 并发模型
//!
//! [`Db`] 是 `Arc<Mutex<Connection>>` 的薄封装，`Clone` 之后各线程共用**同一条**
//! 连接（SQLite 连接不是 `Sync`，复用一条连接最省心，也避免每个事务都重新挂
//! 自定义函数）。跨进程/跨 `Db` 实例的并发由 WAL + `busy_timeout` 兜住。
//!
//! 代价是**不可重入**：在 [`Db::with_conn`] / [`Db::with_tx`] 的闭包里再调用任何
//! 会加锁的方法（包括所有仓储方法）都会自锁死。仓储实现都遵守这条约束，调用方
//! 也请在一个闭包里把要做的 SQL 一次做完。
//!
//! # 红线
//!
//! 零 `unsafe`、零 `unwrap` / `expect`（含测试）、错误一律 [`DbError`] 中文描述。

#![forbid(unsafe_code)]

mod error;
pub mod fts;
pub mod model;
mod repo;
pub mod schema;
mod util;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::functions::FunctionFlags;
use rusqlite::Connection;

pub use error::{DbError, DbResult};
pub use fts::{cjk_split, SNIPPET_CLOSE, SNIPPET_ELLIPSIS, SNIPPET_OPEN, SNIPPET_TOKENS};
pub use model::{
    Automation, AutomationRun, CustomAgent, Delegation, McpServer, Message, MessageRole,
    RepoConnection, SearchHit, Session, SessionStatus, Skill, SyncConfig, Tag, Todo, TodoStatus,
    TokenSummary, TokenUsage, UsageBucket, Workspace,
};
pub use repo::{
    AutomationRepo, AutomationRunRepo, CustomAgentRepo, DelegationRepo, McpServerRepo, MessageRepo,
    RepoConnectionRepo, SessionRepo, SkillRepo, SyncConfigRepo, TagRepo, TodoRepo, TokenFilter,
    TokenUsageRepo, WorkspaceRepo,
};
pub use schema::{Migration, BUSINESS_TABLES, LATEST_VERSION, MIGRATIONS};
pub use util::{
    checked_paging, date_key, date_key_to_day_start, day_start_ms, new_id, now_ms, DAY_MS,
    MAX_PAGE_LIMIT,
};

/// 写锁等待上限（毫秒）。
///
/// 5 秒足够覆盖「另一个连接正在提交一个稍大的事务」，又不会让 UI 线程无限期挂住：
/// 超过就报 `database is locked`，由 daemon 转成可重试的错误提示。
pub const BUSY_TIMEOUT_MS: i64 = 5_000;

/// 自定义 SQL 函数名：把文本整理成「每个 CJK 字符一个 token」的索引形态。
///
/// FTS 触发器在 SQL 里要调用它，所以它必须注册在**每一条**会写 `messages` /
/// `sessions` 的连接上。本 crate 在 [`Db::open`] / [`Db::open_in_memory`] 里自动注册；
/// 如果有工具（迁移脚本、sqlite3 CLI、别的 crate 直接 `rusqlite::Connection::open`）
/// 绕过 [`Db`] 写这两张表，必须自己 `create_scalar_function("agents_cjk_split", 1, ..)`
/// 注册同名函数，否则触发 `no such function: agents_cjk_split`。
pub const CJK_SPLIT_FUNCTION: &str = "agents_cjk_split";

/// 一个已打开的数据库（可 `Clone`，克隆体共享同一条连接）。
#[derive(Debug, Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    path: Option<Arc<PathBuf>>,
}

impl Db {
    /// 打开（或创建）磁盘数据库，必要时自动创建父目录。
    ///
    /// 只建连接、设参数，**不**跑迁移：调用方应当紧接着调用 [`Db::migrate`]。
    /// 分开是为了让「只想读备份副本」这种场景能跳过 DDL。
    pub fn open(path: &Path) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        configure(&conn, true)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Some(Arc::new(path.to_path_buf())),
        })
    }

    /// 打开内存数据库（测试与临时计算用；不支持 WAL，也不跨连接共享）。
    pub fn open_in_memory() -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        configure(&conn, false)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: None,
        })
    }

    /// 应用所有未执行的迁移（幂等、原子）。
    pub fn migrate(&self) -> DbResult<()> {
        schema::migrate(self)
    }

    /// 借连接执行一段只读/单语句逻辑。
    ///
    /// 闭包里**不要**再调用本 `Db` 的任何加锁方法（会死锁），需要多条语句时用
    /// [`Db::with_tx`]。
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> DbResult<T>) -> DbResult<T> {
        let guard = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        f(&guard)
    }

    /// 在一个事务里执行 `f`：`Ok` 提交、`Err` 回滚（`Transaction` 的 Drop 兜底）。
    ///
    /// 默认是 DEFERRED：第一条写语句才取写锁。适合「纯写入」或「先写后读」。
    /// 需要「先读后写」的临界区请用 [`Db::with_tx_immediate`]。
    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> DbResult<T>,
    ) -> DbResult<T> {
        self.run_tx(rusqlite::TransactionBehavior::Deferred, f)
    }

    /// 在一个 **IMMEDIATE** 事务里执行 `f`：进入即取写锁。
    ///
    /// 「先读状态、再按状态写」的逻辑必须走这里：DEFERRED 事务的读发生在取写锁
    /// 之前，两个并发 worker 会读到同一个旧状态，然后各写一次（丢更新）。IMMEDIATE
    /// 会让后到的事务在 BEGIN 处就排队，拿到锁时读到的已经是最新状态。
    pub fn with_tx_immediate<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> DbResult<T>,
    ) -> DbResult<T> {
        self.run_tx(rusqlite::TransactionBehavior::Immediate, f)
    }

    /// 事务执行器：`with_tx` / `with_tx_immediate` 的公共实现。
    fn run_tx<T>(
        &self,
        behavior: rusqlite::TransactionBehavior,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> DbResult<T>,
    ) -> DbResult<T> {
        let mut guard = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let transaction = guard.transaction_with_behavior(behavior)?;
        let value = f(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    /// 用 SQLite 在线备份 API 把当前库整份写到一个新文件。
    ///
    /// 与 `cp agents.db` 的区别：在线备份会把 WAL 里未合并的页一起复制，并对源库
    /// 加读锁保证一致性；目标文件是**自洽**的单个 `.db`，可以直接被别人打开。
    /// 目标已存在时会被覆盖。
    ///
    /// 备份失败（目标不可写、源库长时间被占）返回 [`DbError::Sqlite`] /
    /// [`DbError::Io`]，不会留下「半个可用的备份」这种状态。
    pub fn backup_to(&self, path: &Path) -> DbResult<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let guard = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut target = Connection::open(path)?;
        {
            let backup = rusqlite::backup::Backup::new(&guard, &mut target)?;
            backup.run_to_completion(
                256,
                std::time::Duration::from_millis(5),
                rusqlite::backup::NO_PROGRESS,
            )?;
        }
        // 目标文件若是上一次备份留下的 WAL 库，内容可能还在 -wal 里；收回主库，
        // 保证「拷走这一个文件」就是完整备份。
        let _mode: String =
            target.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
        Ok(())
    }

    /// 数据库文件路径（内存库返回 `None`）。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref().map(PathBuf::as_path)
    }
}

/// 连接级参数：每条新连接都必须重设（SQLite 的这些开关不写进库文件）。
fn configure(conn: &Connection, wal: bool) -> DbResult<()> {
    if wal {
        // journal_mode 会返回一行（实际生效的模式），所以用 query_row 而不是
        // pragma_update（后者对「有返回行」的 PRAGMA 会报 ExecuteReturnedResults）。
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::WalUnavailable { mode });
        }
    }
    // 外键默认关闭，且是连接级开关：不开的话 ON DELETE CASCADE 全是摆设。
    conn.pragma_update(None, "foreign_keys", true)?;
    // 并发写等待上限：后到的写事务等锁，而不是立刻抛 database is locked。
    conn.busy_timeout(std::time::Duration::from_millis(
        u64::try_from(BUSY_TIMEOUT_MS).unwrap_or(5_000),
    ))?;
    // WAL + NORMAL：进程崩溃不丢已提交事务，只有掉电可能回滚最后几条。
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    register_functions(conn)?;
    Ok(())
}

/// 注册 SQL 侧的辅助函数。
fn register_functions(conn: &Connection) -> DbResult<()> {
    conn.create_scalar_function(
        CJK_SPLIT_FUNCTION,
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let text: String = ctx.get(0)?;
            Ok(cjk_split(&text))
        },
    )?;
    Ok(())
}
