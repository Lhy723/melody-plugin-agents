//! ACP 会话管理器：一个 DB 会话 ↔ 一个 Agent 子进程。
//!
//! 关键设计点：
//!
//! - **懒创建**：只有真的要发 prompt 时才拉起 Agent（新建会话不会凭空长出进程）；
//! - **每会话一把锁**：`sessions` 的 `std::Mutex` 只用来取槽位，真正的创建/关闭
//!   在槽位自己的 `tokio::sync::Mutex` 上串行化 —— 4 个待办并行启动时不会
//!   互相排队握手；
//! - **事件消费任务先于 `spawn` 返回**：`SessionHandle.events` 是有界通道，
//!   没人消费会让读循环被背压住、`prompt()` 永远不返回；
//! - **关停是显式动作**：`shutdown()` 杀进程组（unix）或 `taskkill /T`（Windows），
//!   由 `agents-acp` 实现；daemon 只负责逐个调用并等待。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agents_acp::{AcpClient, SessionConfig};
use tokio::sync::mpsc;
use tokio::sync::Mutex as AsyncMutex;

use crate::bus::Msg;

/// 一个会话槽位。
struct Slot {
    /// 客户端（懒创建；`None` 表示尚未拉起）。
    client: AsyncMutex<Option<AcpClient>>,
    /// 当前是否有回合在执行（防止并发 prompt 打爆同一会话）。
    running: AtomicBool,
    /// 是否还需要给这一轮新 ACP 会话注入「首次上下文」（技能清单等）。
    ///
    /// 每个新拉起的 Agent 进程都要重新注入一次：`session/load` 恢复的是
    /// Agent 侧历史，不包含插件在本次运行里改过的技能启停状态。
    bootstrap: AtomicBool,
}

/// ACP 会话管理器（可克隆，克隆体共享同一张表）。
#[derive(Clone)]
pub struct AcpManager {
    slots: Arc<Mutex<HashMap<String, Arc<Slot>>>>,
}

