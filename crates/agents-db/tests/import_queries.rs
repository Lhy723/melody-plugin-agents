//! 历史导入所需的查询与批量写入：外部路径去重、按 Agent 分页、批量插入原子性。

mod common;

use agents_db::{Message, MessageRepo, MessageRole, Session, SessionRepo};

#[test]
fn session_is_found_by_external_path() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_, session) = common::seed(&db, "导入的会话")?;
    let repo = SessionRepo::new(db.clone());

    let path = "/Users/me/.claude/projects/demo/session-1.jsonl";
    assert!(
        repo.get_by_external_path(path)?.is_none(),
        "没有导入过的路径必须查不到"
    );

    let mut imported = session.clone();
    imported.external_path = Some(path.to_string());
    imported.updated_at += 1_000;
    assert!(repo.update(&imported)?);

    let found = repo
        .get_by_external_path(path)?
        .ok_or("按外部路径应当能查到会话")?;
    assert_eq!(found.id, session.id);
    assert_eq!(found.external_path.as_deref(), Some(path));
    Ok(())
}

#[test]
fn external_path_dedup_prefers_the_most_recent_row() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, first) = common::seed(&db, "旧导入")?;
    let repo = SessionRepo::new(db.clone());

    let path = "/tmp/history/rollout-1.jsonl";
    let mut older = first;
    older.external_path = Some(path.to_string());
    older.updated_at = 1_000;
    assert!(repo.update(&older)?);

    // 同一路径的第二行（历史版本可能留下重复），更新时间更晚。
    let mut newer = Session::new(workspace.id.clone(), "codex", "新导入");
    newer.external_path = Some(path.to_string());
    newer.updated_at = 2_000;
    repo.insert(&newer)?;

    let found = repo
        .get_by_external_path(path)?
        .ok_or("按外部路径应当能查到会话")?;
    assert_eq!(found.id, newer.id, "重复行时应取最近活动的那一条");
    Ok(())
}

#[test]
fn sessions_are_listed_by_agent_with_paging() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, _) = common::seed(&db, "种子")?;
    let repo = SessionRepo::new(db.clone());

    let mut codex_old = Session::new(workspace.id.clone(), "codex", "旧");
    codex_old.updated_at = 1_000;
    let mut codex_new = Session::new(workspace.id.clone(), "codex", "新");
    codex_new.updated_at = 3_000;
    let mut gemini = Session::new(workspace.id.clone(), "gemini", "别的 Agent");
    gemini.updated_at = 2_000;
    for session in [&codex_old, &codex_new, &gemini] {
        repo.insert(session)?;
    }

    let page = repo.list_by_agent("codex", 0, 10)?;
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, codex_new.id, "按 updated_at 倒序");
    assert_eq!(page[1].id, codex_old.id);

    let first_page = repo.list_by_agent("codex", 0, 1)?;
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].id, codex_new.id);
    let second_page = repo.list_by_agent("codex", 1, 1)?;
    assert_eq!(second_page[0].id, codex_old.id);

    assert_eq!(repo.list_by_agent("gemini", 0, 10)?.len(), 1);
    // `common::seed` 的种子会话是 claude-code，说明过滤条件不会把别的 Agent 漏进来。
    assert_eq!(repo.list_by_agent("claude-code", 0, 10)?.len(), 1);
    assert_eq!(repo.list_by_agent("open-code", 0, 10)?.len(), 0);
    Ok(())
}

#[test]
fn insert_many_is_atomic() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_, session) = common::seed(&db, "批量导入")?;
    let repo = MessageRepo::new(db.clone());

    // 空切片：不写、也不报错。
    assert_eq!(repo.insert_many(&[])?, 0);

    let first = Message::new(session.id.clone(), MessageRole::User, "第一条");
    let mut broken = Message::new("missing-session", MessageRole::Assistant, "外键不存在");
    broken.created_at = first.created_at + 1;
    let third = Message::new(session.id.clone(), MessageRole::Assistant, "第三条");

    let error = repo
        .insert_many(&[first.clone(), broken, third])
        .err()
        .ok_or("含非法外键的批次必须失败")?;
    assert!(
        error.to_string().contains("FOREIGN KEY") || error.to_string().contains("外键"),
        "错误应指向外键冲突：{error}"
    );
    assert_eq!(repo.count(&session.id)?, 0, "失败批次必须整体回滚");

    // 合法批次照常写入。
    let second = Message::new(session.id.clone(), MessageRole::Assistant, "第二条");
    assert_eq!(
        repo.insert_many(&[first.clone(), second.clone()])?,
        2,
        "返回值应当是插入条数"
    );
    let page = repo.list_page(&session.id, 0, 10)?;
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, first.id);
    assert_eq!(page[1].id, second.id);
    Ok(())
}
