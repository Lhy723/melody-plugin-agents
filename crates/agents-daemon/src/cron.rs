//! Cron 自动化调度器。
//!
//! 设计要点（docs/07 的「空闲零轮询」验收项）：
//!
//! - **不轮询**：每次都用 `tokio::time::sleep_until` 睡到「下一次到期时间」；
//!   自动化增删/启停通过 [`Services::cron_wake`] 立刻唤醒重算；
//! - **跳过重叠**：上一条运行还没结束时，到点直接记「已跳过」而不是并发再拉
//!   一个 Agent 进程（每个自动化最多一个在跑的会话）；
//! - **失火不补**：daemon 离线期间错过的批次不会在启动时补跑，只从「现在」开始
//!   计算下一次；跳过时写 `last_status`。

use std::collections::{BTreeMap, BTreeSet};

use agents_db::Automation;
use agents_runtime::cron::{AutomationSpec, CronScheduler};

use crate::bus::{ReloadWhat, Services};
use crate::effects::{automation_next_run, run_automation, AutomationDispatch};

/// 启动调度任务，返回句柄。
pub fn spawn(services: Services) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut scheduler = CronScheduler::new();
        // 自动化 id → 它最近一次触发创建的会话（用来判断是否还在跑）。
        let mut last_session: BTreeMap<String, String> = BTreeMap::new();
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
        let spec = AutomationSpec::new(automation.id.clone(), automation.cron_expr.clone())
            .named(automation.name.clone())
            .enabled(true);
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

    fn automation(expr: &str) -> Automation {
        Automation::new("w", "每日构建", expr)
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
