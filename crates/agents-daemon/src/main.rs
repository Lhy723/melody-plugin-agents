//! `melody-agents` sidecar 入口。
//!
//! 这里只做进程级装配：读环境 → 打开数据库 → 起 stdout 写线程 / 桥接 / Cron /
//! stdin 读线程 → 跑主循环 → 优雅停机。所有业务逻辑在 `agents_daemon` 库里，
//! 这样 e2e 测试可以直接 `CARGO_BIN_EXE_melody-agents` 跑真实二进制。

use std::io::{BufReader, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use agents_daemon::acp_manager::AcpManager;
use agents_daemon::app::App;
use agents_daemon::bridge_server;
use agents_daemon::browser_session::BrowserSession;
use agents_daemon::bus::{Msg, Services};
use agents_daemon::cron;
use agents_daemon::env::DaemonEnv;
use agents_daemon::mcp_session::McpSession;
use agents_daemon::pty::PtyRuntime;
use agents_daemon::shutdown;
use agents_daemon::sink;
use agents_daemon::store::Repos;
use agents_protocol::FrameReader;
use agents_runtime::browser::OsComputerUseBackend;
use agents_runtime::office::{HostPlatform, SystemCommandRunner};
use tokio::sync::{mpsc, Notify};

/// 主循环消息队列容量。
const BUS_CAPACITY: usize = 256;

fn main() -> std::process::ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("melody-agents")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("melody.agents：无法创建异步运行时：{error}");
            return std::process::ExitCode::from(3);
        }
    };
    let code = runtime.block_on(run());
    // 兜底：即使还有某个阻塞任务没收尾（例如一条忘了断开的桥接连接），也不让
    // 运行时在 Drop 里无限期等待。进程退出会带走剩余线程。
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

async fn run() -> i32 {
    // 1. 环境校验。任何一项不合法都直接退出：继续跑只会用错协议或越权访问。
    //
    // headless（Docker / 无宿主）模式下没有 `start` 帧，身份字段用内置常量，
    // 目录仍从环境读（`MELODY_CONFIG_DIR` 缺省 `/data`）。
    let headless = agents_daemon::env::headless_requested();
    let env = if headless {
        match DaemonEnv::from_headless() {
            Ok(env) => env,
            Err(error) => {
                eprintln!("melody.agents：{error}");
                return 2;
            }
        }
    } else {
        match DaemonEnv::from_process() {
            Ok(env) => env,
            Err(error) => {
                eprintln!("melody.agents：{error}");
                return 2;
            }
        }
    };

    // 2. 数据库 + 迁移。
    let db = match agents_daemon::open_database(&env.db_path()) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("melody.agents：{error}");
            return 2;
        }
    };
    let repos = Repos::new(db.clone());
    // 内置预设 + 数据库里的自定义 Agent（自定义 Agent 必须在 `db` 被移动前读）。
    let registry = agents_daemon::adapters::build_registry(&db);

    // 3. stdout 写线程（唯一协议出口）。
    let (publisher, writer) = sink::spawn_writer();

    // 4. 后台服务句柄。
    let (tx, mut rx) = mpsc::channel::<Msg>(BUS_CAPACITY);
    let cancelled = Arc::new(AtomicBool::new(false));
    let authorized_seed = env.authorized_dirs().to_vec();
    let default_agent_seed = "claude-code".to_string();
    // 浏览器 / MCP 的运行态：截图落在配置目录，Computer Use 后端在启动时就注入
    // 系统实现（拒绝假成功），MCP 注册表客户端共用 reqwest 传输层。
    let config_dir = env.config_dir().to_path_buf();
    let cua_backend = Arc::new(OsComputerUseBackend::new(
        Arc::new(SystemCommandRunner),
        HostPlatform::current(),
    ));
    let browser = BrowserSession::with_default_transport()
        .with_config_dir(&config_dir)
        .with_cua_backend(cua_backend);
    let mcp = McpSession::with_default_transport(config_dir.join("mcp.json"));
    let services = Services {
        env,
        authorized: Arc::new(RwLock::new(authorized_seed)),
        default_agent: Arc::new(RwLock::new(default_agent_seed)),
        // 真正的值在 `start` 帧后由 App 写入；这里的 2 只是启动窗口的默认。
        max_delegation_depth: Arc::new(std::sync::atomic::AtomicU8::new(2)),
        db,
        repos,
        registry: Arc::new(registry),
        acp: AcpManager::new(),
        pty: PtyRuntime::new(),
        worktrees: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        cron_wake: Arc::new(Notify::new()),
        cancel_notify: Arc::new(Notify::new()),
        tx: tx.clone(),
        cancelled: Arc::clone(&cancelled),
        tasks: Arc::new(RwLock::new(None)),
        browser,
        mcp,
        delegations: agents_daemon::delegations::Delegations::new(),
        message_pages: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        file_tabs: agents_daemon::file_tabs::FileTabs::new(),
        open_files: agents_daemon::open_files::OpenFiles::new(),
        agent_status: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        automation_running: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        pending_seeds: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        publisher: publisher.clone(),
        host_protocol: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        host_request_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        pending_host_actions: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
    };

    // 恢复 daemon 私有状态（会话 → worktree 映射）。
    services.load_persisted_state();

    // 委托历史：先注入仓储、把上次进程留下的运行态标成中断，再读回内存表。
    // 必须在第一帧 `start` 之前完成，否则 UI 第一次渲染看到的是空列表，
    // 用户会以为历史委托丢了。
    let (restored, interrupted) = agents_daemon::delegations::restore(&services);
    if restored > 0 || interrupted > 0 {
        eprintln!("melody.agents：恢复 {restored} 条委托历史（其中 {interrupted} 条标为中断）");
    }

    // 5. 本地桥接（启动即监听，端口文件随进程生命周期）。
    let tasks = match bridge_server::install(&services) {
        Ok(tasks) => tasks,
        Err(error) => {
            eprintln!("melody.agents：{error}");
            return 2;
        }
    };
    let bridge = match bridge_server::start(&services, tasks).await {
        Ok(bridge) => {
            eprintln!("melody.agents：桥接监听 127.0.0.1:{}", bridge.port);
            Some(bridge)
        }
        Err(error) => {
            eprintln!("melody.agents：{error}");
            None
        }
    };

    // 6. Cron 调度器（无自动化时只等唤醒信号，不轮询）。
    let cron = Some(cron::spawn(services.clone()));

    // 7. 入口：headless 自己合成一次 start 并等信号；sidecar 读 stdin。
    let mut app = App::new(services.clone(), publisher);
    if headless {
        if let Err(error) = headless_start(&mut app, &services).await {
            eprintln!("melody.agents：{error}");
            return 2;
        }
        spawn_signal_stop(tx.clone());
    } else {
        spawn_stdin_reader(tx.clone());
    }

    // 8. 主循环。
    while let Some(message) = rx.recv().await {
        app.handle(message).await;
        if app.exit_requested {
            break;
        }
    }

    // 9. 优雅停机，然后等 stdout 写线程 flush 完。
    let code = shutdown::run(&mut app, bridge, cron).await;
    // 显式关闭出站通道：`Services` 也持有 `Publisher` 克隆，只靠 drop 不会让
    // 写线程看到 EOF，`writer.join()` 会一直等下去。
    app.publisher().close();
    drop(app);
    let _ = std::io::stdout().flush();
    if writer.join().is_err() {
        eprintln!("melody.agents：stdout 写线程异常退出");
    }
    code
}

