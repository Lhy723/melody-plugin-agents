//! 标签多对多与 To-do 状态机。

mod common;

use agents_db::{Session, SessionRepo, Tag, TagRepo, Todo, TodoRepo, TodoStatus, Workspace};

#[test]
fn tags_are_many_to_many_and_filterable() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (_workspace, first) = common::seed(&db, "第一个会话")?;
    let (workspace, _) = common::seed(&db, "第二个会话")?;
    let second = Session::new(workspace.id.clone(), "codex", "第二个会话");
    SessionRepo::new(db.clone()).insert(&second)?;

    let tags = TagRepo::new(db.clone());
    let bug = Tag::new("bug");
    let ux = Tag::new("体验");
    tags.insert(&bug)?;
    tags.insert(&ux)?;

    assert!(tags.attach(&first.id, &bug.id)?);
    assert!(tags.attach(&first.id, &ux.id)?);
    assert!(tags.attach(&second.id, &ux.id)?);
    // 重复打标签是幂等的。
    assert!(!tags.attach(&first.id, &ux.id)?);

    let first_tags = tags.list_of_session(&first.id)?;
    assert_eq!(first_tags.len(), 2);
    assert_eq!(
        first_tags
            .iter()
            .map(|tag| tag.name.as_str())
            .collect::<Vec<_>>(),
        vec!["bug", "体验"],
        "按名字排序，方便渲染胶囊"
    );

    let with_ux = tags.list_sessions_with_tag(&ux.id, 0, 10)?;
    assert_eq!(with_ux.len(), 2);
    assert_eq!(tags.count_sessions_with_tag(&ux.id)?, 2);

    assert!(tags.detach(&first.id, &ux.id)?);
    assert!(
        !tags.detach(&first.id, &ux.id)?,
        "解绑不存在的关联返回 false"
    );
    assert_eq!(tags.list_of_session(&first.id)?.len(), 1);
    assert_eq!(tags.count_sessions_with_tag(&ux.id)?, 1);

    // 删标签同时清关联。
    assert!(tags.delete(&ux.id)?);
    assert_eq!(tags.list_of_session(&second.id)?.len(), 0);
    assert_eq!(tags.count_sessions_with_tag(&ux.id)?, 0);
    Ok(())
}

#[test]
fn tag_names_are_unique_and_get_or_create_reuses_rows() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let tags = TagRepo::new(db.clone());

    let created = tags.get_or_create("性能")?;
    let again = tags.get_or_create("性能")?;
    assert_eq!(created.id, again.id, "同名标签必须复用同一行");

    common::expect_unique_violation(tags.insert(&Tag::new("性能")))?;

    let other = tags.get_or_create("可读性")?;
    assert!(tags.rename(&other.id, "性能").is_err(), "改名撞名要被拒绝");

    assert!(tags.rename(&other.id, "可维护性")?);
    assert_eq!(
        tags.get_by_name("可维护性")?.map(|tag| tag.id),
        Some(other.id)
    );
    assert!(tags.get("不存在的标签")?.is_none());
    Ok(())
}

#[test]
fn todo_transitions_follow_the_state_machine() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspace = Workspace::new("待办", "/tmp/todos");
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let todos = TodoRepo::new(db.clone());

    let mut todo = Todo::new(workspace.id.clone(), "修登录崩溃");
    todo.prompt = Some("复现步骤：点提交无反应".to_string());
    todo.agent_id = Some("claude-code".to_string());
    todos.insert(&todo)?;

    // 同状态是幂等 no-op。
    assert!(!todos.transition(&todo.id, TodoStatus::Queued)?);

    assert!(todos.transition(&todo.id, TodoStatus::Running)?);
    assert!(todos.transition(&todo.id, TodoStatus::Review)?);
    assert!(todos.transition(&todo.id, TodoStatus::Merged)?);

    // 终态不能再动。
    common::expect_invalid_transition(todos.transition(&todo.id, TodoStatus::Running))?;

    // 排队直接合并是非法流转。
    let mut blocked = Todo::new(workspace.id.clone(), "非法流转");
    blocked.status = TodoStatus::Queued;
    todos.insert(&blocked)?;
    common::expect_invalid_transition(todos.transition(&blocked.id, TodoStatus::Merged))?;

    // 失败 → 重新排队 → 取消。
    let retry = Todo::new(workspace.id.clone(), "重试");
    todos.insert(&retry)?;
    assert!(todos.transition(&retry.id, TodoStatus::Running)?);
    assert!(todos.transition(&retry.id, TodoStatus::Failed)?);
    assert!(todos.transition(&retry.id, TodoStatus::Queued)?);
    assert!(todos.transition(&retry.id, TodoStatus::Cancelled)?);

    // 不存在的任务返回 false，而不是报错。
    assert!(!todos.transition("不存在的任务", TodoStatus::Running)?);

    let loaded = todos.get(&todo.id)?.ok_or("任务应当存在")?;
    assert_eq!(loaded.status, TodoStatus::Merged);
    assert_eq!(loaded.title, "修登录崩溃");
    assert_eq!(loaded.prompt.as_deref(), Some("复现步骤：点提交无反应"));
    Ok(())
}

#[test]
fn todo_list_filters_by_status_and_paginates() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspace = Workspace::new("队列", "/tmp/todo-queue");
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let todos = TodoRepo::new(db.clone());

    for index in 0..5 {
        let mut todo = Todo::new(workspace.id.clone(), format!("任务{index}"));
        todo.created_at = 1_000 + index;
        todo.updated_at = todo.created_at;
        if index % 2 == 1 {
            todo.status = TodoStatus::Review;
        }
        todos.insert(&todo)?;
    }

    let all = todos.list_by_workspace(&workspace.id, None, 0, 10)?;
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].title, "任务0", "队列按创建时间正序");

    let review = todos.list_by_workspace(&workspace.id, Some(TodoStatus::Review), 0, 10)?;
    assert_eq!(review.len(), 2);
    assert!(review.iter().all(|todo| todo.status == TodoStatus::Review));

    let page = todos.list_by_workspace(&workspace.id, None, 3, 2)?;
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].title, "任务3");

    assert_eq!(todos.count_by_workspace(&workspace.id, None)?, 5);
    assert_eq!(
        todos.count_by_workspace(&workspace.id, Some(TodoStatus::Review))?,
        2
    );

    assert!(todos.delete(&all[0].id)?);
    assert_eq!(todos.count_by_workspace(&workspace.id, None)?, 4);
    Ok(())
}

#[test]
fn todo_keeps_existing_when_its_session_is_deleted() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, session) = common::seed(&db, "任务会话")?;
    let todos = TodoRepo::new(db.clone());

    let mut todo = Todo::new(workspace.id.clone(), "带会话的任务");
    todo.session_id = Some(session.id.clone());
    todos.insert(&todo)?;

    assert!(SessionRepo::new(db.clone()).delete(&session.id)?);

    let loaded = todos.get(&todo.id)?.ok_or("任务必须保留")?;
    assert_eq!(loaded.session_id, None, "会话删除后应置空而不是级联删任务");
    Ok(())
}
