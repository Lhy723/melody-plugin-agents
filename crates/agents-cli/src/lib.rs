//! `melody-agents-cli` 的实现：参数解析 + 桥接调用 + 输出渲染。
//!
//! 二进制入口只有 `main.rs` 的几行；所有逻辑都在库目标里，测试可以直接调用
//! [`run_with`] 注入标准输入 / 输出，不必拉起子进程。
//!
//! 输出约定：
//! - 正常情况下 stdout 只有「结果」（进度行或 NDJSON 事件流），诊断信息一律 stderr；
//! - `run --json` 的 stdout 严格是 `progress` / `completed` / `failed` 三种事件，
//!   传输层错误（daemon 未运行、超时）只写 stderr，并用退出码表达；
//! - `steer --json` 复用同三种事件；窗口内任务还没结束时补一条 `steer_accepted`，
//!   用 `waited_seconds` 说明实际等了几秒。

pub mod bridge;
pub mod cli;

use std::io::{self, BufRead, ErrorKind, Read, Write};

use agents_protocol::MAX_STEER_TEXT_BYTES;

use bridge::{
    BridgeError, DelegateRequest, Outcome, ProgressLine, SocketBackend, StatusReport, SteerReport,
    TaskBackend, TaskReport, DEFAULT_DELEGATE_TIMEOUT, DEFAULT_QUERY_TIMEOUT,
    DEFAULT_STEER_TIMEOUT,
};
use cli::{Command, GlobalOptions, RunOptions};

/// 成功。
pub const EXIT_OK: u8 = 0;
/// 任务失败 / 超时 / 连接中断。
pub const EXIT_FAILURE: u8 = 1;
/// 参数错误。
pub const EXIT_USAGE: u8 = 2;
/// daemon 未运行 / 桥接不可用。
pub const EXIT_UNAVAILABLE: u8 = 3;

/// 提示词上限：桥接单帧上限 1 MiB，留足 JSON 转义余量后取 512 KiB。
pub const MAX_PROMPT_BYTES: usize = 512 * 1024;

/// 进程的标准输入 / 输出。
///
/// 测试用 `Cursor<Vec<u8>>` 之类的内存实现替换，一次调用就能断言全部输出。
pub struct CliIo {
    /// 标准输入。
    pub stdin: Box<dyn BufRead>,
    /// 标准输出。
    pub stdout: Box<dyn Write>,
    /// 标准错误。
    pub stderr: Box<dyn Write>,
}

impl CliIo {
    /// 用真实进程的 stdio。
    pub fn std() -> Self {
        Self {
            stdin: Box::new(io::stdin().lock()),
            stdout: Box::new(io::stdout().lock()),
            stderr: Box::new(io::stderr().lock()),
        }
    }
}

/// 进程入口：解析参数并执行，返回退出码。
pub fn run(args: &[String]) -> u8 {
    let mut io = CliIo::std();
    run_with(args, &mut io)
}

/// 可注入 stdio 的入口。
pub fn run_with(args: &[String], io: &mut CliIo) -> u8 {
    let invocation = match cli::parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            let stderr = io.stderr.as_mut();
            let _ = writeln!(stderr, "参数错误：{error}");
            let _ = writeln!(stderr, "运行 `melody-agents-cli --help` 查看用法。");
            return EXIT_USAGE;
        }
    };
    let cli::Invocation { globals, command } = invocation;
    let stdin = io.stdin.as_mut();
    let stdout = io.stdout.as_mut();
    let stderr = io.stderr.as_mut();
    match command {
        Command::Help => emit(stdout, stderr, &cli::help_text()),
        Command::Version => emit(stdout, stderr, &cli::version_text()),
        Command::Run(options) => execute_run(&options, &globals, stdin, stdout, stderr),
        Command::Status { task_id } => execute_status(task_id.as_deref(), &globals, stdout, stderr),
        Command::Cancel { task_id } => execute_cancel(&task_id, &globals, stdout, stderr),
        Command::Steer {
            task_id,
            text,
            json,
        } => execute_steer(
            &task_id,
            text.as_deref(),
            json,
            &globals,
            stdin,
            stdout,
            stderr,
        ),
        Command::Tasks => execute_status(None, &globals, stdout, stderr),
    }
}

