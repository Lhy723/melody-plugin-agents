//! 优雅停机（2 秒预算，零孤儿进程）。
//!
//! 顺序是有讲究的：
//!
//! 1. 置取消标记 + 唤醒所有等待者（Cron、桥接、后台任务）——先让**没有副作用**
//!    的循环停下来，否则它们会在回收过程中再拉起新进程；
//! 2. 冲刷待发的流式增量与视图（否则最后半句回复会丢）；
//! 3. 关桥接监听并删 `bridge.json`（先断外部入口，避免边关边有新任务进来）；
//! 4. 关本地 HTTP 服务；
//! 5. 关全部 ACP（`AcpClient::shutdown` 杀进程组）；
//! 6. 关全部 PTY，等待子进程退出（≤2s，超时强杀）；
//! 7. 等 Cron 任务退出（≤500ms）；主循环随后 drop App，stdout 写线程自然结束。
//!
//! 测试要断言「停机后 ACP 假 Agent 与 shell 都不存活」，所以第 5/6 步必须真的
//! 等进程退出，而不是发个信号就走。

use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::app::App;
use crate::bridge_server::BridgeHandle;

/// PTY 回收的最长等待（与 ACP 并行执行，两者合计不超过 2 秒预算）。
const PTY_GRACE: Duration = Duration::from_millis(1500);
/// Cron 任务退出的最长等待。
const CRON_GRACE: Duration = Duration::from_millis(300);
/// ACP 关闭的最长等待（每个会话的 `shutdown` 内部已有取消宽限期）。
const ACP_GRACE: Duration = Duration::from_millis(1500);

/// 执行停机流程，返回退出码。
pub async fn run(
    app: &mut App,
    bridge: Option<BridgeHandle>,
    cron: Option<tokio::task::JoinHandle<()>>,
) -> i32 {
    let services = app.services().clone();
    services.cancelled.store(true, Ordering::SeqCst);
    services.cancel_notify.notify_waiters();
    eprintln!("melody.agents：开始优雅停机");

    // 最后半句流式内容必须先发出去。
    app.flush_before_exit();

    if let Some(bridge) = bridge {
        bridge.shutdown().await;
    }
    if let Some(tasks) = services.task_service() {
        tasks.shutdown_server().await;
    }

    // ACP 与 PTY 并行回收：串行两段各 1.5s 就会顶穿「2 秒退出」的预算。
    let acp = services.acp.clone();
    let acp_shutdown = async move {
        match tokio::time::timeout(ACP_GRACE, async move { acp.close_all().await }).await {
            Ok(()) => {}
            Err(_) => {
                eprintln!("melody.agents：关闭 ACP 会话超时（>{ACP_GRACE:?}），继续回收其余资源");
            }
        }
    };
    let (_, alive) = tokio::join!(acp_shutdown, services.pty.shutdown(PTY_GRACE));
    if !alive.is_empty() {
        // `PtyManager` 的 Drop 还会再兜底一次；这里只记录，保证退出不被拖住。
        eprintln!(
            "melody.agents：以下终端在 {PTY_GRACE:?} 内未退出，将由进程退出兜底：{}",
            alive.join(", ")
        );
    }

    if let Some(cron) = cron {
        if tokio::time::timeout(CRON_GRACE, cron).await.is_err() {
            eprintln!("melody.agents：Cron 调度器未在 {CRON_GRACE:?} 内退出");
        }
    }

    eprintln!("melody.agents：优雅停机完成");
    0
}
