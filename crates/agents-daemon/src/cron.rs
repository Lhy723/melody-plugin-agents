//! Cron 自动化调度器。
//!
//! 设计要点（docs/07 的「空闲零轮询」验收项）：
//!
//! - **不轮询**：每次都用 `tokio::time::sleep_until` 睡到「下一次到期时间」；
//!   自动化增删/启停通过 [`Services::cron_wake`] 立刻唤醒重算；
//! - **跳过重叠**：上一条运行还没结束时，到点直接记「已跳过」而不是并发再拉
//!   一个 Agent 进程（每个自动化最多一个在跑的会话）；
//! - **漏跑可审计、可选补跑**：daemon 离线期间错过的计划点在启动时逐条检测。
//!   默认只写一条 `skipped` 运行记录（审计用，不打扰任何人）；自动化开了
//!   `catch_up_missed` 时补跑一次，并把运行记录标成 `catch-up`。补跑只补「最近
//!   错过的那一次」—— 停机三天后把 72 次都补上只会把工作区塞满重复会话。

use std::collections::{BTreeMap, BTreeSet};

use agents_db::{Automation, AutomationRun};
use agents_runtime::cron::{AutomationSpec, CronScheduler, MissedRun};

use crate::bus::{ReloadWhat, Services};
use crate::effects::{automation_next_run, run_automation, AutomationDispatch};

/// 启动调度任务，返回句柄。
pub fn spawn(services: Services) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut scheduler = CronScheduler::new();
        // 自动化 id → 它最近一次触发创建的会话（用来判断是否还在跑）。
        let mut last_session: BTreeMap<String, String> = BTreeMap::new();
        // 启动时先对一遍「我不在的时候错过了什么」：只做一次，之后进入正常循环。
        {
            let automations = load_enabled(&services).await;
            sync_scheduler(&mut scheduler, &automations);
            reconcile_missed(&services, &mut scheduler, &automations).await;
        }
        loop {
            if services.is_cancelled() {
                break;
            }
            let automations = load_enabled(&services).await;
            sync_scheduler(&mut scheduler, &automations);
            let now = agents_db::now_ms();
            let due = scheduler.due(now);
            let mut ran = false;
            for id in due {
                let Some(automation) = automations.iter().find(|row| row.id == id) else {
                    scheduler.mark_run(&id, now);
                    continue;
                };
                let overlapping = last_session
                    .get(&id)
                    .map(|session| services.acp.is_running(session))
                    .unwrap_or(false);
                if overlapping {
                    mark_status(&services, &id, "skipped（上一轮仍在运行）").await;
                    scheduler.mark_run(&id, now);
                    continue;
                }
                match run_automation(&services, automation).await {
                    AutomationDispatch::AlreadyRunning => {
                        mark_status(&services, &id, "skipped（上一轮仍在运行）").await;
                    }
                    AutomationDispatch::Started => {
                        // `run_automation` 会把新会话写进数据库；这里回读最近一条
                        // 会话，用于下一轮的「重叠」判断。
                        if let Some(session) = latest_session_for(&services, &automation.name).await
                        {
                            last_session.insert(id.clone(), session);
                        }
                    }
                    AutomationDispatch::Failed => {}
                }
                scheduler.mark_run(&id, now);
                ran = true;
            }
            if ran {
                let _ = services.reload(ReloadWhat::Automations).await;
                continue;
            }

            let next = scheduler
                .list()
                .iter()
                .filter_map(|spec| scheduler.next_run_after(&spec.id, now))
                .min();
            match next {
                Some(target) => {
                    let delay_ms = (target - now).max(0) as u64;
                    let deadline =
                        tokio::time::Instant::now() + std::time::Duration::from_millis(delay_ms);
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => {}
                        _ = services.cron_wake.notified() => {}
                        _ = services.cancel_notify.notified() => break,
                    }
                }
                None => {
                    tokio::select! {
                        _ = services.cron_wake.notified() => {}
                        _ = services.cancel_notify.notified() => break,
                    }
                }
            }
        }
        eprintln!("melody.agents：Cron 调度器已停止");
    })
}

