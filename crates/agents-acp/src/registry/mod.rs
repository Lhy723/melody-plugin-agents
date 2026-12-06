//! 内置 Agent 预设注册表与自定义 ACP Agent。
//!
//! 目标不是「列一堆名字」，而是让 UI 能直接拿来做三件事：
//! 1. **启动**：`AgentPreset::launch_command()` 给出可执行的程序 + 参数；
//! 2. **检测**：`AgentPreset::resolved_program()` 在本机 PATH 上找命令，
//!    找不到就是「未安装」，找到了再跑 `--version` 就是「版本不符/正常」；
//! 3. **说明**：`website` / `docs_url` / `distribution.summary()` 给设置页做
//!    「怎么装」的可复制提示。
//!
//! 预设里的命令是**默认值**，不是硬编码：用户可以改命令、参数、环境变量
//! （`CustomAgentSpec`），也可以在预设之上覆写（`register_custom` 同 id 覆盖，
//! 用于「我把 claude 装在了自定义路径」这种场景）。
//!
//! # 与 docs/01 的关系
//!
//! docs/01 列出 19 个内置 Agent，本文在其上补到 26 个（补足 `roo` 之外的
//! `openhands` 等真实 ACP 入口），保证 ≥20 且 id 唯一、命令互不相同。docs/01
//! 没写启动命令，所以每个预设都按各项目公开的 ACP 入口填默认值，并在
//! `docs_url` 指向官方仓库 —— 命令对不上时用户能一眼查证并就地改。

mod distribution;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use distribution::{Distribution, DistributionKind};

use crate::error::{AcpError, AcpResult};
use crate::process::LaunchCommand;

/// 一条可执行的「获取/安装」命令（程序 + 参数）。
///
/// 只做结构化表达，不拼 shell：真正执行请直接用 `program` / `args` 调
/// [`std::process::Command`]，避免包名里的引号、空格被二次解释。
/// [`Self::display`] 只用于界面展示与复制。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallCommand {
    /// 程序名（`npx` / `uvx` / 可执行文件名）。
    pub program: String,
    /// 参数。
    pub args: Vec<String>,
}

impl InstallCommand {
    /// 构造一条命令。
    pub fn new(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// 一行展示（空格分隔，不做 shell 转义）。
    pub fn display(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.clone());
        parts.extend(self.args.iter().cloned());
        parts.join(" ")
    }
}

/// 一个内置（或内置被覆写后）的 Agent 预设。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPreset {
    /// 稳定 id（数据库 `sessions.agent_id` 存的就是它）。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 一句话描述。
    pub description: String,
    /// 启动命令（空串表示「由 distribution 推导」）。
    #[serde(default)]
    pub command: String,
    /// 启动参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 额外环境变量。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 分发方式。
    pub distribution: Distribution,
    /// 官网。
    #[serde(default)]
    pub website: String,
    /// 文档/仓库地址。
    #[serde(default)]
    pub docs_url: String,
}

impl AgentPreset {
    /// 启动命令：显式 `command` 优先，否则按 distribution 推导（npx/uvx）。
    pub fn launch_command(&self) -> LaunchCommand {
        let mut command = if self.command.trim().is_empty() {
            self.distribution.launch_command()
        } else {
            LaunchCommand::new(self.command.clone(), self.args.clone())
        };
        for (key, value) in &self.env {
            command.env.insert(key.clone(), value.clone());
        }
        // 显式 command 时 distribution 的 args 不再叠加：两者同时存在时，
        // `command` + `args` 就是完整命令行，叠加会重复参数。
        command
    }

    /// 用于「是否已安装」检测的程序名：显式 command 优先，否则是分发包名。
    pub fn program_name(&self) -> &str {
        if self.command.trim().is_empty() {
            self.distribution.package.as_str()
        } else {
            self.command.as_str()
        }
    }

    /// 在本机 PATH 上解析程序路径。命令里带路径分隔符时直接看文件是否存在。
    pub fn resolved_program(&self) -> Option<PathBuf> {
        resolve_program(self.program_name())
    }

    /// 是否已安装（能在 PATH 上找到启动程序）。
    ///
    /// 注意：`npx` / `uvx` 只说明「启动器在」，不代表包已经下载过。真正的
    /// 「版本不符」判定要靠 `--version` 探测或 `initialize` 握手，见 docs/07 §3.1。
    pub fn is_installed(&self) -> bool {
        self.resolved_program().is_some()
    }

