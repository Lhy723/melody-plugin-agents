//! 命令行参数解析与中文帮助。
//!
//! 不引 clap：这里只有五个子命令、十个开关，手写解析比多一个依赖更容易做到
//! 「全部文案中文、错误信息可执行」。解析器是纯函数，测试直接喂 `&[String]`。

use std::path::PathBuf;
use std::time::Duration;

use crate::bridge::{
    default_config_dir, BridgeConfig, DEFAULT_DELEGATE_TIMEOUT, DEFAULT_QUERY_TIMEOUT,
    DEFAULT_STEER_TIMEOUT,
};

/// 等待超时的上限（秒）：再长就没有排查意义了。
const MAX_TIMEOUT_SECS: u64 = 86_400;

/// 全局选项（可以写在子命令前后任意位置）。
#[derive(Debug, Clone, Default)]
pub struct GlobalOptions {
    /// 覆盖 `MELODY_CONFIG_DIR`。
    pub config_dir: Option<PathBuf>,
    /// 直接指定 `HOST:PORT`。
    pub endpoint: Option<String>,
    /// 等待 daemon 的秒数。
    pub timeout: Option<u64>,
}

impl GlobalOptions {
    /// 转成桥接客户端配置。
    pub fn bridge_config(&self) -> BridgeConfig {
        BridgeConfig {
            config_dir: self.config_dir.clone().or_else(default_config_dir),
            endpoint: self.endpoint.clone(),
        }
    }

    /// 本次调用的等待时长：用户给了就用用户的，否则用子命令默认值。
    pub fn timeout_for(&self, default: Duration) -> Duration {
        self.timeout.map(Duration::from_secs).unwrap_or(default)
    }
}

/// `run` 子命令的选项。
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// 提示词；`None` 或 `-` 表示从标准输入读。
    pub prompt: Option<String>,
    /// 目标 Agent 预设 id。
    pub agent: Option<String>,
    /// 工作区根目录。
    pub workspace: Option<String>,
    /// 覆盖默认模型。
    pub model: Option<String>,
    /// 输出 NDJSON 事件流。
    pub json: bool,
}

/// 解析后的子命令。
#[derive(Debug, Clone)]
pub enum Command {
    /// 显示帮助。
    Help,
    /// 显示版本。
    Version,
    /// 提交任务。
    Run(RunOptions),
    /// 查询状态。
    Status {
        /// 任务 id；省略时列出当前任务。
        task_id: Option<String>,
    },
    /// 取消任务。
    Cancel {
        /// 任务 id。
        task_id: String,
    },
    /// 给运行中的任务追加指令。
    Steer {
        /// 任务 id。
        task_id: String,
        /// 指令文本；`None` 或 `-` 表示从标准输入读。
        text: Option<String>,
        /// 输出 NDJSON 事件流。
        json: bool,
    },
    /// 列出当前任务（等价于不带参数的 `status`）。
    Tasks,
}

/// 一次调用的完整参数。
#[derive(Debug, Clone)]
pub struct Invocation {
    /// 全局选项。
    pub globals: GlobalOptions,
    /// 子命令。
    pub command: Command,
}

/// 解析命令行。
pub fn parse(args: &[String]) -> Result<Invocation, String> {
    let mut globals = GlobalOptions::default();
    let mut subcommand: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();

    let mut index = 0;
    while let Some(raw) = args.get(index) {
        index += 1;
        let arg = raw.as_str();
        match arg {
            "-h" | "--help" => {
                return Ok(Invocation {
                    globals,
                    command: Command::Help,
                });
            }
            "-V" | "--version" => {
                return Ok(Invocation {
                    globals,
                    command: Command::Version,
                });
            }
            "--config-dir" => {
                let value = take_value(args, &mut index, "--config-dir")?;
                globals.config_dir = Some(PathBuf::from(value));
            }
            "--endpoint" => {
                globals.endpoint = Some(take_value(args, &mut index, "--endpoint")?);
            }
            "--timeout" => {
                let value = take_value(args, &mut index, "--timeout")?;
                globals.timeout = Some(parse_seconds(&value)?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--config-dir=") {
                    require_non_empty(value, "--config-dir")?;
                    globals.config_dir = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--endpoint=") {
                    require_non_empty(value, "--endpoint")?;
                    globals.endpoint = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--timeout=") {
                    globals.timeout = Some(parse_seconds(value)?);
                } else if other.starts_with('-') && other != "-" && subcommand.is_none() {
                    return Err(format!("未知选项 `{other}`（全局选项见 --help）"));
                } else if subcommand.is_none() {
                    subcommand = Some(other.to_string());
                } else {
                    rest.push(other.to_string());
                }
            }
        }
    }

    let Some(name) = subcommand else {
        return Err("缺少子命令（可用：run / status / cancel / steer / tasks）".to_string());
    };
    let command = match name.as_str() {
        "run" => parse_run(&rest)?,
        "status" => Command::Status {
            task_id: optional_positional(&rest, "status")?,
        },
        "cancel" => Command::Cancel {
            task_id: required_positional(&rest, "cancel")?,
        },
        "steer" => parse_steer(&rest)?,
        "tasks" => {
            require_no_positional(&rest, "tasks")?;
            Command::Tasks
        }
        other => {
            return Err(format!(
                "未知子命令 `{other}`（可用：run / status / cancel / steer / tasks）"
            ));
        }
    };
    Ok(Invocation { globals, command })
}