/// 执行 `run`。
fn execute_run(
    options: &RunOptions,
    globals: &GlobalOptions,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let prompt = match resolve_prompt(options.prompt.as_deref(), stdin) {
        Ok(prompt) => prompt,
        Err(message) => {
            let _ = writeln!(stderr, "参数错误：{message}");
            return EXIT_USAGE;
        }
    };
    let request = DelegateRequest {
        prompt,
        agent: options.agent.clone(),
        workspace: options.workspace.clone(),
        model: options.model.clone(),
        // CLI 是用户直接发起的任务，没有父任务（深度 0）。
        parent_task_id: None,
    };
    let backend = SocketBackend::new(globals.bridge_config());
    let timeout = globals.timeout_for(DEFAULT_DELEGATE_TIMEOUT);

    let mut writer = EventWriter::new(stdout, options.json);
    let result = backend.delegate(request, timeout, &mut |line| writer.on_progress(line));
    let code = match result {
        Ok(report) => {
            writer.on_outcome(&report);
            match report.outcome {
                Outcome::Completed { .. } => EXIT_OK,
                Outcome::Failed { .. } => EXIT_FAILURE,
            }
        }
        Err(error) => {
            // 传输层错误只写 stderr：stdout 的 JSON 事件流保持「只含任务事件」。
            report_error(stderr, &error);
            exit_code_for(&error)
        }
    };
    if let Some(error) = writer.take_failure() {
        if error.kind() == ErrorKind::BrokenPipe {
            // 下游（`head` 之类）主动关闭管道：不算失败。
            return EXIT_OK;
        }
        let _ = writeln!(stderr, "[错误] 输出失败：{error}");
        return EXIT_FAILURE;
    }
    code
}

/// 执行 `status` / `tasks`。
fn execute_status(
    task_id: Option<&str>,
    globals: &GlobalOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let backend = SocketBackend::new(globals.bridge_config());
    let timeout = globals.timeout_for(DEFAULT_QUERY_TIMEOUT);
    match backend.status(task_id, timeout) {
        Ok(entries) => emit(stdout, stderr, &render_snapshot(task_id, &entries)),
        Err(error) => {
            report_error(stderr, &error);
            exit_code_for(&error)
        }
    }
}

/// 执行 `cancel`。
fn execute_cancel(
    task_id: &str,
    globals: &GlobalOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let backend = SocketBackend::new(globals.bridge_config());
    let timeout = globals.timeout_for(DEFAULT_QUERY_TIMEOUT);
    match backend.cancel(task_id, timeout) {
        Ok(report) => {
            let mut lines = vec![format!("已向 daemon 发送取消请求：{}", report.task_id)];
            match &report.acknowledgement {
                Some(snapshot) => lines.push(render_status(snapshot)),
                None => lines.push("（daemon 未回传确认帧；任务可能已结束或正在收尾）".to_string()),
            }
            emit(stdout, stderr, &lines.join("\n"))
        }
        Err(error) => {
            report_error(stderr, &error);
            exit_code_for(&error)
        }
    }
}

/// 执行 `steer`。
fn execute_steer(
    task_id: &str,
    text: Option<&str>,
    json: bool,
    globals: &GlobalOptions,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let text = match resolve_steer_text(text, stdin) {
        Ok(text) => text,
        Err(message) => {
            let _ = writeln!(stderr, "参数错误：{message}");
            return EXIT_USAGE;
        }
    };
    let backend = SocketBackend::new(globals.bridge_config());
    let timeout = globals.timeout_for(DEFAULT_STEER_TIMEOUT);

    let mut writer = EventWriter::new(stdout, json);
    let code = match backend.steer(task_id, &text, timeout) {
        Ok(report) => {
            writer.on_steer(&report);
            match report.outcome {
                // 指令送达即算成功；任务本身的失败用退出码 1 表达。
                Some(Outcome::Failed { .. }) => EXIT_FAILURE,
                _ => EXIT_OK,
            }
        }
        Err(error) => {
            report_error(stderr, &error);
            exit_code_for(&error)
        }
    };
    if let Some(error) = writer.take_failure() {
        if error.kind() == ErrorKind::BrokenPipe {
            return EXIT_OK;
        }
        let _ = writeln!(stderr, "[错误] 输出失败：{error}");
        return EXIT_FAILURE;
    }
    code
}

