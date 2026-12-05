//! 多 Agent 看板状态（纯函数）。
//!
//! 看板只是 `sessions` 的内存投影：daemon 把每个运行中的会话 upsert 进来，
//! 这里负责排序（置顶 → 活跃度 → 最近更新）、筛选（状态 / Agent / 关键词）、
//! 进度与耗时推导。没有 IO、没有锁，方便在 UI 线程里直接算。
//!
//! 进度不是必填项：没有上报百分比时按状态给一个**保守**的估计
//! （运行中 50%、待审批 70%、待审查 90%、终态 100%），并在文档里写明这是估计值。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 看板上的会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardStatus {
    /// 运行中。
    Running,
    /// 等待权限审批。
    WaitingApproval,
    /// 待人工审查（例如待办已产出 Diff）。
    Review,
    /// 已完成。
    Done,
    /// 失败。
    Failed,
    /// 空闲。
    Idle,
}

impl BoardStatus {
    /// 排序权重（越小越靠前）。
    pub fn rank(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::WaitingApproval => 1,
            Self::Review => 2,
            Self::Idle => 3,
            Self::Failed => 4,
            Self::Done => 5,
        }
    }

    /// 是否处于活跃状态（会出现在默认看板里）。
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }

    /// 是否终态。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }

    /// 没有上报百分比时的估计进度（0..=1）。
    pub fn estimated_progress(self) -> f32 {
        match self {
            Self::Running => 0.5,
            Self::WaitingApproval => 0.7,
            Self::Review => 0.9,
            Self::Done | Self::Failed => 1.0,
            Self::Idle => 0.0,
        }
    }

    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Review => "review",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Idle => "idle",
        }
    }
}

/// 一次 Agent 运行的内存快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunSnapshot {
    /// 运行 id（唯一键）。
    pub run_id: String,
    /// 会话 id（点卡片跳转用）。
    pub session_id: String,
    /// Agent 标识。
    pub agent: String,
    /// 会话标题。
    pub title: String,
    /// 状态。
    pub status: BoardStatus,
    /// 上报进度（0..=100，`None` 表示按状态估计）。
    pub progress: Option<u8>,
    /// 当前工具名。
    pub current_tool: Option<String>,
    /// 最近一行输出。
    pub last_line: Option<String>,
    /// 输入 token。
    pub input_tokens: u64,
    /// 输出 token。
    pub output_tokens: u64,
    /// 是否置顶。
    pub pinned: bool,
    /// 是否静音通知。
    pub muted: bool,
    /// 开始时间（毫秒时间戳）。
    pub started_at_ms: i64,
    /// 最后更新时间（毫秒时间戳）。
    pub updated_at_ms: i64,
}

impl AgentRunSnapshot {
    /// 构造一张卡片（未置顶、未静音、无进度）。
    pub fn new(
        run_id: impl Into<String>,
        session_id: impl Into<String>,
        agent: impl Into<String>,
        title: impl Into<String>,
        status: BoardStatus,
        started_at_ms: i64,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            session_id: session_id.into(),
            agent: agent.into(),
            title: title.into(),
            status,
            progress: None,
            current_tool: None,
            last_line: None,
            input_tokens: 0,
            output_tokens: 0,
            pinned: false,
            muted: false,
            started_at_ms,
            updated_at_ms: started_at_ms,
        }
    }

    /// 设置进度（超过 100 会被夹住）。
    pub fn with_progress(mut self, progress: u8) -> Self {
        self.progress = Some(progress.min(100));
        self
    }

    /// 设置当前工具与最近输出。
    pub fn with_activity(mut self, tool: impl Into<String>, last_line: impl Into<String>) -> Self {
        self.current_tool = Some(tool.into());
        self.last_line = Some(last_line.into());
        self
    }

    /// 设置 token。
    pub fn with_tokens(mut self, input: u64, output: u64) -> Self {
        self.input_tokens = input;
        self.output_tokens = output;
        self
    }

    /// 进度（0..=1）：优先用上报值，否则按状态估计。
    pub fn progress_ratio(&self) -> f32 {
        match self.progress {
            Some(percent) => (percent as f32 / 100.0).clamp(0.0, 1.0),
            None => self.status.estimated_progress(),
        }
    }

    /// 耗时（毫秒）：终态用 `updated_at - started_at`，否则用 `now - started_at`。
    pub fn elapsed_ms(&self, now_ms: i64) -> i64 {
        let end = if self.status.is_terminal() {
            self.updated_at_ms
        } else {
            now_ms
        };
        (end - self.started_at_ms).max(0)
    }

    /// 总 token。
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// 看板筛选条件。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardFilter {
    /// 只保留这些状态（空 = 全部）。
    pub statuses: Vec<BoardStatus>,
    /// 只保留该 Agent。
    pub agent: Option<String>,
    /// 标题/Agent/会话 id 的关键词（大小写不敏感）。
    pub query: Option<String>,
    /// 是否包含非活跃会话（默认包含，UI 可切成只看活跃）。
    pub include_idle: bool,
}

