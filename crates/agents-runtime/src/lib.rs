//! `melody.agents` 的运行时能力层。
//!
//! 这个 crate 是 daemon 的「手和脚」：它自己不做协议调度、不碰 SQLite、不实现 ACP
//! 客户端、也不直接调用 git 命令，而是把 14 块能力做成可单独测试的模块，并通过
//! **端口 trait** 与外部世界解耦：
//!
//! | 模块 | 能力 | 对外依赖方式 |
//! | :--- | :--- | :--- |
//! | [`pty`] | 多终端托管（`portable-pty`） | 直接实现 |
//! | [`todos`] | 无人值守待办队列状态机 | [`todos::TodoStore`] / [`todos::WorktreeProvisioner`] / [`todos::AgentExecutor`] / [`todos::TodoMerger`] |
//! | [`cron`] | 5 段 Cron 调度 | 纯计算 |
//! | [`skills`] | `SKILL.md` 扫描、安装、启停 | 文件系统 |
//! | [`mcp`] | `mcp.json` 管理与 stdio 探测 | 子进程 |
//! | [`tokens`] | Token 聚合、成本估算、Canvas 图表 | 纯计算 + `DrawCmd` |
//! | [`boot`] | 项目骨架生成 | 文件系统（可选 `git init`） |
//! | [`board`] | 多 Agent 看板状态 | 纯函数 |
//! | [`office`] | PDF/Office/图片预览计划 | [`office::CommandRunner`] |
//! | [`browser`] | 系统浏览器打开 + Computer Use 门控与系统级键鼠后端 | [`office::CommandRunner`] / [`browser::ComputerUseBackend`] |
//! | [`cdp`] | Chrome DevTools Protocol：DOM / Console / 截图 | [`cdp::CdpTransport`] |
//! | [`mcp_registry`] | MCP Registry 搜索 + 安装预览 | [`http::HttpTransport`] |
//! | [`server`] | 可选 Axum 本地 HTTP + WS | [`server::ServerState`] |
//! | [`channels`] | Telegram / 飞书 / 企业微信 | [`http::HttpTransport`] |
//! | [`backup`] | 加密备份 `.mab`（XChaCha20-Poly1305 + Argon2id） | 文件系统 |
//! | [`webdav`] | WebDAV 配置同步 | [`http::HttpTransport`] |
//!
//! # 设计裁决
//!
//! - **六边形而非临时方案**：`agents-db` / `agents-acp` / `agents-git` 由别的线程
//!   并行开发，本 crate 一律不依赖它们；所有跨 crate 调用都收敛到本 crate 定义的
//!   port trait，daemon 以后注入真实实现。测试用内存替身覆盖行为。
//! - **零 `unwrap` / `expect` / `unsafe`**：错误一律走 [`RuntimeError`]。
//! - **零硬编码颜色**：Canvas 只用宿主 `ColorToken` 语义名。

#![forbid(unsafe_code)]

pub mod backup;
pub mod board;
pub mod boot;
pub mod browser;
pub mod cdp;
pub mod channels;
pub mod cron;
pub mod error;
pub mod http;
pub mod mcp;
pub mod mcp_registry;
pub mod office;
pub mod pty;
pub mod server;
pub mod skills;
pub mod todos;
pub mod tokens;
pub mod webdav;

pub use error::{RuntimeError, RuntimeResult};

#[cfg(test)]
mod cross_tests;