/// 一次调用的退出码。
fn exit_code_for(error: &BridgeError) -> u8 {
    if matches!(
        error,
        BridgeError::ConfigDirMissing | BridgeError::EndpointNotLoopback { .. }
    ) {
        EXIT_USAGE
    } else if error.is_daemon_unavailable() {
        EXIT_UNAVAILABLE
    } else {
        EXIT_FAILURE
    }
}

/// 把错误写到 stderr。
fn report_error(stderr: &mut dyn Write, error: &BridgeError) {
    let _ = writeln!(stderr, "[错误] {error}");
}

/// 输出一段文本（含结尾换行）。
fn emit(stdout: &mut dyn Write, stderr: &mut dyn Write, text: &str) -> u8 {
    match writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
        Ok(()) => EXIT_OK,
        Err(error) if error.kind() == ErrorKind::BrokenPipe => EXIT_OK,
        Err(error) => {
            let _ = writeln!(stderr, "[错误] 输出失败：{error}");
            EXIT_FAILURE
        }
    }
}

/// 取提示词：命令行给了就用命令行的，`None` 或 `-` 表示读标准输入。
fn resolve_prompt(prompt: Option<&str>, stdin: &mut dyn BufRead) -> Result<String, String> {
    let prompt = match prompt {
        Some(text) if text != "-" => text.to_string(),
        _ => read_stdin(stdin)?,
    };
    if prompt.trim().is_empty() {
        return Err("提示词不能为空：请传入 PROMPT 参数，或通过标准输入提供任务内容".to_string());
    }
    Ok(prompt)
}

/// 取 steer 文本：命令行给了就用命令行的，`None` 或 `-` 表示读标准输入。
fn resolve_steer_text(text: Option<&str>, stdin: &mut dyn BufRead) -> Result<String, String> {
    let text = match text {
        Some(value) if value != "-" => value.to_string(),
        _ => read_stdin_limited(stdin, MAX_STEER_TEXT_BYTES)?,
    };
    if text.trim().is_empty() {
        return Err("steer 指令不能为空：请传入 TEXT 参数，或通过标准输入提供指令内容".to_string());
    }
    Ok(text)
}

/// 从标准输入读全文，上限 [`MAX_PROMPT_BYTES`]。
fn read_stdin(stdin: &mut dyn BufRead) -> Result<String, String> {
    read_stdin_limited(stdin, MAX_PROMPT_BYTES)
}

/// 从标准输入读全文，超过 `limit` 字节即报错（多读 1 字节用于判断越界）。
fn read_stdin_limited(stdin: &mut dyn BufRead, limit: usize) -> Result<String, String> {
    let mut buffer = String::new();
    (&mut *stdin)
        .take((limit + 1) as u64)
        .read_to_string(&mut buffer)
        .map_err(|error| {
            if error.kind() == ErrorKind::InvalidData {
                "标准输入不是合法 UTF-8 文本".to_string()
            } else {
                format!("读取标准输入失败：{error}")
            }
        })?;
    if buffer.len() > limit {
        return Err(format!(
            "标准输入超过 {limit} 字节上限（约 {} KiB），请拆小后分批提交",
            limit / 1024
        ));
    }
    Ok(buffer)
}

/// 任务状态的一行摘要。
fn render_status(entry: &StatusReport) -> String {
    let mut text = match (&entry.outcome, entry.percent) {
        (None, Some(percent)) => format!("任务 {}：运行中（{percent}%）", entry.task_id),
        (None, None) => format!("任务 {}：运行中", entry.task_id),
        (Some(Outcome::Completed { session_id, .. }), _) => {
            let mut line = format!("任务 {}：已完成", entry.task_id);
            if let Some(session_id) = session_id {
                line.push_str(&format!("（会话 {session_id}）"));
            }
            line
        }
        (Some(Outcome::Failed { error }), _) => {
            format!("任务 {}：失败（{error}）", entry.task_id)
        }
    };
    if let Some(summary) = completed_summary(entry) {
        text.push_str(&format!("\n摘要：{summary}"));
    }
    if let Some(message) = &entry.message {
        text.push_str(&format!("\n最近进度：{message}"));
    }
    text
}