    /// 跑一次 `--version` 探测版本：取输出的首个非空行，失败返回 `None`。
    ///
    /// - 程序不在 PATH 上 → 直接 `None`（不白起一个进程）；
    /// - 超过 `timeout` 仍在跑 → 杀进程并 `None`，不会拖住 UI；
    /// - 退出码非 0 → `None`（打印了什么都不算探测成功）；
    /// - 优先读 stdout，stdout 为空时退回 stderr（部分 CLI 把版本写到 stderr）。
    ///
    /// 注意：`npx` / `uvx` 预设探测到的是**启动器**的版本（`npx --version`），
    /// 不是包的版本；包的真实版本要等 `initialize` 握手，见 docs/07 §3.1。
    pub fn detect_version(&self, timeout: Duration) -> Option<String> {
        let program = self.resolved_program()?;
        let mut command = std::process::Command::new(program);
        command
            .args(self.version_probe_args())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (key, value) in &self.env {
            command.env(key, value);
        }
        let mut child = command.spawn().ok()?;
        let deadline = std::time::Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    // 20ms 足够细，又不会让探测线程空转。
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        if !status.success() {
            return None;
        }
        let output = child.wait_with_output().ok()?;
        first_non_empty_line(&output.stdout).or_else(|| first_non_empty_line(&output.stderr))
    }

    /// 按分发方式给出「怎么获取这个 Agent」的可执行命令。
    ///
    /// - `npx`：`npx -y <package>[@version] <distribution args…>`（首次运行会下载）；
    /// - `uvx`：`uvx <package>[@version] <distribution args…>`；
    /// - `binary`：直接返回程序名与分发参数 —— 原生二进制没有通用安装器，
    ///   界面应配合 [`Self::website`] / [`Self::docs_url`] 提示用户自行下载安装。
    ///
    /// 包名为空（未知/不支持的分发）时返回 `None`：宁可让 UI 显示「无法安装」，
    /// 也不拼一条注定失败的命令。
    pub fn install_command(&self) -> Option<InstallCommand> {
        let distribution = &self.distribution;
        let package = distribution.package.trim();
        if package.is_empty() {
            return None;
        }
        let pinned = match &distribution.version {
            Some(version) => format!("{package}@{version}"),
            None => package.to_string(),
        };
        let command = match distribution.kind {
            DistributionKind::Npx => {
                let mut args = vec!["-y".to_string(), pinned];
                args.extend(distribution.args.iter().cloned());
                InstallCommand::new("npx", args)
            }
            DistributionKind::Uvx => {
                let mut args = vec![pinned];
                args.extend(distribution.args.iter().cloned());
                InstallCommand::new("uvx", args)
            }
            DistributionKind::Binary => {
                InstallCommand::new(package, distribution.args.iter().cloned())
            }
        };
        Some(command)
    }

    /// 面向界面的能力/依赖摘要（中文，逐条去重）。
    ///
    /// 只从**已声明的元数据**推导：分发方式（npx/uvx/binary）、包名、版本锁定、
    /// 环境变量键名。不猜 MCP、多模态、模型列表这类预设里没有声明的能力。
    pub fn capabilities_summary(&self) -> Vec<String> {
        let mut summary = vec!["stdio ACP（子进程 JSON-RPC）".to_string()];
        match self.distribution.kind {
            DistributionKind::Npx => {
                push_unique(&mut summary, "需要 Node.js（npx 启动）".to_string());
                push_unique(
                    &mut summary,
                    format!(
                        "首次运行需要联网下载 npm 包 `{}`",
                        self.distribution.package
                    ),
                );
            }
            DistributionKind::Uvx => {
                push_unique(&mut summary, "需要 Python（uvx 启动）".to_string());
                push_unique(
                    &mut summary,
                    format!(
                        "首次运行需要联网下载 Python 包 `{}`",
                        self.distribution.package
                    ),
                );
            }
            DistributionKind::Binary => {
                push_unique(
                    &mut summary,
                    format!("直接执行本地二进制 `{}`", self.program_name()),
                );
            }
        }
        if let Some(version) = &self.distribution.version {
            push_unique(&mut summary, format!("锁定版本 {version}"));
        }
        if !self.env.is_empty() {
            let mut keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
            keys.sort_unstable();
            // 只列键名，绝不把值（可能是 token）带进摘要。
            push_unique(&mut summary, format!("需要环境变量：{}", keys.join("、")));
        }
        summary
    }

    /// 探测版本用的参数（几乎所有 CLI 都支持 `--version`）。
    pub fn version_probe_args(&self) -> Vec<String> {
        vec!["--version".to_string()]
    }