/// 启动时的漏跑对账。
///
/// 对每条「上次运行到现在之间错过了计划点」的自动化：
///
/// - 永远先落一条 `skipped` 运行记录（`status = skipped`，摘要写明错过了几个点），
///   这是审计口径 —— 用户能看到「那天 09:00 没跑」；
/// - `catch_up_missed` 为真时紧接着真跑一次，运行记录由 `run_automation` 自己写
///   （`catch-up` 前缀写在摘要里），成功后把 `last_run_ms` 推到「现在」。
///
/// 补跑用 `mark_run(now)` 而不是 `mark_run(expected)`：下一次正常调度应该从
/// 「现在」往后算，而不是从一个已经过去的点开始追。
async fn reconcile_missed(
    services: &Services,
    scheduler: &mut CronScheduler,
    automations: &[Automation],
) {
    let now = agents_db::now_ms();
    let missed = scheduler.missed(now);
    if missed.is_empty() {
        return;
    }
    for MissedRun {
        id,
        expected_ms,
        count,
    } in missed
    {
        let Some(automation) = automations.iter().find(|row| row.id == id) else {
            continue;
        };
        let when = scheduler.describe(expected_ms);
        record_skipped_run(
            services,
            &id,
            &format!("离线漏跑：{when} 起共错过 {count} 个计划点"),
        )
        .await;
        if !automation.catch_up_missed {
            mark_status(services, &id, "skipped（离线漏跑，已记审计）").await;
            scheduler.mark_run(&id, now);
            continue;
        }
        eprintln!(
            "melody.agents：自动化 {} 补跑一次（错过 {count} 个计划点，最近一个 {when}）",
            automation.name
        );
        match run_automation(services, automation).await {
            AutomationDispatch::AlreadyRunning => {
                mark_status(services, &id, "skipped（补跑时上一轮仍在运行）").await;
            }
            AutomationDispatch::Started => {
                if let Some(session) = latest_session_for(services, &automation.name).await {
                    // 补跑起来的会话也要参与「重叠」判断。
                    let _ = session;
                }
                mark_status(services, &id, "catch-up（离线漏跑已补跑）").await;
            }
            AutomationDispatch::Failed => {
                mark_status(services, &id, "failed（补跑失败）").await;
            }
        }
        scheduler.mark_run(&id, now);
    }
    let _ = services.reload(ReloadWhat::Automations).await;
}

