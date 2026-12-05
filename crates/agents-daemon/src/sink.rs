//! stdout 帧发送线程。
//!
//! 硬规则（docs/03 §二）：`stdout` 上**只允许**单行 JSON 协议帧，单帧 ≤ 1 MiB，
//! 所有诊断日志走 `stderr`。把写出放进一条独立线程有三个好处：
//!
//! 1. 主循环不会因为管道对端一时不读而卡住（写是阻塞 IO）；
//! 2. 编码失败（超长、含裸换行）在入队前就被发现，不会写半帧污染后续解析；
//! 3. 停机时可以「关掉通道 → 等线程 flush 完」确定地收尾。
//!
//! 队列满时**不阻塞主循环**：丢弃该帧并写一条 stderr 诊断。宿主侧会对
//! `terminal_output` 做背压（读得慢就会让 PTY 读线程等），所以正常负载下
//! 队列不会满；真满了说明宿主已经不读了，此时阻塞只会把整个 sidecar 拖死。

use std::io::Write;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use agents_protocol::{PluginFrame, MAX_LINE_BYTES};

/// 出站队列容量。够吸收一个渲染周期的突发补丁，又不至于让内存失控。
pub const QUEUE_CAPACITY: usize = 256;

/// 一帧的编码结果。
#[derive(Debug)]
pub enum PublishError {
    /// 编码失败（超长 / 含裸换行 / 序列化失败）。
    Encode(agents_protocol::ProtocolError),
    /// 队列已满。
    Full,
    /// 写线程已退出。
    Closed,
}

impl PublishError {
    /// 给 stderr 看的中文原因。
    pub fn describe(&self) -> String {
        match self {
            Self::Encode(error) => format!("帧编码失败：{error}"),
            Self::Full => "出站队列已满，丢弃该帧".to_string(),
            Self::Closed => "写线程已退出".to_string(),
        }
    }
}

/// 帧发送器的句柄（可克隆，跨任务共享）。
///
/// 发送端放在 `Arc<Mutex<Option<..>>>` 里而不是直接持有：后台任务（`Services`）
/// 也会克隆这个句柄，如果只靠「所有克隆都 drop」来关通道，停机时写线程会一直
/// 等不到 EOF。`close()` 取出并丢弃唯一那份发送端，写线程读完剩余帧就退出。
#[derive(Debug, Clone)]
pub struct Publisher {
    tx: Arc<Mutex<Option<SyncSender<String>>>>,
}

impl Publisher {
    /// 预检并投递一帧。
    ///
    /// `encode()` 会同时做「单行」与「≤ [`MAX_LINE_BYTES`]」两项校验，所以这里
    /// 返回 `Encode` 时调用方可以放心地把原因转成错误应答，而不会产生半帧。
    pub fn publish(&self, frame: &PluginFrame) -> Result<(), PublishError> {
        let line = frame.encode().map_err(PublishError::Encode)?;
        if line.len() > MAX_LINE_BYTES {
            return Err(PublishError::Encode(
                agents_protocol::ProtocolError::LineTooLong {
                    limit: MAX_LINE_BYTES,
                },
            ));
        }
        let guard = match self.tx.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(tx) = guard.as_ref() else {
            return Err(PublishError::Closed);
        };
        tx.try_send(line).map_err(|error| match error {
            std::sync::mpsc::TrySendError::Full(_) => PublishError::Full,
            std::sync::mpsc::TrySendError::Disconnected(_) => PublishError::Closed,
        })
    }

    /// 关闭出站通道：写线程会读完已排队的帧后退出。
    ///
    /// 幂等；之后再 `publish` 一律返回 [`PublishError::Closed`]。
    pub fn close(&self) {
        let guard = match self.tx.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        drop(guard);
    }

    /// 测试用的空出口：帧被直接丢弃，不写任何地方。
    pub fn discarding() -> Self {
        let (tx, rx): (SyncSender<String>, Receiver<String>) = sync_channel(QUEUE_CAPACITY);
        // 后台线程持续抽干队列，避免 `Full` 影响被测逻辑。
        std::thread::Builder::new()
            .name("melody-agents-discard".to_string())
            .spawn(move || while rx.recv().is_ok() {})
            .ok();
        Self {
            tx: Arc::new(Mutex::new(Some(tx))),
        }
    }

    /// 投递日志帧（永远走 stderr，不因队列满再递归）。
    pub fn log_error(&self, message: impl Into<String>) {
        eprintln!("melody.agents：{}", message.into());
    }
}

/// 启动写线程，返回句柄与写端。
pub fn spawn_writer() -> (Publisher, JoinHandle<()>) {
    spawn_writer_to(std::io::stdout())
}

/// 启动写线程（显式指定输出端；单测用 `std::io::sink()` 避免污染测试进程的
/// stdout —— 那是 cargo test 的输出通道，不是协议管道）。
pub fn spawn_writer_to<W>(writer: W) -> (Publisher, JoinHandle<()>)
where
    W: Write + Send + 'static,
{
    let (tx, rx): (SyncSender<String>, Receiver<String>) = sync_channel(QUEUE_CAPACITY);
    let handle = std::thread::Builder::new()
        .name("melody-agents-stdout".to_string())
        .spawn(move || writer_loop(writer, rx))
        .unwrap_or_else(|error| {
            // 线程创建失败时没有 fallback 可用：stdout 是唯一协议出口，
            // 继续运行只会让宿主看到一个永远不回帧的 sidecar。
            eprintln!("melody.agents：无法创建 stdout 写线程：{error}");
            std::process::exit(3);
        });
    (
        Publisher {
            tx: Arc::new(Mutex::new(Some(tx))),
        },
        handle,
    )
}

fn writer_loop<W: Write>(mut writer: W, rx: Receiver<String>) {
    for line in rx {
        // 单次 write_all + 立刻 flush：下游按行阻塞读取，攒包只会让 UI 卡顿。
        if let Err(error) = writer.write_all(line.as_bytes()) {
            eprintln!("melody.agents：写 stdout 失败：{error}");
            break;
        }
        if let Err(error) = writer.write_all(b"\n") {
            eprintln!("melody.agents：写 stdout 换行失败：{error}");
            break;
        }
        if let Err(error) = writer.flush() {
            eprintln!("melody.agents：刷新 stdout 失败：{error}");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_frame_is_rejected_before_it_reaches_the_pipe() {
        let (publisher, handle) = spawn_writer_to(std::io::sink());
        let big = PluginFrame::Log {
            level: agents_protocol::LogLevel::Info,
            message: "x".repeat(MAX_LINE_BYTES + 16),
        };
        assert!(matches!(
            publisher.publish(&big),
            Err(PublishError::Encode(_))
        ));
        drop(publisher);
        assert!(handle.join().is_ok());
    }

    #[test]
    fn normal_frame_is_accepted() {
        let (publisher, handle) = spawn_writer_to(std::io::sink());
        let frame = PluginFrame::ok(7);
        assert!(publisher.publish(&frame).is_ok());
        drop(publisher);
        assert!(handle.join().is_ok());
    }
}
