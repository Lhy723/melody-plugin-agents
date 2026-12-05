//! 通用 JSONL 形态族的解析器（一行一条消息）。
//!
//! 这一族的共同特征：每个会话一个 `.jsonl`，每行是 `{role, content, …}`，工具
//! 调用混在 `content` 块或顶层 `tool_calls` 里。各家只在**所在目录**与**时间字段
//! 名**上有差别（`created` / `ts` / `timestamp` / `time`），通用抽取器全部兼容。
//!
//! 覆盖：GitHub Copilot CLI、Factory Droid、TRAE CLI、ZCode、MiniMax Code、
//! Hermes、Pi、Kimi Code、OpenClaw、Command Code。
//!
//! 这些 Agent 的历史目录跟随 XDG / macOS Application Support / `~/.<app>` 三套
//! 约定，[`sessions_roots`] 一次列全，扫描时自动跳过不存在的路径。

use std::path::PathBuf;

use super::{define_parser, Flavor, ParserConfig};
use crate::transcript::{home_dir, xdg_data_dir};

/// 构造 `<app>/sessions` 形式的候选根目录。
pub(crate) fn sessions_roots(app: &str, mac_name: &str, linux_name: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join(linux_name).join("sessions"));
    }
    if let Some(home) = home_dir() {
        roots.push(home.join(format!(".{app}")).join("sessions"));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join(mac_name)
                .join("sessions"),
        );
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        roots.push(PathBuf::from(config).join(app).join("sessions"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join(mac_name).join("sessions"));
    }
    roots
}

define_parser!(
    CopilotParser,
    ParserConfig::new(
        "copilot",
        "Copilot CLI",
        sessions_roots("copilot", "GitHub Copilot", "copilot"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    DroidParser,
    ParserConfig::new(
        "droid",
        "Droid",
        sessions_roots("factory", "Factory", "factory"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    TraeParser,
    ParserConfig::new(
        "trae",
        "TRAE CLI",
        sessions_roots("trae", "Trae", "trae"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    ZcodeParser,
    ParserConfig::new(
        "zcode",
        "ZCode",
        sessions_roots("zcode", "ZCode", "zcode"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    MinimaxParser,
    ParserConfig::new(
        "minimax",
        "MiniMax Code",
        sessions_roots("minimax", "MiniMax", "minimax"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    HermesParser,
    ParserConfig::new(
        "hermes",
        "Hermes",
        sessions_roots("hermes", "Hermes", "hermes"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    PiParser,
    ParserConfig::new(
        "pi",
        "Pi",
        sessions_roots("pi", "Pi", "pi"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    KimiParser,
    ParserConfig::new(
        "kimi",
        "Kimi Code",
        sessions_roots("kimi", "Kimi", "kimi"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    OpenClawParser,
    ParserConfig::new(
        "openclaw",
        "OpenClaw",
        sessions_roots("openclaw", "OpenClaw", "openclaw"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);

define_parser!(
    CommandCodeParser,
    ParserConfig::new(
        "command-code",
        "Command Code",
        sessions_roots("command-code", "Command Code", "command-code"),
        vec![".jsonl"],
        Flavor::JsonlChat,
    )
);
