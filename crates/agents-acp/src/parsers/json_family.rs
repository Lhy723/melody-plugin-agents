//! 通用 JSON 信封形态族的解析器（一个会话一个 `.json`）。
//!
//! 这一族的共同特征：顶层是对象，消息藏在 `messages` / `history` /
//! `conversation` / `requests` / `turns` / `items` 之一；也可能顶层直接是消息
//! 数组。个别实现（VS Code 系）用 `requests: [{message:{text}, response:[…]}]`
//! 的问答对形状，通用信封逻辑同样能吃下。
//!
//! 覆盖：Kiro CLI、Qoder、Grok CLI、Crush、Amp、Google Antigravity。
//!
//! 这些目录名按各项目公开的「数据目录约定」填写；找不到就返回空列表，
//! `discover` 不会报错（用户也可以把自定义目录塞进 `single_files`）。

use std::path::PathBuf;

use super::jsonl_family::sessions_roots;
use super::{define_parser, Flavor, ParserConfig};
use crate::transcript::{home_dir, xdg_data_dir};

/// Crush 的根目录：`<data>/crush/projects/<hash>/sessions/*.json`。
pub(crate) fn crush_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join("crush").join("projects"));
    }
    if let Some(home) = home_dir() {
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("crush")
                .join("projects"),
        );
        roots.push(home.join(".crush").join("projects"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join("crush").join("projects"));
    }
    roots
}

/// Amp 的根目录：`<data>/amp/threads/*.json`。
pub(crate) fn amp_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join("amp").join("threads"));
    }
    if let Some(home) = home_dir() {
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join("amp")
                .join("threads"),
        );
        roots.push(home.join(".amp").join("threads"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join("amp").join("threads"));
    }
    roots
}

/// Kiro 的根目录（CLI 与 IDE 两套约定）。
pub(crate) fn kiro_roots() -> Vec<PathBuf> {
    let mut roots = sessions_roots("kiro", "Kiro", "kiro");
    if let Some(home) = home_dir() {
        roots.push(home.join(".kiro").join("sessions"));
        roots.push(
            home.join(".local")
                .join("share")
                .join("kiro-cli")
                .join("sessions"),
        );
    }
    roots
}

define_parser!(
    KiroParser,
    ParserConfig::new(
        "kiro",
        "Kiro CLI",
        kiro_roots(),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);

define_parser!(
    QoderParser,
    ParserConfig::new(
        "qoder",
        "Qoder",
        sessions_roots("qoder", "Qoder", "qoder"),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);

define_parser!(
    GrokParser,
    ParserConfig::new(
        "grok",
        "Grok CLI",
        sessions_roots("grok", "Grok", "grok"),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);

define_parser!(
    CrushParser,
    ParserConfig::new(
        "crush",
        "Crush",
        crush_roots(),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);

define_parser!(
    AmpParser,
    ParserConfig::new(
        "amp",
        "Amp",
        amp_roots(),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);

define_parser!(
    AntigravityParser,
    ParserConfig::new(
        "antigravity",
        "Google Antigravity",
        sessions_roots("antigravity", "Antigravity", "antigravity"),
        vec![".json"],
        Flavor::JsonEnvelope,
    )
);
