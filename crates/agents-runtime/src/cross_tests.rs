//! 跨模块联动测试。
//!
//! 单模块测试各自验证自己的契约；这里只验证「拼起来还成立」的三条关键链路：
//! 1. Cron 到期 → 生成待办 → TodoRunner 建 Worktree 并跑完进 Review；
//! 2. Token 统计产出 `DrawCmd` → `ViewNode::Canvas` 校验通过（宿主会拒绝越界画布）；
//! 3. 备份 + WebDAV 之外的服务关闭幂等（已在 server 单测覆盖），这里不重复。

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{FixedOffset, NaiveDate};

use crate::cron::{local_ms, AutomationSpec, CronScheduler};
use crate::error::{RuntimeError, RuntimeResult};
use crate::todos::{
    task_from_automation, AgentExecutor, AgentRunRequest, AgentRunResult, MergeReport, TodoMerger,
    TodoRunReport, TodoRunner, TodoRunnerConfig, TodoStatus, TodoStore, TodoTask, WorktreeInfo,
    WorktreeProvisioner,
};
use crate::tokens::{TokenAnalytics, UsageRow, HEATMAP_HEIGHT, HEATMAP_WIDTH};
use agents_protocol::ViewNode;

// ── 极简端口替身（只实现联动需要的路径）─────────────────────────────────────

struct SimpleStore {
    tasks: Mutex<Vec<TodoTask>>,
}

impl SimpleStore {
    fn new(tasks: Vec<TodoTask>) -> Arc<Self> {
        Arc::new(Self {
            tasks: Mutex::new(tasks),
        })
    }

    fn status_of(&self, id: &str) -> Option<TodoStatus> {
        self.tasks.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|task| task.id == id)
                .map(|task| task.status)
        })
    }
}

#[async_trait]
impl TodoStore for SimpleStore {
    async fn list_ready(&self, limit: usize) -> RuntimeResult<Vec<TodoTask>> {
        let guard = self
            .tasks
            .lock()
            .map_err(|_| RuntimeError::todo("锁被污染"))?;
        Ok(guard
            .iter()
            .filter(|task| task.status == TodoStatus::Queued)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn claim(&self, id: &str) -> RuntimeResult<Option<TodoTask>> {
        let mut guard = self
            .tasks
            .lock()
            .map_err(|_| RuntimeError::todo("锁被污染"))?;
        let Some(task) = guard.iter_mut().find(|task| task.id == id) else {
            return Ok(None);
        };
        if task.status != TodoStatus::Queued {
            return Ok(None);
        }
        task.status = TodoStatus::Running;
        Ok(Some(task.clone()))
    }

    async fn finish(&self, id: &str, status: TodoStatus, _summary: &str) -> RuntimeResult<()> {
        if let Ok(mut guard) = self.tasks.lock() {
            if let Some(task) = guard.iter_mut().find(|task| task.id == id) {
                task.status = status;
            }
        }
        Ok(())
    }

    async fn fail(&self, id: &str, _error: &str) -> RuntimeResult<()> {
        if let Ok(mut guard) = self.tasks.lock() {
            if let Some(task) = guard.iter_mut().find(|task| task.id == id) {
                task.status = TodoStatus::Failed;
            }
        }
        Ok(())
    }

    async fn set_worktree(&self, _id: &str, _path: &Path) -> RuntimeResult<()> {
        Ok(())
    }

    async fn set_branch(&self, _id: &str, _branch: &str) -> RuntimeResult<()> {
        Ok(())
    }
}

struct SimpleProvisioner;

#[async_trait]
impl WorktreeProvisioner for SimpleProvisioner {
    async fn create(&self, repo: &Path, branch: &str) -> RuntimeResult<WorktreeInfo> {
        Ok(WorktreeInfo {
            path: repo.join(".worktrees").join(branch.replace('/', "-")),
            branch: branch.to_string(),
        })
    }

    async fn remove(&self, _worktree: &Path, _delete_branch: bool) -> RuntimeResult<()> {
        Ok(())
    }

    async fn diff_summary(&self, _worktree: &Path, _base: &str) -> RuntimeResult<String> {
        Ok("M src/lib.rs".to_string())
    }
}

struct SimpleExecutor;

#[async_trait]
impl AgentExecutor for SimpleExecutor {
    async fn run(&self, request: AgentRunRequest) -> RuntimeResult<AgentRunResult> {
        Ok(AgentRunResult {
            summary: format!("完成 {}", request.todo_id),
            diff: "M src/lib.rs".to_string(),
            success: true,
            session_id: None,
        })
    }

    async fn cancel(&self, _run_id: &str) -> RuntimeResult<()> {
        Ok(())
    }
}

struct SimpleMerger;

#[async_trait]
impl TodoMerger for SimpleMerger {
    async fn merge(
        &self,
        _worktree: &Path,
        _branch: &str,
        _base: &str,
    ) -> RuntimeResult<MergeReport> {
        Ok(MergeReport {
            merged: true,
            conflict: None,
        })
    }
}

// ── 1. Cron → Todo ─────────────────────────────────────────────────────────

#[tokio::test]
async fn cron_due_enqueues_a_todo_and_the_runner_executes_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let zone = FixedOffset::east_opt(8 * 3600).ok_or("时区非法")?;
    let mut cron = CronScheduler::with_offset(zone);
    cron.upsert(AutomationSpec::new("nightly", "*/5 * * * *").named("夜间巡检"))?;

    let fire = {
        let date = NaiveDate::from_ymd_opt(2026, 12, 5).ok_or("日期非法")?;
        let naive = date.and_hms_opt(12, 5, 0).ok_or("时间非法")?;
        local_ms(zone, naive).ok_or("时间戳非法")?
    };
    let due = cron.due(fire);
    assert_eq!(due, vec!["nightly".to_string()]);
    assert!(cron.mark_run("nightly", fire));
    assert!(cron.due(fire + 30_000).is_empty(), "同一分钟必须去重");

    // 到期 → 入队。
    let temp = tempfile::TempDir::new()?;
    let task = task_from_automation("nightly", "夜间巡检", "检查构建", temp.path());
    assert_eq!(task.id, "auto-nightly");
    let store = SimpleStore::new(vec![task]);

    let runner = Arc::new(TodoRunner::new(
        store.clone(),
        Arc::new(SimpleProvisioner),
        Arc::new(SimpleExecutor),
        Arc::new(SimpleMerger),
        TodoRunnerConfig {
            max_parallel: 1,
            ..TodoRunnerConfig::default()
        },
    )?);
    let reports: Vec<TodoRunReport> = runner.pump().await?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, TodoStatus::Review);
    assert_eq!(store.status_of("auto-nightly"), Some(TodoStatus::Review));
    assert!(reports[0].summary.contains("auto-nightly"));
    Ok(())
}