impl BoardFilter {
    /// 全量筛选。
    pub fn all() -> Self {
        Self {
            statuses: Vec::new(),
            agent: None,
            query: None,
            include_idle: true,
        }
    }

    /// 只保留给定状态。
    pub fn with_statuses(mut self, statuses: Vec<BoardStatus>) -> Self {
        self.statuses = statuses;
        self
    }

    /// 只保留给定 Agent。
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// 关键词。
    pub fn with_query(mut self, query: impl Into<String>) -> Self {
        self.query = Some(query.into());
        self
    }

    /// 只看活跃会话。
    pub fn active_only(mut self) -> Self {
        self.include_idle = false;
        self
    }

    fn matches(&self, run: &AgentRunSnapshot) -> bool {
        if !self.statuses.is_empty() && !self.statuses.contains(&run.status) {
            return false;
        }
        if let Some(agent) = &self.agent {
            if !run.agent.eq_ignore_ascii_case(agent) {
                return false;
            }
        }
        if !self.include_idle && !run.status.is_active() && run.status != BoardStatus::Review {
            return false;
        }
        if let Some(query) = &self.query {
            let needle = query.trim().to_lowercase();
            if !needle.is_empty() {
                let haystack = format!(
                    "{} {} {}",
                    run.title.to_lowercase(),
                    run.agent.to_lowercase(),
                    run.session_id.to_lowercase()
                );
                if !haystack.contains(&needle) {
                    return false;
                }
            }
        }
        true
    }
}

/// 一张排好序的看板卡片。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardEntry {
    /// 运行快照。
    pub run: AgentRunSnapshot,
    /// 进度（0..=1）。
    pub progress: f32,
    /// 耗时（毫秒）。
    pub elapsed_ms: i64,
}

/// 看板状态。
#[derive(Debug, Clone, Default)]
pub struct BoardState {
    runs: BTreeMap<String, AgentRunSnapshot>,
}

impl BoardState {
    /// 空看板。
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入或更新；返回 `true` 表示新增。
    pub fn upsert(&mut self, run: AgentRunSnapshot) -> bool {
        let is_new = !self.runs.contains_key(&run.run_id);
        self.runs.insert(run.run_id.clone(), run);
        is_new
    }

    /// 移除；返回是否真的删掉了。
    pub fn remove(&mut self, run_id: &str) -> bool {
        self.runs.remove(run_id).is_some()
    }

