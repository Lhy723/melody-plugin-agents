//! 自动化运行历史（迁移 v3）与工作区标签持久化。

mod common;

use agents_db::{
    Automation, AutomationRepo, AutomationRun, AutomationRunRepo, Workspace, WorkspaceRepo,
};

#[test]
fn automation_runs_record_a_running_then_finish() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspace = Workspace::new("自动化", "/tmp/automation-runs");
    WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let automations = AutomationRepo::new(db.clone());
    let automation = Automation::new(workspace.id.clone(), "每五分钟", "*/5 * * * *");
    automations.insert(&automation)?;

    let runs = AutomationRunRepo::new(db.clone());
    let run = AutomationRun::new_running(&automation.id);
    assert_eq!(run.status, "running");
    assert!(run.session_id.is_none());
    assert!(run.finished_at.is_none());
    runs.insert_running(&run)?;

    // 开跑时就有一条「进行中」记录：崩溃也不会让这次触发凭空消失。
    let loaded = runs.get(&run.id)?.ok_or("运行记录应当存在")?;
    assert_eq!(loaded.status, "running");
    assert!(runs.attach_session(&run.id, "session-1")?);
    assert!(runs.finish(&run.id, "success", "会话 session-1", 1_700_000_000_000)?);
    let finished = runs.get(&run.id)?.ok_or("运行记录应当存在")?;
    assert_eq!(finished.status, "success");
    assert_eq!(finished.session_id.as_deref(), Some("session-1"));
    assert_eq!(finished.summary.as_deref(), Some("会话 session-1"));
    assert_eq!(finished.finished_at, Some(1_700_000_000_000));

    // 不存在的 id：更新返回 false，不报错。
    assert!(!runs.finish("missing", "failed", "x", 1)?);
    assert_eq!(runs.count_by_automation(&automation.id)?, 1);
    Ok(())
}

#[test]
fn automation_runs_are_listed_newest_first_and_survive_deletion(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspace = Workspace::new("自动化", "/tmp/automation-runs-order");
    WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let automations = AutomationRepo::new(db.clone());
    let automation = Automation::new(workspace.id.clone(), "顺序", "0 * * * *");
    automations.insert(&automation)?;
    let runs = AutomationRunRepo::new(db.clone());
    for offset in [0_i64, 60_000, 120_000] {
        let mut run = AutomationRun::new_running(&automation.id);
        run.started_at = 1_700_000_000_000 + offset;
        runs.insert_running(&run)?;
    }
    let recent = runs.list_recent(&automation.id, 50)?;
    assert_eq!(recent.len(), 3);
    assert!(
        recent[0].started_at > recent[2].started_at,
        "新的在前：{:?}",
        recent.iter().map(|run| run.started_at).collect::<Vec<_>>()
    );
    // 分页上限被夹紧（不允许一次拉全表）。
    assert_eq!(runs.list_recent(&automation.id, 2)?.len(), 2);

    // 自动化被删：历史仍然可查（这张表不挂外键）。
    automations.delete(&automation.id)?;
    assert_eq!(runs.list_recent(&automation.id, 50)?.len(), 3);
    assert_eq!(runs.delete_by_automation(&automation.id)?, 3);
    assert!(runs.list_recent(&automation.id, 50)?.is_empty());
    Ok(())
}

#[test]
fn workspace_open_tabs_round_trip_and_do_not_touch_ratios() -> Result<(), Box<dyn std::error::Error>>
{
    let db = common::memory_db()?;
    let repo = WorkspaceRepo::new(db.clone());
    let workspace = Workspace::new("标签", "/tmp/workspace-tabs");
    repo.insert(&workspace)?;
    assert!(repo.update_layout(&workspace.id, Some(0.7), Some(0.3), None)?);

    let tabs = vec!["/repo/a.md".to_string(), "/repo/b.rs".to_string()];
    let encoded = serde_json::to_string(&tabs)?;
    assert!(repo.set_open_tabs(&workspace.id, Some(&encoded))?);
    let row = repo.get(&workspace.id)?.ok_or("工作区应当存在")?;
    assert_eq!(row.open_tabs(), tabs, "标签要能原样读回");
    assert_eq!(row.split_ratio, Some(0.7), "设置标签不该抹掉分栏比例");
    assert_eq!(row.bottom_ratio, Some(0.3));

    // 清空：列变回 NULL，读出来是空列表。
    assert!(repo.set_open_tabs(&workspace.id, None)?);
    let row = repo.get(&workspace.id)?.ok_or("工作区应当存在")?;
    assert!(row.open_tabs_json.is_none());
    assert!(row.open_tabs().is_empty());
    Ok(())
}

#[test]
fn open_tabs_json_tolerates_garbage() -> Result<(), Box<dyn std::error::Error>> {
    let mut workspace = Workspace::new("坏数据", "/tmp/workspace-bad-tabs");
    workspace.open_tabs_json = Some("not-json".to_string());
    assert!(workspace.open_tabs().is_empty(), "坏 JSON 按空列表处理");
    workspace.open_tabs_json = Some(r#"["/a", 3, null, "/b"]"#.to_string());
    assert_eq!(
        workspace.open_tabs(),
        vec!["/a".to_string(), "/b".to_string()],
        "非字符串元素跳过，不影响别的标签"
    );
    Ok(())
}
