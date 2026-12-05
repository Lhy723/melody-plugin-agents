//! 消息分页、FTS5 中英文检索、增删改与会话改名后的索引同步。

mod common;

use agents_db::{Message, MessageRepo, MessageRole, SessionRepo, SNIPPET_CLOSE, SNIPPET_OPEN};

#[test]
fn message_paging_count_and_content_update() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "分页")?;
    let repo = MessageRepo::new(db.clone());

    let mut ids = Vec::new();
    for index in 0..5 {
        let mut message = Message::new(
            session.id.clone(),
            if index % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            },
            format!("第 {index} 条消息"),
        );
        // 同一毫秒内的插入顺序由 rowid 兜底，这里仍显式给时间，便于断言。
        message.created_at = 1_000 + index;
        repo.insert(&message)?;
        ids.push(message.id);
    }

    assert_eq!(repo.count(&session.id)?, 5);

    let page_one = repo.list_page(&session.id, 0, 2)?;
    assert_eq!(page_one.len(), 2);
    assert_eq!(page_one[0].content_md, "第 0 条消息");
    assert_eq!(page_one[1].content_md, "第 1 条消息");
    assert_eq!(page_one[0].role, MessageRole::User);
    assert_eq!(page_one[1].role, MessageRole::Assistant);

    let page_three = repo.list_page(&session.id, 4, 2)?;
    assert_eq!(page_three.len(), 1);
    assert_eq!(page_three[0].content_md, "第 4 条消息");

    assert!(repo.update_content_md(&ids[0], "改过的正文：现在讲 kafka")?);
    let loaded = repo.get(&ids[0])?.ok_or("消息应当存在")?;
    assert_eq!(loaded.content_md, "改过的正文：现在讲 kafka");

    assert!(repo.delete(&ids[1])?);
    assert_eq!(repo.count(&session.id)?, 4);
    Ok(())
}

#[test]
fn fts_finds_english_with_snippet() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "English search")?;
    let repo = MessageRepo::new(db.clone());
    common::insert_message(
        &db,
        &session,
        "The quick brown fox jumps over the lazy dog while the session streams tokens",
    )?;

    let hits = repo.search("brown fox", 10)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, session.id);
    assert_eq!(hits[0].title, "English search");
    assert!(hits[0].snippet.contains(SNIPPET_OPEN), "摘要必须带高亮标记");
    assert!(hits[0].snippet.contains("brown"));
    assert!(hits[0].snippet.contains("fox"));

    // 前缀查询：搜 jump 应该命中 jumps。
    assert_eq!(repo.search("jump", 10)?.len(), 1);
    // 不存在的词。
    assert!(repo.search("zebra", 10)?.is_empty());
    Ok(())
}

#[test]
fn fts_finds_chinese_two_and_four_char_queries() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "中文检索")?;
    let repo = MessageRepo::new(db.clone());
    common::insert_message(
        &db,
        &session,
        "我们来讨论一下会话记录的检索能力，顺便验证 snippet 是否可用。",
    )?;
    common::insert_message(&db, &session, "这条消息讲的是完全不相干的内容。")?;

    // 2 字词（trigram 分词器在这里会失效，逐字切分才不会）。
    let short = repo.search("会话", 10)?;
    assert_eq!(short.len(), 1, "2 字中文必须能搜到");
    assert!(
        short[0].snippet.contains("会话"),
        "摘要：{}",
        short[0].snippet
    );
    assert!(short[0].snippet.contains(SNIPPET_OPEN));
    assert!(short[0].snippet.contains(SNIPPET_CLOSE));

    // 4 字词。
    let long = repo.search("检索能力", 10)?;
    assert_eq!(long.len(), 1);
    assert!(
        long[0].snippet.contains("检索能力"),
        "摘要：{}",
        long[0].snippet
    );

    // 不跨词的碎片不该命中（保证是子串语义而不是「任意字命中」）。
    assert!(repo.search("索记", 10)?.is_empty());

    // 两个词 AND。
    assert_eq!(repo.search("会话 检索", 10)?.len(), 1);
    assert!(repo.search("会话 kafka", 10)?.is_empty());
    Ok(())
}