/// 解析 `run` 的选项。
fn parse_run(args: &[String]) -> Result<Command, String> {
    let mut options = RunOptions::default();
    let mut index = 0;
    while let Some(raw) = args.get(index) {
        index += 1;
        let arg = raw.as_str();
        match arg {
            "--json" => options.json = true,
            "--agent" => options.agent = Some(take_value(args, &mut index, "--agent")?),
            "--workspace" => {
                options.workspace = Some(take_value(args, &mut index, "--workspace")?);
            }
            "--model" => options.model = Some(take_value(args, &mut index, "--model")?),
            other if other.starts_with('-') && other != "-" => {
                if let Some(value) = other.strip_prefix("--agent=") {
                    require_non_empty(value, "--agent")?;
                    options.agent = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--workspace=") {
                    require_non_empty(value, "--workspace")?;
                    options.workspace = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--model=") {
                    require_non_empty(value, "--model")?;
                    options.model = Some(value.to_string());
                } else {
                    return Err(format!(
                        "run 不支持选项 `{other}`（可用：--agent / --workspace / --model / --json）"
                    ));
                }
            }
            other => {
                if options.prompt.is_some() {
                    return Err(format!("run 只接受一个提示词参数，多余的是 `{other}`"));
                }
                options.prompt = Some(other.to_string());
            }
        }
    }
    Ok(Command::Run(options))
}

/// 解析 `steer` 的选项：`steer TASK_ID [TEXT] [--json]`。
fn parse_steer(args: &[String]) -> Result<Command, String> {
    let mut json = false;
    let mut positionals: Vec<String> = Vec::new();
    for raw in args {
        let arg = raw.as_str();
        if arg == "--json" {
            json = true;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            return Err(format!(
                "steer 不支持选项 `{arg}`（可用：--json；指令文本用位置参数或标准输入）"
            ));
        }
        positionals.push(arg.to_string());
    }
    let mut positionals = positionals.into_iter();
    let task_id = positionals.next().ok_or("steer 需要一个任务 id")?;
    if task_id == "-" {
        return Err("steer 的任务 id 不能是 `-`".to_string());
    }
    let text = positionals.next();
    if let Some(extra) = positionals.next() {
        return Err(format!(
            "steer 最多接受 TASK_ID 与 TEXT 两个参数，多余的是 `{extra}`"
        ));
    }
    Ok(Command::Steer {
        task_id,
        text,
        json,
    })
}

/// 取下一个参数作为开关的取值。
fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let Some(value) = args.get(*index) else {
        return Err(format!("选项 `{flag}` 缺少取值"));
    };
    *index += 1;
    require_non_empty(value, flag)?;
    Ok(value.clone())
}

/// 拒绝空字符串取值。
fn require_non_empty(value: &str, flag: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("选项 `{flag}` 的取值不能为空"));
    }
    Ok(())
}

/// 解析 `--timeout` 的秒数。
fn parse_seconds(value: &str) -> Result<u64, String> {
    let seconds: u64 = value
        .parse()
        .map_err(|_| format!("`--timeout` 需要整数秒，收到 `{value}`"))?;
    if seconds == 0 || seconds > MAX_TIMEOUT_SECS {
        return Err(format!(
            "`--timeout` 必须在 1..={MAX_TIMEOUT_SECS} 秒之间，收到 {seconds}"
        ));
    }
    Ok(seconds)
}

