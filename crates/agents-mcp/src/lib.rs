//! `melody-agents-mcp`：melody.agents 的伴生 stdio MCP Server。
//!
//! 外部 MCP 客户端（编辑器、终端 Agent）按需拉起这个短命进程；它不直接跑任务，
//! 而是通过 daemon 写在 `MELODY_CONFIG_DIR/bridge.json` 里的回环端口，把任务
//! 委托给正在运行的 daemon（见 [`agents_protocol::bridge`]）。
//!
//! 硬约束：
//! - stdout 上**只有** MCP 协议行（一行一条 JSON-RPC），日志一律 stderr，启动不打印 banner；
//! - 每行请求独立处理，通知（无 `id`）不回包；
//! - 解析失败回 `-32700`，参数错误回 `-32602`，内部错误回 `-32603`，文案中文可读。

pub mod bridge;
pub mod server;

use std::io;
use std::path::PathBuf;

use agents_protocol::{FrameReader, FrameWriter, ProtocolError};

pub use bridge::{
    BridgeConfig, BridgeError, BridgeInfo, CancelReport, DelegateRequest, Outcome, ProgressLine,
    SocketBackend, StatusReport, SteerReport, TaskBackend, TaskReport, DEFAULT_DELEGATE_TIMEOUT,
    DEFAULT_QUERY_TIMEOUT, DEFAULT_STEER_TIMEOUT, SNAPSHOT_QUIET_WINDOW,
};
pub use server::{
    McpServer, LATEST_PROTOCOL_VERSION, SERVER_NAME, SERVER_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
    TOOL_NAMES,
};

/// 解析进程参数。
///
/// MCP 客户端一般通过 `env` 传 `MELODY_CONFIG_DIR`，这里额外支持两个可选开关，
/// 方便本机排查时手动指定。未知参数一律忽略（MCP 客户端偶尔会塞自己的参数）。
pub fn config_from_args(args: &[String]) -> BridgeConfig {
    let mut config = BridgeConfig::from_env();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        match arg.as_str() {
            "--config-dir" => {
                if let Some(value) = args.get(index) {
                    config.config_dir = Some(PathBuf::from(value));
                    index += 1;
                }
            }
            "--endpoint" => {
                if let Some(value) = args.get(index) {
                    config.endpoint = Some(value.clone());
                    index += 1;
                }
            }
            _ => {}
        }
    }
    config
}

/// stdio 主循环：读到 EOF（客户端关闭管道）就正常退出。
pub fn serve_stdio<B: TaskBackend>(server: &McpServer<B>) -> Result<(), String> {
    let stdin = io::stdin();
    let mut reader = FrameReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = FrameWriter::new(stdout.lock());
    loop {
        match reader.read_line() {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(reply) = server.handle_line(&line) {
                    writer
                        .write_line(&reply)
                        .map_err(|error| format!("写入标准输出失败：{error}"))?;
                }
            }
            Ok(None) => return Ok(()),
            // 管道断开之后继续读也没有意义，直接按失败退出。
            Err(ProtocolError::Io(error)) => {
                return Err(format!("读取标准输入失败：{error}"));
            }
            // 超长行已经被 FrameReader 丢到行尾，流没有错位，回一帧错误后继续。
            Err(error) => {
                let reply = server.malformed_reply(&error.to_string());
                writer
                    .write_line(&reply)
                    .map_err(|write| format!("写入标准输出失败：{write}"))?;
            }
        }
    }
}
