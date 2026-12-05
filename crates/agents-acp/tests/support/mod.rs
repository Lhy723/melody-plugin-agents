//! 集成测试的共享脚手架：临时目录 + 假预设 + 会话配置。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agents_acp::{
    AgentPreset, AuthorizedDirs, Distribution, SessionConfig, SessionEvent, SessionHandle,
};
use std::time::Duration;

/// 一个用完自动删除的临时目录。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 在系统临时目录下建一个唯一子目录。
    pub fn new(tag: &str) -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "agents-acp-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    /// 根路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 一个不依赖真实二进制的预设（`spawn_with_stdio` 不会用到命令）。
pub fn mock_preset() -> AgentPreset {
    AgentPreset {
        id: "mock".to_string(),
        name: "Mock Agent".to_string(),
        description: "测试用".to_string(),
        command: "mock-agent".to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        distribution: Distribution::binary("mock-agent"),
        website: String::new(),
        docs_url: String::new(),
    }
}

/// 以某个临时目录为工作区与会话根目录的配置。
pub fn config(dir: &Path) -> SessionConfig {
    SessionConfig::new(mock_preset(), dir)
        .with_config_dir(dir.join("config"))
        .with_authorized_dirs(AuthorizedDirs::new([dir]))
}

/// 收事件直到回合结束（或超时）。
pub async fn collect_turn(
    handle: &mut SessionHandle,
    timeout: Duration,
) -> Result<Vec<SessionEvent>, String> {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(timeout, handle.events.recv()).await {
            Ok(Some(event)) => {
                let finished = matches!(event, SessionEvent::TurnFinished { .. });
                events.push(event);
                if finished {
                    return Ok(events);
                }
            }
            Ok(None) => return Err("事件通道已关闭".to_string()),
            Err(_) => return Err("等待回合事件超时".to_string()),
        }
    }
}

/// 从事件里拼出正文。
pub fn content_text(events: &[SessionEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ContentDelta { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// 等某个条件成立（轮询间隔 10ms）。
pub async fn wait_until<F: FnMut() -> bool>(mut condition: F, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}