    /// 一行展示「怎么装」。
    pub fn install_hint(&self) -> String {
        self.distribution.summary()
    }
}

/// 自定义 ACP Agent 的输入（来自 `custom_agents` 表或设置页表单）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CustomAgentSpec {
    /// 稳定 id。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 描述。
    #[serde(default)]
    pub description: String,
    /// 启动命令。
    #[serde(default)]
    pub command: String,
    /// 启动参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 环境变量。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 分发描述（可选；没有就按 binary 处理）。
    #[serde(default)]
    pub distribution: Option<Distribution>,
    /// 官网。
    #[serde(default)]
    pub website: String,
    /// 文档地址。
    #[serde(default)]
    pub docs_url: String,
}

impl CustomAgentSpec {
    /// 从设置页/数据库的 JSON 解析。未知字段忽略。
    pub fn from_json(value: &Value) -> AcpResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| AcpError::registry("自定义 Agent 必须是 JSON 对象"))?;
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let args = object
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let env = object
            .get("env")
            .and_then(Value::as_object)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|text| (key.clone(), text.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let distribution = object
            .get("distribution")
            .filter(|value| !value.is_null())
            .map(Distribution::from_json)
            .transpose()?;
        Ok(Self {
            id: text("id"),
            name: text("name"),
            description: text("description"),
            command: text("command"),
            args,
            env,
            distribution,
            website: text("website"),
            docs_url: text("docs_url"),
        })
    }

    /// 校验并转成预设。
    ///
    /// 规则：id 只允许 `a-z0-9` 与 `._-`（它要进数据库主键与 URL query）；
    /// 名称非空；`command` 与 `distribution` 至少有一个 —— 否则这个 Agent 根本
    /// 起不来，保存它只会让用户在新建会话时报一个看不懂的错。
    pub fn into_preset(self) -> AcpResult<AgentPreset> {
        validate_agent_id(&self.id)?;
        if self.name.trim().is_empty() {
            return Err(AcpError::registry("自定义 Agent 的 `name` 不能为空"));
        }
        let command = self.command.trim().to_string();
        let distribution = match (self.distribution, command.is_empty()) {
            (Some(distribution), _) => distribution,
            (None, false) => Distribution::binary(command.clone()).with_args(self.args.clone()),
            (None, true) => {
                return Err(AcpError::registry(
                    "自定义 Agent 必须提供 `command` 或 `distribution`",
                ))
            }
        };
        Ok(AgentPreset {
            id: self.id,
            name: self.name,
            description: self.description,
            command,
            args: self.args,
            env: self.env,
            distribution,
            website: self.website,
            docs_url: self.docs_url,
        })
    }
}

/// 校验 Agent id（小写字母/数字开头，允许 `._-`，长度 ≤ 64）。
pub fn validate_agent_id(id: &str) -> AcpResult<()> {
    if id.is_empty() {
        return Err(AcpError::registry("Agent id 不能为空"));
    }
    if id.len() > 64 {
        return Err(AcpError::registry(format!("Agent id 超过 64 字节：`{id}`")));
    }
    let mut characters = id.chars();
    let Some(first) = characters.next() else {
        return Err(AcpError::registry("Agent id 不能为空"));
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(AcpError::registry(format!(
            "Agent id 必须以小写字母或数字开头：`{id}`"
        )));
    }
    if !id.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || "._-".contains(character)
    }) {
        return Err(AcpError::registry(format!(
            "Agent id 只允许小写字母、数字与 `._-`：`{id}`"
        )));
    }
    Ok(())
}

/// Agent 预设注册表。
#[derive(Clone, Debug, Default)]
pub struct AgentRegistry {
    presets: Vec<AgentPreset>,
    index: HashMap<String, usize>,
}

impl AgentRegistry {
    /// 内置 26 个预设。
    pub fn builtin() -> Self {
        let mut registry = Self::default();
        for preset in builtin_presets() {
            // 内置清单在测试里保证 id 唯一；这里仍用防御式写法，避免未来
            // 手工加条目时 panic（红线：零 unwrap/expect）。
            if !registry.index.contains_key(&preset.id) {
                registry
                    .index
                    .insert(preset.id.clone(), registry.presets.len());
                registry.presets.push(preset);
            }
        }
        registry
    }

    /// 注册/覆写一个自定义 Agent。
    pub fn register_custom(&mut self, spec: CustomAgentSpec) -> AcpResult<&AgentPreset> {
        let preset = spec.into_preset()?;
        let id = preset.id.clone();
        match self.index.get(&id).copied() {
            Some(position) => {
                self.presets[position] = preset;
            }
            None => {
                self.index.insert(id.clone(), self.presets.len());
                self.presets.push(preset);
            }
        }
        self.resolve(&id)
            .ok_or_else(|| AcpError::registry(format!("注册后仍找不到 Agent `{id}`")))
    }

