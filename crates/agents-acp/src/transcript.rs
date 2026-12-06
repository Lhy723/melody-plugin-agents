//! 跨 Agent 的统一会话历史模型。
//!
//! 20+ 个 Agent 各自把历史存在自己的格式里：Claude Code 用
//! `projects/<slug>/<uuid>.jsonl`、Codex 用 `sessions/YYYY/MM/DD/rollout-*.jsonl`、
//! Gemini 用 `tmp/<project>/chats/session-*.json`、Aider 直接写 Markdown……
//! 这一层把它们**归一化成同一种消息模型**，让数据库、全文检索、只读回放和
//! 跨 Agent 交接只需要处理一种形状。
//!
//! # 设计约束
//!
//! - **只读**：永不回写外部 Agent 目录（docs/07 §3.3 的边界）；
//! - **流式**：JSONL 逐行读，不把整文件读进内存；单行坏数据只计数不失败；
//! - **可定位**：`source_path` 原样保留，UI 的「源已失效」与增量重扫都靠它；
//! - **时间可排序**：`created_at` 统一成 **epoch 毫秒**（`Option<i64>`），
//!   因为各家格式里既有秒/毫秒数字，也有 RFC3339 字符串，甚至本地时间。

use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AcpError, AcpResult};

/// 消息角色。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    /// 用户。
    User,
    /// 助手（缺省值）。
    #[default]
    Assistant,
    /// 系统提示。
    System,
    /// 工具结果（独立成条时使用；多数格式会并进上一条助手消息）。
    Tool,
}

impl TranscriptRole {
    /// 线上值（与 `sessions.messages.role` 对齐）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Tool => "tool",
        }
    }

    /// 从各家格式的 role/type 文本归一化。
    ///
    /// 兼容 `human` / `model` / `gemini` 这些别名：Gemini 用 `model`，Claude Code
    /// 的 transcript 里有 `human`，Codex 早期版本写过 `assistant` 与 `user`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "user" | "human" | "prompt" => Some(Self::User),
            "assistant" | "ai" | "model" | "gemini" | "bot" | "agent" => Some(Self::Assistant),
            "system" | "developer" => Some(Self::System),
            "tool" | "function" | "tool_result" => Some(Self::Tool),
            _ => None,
        }
    }
}

impl std::fmt::Display for TranscriptRole {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.as_str())
    }
}

/// 会话里出现过的工具调用（归一化后的最小信息）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptToolCall {
    /// 各家格式自己的调用 id（用于把 `tool_result` 配回 `tool_use`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// 工具名。
    pub name: String,
    /// 输入参数（原始 JSON）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    /// 输出（原始 JSON 或纯文本包装）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    /// 状态（各家的 `pending` / `completed` / `failed` 原样保留）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl TranscriptToolCall {
    /// 简短一行（交接摘要用）：`Bash：ls -la`。
    pub fn summary(&self) -> String {
        let detail = self
            .input
            .as_ref()
            .map(compact_json)
            .filter(|text| !text.is_empty())
            .unwrap_or_default();
        if detail.is_empty() {
            self.name.clone()
        } else {
            format!("{}：{}", self.name, truncate_chars(&detail, 120))
        }
    }

    /// 是否已经结束（没有状态视为结束，避免把历史工具全算成待办）。
    pub fn is_open(&self) -> bool {
        match self.status.as_deref() {
            None => false,
            Some(status) => matches!(
                status.trim().to_ascii_lowercase().as_str(),
                "pending" | "in_progress" | "running" | "started"
            ),
        }
    }
}

/// 一条归一化消息。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptMessage {
    /// 角色。
    pub role: TranscriptRole,
    /// 正文（Markdown）。
    #[serde(default)]
    pub content: String,
    /// 思考过程。
    #[serde(default)]
    pub thinking: String,
    /// 工具调用。
    #[serde(default)]
    pub tool_calls: Vec<TranscriptToolCall>,
    /// 创建时间（epoch 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

impl TranscriptMessage {
    /// 构造一条纯文本消息。
    pub fn text(role: TranscriptRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            ..Self::default()
        }
    }

    /// 是否没有任何可见内容（正文/思考/工具都空）。
    pub fn is_empty(&self) -> bool {
        self.content.trim().is_empty()
            && self.thinking.trim().is_empty()
            && self.tool_calls.is_empty()
    }

    /// 首行正文（标题/摘要用）。
    pub fn first_line(&self) -> String {
        self.content
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_string()
    }
}