/// 完成态里的摘要。
fn completed_summary(entry: &StatusReport) -> Option<&str> {
    match &entry.outcome {
        Some(Outcome::Completed { summary, .. }) => summary.as_deref(),
        _ => None,
    }
}

/// 列表里的一条任务。
fn render_task_line(entry: &StatusReport) -> String {
    let state = match (&entry.outcome, entry.percent) {
        (None, Some(percent)) => format!("运行中（{percent}%）"),
        (None, None) => "运行中".to_string(),
        (Some(Outcome::Completed { .. }), _) => "已完成".to_string(),
        (Some(Outcome::Failed { error }), _) => format!("失败（{error}）"),
    };
    match &entry.message {
        Some(message) => format!("- {}：{} · {}", entry.task_id, state, message),
        None => format!("- {}：{}", entry.task_id, state),
    }
}

/// 状态查询的整体输出。
fn render_snapshot(task_id: Option<&str>, entries: &[StatusReport]) -> String {
    if entries.is_empty() {
        return match task_id {
            Some(id) => format!("没有查到任务 {id} 的状态（daemon 未回传该任务）"),
            None => format!(
                "当前没有可读取的任务（桥接协议 v1 没有「列表结束」帧：{} 毫秒内没有收到任何任务快照）。",
                bridge::SNAPSHOT_QUIET_WINDOW.as_millis()
            ),
        };
    }
    if let [only] = entries {
        return render_status(only);
    }
    let mut lines = vec![format!("当前任务（{} 个）：", entries.len())];
    for entry in entries {
        lines.push(render_task_line(entry));
    }
    lines.join("\n")
}

/// stdout 的写入器：把「写失败」记下来，等调用结束再决定退出码。
struct EventWriter<'a> {
    out: &'a mut dyn Write,
    json: bool,
    failure: Option<io::Error>,
}

impl<'a> EventWriter<'a> {
    fn new(out: &'a mut dyn Write, json: bool) -> Self {
        Self {
            out,
            json,
            failure: None,
        }
    }

    fn take_failure(&mut self) -> Option<io::Error> {
        self.failure.take()
    }

    fn on_progress(&mut self, line: &ProgressLine) {
        if self.failure.is_some() {
            return;
        }
        let result = if self.json {
            let event = JsonEvent::Progress {
                task_id: &line.task_id,
                percent: line.percent,
                message: line.message.as_deref(),
            };
            write_event(self.out, &event)
        } else {
            let text = match (line.percent, line.message.as_deref()) {
                (Some(percent), Some(message)) => format!("[{percent:>3}%] {message}\n"),
                (Some(percent), None) => format!("[{percent:>3}%]\n"),
                (None, Some(message)) => format!("[  ?] {message}\n"),
                (None, None) => "[  ?]\n".to_string(),
            };
            self.out.write_all(text.as_bytes())
        };
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }

