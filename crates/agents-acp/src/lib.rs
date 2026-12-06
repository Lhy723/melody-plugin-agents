//! `melody.agents` 的 Agent 接入层。
//!
//! 三块互相独立、又能拼在一起的能力：
//!
//! 1. **ACP 客户端运行时**（[`client`]）：用 stdio JSON-RPC 2.0 驱动任意 ACP
//!    Agent —— `initialize` 握手、`session/new` / `load` / `prompt` / `cancel`、
//!    `session/update` 流式事件、`session/request_permission` 审批、
//!    `fs/*` 与 `terminal/*` 反向请求（带 `MELODY_AUTHORIZED_DIRS` 白名单）、
//!    Fork（原生 / 复制 transcript / 新会话 + 摘要种子）、运行中 Steer（并发
//!    prompt 或排队）、取消宽限期后强杀进程组；
//! 2. **Agent 注册表**（[`registry`]）：26 个内置预设 + 自定义 ACP Agent +
//!    Distribution（npx / uvx / binary）解析；
//! 3. **会话历史**（[`transcript`] / [`parsers`] / [`history`] / [`handoff`]）：
//!    26 个本地会话解析器、只读扫描/导入入口、统一消息模型、跨 Agent 交接包。
//!
//! # 红线
//!
//! - 零 `unsafe`：进程组用 std 的 `process_group` / `creation_flags` 建，
//!   组杀走 nix（unix）与 `taskkill /T`（Windows）；
//! - 零 `unwrap` / `expect`（含测试，测试返回 `Result`）；
//! - 错误一律 [`AcpError`]，不向上抛 `anyhow`；
//! - 注释、日志、错误信息一律中文；
//! - 不用假数据实现功能：解析器读真实磁盘格式，客户端说真实 JSON-RPC。
//!
//! # 快速上手
//!
//! ```ignore
//! let registry = AgentRegistry::builtin();
//! let preset = registry.require("claude-code")?;
//! let config = SessionConfig::new(preset.clone(), std::env::current_dir()?)
//!     .with_authorized_dirs(AuthorizedDirs::from_env());
//! let (client, mut session) = AcpClient::spawn(config).await?;
//! tokio::spawn(async move {
//!     while let Some(event) = session.events.recv().await {
//!         // 把事件转成 ViewPatchOp 推给 UI
//!     }
//! });
//! let outcome = client.prompt(vec![PromptPart::text("你好")]).await?;
//! ```

#![forbid(unsafe_code)]
// 错误类型故意做得「信息完整」（带路径、命令、JSON-RPC 原始 data），
// 因此体积超过 clippy 默认的 128 字节阈值。这里显式接受这个代价：
// 一个能直接展示给用户的中文错误，比 Box 一层再解引用更重要。
#![allow(clippy::result_large_err)]

pub mod client;
pub mod error;
pub mod handoff;
pub mod history;
pub mod parsers;
pub mod paths;
pub mod process;
pub mod protocol;
pub mod registry;
pub mod rpc;
pub mod terminal;
pub mod transcript;
pub mod transport;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use client::{
    AcpClient, ForkMethod, ForkOptions, ForkOutcome, PermissionPolicy, PromptOutcome,
    SessionConfig, SessionEvent, SessionHandle, SteerOutcome, DEFAULT_CANCEL_GRACE,
    DEFAULT_EVENT_BUFFER, DEFAULT_HANDSHAKE_TIMEOUT,
};
pub use error::{AcpError, AcpResult};
pub use handoff::{handoff, HandoffAttachment, HandoffBundle, HandoffMode, HandoffOptions};
pub use history::{
    available_import_agents, scan_transcripts, scan_transcripts_incremental, transcript_alive,
    ImportOptions, ImportScan, ImportedTranscript,
};
pub use parsers::{all_parsers, parser_for, Flavor, LayoutParser, ParserConfig};
pub use paths::{AuthorizedDirs, AUTHORIZED_DIRS_ENV};
pub use process::{kill_process_group, AgentProcess, LaunchCommand};
pub use protocol::{
    AgentCapabilities, AgentInfo, AvailableCommand, ClientCapabilities, ContentBlock,
    InitializeParams, InitializeResult, McpServerConfig, McpTransport, ModeInfo, ModelInfo,
    PermissionOption, PermissionOptionKind, PermissionOutcome, PermissionRequest, PlanEntry,
    PlanPriority, PlanStatus, PromptPart, PromptResponse, SessionInfo, SessionModels, SessionModes,
    SessionUpdate, StopReason, ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolKind, Usage, ACP_PROTOCOL_VERSION,
};
pub use registry::{
    resolve_program, validate_agent_id, AgentPreset, AgentRegistry, CustomAgentSpec, Distribution,
    DistributionKind,
};
pub use rpc::{RpcErrorObject, RpcId, RpcMessage};
pub use transcript::{
    Transcript, TranscriptMessage, TranscriptParser, TranscriptRole, TranscriptToolCall,
};
pub use transport::{FrameLine, LineReader, LineWriter, MAX_LINE_BYTES};
