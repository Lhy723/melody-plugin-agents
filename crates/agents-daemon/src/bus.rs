//! 主循环的消息总线和后台任务句柄。
//!
//! 并发模型是「单线程状态机 + 多生产者消息总线」：
//!
//! - **只有主循环**持有 `App`（UI 状态、Turn 缓冲、设置快照），因此不需要给
//!   状态机加锁，也不会出现「两个 effect 同时改 sessions 列表」的竞态；
//! - 所有后台任务（stdin 读线程、ACP 事件消费、PTY 转发、桥接连接、定时器）
//!   都只往这条总线发 [`Msg`]，需要回写状态就再发一条，而不是直接碰 `App`；
//! - 后台任务需要的外部能力收敛在 [`Services`] 里：全部是 `Clone` 的句柄
//!   （数据库、仓储、PTY、ACP 管理器、发送端、取消标记）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use agents_acp::{PromptOutcome, SessionEvent};
use agents_db::Db;
use agents_protocol::HostFrame;
use agents_ui::{Effect, MessageVm, ViewUpdate};
use tokio::sync::{mpsc, Notify};

use crate::acp_manager::AcpManager;
use crate::env::DaemonEnv;
use crate::pty::PtyRuntime;
use crate::settings::Settings;
use crate::sink::Publisher;
use crate::store::Repos;

/// 一个等待宿主回填的宿主动作（`pick_path` / `authorize_dir`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHostAction {
    /// 动作类型：`pick_path` / `authorize_dir`。
    pub kind: String,
    /// 插件侧的业务用途：`workspace` / `office` / `file` / `reload`。
    pub purpose: String,
}

/// 需要主循环重新加载的数据域。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadWhat {
    /// 工作区列表。
    Workspaces,
    /// 会话列表。
    Sessions,
    /// 会话列表 + 当前会话消息（切换工作区后 UI 会自动选中第一个会话）。
    WorkspaceSessions,
    /// 某个会话的消息。
    Messages(String),
    /// 待办列表。
    Todos,
    /// Token 统计。
    Tokens,
    /// 技能列表。
    Skills,
    /// MCP Server 列表。
    Mcp,
    /// 自动化列表。
    Automations,
    /// 同步配置。
    SyncConfigs,
    /// 文件树。
    FileTree,
    /// 今日用量。
    UsageToday,
    /// 多 Agent 看板。
    Board,
    /// 仓库连接列表。
    RepoConnections,
    /// 委托任务列表。
    Delegations,
}

/// 主循环消息。
pub enum Msg {
    /// 宿主帧（stdin 读线程）。
    Host(HostFrame),
    /// 一行输入无法解码（已消费整行，可以继续读下一行）。
    DecodeError(String),
    /// stdin EOF。
    Eof,
    /// 一批 Effect（同一批内顺序执行）。
    Effects(Vec<Effect>),
    /// 数据注入。
    Update(ViewUpdate),
    /// 重新加载某个数据域。
    Reload(ReloadWhat),
    /// 一个回合开始（用户消息 + 助手占位消息已落库）。
    TurnStarted {
        /// 会话 id。
        session_id: String,
        /// 已落库的用户消息。
        user: MessageVm,
        /// 已落库的助手占位消息。
        assistant: MessageVm,
    },
    /// 回写一个设置项。
    ApplySetting {
        /// 键。
        key: String,
        /// 新值。
        value: agents_protocol::SettingValue,
    },
    /// 拖放新增的授权目录（只同步 `App` 的白名单副本，不触发重新加载：
    /// 目录内容会在用户真正打开它时再读）。
    AuthorizedDirsAdded {
        /// 新纳入白名单的目录（绝对路径）。
        dirs: Vec<std::path::PathBuf>,
    },
    /// 记住看板列数（插件私有设置，写 `settings.json`）。
    SetBoardColumns {
        /// 列数（2..=4）。
        columns: u8,
    },
    /// 按新的筛选 / 页码重算 Token 统计。
    LoadTokens {
        /// 查询条件。
        query: agents_ui::TokenQuery,
    },
    /// 一次自动化触发结束（主循环据此发站内通知 + 宿主通知帧）。
    AutomationFinished {
        /// 自动化 id。
        automation_id: String,
        /// 展示名。
        name: String,
        /// 是否成功。
        success: bool,
        /// 一句话摘要。
        summary: String,
    },
    /// ACP 流式事件。
    Acp {
        /// 会话 id。
        session_id: String,
        /// 事件本体。
        event: SessionEvent,
    },
    /// ACP 事件通道关闭（Agent 进程退出）。
    AcpClosed {
        /// 会话 id。
        session_id: String,
    },
    /// 一次 `prompt()` 调用返回。
    PromptDone {
        /// 会话 id。
        session_id: String,
        /// 结果（错误已转成中文）。
        result: Result<PromptOutcome, String>,
    },
    /// PTY 输出块（≤ 64 KiB）。
    TerminalOutput {
        /// 局部 pane id。
        pane_id: String,
        /// 原始字节。
        bytes: Vec<u8>,
    },
    /// PTY 进程退出。
    TerminalExited {
        /// 局部 pane id。
        pane_id: String,
        /// 退出码。
        code: u32,
    },
    /// 刷新流式增量缓冲（50ms 合批定时器）。
    FlushDeltas,
    /// 后台任务表发生变化（看板/用量刷新）。
    TaskChanged,
    /// 后台任务完成（通知 + 刷新）。
    TaskFinished {
        /// 任务 id。
        task_id: String,
        /// 是否成功。
        success: bool,
        /// 摘要或错误。
        message: String,
    },
    /// 需要用户知道的一条站内通知。
    Notice {
        /// 级别：info / success / warning / danger。
        level: &'static str,
        /// 标题。
        title: String,
        /// 正文。
        body: String,
    },
    /// 请求优雅停机（宿主 stop/shutdown/EOF）。
    Shutdown,
    /// 后台任务要求切换当前工作区（脚手架创建并注册后）。
    SelectWorkspace(String),
}