    /// 按 id 查（大小写不敏感：UI 里手输 id 时不该被大小写卡住）。
    pub fn resolve(&self, id: &str) -> Option<&AgentPreset> {
        let trimmed = id.trim();
        if let Some(position) = self.index.get(trimmed) {
            return self.presets.get(*position);
        }
        self.presets
            .iter()
            .find(|preset| preset.id.eq_ignore_ascii_case(trimmed))
    }

    /// 按 id 查，找不到返回 `Unsupported`（调用方通常直接透传给 UI）。
    pub fn require(&self, id: &str) -> AcpResult<&AgentPreset> {
        self.resolve(id).ok_or_else(|| AcpError::Unsupported {
            feature: format!("未知 Agent `{id}`"),
        })
    }

    /// 全部预设（保持注册顺序：内置在前，自定义在后）。
    pub fn list(&self) -> &[AgentPreset] {
        &self.presets
    }

    /// 预设数量。
    pub fn len(&self) -> usize {
        self.presets.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.presets.is_empty()
    }

    /// 删除一个自定义 Agent（内置条目只允许被覆写，不允许删除）。
    pub fn remove(&mut self, id: &str) -> bool {
        let Some(position) = self.index.remove(id) else {
            return false;
        };
        self.presets.remove(position);
        // 后面的下标全部前移一位，重建索引（条目少，O(n) 足够）。
        self.index.clear();
        for (index, preset) in self.presets.iter().enumerate() {
            self.index.insert(preset.id.clone(), index);
        }
        true
    }

    /// 全部 id（测试与 UI 的快照用）。
    pub fn ids(&self) -> Vec<String> {
        self.presets
            .iter()
            .map(|preset| preset.id.clone())
            .collect()
    }
}

/// 在 PATH 上解析程序（`which` 的无依赖实现）。
///
/// - 含路径分隔符：只判断该文件是否存在且可执行；
/// - 纯名字：按 `PATH` 顺序找，Windows 额外补 `.exe` / `.cmd` / `.bat`。
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let program = program.trim();
    if program.is_empty() {
        return None;
    }
    let candidate = Path::new(program);
    if program.contains('/') || program.contains('\\') {
        return if is_executable_file(candidate) {
            Some(candidate.to_path_buf())
        } else {
            None
        };
    }
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        let mut values: Vec<String> = std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string())
            .split(';')
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
        if values.is_empty() {
            values = vec![".exe".to_string(), ".cmd".to_string(), ".bat".to_string()];
        }
        values
    } else {
        Vec::new()
    };
    for directory in std::env::split_paths(&path) {
        let direct = directory.join(program);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        for extension in &extensions {
            let with_extension = directory.join(format!("{program}{extension}"));
            if is_executable_file(&with_extension) {
                return Some(with_extension);
            }
        }
    }
    None
}

