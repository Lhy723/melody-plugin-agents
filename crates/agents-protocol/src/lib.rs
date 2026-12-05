//! `melody.agents` 的协议唯一真源。
//!
//! 本 crate 只做三件事，且不做第四件：
//! 1. **重导出宿主类型**：`ViewNode` / `UiEvent` / `ViewPatchOp` / `DrawCmd` /
//!    `ColorToken` 等一律来自 `melody-plugin-api`，这里只 `pub use`，绝不手抄
//!    第二份定义 —— 协议字段一旦出现两份，就一定会漂移；
//! 2. **定义进程边界上的帧**：宿主 ↔ sidecar 的 NDJSON 帧（[`frame`]）、终端
//!    pane id 规则（[`pane`]）、伴生二进制 ↔ daemon 的本地桥接帧（[`bridge`]）；
//! 3. **提供编解码工具**：单行读取器/写入器、加剥前缀的 helper。
//!
//! 它不打印任何东西（日志由调用方写 `stderr`），不碰文件系统，不做 IO 调度。

#![forbid(unsafe_code)]

/// 本插件在宿主里的插件 id（同时是 `plugins/<id>/` 目录名）。
pub const PLUGIN_ID: &str = "melody.agents";

/// 编译期对齐的宿主插件协议版本。
///
/// 真源是 `melody-plugin-api::PROTOCOL_VERSION`；这里只是给 daemon 一个稳定的
/// 引用点，避免各处直接写整数 `1`。
pub const PROTOCOL_VERSION: u32 = melody_plugin_api::PROTOCOL_VERSION;
