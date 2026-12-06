//! 本地会话历史的**扫描 / 导入**入口。
//!
//! [`crate::parsers`] 里的 26 个解析器各自知道「某个 Agent 的会话文件长什么样」，
//! 但「把整台机器上的历史一次扫出来」需要另一层调度：决定扫哪些根目录、按什么
//! 顺序处理、单个文件坏掉时怎么继续、结果怎么截断。本模块就是这层调度，且只做
//! 只读扫描 —— **不写数据库**，落库由调用方（daemon）用 `agents-db` 完成。
//!
//! # 与解析器的边界
//!
//! - 解析器负责「一个文件 → 一个 [`Transcript`]」；
//! - 本模块负责「一个 `$HOME` → 多个 [`ImportedTranscript`]」；
//! - 判重、去重、批次上限、错误汇总都在这里做，解析器保持无状态。
//!
//! # 容错与截断
//!
//! - 单个文件解析失败：计入 [`ImportScan::skipped_files`] 并写进
//!   [`ImportScan::errors`]，继续处理下一个；
//! - 解析成功但没有一条消息（空文件、只有元数据）：同样跳过，并说明原因；
//! - [`ImportOptions::max_files`]：先按文件修改时间倒序挑选，超出部分计入
//!   `skipped_files`，并在 `errors` 里写明「跳过多少个」；
//! - [`ImportOptions::max_messages`]：单条会话只保留**最近**的 N 条消息，
//!   截断动作写进 `errors`，不静默丢数据。
//!
//! 两个上限的 `0` 都表示「不限制」，与 [`crate::parsers::ParserConfig`] 里
//! 「0 视为无上限」的约定保持一致。
//!
//! # 自定义 `$HOME`
//!
//! [`ImportOptions::home`] 不一定是当前用户的 home：从备份盘、另一台机器的
//! 迁移包导入时，调用方会传一个挂载点。解析器的默认根目录是在构造时按真实
//! `$HOME` 算出来的，因此本模块用 [`TranscriptParser::raw_roots`] 拿到**未过滤**
//! 的根目录，再把「真实 home 前缀」替换成 `opts.home`。不在真实 home 下的根
//! （XDG / `%APPDATA%` 等）在指定了另一个 home 时会被丢弃，避免把本机真实数据
//! 误当成导入源。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AcpError, AcpResult};
use crate::parsers::all_parsers;
use crate::transcript::{file_mtime_ms, home_dir, TranscriptMessage};

/// 一次扫描的参数。
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// 要扫描的 home 目录（通常是当前用户 home，也可以是备份挂载点）。
    pub home: PathBuf,
    /// 只扫描某个 Agent 的解析器（`None` 表示全部 26 个）。
    pub agent: Option<String>,
    /// 单次最多处理多少个候选文件（`0` = 不限制）。
    pub max_files: usize,
    /// 单条会话最多保留多少条消息（`0` = 不限制；超出时保留最近的）。
    pub max_messages: usize,
}

impl ImportOptions {
    /// 用 home 目录构造，默认上限：200 个文件 / 每条会话 2000 条消息。
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            agent: None,
            max_files: 200,
            max_messages: 2_000,
        }
    }

    /// 只扫描指定 Agent。
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// 覆盖两个上限。
    pub fn with_limits(mut self, max_files: usize, max_messages: usize) -> Self {
        self.max_files = max_files;
        self.max_messages = max_messages;
        self
    }
}

/// 一个待导入的会话（已从源格式归一化）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedTranscript {
    /// 产出的 Agent id（与 `AgentPreset::id` 同一套命名）。
    pub agent_id: String,
    /// 源文件路径（导入时写进 `sessions.external_path`，也是去重键）。
    pub source_path: PathBuf,
    /// 标题（解析器给了就用解析器的，否则用文件名兜底）。
    pub title: String,
    /// 源文件最后修改时间 / 最后一条消息时间（epoch 毫秒）。
    pub updated_at: Option<i64>,
    /// 归一化消息（按时间升序）。
    pub messages: Vec<TranscriptMessage>,
    /// 源 Agent 自己的会话 id（能读到才有）：导入后可直接原地续接。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
}

