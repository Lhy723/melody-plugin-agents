//! 系统浏览器打开与 Computer Use 门控。
//!
//! 两件事，边界很清楚：
//!
//! 1. **打开 URL**：按平台拼命令（macOS `open`、Windows `cmd /C start ""`、
//!    Linux `xdg-open`），经 [`CommandRunner`] 执行。不内嵌 WebView（项目红线）。
//! 2. **Computer Use**：只做**能力门控**。开关关闭时任何操作都返回
//!    [`RuntimeError::CapabilityDisabled`]；打开后也必须注入
//!    [`ComputerUseBackend`] 才真正执行——真正的窗口捕获/键鼠注入由后续的
//!    `cua-driver` 实现，本 crate 不伪造动作结果。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};
use crate::office::{CommandRunner, HostPlatform};

/// 浏览器任务状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "detail")]
pub enum BrowserTaskState {
    /// 未开始。
    #[default]
    Idle,
    /// 已在系统浏览器里发出打开请求，等待页面加载。
    Opening,
    /// 已加载。
    Loaded,
    /// 失败（附原因）。
    Failed(String),
}

impl BrowserTaskState {
    /// 线上标识。
    pub fn id(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Opening => "opening",
            Self::Loaded => "loaded",
            Self::Failed(_) => "failed",
        }
    }

    /// 是否终态。
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Loaded | Self::Failed(_))
    }
}

/// 一条浏览器任务。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowserTask {
    /// 最近一次打开的 URL。
    pub url: Option<String>,
    /// 当前状态。
    pub state: BrowserTaskState,
    /// 尝试次数。
    pub attempts: u32,
}

impl BrowserTask {
    /// 新建（Idle）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前状态。
    pub fn state(&self) -> &BrowserTaskState {
        &self.state
    }

    /// 发起打开：`Idle` / `Failed` 可以开始，`Opening` / `Loaded` 拒绝重复打开。
    pub fn open(
        &mut self,
        controller: &BrowserController,
        url: impl Into<String>,
    ) -> RuntimeResult<()> {
        let url = url.into();
        match &self.state {
            BrowserTaskState::Idle | BrowserTaskState::Failed(_) => {}
            BrowserTaskState::Opening => {
                return Err(RuntimeError::Unsupported(
                    "上一次打开还在进行中，不能重复发起".to_string(),
                ));
            }
            BrowserTaskState::Loaded => {
                return Err(RuntimeError::Unsupported(
                    "页面已加载；如需重新打开请先新建任务".to_string(),
                ));
            }
        }
        self.state = BrowserTaskState::Opening;
        self.attempts = self.attempts.saturating_add(1);
        self.url = Some(url.clone());
        match controller.open(&url) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.state = BrowserTaskState::Failed(error.to_string());
                Err(error)
            }
        }
    }

    /// 标记页面已加载（`Opening` 才能转 `Loaded`）。
    pub fn mark_loaded(&mut self) -> RuntimeResult<()> {
        if self.state != BrowserTaskState::Opening {
            return Err(RuntimeError::Unsupported(format!(
                "只有 Opening 状态才能标记为 Loaded，当前是 {}",
                self.state.id()
            )));
        }
        self.state = BrowserTaskState::Loaded;
        Ok(())
    }

    /// 标记失败。
    pub fn fail(&mut self, reason: impl Into<String>) {
        self.state = BrowserTaskState::Failed(reason.into());
    }
}

/// 一个 Computer Use 动作。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ComputerAction {
    /// 点击坐标。
    Click {
        /// X（逻辑像素）。
        x: f32,
        /// Y（逻辑像素）。
        y: f32,
    },
    /// 输入文本。
    TypeText {
        /// 文本内容。
        text: String,
    },
    /// 按键（如 `Return`、`Cmd+K`）。
    Key {
        /// 键名。
        key: String,
    },
    /// 滚动。
    Scroll {
        /// 纵向位移（正数向下）。
        dy: f32,
    },
}

impl ComputerAction {
    /// 动作类型。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Click { .. } => "click",
            Self::TypeText { .. } => "type_text",
            Self::Key { .. } => "key",
            Self::Scroll { .. } => "scroll",
        }
    }

    /// 审计日志用的一句话描述。
    pub fn describe(&self) -> String {
        match self {
            Self::Click { x, y } => format!("点击 ({x:.0}, {y:.0})"),
            Self::TypeText { text } => {
                let preview: String = text.chars().take(32).collect();
                format!("输入「{preview}」")
            }
            Self::Key { key } => format!("按键 {key}"),
            Self::Scroll { dy } => format!("滚动 {dy:.0}"),
        }
    }
}

