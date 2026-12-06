//! 委托持久化：迁移建表、状态机写入、重启恢复与按父会话查询。

mod common;

use agents_db::{Db, Delegation, DelegationRepo};

fn seed_delegation(db: &Db, id: &str, parent: Option<&str>, status: &str) -> Delegation {
    let repo = DelegationRepo::new(db.clone());
    let mut delegation = Delegation::new(id, "claude-code", "把登录页修一下");
    delegation.parent_session_id = parent.map(str::to_string);
    delegation.agent_name = "Claude Code".to_string();
    delegation.status = status.to_string();
    repo.insert(&delegation)
        .unwrap_or_else(|error| panic!("插入委托失败：{error}"));
    delegation
}

#[test]
fn insert_and_read_back() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    let (workspace, session) = common::seed(&db, "父会话")?;
    let mut delegation = Delegation::new("delegation-1", "claude-code", "修登录");
    delegation.parent_session_id = Some(session.id.clone());
    delegation.workspace_id = Some(workspace.id.clone());
    delegation.agent_name = "Claude".to_string();
    delegation.depth = 1;
    repo.insert(&delegation)?;

    let loaded = repo.get("delegation-1")?.ok_or("刚插入的委托读不回来")?;
    assert_eq!(loaded, delegation);
    assert_eq!(repo.count()?, 1);
    assert!(loaded.live(), "queued 是活体状态");
    Ok(())
}

#[test]
fn touch_skips_terminal_rows() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    seed_delegation(&db, "delegation-1", None, "running");

    assert!(repo.touch("delegation-1", "running", 60, "正在生成内容")?);
    let row = repo.get("delegation-1")?.ok_or("委托不见了")?;
    assert_eq!(row.percent, 60);
    assert_eq!(row.message.as_deref(), Some("正在生成内容"));

    repo.finish("delegation-1", "done", "任务完成", Some("改好了"), None)?;
    let row = repo.get("delegation-1")?.ok_or("委托不见了")?;
    assert_eq!(row.status, "done");
    assert_eq!(row.percent, 100, "成功终态必须把进度拉满");
    assert!(!row.live());

    // 迟到的进度事件不能把终态翻回去。
    assert!(!repo.touch("delegation-1", "running", 20, "迟到事件")?);
    let row = repo.get("delegation-1")?.ok_or("委托不见了")?;
    assert_eq!(row.status, "done");
    assert_eq!(row.percent, 100);
    Ok(())
}

#[test]
fn finish_records_error_separately_from_result() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    seed_delegation(&db, "delegation-1", None, "running");
    repo.finish(
        "delegation-1",
        "failed",
        "Agent 执行失败：进程退出",
        None,
        Some("exit code 1"),
    )?;
    let row = repo.get("delegation-1")?.ok_or("委托不见了")?;
    assert_eq!(row.status, "failed");
    assert_eq!(row.result_summary, None);
    assert_eq!(row.error.as_deref(), Some("exit code 1"));
    Ok(())
}

#[test]
fn recover_interrupted_only_rewrites_live_rows() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    seed_delegation(&db, "queued-1", None, "queued");
    seed_delegation(&db, "running-1", None, "running");
    seed_delegation(&db, "done-1", None, "done");
    seed_delegation(&db, "failed-1", None, "failed");

    let changed = repo.recover_interrupted()?;
    assert_eq!(changed, 2, "只有 queued / running 会被改写");

    let queued = repo.get("queued-1")?.ok_or("委托不见了")?;
    assert_eq!(queued.status, "interrupted");
    assert!(queued.error.is_some(), "中断原因必须落库");
    let done = repo.get("done-1")?.ok_or("委托不见了")?;
    assert_eq!(done.status, "done", "终态不能被恢复流程改写");

    // 幂等：再跑一次没有活体行可改。
    assert_eq!(repo.recover_interrupted()?, 0);
    assert!(repo.list_live(10)?.is_empty());
    Ok(())
}

#[test]
fn list_by_parent_filters_and_orders_newest_first() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    let (_, first) = common::seed(&db, "会话一")?;
    let (_, second) = common::seed(&db, "会话二")?;

    let mut older = Delegation::new("older", "claude-code", "旧任务");
    older.parent_session_id = Some(first.id.clone());
    older.created_at = 1_000;
    repo.insert(&older)?;
    let mut newer = Delegation::new("newer", "claude-code", "新任务");
    newer.parent_session_id = Some(first.id.clone());
    newer.created_at = 2_000;
    repo.insert(&newer)?;
    let mut other = Delegation::new("other", "codex-cli", "别的会话");
    other.parent_session_id = Some(second.id.clone());
    other.created_at = 3_000;
    repo.insert(&other)?;

    let rows = repo.list_by_parent(&first.id, 0, 10)?;
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["newer", "older"],
        "按父会话过滤且新的在前"
    );
    assert_eq!(repo.count_by_parent(&first.id)?, 2);
    assert_eq!(repo.count_by_parent(&second.id)?, 1);
    Ok(())
}

#[test]
fn prune_terminal_keeps_live_rows_and_newest_history() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = DelegationRepo::new(db.clone());
    for index in 0..5 {
        let mut row = Delegation::new(format!("done-{index}"), "claude-code", "历史");
        row.status = "done".to_string();
        row.created_at = i64::from(index);
        repo.insert(&row)?;
    }
    seed_delegation(&db, "running-1", None, "running");

    let removed = repo.prune_terminal(2)?;
    assert_eq!(removed, 3);
    let remaining: Vec<String> = repo
        .list_page(0, 10)?
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert!(
        remaining.contains(&"running-1".to_string()),
        "活体记录不能被清掉"
    );
    assert!(
        remaining.contains(&"done-4".to_string()),
        "最新两条历史保留"
    );
    assert!(remaining.contains(&"done-3".to_string()));
    assert!(!remaining.contains(&"done-0".to_string()));
    Ok(())
}

#[test]
fn automation_catch_up_flag_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let (workspace, _) = common::seed(&db, "会话")?;
    let repo = agents_db::AutomationRepo::new(db.clone());
    let mut automation = agents_db::Automation::new(&workspace.id, "每日巡检", "0 9 * * *");
    assert!(!automation.catch_up_missed, "默认不补跑");
    repo.insert(&automation)?;

    assert!(repo.set_catch_up_missed(&automation.id, true)?);
    let loaded = repo.get(&automation.id)?.ok_or("自动化不见了")?;
    assert!(loaded.catch_up_missed);

    automation.catch_up_missed = false;
    assert!(repo.update(&automation)?);
    let loaded = repo.get(&automation.id)?.ok_or("自动化不见了")?;
    assert!(!loaded.catch_up_missed);
    Ok(())
}
