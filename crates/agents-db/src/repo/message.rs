//! 消息仓储，含 FTS5 全文检索。

use rusqlite::{params, Row};

use crate::error::DbResult;
use crate::fts::{
    build_match_query, tidy_snippet, SNIPPET_CLOSE, SNIPPET_ELLIPSIS, SNIPPET_OPEN, SNIPPET_TOKENS,
};
use crate::model::{Message, MessageRole, SearchHit};
use crate::repo::{execute, parse_enum, query_all, query_i64, query_optional};
use crate::util::checked_paging;
use crate::Db;

/// 单次检索最多返回的命中数（再大也只是让用户滚动更久，却拖慢首屏）。
pub const MAX_SEARCH_LIMIT: i64 = 200;

const COLUMNS: &str = "id, session_id, role, content_md, thinking_md, tool_calls_json, \
                       inline_diffs_json, ui_render_json, input_tokens, output_tokens, \
                       cache_read_tokens, created_at";

fn map_row(row: &Row<'_>) -> DbResult<Message> {
    Ok(Message {
        id: row.get(0)?,
        session_id: row.get(1)?,
        role: parse_enum(
            row.get(2)?,
            "messages.role",
            MessageRole::NAMES,
            MessageRole::parse,
        )?,
        content_md: row.get(3)?,
        thinking_md: row.get(4)?,
        tool_calls_json: row.get(5)?,
        inline_diffs_json: row.get(6)?,
        ui_render_json: row.get(7)?,
        input_tokens: row.get(8)?,
        output_tokens: row.get(9)?,
        cache_read_tokens: row.get(10)?,
        created_at: row.get(11)?,
    })
}

/// `messages` 表的读写入口。
///
/// 写入时 FTS 索引由触发器自动同步（见 [`crate::schema`]），因此本仓储不需要
/// 「写完再手工重建索引」这类补偿逻辑 —— 也就没有「索引和正文不一致」的窗口。
pub struct MessageRepo {
    db: Db,
}

impl MessageRepo {
    /// 绑定数据库句柄。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 插入消息（同时由触发器写入 FTS 索引）。
    pub fn insert(&self, message: &Message) -> DbResult<()> {
        self.db.with_conn(|conn| {
            execute(
                conn,
                "INSERT INTO messages
                     (id, session_id, role, content_md, thinking_md, tool_calls_json,
                      inline_diffs_json, ui_render_json, input_tokens, output_tokens,
                      cache_read_tokens, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    message.id,
                    message.session_id,
                    message.role.as_str(),
                    message.content_md,
                    message.thinking_md,
                    message.tool_calls_json,
                    message.inline_diffs_json,
                    message.ui_render_json,
                    message.input_tokens,
                    message.output_tokens,
                    message.cache_read_tokens,
                    message.created_at,
                ],
            )?;
            Ok(())
        })
    }