/// 最多一个位置参数。
fn optional_positional(args: &[String], command: &str) -> Result<Option<String>, String> {
    match args {
        [] => Ok(None),
        [only] => {
            reject_option(only, command)?;
            Ok(Some(only.clone()))
        }
        [_, extra, ..] => Err(format!("{command} 最多接受一个参数，多余的是 `{extra}`")),
    }
}

/// 必须有且只有一个位置参数。
fn required_positional(args: &[String], command: &str) -> Result<String, String> {
    match args {
        [only] => {
            reject_option(only, command)?;
            Ok(only.clone())
        }
        [] => Err(format!("{command} 需要一个任务 id")),
        [_, extra, ..] => Err(format!("{command} 只接受一个任务 id，多余的是 `{extra}`")),
    }
}

/// 不允许位置参数。
fn require_no_positional(args: &[String], command: &str) -> Result<(), String> {
    match args.first() {
        None => Ok(()),
        Some(extra) => {
            reject_option(extra, command)?;
            Err(format!("{command} 不接受参数，多余的 `{extra}`"))
        }
    }
}

/// 位置参数不能写成选项的样子（例如 `status --json` 的 `--json`）。
fn reject_option(value: &str, command: &str) -> Result<(), String> {
    if value.starts_with('-') && value != "-" {
        return Err(format!("{command} 不支持选项 `{value}`"));
    }
    Ok(())
}

/// 中文帮助。
pub fn help_text() -> String {
    format!(
        "melody-agents-cli {version}
melody.agents 伴生命令行工具：把任务提交给正在运行的 agents-daemon，并流式输出进度。

用法：
  melody-agents-cli run [PROMPT] [--agent ID] [--workspace DIR] [--model M] [--json]
  melody-agents-cli status [TASK_ID]
  melody-agents-cli cancel TASK_ID
  melody-agents-cli steer TASK_ID [TEXT] [--json]
  melody-agents-cli tasks

子命令：
  run      提交任务并等待结果。省略 PROMPT（或写 `-`）时从标准输入读取全文，便于管道；
           PROMPT 上限 512 KiB。
  status   查询任务状态；省略 TASK_ID 时列出当前任务快照。
  cancel   取消一个任务（daemon 可能不回确认帧）。
  steer    给运行中的任务追加一条指令（不新开回合）。省略 TEXT（或写 `-`）时从标准输入
           读取全文，上限 16 KiB；发送后最多等 {steer} 秒收集该任务的进度与终态，
           任务仍未结束时正常退出并提示「仍在运行」。
  tasks    列出当前任务快照，等价于 `status` 不带参数。

全局选项（可写在子命令前后）：
  --config-dir DIR      覆盖 MELODY_CONFIG_DIR（桥接端口文件 bridge.json 所在目录）
  --endpoint HOST:PORT  直接指定桥接地址，跳过 bridge.json；只接受回环地址
  --timeout SECS        等待 daemon 的秒数（run 默认 {delegate}，steer 默认 {steer}，其余默认 {query}）
  -h, --help            显示本帮助
  -V, --version         显示版本

run 选项：
  --agent ID            目标 Agent 预设 id（缺省用插件的 default_agent）
  --workspace DIR       工作区根目录（必须已授权给插件）
  --model M             覆盖默认模型
  --json                以 NDJSON 事件流输出：progress / completed / failed

steer 选项：
  --json                以 NDJSON 事件流输出：progress / completed / failed /
                        steer_accepted（窗口内任务未结束时的收尾事件）

退出码：
  0  成功
  1  任务失败、超时或连接中断
  2  参数错误
  3  daemon 未运行 / 桥接不可用

提示：daemon 由 Melody Alpha 托管，请先在 Melody Alpha 中打开智能体插件。
",
        version = env!("CARGO_PKG_VERSION"),
        delegate = DEFAULT_DELEGATE_TIMEOUT.as_secs(),
        query = DEFAULT_QUERY_TIMEOUT.as_secs(),
        steer = DEFAULT_STEER_TIMEOUT.as_secs(),
    )
}

