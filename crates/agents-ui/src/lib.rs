//! `melody.agents` 的三栏工作台状态机。
//!
//! # 职责
//!
//! 把 daemon 注入的数据（[`ViewUpdate`]）与宿主回传的交互（`UiEvent`）翻译成：
//!
//! 1. 一棵 [`ViewNode`] 树（或一串 [`ViewPatchOp`] 增量补丁）—— 交给宿主渲染；
//! 2. 一串 [`Effect`] —— 交给 daemon 执行真正的副作用。
//!
//! # 铁律
//!
//! - **纯状态机**：不读文件、不发网络、不起进程、不取系统时间、不用随机数、
//!   不设定时器。空闲时没有任何循环，CPU 占用为零；
//! - **零硬编码颜色**：颜色只出现在 `ColorToken` 上，源码里没有色值字面量；
//! - **全中文文案**：面向用户的每一句话都是中文；
//! - **零 `unsafe` / 零 `unwrap` / 零 `expect`**：一行坏数据不能拖垮整个 sidecar。
//!
//! # 用法
//!
//! ```ignore
//! let mut view = AgentsView::new(settings, schema);
//! let tree = view.render();
//! // 宿主事件 → 用户意图
//! for effect in view.handle(event) {
//!     daemon.execute(effect);
//! }
//! // daemon 数据 → 增量补丁；不可定位时返回空并置 full_render_required
//! let ops = view.apply(update);
//! if view.take_full_render() {
//!     push(view.render());
//! } else if !ops.is_empty() {
//!     push_ops(ops);
//! }
//! ```

#![forbid(unsafe_code)]

mod canvas;
pub mod dropped_paths;
pub mod effect;
pub(crate) mod ids;
pub mod model;
pub mod setting;
pub(crate) mod text;
pub(crate) mod ui_render;
pub mod update;
mod view;

pub use dropped_paths::{sanitize_dropped_paths, sanitize_with_limit, DroppedPaths};
pub use effect::{Effect, WindowContent};
pub use model::*;
pub use setting::{
    private_setting_schema, SettingKind, SettingSpec, SettingsDraft, UiError,
    PRIVATE_DEFAULT_WORKSPACE, PRIVATE_GIT_PROVIDER, PRIVATE_MAX_PARALLEL,
};
pub use update::{PoppedWindow, ViewUpdate};
pub use view::{AgentsView, MAX_APPLY_BYTES};

/// 本插件在宿主里的 id（与 `agents-protocol` 同一真源）。
pub use agents_protocol::PLUGIN_ID;

/// 终端 `Widget` 需要的 pane id 前缀（`melody.agents:`）。
pub use agents_protocol::PANE_PREFIX;

/// 宿主协议类型（daemon 侧直接用这些名字，不必再写一遍 `agents_protocol::`）。
pub use agents_protocol::{
    apply_patches, ColorToken, SettingValue, SettingsValues, TabSpec, TreeNode, UiEvent, ViewError,
    ViewNode, ViewPatchOp,
};