#[test]
fn fts_is_synced_on_update_and_delete() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "同步")?;
    let repo = MessageRepo::new(db.clone());
    let message = common::insert_message(&db, &session, "旧内容讲的是 redis 的持久化")?;

    assert_eq!(repo.search("redis", 10)?.len(), 1);

    assert!(repo.update_content_md(&message.id, "新内容改讲 kafka 的顺序写入")?);
    assert!(
        repo.search("redis", 10)?.is_empty(),
        "改正文后旧词必须搜不到"
    );
    assert_eq!(repo.search("kafka", 10)?.len(), 1, "新词必须立刻可搜");

    assert!(repo.delete(&message.id)?);
    assert!(repo.search("kafka", 10)?.is_empty(), "删消息后索引必须清空");
    Ok(())
}

#[test]
fn fts_is_rebuilt_when_session_title_changes() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "旧标题")?;
    let messages = MessageRepo::new(db.clone());
    let sessions = SessionRepo::new(db.clone());
    common::insert_message(&db, &session, "正文与标题无关，只讲构建流水线")?;

    let by_old_title = messages.search("旧标题", 10)?;
    assert_eq!(by_old_title.len(), 1, "标题必须进索引");
    assert_eq!(by_old_title[0].title, "旧标题");

    assert!(sessions.rename(&session.id, "新的检索标题")?);

    assert!(
        messages.search("旧标题", 10)?.is_empty(),
        "改名后旧标题必须搜不到"
    );
    // 注意：短语匹配是「连续子串」语义，所以这里搜的是新标题里的连续片段。
    let by_new_title = messages.search("检索标题", 10)?;
    assert_eq!(by_new_title.len(), 1, "改名后新标题必须可搜");
    assert_eq!(by_new_title[0].title, "新的检索标题");
    Ok(())
}

#[test]
fn fts_survives_session_delete_and_empty_queries() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "清理")?;
    let messages = MessageRepo::new(db.clone());
    let sessions = SessionRepo::new(db.clone());
    common::insert_message(&db, &session, "这条会被级联删除的消息提到 elasticsearch")?;
    assert_eq!(messages.search("elasticsearch", 10)?.len(), 1);

    assert!(sessions.delete(&session.id)?);
    assert!(
        messages.search("elasticsearch", 10)?.is_empty(),
        "会话删除后 FTS 不能留孤儿行"
    );
    let remaining: i64 = db.with_conn(|conn| {
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |row| row.get(0))?;
        Ok(count)
    })?;
    assert_eq!(remaining, 0);

    // 空白 / 纯符号 / 非法 limit 都不该抛 FTS5 语法错。
    for query in ["", "   ", "\"*(", "!!!", "AND OR NOT"] {
        assert!(
            messages.search(query, 10)?.is_empty(),
            "查询 {query:?} 应为空"
        );
    }
    assert!(messages.search("任意词", 0)?.is_empty());
    assert!(messages.search("任意词", -5)?.is_empty());
    Ok(())
}

#[test]
fn append_usage_accumulates_message_counters() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "用量")?;
    let repo = MessageRepo::new(db.clone());
    let message = common::insert_message(&db, &session, "统计 token")?;

    assert!(repo.append_usage(&message.id, 10, 20, 5)?);
    assert!(repo.append_usage(&message.id, 1, 2, 3)?);
    let loaded = repo.get(&message.id)?.ok_or("消息应当存在")?;
    assert_eq!(loaded.input_tokens, 11);
    assert_eq!(loaded.output_tokens, 22);
    assert_eq!(loaded.cache_read_tokens, 8);

    assert!(!repo.append_usage("不存在的消息", 1, 1, 1)?);
    Ok(())
}

/// 对齐 `docs/07` 的验收用例 `fts5_search_returns_ranked_hits`：命中次数多的消息
/// 必须排在前面（走 bm25，而不是插入顺序）。
#[test]
fn fts5_search_returns_ranked_hits() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "相关度")?;
    let repo = MessageRepo::new(db.clone());

    let once = common::insert_message(&db, &session, "这一条只在结尾提一次 redis。")?;
    let thrice = common::insert_message(
        &db,
        &session,
        "redis 的连接池、redis 的持久化、redis 的主从复制，这条的主题就是 redis。",
    )?;

    let hits = repo.search("redis", 10)?;
    assert_eq!(hits.len(), 2);
    assert_eq!(
        hits[0].message_id,
        thrice.id,
        "命中更密集的消息应当排第一，实际顺序：{:?}",
        hits.iter().map(|hit| &hit.message_id).collect::<Vec<_>>()
    );
    assert_eq!(hits[1].message_id, once.id);
    assert!(hits[0].snippet.contains("redis"));
    Ok(())
}
