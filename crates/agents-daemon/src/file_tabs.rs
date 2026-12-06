//! 多文件标签：每工作区一份「打开中的文件列表 + 当前激活项」。
//!
//! 三件事必须分开看：
//!
//! 1. **持久化**在 `workspaces.open_tabs_json`（JSON 字符串数组）——重启后
//!    还能把用户的工作现场拉回来；
//! 2. **内存态**（[`FileTabs`]）多存一个「当前激活的是哪个」：这一位只会被
//!    标签点击改变，没必要每点一次都写一次库；
//! 3. **给 UI 的推送**永远是整体替换（[`ViewUpdate::FileTabs`]）：标签条是
//!    结构变化，增量补丁定位不到。
//!
//! 缺文件不是错误而是常态（用户删了文件、切了分支），恢复时跳过并在一条中文
//! 提示里点名，而不是让整个标签条消失。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agents_db::Workspace;
use agents_ui::{FileTabVm, OpenFileVm, ViewUpdate};

use crate::app::EffectContext;
use crate::bus::Services;
use crate::files;
use crate::paths::Guard;

/// 一个工作区最多保留的标签数（再多就该用搜索，而不是标签条）。
pub const MAX_TABS: usize = 32;

/// 一个工作区的标签状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabState {
    /// 按打开顺序排列的文件路径。
    pub tabs: Vec<String>,
    /// 当前激活的路径（不在 `tabs` 里时视为没有激活项）。
    pub active: Option<String>,
}

impl TabState {
    /// 标签列表是否包含某个路径。
    pub fn contains(&self, path: &str) -> bool {
        self.tabs.iter().any(|tab| tab == path)
    }

    /// 转成给 UI 的标签 VM 列表。
    pub fn vms(&self) -> Vec<FileTabVm> {
        self.tabs
            .iter()
            .map(|path| FileTabVm {
                title: agents_ui::file_name(path),
                dirty: false,
                path: path.clone(),
            })
            .collect()
    }
}

/// 工作区 id → 标签状态。
#[derive(Debug, Clone, Default)]
pub struct FileTabs {
    inner: Arc<Mutex<BTreeMap<String, TabState>>>,
}

impl FileTabs {
    /// 新建空登记表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 取某个工作区的状态（没加载过时返回 `None`）。
    pub fn snapshot(&self, workspace_id: &str) -> Option<TabState> {
        self.inner
            .lock()
            .ok()
            .and_then(|map| map.get(workspace_id).cloned())
    }

    /// 写入某个工作区的状态。
    pub fn set(&self, workspace_id: &str, state: TabState) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(workspace_id.to_string(), state);
        }
    }

    /// 忘记某个工作区（工作区被移除时）。
    pub fn forget(&self, workspace_id: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(workspace_id);
        }
    }
}

/// 当前工作区 id（没有选中工作区时给中文原因）。
fn require_workspace(context: &EffectContext) -> Result<String, String> {
    context
        .workspace_id
        .clone()
        .ok_or_else(|| "还没有选中工作区：请先在侧栏选择一个工作区".to_string())
}

/// 从数据库读工作区的已保存标签（内存里已有则直接用内存）。
async fn load_state(services: &Services, workspace_id: &str) -> Result<TabState, String> {
    if let Some(state) = services.file_tabs.snapshot(workspace_id) {
        return Ok(state);
    }
    let repos = services.repos.clone();
    let id = workspace_id.to_string();
    let row = crate::blocking(move || {
        repos
            .workspaces
            .get(&id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "工作区不存在（可能已经被移除）".to_string())
    })
    .await?;
    let state = TabState {
        active: None,
        tabs: row.open_tabs(),
    };
    services.file_tabs.set(workspace_id, state.clone());
    Ok(state)
}

/// 把标签列表写回 `workspaces.open_tabs_json`。
/// 把一个可能带符号链接的路径解析成标签里存的那种规范形态。
///
/// 解析失败（文件已删、越权）返回 `None`，调用方回落到原始路径：关闭一个已经
/// 不存在的文件仍然要能把它从标签条里摘掉。
fn resolve_existing(dirs: &[PathBuf], path: &str) -> Option<String> {
    Guard::new(dirs)
        .read_file(path)
        .ok()
        .map(|resolved| resolved.to_string_lossy().into_owned())
}