/// 一次扫描的汇总。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportScan {
    /// 解析成功的会话，按 `updated_at` 倒序（最近活跃的在前）。
    pub transcripts: Vec<ImportedTranscript>,
    /// 被跳过的文件数：解析失败 + 空会话 + 超出 `max_files` 的部分。
    pub skipped_files: usize,
    /// 增量扫描里「mtime 与大小都没变」而直接跳过的文件数（不解析、不报错）。
    ///
    /// 老版本序列化出来的 JSON 没有这个字段，`serde(default)` 让反序列化保持兼容。
    #[serde(default)]
    pub skipped_unchanged: usize,
    /// 人话说明（每个跳过/截断动作一条），可直接显示给用户。
    pub errors: Vec<String>,
}

/// 扫描当前机器上所有可导入的本地会话历史。
///
/// 只读：不创建目录、不写数据库、不调用外部命令。返回的 `transcripts` 已经按
/// 最近活动时间倒序排好，调用方可以直接按顺序展示/落库。
pub fn scan_transcripts(opts: &ImportOptions) -> AcpResult<ImportScan> {
    scan_candidates(opts, None)
}

/// 增量扫描：`known` 里「mtime 与大小都没变」的文件直接跳过（**不解析、不读文件内容**）。
///
/// `known` 的每一项是 `(源文件路径, 最后修改时间毫秒, 文件字节数)`——调用方一般直接
/// 用上次落库的 `sessions.external_path` / `updated_at` / 文件大小构造。判定只在
/// 「两个值都相同」时跳过：大小不变但 mtime 变了（或反过来）都要重扫，宁多扫不漏扫。
///
/// 未变化的文件不占 [`ImportOptions::max_files`] 的名额，也不计入
/// [`ImportScan::skipped_files`]（它不是「跳过了一个坏文件」，而是「不用再扫」）。
pub fn scan_transcripts_incremental(
    opts: &ImportOptions,
    known: &[(PathBuf, i64, u64)],
) -> AcpResult<ImportScan> {
    let known: BTreeMap<PathBuf, (i64, u64)> = known
        .iter()
        .map(|(path, mtime, size)| (path.clone(), (*mtime, *size)))
        .collect();
    scan_candidates(opts, Some(&known))
}

/// 源文件是否仍然可用（存在、是文件、且不是空文件）。
///
/// 空文件对解析器来说等同于「没有可导入的消息」，UI 上应该显示成「源已失效」，
/// 而不是留一条永远导入不进来的记录。
pub fn transcript_alive(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.len() > 0)
        .unwrap_or(false)
}