// ── 2. Token Canvas → 宿主 ViewNode 校验 ───────────────────────────────────

#[test]
fn token_canvases_pass_host_validation() -> Result<(), Box<dyn std::error::Error>> {
    let mut rows = Vec::new();
    for day in 0..120u32 {
        let date = NaiveDate::from_ymd_opt(2026, 8, 1).ok_or("日期非法")?
            + chrono::Duration::days(day as i64);
        rows.push(UsageRow::new(
            date.format("%Y-%m-%d").to_string(),
            "claude",
            "claude-sonnet-4-5",
            1_000 + day as u64,
            200,
            50,
            5,
        ));
    }
    let analytics = TokenAnalytics::with_builtin_prices(rows);

    let trend = ViewNode::Canvas {
        id: "token-trend-1".to_string(),
        width: 880.0,
        height: 240.0,
        commands: analytics.trend_canvas(880.0, 240.0),
    };
    trend
        .validate()
        .map_err(|error| format!("趋势图未通过协议校验：{error}"))?;

    let heatmap = ViewNode::Canvas {
        id: "token-heatmap-1".to_string(),
        width: HEATMAP_WIDTH,
        height: HEATMAP_HEIGHT,
        commands: analytics.heatmap_canvas(),
    };
    heatmap
        .validate()
        .map_err(|error| format!("热力图未通过协议校验：{error}"))?;

    // 预算红线：两张图都远低于 4096 条。
    let command_count = match (&trend, &heatmap) {
        (ViewNode::Canvas { commands: a, .. }, ViewNode::Canvas { commands: b, .. }) => {
            a.len() + b.len()
        }
        _ => 0,
    };
    assert!(command_count <= 4096, "指令总数 {command_count} 超预算");
    Ok(())
}

// ── 3. 骨架 + Skills：同一份配置目录互不踩踏 ───────────────────────────────

#[test]
fn skills_index_and_boot_scaffold_live_in_separate_paths() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::TempDir::new()?;
    let config = temp.path().join("config");
    let mut registry = crate::skills::SkillsRegistry::new(&config, vec![]);
    registry.load()?;
    registry.save()?;
    assert_eq!(registry.index_path(), config.join("skills.json"));

    let options =
        crate::boot::BootOptions::new(temp.path(), "demo", crate::boot::TemplateKind::RustCli);
    let result = crate::boot::BootScaffolder::new().scaffold(&options)?;
    assert!(result.project_dir.join("Cargo.toml").is_file());
    assert!(
        !result.project_dir.join("skills.json").exists(),
        "脚手架不应写插件配置"
    );
    Ok(())
}
