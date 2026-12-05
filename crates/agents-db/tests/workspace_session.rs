//! 工作区与会话：CRUD、分页、Fork 子会话、级联删除。

mod common;

use agents_db::{
    Automation, AutomationRepo, MessageRepo, RepoConnection, RepoConnectionRepo, Session,
    SessionRepo, SessionStatus, Tag, TagRepo, Todo, TodoRepo, TokenUsage, TokenUsageRepo,
    Workspace, WorkspaceRepo,
};

#[test]
fn workspace_roundtrip_and_unique_root_path() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = WorkspaceRepo::new(db.clone());

    let workspace = Workspace::new("melody-alpha", "/Users/me/Project/melody-alpha");
    repo.insert(&workspace)?;

    let loaded = repo.get(&workspace.id)?;
    assert_eq!(loaded.as_ref(), Some(&workspace));
    assert_eq!(
        repo.get_by_root_path("/Users/me/Project/melody-alpha")?
            .as_ref()
            .map(|row| row.id.as_str()),
        Some(workspace.id.as_str())
    );

    // 同一个目录不允许注册第二个工作区。
    let duplicate = Workspace::new("同名目录", "/Users/me/Project/melody-alpha");
    common::expect_unique_violation(repo.insert(&duplicate))?;

    assert_eq!(repo.count()?, 1);
    Ok(())
}

#[test]
fn workspace_layout_update_and_delete() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = WorkspaceRepo::new(db.clone());
    let workspace = Workspace::new("布局", "/tmp/layout");
    repo.insert(&workspace)?;

    assert!(repo.update_layout(
        &workspace.id,
        Some(0.33),
        Some(0.25),
        Some(r#"[{"kind":"chat","id":"t1"}]"#)
    )?);

    let loaded = repo.get(&workspace.id)?.ok_or("工作区应当存在")?;
    assert_eq!(loaded.split_ratio, Some(0.33));
    assert_eq!(loaded.bottom_ratio, Some(0.25));
    assert_eq!(
        loaded.open_tabs_json.as_deref(),
        Some(r#"[{"kind":"chat","id":"t1"}]"#)
    );

    assert!(repo.delete(&workspace.id)?);
    assert!(!repo.delete(&workspace.id)?, "重复删除应返回 false");
    assert!(repo.get(&workspace.id)?.is_none());
    Ok(())
}

#[test]
fn session_crud_and_status_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, _) = common::seed(&db, "初始标题")?;
    let repo = SessionRepo::new(db.clone());

    let mut session = Session::new(workspace.id.clone(), "codex", "新会话");
    session.model = Some("gpt-5".to_string());
    session.reasoning_effort = Some("high".to_string());
    session.mode = Some("agent".to_string());
    repo.insert(&session)?;

    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded, session);
    assert_eq!(loaded.status, SessionStatus::Idle);

    // 四种状态都能往返。
    for status in SessionStatus::ALL {
        assert!(repo.update_status(&session.id, status)?);
        let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
        assert_eq!(loaded.status, status);
    }

    assert!(repo.rename(&session.id, "改名后的标题")?);
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.title, "改名后的标题");

    assert!(repo.update_runtime(&session.id, Some("opus-5"), Some("low"), Some("plan"))?);
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.model.as_deref(), Some("opus-5"));
    assert_eq!(loaded.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(loaded.mode.as_deref(), Some("plan"));

    assert!(repo.delete(&session.id)?);
    assert!(repo.get(&session.id)?.is_none());
    Ok(())
}

#[test]
fn session_list_is_paginated_by_updated_at_desc() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    // 只建工作区、不预先塞会话：分页断言需要一个干净的数据集。
    let workspace = Workspace::new("分页", "/tmp/paging-sessions");
    WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let repo = SessionRepo::new(db.clone());

    // 时间戳显式指定，排序断言才不依赖系统时钟分辨率。
    for (index, updated_at) in [100_i64, 200, 300].iter().enumerate() {
        let mut session = Session::new(workspace.id.clone(), "claude-code", format!("会话{index}"));
        session.created_at = *updated_at;
        session.updated_at = *updated_at;
        repo.insert(&session)?;
    }

    let first_page = repo.list(0, 2)?;
    assert_eq!(first_page.len(), 2);
    assert_eq!(first_page[0].updated_at, 300);
    assert_eq!(first_page[1].updated_at, 200);

    let second_page = repo.list(2, 2)?;
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].updated_at, 100);

    // 工作区过滤 + 计数。
    assert_eq!(repo.list_by_workspace(&workspace.id, 0, 10)?.len(), 3);
    assert_eq!(repo.count_by_workspace(&workspace.id)?, 3);
    Ok(())
}

