//! 仓储集合：把 `agents-db` 的 12 个仓储一次装好。
//!
//! `*Repo` 本身不实现 `Clone`（它们只是 `Db` 的薄包装），所以 `Repos` 手写
//! `Clone`：克隆 = 用同一个 `Db` 再构造一遍全部仓储。成本与 12 次 `Arc::clone`
//! 相当，换来的是调用点写 `repos.sessions.list(...)` 这种最直白的形态，不必
//! 在每次使用时临时构造。

use agents_db::{
    AutomationRepo, AutomationRunRepo, CustomAgentRepo, Db, DelegationRepo, McpServerRepo,
    MessageRepo, RepoConnectionRepo, SessionRepo, SkillRepo, SyncConfigRepo, TagRepo, TodoRepo,
    TokenUsageRepo, WorkspaceRepo,
};

/// 全部仓储的集合。
pub struct Repos {
    /// 数据库连接（克隆时复用）。
    db: Db,
    /// 工作区。
    pub workspaces: WorkspaceRepo,
    /// 会话。
    pub sessions: SessionRepo,
    /// 消息。
    pub messages: MessageRepo,
    /// 待办。
    pub todos: TodoRepo,
    /// 自动化。
    pub automations: AutomationRepo,
    /// 自动化运行历史。
    pub automation_runs: AutomationRunRepo,
    /// Token 用量。
    pub tokens: TokenUsageRepo,
    /// 技能。
    pub skills: SkillRepo,
    /// MCP Server。
    pub mcp: McpServerRepo,
    /// 仓库连接。
    pub repos: RepoConnectionRepo,
    /// 同步配置。
    pub sync: SyncConfigRepo,
    /// 标签。
    pub tags: TagRepo,
    /// 自定义 Agent。
    pub custom_agents: CustomAgentRepo,
    /// 委托任务（重启后仍可查的持久化历史）。
    pub delegations: DelegationRepo,
}

impl Clone for Repos {
    fn clone(&self) -> Self {
        Self::new(self.db.clone())
    }
}

impl Repos {
    /// 用同一个数据库连接构造全部仓储。
    pub fn new(db: Db) -> Self {
        Self {
            workspaces: WorkspaceRepo::new(db.clone()),
            sessions: SessionRepo::new(db.clone()),
            messages: MessageRepo::new(db.clone()),
            todos: TodoRepo::new(db.clone()),
            automations: AutomationRepo::new(db.clone()),
            automation_runs: AutomationRunRepo::new(db.clone()),
            tokens: TokenUsageRepo::new(db.clone()),
            skills: SkillRepo::new(db.clone()),
            mcp: McpServerRepo::new(db.clone()),
            repos: RepoConnectionRepo::new(db.clone()),
            sync: SyncConfigRepo::new(db.clone()),
            tags: TagRepo::new(db.clone()),
            custom_agents: CustomAgentRepo::new(db.clone()),
            delegations: DelegationRepo::new(db.clone()),
            db,
        }
    }

    /// 底层连接。
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// 一份独立的工作区仓储（闭包里按值捕获时用）。
    pub fn workspaces(&self) -> WorkspaceRepo {
        WorkspaceRepo::new(self.db.clone())
    }

    /// 一份独立的会话仓储。
    pub fn sessions(&self) -> SessionRepo {
        SessionRepo::new(self.db.clone())
    }

    /// 一份独立的消息仓储。
    pub fn messages(&self) -> MessageRepo {
        MessageRepo::new(self.db.clone())
    }

    /// 一份独立的待办仓储。
    pub fn todos(&self) -> TodoRepo {
        TodoRepo::new(self.db.clone())
    }

    /// 一份独立的自动化仓储。
    pub fn automations(&self) -> AutomationRepo {
        AutomationRepo::new(self.db.clone())
    }

    /// 一份独立的 Token 用量仓储。
    pub fn tokens(&self) -> TokenUsageRepo {
        TokenUsageRepo::new(self.db.clone())
    }

    /// 一份独立的技能仓储。
    pub fn skills(&self) -> SkillRepo {
        SkillRepo::new(self.db.clone())
    }

    /// 一份独立的 MCP Server 仓储。
    pub fn mcp(&self) -> McpServerRepo {
        McpServerRepo::new(self.db.clone())
    }

    /// 一份独立的仓库连接仓储。
    pub fn repo_connections(&self) -> RepoConnectionRepo {
        RepoConnectionRepo::new(self.db.clone())
    }
}