/// 一个 Agent 的一个会话文件解析结果。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    /// 产出的 Agent id（与 `AgentPreset::id` 同一套命名）。
    pub agent_id: String,
    /// 标题（显式标题优先，否则取第一条用户消息的首行）。
    pub title: String,
    /// 消息列表（按时间升序；无时间戳时保持文件顺序）。
    pub messages: Vec<TranscriptMessage>,
    /// 源文件路径。
    pub source_path: PathBuf,
    /// 源文件最后修改时间（epoch 毫秒）。
    pub updated_at: Option<i64>,
    /// 解析时跳过/损坏的行数（UI 上显示「跳过 N 行」）。
    #[serde(default)]
    pub skipped_lines: usize,
    /// 源 Agent 自己的会话 id（能从文件里读到时才有）。
    ///
    /// 这是「原地续接」的唯一凭据：导入时写进 `sessions.acp_session_id`，之后
    /// 发送消息会先尝试 `session/load` 把它接上，接不上再退回历史种子。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
}

impl Transcript {
    /// 新建一个空 transcript。
    pub fn new(agent_id: impl Into<String>, source_path: impl Into<PathBuf>) -> Self {
        Self {
            agent_id: agent_id.into(),
            title: String::new(),
            messages: Vec::new(),
            source_path: source_path.into(),
            updated_at: None,
            skipped_lines: 0,
            native_session_id: None,
        }
    }

    /// 从数据库消息构造一份 transcript（daemon 做跨 Agent 交接的输入）。
    ///
    /// `messages` 每项是 `(role, content, created_at)`：
    /// - `role` 接受 `user` / `assistant` / `system` / `tool` 及其别名
    ///   （见 [`TranscriptRole::parse`]），无法识别时按 `assistant` 处理；
    /// - `created_at` 是 epoch 毫秒，缺时间戳的消息排在最后；
    /// - 输入顺序原样保留（同一毫秒的 tie-break 靠下标），随后走
    ///   [`Self::finish`] 统一排序、补标题与 `updated_at`。
    ///
    /// `source_path` 留空：这段历史不来自任何外部会话文件，交接包的附件收集
    /// 会因此跳过「源会话记录」（不会凭空造一个不存在的路径）。
    pub fn from_messages<I, R, C>(
        agent_id: impl Into<String>,
        title: impl Into<String>,
        messages: I,
    ) -> Self
    where
        I: IntoIterator<Item = (R, C, Option<i64>)>,
        R: AsRef<str>,
        C: Into<String>,
    {
        let mut transcript = Self::new(agent_id, PathBuf::new());
        transcript.title = title.into();
        transcript.messages = messages
            .into_iter()
            .map(|(role, content, created_at)| TranscriptMessage {
                role: TranscriptRole::parse(role.as_ref()).unwrap_or_default(),
                content: content.into(),
                created_at,
                ..TranscriptMessage::default()
            })
            .collect();
        transcript.finish();
        transcript
    }

    /// 是否没有任何消息。
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// 消息条数。
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// 最后一条消息之后补上标题与时间，并做一次稳定排序。
    ///
    /// 排序规则：有时间的排在前、按时间升序；时间相同或缺失时保持文件顺序
    /// （用原来的下标做 tie-break，保证同一份文件每次解析结果一致）。
    pub fn finish(&mut self) {
        let mut indexed: Vec<(usize, TranscriptMessage)> =
            self.messages.drain(..).enumerate().collect();
        indexed.sort_by(|(left_index, left), (right_index, right)| {
            match (left.created_at, right.created_at) {
                (Some(left_time), Some(right_time)) => {
                    left_time.cmp(&right_time).then(left_index.cmp(right_index))
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => left_index.cmp(right_index),
            }
        });
        self.messages = indexed.into_iter().map(|(_, message)| message).collect();
        if self.title.trim().is_empty() {
            self.title = self
                .messages
                .iter()
                .find(|message| message.role == TranscriptRole::User)
                .or_else(|| {
                    self.messages
                        .iter()
                        .find(|message| !message.content.trim().is_empty())
                })
                .map(TranscriptMessage::first_line)
                .map(|line| truncate_chars(&line, 80))
                .unwrap_or_else(|| {
                    self.source_path
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "未命名会话".to_string())
                });
        }
        if self.updated_at.is_none() {
            self.updated_at = self
                .messages
                .iter()
                .filter_map(|message| message.created_at)
                .max();
        }
    }

