//! `melody.agents` 的 sidecar 主进程（集成层）。
//!
//! 这一层不实现任何领域能力，只做四件事：
//!
//! 1. **协议循环**：stdin 读 NDJSON 帧、stdout 写协议帧（`frame` + `sink`）；
//! 2. **状态机**：把宿主事件喂给 `agents-ui`，拿回 `Effect` 并异步执行（`app` +
//!    `effects`）；
//! 3. **能力编排**：把 `agents-db` / `agents-acp` / `agents-git` / `agents-runtime`
//!    接到同一份状态上（`adapters`、`acp_manager`、`pty`、`bridge_server`）；
//! 4. **进程生命周期**：本地桥接端口文件、子进程组回收、2 秒优雅停机
//!    （`shutdown`）。
//!
//! # 红线
//!
//! - `stdout` 上只有协议帧，诊断日志一律 `stderr`；
//! - 零 `unsafe`、零 `unwrap` / `expect`（含测试）；
//! - 零颜色字面量（颜色只能来自 `agents-ui` 的 `ColorToken`）；
//! - 所有数据库写入走 `spawn_blocking`（`Db` 内部是 `std::sync::Mutex`，
//!   在 tokio worker 上直接调用会阻塞调度器）。

#![forbid(unsafe_code)]

pub mod acp_manager;
pub mod adapters;
pub mod app;
pub mod bridge_server;
pub mod browser_session;
pub mod bus;
pub mod convert;
pub mod cron;
pub mod delegations;
pub mod effects;
pub mod env;
pub mod exports;
pub mod file_tabs;
pub mod files;
pub mod mcp_session;
pub mod open_files;
pub mod paths;
pub mod pty;
pub mod settings;
pub mod shutdown;
pub mod sink;
pub mod status;
pub mod store;
pub mod windows;

#[cfg(test)]
pub mod test_support;

use agents_db::Db;

/// 在阻塞线程池里执行一段数据库/文件 IO。
///
/// 统一入口的意义：所有调用点都显式承认「这是一次阻塞操作」，而不是在异步
/// 函数里不小心直接调 `Db`。
pub async fn blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(format!("后台任务异常退出：{error}")),
    }
}

/// 同 [`blocking`]，但保留 `agents-runtime` 的错误类型（适配器实现 runtime 端口用）。
pub async fn blocking_rt<T, F>(work: F) -> agents_runtime::RuntimeResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> agents_runtime::RuntimeResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(agents_runtime::RuntimeError::todo(format!(
            "后台任务异常退出：{error}"
        ))),
    }
}

/// 打开（必要时创建）数据库并跑迁移。
pub fn open_database(path: &std::path::Path) -> Result<Db, String> {
    let db = Db::open(path).map_err(|error| format!("打开数据库失败：{error}"))?;
    db.migrate()
        .map_err(|error| format!("数据库迁移失败：{error}"))?;
    Ok(db)
}
