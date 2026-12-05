//! `melody-agents-mcp` 入口：装配 stdio MCP Server。
//!
//! 启动时**不打印任何东西**：stdout 上出现的第一行必须是应答，任何提示都会
//! 让 MCP 客户端把它当成非法帧。

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let backend = agents_mcp::SocketBackend::new(agents_mcp::config_from_args(&args));
    let server = agents_mcp::McpServer::new(backend);
    match agents_mcp::serve_stdio(&server) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("melody-agents-mcp：{message}");
            std::process::ExitCode::FAILURE
        }
    }
}