/// `scan_transcripts` 与 `scan_transcripts_incremental` 的共同实现。
fn scan_candidates(
    opts: &ImportOptions,
    known: Option<&BTreeMap<PathBuf, (i64, u64)>>,
) -> AcpResult<ImportScan> {
    let mut parsers = all_parsers();
    if let Some(agent) = opts
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parsers.retain(|parser| parser.agent_id().eq_ignore_ascii_case(agent));
        if parsers.is_empty() {
            return Err(AcpError::Unsupported {
                feature: format!(
                    "未知的历史 Agent `{agent}`（可用：{}）",
                    available_import_agents().join(" / ")
                ),
            });
        }
    }

    let real_home = home_dir();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    for parser in &parsers {
        let roots = rebase_roots(&parser.raw_roots(), real_home.as_deref(), &opts.home);
        if roots.is_empty() {
            continue;
        }
        for path in parser.discover(&roots) {
            // 同一个文件可能被多个解析器看到（例如自定义布局重叠），只算一次。
            if seen.insert(path.clone()) {
                candidates.push(Candidate {
                    agent_id: parser.agent_id().to_string(),
                    mtime: file_mtime_ms(&path).unwrap_or(0),
                    path,
                });
            }
        }
    }

    // 增量：mtime 与大小都一样的文件直接跳过（不 parse、不占 max_files 名额）。
    let mut skipped_unchanged = 0usize;
    if let Some(known) = known {
        let mut fresh: Vec<Candidate> = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let size = std::fs::metadata(&candidate.path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            match known.get(&candidate.path) {
                Some((mtime, known_size)) if *mtime == candidate.mtime && *known_size == size => {
                    skipped_unchanged += 1;
                }
                _ => fresh.push(candidate),
            }
        }
        candidates = fresh;
    }

    // 最近修改的优先；时间相同按路径稳定排序，保证同一份磁盘每次扫描结果一致。
    candidates.sort_by(|left, right| {
        right
            .mtime
            .cmp(&left.mtime)
            .then_with(|| left.path.cmp(&right.path))
    });

    let total_candidates = candidates.len();
    let mut skipped_files = 0usize;
    let mut errors: Vec<String> = Vec::new();
    if opts.max_files > 0 && total_candidates > opts.max_files {
        let dropped = total_candidates - opts.max_files;
        skipped_files += dropped;
        candidates.truncate(opts.max_files);
        errors.push(format!(
            "候选文件 {total_candidates} 个，超过单次导入上限 {}，已跳过更早的 {dropped} 个",
            opts.max_files
        ));
    }

    let mut transcripts: Vec<ImportedTranscript> = Vec::new();
    for candidate in candidates {
        let Some(parser) = parsers
            .iter()
            .find(|parser| parser.agent_id() == candidate.agent_id)
        else {
            // 理论上不可达：候选就是从 parsers 里产出的。
            skipped_files += 1;
            errors.push(format!(
                "`{}` 找不到对应的解析器（{}），已跳过",
                candidate.path.display(),
                candidate.agent_id
            ));
            continue;
        };
        let transcript = match parser.parse_file(&candidate.path) {
            Ok(transcript) => transcript,
            Err(error) => {
                skipped_files += 1;
                errors.push(format!("`{}` 解析失败：{error}", candidate.path.display()));
                continue;
            }
        };
        if transcript.messages.is_empty() {
            skipped_files += 1;
            errors.push(format!(
                "`{}` 没有可导入的消息，已跳过",
                candidate.path.display()
            ));
            continue;
        }

        let mut messages = transcript.messages;
        if opts.max_messages > 0 && messages.len() > opts.max_messages {
            let dropped = messages.len() - opts.max_messages;
            messages.drain(..dropped);
            errors.push(format!(
                "`{}` 有 {} 条消息，超过单条会话上限 {}，已保留最近 {} 条（丢弃最早 {dropped} 条）",
                candidate.path.display(),
                messages.len() + dropped,
                opts.max_messages,
                messages.len()
            ));
        }

        let title = if transcript.title.trim().is_empty() {
            fallback_title(&candidate.path)
        } else {
            transcript.title
        };
        transcripts.push(ImportedTranscript {
            agent_id: transcript.agent_id,
            source_path: candidate.path,
            title,
            updated_at: transcript.updated_at,
            messages,
            native_session_id: transcript.native_session_id,
        });
    }

    transcripts.sort_by(|left, right| {
        right
            .updated_at
            .unwrap_or(0)
            .cmp(&left.updated_at.unwrap_or(0))
            .then_with(|| left.source_path.cmp(&right.source_path))
    });

    Ok(ImportScan {
        transcripts,
        skipped_files,
        skipped_unchanged,
        errors,
    })
}

/// 当前有本地历史解析器的全部 Agent id（UI 的筛选下拉用）。
pub fn available_import_agents() -> Vec<String> {
    all_parsers()
        .into_iter()
        .map(|parser| parser.agent_id().to_string())
        .collect()
}

/// 一个候选文件。
struct Candidate {
    agent_id: String,
    path: PathBuf,
    mtime: i64,
}

