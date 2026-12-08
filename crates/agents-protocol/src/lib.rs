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
//!
//! # 用法
//!
//! daemon 侧的主循环大致长这样（示意，省略错误处理）：
//!
//! ```ignore
//! let stdin = std::io::stdin();
//! let mut reader = FrameReader::new(stdin.lock());
//! let stdout = std::io::stdout();
//! let mut writer = FrameWriter::new(stdout.lock());
//! while let Some(frame) = reader.read_host_frame()? {
//!     match frame {
//!         HostFrame::Render { request_id, .. } => {
//!             writer.write_plugin(&PluginFrame::ok_with_view(request_id, build_view()))?;
//!         }
//!         HostFrame::Shutdown => break,
//!         _ => {}
//!     }
//! }
//! ```
//!
//! # 红线
//!
//! - `stdout` 上只有协议帧，日志一律 `stderr`；
//! - 单行 ≤ [`MAX_LINE_BYTES`]，单块终端输出 ≤ [`MAX_TERMINAL_CHUNK`]；
//! - 零 `unsafe`、零 `unwrap` / `expect`、零颜色字面量（颜色只能用 [`ColorToken`]）。

#![forbid(unsafe_code)]

pub mod bridge;
pub mod error;
pub mod frame;
pub mod pane;

/// 本插件在宿主里的插件 id（同时是 `plugins/<id>/` 目录名）。
pub const PLUGIN_ID: &str = "melody.agents";

/// 编译期对齐的宿主插件协议版本。
///
/// 真源是 `melody-plugin-api::PROTOCOL_VERSION`；这里只是给 daemon 一个稳定的
/// 引用点，避免各处直接写整数 `1`。
pub const PROTOCOL_VERSION: u32 = melody_plugin_api::PROTOCOL_VERSION;

pub use bridge::{
    BridgeEndpoint, BridgeFrame, BRIDGE_BIND_ADDR, BRIDGE_ENDPOINT_FILE, BRIDGE_PROTOCOL_VERSION,
    MAX_STEER_TEXT_BYTES,
};
pub use error::{ProtocolError, ProtocolResult};
pub use frame::{
    check_protocol, check_range, FrameReader, FrameWriter, HostFrame, LogLevel, PluginFrame,
    MAX_LINE_BYTES, MAX_PANE_ID_BYTES, MAX_TERMINAL_CHUNK, SIDECAR_PROTOCOL_MIN,
    SIDECAR_PROTOCOL_VERSION,
};
pub use pane::{
    is_local_pane_id, is_this_plugin_pane, local_pane_id, qualify_pane_id, validate_local_pane_id,
    MAX_LOCAL_PANE_ID_BYTES, PANE_PREFIX,
};

// ── 宿主协议类型（唯一真源：`melody-plugin-api`，此处仅重导出）────────────────
//
// `ViewNode` 的整棵子树类型也一并导出：agents-ui 要直接构造 `Split` / `Tabs` /
// `VirtualList` / `MentionInput` / `Canvas`，不给它们二次包装的机会，才不会出现
// 「协议里有两套 Split」的漂移。
pub use melody_plugin_api as host_api;
pub use melody_plugin_api::{
    apply_patches,
    is_valid_http_domain,
    is_valid_node_id,
    AccordionItem,
    BreadcrumbItem,
    ButtonStyle,
    CapabilitySpec,
    ColorToken,
    ContextMenuItem,
    ControlSize,
    DrawCmd,
    ListItem,
    ManifestError,
    NavigationSpec,
    PermissionSpec,
    PluginManifest,
    Point,
    RadiusToken,
    RuntimeTier,
    SettingField,
    SettingValue,
    SettingsError,
    SettingsSchema,
    SettingsValues,
    Spacing,
    SplitDirection,
    StackAlign,
    StackJustify,
    TabSpec,
    TextAlign,
    TextSize,
    TextStyle,
    TextWeight,
    TransitionKind,
    TreeAction,
    TreeNode,
    UiEvent,
    UiEventError,
    ViewError,
    ViewNode,
    ViewPatchOp,
    // 视图层的 `SelectOption`（`ViewNode::Select.options` / `MentionInput.suggestions` 用）。
    // 注意：宿主根同时导出了**设置**用的同名类型（`settings::SelectOption`），
    // 必须显式取 `ViewSelectOption` 这个别名，否则会拿到设置类型 —— 两者字段相同
    // 但类型不同，构造 `Select` 时会在 `ViewNode::validate` 处类型不符。
    ViewSelectOption,
    MAX_WIDGET_PAYLOAD_BYTES,
};
