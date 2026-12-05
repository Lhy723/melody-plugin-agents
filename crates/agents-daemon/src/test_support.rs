//! 单测用的 daemon 装配：临时目录 + 真 SQLite + 真仓储 + 消息总线。
//!
//! 只做「把 `main.rs` 的装配抽出来给测试用」这一件事，不含任何业务断言。
//! 三个临时目录必须活到测试结束（`TempDir` 的 Drop 会删目录），因此和
//! `Services` 一起放在 [`TestRig`] 里。

#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use agents_db::{CustomAgent, CustomAgentRepo, Db, Workspace};
use tokio::sync::{mpsc, Notify};

use crate::acp_manager::AcpManager;
use crate::bridge_server::TaskService;
use crate::browser_session::BrowserSession;
use crate::bus::{Msg, Services};
use crate::delegations::Delegations;
use crate::env::DaemonEnv;
use crate::pty::PtyRuntime;
use crate::store::Repos;

/// 一条测试用的 daemon 装配。
pub struct TestRig {
    /// 共享服务句柄。
    pub services: Services,
    /// 主循环消息接收端（测试自己消费）。
    pub rx: mpsc::Receiver<Msg>,
    /// 配置目录（数据库、state.json 在这里）。
    pub config: tempfile::TempDir,
    /// 授权目录。
    pub authorized: tempfile::TempDir,
    /// 插件包目录。
    pub plugin: tempfile::TempDir,
}

impl TestRig {
    /// 基础装配（没有自定义 Agent、没有工作区）。
    pub fn new() -> Result<Self, String> {
        Self::build(Vec::new())
    }

    /// 带一个自定义 Agent 的装配（用假 ACP 可执行文件验证委托链路）。
    pub fn with_custom_agent(agent: CustomAgent) -> Result<Self, String> {
        Self::build(vec![agent])
    }

    fn build(agents: Vec<CustomAgent>) -> Result<Self, String> {
        let config =
            tempfile::tempdir().map_err(|error| format!("创建临时配置目录失败：{error}"))?;
        let authorized =
            tempfile::tempdir().map_err(|error| format!("创建临时授权目录失败：{error}"))?;
        let plugin =
            tempfile::tempdir().map_err(|error| format!("创建临时插件目录失败：{error}"))?;
        let db = crate::open_database(&config.path().join("agents.db"))?;
        if !agents.is_empty() {
            let repo = CustomAgentRepo::new(db.clone());
            for agent in &agents {
                repo.insert(agent)
                    .map_err(|error| format!("写入自定义 Agent 失败：{error}"))?;
            }
        }
        let repos = Repos::new(db.clone());
        let registry = Arc::new(crate::adapters::build_registry(&db));
        let (tx, rx) = mpsc::channel(512);
        let config_path = config.path().to_path_buf();
        let services = Services {
            env: DaemonEnv::new(
                config.path(),
                plugin.path(),
                vec![authorized.path().to_path_buf()],
            ),
            authorized: Arc::new(RwLock::new(vec![authorized.path().to_path_buf()])),
            default_agent: Arc::new(RwLock::new("claude-code".to_string())),
            max_delegation_depth: Arc::new(std::sync::atomic::AtomicU8::new(2)),
            db,
            repos,
            registry,
            acp: AcpManager::new(),
            pty: PtyRuntime::new(),
            worktrees: Arc::new(Mutex::new(BTreeMap::new())),
            cron_wake: Arc::new(Notify::new()),
            cancel_notify: Arc::new(Notify::new()),
            tx,
            cancelled: Arc::new(AtomicBool::new(false)),
            tasks: Arc::new(RwLock::new(None)),
            browser: BrowserSession::with_default_transport().with_config_dir(&config_path),
            mcp: crate::mcp_session::McpSession::offline(config_path.join("mcp.json")),
            delegations: Delegations::new(),
            message_pages: Arc::new(Mutex::new(BTreeMap::new())),
            file_tabs: crate::file_tabs::FileTabs::new(),
            open_files: crate::open_files::OpenFiles::new(),
            agent_status: Arc::new(Mutex::new(BTreeMap::new())),
            automation_running: Arc::new(Mutex::new(BTreeMap::new())),
            pending_seeds: Arc::new(Mutex::new(BTreeMap::new())),
            publisher: crate::sink::Publisher::discarding(),
            host_protocol: Arc::new(std::sync::atomic::AtomicU32::new(2)),
            host_request_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pending_host_actions: Arc::new(Mutex::new(BTreeMap::new())),
        };
        Ok(Self {
            services,
            rx,
            config,
            authorized,
            plugin,
        })
    }

    /// 授权目录里的一个子目录（给脚手架 / 文件测试用）。
    pub fn authorized_subdir(&self, name: &str) -> Result<PathBuf, String> {
        let path = self.authorized.path().join(name);
        std::fs::create_dir_all(&path).map_err(|error| format!("创建测试子目录失败：{error}"))?;
        Ok(path)
    }

    /// 插入一个工作区（同步，供 `#[test]` / `#[tokio::test]` 用）。
    pub fn add_workspace_blocking(
        &self,
        name: &str,
        root: &std::path::Path,
    ) -> Result<Workspace, String> {
        let workspace = Workspace::new(name, root.to_string_lossy().to_string());
        self.services
            .repos
            .workspaces
            .insert(&workspace)
            .map_err(|error| error.to_string())?;
        Ok(workspace)
    }

    /// 装一个桥接任务表（委托 / 桥接共享任务表的测试用）。
    pub fn install_tasks(&self) -> Arc<TaskService> {
        let service = Arc::new(TaskService::new(self.services.clone()));
        if let Ok(mut slot) = self.services.tasks.write() {
            *slot = Some(Arc::clone(&service));
        }
        service
    }

    /// 取出所有已经排队的消息（包含 `Update` 之外的 `AutomationFinished` 等）。
    pub fn messages(&mut self) -> Vec<Msg> {
        let mut messages = Vec::new();
        while let Ok(message) = self.rx.try_recv() {
            messages.push(message);
        }
        messages
    }

    /// 取出所有已经排队的 `ViewUpdate`。
    pub fn updates(&mut self) -> Vec<agents_ui::ViewUpdate> {
        let mut updates = Vec::new();
        while let Ok(message) = self.rx.try_recv() {
            if let Msg::Update(update) = message {
                updates.push(update);
            }
        }
        updates
    }

    /// 是否有某个谓词命中的更新。
    pub fn saw_update(&mut self, predicate: impl Fn(&agents_ui::ViewUpdate) -> bool) -> bool {
        self.updates().iter().any(predicate)
    }

    /// 数据库句柄（断言行变化用）。
    pub fn db(&self) -> Db {
        self.services.db.clone()
    }
}