    fn on_steer(&mut self, report: &SteerReport) {
        if self.failure.is_some() {
            return;
        }
        let result = if self.json {
            let mut result = Ok(());
            for line in &report.progress {
                result = write_event(
                    self.out,
                    &JsonEvent::Progress {
                        task_id: &line.task_id,
                        percent: line.percent,
                        message: line.message.as_deref(),
                    },
                );
                if result.is_err() {
                    break;
                }
            }
            if result.is_ok() {
                result = match &report.outcome {
                    Some(Outcome::Completed {
                        summary,
                        session_id,
                    }) => write_event(
                        self.out,
                        &JsonEvent::Completed {
                            task_id: &report.task_id,
                            summary: summary.as_deref(),
                            session_id: session_id.as_deref(),
                        },
                    ),
                    Some(Outcome::Failed { error }) => write_event(
                        self.out,
                        &JsonEvent::Failed {
                            task_id: &report.task_id,
                            error,
                        },
                    ),
                    None => write_event(
                        self.out,
                        &JsonEvent::SteerAccepted {
                            task_id: &report.task_id,
                            waited_seconds: report.waited.as_secs_f64(),
                        },
                    ),
                };
            }
            result
        } else {
            let mut text = format!(
                "已向任务 {} 发送 steer 指令：{}\n",
                report.task_id, report.text
            );
            for line in &report.progress {
                match (line.percent, line.message.as_deref()) {
                    (Some(percent), Some(message)) => {
                        text.push_str(&format!("[{percent:>3}%] {message}\n"));
                    }
                    (Some(percent), None) => text.push_str(&format!("[{percent:>3}%]\n")),
                    (None, Some(message)) => text.push_str(&format!("[  ?] {message}\n")),
                    (None, None) => text.push_str("[  ?]\n"),
                }
            }
            match &report.outcome {
                Some(Outcome::Completed {
                    summary,
                    session_id,
                }) => {
                    text.push_str(&format!(
                        "[完成] 任务 {} 完成，等待 {:.1} 秒\n",
                        report.task_id,
                        report.waited.as_secs_f64()
                    ));
                    if let Some(summary) = summary {
                        text.push_str(&format!("摘要：{summary}\n"));
                    }
                    if let Some(session_id) = session_id {
                        text.push_str(&format!("会话：{session_id}\n"));
                    }
                }
                Some(Outcome::Failed { error }) => {
                    text.push_str(&format!("[失败] 任务 {} 失败：{error}\n", report.task_id));
                }
                None => {
                    text.push_str(&format!(
                        "[已送达] 任务 {} 仍在运行（{:.1} 秒内没有收到终态）\n",
                        report.task_id,
                        report.waited.as_secs_f64()
                    ));
                }
            }
            self.out.write_all(text.as_bytes())
        };
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }

    fn on_outcome(&mut self, report: &TaskReport) {
        if self.failure.is_some() {
            return;
        }
        let result = if self.json {
            let event = match &report.outcome {
                Outcome::Completed {
                    summary,
                    session_id,
                } => JsonEvent::Completed {
                    task_id: &report.task_id,
                    summary: summary.as_deref(),
                    session_id: session_id.as_deref(),
                },
                Outcome::Failed { error } => JsonEvent::Failed {
                    task_id: &report.task_id,
                    error,
                },
            };
            write_event(self.out, &event)
        } else {
            let mut text = String::new();
            match &report.outcome {
                Outcome::Completed {
                    summary,
                    session_id,
                } => {
                    text.push_str(&format!(
                        "[完成] 任务 {} 完成，用时 {:.1} 秒\n",
                        report.task_id,
                        report.elapsed.as_secs_f64()
                    ));
                    if let Some(summary) = summary {
                        text.push_str(&format!("摘要：{summary}\n"));
                    }
                    if let Some(session_id) = session_id {
                        text.push_str(&format!("会话：{session_id}\n"));
                    }
                }
                Outcome::Failed { error } => {
                    text.push_str(&format!("[失败] 任务 {} 失败：{error}\n", report.task_id));
                }
            }
            self.out.write_all(text.as_bytes())
        };
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }
}

/// `--json` 的事件行。
///
/// 字段名固定为 `event` + 各事件自己的字段；缺省值直接省略（下游按 `null` 处理即可）。
#[derive(Debug, serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JsonEvent<'a> {
    /// 进度。
    Progress {
        /// 任务 id。
        task_id: &'a str,
        /// 百分比。
        #[serde(skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
        /// 进度描述。
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<&'a str>,
    },
    /// 完成。
    Completed {
        /// 任务 id。
        task_id: &'a str,
        /// 结果摘要。
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<&'a str>,
        /// 会话 id。
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<&'a str>,
    },
    /// 失败。
    Failed {
        /// 任务 id。
        task_id: &'a str,
        /// 失败原因。
        error: &'a str,
    },
    /// steer 已送达，但窗口内任务没有结束（正常收尾，不是错误）。
    SteerAccepted {
        /// 任务 id。
        task_id: &'a str,
        /// 实际等待秒数。
        waited_seconds: f64,
    },
}

/// 写一行 NDJSON 事件。
fn write_event(out: &mut dyn Write, event: &JsonEvent<'_>) -> io::Result<()> {
    let mut bytes =
        serde_json::to_vec(event).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()
}

#[cfg(test)]
mod tests;