/// 一次 Computer Use 动作的执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerUseReport {
    /// 动作类型。
    pub action: String,
    /// 是否真的执行了。
    pub performed: bool,
    /// 一句话结果（给审计日志）。
    pub detail: String,
}

/// Computer Use 后端端口（由 cua-driver 实现）。
///
/// 真正的键鼠注入是异步的外部动作，因此这个 port 用 `#[async_trait]`；
/// 而 [`crate::office::CommandRunner`] 是同步阻塞的子进程调用，刻意保持同步。
#[async_trait::async_trait]
pub trait ComputerUseBackend: Send + Sync {
    /// 执行一个动作。
    async fn perform(&self, action: &ComputerAction) -> RuntimeResult<ComputerUseReport>;
}

/// 浏览器控制器。
pub struct BrowserController {
    runner: Arc<dyn CommandRunner>,
    platform: HostPlatform,
    computer_use: bool,
    backend: Option<Arc<dyn ComputerUseBackend>>,
}

impl BrowserController {
    /// 用当前平台构造。
    pub fn new(runner: Arc<dyn CommandRunner>, computer_use: bool) -> Self {
        Self {
            runner,
            platform: HostPlatform::current(),
            computer_use,
            backend: None,
        }
    }

    /// 指定平台（测试用）。
    pub fn with_platform(
        runner: Arc<dyn CommandRunner>,
        platform: HostPlatform,
        computer_use: bool,
    ) -> Self {
        Self {
            runner,
            platform,
            computer_use,
            backend: None,
        }
    }

    /// 注入 Computer Use 后端。
    pub fn with_backend(mut self, backend: Arc<dyn ComputerUseBackend>) -> Self {
        self.backend = Some(backend);
        self
    }

    /// 打开/关闭 Computer Use。
    pub fn set_computer_use(&mut self, enabled: bool) {
        self.computer_use = enabled;
    }

    /// 开关状态。
    pub fn computer_use_enabled(&self) -> bool {
        self.computer_use
    }

    /// 平台对应的打开命令。
    pub fn open_command(&self, url: &str) -> Vec<String> {
        match self.platform {
            HostPlatform::Macos => vec!["open".to_string(), url.to_string()],
            HostPlatform::Windows => vec![
                "cmd".to_string(),
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                url.to_string(),
            ],
            HostPlatform::Linux => vec!["xdg-open".to_string(), url.to_string()],
        }
    }

    /// 调系统浏览器打开 URL。
    pub fn open(&self, url: &str) -> RuntimeResult<()> {
        validate_web_url(url)?;
        let command = self.open_command(url);
        let Some((program, args)) = command.split_first() else {
            return Err(RuntimeError::Unsupported("空的打开命令".to_string()));
        };
        let output = self.runner.run(program, args)?;
        if !output.success() {
            return Err(RuntimeError::Unsupported(format!(
                "打开 `{url}` 失败（退出码 {}）：{}",
                output.status,
                output.stderr.trim()
            )));
        }
        Ok(())
    }

    /// 执行 Computer Use 动作（未开启/未注入后端都返回明确错误）。
    pub async fn perform(&self, action: &ComputerAction) -> RuntimeResult<ComputerUseReport> {
        if !self.computer_use {
            return Err(RuntimeError::CapabilityDisabled(
                "Computer Use 未开启：请在浏览器专项视图里打开开关后再试".to_string(),
            ));
        }
        let Some(backend) = &self.backend else {
            return Err(RuntimeError::CapabilityDisabled(
                "Computer Use 后端未注入（需要先启动 cua-driver）".to_string(),
            ));
        };
        backend.perform(action).await
    }
}