#[test]
fn session_children_are_listed_and_orphaned_on_parent_delete(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, parent) = common::seed(&db, "父会话")?;
    let repo = SessionRepo::new(db.clone());

    for index in 0..2 {
        let mut child = Session::new(workspace.id.clone(), "codex", format!("子会话{index}"));
        child.parent_session_id = Some(parent.id.clone());
        repo.insert(&child)?;
    }

    let children = repo.list_children(&parent.id, 0, 10)?;
    assert_eq!(children.len(), 2);
    assert!(children
        .iter()
        .all(|child| child.parent_session_id.as_deref() == Some(parent.id.as_str())));

    // 删父会话：子会话保留，parent 置空（Fork 出去的历史不该被一起删掉）。
    assert!(repo.delete(&parent.id)?);
    let children = repo.list_children(&parent.id, 0, 10)?;
    assert!(children.is_empty(), "父会话删除后不应再有子会话指向它");
    let all = repo.list(0, 10)?;
    assert_eq!(all.len(), 2, "子会话本身必须保留");
    assert!(all.iter().all(|child| child.parent_session_id.is_none()));
    Ok(())
}

#[test]
fn deleting_workspace_cascades_dependents_but_keeps_repo_connections(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspaces = WorkspaceRepo::new(db.clone());
    let sessions = SessionRepo::new(db.clone());
    let messages = MessageRepo::new(db.clone());
    let todos = TodoRepo::new(db.clone());
    let automations = AutomationRepo::new(db.clone());
    let usage = TokenUsageRepo::new(db.clone());
    let tags = TagRepo::new(db.clone());
    let connections = RepoConnectionRepo::new(db.clone());

    let workspace = Workspace::new("级联", "/tmp/cascade");
    workspaces.insert(&workspace)?;
    let session = Session::new(workspace.id.clone(), "claude-code", "会被级联");
    sessions.insert(&session)?;
    common::insert_message(&db, &session, "这条消息会随会话消失")?;

    let tag = Tag::new("待清理");
    tags.insert(&tag)?;
    tags.attach(&session.id, &tag.id)?;

    let todo = Todo::new(workspace.id.clone(), "会被级联的任务");
    todos.insert(&todo)?;
    let automation = Automation::new(workspace.id.clone(), "每日巡检", "0 9 * * *");
    automations.insert(&automation)?;

    let mut entry = TokenUsage::new(agents_db::now_ms());
    entry.workspace_id = Some(workspace.id.clone());
    entry.session_id = Some(session.id.clone());
    entry.input_tokens = 42;
    usage.insert(&entry)?;

    // 仓库连接是账号级配置，不挂工作区外键。
    let connection = RepoConnection::new("github", "https://github.com", "Lhy723", "melody-alpha");
    connections.insert(&connection)?;

    assert!(workspaces.delete(&workspace.id)?);

    assert_eq!(sessions.count()?, 0, "会话应随工作区删除");
    assert_eq!(messages.count(&session.id)?, 0, "消息应随会话删除");
    assert_eq!(todos.count_by_workspace(&workspace.id, None)?, 0);
    assert_eq!(automations.count_by_workspace(&workspace.id)?, 0);
    assert_eq!(usage.count()?, 0, "用量应随工作区删除");
    assert_eq!(tags.count()?, 1, "标签定义是全局的，不该被工作区删除带走");
    assert_eq!(
        tags.count_sessions_with_tag(&tag.id)?,
        0,
        "会话删除后关联应清空"
    );
    assert_eq!(connections.count()?, 1, "仓库连接不级联");
    Ok(())
}

#[test]
fn session_paging_rejects_invalid_limits() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = SessionRepo::new(db.clone());
    for (offset, limit) in [(-1_i64, 10_i64), (0, 0), (0, agents_db::MAX_PAGE_LIMIT + 1)] {
        match repo.list(offset, limit) {
            Err(agents_db::DbError::InvalidPaging { .. }) => {}
            other => return Err(format!("{offset}/{limit} 应当被拒绝，实际：{other:?}").into()),
        }
    }
    assert!(repo.list(0, agents_db::MAX_PAGE_LIMIT).is_ok());
    Ok(())
}

#[test]
fn session_acp_id_is_persisted_and_cleared() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, _) = common::seed(&db, "续接")?;
    let repo = SessionRepo::new(db.clone());

    let session = Session::new(workspace.id.clone(), "claude-code", "续接");
    repo.insert(&session)?;
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.acp_session_id, None, "新会话没有 ACP id");

    assert!(repo.set_acp_session_id(&session.id, Some("acp-session-1"))?);
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.acp_session_id.as_deref(), Some("acp-session-1"));

    // 全量 update 也必须带上这一列，否则 daemon 的整行写回会把它抹掉。
    let mut updated = loaded;
    updated.title = "改名".to_string();
    assert!(repo.update(&updated)?);
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.acp_session_id.as_deref(), Some("acp-session-1"));
    assert_eq!(loaded.title, "改名");

    assert!(repo.set_acp_session_id(&session.id, None)?);
    let loaded = repo.get(&session.id)?.ok_or("会话应当存在")?;
    assert_eq!(loaded.acp_session_id, None);
    Ok(())
}
