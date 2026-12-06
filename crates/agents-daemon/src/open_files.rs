//! 已打开文件的磁盘快照登记表。
//!
//! 保存时的三条硬规则都靠它：
//!
//! 1. 只有**打开过**的路径才允许写回 —— 未打开就拒绝，避免 UI 的过期事件
//!    把某个文件当成「正在编辑」；
//! 2. 打开时 `editable=false`（超过 16 KiB / 非 UTF-8 / 超过 5 MiB 被拒）的
//!    一律拒绝保存；
//! 3. 打开时记下 `size` + `mtime`，保存前重新 stat，不一致就认定「外部修改」
//!    并拒绝写盘。
//!
//! 键是 `Guard::read_file` 解析后的规范路径字符串 —— 与推给 UI 的
//! `OpenFileVm.path` 完全一致，保存时不需要再猜一次。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_ui::{OpenFileVm, ViewUpdate};

use crate::bus::Services;
use crate::files::{self, FileMeta, OpenedFile};

/// 一个已打开文件的登记项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFileEntry {
    /// 打开时的磁盘状态。
    pub meta: FileMeta,
    /// 是否允许保存。
    pub editable: bool,
    /// 只读原因（可编辑时为空）。
    pub notice: String,
}

/// 按路径登记的已打开文件表（daemon 内存态，不持久化）。
#[derive(Debug, Clone, Default)]
pub struct OpenFiles {
    inner: Arc<Mutex<BTreeMap<String, OpenedFileEntry>>>,
}

impl OpenFiles {
    /// 新建空登记表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次成功打开（覆盖同一路径的旧快照 = 重新打开）。
    pub fn remember(&self, path: &str, meta: FileMeta, editable: bool, notice: String) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(
                path.to_string(),
                OpenedFileEntry {
                    meta,
                    editable,
                    notice,
                },
            );
        }
    }

    /// 查一个已打开文件。
    pub fn get(&self, path: &str) -> Option<OpenedFileEntry> {
        self.inner
            .lock()
            .ok()
            .and_then(|map| map.get(path).cloned())
    }

    /// 关闭标签时忘掉它：再保存必须重新打开。
    pub fn forget(&self, path: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(path);
        }
    }

    /// 列出某个路径自身及其目录下的所有已打开文件。
    ///
    /// 重命名 / 删除目录时要批量搬迁或关闭标签，必须按目录前缀匹配，
    /// 不能只匹配一个精确路径。
    pub fn paths_under(&self, prefix: &str) -> Vec<String> {
        let prefix = Path::new(prefix);
        self.inner
            .lock()
            .map(|map| {
                map.keys()
                    .filter(|path| Path::new(path).starts_with(prefix))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// 读一个已授权文件；失败时发中文错误并返回 `None`。
pub(crate) async fn read(services: &Services, resolved: &Path) -> Option<OpenedFile> {
    let target = resolved.to_path_buf();
    match crate::blocking(move || files::open_text(&target)).await {
        Ok(opened) => Some(opened),
        Err(error) => {
            services.error(error).await;
            None
        }
    }
}

/// 把打开结果登记进快照表并推给 UI（`FileContent`）。
pub(crate) async fn publish(services: &Services, resolved: &Path, opened: OpenedFile) {
    let display = resolved.to_string_lossy().to_string();
    services.open_files.remember(
        &display,
        opened.meta,
        opened.editable,
        opened.notice.clone(),
    );
    services
        .update(ViewUpdate::FileContent {
            file: OpenFileVm {
                path: display,
                language: files::language_for(resolved),
                content: opened.content,
                dirty: false,
                editable: opened.editable,
                notice: opened.notice,
                truncated: opened.truncated,
            },
        })
        .await;
}