/// headless 模式的启动：合成一次 `start` 帧（协议版本用插件支持的最高版本）。
///
/// 走的是与宿主完全相同的 `App::start` 路径 —— 设置合并、默认工作区、技能同步、
/// 数据注入全部一致，不存在「headless 少做了什么」的分叉。
async fn headless_start(app: &mut App, services: &Services) -> Result<(), String> {
    let env = &services.env;
    let settings = agents_daemon::settings::headless_settings();
    app.start(
        1,
        agents_protocol::SIDECAR_PROTOCOL_VERSION,
        agents_protocol::PLUGIN_ID,
        &[],
        settings,
    )
    .await;
    if app.exit_requested {
        return Err("headless 启动失败（见上一条错误）".to_string());
    }
    services.set_host_protocol(agents_protocol::SIDECAR_PROTOCOL_VERSION);
    eprintln!(
        "melody.agents：headless 模式已启动（配置目录 {}）",
        env.config_dir().display()
    );
    Ok(())
}

/// headless 模式：SIGINT / SIGTERM 各触发一次优雅停机。
fn spawn_signal_stop(tx: mpsc::Sender<Msg>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = match signal(SignalKind::terminate()) {
                Ok(stream) => stream,
                Err(error) => {
                    eprintln!("melody.agents：无法监听 SIGTERM：{error}");
                    return;
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = tx.send(Msg::Shutdown).await;
    });
}

/// stdin 读线程。
///
/// 用 `FrameReader` 逐行读：解码失败只影响当前行（协议层已经把该行消费到行尾），
/// 记一条 stderr 后继续读下一帧 —— 一行坏 JSON 不该拖垮整个 sidecar。
fn spawn_stdin_reader(tx: mpsc::Sender<Msg>) {
    std::thread::Builder::new()
        .name("melody-agents-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = FrameReader::new(BufReader::new(stdin.lock()));
            loop {
                match reader.read_host_frame() {
                    Ok(Some(frame)) => {
                        if tx.blocking_send(Msg::Host(frame)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.blocking_send(Msg::Eof);
                        break;
                    }
                    Err(error) => {
                        if tx
                            .blocking_send(Msg::DecodeError(error.to_string()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
        .unwrap_or_else(|error| {
            eprintln!("melody.agents：无法创建 stdin 读线程：{error}");
            std::process::exit(3);
        });
}