/// 一个 Agent 的安装态快照（进程内缓存）。
///
/// 内置预设的 `installed` 可以现场探测（PATH 上有没有那个程序），但版本要起
/// 子进程、能力摘要要读注册表，都不适合每次推 `CustomAgents` 时重算 26 遍。
/// 安装/升级成功后把结果记在这里，列表刷新直接读缓存。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentStatus {
    /// 是否已装到本机。
    pub installed: bool,
    /// 已安装版本（探测不到时为 `None`）。
    pub version: Option<String>,
    /// 能力名列表。
    pub capabilities: Vec<String>,
}

/// daemon 私有状态（不放在 SQLite 里：它不是业务实体，只是「会话 → worktree」
/// 这种进程级映射，host 的 14 张表没有对应列）。
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct PersistedState {
    /// 会话 id → worktree 绝对路径。
    #[serde(default)]
    pub session_worktrees: BTreeMap<String, String>,
}

/// 后台任务共享的服务句柄。
#[derive(Clone)]
pub struct Services {
    /// 环境（配置目录、插件目录、进程环境里的授权目录）。
    pub env: DaemonEnv,
    /// 当前授权目录（进程环境 ∪ `start` 帧）。
    pub authorized: Arc<RwLock<Vec<PathBuf>>>,
    /// 当前默认 Agent（`start` / `settings_changed` 时由主循环更新；桥接任务用）。
    pub default_agent: Arc<RwLock<String>>,
    /// 委托嵌套深度上限（`start` / `settings_changed` 时由主循环更新；桥接任务用）。
    pub max_delegation_depth: Arc<AtomicU8>,
    /// 数据库。
    pub db: Db,
    /// 仓储集合。
    pub repos: Repos,
    /// Agent 注册表。
    pub registry: Arc<agents_acp::AgentRegistry>,
    /// ACP 会话管理器。
    pub acp: AcpManager,
    /// PTY 管理器。
    pub pty: PtyRuntime,
    /// 会话 → worktree 路径（daemon 私有状态，持久化在 `state.json`）。
    pub worktrees: Arc<Mutex<BTreeMap<String, PathBuf>>>,
    /// Cron 调度器的唤醒信号（自动化变更时触发重算）。
    pub cron_wake: Arc<Notify>,
    /// 停机信号（让等待中的 Cron / 后台任务立刻醒来退出）。
    pub cancel_notify: Arc<Notify>,
    /// 主循环发送端。
    pub tx: mpsc::Sender<Msg>,
    /// 全局取消标记（停机时置位）。
    pub cancelled: Arc<AtomicBool>,
    /// 桥接任务表（延迟注入，见 `bridge_server::install`）。
    pub tasks: Arc<RwLock<Option<Arc<crate::bridge_server::TaskService>>>>,
    /// 浏览器专项视图状态（审计 / Computer Use / 待确认动作 / CDP 缓存）。
    pub browser: crate::browser_session::BrowserSession,
    /// MCP 注册表搜索缓存与安装准备。
    pub mcp: crate::mcp_session::McpSession,
    /// 委托任务表（与桥接任务表联动）。
    pub delegations: crate::delegations::Delegations,
    /// 每个会话当前已发送到第几页（累积窗口，最多 `MESSAGE_PAGE_LIMIT` 页）。
    pub message_pages: Arc<Mutex<BTreeMap<String, u32>>>,
    /// 每个工作区打开中的文件标签（内存态，DB 里另有一份持久化）。
    pub file_tabs: crate::file_tabs::FileTabs,
    /// 已打开文件的磁盘快照（保存时用来挡「未打开 / 只读 / 外部修改」）。
    pub open_files: crate::open_files::OpenFiles,
    /// Agent 安装态缓存（id → 安装结果，进程内有效）。
    pub agent_status: Arc<Mutex<BTreeMap<String, AgentStatus>>>,
    /// 正在运行的自动化（id → 它创建的会话；分派阶段会话 id 还是 `None`）。
    pub automation_running: Arc<Mutex<BTreeMap<String, Option<String>>>>,
    /// 分叉会话的「首条提示词种子」（会话 id → 前置上下文，只消费一次）。
    pub pending_seeds: Arc<Mutex<BTreeMap<String, String>>>,
    /// 协议帧出口（后台任务要发宿主动作 / 通知时直接用）。
    pub publisher: Publisher,
    /// 与宿主协商到的旁路协议版本（0 = 尚未握手，按 v1 降级）。
    pub host_protocol: Arc<AtomicU32>,
    /// 插件侧宿主动作请求 id 计数（宿主回填时原样带回）。
    pub host_request_seq: Arc<AtomicU64>,
    /// 等待回填的宿主动作（request_id → 动作）。
    pub pending_host_actions: Arc<Mutex<BTreeMap<u64, PendingHostAction>>>,
}

