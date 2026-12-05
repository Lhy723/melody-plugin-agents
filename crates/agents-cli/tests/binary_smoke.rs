//! 二进制级冒烟测试：直接跑 `melody-agents-cli`，确认退出码与中文提示。
//!
//! 这里不涉及 daemon：只看 `--version` / `--help` / 缺 daemon 三条路径。

use std::io::Write;
use std::process::{Command, Stdio};

/// cargo 注入的可执行文件路径。
const BIN: &str = env!("CARGO_BIN_EXE_melody-agents-cli");

#[test]
fn version_and_help_run_without_daemon() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(BIN).arg("--version").output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("melody-agents-cli"), "stdout：{stdout}");
    assert!(String::from_utf8_lossy(&output.stderr).is_empty());

    let output = Command::new(BIN).arg("--help").output()?;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("用法："));
    Ok(())
}

#[test]
fn run_without_daemon_exits_3() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(BIN)
        .args(["run", "任务", "--endpoint", "127.0.0.1:1", "--timeout", "1"])
        .output()?;
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("请先在 Melody Alpha 中打开智能体插件"),
        "stderr：{stderr}"
    );
    Ok(())
}

#[test]
fn blank_stdin_is_a_usage_error() -> Result<(), Box<dyn std::error::Error>> {
    let mut child = Command::new(BIN)
        .arg("run")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all("   \n".as_bytes())?;
    }
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("提示词不能为空"), "stderr：{stderr}");
    Ok(())
}
