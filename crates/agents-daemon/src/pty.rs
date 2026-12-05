//! PTY 托管：把 `agents-runtime::pty` 接到协议帧上。
//!
//! 每个 pane 的读循环是**阻塞读 + 有界通道**（runtime 内实现），daemon 这一层
//! 只做三件事：
//!
//! 1. 把输出块按协议上限（64 KiB）切成 `terminal_output` 消息；
//! 2. 进程退出时发 `TerminalExited`，由主循环把 pane 从 UI 上摘掉；
//! 3. 停机时关闭全部 pane，并等待子进程真正退出（超时强杀）。
//!
//! pane id 规则见 `agents-protocol::pane`：内部只存局部 id（`term-N`），
//! 只有 `Widget("terminal")` 的 props 才拼 `melody.agents:` 前缀。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_protocol::MAX_TERMINAL_CHUNK;
use agents_runtime::pty::{PtyManager, PtySpec};
use agents_ui::TerminalPaneVm;
use tokio::sync::mpsc;

use crate::bus::Msg;

/// 一个终端的登记信息（进程退出后由主循环清理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRecord {
    /// 局部 pane id。
    pub pane_id: String,
    /// 子进程 pid。
    pub pid: Option<u32>,
}

/// PTY 运行时（可克隆）。
#[derive(Clone)]
pub struct PtyRuntime {
    manager: Arc<PtyManager>,
    records: Arc<Mutex<HashMap<String, PaneRecord>>>,
}