/// 输出字节里的首个非空行（按 UTF-8 有损解码，版本号不会是二进制）。
fn first_non_empty_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// 追加一条摘要，已存在则跳过（保证 `capabilities_summary` 不含重复项）。
fn push_unique(items: &mut Vec<String>, item: String) {
    if !items.contains(&item) {
        items.push(item);
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && has_execute_bit(&metadata)
}

/// 是否带任一执行位（Windows 没有 POSIX 权限位，文件存在即视为可执行）。
#[cfg(unix)]
fn has_execute_bit(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// 内置预设清单。
///
/// 排序：先按 docs/01 的出现顺序，再补真实存在的其它 ACP 入口。
fn builtin_presets() -> Vec<AgentPreset> {
    let mut presets = Vec::with_capacity(32);

    presets.push(preset(
        "claude-code",
        "Claude Code",
        "Anthropic 官方编码 Agent，经 Zed 的 ACP 适配器接入",
        "npx",
        &["-y", "@zed-industries/claude-code-acp"],
        Distribution::npx("@zed-industries/claude-code-acp"),
        "https://claude.com/product/claude-code",
        "https://github.com/zed-industries/claude-code-acp",
    ));
    presets.push(preset(
        "codex",
        "Codex CLI",
        "OpenAI Codex 命令行 Agent，经 ACP 适配器接入",
        "npx",
        &["-y", "@zed-industries/codex-acp"],
        Distribution::npx("@zed-industries/codex-acp"),
        "https://openai.com/codex",
        "https://github.com/zed-industries/codex-acp",
    ));
    presets.push(preset(
        "gemini",
        "Gemini CLI",
        "Google Gemini CLI，原生支持 `--experimental-acp`",
        "gemini",
        &["--experimental-acp"],
        Distribution::binary("gemini"),
        "https://github.com/google-gemini/gemini-cli",
        "https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/acp.md",
    ));
    presets.push(preset(
        "opencode",
        "OpenCode",
        "SST OpenCode，`opencode acp` 启动 ACP 服务",
        "opencode",
        &["acp"],
        Distribution::binary("opencode"),
        "https://opencode.ai",
        "https://opencode.ai/docs/acp/",
    ));
    presets.push(preset(
        "cursor",
        "Cursor Agent",
        "Cursor CLI（`cursor-agent`）的 ACP 模式",
        "cursor-agent",
        &["acp"],
        Distribution::binary("cursor-agent"),
        "https://cursor.com",
        "https://cursor.com/cli",
    ));
    presets.push(preset(
        "cline",
        "Cline",
        "Cline 的无头 CLI，带 ACP 入口",
        "npx",
        &["-y", "cline", "--acp"],
        Distribution::npx("cline").with_args(["--acp"]),
        "https://cline.bot",
        "https://github.com/cline/cline",
    ));
    presets.push(preset(
        "roo",
        "Roo Code",
        "Roo Code 的无头 CLI，带 ACP 入口",
        "roo",
        &["acp"],
        Distribution::binary("roo"),
        "https://roocode.com",
        "https://github.com/RooCodeInc/Roo-Code",
    ));
    presets.push(preset(
        "kiro",
        "Kiro CLI",
        "AWS Kiro 的命令行 Agent，`kiro-cli acp`",
        "kiro-cli",
        &["acp"],
        Distribution::binary("kiro-cli"),
        "https://kiro.dev",
        "https://kiro.dev/docs/cli/",
    ));
    presets.push(preset(
        "qwen",
        "Qwen Code",
        "通义千问 Qwen Code（Gemini CLI 分支）",
        "qwen",
        &["--experimental-acp"],
        Distribution::binary("qwen"),
        "https://github.com/QwenLM/qwen-code",
        "https://github.com/QwenLM/qwen-code",
    ));
    presets.push(preset(
        "goose",
        "Goose",
        "Block Goose 本地 Agent，`goose acp`",
        "goose",
        &["acp"],
        Distribution::binary("goose"),
        "https://block.github.io/goose/",
        "https://github.com/block/goose",
    ));
    presets.push(preset(
        "crush",
        "Crush",
        "Charm Crush 终端 Agent，`crush acp`",
        "crush",
        &["acp"],
        Distribution::binary("crush"),
        "https://charm.sh/crush",
        "https://github.com/charmbracelet/crush",
    ));
    presets.push(preset(
        "amp",
        "Amp",
        "Sourcegraph Amp 编码 Agent",
        "amp",
        &["--acp"],
        Distribution::binary("amp"),
        "https://ampcode.com",
        "https://ampcode.com/manual",
    ));
    presets.push(preset(
        "droid",
        "Droid",
        "Factory AI Droid CLI，`droid acp`",
        "droid",
        &["acp"],
        Distribution::binary("droid"),
        "https://factory.ai",
        "https://docs.factory.ai",
    ));
    presets.push(preset(
        "copilot",
        "Copilot CLI",
        "GitHub Copilot 命令行 Agent",
        "copilot",
        &["--acp"],
        Distribution::binary("copilot"),
        "https://github.com/features/copilot",
        "https://docs.github.com/copilot",
    ));
    presets.push(preset(
        "kimi",
        "Kimi Code",
        "Moonshot Kimi Code CLI，`kimi acp`",
        "kimi",
        &["acp"],
        Distribution::binary("kimi"),
        "https://www.kimi.com",
        "https://github.com/MoonshotAI/kimi-cli",
    ));
    presets.push(preset(
        "minimax",
        "MiniMax Code",
        "MiniMax Code CLI，`minimax acp`",
        "minimax",
        &["acp"],
        Distribution::binary("minimax"),
        "https://www.minimaxi.com",
        "https://platform.minimaxi.com",
    ));
    presets.push(preset(
        "pi",
        "Pi",
        "Pi 编码 Agent，`pi acp`",
        "pi",
        &["acp"],
        Distribution::binary("pi"),
        "https://pi.dev",
        "https://pi.dev/docs",
    ));
    presets.push(preset(
        "grok",
        "Grok CLI",
        "xAI Grok 命令行 Agent",
        "grok",
        &["acp"],
        Distribution::binary("grok"),
        "https://x.ai",
        "https://docs.x.ai",
    ));
    presets.push(preset(
        "qoder",
        "Qoder",
        "阿里巴巴 Qoder 命令行 Agent",
        "qoder",
        &["acp"],
        Distribution::binary("qoder"),
        "https://qoder.com",
        "https://docs.qoder.com",
    ));
    presets.push(preset(
        "antigravity",
        "Google Antigravity",
        "Google Antigravity Agent",
        "antigravity",
        &["acp"],
        Distribution::binary("antigravity"),
        "https://antigravity.google",
        "https://antigravity.google/docs",
    ));
    presets.push(preset(
        "zcode",
        "ZCode",
        "ZCode 编码 Agent",
        "zcode",
        &["acp"],
        Distribution::binary("zcode"),
        "https://zcode.ai",
        "https://zcode.ai/docs",
    ));
    presets.push(preset(
        "trae",
        "TRAE CLI",
        "字节跳动 TRAE 命令行 Agent",
        "trae",
        &["acp"],
        Distribution::binary("trae"),
        "https://www.trae.ai",
        "https://docs.trae.ai",
    ));
    presets.push(preset(
        "command-code",
        "Command Code",
        "Command Code 编码 Agent",
        "command-code",
        &["acp"],
        Distribution::binary("command-code"),
        "https://commandcode.ai",
        "https://commandcode.ai/docs",
    ));
    presets.push(preset(
        "openclaw",
        "OpenClaw",
        "OpenClaw Agent",
        "openclaw",
        &["acp"],
        Distribution::binary("openclaw"),
        "https://openclaw.ai",
        "https://docs.openclaw.ai",
    ));
    presets.push(preset(
        "hermes",
        "Hermes",
        "Nous Research Hermes 命令行 Agent",
        "hermes",
        &["acp"],
        Distribution::binary("hermes"),
        "https://nousresearch.com",
        "https://github.com/NousResearch/Hermes",
    ));
    presets.push(preset(
        "deepseek-harness",
        "DeepSeek Harness",
        "DeepSeek 编码 Harness",
        "deepseek",
        &["--acp"],
        Distribution::binary("deepseek"),
        "https://www.deepseek.com",
        "https://platform.deepseek.com",
    ));
    presets.push(preset(
        "openhands",
        "OpenHands",
        "All Hands AI OpenHands（Python 包，经 uvx 启动）",
        "uvx",
        &["--from", "openhands-ai", "openhands", "acp"],
        Distribution::uvx("openhands-ai").with_args(["--from", "openhands-ai", "openhands"]),
        "https://www.all-hands.dev",
        "https://docs.all-hands.dev",
    ));

    presets
}

// 预设是一张声明式清单：8 个字段正好对应 `AgentPreset` 的必填项，
// 拆成结构体只会让 27 条内置条目更难读。
#[allow(clippy::too_many_arguments)]
fn preset(
    id: &str,
    name: &str,
    description: &str,
    command: &str,
    args: &[&str],
    distribution: Distribution,
    website: &str,
    docs_url: &str,
) -> AgentPreset {
    AgentPreset {
        id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        command: command.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        env: BTreeMap::new(),
        distribution,
        website: website.to_string(),
        docs_url: docs_url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_covers_twenty_presets() -> AcpResult<()> {
        let registry = AgentRegistry::builtin();
        assert!(
            registry.len() >= 20,
            "内置预设必须 ≥20 个，实际 {}",
            registry.len()
        );
        let mut ids = std::collections::HashSet::new();
        for preset in registry.list() {
            validate_agent_id(&preset.id)?;
            assert!(ids.insert(preset.id.clone()), "id 重复：{}", preset.id);
            assert!(!preset.name.trim().is_empty());
            assert!(!preset.launch_command().program.trim().is_empty());
        }
        Ok(())
    }

    #[test]
    fn builtin_commands_are_not_reskinned() {
        let registry = AgentRegistry::builtin();
        let mut commands = std::collections::HashSet::new();
        for preset in registry.list() {
            let command = preset.launch_command();
            let signature = format!("{} {:?}", command.program, command.args);
            assert!(
                commands.insert(signature.clone()),
                "两条预设的命令行完全相同（换皮凑数）：{signature}"
            );
        }
    }

    #[test]
    fn custom_agent_overrides_builtin_and_removal_restores_nothing() -> AcpResult<()> {
        let mut registry = AgentRegistry::builtin();
        let before = registry.len();
        let spec = CustomAgentSpec {
            id: "claude-code".to_string(),
            name: "公司内网 Claude".to_string(),
            command: "/opt/claude/bin/claude-acp".to_string(),
            args: vec!["--profile".to_string(), "corp".to_string()],
            ..CustomAgentSpec::default()
        };
        let preset = registry.register_custom(spec)?;
        assert_eq!(preset.command, "/opt/claude/bin/claude-acp");
        assert_eq!(registry.len(), before);
        let launch = registry.require("claude-code")?.launch_command();
        assert_eq!(launch.program, "/opt/claude/bin/claude-acp");
        assert_eq!(launch.args, vec!["--profile", "corp"]);
        assert!(registry.remove("claude-code"));
        assert!(registry.resolve("claude-code").is_none());
        Ok(())
    }

    #[test]
    fn custom_agent_roundtrip_from_json() -> AcpResult<()> {
        let value = serde_json::json!({
            "id": "corp-agent",
            "name": "公司 Agent",
            "description": "内网 ACP",
            "args": ["--acp"],
            "env": { "CORP_TOKEN": "x" },
            "distribution": { "type": "npx", "package": "@corp/agent" },
            "unknown_field": 1
        });
        let spec = CustomAgentSpec::from_json(&value)?;
        let preset = spec.into_preset()?;
        assert_eq!(preset.id, "corp-agent");
        assert_eq!(preset.env.get("CORP_TOKEN").map(String::as_str), Some("x"));
        assert_eq!(preset.distribution.kind, DistributionKind::Npx);
        Ok(())
    }

    #[test]
    fn rejects_custom_agent_without_command() {
        let spec = CustomAgentSpec {
            id: "empty".to_string(),
            name: "空".to_string(),
            ..CustomAgentSpec::default()
        };
        assert!(spec.into_preset().is_err());
    }

    #[test]
    fn rejects_bad_ids() {
        for id in ["", "Claude", "1 bad id", "-lead", &"x".repeat(65)] {
            assert!(validate_agent_id(id).is_err(), "应拒绝 id `{id}`");
        }
        assert!(validate_agent_id("claude-code_2.0").is_ok());
    }

    /// 临时目录（不引 tempfile：acp 的 dev 依赖里没有它）。
    ///
    /// 只有 unix 的「可执行文件」用例会用到：Windows 没有 POSIX 执行位，
    /// `is_installed` 的分支走不到这里。
    #[cfg(unix)]
    fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("melody-acp-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// 写一个可执行的 shell 脚本（unix 才需要 chmod）。
    #[cfg(unix)]
    fn write_executable(
        directory: &Path,
        name: &str,
        body: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join(name);
        std::fs::write(&path, body)?;
        let mut permissions = std::fs::metadata(&path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions)?;
        Ok(path)
    }

    /// 一个 command 显式、distribution 为 binary 的预设。
    #[cfg(unix)]
    fn command_preset(command: &str) -> AgentPreset {
        AgentPreset {
            id: "fake".to_string(),
            name: "Fake".to_string(),
            description: String::new(),
            command: command.to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            distribution: Distribution::binary(command),
            website: String::new(),
            docs_url: String::new(),
        }
    }

    /// 一个没有显式 command、完全由 distribution 推导的预设。
    fn distribution_preset(distribution: Distribution) -> AgentPreset {
        AgentPreset {
            id: "fake".to_string(),
            name: "Fake".to_string(),
            description: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            distribution,
            website: String::new(),
            docs_url: String::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn is_installed_accepts_executable_paths_and_rejects_missing_programs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_dir("installed")?;
        let script = write_executable(&dir, "fake-agent", "#!/bin/sh\nexit 0\n")?;
        let mut preset = command_preset(&script.to_string_lossy());
        assert!(preset.is_installed(), "可执行的绝对路径应算已安装");

        preset.command = dir.join("missing-agent").to_string_lossy().into_owned();
        assert!(!preset.is_installed(), "不存在的路径必须算未安装");

        let mut unknown = command_preset("melody-acp-not-on-path-xyz");
        unknown.distribution = Distribution::binary("melody-acp-not-on-path-xyz");
        assert!(!unknown.is_installed(), "PATH 上找不到的名字必须算未安装");

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn detect_version_takes_first_line_and_gives_up_on_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_dir("version")?;
        let script = write_executable(
            &dir,
            "fake-agent",
            "#!/bin/sh\necho 'fake-agent 9.9.9'\necho 'noise line'\n",
        )?;
        let preset = command_preset(&script.to_string_lossy());
        assert_eq!(
            preset.detect_version(Duration::from_secs(5)).as_deref(),
            Some("fake-agent 9.9.9")
        );

        let failing = write_executable(&dir, "failing-agent", "#!/bin/sh\nexit 3\n")?;
        assert_eq!(
            command_preset(&failing.to_string_lossy()).detect_version(Duration::from_secs(5)),
            None,
            "非 0 退出码必须算探测失败"
        );

        // `exec` 让 sleep 顶替 shell，超时被杀时不会留下孤儿子进程。
        let slow = write_executable(&dir, "slow-agent", "#!/bin/sh\nexec sleep 5\n")?;
        let started = std::time::Instant::now();
        assert_eq!(
            command_preset(&slow.to_string_lossy()).detect_version(Duration::from_millis(150)),
            None,
            "超时必须返回 None"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "超时探测必须真的掐断子进程"
        );

        assert_eq!(
            command_preset("/definitely/not/installed/agent")
                .detect_version(Duration::from_secs(1)),
            None,
            "未安装时不该起进程"
        );

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn install_commands_cover_all_three_distribution_kinds(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let npx = distribution_preset(Distribution::npx("@scope/agent").with_version("1.2.3"));
        let command = npx.install_command().ok_or("npx 必须给出安装命令")?;
        assert_eq!(command.program, "npx");
        assert_eq!(command.args, vec!["-y", "@scope/agent@1.2.3"]);
        assert_eq!(command.display(), "npx -y @scope/agent@1.2.3");

        let uvx = distribution_preset(
            Distribution::uvx("openhands-ai")
                .with_version("0.9.0")
                .with_args(["--from", "openhands-ai"]),
        );
        let command = uvx.install_command().ok_or("uvx 必须给出安装命令")?;
        assert_eq!(command.program, "uvx");
        assert_eq!(
            command.args,
            vec!["openhands-ai@0.9.0", "--from", "openhands-ai"]
        );

        let binary =
            distribution_preset(Distribution::binary("gemini").with_args(["--experimental-acp"]));
        let command = binary.install_command().ok_or("binary 必须给出真实命令")?;
        assert_eq!(command.program, "gemini");
        assert_eq!(command.args, vec!["--experimental-acp"]);

        let empty = distribution_preset(Distribution::binary("   "));
        assert!(
            empty.install_command().is_none(),
            "没有包名时不能编造安装命令"
        );
        Ok(())
    }

    #[test]
    fn capabilities_summary_is_truthful_and_deduplicated() {
        for preset in AgentRegistry::builtin().list() {
            let summary = preset.capabilities_summary();
            assert!(!summary.is_empty(), "`{}` 的能力摘要不能为空", preset.id);
            let mut seen = std::collections::HashSet::new();
            for item in &summary {
                assert!(
                    seen.insert(item.clone()),
                    "`{}` 摘要重复：{item}",
                    preset.id
                );
            }
            assert!(
                summary.iter().any(|item| item.contains("stdio ACP")),
                "所有预设都走 stdio ACP"
            );
        }

        let npx = distribution_preset(Distribution::npx("@scope/agent"));
        let summary = npx.capabilities_summary();
        assert!(summary.iter().any(|item| item.contains("需要 Node.js")));
        assert!(summary.iter().any(|item| item.contains("需要联网")));
        assert!(!summary.iter().any(|item| item.contains("需要 Python")));

        let uvx = distribution_preset(Distribution::uvx("openhands-ai"));
        let summary = uvx.capabilities_summary();
        assert!(summary.iter().any(|item| item.contains("需要 Python")));
        assert!(!summary.iter().any(|item| item.contains("需要 Node.js")));

        let binary = distribution_preset(Distribution::binary("gemini"));
        let summary = binary.capabilities_summary();
        assert!(summary
            .iter()
            .any(|item| item.contains("直接执行本地二进制")));
        assert!(!summary.iter().any(|item| item.contains("需要联网")));

        let mut with_env = distribution_preset(Distribution::binary("corp-agent"));
        with_env
            .env
            .insert("CORP_TOKEN".to_string(), "secret-value".to_string());
        with_env
            .env
            .insert("CORP_REGION".to_string(), "cn".to_string());
        let summary = with_env.capabilities_summary();
        assert!(
            summary
                .iter()
                .any(|item| item == "需要环境变量：CORP_REGION、CORP_TOKEN"),
            "环境变量要按键名排序列出：{summary:?}"
        );
        assert!(
            !summary.iter().any(|item| item.contains("secret-value")),
            "摘要绝不能泄露环境变量的值"
        );
    }
}
