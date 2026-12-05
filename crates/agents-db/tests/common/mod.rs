//! 集成测试共享夹具。
//!
//! 每个 `tests/*.rs` 都会各自链接一份本模块，因此某个文件用不到的辅助函数会触发
//! `dead_code`。这是测试夹具的常态（全项目 `-D warnings`），用模块级 allow 压掉。
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use agents_db::{
    Db, DbError, Message, MessageRepo, MessageRole, Session, SessionRepo, Workspace, WorkspaceRepo,
};
use tempfile::TempDir;

/// 一个建在临时目录里的文件数据库（走 WAL，行为与线上一致）。
pub struct Fixture {
    dir: TempDir,
    pub db: Db,
}

impl Fixture {
    /// 建库并跑完迁移。
    pub fn file() -> Result<Self, DbError> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(&dir.path().join("agents.db"))?;
        db.migrate()?;
        Ok(Self { dir, db })
    }

    /// 只建库、不迁移（迁移测试自己控制节奏）。
    pub fn blank_file() -> Result<Self, DbError> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(&dir.path().join("agents.db"))?;
        Ok(Self { dir, db })
    }

    /// 库文件路径。
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("agents.db")
    }

    /// 临时目录路径。
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
}

/// 内存库（不测 WAL/并发时用，快）。
pub fn memory_db() -> Result<Db, DbError> {
    let db = Db::open_in_memory()?;
    db.migrate()?;
    Ok(db)
}

/// 建一个工作区 + 一个会话，返回 `(workspace, session)`。
pub fn seed(db: &Db, title: &str) -> Result<(Workspace, Session), DbError> {
    let workspaces = WorkspaceRepo::new(db.clone());
    let sessions = SessionRepo::new(db.clone());
    let workspace = Workspace::new("示例工作区", format!("/tmp/{}", agents_db::new_id()));
    workspaces.insert(&workspace)?;
    let session = Session::new(workspace.id.clone(), "claude-code", title);
    sessions.insert(&session)?;
    Ok((workspace, session))
}

/// 往会话里插一条消息。
pub fn insert_message(db: &Db, session: &Session, content: &str) -> Result<Message, DbError> {
    let messages = MessageRepo::new(db.clone());
    let message = Message::new(session.id.clone(), MessageRole::User, content);
    messages.insert(&message)?;
    Ok(message)
}

/// 断言结果是唯一约束冲突。
pub fn expect_unique_violation<T>(
    result: Result<T, DbError>,
) -> Result<(), Box<dyn std::error::Error>> {
    match result {
        Ok(_) => Err("期望唯一约束冲突，实际写入成功".into()),
        Err(DbError::Sqlite(error)) if error.to_string().contains("UNIQUE") => Ok(()),
        Err(other) => Err(format!("期望 UNIQUE 约束冲突，实际错误：{other}").into()),
    }
}

/// 断言结果是外键约束冲突。
pub fn expect_foreign_key_violation<T>(
    result: Result<T, DbError>,
) -> Result<(), Box<dyn std::error::Error>> {
    match result {
        Ok(_) => Err("期望外键约束冲突，实际写入成功".into()),
        Err(DbError::Sqlite(error)) if error.to_string().contains("FOREIGN KEY") => Ok(()),
        Err(other) => Err(format!("期望 FOREIGN KEY 冲突，实际错误：{other}").into()),
    }
}

/// 断言状态机拒绝了流转。
pub fn expect_invalid_transition<T>(
    result: Result<T, DbError>,
) -> Result<(), Box<dyn std::error::Error>> {
    match result {
        Err(DbError::InvalidTransition { .. }) => Ok(()),
        Ok(_) => Err("期望状态机拒绝流转，实际成功".into()),
        Err(other) => Err(format!("期望 InvalidTransition，实际错误：{other}").into()),
    }
}