/// 版本行。
pub fn version_text() -> String {
    format!("melody-agents-cli {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn run_accepts_prompt_and_flags() -> Result<(), String> {
        let invocation = parse(&args(&[
            "run",
            "写一个测试",
            "--agent",
            "claude-code",
            "--workspace=/tmp/ws",
            "--model=gpt-5",
            "--json",
            "--timeout",
            "45",
        ]))?;
        assert_eq!(invocation.globals.timeout, Some(45));
        match invocation.command {
            Command::Run(options) => {
                assert_eq!(options.prompt.as_deref(), Some("写一个测试"));
                assert_eq!(options.agent.as_deref(), Some("claude-code"));
                assert_eq!(options.workspace.as_deref(), Some("/tmp/ws"));
                assert_eq!(options.model.as_deref(), Some("gpt-5"));
                assert!(options.json);
            }
            other => return Err(format!("期望 Run，实际 {other:?}")),
        }
        Ok(())
    }

    #[test]
    fn global_flags_may_precede_the_subcommand() -> Result<(), String> {
        let invocation = parse(&args(&[
            "--config-dir",
            "/tmp/melody",
            "--endpoint",
            "127.0.0.1:8790",
            "status",
            "task-1",
        ]))?;
        assert_eq!(
            invocation.globals.config_dir,
            Some(PathBuf::from("/tmp/melody"))
        );
        assert_eq!(
            invocation.globals.endpoint.as_deref(),
            Some("127.0.0.1:8790")
        );
        match invocation.command {
            Command::Status { task_id } => assert_eq!(task_id.as_deref(), Some("task-1")),
            other => return Err(format!("期望 Status，实际 {other:?}")),
        }
        Ok(())
    }

    #[test]
    fn prompt_dash_means_stdin() -> Result<(), String> {
        let invocation = parse(&args(&["run", "-"]))?;
        match invocation.command {
            Command::Run(options) => assert_eq!(options.prompt.as_deref(), Some("-")),
            other => return Err(format!("期望 Run，实际 {other:?}")),
        }
        Ok(())
    }

    #[test]
    fn steer_accepts_task_id_optional_text_and_json() -> Result<(), String> {
        let invocation = parse(&args(&["steer", "task-1", "补一个测试", "--json"]))?;
        match invocation.command {
            Command::Steer {
                task_id,
                text,
                json,
            } => {
                assert_eq!(task_id, "task-1");
                assert_eq!(text.as_deref(), Some("补一个测试"));
                assert!(json);
            }
            other => return Err(format!("期望 Steer，实际 {other:?}")),
        }

        // 省略 TEXT：等 run_with 从标准输入读。
        let invocation = parse(&args(&["steer", "task-2"]))?;
        match invocation.command {
            Command::Steer { text, json, .. } => {
                assert!(text.is_none());
                assert!(!json);
            }
            other => return Err(format!("期望 Steer，实际 {other:?}")),
        }

        // `-` 表示从标准输入读文本。
        let invocation = parse(&args(&["steer", "task-3", "-"]))?;
        match invocation.command {
            Command::Steer { text, .. } => assert_eq!(text.as_deref(), Some("-")),
            other => return Err(format!("期望 Steer，实际 {other:?}")),
        }
        Ok(())
    }

    #[test]
    fn invalid_steer_arguments_are_rejected() {
        for broken in [
            args(&["steer"]),
            args(&["steer", "-"]),
            args(&["steer", "task-1", "a", "b"]),
            args(&["steer", "task-1", "--nope"]),
        ] {
            assert!(parse(&broken).is_err(), "`{broken:?}` 必须被拒绝");
        }
    }

    #[test]
    fn help_and_version_win_over_the_rest() -> Result<(), String> {
        assert!(matches!(
            parse(&args(&["run", "x", "--help"]))?.command,
            Command::Help
        ));
        assert!(matches!(
            parse(&args(&["--version"]))?.command,
            Command::Version
        ));
        Ok(())
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        for broken in [
            args(&[]),
            args(&["--nope"]),
            args(&["fly"]),
            args(&["cancel"]),
            args(&["tasks", "extra"]),
            args(&["status", "--json"]),
            args(&["tasks", "--json"]),
            args(&["run", "a", "b"]),
            args(&["run", "--nope"]),
            args(&["run", "--timeout", "0"]),
            args(&["run", "--timeout", "abc"]),
            args(&["--endpoint"]),
            args(&["--endpoint="]),
        ] {
            assert!(parse(&broken).is_err(), "`{broken:?}` 必须被拒绝");
        }
    }

    #[test]
    fn help_text_is_chinese_and_lists_every_subcommand() {
        let help = help_text();
        for expected in [
            "用法",
            "run",
            "status",
            "cancel",
            "steer",
            "tasks",
            "--json",
            "steer_accepted",
            "退出码",
        ] {
            assert!(help.contains(expected), "帮助缺少 `{expected}`：\n{help}");
        }
        assert!(help.contains("请先在 Melody Alpha 中打开智能体插件"));
    }
}