    /// 批量插入消息（单事务；空切片返回 0）。
    ///
    /// 导入历史会话时一次写几百条消息：逐条 `insert` 会各自取一次连接锁并各开
    /// 一个隐式事务，慢且可能留下「写了一半」的会话。这里整批在一个事务里，
    /// 任意一条失败（外键、唯一约束、类型）都会整体回滚。
    pub fn insert_many(&self, messages: &[Message]) -> DbResult<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        self.db.with_tx(|tx| {
            for message in messages {
                execute(
                    tx,
                    "INSERT INTO messages
                         (id, session_id, role, content_md, thinking_md, tool_calls_json,
                          inline_diffs_json, ui_render_json, input_tokens, output_tokens,
                          cache_read_tokens, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        message.id,
                        message.session_id,
                        message.role.as_str(),
                        message.content_md,
                        message.thinking_md,
                        message.tool_calls_json,
                        message.inline_diffs_json,
                        message.ui_render_json,
                        message.input_tokens,
                        message.output_tokens,
                        message.cache_read_tokens,
                        message.created_at,
                    ],
                )?;
            }
            Ok(messages.len())
        })
    }

    /// 按 id 取消息。
    pub fn get(&self, id: &str) -> DbResult<Option<Message>> {
        self.db.with_conn(|conn| {
            query_optional(
                conn,
                &format!("SELECT {COLUMNS} FROM messages WHERE id = ?1"),
                params![id],
                map_row,
            )
        })
    }

    /// 分页读取一个会话的消息（按创建时间正序，`rowid` 作为同毫秒的次序）。
    ///
    /// 用 `rowid` 而不是 `id` 做第二排序键：消息 id 是 uuid，字典序与写入顺序无关，
    /// 而 `rowid` 正是插入顺序。
    pub fn list_page(&self, session_id: &str, offset: i64, limit: i64) -> DbResult<Vec<Message>> {
        let (offset, limit) = checked_paging(offset, limit)?;
        self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM messages
                     WHERE session_id = ?1
                     ORDER BY created_at ASC, rowid ASC
                     LIMIT ?2 OFFSET ?3"
                ),
                params![session_id, limit, offset],
                map_row,
            )
        })
    }

    /// 最近 `limit` 条消息（按时间升序返回）。
    ///
    /// 续接种子用：只需要「最近 N 条」，不需要先 count 再算 offset。
    pub fn list_recent(&self, session_id: &str, limit: i64) -> DbResult<Vec<Message>> {
        let (_, limit) = checked_paging(0, limit)?;
        let mut messages = self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM messages
                     WHERE session_id = ?1
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?2"
                ),
                params![session_id, limit],
                map_row,
            )
        })?;
        messages.reverse();
        Ok(messages)
    }

    /// 读取截至某条消息（含）的最近 `limit` 条，按时间升序返回。
    ///
    /// 用于「加载更早消息 / 定位到某条消息」：锚点由 `(created_at, rowid)`
    /// 定位，与 [`Self::list_page`] 的排序键完全一致，因此窗口边界不会漂移。
    ///
    /// 契约：**锚点不存在、或不属于 `session_id` 时返回空 `Vec`**，不报错
    /// （调用方不需要区分「消息被删了」与「本来就没有更早的消息」）；
    /// `limit` 仍走 [`checked_paging`]，非法值返回 [`crate::DbError::InvalidPaging`]。
    pub fn list_through(
        &self,
        session_id: &str,
        message_id: &str,
        limit: i64,
    ) -> DbResult<Vec<Message>> {
        let (_, limit) = checked_paging(0, limit)?;
        let mut messages = self.db.with_conn(|conn| {
            query_all(
                conn,
                &format!(
                    "SELECT {COLUMNS} FROM messages
                     WHERE session_id = ?1
                       AND (created_at, rowid) <= (
                           SELECT created_at, rowid FROM messages
                           WHERE id = ?2 AND session_id = ?1
                       )
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?3"
                ),
                params![session_id, message_id, limit],
                map_row,
            )
        })?;
        // SQL 取的是「最近的 N 条」（倒序），对外一律升序。
        messages.reverse();
        Ok(messages)
    }

    /// 一个会话的消息总数。
    pub fn count(&self, session_id: &str) -> DbResult<i64> {
        self.db.with_conn(|conn| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
                params![session_id],
            )
        })
    }

    /// 全量覆盖更新（改 `content_md` 会同步刷新 FTS）。
    pub fn update(&self, message: &Message) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE messages SET
                     session_id = ?2, role = ?3, content_md = ?4, thinking_md = ?5,
                     tool_calls_json = ?6, inline_diffs_json = ?7, ui_render_json = ?8,
                     input_tokens = ?9, output_tokens = ?10, cache_read_tokens = ?11,
                     created_at = ?12
                 WHERE id = ?1",
                params![
                    message.id,
                    message.session_id,
                    message.role.as_str(),
                    message.content_md,
                    message.thinking_md,
                    message.tool_calls_json,
                    message.inline_diffs_json,
                    message.ui_render_json,
                    message.input_tokens,
                    message.output_tokens,
                    message.cache_read_tokens,
                    message.created_at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 只改正文（流式结束后落最终 Markdown），FTS 同步由触发器负责。
    pub fn update_content_md(&self, id: &str, content_md: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE messages SET content_md = ?2 WHERE id = ?1",
                params![id, content_md],
            )?;
            Ok(changed > 0)
        })
    }

    /// 给消息累加 token 用量（流式回合结束时由 acp 调用）。
    ///
    /// 用「列 = 列 + 增量」而不是读改写：多个并发回合可能先后落到同一条消息上。
    pub fn append_usage(
        &self,
        message_id: &str,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
    ) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(
                conn,
                "UPDATE messages SET
                     input_tokens = input_tokens + ?2,
                     output_tokens = output_tokens + ?3,
                     cache_read_tokens = cache_read_tokens + ?4
                 WHERE id = ?1",
                params![message_id, input_tokens, output_tokens, cache_read_tokens],
            )?;
            Ok(changed > 0)
        })
    }

    /// 删除消息（FTS 行由触发器一并删除）。
    pub fn delete(&self, id: &str) -> DbResult<bool> {
        self.db.with_conn(|conn| {
            let changed = execute(conn, "DELETE FROM messages WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    /// 全文检索：按相关度（bm25）排序，返回带高亮摘要的命中。
    ///
    /// - 中文按「逐字切分 + 短语匹配」处理，2 字词也能命中（见 [`crate::fts`]）；
    /// - 标题也在索引里，因此「只记得标题」也能搜到；
    /// - 查询为空 / 全是标点时直接返回空列表，不会把 FTS5 语法错抛给调用方。
    pub fn search(&self, query: &str, limit: i64) -> DbResult<Vec<SearchHit>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let limit = limit.min(MAX_SEARCH_LIMIT);
        let Some(match_query) = build_match_query(query) else {
            return Ok(Vec::new());
        };

        self.db.with_conn(|conn| {
            let hits = query_all(
                conn,
                "SELECT messages_fts.message_id,
                        messages_fts.session_id,
                        sessions.title,
                        snippet(messages_fts, 0, ?2, ?3, ?4, ?5),
                        messages_fts.created_at
                 FROM messages_fts
                 JOIN sessions ON sessions.id = messages_fts.session_id
                 WHERE messages_fts MATCH ?1
                 ORDER BY bm25(messages_fts, 6.0, 2.0) ASC, messages_fts.created_at DESC
                 LIMIT ?6",
                params![
                    match_query,
                    SNIPPET_OPEN,
                    SNIPPET_CLOSE,
                    SNIPPET_ELLIPSIS,
                    SNIPPET_TOKENS,
                    limit
                ],
                |row| -> DbResult<SearchHit> {
                    let raw_snippet: String = row.get(3)?;
                    Ok(SearchHit {
                        message_id: row.get(0)?,
                        session_id: row.get(1)?,
                        title: row.get(2)?,
                        snippet: tidy_snippet(&raw_snippet),
                        created_at: row.get(4)?,
                    })
                },
            )?;
            Ok(hits)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Message, MessageRole, Session, Workspace};

    fn memory_db() -> DbResult<Db> {
        let db = Db::open_in_memory()?;
        db.migrate()?;
        Ok(db)
    }

    fn seed_session(db: &Db, title: &str) -> DbResult<(Workspace, Session)> {
        let workspace = Workspace::new(title, format!("/tmp/{title}"));
        crate::repo::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
        let session = Session::new(workspace.id.clone(), "claude-code", title);
        crate::repo::SessionRepo::new(db.clone()).insert(&session)?;
        Ok((workspace, session))
    }

    fn message(session: &Session, content: &str, created_at: i64) -> Message {
        let mut message = Message::new(session.id.clone(), MessageRole::User, content);
        message.created_at = created_at;
        message
    }

    fn contents(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .map(|message| message.content_md.as_str())
            .collect()
    }

    #[test]
    fn list_through_returns_the_window_ending_at_the_anchor(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = memory_db()?;
        let (_, session) = seed_session(&db, "消息切片")?;
        let repo = MessageRepo::new(db.clone());
        let messages: Vec<Message> = (1..=5)
            .map(|index| message(&session, &format!("第 {index} 条"), index * 1_000))
            .collect();
        repo.insert_many(&messages)?;

        // 锚点在第 3 条：窗口 = 第 1..=3 条，升序。
        let window = repo.list_through(&session.id, &messages[2].id, 10)?;
        assert_eq!(contents(&window), vec!["第 1 条", "第 2 条", "第 3 条"]);

        // limit 只取「截至锚点的最近 N 条」。
        let window = repo.list_through(&session.id, &messages[4].id, 2)?;
        assert_eq!(contents(&window), vec!["第 4 条", "第 5 条"]);

        let window = repo.list_through(&session.id, &messages[2].id, 1)?;
        assert_eq!(contents(&window), vec!["第 3 条"]);

        // 锚点是首条时只有它自己。
        let window = repo.list_through(&session.id, &messages[0].id, 5)?;
        assert_eq!(contents(&window), vec!["第 1 条"]);

        // 不存在的消息 → 空（契约在文档里写明）。
        assert!(repo.list_through(&session.id, "不存在", 5)?.is_empty());

        // 别的会话的消息不能当锚点。
        let (_, other) = seed_session(&db, "另一个会话")?;
        let foreign = message(&other, "别人的消息", 500);
        repo.insert(&foreign)?;
        assert!(repo.list_through(&session.id, &foreign.id, 5)?.is_empty());

        // limit 非法仍然报错，不静默返回空。
        assert!(repo.list_through(&session.id, &messages[0].id, 0).is_err());
        Ok(())
    }

    #[test]
    fn list_through_breaks_timestamp_ties_by_insertion_order(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = memory_db()?;
        let (_, session) = seed_session(&db, "同毫秒")?;
        let repo = MessageRepo::new(db.clone());
        let messages: Vec<Message> = (1..=3)
            .map(|index| message(&session, &format!("同毫秒 {index}"), 7_000))
            .collect();
        repo.insert_many(&messages)?;

        let window = repo.list_through(&session.id, &messages[2].id, 10)?;
        assert_eq!(
            contents(&window),
            vec!["同毫秒 1", "同毫秒 2", "同毫秒 3"],
            "同一毫秒内必须按写入顺序（rowid）排"
        );

        let window = repo.list_through(&session.id, &messages[1].id, 10)?;
        assert_eq!(contents(&window), vec!["同毫秒 1", "同毫秒 2"]);
        Ok(())
    }
}