    /// 最近一条消息的时间（增量重扫/排序用）。
    pub fn last_message_at(&self) -> Option<i64> {
        self.messages
            .iter()
            .filter_map(|message| message.created_at)
            .max()
    }
}

/// 会话历史解析器：每个 Agent 一个实现。
///
/// 对象安全（`Box<dyn TranscriptParser>`），这样注册表可以混装不同实现，
/// daemon 侧按 `agent_id` 分派，不需要一个巨大的 `match`。
pub trait TranscriptParser: Send + Sync {
    /// Agent id（与 `AgentPreset::id` 一致）。
    fn agent_id(&self) -> &'static str;

    /// 展示名。
    fn display_name(&self) -> &'static str;

    /// 默认扫描根目录（按 `$HOME` / XDG 展开；不存在时返回空）。
    fn roots(&self) -> Vec<PathBuf>;

    /// 未做「存在性过滤」的默认根目录。
    ///
    /// [`Self::roots`] 会把不存在的目录提前过滤掉（生产扫描少做无用的 `stat`），
    /// 但「从另一个 `$HOME` 导入历史」需要原始根目录列表再整体换前缀 —— 过滤后的
    /// 列表在目标目录不存在时会变成空集，没法重定位。默认实现退回 [`Self::roots`]。
    fn raw_roots(&self) -> Vec<PathBuf> {
        self.roots()
    }

    /// 该 Agent 会话文件的扩展名（含点，小写）。
    fn extensions(&self) -> Vec<&'static str>;

    /// 扫描深度上限（相对每个根目录）。
    fn max_depth(&self) -> usize {
        6
    }

    /// 从任意 `BufRead` 解析（单测用 in-memory reader，生产用 `BufReader<File>`）。
    fn parse_reader(&self, reader: &mut dyn BufRead, source: &Path) -> AcpResult<Transcript>;

    /// 从一个文件解析。
    fn parse_file(&self, path: &Path) -> AcpResult<Transcript> {
        let file = std::fs::File::open(path).map_err(|error| AcpError::Transcript {
            source_path: path.to_path_buf(),
            detail: format!("无法打开文件：{error}"),
        })?;
        let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
        let mut transcript = self.parse_reader(&mut reader, path)?;
        transcript.updated_at = file_mtime_ms(path).or(transcript.updated_at);
        transcript.finish();
        Ok(transcript)
    }

    /// 在给定根目录下发现候选文件（默认实现：按扩展名 + 深度上限）。
    fn discover(&self, roots: &[PathBuf]) -> Vec<PathBuf> {
        let extensions = self.extensions();
        scan_files(roots, &extensions, self.max_depth())
    }

    /// 用默认根目录发现文件。
    fn discover_default(&self) -> Vec<PathBuf> {
        self.discover(&self.roots())
    }
}

/// 递归扫描目录，按扩展名筛选。
///
/// - 不跟随符号链接（避免 `~/Library` 那种自我引用的目录把扫描卡死）；
/// - 跳过 `.git` / `node_modules` / `target` 这类明显不是会话历史的目录；
/// - 文件数上限 20 000，超过就截断（UI 会显示「已截断」）。
pub fn scan_files(roots: &[PathBuf], extensions: &[&str], max_depth: usize) -> Vec<PathBuf> {
    const MAX_FILES: usize = 20_000;
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = roots
        .iter()
        .filter(|root| root.is_dir())
        .map(|root| (root.clone(), 0))
        .collect();

    while let Some((directory, depth)) = stack.pop() {
        if depth > max_depth {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if matches!(
                    name.as_ref(),
                    ".git" | "node_modules" | "target" | ".cache" | "dist"
                ) {
                    continue;
                }
                stack.push((path, depth + 1));
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let matches_extension = extensions.iter().any(|extension| {
                path.extension()
                    .and_then(|value| value.to_str())
                    .map(|value| value.eq_ignore_ascii_case(extension.trim_start_matches('.')))
                    .unwrap_or(false)
            });
            if matches_extension {
                found.push(path);
                if found.len() >= MAX_FILES {
                    return found;
                }
            }
        }
    }
    found.sort();
    found
}