impl Default for AcpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpManager {
    /// 新建空管理器。
    pub fn new() -> Self {
        Self {
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn slot(&self, session_id: &str) -> Result<Arc<Slot>, String> {
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| "ACP 会话表锁已损坏".to_string())?;
        Ok(Arc::clone(
            guard.entry(session_id.to_string()).or_insert_with(|| {
                Arc::new(Slot {
                    client: AsyncMutex::new(None),
                    running: AtomicBool::new(false),
                    bootstrap: AtomicBool::new(true),
                })
            }),
        ))
    }

    /// 取一个已经建立且仍然存活的客户端。
    pub async fn get(&self, session_id: &str) -> Option<AcpClient> {
        let slot = self.slot(session_id).ok()?;
        let guard = slot.client.lock().await;
        guard.clone().filter(|client| !client.is_closed())
    }

    /// 确保会话已拉起；已存在时直接返回克隆。
    ///
    /// `config` 只在「需要新建」时被消费。`tx` 用于把事件送回主循环。
    pub async fn ensure(
        &self,
        session_id: &str,
        config: SessionConfig,
        tx: mpsc::Sender<Msg>,
    ) -> Result<AcpClient, String> {
        let slot = self.slot(session_id)?;
        let mut guard = slot.client.lock().await;
        if let Some(client) = guard.as_ref() {
            if !client.is_closed() {
                return Ok(client.clone());
            }
            // Agent 崩溃后槽位里留着一个已关闭的句柄：必须丢掉再重建，
            // 否则下一次发送会对着一个死进程发 prompt。
            *guard = None;
        }
        let (client, mut handle) = AcpClient::spawn(config)
            .await
            .map_err(|error| format!("启动 Agent 失败：{error}"))?;
        let sid = session_id.to_string();
        let event_tx = tx.clone();
        tokio::spawn(async move {
            while let Some(event) = handle.events.recv().await {
                if event_tx
                    .send(Msg::Acp {
                        session_id: sid.clone(),
                        event,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = event_tx
                .send(Msg::AcpClosed {
                    session_id: sid.clone(),
                })
                .await;
        });
        // 新进程 = 新的首次上下文（技能清单要重新注入）。
        slot.bootstrap.store(true, Ordering::SeqCst);
        *guard = Some(client.clone());
        Ok(client)
    }

    /// 会话是否正在跑回合。
    pub fn is_running(&self, session_id: &str) -> bool {
        self.slot(session_id)
            .map(|slot| slot.running.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// 抢占「本会话正在跑回合」的名额。
    ///
    /// 用 `compare_exchange` 而不是「先读后写」：两个并发的 SendPrompt 只有
    /// 一个能拿到名额，另一个会收到明确的「正在运行」错误，而不是两条 prompt
    /// 同时打到同一个 ACP 会话上。
    pub fn try_claim(&self, session_id: &str) -> bool {
        match self.slot(session_id) {
            Ok(slot) => slot
                .running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok(),
            Err(_) => false,
        }
    }

    /// 设置「正在跑回合」标记。
    pub fn set_running(&self, session_id: &str, running: bool) {
        if let Ok(slot) = self.slot(session_id) {
            slot.running.store(running, Ordering::SeqCst);
        }
    }

    /// 取走「首次上下文待注入」名额。
    ///
    /// 每个新拉起的 ACP 会话只返回一次 `true`：第二次发送时 Agent 已经见过
    /// 技能清单，重复注入只会白烧 token。
    pub fn take_bootstrap(&self, session_id: &str) -> bool {
        match self.slot(session_id) {
            Ok(slot) => slot.bootstrap.swap(false, Ordering::SeqCst),
            Err(_) => false,
        }
    }

    /// 关闭一个会话（幂等）。
    pub async fn close(&self, session_id: &str) {
        let Ok(slot) = self.slot(session_id) else {
            return;
        };
        let mut guard = slot.client.lock().await;
        if let Some(client) = guard.take() {
            if let Err(error) = client.shutdown().await {
                eprintln!("melody.agents：关闭 ACP 会话 {session_id} 失败：{error}");
            }
        }
        slot.running.store(false, Ordering::SeqCst);
    }

    /// 关闭全部会话（停机路径）。
    pub async fn close_all(&self) {
        let slots: Vec<(String, Arc<Slot>)> = match self.slots.lock() {
            Ok(guard) => guard
                .iter()
                .map(|(id, slot)| (id.clone(), Arc::clone(slot)))
                .collect(),
            Err(_) => return,
        };
        for (id, slot) in slots {
            let mut guard = slot.client.lock().await;
            if let Some(client) = guard.take() {
                if let Err(error) = client.shutdown().await {
                    eprintln!("melody.agents：关闭 ACP 会话 {id} 失败：{error}");
                }
            }
            slot.running.store(false, Ordering::SeqCst);
        }
        if let Ok(mut guard) = self.slots.lock() {
            guard.clear();
        }
    }

    /// 当前持有客户端的会话 id 列表（诊断用）。
    pub async fn live_session_ids(&self) -> Vec<String> {
        let slots: Vec<(String, Arc<Slot>)> = match self.slots.lock() {
            Ok(guard) => guard
                .iter()
                .map(|(id, slot)| (id.clone(), Arc::clone(slot)))
                .collect(),
            Err(_) => return Vec::new(),
        };
        let mut live = Vec::new();
        for (id, slot) in slots {
            if slot.client.lock().await.is_some() {
                live.push(id);
            }
        }
        live
    }
}

/// JSON-RPC id ↔ UI 字符串。
///
/// `RpcId` 的 `Display` 对文本形态会加引号，且「看起来像数字的字符串 id」无法
/// 与数字 id 区分；UI 事件字段是 `String`，必须有一个**可逆、无歧义**的编码：
///
/// - 数字 → `n<十进制>`；
/// - 文本 → `t<原文>`（原文可以包含任何字符）。
pub fn encode_rpc_id(id: &agents_acp::RpcId) -> String {
    match id {
        agents_acp::RpcId::Number(value) => format!("n{value}"),
        agents_acp::RpcId::Text(value) => format!("t{value}"),
    }
}

/// [`encode_rpc_id`] 的逆运算。
pub fn decode_rpc_id(encoded: &str) -> Result<agents_acp::RpcId, String> {
    let bytes = encoded.as_bytes();
    match bytes.first().copied() {
        Some(b'n') => encoded[1..]
            .parse::<i64>()
            .map(agents_acp::RpcId::Number)
            .map_err(|_| format!("非法权限请求 id：`{encoded}`（数字前缀后不是整数）")),
        Some(b't') => Ok(agents_acp::RpcId::Text(encoded[1..].to_string())),
        _ => Err(format!(
            "非法权限请求 id：`{encoded}`（必须以 n 或 t 开头）"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_acp::RpcId;

    #[test]
    fn rpc_ids_round_trip() -> Result<(), String> {
        for id in [
            RpcId::Number(0),
            RpcId::Number(42),
            RpcId::Number(-7),
            RpcId::Text("abc".to_string()),
            RpcId::Text("42".to_string()),
            RpcId::Text("带中文 #1".to_string()),
        ] {
            let encoded = encode_rpc_id(&id);
            assert_eq!(decode_rpc_id(&encoded)?, id);
        }
        Ok(())
    }

    #[test]
    fn malformed_rpc_ids_are_rejected() {
        assert!(decode_rpc_id("").is_err());
        assert!(decode_rpc_id("x1").is_err());
        assert!(decode_rpc_id("nabc").is_err());
    }

    #[test]
    fn numeric_looking_text_stays_text() -> Result<(), String> {
        let encoded = encode_rpc_id(&RpcId::Text("42".to_string()));
        assert_eq!(encoded, "t42");
        assert_eq!(decode_rpc_id(&encoded)?, RpcId::Text("42".to_string()));
        Ok(())
    }
}