/// 把解析器的默认根目录重定位到另一个 home。
fn rebase_roots(raw: &[PathBuf], from_home: Option<&Path>, to_home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in raw {
        match from_home {
            Some(from_home) => {
                if let Ok(suffix) = root.strip_prefix(from_home) {
                    roots.push(to_home.join(suffix));
                } else if root == to_home {
                    roots.push(root.clone());
                } else if from_home == to_home {
                    // 扫描真实 home 时，XDG / APPDATA 这类外部根原样保留。
                    roots.push(root.clone());
                }
                // 指定了另一个 home：外部根不跟着走，避免把本机真实数据当导入源。
            }
            None => roots.push(root.clone()),
        }
    }
    roots
}

/// 文件名兜底标题（解析器理论上总会给标题，这里只防手写解析器漏掉）。
fn fallback_title(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "未命名会话".to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    use super::*;

    /// 临时 home：Drop 时整目录删除。
    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            static SEQUENCE: AtomicU64 = AtomicU64::new(1);
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "melody-agents-history-{label}-{}-{sequence}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }

        /// 写一个 fixture 文件，返回路径。
        fn write(&self, relative: &str, content: &str) -> Result<PathBuf, std::io::Error> {
            let path = self.path.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&path)?;
            file.write_all(content.as_bytes())?;
            Ok(path)
        }

        /// 把文件的最后修改时间设成 `seconds_ago` 秒前。
        fn set_mtime(&self, path: &Path, seconds_ago: u64) -> Result<(), std::io::Error> {
            let file = std::fs::OpenOptions::new().write(true).open(path)?;
            let when = SystemTime::now()
                .checked_sub(Duration::from_secs(seconds_ago))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            file.set_times(std::fs::FileTimes::new().set_modified(when))
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    const CLAUDE_FIXTURE: &str = concat!(
        r#"{"type":"summary","summary":"给解析器补测试","leafUuid":"leaf-1"}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":"帮我给 parser 补一个测试"},"timestamp":"2026-01-01T10:00:00.000Z","sessionId":"sess-1"}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"好，我先读一下测试文件。"}]},"timestamp":"2026-01-01T10:00:01.000Z"}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":"再补一个边界用例"},"timestamp":"2026-01-01T10:00:02.000Z"}"#,
        "\n"
    );

    const CODEX_FIXTURE: &str = concat!(
        r#"{"timestamp":"2026-01-02T10:00:00.000Z","type":"session_meta","payload":{"id":"codex-1","cwd":"/tmp/demo"}}"#,
        "\n",
        r#"{"timestamp":"2026-01-02T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"跑一下测试"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-01-02T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"全绿了。"}]}}"#,
        "\n"
    );

    const GEMINI_FIXTURE: &str = r#"{
  "sessionId": "gemini-1",
  "projectHash": "abc123",
  "messages": [
    {"id": "m1", "timestamp": "2026-01-03T10:00:01.000Z", "type": "user", "content": "解释一下 parse_reader"},
    {"id": "m2", "timestamp": "2026-01-03T10:00:02.000Z", "type": "gemini", "content": "它把 BufRead 解析成 Transcript。"}
  ]
}"#;

    /// 三个真实格式的最小样本，各自落在解析器默认布局对应的位置。
    fn seed_three_formats(home: &TempHome) -> Result<(), std::io::Error> {
        let claude = home.write(".claude/projects/demo/session.jsonl", CLAUDE_FIXTURE)?;
        let codex = home.write(".codex/sessions/2026/01/02/rollout-1.jsonl", CODEX_FIXTURE)?;
        let gemini = home.write(".gemini/tmp/proj/chats/session-1.json", GEMINI_FIXTURE)?;
        // 时间顺序：codex 最新，gemini 次之，claude 最旧（数值越小越旧）。
        home.set_mtime(&claude, 300)?;
        home.set_mtime(&gemini, 200)?;
        home.set_mtime(&codex, 100)?;
        Ok(())
    }

    fn options(home: &TempHome) -> ImportOptions {
        ImportOptions::new(home.path()).with_limits(0, 0)
    }

    #[test]
    fn available_agents_cover_every_parser() {
        let agents = available_import_agents();
        assert!(agents.len() >= 20, "解析器数量不足：{}", agents.len());
        for expected in ["claude-code", "codex", "gemini"] {
            assert!(
                agents.iter().any(|agent| agent == expected),
                "缺少 `{expected}`：{agents:?}"
            );
        }
    }

    #[test]
    fn scans_three_real_formats_and_sorts_by_updated_at() -> Result<(), Box<dyn std::error::Error>>
    {
        let home = TempHome::new("three")?;
        seed_three_formats(&home)?;

        let scan = scan_transcripts(&options(&home))?;
        assert_eq!(scan.skipped_files, 0, "errors：{:?}", scan.errors);
        assert_eq!(scan.transcripts.len(), 3);

        let agents: Vec<&str> = scan
            .transcripts
            .iter()
            .map(|transcript| transcript.agent_id.as_str())
            .collect();
        assert_eq!(agents, vec!["codex", "gemini", "claude-code"]);
        for transcript in &scan.transcripts {
            assert!(
                !transcript.messages.is_empty(),
                "`{}` 没有消息",
                transcript.agent_id
            );
            assert!(!transcript.title.trim().is_empty());
            assert!(transcript.updated_at.is_some());
            assert!(transcript.source_path.is_file());
        }
        // 三个格式各自的标题来源不同：Claude 用 summary、Codex/Gemini 用首条用户消息。
        assert_eq!(scan.transcripts[2].title, "给解析器补测试");
        assert_eq!(scan.transcripts[0].title, "跑一下测试");
        assert_eq!(scan.transcripts[1].title, "解释一下 parse_reader");
        Ok(())
    }

    #[test]
    fn agent_filter_only_runs_the_matching_parser() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("filter")?;
        seed_three_formats(&home)?;

        let scan = scan_transcripts(&options(&home).with_agent("codex"))?;
        assert_eq!(scan.transcripts.len(), 1);
        assert_eq!(scan.transcripts[0].agent_id, "codex");
        assert_eq!(scan.skipped_files, 0);
        Ok(())
    }

    #[test]
    fn unknown_agent_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("unknown")?;
        let error = scan_transcripts(&options(&home).with_agent("no-such-agent"))
            .err()
            .ok_or("未知 Agent 必须报错")?;
        assert!(error.to_string().contains("未知的历史 Agent"), "{error}");
        Ok(())
    }

    /// 文件名（跨平台断言用；完整路径在不同平台/临时目录下形态不同）。
    fn file_name(path: &std::path::Path) -> String {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    #[test]
    fn broken_and_empty_files_are_skipped_with_reasons() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("broken")?;
        seed_three_formats(&home)?;
        // Gemini 系是「整份 JSON」格式：坏文件在文件级失败，而不是逐行跳过。
        let broken = home.write(".gemini/tmp/proj/chats/broken.json", "{不是 JSON")?;
        let empty = home.write(".codex/sessions/2026/01/02/empty.jsonl", "")?;

        let scan = scan_transcripts(&options(&home))?;
        assert_eq!(scan.transcripts.len(), 3, "坏文件不能拖垮整次扫描");
        assert_eq!(scan.skipped_files, 2);
        assert_eq!(scan.errors.len(), 2);
        let joined = scan.errors.join("\n");
        // 断言用文件名而不是完整路径：Windows 的 `temp_dir()` 是 8.3 短路径
        // （`RUNNER~1`），而扫描出来的是长路径，整串比较会假失败。
        assert!(
            joined.contains(&file_name(&broken)),
            "坏文件要点名：{joined}"
        );
        assert!(
            joined.contains(&file_name(&empty)),
            "空文件要点名：{joined}"
        );
        assert!(joined.contains("解析失败"), "{joined}");
        assert!(joined.contains("没有可导入的消息"), "{joined}");
        Ok(())
    }

    #[test]
    fn max_files_keeps_the_newest_and_counts_the_rest() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("files")?;
        seed_three_formats(&home)?;

        let scan = scan_transcripts(&options(&home).with_limits(2, 0))?;
        assert_eq!(scan.transcripts.len(), 2);
        assert_eq!(scan.skipped_files, 1);
        assert!(
            scan.errors
                .iter()
                .any(|error| error.contains("超过单次导入上限 2")),
            "errors：{:?}",
            scan.errors
        );
        let agents: Vec<&str> = scan
            .transcripts
            .iter()
            .map(|transcript| transcript.agent_id.as_str())
            .collect();
        assert_eq!(agents, vec!["codex", "gemini"], "必须保留最近修改的文件");
        Ok(())
    }

    #[test]
    fn max_messages_keeps_the_most_recent_tail() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("messages")?;
        home.write(".claude/projects/demo/session.jsonl", CLAUDE_FIXTURE)?;

        let scan = scan_transcripts(&options(&home).with_limits(0, 2))?;
        assert_eq!(scan.transcripts.len(), 1);
        let transcript = &scan.transcripts[0];
        assert_eq!(transcript.messages.len(), 2);
        assert_eq!(transcript.messages[0].content, "好，我先读一下测试文件。");
        assert_eq!(transcript.messages[1].content, "再补一个边界用例");
        assert!(
            scan.errors
                .iter()
                .any(|error| error.contains("已保留最近 2 条")),
            "errors：{:?}",
            scan.errors
        );
        assert_eq!(scan.skipped_files, 0, "截断不是「跳过文件」");
        Ok(())
    }

    #[test]
    fn limits_of_zero_mean_unlimited() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("unlimited")?;
        seed_three_formats(&home)?;
        let scan = scan_transcripts(&ImportOptions {
            home: home.path().to_path_buf(),
            agent: None,
            max_files: 0,
            max_messages: 0,
        })?;
        assert_eq!(scan.transcripts.len(), 3);
        assert_eq!(scan.skipped_files, 0);
        Ok(())
    }

    /// 把一次扫描的结果变成「已落库快照」：`(path, mtime_ms, size)`。
    fn known_from(scan: &ImportScan) -> Vec<(PathBuf, i64, u64)> {
        scan.transcripts
            .iter()
            .map(|transcript| {
                let path = transcript.source_path.clone();
                let mtime = file_mtime_ms(&path).unwrap_or(0);
                let size = std::fs::metadata(&path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                (path, mtime, size)
            })
            .collect()
    }

    #[test]
    fn incremental_scan_skips_unchanged_files() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("incremental")?;
        seed_three_formats(&home)?;

        let first = scan_transcripts(&options(&home))?;
        assert_eq!(first.transcripts.len(), 3);
        assert_eq!(first.skipped_unchanged, 0);

        // 第二次：三个文件都没变 → 一个都不解析。
        let known = known_from(&first);
        let second = scan_transcripts_incremental(&options(&home), &known)?;
        assert!(
            second.transcripts.is_empty(),
            "未变化的文件不应再产出：{:?}",
            second.transcripts
        );
        assert_eq!(second.skipped_unchanged, 3);
        assert_eq!(second.skipped_files, 0, "未变化不是「跳过坏文件」");
        assert!(second.errors.is_empty());

        // 改动一个文件的 mtime（内容不变）→ 只有它重扫。
        let claude = home.path().join(".claude/projects/demo/session.jsonl");
        home.set_mtime(&claude, 50)?;
        let third = scan_transcripts_incremental(&options(&home), &known)?;
        assert_eq!(third.transcripts.len(), 1);
        assert_eq!(third.transcripts[0].source_path, claude);
        assert_eq!(third.skipped_unchanged, 2);

        // 新出现的文件不在 known 里 → 照常解析。
        home.write(".claude/projects/demo/session2.jsonl", CLAUDE_FIXTURE)?;
        let fourth = scan_transcripts_incremental(&options(&home), &known)?;
        assert_eq!(fourth.transcripts.len(), 2, "改过的 claude + 新增文件");
        assert_eq!(fourth.skipped_unchanged, 2);
        assert_eq!(fourth.skipped_files, 0);
        Ok(())
    }

    #[test]
    fn incremental_scan_keeps_max_files_budget_for_changed_files(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("incremental-budget")?;
        seed_three_formats(&home)?;
        let first = scan_transcripts(&options(&home))?;
        let known = known_from(&first);

        // 三个都算「未变化」时，max_files=1 也不会把任何一个挤掉，更不会报超限。
        let scan = scan_transcripts_incremental(&options(&home).with_limits(1, 0), &known)?;
        assert!(scan.transcripts.is_empty());
        assert_eq!(scan.skipped_unchanged, 3);
        assert!(
            scan.errors.is_empty(),
            "未变化的文件不占名额：{:?}",
            scan.errors
        );
        Ok(())
    }

    #[test]
    fn transcript_alive_checks_existence_and_size() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("alive")?;
        let path = home.write(".claude/projects/demo/session.jsonl", CLAUDE_FIXTURE)?;
        assert!(transcript_alive(&path));

        // 空文件：存在但不可导入 → 视为失效。
        std::fs::write(&path, b"")?;
        assert!(!transcript_alive(&path));

        // 删掉文件 → 失效；目录不算文件。
        std::fs::remove_file(&path)?;
        assert!(!transcript_alive(&path));
        assert!(!transcript_alive(home.path()));
        Ok(())
    }

    #[test]
    fn import_scan_json_stays_backward_compatible() -> Result<(), Box<dyn std::error::Error>> {
        // 老版本（没有 skipped_unchanged）写出的 JSON 仍要能反序列化。
        let legacy = r#"{"transcripts":[],"skipped_files":2,"errors":["坏文件"]}"#;
        let scan: ImportScan = serde_json::from_str(legacy)?;
        assert_eq!(scan.skipped_unchanged, 0);
        assert_eq!(scan.skipped_files, 2);

        // 新版本序列化会带上字段，再读回来一致。
        let text = serde_json::to_string(&scan)?;
        assert!(text.contains("\"skipped_unchanged\""), "{text}");
        let roundtrip: ImportScan = serde_json::from_str(&text)?;
        assert_eq!(roundtrip, scan);
        Ok(())
    }

    #[test]
    fn missing_home_yields_an_empty_scan() -> Result<(), Box<dyn std::error::Error>> {
        let home = TempHome::new("missing")?;
        let missing = home.path().join("does-not-exist");
        let scan = scan_transcripts(&ImportOptions::new(missing))?;
        assert!(scan.transcripts.is_empty());
        assert_eq!(scan.skipped_files, 0);
        assert!(scan.errors.is_empty());
        Ok(())
    }

    #[test]
    fn rebase_roots_swaps_home_prefix_and_drops_external_roots() {
        let raw = vec![
            PathBuf::from("/Users/me/.claude/projects"),
            PathBuf::from("/Users/me/Library/Application Support/Claude/projects"),
            PathBuf::from("/opt/xdg/claude/projects"),
        ];
        let rebased = rebase_roots(
            &raw,
            Some(Path::new("/Users/me")),
            Path::new("/backup/home"),
        );
        assert_eq!(
            rebased,
            vec![
                PathBuf::from("/backup/home/.claude/projects"),
                PathBuf::from("/backup/home/Library/Application Support/Claude/projects"),
            ],
            "外部根在指定别的 home 时必须丢弃"
        );

        // 扫描真实 home：外部根原样保留。
        let same = rebase_roots(&raw, Some(Path::new("/Users/me")), Path::new("/Users/me"));
        assert_eq!(same.len(), 3);
        assert_eq!(same[2], PathBuf::from("/opt/xdg/claude/projects"));
    }
}