fn validate_web_url(url: &str) -> RuntimeResult<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(RuntimeError::Unsupported("URL 不能为空".to_string()));
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"));
    let Some(rest) = rest else {
        return Err(RuntimeError::Unsupported(format!(
            "只允许 http/https URL：`{url}`"
        )));
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(RuntimeError::Unsupported(format!(
            "URL 缺少主机名：`{url}`"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::CommandOutput;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        status: i32,
        stderr: String,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((program.to_string(), args.to_vec()));
            }
            Ok(CommandOutput {
                status: self.status,
                stdout: String::new(),
                stderr: self.stderr.clone(),
            })
        }
    }

    struct FakeBackend {
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl ComputerUseBackend for FakeBackend {
        async fn perform(&self, action: &ComputerAction) -> RuntimeResult<ComputerUseReport> {
            if let Ok(mut guard) = self.calls.lock() {
                *guard += 1;
            }
            Ok(ComputerUseReport {
                action: action.kind().to_string(),
                performed: true,
                detail: action.describe(),
            })
        }
    }

    #[test]
    fn open_builds_platform_specific_commands() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let mac = BrowserController::with_platform(runner.clone(), HostPlatform::Macos, false);
        mac.open("https://example.com/docs")?;
        let windows =
            BrowserController::with_platform(runner.clone(), HostPlatform::Windows, false);
        windows.open("https://example.com")?;
        let linux = BrowserController::with_platform(runner.clone(), HostPlatform::Linux, false);
        linux.open("http://localhost:3000")?;

        let calls = runner.calls.lock().map_err(|_| "锁被污染")?;
        assert_eq!(calls[0].0, "open");
        assert_eq!(calls[0].1, vec!["https://example.com/docs".to_string()]);
        assert_eq!(calls[1].0, "cmd");
        assert_eq!(
            calls[1].1,
            vec![
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                "https://example.com".to_string()
            ]
        );
        assert_eq!(calls[2].0, "xdg-open");
        Ok(())
    }

    #[test]
    fn invalid_urls_are_rejected() {
        let runner = Arc::new(FakeRunner::default());
        let controller = BrowserController::with_platform(runner, HostPlatform::Macos, false);
        for url in ["", "javascript:alert(1)", "file:///etc/passwd", "https://"] {
            assert!(controller.open(url).is_err(), "`{url}` 必须被拒绝");
        }
    }

    #[test]
    fn task_state_machine_transitions() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let controller = BrowserController::with_platform(runner, HostPlatform::Macos, false);
        let mut task = BrowserTask::new();
        assert_eq!(task.state(), &BrowserTaskState::Idle);

        task.open(&controller, "https://example.com")?;
        assert_eq!(task.state(), &BrowserTaskState::Opening);
        assert_eq!(task.attempts, 1);
        let duplicate = task
            .open(&controller, "https://example.com")
            .err()
            .ok_or("Opening 状态不能重复打开")?;
        assert!(duplicate.to_string().contains("还在进行中"));

        task.mark_loaded()?;
        assert_eq!(task.state(), &BrowserTaskState::Loaded);
        assert!(task.mark_loaded().is_err(), "Loaded 不能再标记");
        assert!(task.open(&controller, "https://example.com").is_err());
        Ok(())
    }

    #[test]
    fn failing_open_marks_task_failed_and_allows_retry() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner {
            status: 1,
            stderr: "没有默认浏览器".to_string(),
            ..FakeRunner::default()
        });
        let controller = BrowserController::with_platform(runner, HostPlatform::Linux, false);
        let mut task = BrowserTask::new();
        let error = task
            .open(&controller, "https://example.com")
            .err()
            .ok_or("打开失败必须报错")?;
        assert!(error.to_string().contains("没有默认浏览器"));
        assert!(matches!(task.state(), BrowserTaskState::Failed(_)));
        task.fail("手动标记");
        assert!(matches!(task.state(), BrowserTaskState::Failed(_)));
        Ok(())
    }

    #[tokio::test]
    async fn computer_use_is_gated_by_switch_and_backend() -> Result<(), Box<dyn std::error::Error>>
    {
        let runner = Arc::new(FakeRunner::default());
        let controller = BrowserController::with_platform(runner, HostPlatform::Macos, false);
        let action = ComputerAction::Click { x: 10.0, y: 20.0 };
        let error = controller
            .perform(&action)
            .await
            .err()
            .ok_or("开关关闭必须报错")?;
        assert!(
            error.to_string().contains("Computer Use 未开启"),
            "实际：{error}"
        );
        assert_eq!(action.kind(), "click");
        assert_eq!(action.describe(), "点击 (10, 20)");
        Ok(())
    }

    #[tokio::test]
    async fn enabled_computer_use_requires_a_backend_then_delegates(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let mut controller = BrowserController::with_platform(runner, HostPlatform::Macos, true);
        assert!(controller.computer_use_enabled());
        let action = ComputerAction::TypeText {
            text: "你好".to_string(),
        };
        let error = controller
            .perform(&action)
            .await
            .err()
            .ok_or("没有后端必须报错")?;
        assert!(error.to_string().contains("后端未注入"), "实际：{error}");

        let backend = Arc::new(FakeBackend {
            calls: Mutex::new(0),
        });
        controller = controller.with_backend(backend.clone());
        let report = controller.perform(&action).await?;
        assert!(report.performed);
        assert_eq!(report.action, "type_text");
        assert_eq!(*backend.calls.lock().map_err(|_| "锁被污染")?, 1);

        controller.set_computer_use(false);
        assert!(!controller.computer_use_enabled());
        assert!(controller.perform(&action).await.is_err());
        Ok(())
    }
}