/// 文件的最后修改时间（epoch 毫秒）。
pub fn file_mtime_ms(path: &Path) -> Option<i64> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_millis()).ok()
}

/// 按字符（不是字节）截断，避免把中文截成半个。
pub fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push('…');
    truncated
}

/// 把 JSON 压成一行（工具摘要用）。
pub fn compact_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// `$HOME`（unix）或 `$USERPROFILE`（Windows）。
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// XDG 数据目录：`$XDG_DATA_HOME` 或 `~/.local/share`。
pub fn xdg_data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| home_dir().map(|home| home.join(".local").join("share")))
}

/// 一组「候选根目录」：同时给多个平台的路径，扫描时哪個存在用哪个。
///
/// macOS 上很多 CLI 会把数据放在 `~/Library/Application Support/<app>`，
/// 而 Linux 用 XDG；这里一次列全，`scan_files` 会自动跳过不存在的目录。
pub fn app_roots(name: &str, mac_subdir: &str, linux_subdir: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(format!(".{name}")));
        roots.push(
            home.join("Library")
                .join("Application Support")
                .join(mac_subdir),
        );
    }
    if let Some(data) = xdg_data_dir() {
        roots.push(data.join(linux_subdir));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(app_data).join(mac_subdir));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::{handoff, HandoffMode, HandoffOptions};

    #[test]
    fn from_messages_roundtrips_roles_contents_and_timestamps(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::from_messages(
            "claude-code",
            "修登录",
            vec![
                // 故意乱序：from_messages 走 finish，应按时间排好。
                ("assistant", "我先看日志", Some(2_000i64)),
                ("user", "点提交没反应", Some(1_000i64)),
                ("system", "系统提示", Some(3_000i64)),
                ("tool", "工具输出", Some(4_000i64)),
            ],
        );

        assert_eq!(transcript.agent_id, "claude-code");
        assert_eq!(transcript.title, "修登录");
        assert!(transcript.source_path.as_os_str().is_empty());
        assert_eq!(transcript.updated_at, Some(4_000));
        assert_eq!(
            transcript
                .messages
                .iter()
                .map(|message| (message.role, message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (TranscriptRole::User, "点提交没反应"),
                (TranscriptRole::Assistant, "我先看日志"),
                (TranscriptRole::System, "系统提示"),
                (TranscriptRole::Tool, "工具输出"),
            ]
        );
        Ok(())
    }

    #[test]
    fn from_messages_derives_title_and_tolerates_unknown_roles(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::from_messages(
            "codex",
            "",
            vec![
                ("user", "第一行\n第二行", Some(1_000i64)),
                ("not-a-role", "未知角色", None),
            ],
        );
        assert_eq!(transcript.messages[0].role, TranscriptRole::User);
        // 未知角色按 assistant 处理；无时间戳的排在最后。
        assert_eq!(transcript.messages[1].role, TranscriptRole::Assistant);
        assert_eq!(transcript.messages[1].content, "未知角色");
        // 标题取第一条用户消息的首行。
        assert_eq!(transcript.title, "第一行");
        Ok(())
    }

    #[test]
    fn from_messages_with_no_rows_stays_empty() -> Result<(), Box<dyn std::error::Error>> {
        let transcript =
            Transcript::from_messages("gemini", "", Vec::<(String, String, Option<i64>)>::new());
        assert!(transcript.is_empty());
        assert_eq!(transcript.title, "未命名会话");
        assert_eq!(transcript.updated_at, None);
        Ok(())
    }

    #[test]
    fn from_messages_feeds_the_handoff_renderer() -> Result<(), Box<dyn std::error::Error>> {
        let transcript = Transcript::from_messages(
            "claude-code",
            "修登录",
            vec![
                ("user", "点提交没反应", Some(1_000i64)),
                ("assistant", "我改好了", Some(2_000i64)),
            ],
        );
        let bundle = handoff(
            &transcript,
            "codex",
            HandoffMode::Continue,
            &HandoffOptions::default(),
        );
        assert_eq!(bundle.source_agent, "claude-code");
        assert_eq!(bundle.retained_messages, 2);
        assert!(bundle.prompt_md.contains("点提交没反应"));
        assert!(bundle.prompt_md.contains("我改好了"));
        // 没有真实源文件时不能挂一个不存在的附件。
        assert!(bundle.attachments.is_empty());
        Ok(())
    }
}