impl Default for PtyRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyRuntime {
    /// 新建空运行时。
    pub fn new() -> Self {
        Self {
            manager: Arc::new(PtyManager::new()),
            records: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 启动一个终端，并把读循环挂到消息总线上。
    pub fn spawn(&self, spec: PtySpec, tx: mpsc::Sender<Msg>) -> Result<TerminalPaneVm, String> {
        let cols = spec.cols;
        let rows = spec.rows;
        let handle = self
            .manager
            .spawn(spec)
            .map_err(|error| error.to_string())?;
        let pane_id = handle.pane_id.clone();
        // 只把读端搬进转发任务；输入/缩放/关闭统一走 `PtyManager`（它持有
        // 每个 pane 的共享控制块），这样 daemon 不需要保存 `PaneHandle`。
        let mut reader = handle.reader;
        let forward_id = pane_id.clone();
        let record = PaneRecord {
            pane_id: pane_id.clone(),
            pid: None,
        };
        // pid 保存在 runtime 内部（`PaneHandle::pid`），这里通过 `list` 回读一次，
        // 避免把 `PaneHandle` 的私有字段暴露出去。
        let pid = self.manager.list().ok().and_then(|list| {
            list.into_iter()
                .find(|info| info.pane_id == pane_id)
                .and_then(|info| info.pid)
        });
        {
            let mut records = self
                .records
                .lock()
                .map_err(|_| "PTY 登记表锁已损坏".to_string())?;
            records.insert(pane_id.clone(), PaneRecord { pid, ..record });
        }

        let manager_for_exit = Arc::clone(&self.manager);
        tokio::spawn(async move {
            let manager = manager_for_exit;
            loop {
                tokio::select! {
                    chunk = reader.output.recv() => {
                        match chunk {
                            Some(bytes) => {
                                if bytes.is_empty() {
                                    continue;
                                }
                                for piece in bytes.chunks(MAX_TERMINAL_CHUNK) {
                                    if tx.send(Msg::TerminalOutput {
                                        pane_id: forward_id.clone(),
                                        bytes: piece.to_vec(),
                                    }).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    exit = reader.exit.recv() => {
                        let code = exit.map(|value| value.code).unwrap_or(1);
                        let _ = tx.send(Msg::TerminalExited {
                            pane_id: forward_id.clone(),
                            code,
                        }).await;
                        return;
                    }
                }
            }
            // 输出通道先关（进程退出时很常见）不代表团退码就是 0：先给真实
            // 退出状态一点时间（500ms），拿不到才按 0 处理。少了这一步，
            // `exit 7` 的退出码会在竞争里被吞成 0。
            let code = match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                reader.exit.recv(),
            )
            .await
            {
                Ok(Some(exit)) => exit.code,
                _ => exit_code_fallback(&manager, &forward_id),
            };
            let _ = tx
                .send(Msg::TerminalExited {
                    pane_id: forward_id.clone(),
                    code,
                })
                .await;
        });

        Ok(TerminalPaneVm {
            pane_id,
            title: "终端".to_string(),
            cols,
            rows,
        })
    }

    /// 写入用户输入。
    pub fn write(&self, pane_id: &str, bytes: &[u8]) -> Result<(), String> {
        self.manager
            .write(pane_id, bytes)
            .map_err(|error| error.to_string())
    }

    /// 调整尺寸。
    pub fn resize(&self, pane_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        self.manager
            .resize(pane_id, cols, rows)
            .map_err(|error| error.to_string())
    }

    /// 清屏：向运行中的 pane 写 Ctrl+L；pane 不存在 / 已退出返回 `false`。
    pub fn clear(&self, pane_id: &str) -> bool {
        self.manager.clear(pane_id)
    }

    /// 回放缓冲（最近 ≤256 KiB）；pane 不存在时 `None`。
    pub fn replay(&self, pane_id: &str) -> Option<Vec<u8>> {
        self.manager.replay(pane_id)
    }

    /// 关闭一个 pane（不等待退出）。
    pub fn close(&self, pane_id: &str) -> Result<(), String> {
        if let Ok(mut records) = self.records.lock() {
            records.remove(pane_id);
        }
        self.manager
            .close(pane_id)
            .map_err(|error| error.to_string())
    }

    /// 彻底移除一个 pane（进程 + 回放缓冲 + 退出状态）。
    ///
    /// 与 [`PtyRuntime::close`] 的区别：`close` 只结束进程、保留最后一屏（进程
    /// 自己退出时用），`remove` 是「用户点了关闭」——回放缓冲没必要再占内存。
    /// 已经不在表里的 pane 视为成功（重复关闭是幂等的）。
    pub fn remove(&self, pane_id: &str) -> Result<(), String> {
        if let Ok(mut records) = self.records.lock() {
            records.remove(pane_id);
        }
        match self.manager.remove(pane_id) {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = error.to_string();
                if message.contains("不存在") {
                    Ok(())
                } else {
                    Err(message)
                }
            }
        }
    }

    /// 已登记的 pane（含 pid）。
    pub fn records(&self) -> Vec<PaneRecord> {
        self.records
            .lock()
            .map(|records| records.values().cloned().collect())
            .unwrap_or_default()
    }

    /// 关闭全部 pane 并等待退出（最多 `grace`）。
    ///
    /// 返回仍然存活的 pane id：超时后调用方应继续强杀（`PtyManager::Drop`
    /// 也会兜底），但测试要能断言「优雅停机后子进程不再存活」。
    pub async fn shutdown(&self, grace: std::time::Duration) -> Vec<String> {
        let panes = self.records();
        for pane in &panes {
            if let Err(error) = self.manager.close(&pane.pane_id) {
                eprintln!("melody.agents：关闭终端 {} 失败：{error}", pane.pane_id);
            }
        }
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let alive: Vec<String> = self
                .manager
                .list()
                .map(|list| {
                    list.into_iter()
                        .filter(|info| info.alive)
                        .map(|info| info.pane_id)
                        .collect()
                })
                .unwrap_or_default();
            if alive.is_empty() || tokio::time::Instant::now() >= deadline {
                if let Ok(mut records) = self.records.lock() {
                    records.clear();
                }
                return alive;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

/// 退出状态拿不到时的兜底：读运行时记录（可能已被清理）→ 0。
fn exit_code_fallback(manager: &PtyManager, pane_id: &str) -> u32 {
    manager
        .exit_status(pane_id)
        .and_then(|status| status.code)
        .and_then(|code| u32::try_from(code).ok())
        .unwrap_or(0)
}

/// 默认 shell。
///
/// 优先级：
/// 1. `MELODY_AGENTS_TEST_SHELL`（测试注入，例如 `/bin/cat`）；
/// 2. 设置里的 `terminal_shell`；
/// 3. 系统默认（unix `$SHELL` → `zsh`，Windows `powershell.exe`）。
pub fn resolve_shell(configured: Option<&str>) -> String {
    if let Ok(value) = std::env::var("MELODY_AGENTS_TEST_SHELL") {
        if !value.trim().is_empty() {
            return value;
        }
    }
    if let Some(shell) = configured {
        let trimmed = shell.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if cfg!(windows) {
        "powershell.exe".to_string()
    } else {
        std::env::var("SHELL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "zsh".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_shell_wins_over_system_default() {
        assert_eq!(resolve_shell(Some("/bin/bash")), "/bin/bash".to_string());
    }

    #[test]
    fn configured_shell_is_trimmed() {
        assert_eq!(resolve_shell(Some("  /bin/sh  ")), "/bin/sh".to_string());
    }
}