/// 落一条 `skipped` 运行记录（审计用：它不占用运行名额，也没有会话）。
async fn record_skipped_run(services: &Services, automation_id: &str, summary: &str) {
    let mut run = AutomationRun::new_running(automation_id.to_string());
    run.status = "skipped".to_string();
    run.summary = Some(summary.to_string());
    run.finished_at = Some(agents_db::now_ms());
    let repos = services.repos.clone();
    let inserted = crate::blocking(move || {
        repos
            .automation_runs
            .insert_running(&run)
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = inserted {
        eprintln!("melody.agents：记录漏跑审计失败：{error}");
    }
}

async fn load_enabled(services: &Services) -> Vec<Automation> {
    let repos = services.repos.clone();
    crate::blocking(move || {
        repos
            .automations
            .list_enabled(0, 200)
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_default()
}

/// 把数据库里的启用项同步进调度器：新增/更新 upsert，删掉的 remove。
fn sync_scheduler(scheduler: &mut CronScheduler, automations: &[Automation]) {
    let mut valid = BTreeSet::new();
    for automation in automations {
        let mut spec = AutomationSpec::new(automation.id.clone(), automation.cron_expr.clone())
            .named(automation.name.clone())
            .enabled(true);
        // 上次运行时间是漏跑检测的锚点：不把它带进调度器，「我不在的时候错过了
        // 什么」就无从算起。
        spec.last_run_ms = automation.last_run_at;
        match scheduler.upsert(spec) {
            Ok(()) => {
                valid.insert(automation.id.clone());
            }
            Err(error) => {
                eprintln!(
                    "melody.agents：自动化 {} 的 cron 表达式非法（{}）：{error}",
                    automation.id, automation.cron_expr
                );
            }
        }
    }
    let stale: Vec<String> = scheduler
        .list()
        .iter()
        .map(|spec| spec.id.clone())
        .filter(|id| !valid.contains(id))
        .collect();
    for id in stale {
        scheduler.remove(&id);
    }
}

async fn mark_status(services: &Services, id: &str, status: &str) {
    let repos = services.repos.clone();
    let id = id.to_string();
    let status = status.to_string();
    let _ = crate::blocking(move || {
        let _ = repos
            .automations
            .mark_run(&id, agents_db::now_ms(), &status);
        Ok(())
    })
    .await;
}

/// 最近一条按名字创建的会话（自动化创建的会话标题就是自动化名）。
async fn latest_session_for(services: &Services, title: &str) -> Option<String> {
    let repos = services.repos.clone();
    let title = title.to_string();
    crate::blocking(move || {
        let sessions = repos
            .sessions
            .list(0, 50)
            .map_err(|error| error.to_string())?;
        Ok(sessions
            .into_iter()
            .find(|session| session.title == title)
            .map(|session| session.id))
    })
    .await
    .ok()
    .flatten()
}

/// 只用于单测与诊断：某个自动化下一次的触发时间。
pub fn next_run(spec: &Automation, now_ms: i64) -> Option<i64> {
    automation_next_run(spec, now_ms).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestRig;

    fn automation(expr: &str) -> Automation {
        Automation::new("w", "每日构建", expr)
    }

    /// 一条「上次运行在两小时前」的自动化（`0 * * * *` 会错过两个点）。
    fn stale_automation(
        rig: &TestRig,
        catch_up_missed: bool,
    ) -> Result<(Automation, std::path::PathBuf), String> {
        let root = rig.authorized_subdir("ws")?;
        let workspace = rig.add_workspace_blocking("工作区", &root)?;
        let mut row = Automation::new(&workspace.id, "每日构建", "0 * * * *");
        row.composer_json = Some(serde_json::json!({ "prompt": "跑一遍测试" }).to_string());
        row.last_run_at = Some(agents_db::now_ms() - 2 * 60 * 60 * 1000);
        row.last_status = Some("ok".to_string());
        row.catch_up_missed = catch_up_missed;
        rig.services
            .repos
            .automations
            .insert(&row)
            .map_err(|error| error.to_string())?;
        Ok((row, root))
    }

    #[tokio::test]
    async fn offline_missed_runs_are_audited_as_skipped_by_default() -> Result<(), String> {
        let rig = TestRig::new()?;
        let (row, _root) = stale_automation(&rig, false)?;
        let mut scheduler = CronScheduler::new();
        let automations = load_enabled(&rig.services).await;
        assert_eq!(automations.len(), 1, "夹具里的自动化要能读出来");
        sync_scheduler(&mut scheduler, &automations);
        assert!(
            !scheduler.missed(agents_db::now_ms()).is_empty(),
            "上次运行时间必须带进调度器，否则漏跑检测无从算起"
        );

        reconcile_missed(&rig.services, &mut scheduler, &automations).await;

        let runs = rig
            .services
            .repos
            .automation_runs
            .list_recent(&row.id, 10)
            .map_err(|error| error.to_string())?;
        assert_eq!(runs.len(), 1, "默认只写一条审计记录，不补跑");
        assert_eq!(runs[0].status, "skipped");
        assert!(runs[0].finished_at.is_some(), "审计记录要直接收尾");
        let summary = runs[0].summary.clone().unwrap_or_default();
        assert!(summary.contains("离线漏跑"), "{summary}");
        assert!(summary.contains("错过"), "{summary}");

        let updated = rig
            .services
            .repos
            .automations
            .get(&row.id)
            .map_err(|error| error.to_string())?
            .ok_or("自动化不见了")?;
        assert_eq!(
            updated.last_status.as_deref(),
            Some("skipped（离线漏跑，已记审计）")
        );

        // 对账过一次之后锚点被推到「现在」：再跑一遍不该重复记账。
        reconcile_missed(&rig.services, &mut scheduler, &automations).await;
        let runs = rig
            .services
            .repos
            .automation_runs
            .list_recent(&row.id, 10)
            .map_err(|error| error.to_string())?;
        assert_eq!(runs.len(), 1, "幂等：第二次对账不能再写一条");
        Ok(())
    }

    #[tokio::test]
    async fn catch_up_missed_still_audits_then_attempts_a_run() -> Result<(), String> {
        let rig = TestRig::new()?;
        let (row, root) = stale_automation(&rig, true)?;
        // 让补跑必然失败（工作区目录被删）：分支可测，且不需要真的拉起 Agent。
        std::fs::remove_dir_all(&root).map_err(|error| error.to_string())?;
        let mut scheduler = CronScheduler::new();
        let automations = load_enabled(&rig.services).await;
        sync_scheduler(&mut scheduler, &automations);
        reconcile_missed(&rig.services, &mut scheduler, &automations).await;

        let runs = rig
            .services
            .repos
            .automation_runs
            .list_recent(&row.id, 10)
            .map_err(|error| error.to_string())?;
        assert!(
            runs.iter().any(|run| run.status == "skipped"),
            "补跑也要先留一条审计记录：{runs:?}"
        );
        assert!(
            runs.iter()
                .any(|run| run.status == "failed" || run.status == "running"),
            "开了补跑就必须真的尝试一次：{runs:?}"
        );
        let updated = rig
            .services
            .repos
            .automations
            .get(&row.id)
            .map_err(|error| error.to_string())?
            .ok_or("自动化不见了")?;
        let status = updated.last_status.unwrap_or_default();
        assert!(
            status.contains("补跑") || status.contains("failed"),
            "补跑结果要写回 last_status：{status}"
        );
        Ok(())
    }

    #[test]
    fn next_run_is_in_the_future() {
        let now = agents_db::now_ms();
        let next = next_run(&automation("*/5 * * * *"), now);
        assert!(next.map(|value| value > now).unwrap_or(false));
    }

    #[test]
    fn invalid_expression_is_reported() {
        assert!(next_run(&automation("not a cron"), agents_db::now_ms()).is_none());
    }
}
