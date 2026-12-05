//! Cron 自动化与 token 用量聚合。

mod common;

use agents_db::{Automation, AutomationRepo, TokenUsage, TokenUsageRepo, DAY_MS};

#[test]
fn automation_enabled_filter_and_mark_run() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let workspace = agents_db::Workspace::new("自动化", "/tmp/automations");
    agents_db::WorkspaceRepo::new(db.clone()).insert(&workspace)?;
    let repo = AutomationRepo::new(db.clone());

    let nightly = Automation::new(workspace.id.clone(), "夜间巡检", "0 3 * * *");
    let weekly = Automation::new(workspace.id.clone(), "周报", "0 9 * * 1");
    let paused = Automation::new(workspace.id.clone(), "暂停的", "*/5 * * * *");
    repo.insert(&nightly)?;
    repo.insert(&weekly)?;
    repo.insert(&paused)?;

    assert!(repo.set_enabled(&paused.id, false)?);

    let enabled = repo.list_enabled(0, 10)?;
    assert_eq!(enabled.len(), 2);
    assert!(enabled.iter().all(|automation| automation.enabled));
    assert_eq!(repo.list_by_workspace(&workspace.id, 0, 10)?.len(), 3);
    assert_eq!(repo.count_by_workspace(&workspace.id)?, 3);

    // 记录一次触发。
    assert!(repo.mark_run(&nightly.id, 1_700_000_000_000, "ok")?);
    let loaded = repo.get(&nightly.id)?.ok_or("自动化应当存在")?;
    assert_eq!(loaded.last_run_at, Some(1_700_000_000_000));
    assert_eq!(loaded.last_status.as_deref(), Some("ok"));
    assert!(loaded.enabled);

    // 全量更新 + 删除。
    let mut edited = loaded;
    edited.name = "夜间巡检（改）".to_string();
    edited.cron_expr = "30 3 * * *".to_string();
    assert!(repo.update(&edited)?);
    assert_eq!(
        repo.get(&edited.id)?.map(|row| row.name),
        Some("夜间巡检（改）".to_string())
    );
    assert!(repo.delete(&edited.id)?);
    assert!(!repo.delete(&edited.id)?);
    assert_eq!(repo.count_by_workspace(&workspace.id)?, 2);
    Ok(())
}

#[test]
fn token_usage_aggregates_by_day() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = TokenUsageRepo::new(db.clone());

    let day_one = agents_db::date_key_to_day_start("2026-12-05")?;
    let day_two = day_one + DAY_MS;

    let mut first = TokenUsage::new(day_one + 3_600_000); // 同一天的凌晨 1 点
    first.input_tokens = 10;
    first.output_tokens = 20;
    first.estimated_cost_usd = 0.25;
    repo.insert(&first)?;

    let mut second = TokenUsage::new(day_one + 7_200_000);
    second.input_tokens = 5;
    second.output_tokens = 1;
    second.estimated_cost_usd = 0.5;
    repo.insert(&second)?;

    let mut third = TokenUsage::new(day_two);
    third.input_tokens = 7;
    third.output_tokens = 3;
    third.estimated_cost_usd = 0.0;
    repo.insert(&third)?;

    let buckets = repo.summary_by_day(day_one, day_two)?;
    assert_eq!(buckets.len(), 2, "两天的数据必须聚成两桶");
    assert_eq!(buckets[0].key, "2026-12-05");
    assert_eq!(buckets[0].summary.input_tokens, 15);
    assert_eq!(buckets[0].summary.output_tokens, 21);
    assert_eq!(buckets[0].summary.records, 2);
    assert!((buckets[0].summary.estimated_cost_usd - 0.75).abs() < 1e-9);
    assert_eq!(buckets[1].key, "2026-12-06");
    assert_eq!(buckets[1].summary.input_tokens, 7);

    // 范围外的数据不参与聚合。
    let narrow = repo.summary_by_day(day_two, day_two)?;
    assert_eq!(narrow.len(), 1);
    assert_eq!(narrow[0].key, "2026-12-06");
    Ok(())
}

#[test]
fn token_usage_aggregates_by_agent_and_model() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = TokenUsageRepo::new(db.clone());
    let day = agents_db::date_key_to_day_start("2026-12-05")?;

    let rows = [
        (Some("claude-code"), Some("opus-5"), 10_i64, 0.1_f64),
        (Some("claude-code"), Some("opus-5"), 5, 0.2),
        (Some("codex"), Some("gpt-5"), 7, 0.3),
        (None, None, 1, 0.0),
    ];
    for (agent, model, input, cost) in rows {
        let mut usage = TokenUsage::new(day);
        usage.agent_id = agent.map(str::to_string);
        usage.model = model.map(str::to_string);
        usage.input_tokens = input;
        usage.estimated_cost_usd = cost;
        repo.insert(&usage)?;
    }

    let by_agent = repo.summary_by_agent()?;
    let keys: Vec<&str> = by_agent.iter().map(|bucket| bucket.key.as_str()).collect();
    assert_eq!(
        keys,
        vec!["", "claude-code", "codex"],
        "NULL 归到空字符串桶"
    );
    let claude = &by_agent[1];
    assert_eq!(claude.summary.input_tokens, 15);
    assert_eq!(claude.summary.records, 2);
    assert!((claude.summary.estimated_cost_usd - 0.3).abs() < 1e-9);

    let by_model = repo.summary_by_model()?;
    let model_keys: Vec<&str> = by_model.iter().map(|bucket| bucket.key.as_str()).collect();
    assert_eq!(model_keys, vec!["", "gpt-5", "opus-5"]);
    assert_eq!(by_model[2].summary.input_tokens, 15);
    Ok(())
}

#[test]
fn token_usage_summary_and_raw_paging() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = TokenUsageRepo::new(db.clone());
    let day = agents_db::date_key_to_day_start("2026-12-05")?;

    // 空表的汇总要是零值，而不是 None。
    let empty = repo.summary()?;
    assert_eq!(empty.records, 0);
    assert_eq!(empty.input_tokens, 0);

    for index in 0..3 {
        let mut usage = TokenUsage::new(day);
        usage.input_tokens = i64::from(index + 1);
        usage.output_tokens = i64::from(index + 1) * 2;
        usage.cache_read = 4;
        usage.cache_write = 8;
        usage.estimated_cost_usd = 0.5;
        repo.insert(&usage)?;
    }

    let summary = repo.summary()?;
    assert_eq!(summary.input_tokens, 6);
    assert_eq!(summary.output_tokens, 12);
    assert_eq!(summary.cache_read, 12);
    assert_eq!(summary.cache_write, 24);
    assert!((summary.estimated_cost_usd - 1.5).abs() < 1e-9);
    assert_eq!(summary.records, 3);

    let page = repo.list_page(0, 2)?;
    assert_eq!(page.len(), 2);
    assert_eq!(repo.count()?, 3);
    assert!(repo.delete(&page[0].id)?);
    assert_eq!(repo.count()?, 2);
    Ok(())
}