    /// 卡片数。
    pub fn len(&self) -> usize {
        self.runs.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// 取一张卡片。
    pub fn get(&self, run_id: &str) -> Option<&AgentRunSnapshot> {
        self.runs.get(run_id)
    }

    /// 置顶/取消置顶。
    pub fn set_pinned(&mut self, run_id: &str, pinned: bool) -> bool {
        match self.runs.get_mut(run_id) {
            Some(run) => {
                run.pinned = pinned;
                true
            }
            None => false,
        }
    }

    /// 静音/取消静音。
    pub fn set_muted(&mut self, run_id: &str, muted: bool) -> bool {
        match self.runs.get_mut(run_id) {
            Some(run) => {
                run.muted = muted;
                true
            }
            None => false,
        }
    }

    /// 筛选 + 排序后的卡片。
    ///
    /// 排序规则：置顶优先 → 状态权重（运行中 > 待审批 > 待审查 > 空闲 > 失败 > 完成）
    /// → 最近更新优先 → run_id（保证结果稳定）。
    pub fn entries(&self, filter: &BoardFilter, now_ms: i64) -> Vec<BoardEntry> {
        let mut entries: Vec<BoardEntry> = self
            .runs
            .values()
            .filter(|run| filter.matches(run))
            .map(|run| BoardEntry {
                run: run.clone(),
                progress: run.progress_ratio(),
                elapsed_ms: run.elapsed_ms(now_ms),
            })
            .collect();
        entries.sort_by(|left, right| {
            right
                .run
                .pinned
                .cmp(&left.run.pinned)
                .then_with(|| left.run.status.rank().cmp(&right.run.status.rank()))
                .then_with(|| right.run.updated_at_ms.cmp(&left.run.updated_at_ms))
                .then_with(|| left.run.run_id.cmp(&right.run.run_id))
        });
        entries
    }

    /// 建议列数：活跃卡片 ≤2 用 2 列，≤6 用 3 列，再多用 4 列。
    pub fn suggested_columns(&self) -> u8 {
        let active = self
            .runs
            .values()
            .filter(|run| run.status.is_active() || run.status == BoardStatus::Review)
            .count();
        match active {
            0..=2 => 2,
            3..=6 => 3,
            _ => 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(run_id: &str, status: BoardStatus, updated_at_ms: i64) -> AgentRunSnapshot {
        let mut run = AgentRunSnapshot::new(
            run_id,
            format!("session-{run_id}"),
            "claude",
            format!("任务 {run_id}"),
            status,
            1_000,
        );
        run.updated_at_ms = updated_at_ms;
        run
    }

    #[test]
    fn upsert_deduplicates_and_removes() -> Result<(), Box<dyn std::error::Error>> {
        let mut board = BoardState::new();
        assert!(board.upsert(snapshot("a", BoardStatus::Running, 2_000)));
        assert!(!board.upsert(snapshot("a", BoardStatus::Running, 3_000)));
        assert_eq!(board.len(), 1);
        assert_eq!(board.get("a").ok_or("缺少 a")?.updated_at_ms, 3_000);
        assert!(board.remove("a"));
        assert!(!board.remove("a"));
        assert!(board.is_empty());
        Ok(())
    }

    #[test]
    fn pinned_and_active_cards_sort_first() -> Result<(), Box<dyn std::error::Error>> {
        let mut board = BoardState::new();
        board.upsert(snapshot("done", BoardStatus::Done, 9_000));
        board.upsert(snapshot("idle", BoardStatus::Idle, 8_000));
        board.upsert(snapshot("running", BoardStatus::Running, 1_000));
        board.upsert(snapshot("pinned", BoardStatus::Done, 100));
        assert!(board.set_pinned("pinned", true));

        let entries = board.entries(&BoardFilter::all(), 10_000);
        let order: Vec<&str> = entries
            .iter()
            .map(|entry| entry.run.run_id.as_str())
            .collect();
        assert_eq!(order, vec!["pinned", "running", "idle", "done"]);
        Ok(())
    }

    #[test]
    fn filters_by_status_agent_and_query() -> Result<(), Box<dyn std::error::Error>> {
        let mut board = BoardState::new();
        board.upsert(snapshot("a", BoardStatus::Running, 1_000));
        let mut codex = snapshot("b", BoardStatus::WaitingApproval, 2_000);
        codex.agent = "codex".to_string();
        codex.title = "重构登录页".to_string();
        board.upsert(codex);
        board.upsert(snapshot("c", BoardStatus::Done, 3_000));

        let running = board.entries(
            &BoardFilter::all().with_statuses(vec![BoardStatus::Running]),
            5_000,
        );
        assert_eq!(running.len(), 1);

        let codex_only = board.entries(&BoardFilter::all().with_agent("CODEX"), 5_000);
        assert_eq!(codex_only.len(), 1);
        assert_eq!(codex_only[0].run.run_id, "b");

        let searched = board.entries(&BoardFilter::all().with_query("登录"), 5_000);
        assert_eq!(searched.len(), 1);

        let active = board.entries(&BoardFilter::all().active_only(), 5_000);
        assert_eq!(active.len(), 2, "运行中 + 待审批");
        Ok(())
    }

    #[test]
    fn progress_and_elapsed_are_derived() -> Result<(), Box<dyn std::error::Error>> {
        let mut run = snapshot("a", BoardStatus::Running, 1_000);
        assert!(
            (run.progress_ratio() - 0.5).abs() < f32::EPSILON,
            "运行中估计 50%"
        );
        run = run.with_progress(250);
        assert!(
            (run.progress_ratio() - 1.0).abs() < f32::EPSILON,
            "进度必须被夹住"
        );
        assert_eq!(run.elapsed_ms(3_000), 2_000);

        let mut done = snapshot("b", BoardStatus::Done, 4_000);
        done.started_at_ms = 1_000;
        assert!((done.progress_ratio() - 1.0).abs() < f32::EPSILON);
        assert_eq!(done.elapsed_ms(99_999), 3_000, "终态用 updated_at 固定耗时");

        let mut waiting = snapshot("c", BoardStatus::WaitingApproval, 1_000);
        waiting.started_at_ms = 2_000;
        assert_eq!(waiting.elapsed_ms(1_000), 0, "负耗时必须夹到 0");
        Ok(())
    }

    #[test]
    fn pin_mute_and_columns() -> Result<(), Box<dyn std::error::Error>> {
        let mut board = BoardState::new();
        for index in 0..5 {
            board.upsert(snapshot(
                &format!("r{index}"),
                BoardStatus::Running,
                1_000 + index,
            ));
        }
        assert_eq!(board.suggested_columns(), 3);
        assert!(board.set_muted("r0", true));
        assert!(board.get("r0").ok_or("缺少 r0")?.muted);
        assert!(!board.set_muted("missing", true));
        for index in 0..3 {
            board.upsert(snapshot(
                &format!("extra{index}"),
                BoardStatus::Idle,
                2_000 + index,
            ));
        }
        // 5 个活跃 → 3 列；第 6 个仍是 3 列，第 7 个才升到 4 列。
        board.upsert(snapshot("sixth", BoardStatus::Running, 5_000));
        assert_eq!(board.suggested_columns(), 3);
        board.upsert(snapshot("seventh", BoardStatus::Running, 6_000));
        assert_eq!(board.suggested_columns(), 4);
        Ok(())
    }

    #[test]
    fn entries_carry_tokens_and_activity() -> Result<(), Box<dyn std::error::Error>> {
        let mut board = BoardState::new();
        let run = snapshot("a", BoardStatus::Running, 2_000)
            .with_activity("Edit", "正在修改 src/main.rs")
            .with_tokens(1_200, 300);
        board.upsert(run);
        let entries = board.entries(&BoardFilter::all(), 2_500);
        assert_eq!(entries[0].run.total_tokens(), 1_500);
        assert_eq!(entries[0].elapsed_ms, 1_500);
        assert_eq!(entries[0].run.current_tool.as_deref(), Some("Edit"));
        Ok(())
    }
}