async fn persist(services: &Services, workspace_id: &str, tabs: &[String]) {
    let encoded = if tabs.is_empty() {
        None
    } else {
        serde_json::to_string(tabs).ok()
    };
    let repos = services.repos.clone();
    let id = workspace_id.to_string();
    let result = crate::blocking(move || {
        repos
            .workspaces
            .set_open_tabs(&id, encoded.as_deref())
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = result {
        services.error(format!("保存文件标签失败：{error}")).await;
    }
}

/// 读一个文件并推给 UI（内容 + 语言高亮信息 + 只读标记）。
async fn push_file(services: &Services, context: &EffectContext, path: &str) {
    let path = crate::effects::resolve_workspace_path(context, path);
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(&path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let Some(opened) = crate::open_files::read(services, &resolved).await else {
        return;
    };
    crate::open_files::publish(services, &resolved, opened).await;
}

/// 推一次标签条（整体替换）。
async fn push_tabs(services: &Services, state: &TabState) {
    services
        .update(ViewUpdate::FileTabs {
            tabs: state.vms(),
            active: state.active.clone(),
        })
        .await;
}

/// 在新标签里打开一个文件（已打开时等价于激活）。
pub async fn open(services: &Services, context: &EffectContext, path: &str) {
    let workspace_id = match require_workspace(context) {
        Ok(id) => id,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let path = crate::effects::resolve_workspace_path(context, path);
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(&path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let display = resolved.to_string_lossy().to_string();
    // 规则 1：先按「打开规则」读一遍。超过 8 MiB / 不可读时直接拒绝，
    // 不登记标签 —— 否则标签条里会出现一个永远打不开的条目。
    let Some(opened) = crate::open_files::read(services, &resolved).await else {
        return;
    };
    let mut state = match load_state(services, &workspace_id).await {
        Ok(state) => state,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if !state.contains(&display) {
        if state.tabs.len() >= MAX_TABS {
            services
                .error(format!(
                    "标签已达上限（{MAX_TABS} 个）：请先关闭几个再打开新的文件"
                ))
                .await;
            return;
        }
        state.tabs.push(display.clone());
    }
    state.active = Some(display.clone());
    services.file_tabs.set(&workspace_id, state.clone());
    persist(services, &workspace_id, &state.tabs).await;
    push_tabs(services, &state).await;
    crate::open_files::publish(services, &resolved, opened).await;
}

fn renamed_tabs(tabs: &[String], from: &str, to: &str) -> Vec<(String, String)> {
    tabs.iter()
        .filter_map(|tab| {
            let suffix = Path::new(tab).strip_prefix(from).ok()?;
            let next = Path::new(to).join(suffix).to_string_lossy().into_owned();
            (next != *tab).then(|| (tab.clone(), next))
        })
        .collect()
}

fn tabs_under<'a>(tabs: &'a [String], prefix: &str) -> Vec<&'a String> {
    let prefix = Path::new(prefix);
    tabs.iter()
        .filter(|tab| Path::new(tab).starts_with(prefix))
        .collect()
}

/// 重命名 / 移动后把标签路径改到新位置（内容快照一起搬过去）。
pub async fn retarget(services: &Services, context: &EffectContext, from: &str, to: &str) {
    let Ok(workspace_id) = require_workspace(context) else {
        return;
    };
    let mut state = match load_state(services, &workspace_id).await {
        Ok(state) => state,
        Err(_) => return,
    };
    // 目录重命名/移动时，标签和快照都要按前缀批量搬迁。
    let renames = renamed_tabs(&state.tabs, from, to);
    if renames.is_empty() {
        return;
    }
    for (old, new) in &renames {
        if let Some(index) = state.tabs.iter().position(|tab| tab == old) {
            state.tabs[index] = new.clone();
        }
        if state.active.as_deref() == Some(old.as_str()) {
            state.active = Some(new.clone());
        }
        if let Some(entry) = services.open_files.get(old) {
            services.open_files.forget(old);
            services
                .open_files
                .remember(new, entry.meta, entry.editable, entry.notice);
        }
    }
    services.file_tabs.set(&workspace_id, state.clone());
    persist(services, &workspace_id, &state.tabs).await;
    push_tabs(services, &state).await;
}

/// 文件被删除后把它的标签摘掉（幂等）。
pub async fn forget_path(services: &Services, context: &EffectContext, path: &str) {
    let Ok(workspace_id) = require_workspace(context) else {
        return;
    };
    let mut state = match load_state(services, &workspace_id).await {
        Ok(state) => state,
        Err(_) => return,
    };
    // 删除目录时，其下所有标签和快照都要一起关闭。
    let prefix = Path::new(path);
    let removed: Vec<String> = tabs_under(&state.tabs, path).into_iter().cloned().collect();
    if removed.is_empty() {
        services.open_files.forget(path);
        return;
    }
    let index = state
        .tabs
        .iter()
        .position(|tab| Path::new(tab).starts_with(prefix))
        .unwrap_or(0);
    state.tabs.retain(|tab| !Path::new(tab).starts_with(prefix));
    for removed_path in &removed {
        services.open_files.forget(removed_path);
    }
    if state
        .active
        .as_deref()
        .is_none_or(|active| Path::new(active).starts_with(prefix))
    {
        state.active = state
            .tabs
            .get(index.saturating_sub(1))
            .or_else(|| state.tabs.first())
            .cloned();
    }
    services.file_tabs.set(&workspace_id, state.clone());
    persist(services, &workspace_id, &state.tabs).await;
    push_tabs(services, &state).await;
}

/// 切换到一个已经打开的标签并重读内容。
pub async fn activate(services: &Services, context: &EffectContext, path: &str) {
    let path = crate::effects::resolve_workspace_path(context, path);
    let workspace_id = match require_workspace(context) {
        Ok(id) => id,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let guard = Guard::new(&context.authorized_dirs);
    let resolved = match guard.read_file(&path) {
        Ok(path) => path,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let display = resolved.to_string_lossy().to_string();
    let mut state = match load_state(services, &workspace_id).await {
        Ok(state) => state,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    if !state.contains(&display) {
        // UI 已经关掉了这个标签，再点就是过期事件；不该偷偷把它加回来。
        services
            .error(format!(
                "`{}` 不在打开中的标签里，无法激活",
                agents_ui::file_name(&display)
            ))
            .await;
        return;
    }
    state.active = Some(display.clone());
    services.file_tabs.set(&workspace_id, state.clone());
    push_tabs(services, &state).await;
    push_file(services, context, &display).await;
}

/// 关闭一个标签（不删磁盘文件）。关闭激活项时顺延到相邻标签。
pub async fn close(services: &Services, context: &EffectContext, path: &str) {
    let workspace_id = match require_workspace(context) {
        Ok(id) => id,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    // 标签里存的是 `Guard::read_file` 规范化后的路径（符号链接会被解析），
    // 这里必须先做同样的解析，否则用另一条等价路径关闭会静默失配 ——
    // 标签没被删掉，`open_files` 也没被忘掉，保存会「意外成功」。
    let canonical = resolve_existing(&context.authorized_dirs, path);
    let path = canonical.as_deref().unwrap_or(path);
    let mut state = match load_state(services, &workspace_id).await {
        Ok(state) => state,
        Err(error) => {
            services.error(error).await;
            return;
        }
    };
    let Some(index) = state.tabs.iter().position(|tab| tab == path) else {
        // 幂等：两次关闭同一条（UI 连点）不该报错。
        return;
    };
    state.tabs.remove(index);
    // 关掉标签 = 不再「打开」：之后的保存请求必须重新打开文件。
    services.open_files.forget(path);
    let was_active = state.active.as_deref() == Some(path);
    if was_active || state.active.is_none() {
        state.active = state
            .tabs
            .get(index.saturating_sub(1))
            .or_else(|| state.tabs.first())
            .cloned();
    }
    if state.active.is_none() {
        state.active = state.tabs.first().cloned();
    }
    services.file_tabs.set(&workspace_id, state.clone());
    persist(services, &workspace_id, &state.tabs).await;
    push_tabs(services, &state).await;
    // 关掉的是当前在看的那一份：把顺延到的标签内容读过来；一个都不剩就推空。
    match state.active.clone() {
        Some(next) if was_active => push_file(services, context, &next).await,
        None if was_active => {
            services
                .update(ViewUpdate::FileContent {
                    file: OpenFileVm::default(),
                })
                .await;
        }
        _ => {}
    }
}

/// 按数据库里的 `open_tabs` 重建标签（启动、切工作区时调用）。
///
/// 缺失 / 超过 8 MiB 的文件跳过并分别点名；列表因此发生变化时回写数据库，
/// 避免每次启动都重复报告同一批已经不存在的文件。
pub async fn restore(services: &Services, workspace_id: &str) {
    let state = match load_state(services, workspace_id).await {
        Ok(state) => state,
        Err(_) => {
            // 工作区不存在：交给上层其它路径报告，这里不重复刷错误。
            return;
        }
    };
    if state.tabs.is_empty() {
        services.file_tabs.set(workspace_id, state);
        return;
    }
    let guard = Guard::new(&services.authorized_dirs());
    let mut kept: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut oversized: Vec<String> = Vec::new();
    for path in &state.tabs {
        match guard.read_file(path) {
            Ok(resolved) => {
                // 规则 4：恢复也要过「打开规则」，超限文件不塞回标签条。
                let target = resolved.clone();
                match crate::blocking(move || files::inspect(&target)).await {
                    Ok(_) => {
                        let display = resolved.to_string_lossy().to_string();
                        if !kept.contains(&display) {
                            kept.push(display);
                        }
                    }
                    Err(error) if error == files::TOO_LARGE_NOTICE => {
                        oversized.push(path.clone());
                    }
                    Err(_) => missing.push(path.clone()),
                }
            }
            Err(_) => missing.push(path.clone()),
        }
    }
    let active = state
        .active
        .clone()
        .filter(|path| kept.iter().any(|item| item == path))
        .or_else(|| kept.first().cloned());
    let next = TabState {
        tabs: kept.clone(),
        active: active.clone(),
    };
    services.file_tabs.set(workspace_id, next.clone());
    push_tabs(services, &next).await;
    if !missing.is_empty() {
        let names: Vec<String> = missing
            .iter()
            .take(3)
            .map(|path| agents_ui::file_name(path))
            .collect();
        let more = if missing.len() > names.len() {
            format!(" 等 {} 个", missing.len())
        } else {
            String::new()
        };
        services
            .error(format!(
                "以下标签未能恢复（文件不存在或不可读）：{}{more}",
                names.join("、")
            ))
            .await;
    }
    if !oversized.is_empty() {
        let names: Vec<String> = oversized
            .iter()
            .take(3)
            .map(|path| agents_ui::file_name(path))
            .collect();
        let more = if oversized.len() > names.len() {
            format!(" 等 {} 个", oversized.len())
        } else {
            String::new()
        };
        services
            .error(format!(
                "以下标签超过 8 MiB，已跳过：{}{more}",
                names.join("、")
            ))
            .await;
    }
    if kept.len() != state.tabs.len() {
        persist(services, workspace_id, &kept).await;
    }
    if let Some(path) = active {
        let digests = Guard::new(&services.authorized_dirs());
        if let Ok(resolved) = digests.read_file(&path) {
            if let Some(opened) = crate::open_files::read(services, &resolved).await {
                crate::open_files::publish(services, &resolved, opened).await;
            }
        }
    }
}

/// 工作区行 → 内存态（首次加载时用，便于 App 在推列表前就对好状态）。
pub fn adopt(services: &Services, workspace: &Workspace) {
    if services.file_tabs.snapshot(&workspace.id).is_none() {
        services.file_tabs.set(
            &workspace.id,
            TabState {
                active: None,
                tabs: workspace.open_tabs(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_state_vms_use_the_file_name() {
        let state = TabState {
            tabs: vec![
                "/repo/src/main.rs".to_string(),
                "/repo/README.md".to_string(),
            ],
            active: Some("/repo/src/main.rs".to_string()),
        };
        let vms = state.vms();
        assert_eq!(vms.len(), 2);
        assert_eq!(vms[0].title, "main.rs");
        assert_eq!(vms[1].title, "README.md");
        assert!(state.contains("/repo/README.md"));
        assert!(!state.contains("/repo/gone.rs"));
    }

    #[test]
    fn renaming_a_directory_retargets_every_open_tab_below_it() {
        let tabs = vec![
            "/repo/src/main.rs".to_string(),
            "/repo/src/deep/lib.rs".to_string(),
            "/repo/src2/other.rs".to_string(),
            "/repo/README.md".to_string(),
        ];
        let renames = renamed_tabs(&tabs, "/repo/src", "/repo/lib");
        // 用 Path::join 生成期望值：Windows 的路径分隔符是 `\`。
        let after = |rel: &str| {
            Path::new("/repo/lib")
                .join(rel)
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(
            renames,
            vec![
                ("/repo/src/main.rs".to_string(), after("main.rs")),
                ("/repo/src/deep/lib.rs".to_string(), after("deep/lib.rs"))
            ],
            "按目录前缀批量改名，且不能误伤同前缀的兄弟目录"
        );
    }

    #[test]
    fn deleting_a_directory_closes_every_tab_below_it() {
        let tabs = vec![
            "/repo/src/main.rs".to_string(),
            "/repo/src/deep/lib.rs".to_string(),
            "/repo/src2/other.rs".to_string(),
        ];
        assert_eq!(
            tabs_under(&tabs, "/repo/src"),
            vec![&tabs[0], &tabs[1]],
            "Path::starts_with 按组件匹配，/repo/src2 不应被删除"
        );
        assert_eq!(tabs_under(&tabs, "/repo/src/main.rs"), vec![&tabs[0]]);
    }

    #[test]
    fn registry_is_keyed_by_workspace() {
        let tabs = FileTabs::new();
        assert!(tabs.snapshot("w1").is_none());
        tabs.set(
            "w1",
            TabState {
                tabs: vec!["/a".to_string()],
                active: Some("/a".to_string()),
            },
        );
        let state = tabs.snapshot("w1").unwrap_or_default();
        assert_eq!(state.tabs, vec!["/a".to_string()]);
        tabs.forget("w1");
        assert!(tabs.snapshot("w1").is_none());
    }
}