impl Services {
    /// 是否已经进入停机流程。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 尽量发一条消息（主循环已退出时静默丢弃）。
    pub async fn send(&self, message: Msg) {
        let _ = self.tx.send(message).await;
    }

    /// 非阻塞发送（同步路径用）。
    pub fn try_send(&self, message: Msg) {
        let _ = self.tx.try_send(message);
    }

    /// 发一条数据更新。
    pub async fn update(&self, update: ViewUpdate) {
        self.send(Msg::Update(update)).await;
    }

    /// 发一条中文错误更新。
    pub async fn error(&self, message: impl Into<String>) {
        self.update(ViewUpdate::Error {
            message: message.into(),
        })
        .await;
    }

    /// 发一条站内通知。
    pub async fn notice(
        &self,
        level: &'static str,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        self.send(Msg::Notice {
            level,
            title: title.into(),
            body: body.into(),
        })
        .await;
    }

    /// 请求重新加载某个数据域。
    pub async fn reload(&self, what: ReloadWhat) {
        self.send(Msg::Reload(what)).await;
    }

    /// 协商到的旁路协议版本（0 表示尚未握手）。
    pub fn host_protocol(&self) -> u32 {
        self.host_protocol.load(Ordering::SeqCst)
    }

    /// 记录协商结果。
    pub fn set_host_protocol(&self, protocol: u32) {
        self.host_protocol.store(protocol, Ordering::SeqCst);
    }

    /// 是否支持 v2 宿主动作（`pick_path` / `authorize_dir` / `clipboard_write`）。
    pub fn supports_host_actions(&self) -> bool {
        self.host_protocol() >= 2
    }

    /// 登记一个宿主动作并返回它的 request_id。
    pub fn next_host_request(&self, kind: &str, purpose: &str) -> u64 {
        let id = self.host_request_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut map) = self.pending_host_actions.lock() {
            map.insert(
                id,
                PendingHostAction {
                    kind: kind.to_string(),
                    purpose: purpose.to_string(),
                },
            );
        }
        id
    }

    /// 取走一个等待中的宿主动作。
    pub fn take_host_action(&self, request_id: u64) -> Option<PendingHostAction> {
        self.pending_host_actions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&request_id))
    }

    /// 当前授权目录快照。
    pub fn authorized_dirs(&self) -> Vec<PathBuf> {
        self.authorized
            .read()
            .map(|dirs| dirs.clone())
            .unwrap_or_default()
    }

    /// 更新授权目录（`start` 帧到达时合并一次）。
    pub async fn set_authorized_dirs(&self, dirs: Vec<PathBuf>) {
        if let Ok(mut guard) = self.authorized.write() {
            *guard = dirs;
        }
    }

    /// 当前默认 Agent。
    pub fn default_agent(&self) -> String {
        self.default_agent
            .read()
            .map(|value| value.clone())
            .unwrap_or_else(|_| "claude-code".to_string())
    }

    /// 更新默认 Agent（设置变更时由主循环调用）。
    pub fn set_default_agent(&self, agent: impl Into<String>) {
        if let Ok(mut guard) = self.default_agent.write() {
            *guard = agent.into();
        }
    }

    /// 委托嵌套深度上限（1..=8，默认 2）。
    pub fn max_delegation_depth(&self) -> u8 {
        self.max_delegation_depth.load(Ordering::SeqCst).clamp(1, 8)
    }

    /// 更新委托嵌套深度上限（设置变更时由主循环调用）。
    pub fn set_max_delegation_depth(&self, depth: u8) {
        self.max_delegation_depth
            .store(depth.clamp(1, 8), Ordering::SeqCst);
    }

    /// 读取某个会话的 worktree。
    pub fn worktree_for(&self, session_id: &str) -> Option<PathBuf> {
        self.worktrees
            .lock()
            .ok()
            .and_then(|map| map.get(session_id).cloned())
    }

    /// 记录会话 worktree（并落盘，重启后可恢复 cwd 映射）。
    pub fn set_worktree(&self, session_id: &str, path: PathBuf) {
        if let Ok(mut map) = self.worktrees.lock() {
            map.insert(session_id.to_string(), path);
        }
        self.persist_state();
    }

    /// 移除 worktree 记录（按路径）。
    pub fn remove_worktree_path(&self, path: &std::path::Path) {
        if let Ok(mut map) = self.worktrees.lock() {
            map.retain(|_, value| value != path);
        }
        self.persist_state();
    }

    /// `state.json` 的路径。
    pub fn state_path(&self) -> PathBuf {
        self.env.config_dir().join("state.json")
    }

    /// 从 `state.json` 恢复 worktree 映射（文件不存在/损坏时按空处理）。
    pub fn load_persisted_state(&self) {
        let path = self.state_path();
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        match serde_json::from_str::<PersistedState>(&text) {
            Ok(state) => {
                if let Ok(mut map) = self.worktrees.lock() {
                    for (session, worktree) in state.session_worktrees {
                        map.insert(session, PathBuf::from(worktree));
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "melody.agents：状态文件 {} 无法解析，按空状态继续：{error}",
                    path.display()
                );
            }
        }
    }

    /// 原子写回 `state.json`（先写临时文件再 rename，避免半截文件）。
    fn persist_state(&self) {
        let map = match self.worktrees.lock() {
            Ok(map) => map.clone(),
            Err(_) => return,
        };
        let state = PersistedState {
            session_worktrees: map
                .into_iter()
                .map(|(session, path)| (session, path.to_string_lossy().to_string()))
                .collect(),
        };
        let path = self.state_path();
        let encoded = match serde_json::to_vec_pretty(&state) {
            Ok(encoded) => encoded,
            Err(error) => {
                eprintln!("melody.agents：序列化状态失败：{error}");
                return;
            }
        };
        let temporary = path.with_extension("json.tmp");
        if let Err(error) = std::fs::write(&temporary, encoded) {
            eprintln!("melody.agents：写状态文件失败：{error}");
            return;
        }
        // Windows 的 `rename` 不能覆盖已存在的目标；先删旧文件（窗口极小，
        // 即使这两步之间崩溃，下次启动也会按空状态继续，不会读到半截 JSON）。
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(&path);
        }
        if let Err(error) = std::fs::rename(&temporary, &path) {
            eprintln!("melody.agents：替换状态文件失败：{error}");
        }
    }

    /// 桥接任务表（未安装时返回 `None`）。
    pub fn task_service(&self) -> Option<Arc<crate::bridge_server::TaskService>> {
        self.tasks.read().ok().and_then(|slot| slot.clone())
    }

    /// 工作区根目录（授权校验过的绝对路径）。
    pub fn workspace_root(&self, root: &str) -> Result<PathBuf, String> {
        crate::paths::Guard::new(&self.authorized_dirs()).resolve_dir(root)
    }

    /// 当前设置快照读不到：daemon 的设置只在主循环里维护，后台任务通过
    /// `Msg` 请求主循环动作（例如重启本地服务），不直接读设置。
    pub fn settings_hint(&self) -> Settings {
        Settings::default()
    }

    /// 某个会话当前已发送到第几页（默认 1）。
    pub fn message_page(&self, session_id: &str) -> u32 {
        self.message_pages
            .lock()
            .ok()
            .and_then(|pages| pages.get(session_id).copied())
            .unwrap_or(1)
    }

    /// 记下某个会话已发送到第几页。
    pub fn set_message_page(&self, session_id: &str, page: u32) {
        if let Ok(mut pages) = self.message_pages.lock() {
            pages.insert(session_id.to_string(), page);
        }
    }

    /// 忘记某个会话的分页状态（会话关闭/删除时）。
    pub fn forget_message_page(&self, session_id: &str) {
        if let Ok(mut pages) = self.message_pages.lock() {
            pages.remove(session_id);
        }
    }

    /// 读一个 Agent 的安装态缓存。
    pub fn agent_status(&self, agent_id: &str) -> Option<AgentStatus> {
        self.agent_status
            .lock()
            .ok()
            .and_then(|map| map.get(agent_id).cloned())
    }

    /// 记下一个 Agent 的安装态（安装/升级成功后由 effects 写入）。
    pub fn set_agent_status(&self, agent_id: &str, status: AgentStatus) {
        if let Ok(mut map) = self.agent_status.lock() {
            map.insert(agent_id.to_string(), status);
        }
    }

    /// 抢占一个自动化的「运行中」名额；已在运行返回 `false`。
    ///
    /// 锁被污染时返回 `false`：宁可拒绝一次手动触发，也不要并发跑两遍。
    pub fn try_begin_automation(&self, automation_id: &str) -> bool {
        match self.automation_running.lock() {
            Ok(mut map) => map.insert(automation_id.to_string(), None).is_none(),
            Err(_) => false,
        }
    }

    /// 把自动化与它创建的会话绑定：回合结束时靠会话 id 找回这条记录。
    pub fn bind_automation_session(&self, automation_id: &str, session_id: &str) {
        if let Ok(mut map) = self.automation_running.lock() {
            if let Some(slot) = map.get_mut(automation_id) {
                *slot = Some(session_id.to_string());
            }
        }
    }

    /// 清除一个自动化的运行中标记；返回它之前是否在运行。
    pub fn end_automation(&self, automation_id: &str) -> bool {
        self.automation_running
            .lock()
            .map(|mut map| map.remove(automation_id).is_some())
            .unwrap_or(false)
    }

    /// 某个自动化是否正在运行。
    pub fn is_automation_running(&self, automation_id: &str) -> bool {
        self.automation_running
            .lock()
            .map(|map| map.contains_key(automation_id))
            .unwrap_or(false)
    }

    /// 当前全部运行中的自动化 id（推 `Automations` 时算 `running` 字段）。
    pub fn automation_running_set(&self) -> BTreeSet<String> {
        self.automation_running
            .lock()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// 一个回合结束：把所有绑定到该会话的自动化标记为已结束。
    ///
    /// 返回是否有变化，调用方据此决定要不要重推 `Automations`。
    pub fn end_automations_for_session(&self, session_id: &str) -> bool {
        let Ok(mut map) = self.automation_running.lock() else {
            return false;
        };
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, bound)| bound.as_deref() == Some(session_id))
            .map(|(id, _)| id.clone())
            .collect();
        let changed = !ids.is_empty();
        for id in ids {
            map.remove(&id);
        }
        changed
    }

    /// 记下分叉会话的首条提示词种子。
    pub fn set_pending_seed(&self, session_id: &str, seed: String) {
        if let Ok(mut seeds) = self.pending_seeds.lock() {
            seeds.insert(session_id.to_string(), seed);
        }
    }

    /// 取走分叉会话的首条提示词种子（只返回一次）。
    pub fn take_pending_seed(&self, session_id: &str) -> Option<String> {
        self.pending_seeds
            .lock()
            .ok()
            .and_then(|mut seeds| seeds.remove(session_id))
    }
}
