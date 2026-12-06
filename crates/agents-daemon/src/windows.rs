//! 插件子窗口注册表（宿主 v2 的 `open_window` / `update_window` / `close_window`）。
//!
//! 宿主只认窗口 id：`window_closed` 带回来的 id、`dispatch` 帧里的
//! `window_id` 都要能查到「这是哪一块内容」，插件才知道该把事件交给谁、
//! 关窗后该恢复哪个按钮。这份映射只在这里维护，UI 侧拿到的是
//! [`agents_ui::ViewUpdate::PoppedWindows`] 的一份快照。
//!
//! 上限沿用宿主常量 [`MAX_PLUGIN_WINDOWS`]：宿主自己也会拒第 9 个窗口，
//! 但插件先在本地挡住，用户看到的是一句明确的中文提示而不是一次静默失败。

use std::collections::BTreeMap;

use agents_protocol::host_api::MAX_PLUGIN_WINDOWS;
use agents_ui::{PoppedWindow, WindowContent};

/// 当前开着的子窗口。
#[derive(Debug, Default)]
pub struct Windows {
    /// 单调递增的序号：窗口 id 一旦发出就不再复用，宿主侧的旧事件自然失配。
    next: u64,
    /// 按窗口 id 索引。
    open: BTreeMap<String, PoppedWindow>,
}

impl Windows {
    /// 空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 与 UI 同步的快照（顺序稳定，便于比较与打日志）。
    pub fn list(&self) -> Vec<PoppedWindow> {
        self.open.values().cloned().collect()
    }

    /// 按窗口 id 取。
    pub fn get(&self, window_id: &str) -> Option<&PoppedWindow> {
        self.open.get(window_id)
    }

    /// 同一块内容是否已经弹出去过（重复点「弹出」不该再开一个）。
    pub fn find(&self, content: &WindowContent) -> Option<&PoppedWindow> {
        self.open.values().find(|window| &window.content == content)
    }

    /// 是否已经没有子窗口。
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// 登记一个新窗口；超过 [`MAX_PLUGIN_WINDOWS`] 时返回中文原因。
    pub fn register(&mut self, content: WindowContent, floating: bool) -> Result<String, String> {
        if let Some(existing) = self.find(&content) {
            return Ok(existing.window_id.clone());
        }
        if self.open.len() >= MAX_PLUGIN_WINDOWS {
            return Err(format!(
                "最多同时打开 {MAX_PLUGIN_WINDOWS} 个子窗口，请先收回一个再弹"
            ));
        }
        self.next += 1;
        let window_id = format!("win-{}", self.next);
        self.open.insert(
            window_id.clone(),
            PoppedWindow {
                window_id: window_id.clone(),
                content,
                floating,
            },
        );
        Ok(window_id)
    }

    /// 移除一个窗口（宿主 `window_closed` 或插件主动收回都会走这里）。
    pub fn remove(&mut self, window_id: &str) -> Option<PoppedWindow> {
        self.open.remove(window_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str) -> WindowContent {
        WindowContent::Session {
            session_id: id.to_string(),
        }
    }

    #[test]
    fn ids_are_unique_and_never_reused() {
        let mut windows = Windows::new();
        let first = windows.register(session("s1"), false).ok();
        let second = windows.register(session("s2"), true).ok();
        assert_eq!(first.as_deref(), Some("win-1"));
        assert_eq!(second.as_deref(), Some("win-2"));
        assert!(windows.remove("win-1").is_some());
        let third = windows.register(session("s3"), false).ok();
        assert_eq!(third.as_deref(), Some("win-3"));
        // 同一块内容重复弹出：返回既有窗口，不新开。
        assert_eq!(
            windows.register(session("s2"), false).ok().as_deref(),
            Some("win-2")
        );
        assert_eq!(windows.list().len(), 2);
    }

    #[test]
    fn the_ninth_window_is_refused_with_a_chinese_reason() {
        let mut windows = Windows::new();
        for index in 0..MAX_PLUGIN_WINDOWS {
            assert!(windows
                .register(session(&format!("s{index}")), false)
                .is_ok());
        }
        let error = windows.register(WindowContent::Terminal, false).err();
        assert!(
            error.unwrap_or_default().contains("最多同时打开"),
            "超限必须给出可读原因"
        );
        assert!(!windows.is_empty());
    }
}
