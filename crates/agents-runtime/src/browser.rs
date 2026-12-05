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
use crate::office::{CommandOutput, CommandRunner, HostPlatform};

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

// ── 系统级 Computer Use 后端 ────────────────────────────────────────────────

/// 一条准备执行的系统命令。
///
/// 程序与参数分开传递，**绝不**经过 `sh -c` / `cmd /C` 拼字符串——用户输入的
/// 文本只能作为 `osascript` / `powershell` 的参数出现，不能被解释成 shell 语法。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPlan {
    /// 可执行程序。
    pub program: String,
    /// 参数（逐个传递）。
    pub args: Vec<String>,
}

/// macOS 辅助功能权限的菜单路径（错误消息里原样给出）。
pub const MACOS_ACCESSIBILITY_HINT: &str = "系统设置 → 隐私与安全性 → 辅助功能";

/// 用系统自带能力实现的 Computer Use 后端。
///
/// | 平台 | 输入文本 | 按键 | 点击 | 滚动 |
/// | :--- | :--- | :--- | :--- | :--- |
/// | macOS | `osascript` + System Events `keystroke` | `key code` / `keystroke … using` | `cliclick c:x,y` | JXA `CGEventCreateScrollWheelEvent` |
/// | Windows | PowerShell + `SendKeys` | `SendKeys` | user32 `SetCursorPos` + `mouse_event` | `mouse_event` 滚轮 |
/// | Linux | 明确不支持（返回中文提示） | — | — | — |
///
/// 关键约束：**不得假成功**。程序缺失、退出码非 0、辅助功能权限被拒都会返回
/// 中文错误；只有真正退出码 0 才回 `performed: true`。
pub struct OsComputerUseBackend {
    runner: Arc<dyn CommandRunner>,
    platform: HostPlatform,
}

impl OsComputerUseBackend {
    /// 构造。
    pub fn new(runner: Arc<dyn CommandRunner>, platform: HostPlatform) -> Self {
        Self { runner, platform }
    }

    /// 目标平台。
    pub fn platform(&self) -> HostPlatform {
        self.platform
    }

    /// 把一个动作编译成系统命令（纯函数，可单测）。
    pub fn plan(&self, action: &ComputerAction) -> RuntimeResult<CommandPlan> {
        match self.platform {
            HostPlatform::Macos => plan_macos(action),
            HostPlatform::Windows => plan_windows(action),
            HostPlatform::Linux => Err(RuntimeError::Unsupported(format!(
                "Computer Use 在 Linux 上暂不支持（动作：{}）；当前版本只提供 macOS / Windows 后端",
                action.kind()
            ))),
        }
    }
}

#[async_trait::async_trait]
impl ComputerUseBackend for OsComputerUseBackend {
    async fn perform(&self, action: &ComputerAction) -> RuntimeResult<ComputerUseReport> {
        let plan = self.plan(action)?;
        let output = self.runner.run(&plan.program, &plan.args).map_err(|error| {
            if plan.program == "cliclick" {
                RuntimeError::Unsupported(format!(
                    "未找到 `cliclick`（鼠标点击依赖它）。安装：`brew install cliclick`；原始错误：{error}"
                ))
            } else {
                error
            }
        })?;
        if !output.success() {
            return Err(translate_platform_failure(self.platform, &plan, &output));
        }
        Ok(ComputerUseReport {
            action: action.kind().to_string(),
            performed: true,
            detail: action.describe(),
        })
    }
}

fn plan_macos(action: &ComputerAction) -> RuntimeResult<CommandPlan> {
    match action {
        ComputerAction::TypeText { text } => Ok(CommandPlan {
            program: "osascript".to_string(),
            args: vec![
                "-e".to_string(),
                format!(
                    "tell application \"System Events\" to keystroke \"{}\"",
                    apple_script_escape(text)
                ),
            ],
        }),
        ComputerAction::Key { key } => plan_macos_key(key),
        ComputerAction::Click { x, y } => Ok(CommandPlan {
            program: "cliclick".to_string(),
            args: vec![format!("c:{x:.0},{y:.0}")],
        }),
        ComputerAction::Scroll { dy } => {
            // cliclick 本身不支持滚轮，这里用 JXA 桥到 CoreGraphics。
            let amount = (*dy).round() as i64;
            let script = format!(
                "ObjC.import('CoreGraphics');\
                 const event=$.CGEventCreateScrollWheelEvent($(),$.kCGScrollEventUnitPixel,1,{amount});\
                 $.CGEventPost($.kCGHIDEventTap,event);"
            );
            Ok(CommandPlan {
                program: "osascript".to_string(),
                args: vec![
                    "-l".to_string(),
                    "JavaScript".to_string(),
                    "-e".to_string(),
                    script,
                ],
            })
        }
    }
}

/// 把任意文本转成可放进 AppleScript 双引号字符串的字面量。
///
/// 反斜杠必须最先处理，否则 `\"` 会被二次转义成 `\\"`。
pub fn apple_script_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn plan_macos_key(key: &str) -> RuntimeResult<CommandPlan> {
    let (modifiers, named) = split_key(key)?;
    let mut downs: Vec<&'static str> = Vec::new();
    for modifier in &modifiers {
        let down = match modifier.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" => "command down",
            "ctrl" | "control" => "control down",
            "alt" | "option" | "opt" => "option down",
            "shift" => "shift down",
            other => {
                return Err(RuntimeError::Unsupported(format!(
                    "不认识的修饰键 `{other}`（支持 Cmd / Ctrl / Alt / Shift）"
                )))
            }
        };
        if !downs.contains(&down) {
            downs.push(down);
        }
    }
    let using = if downs.is_empty() {
        String::new()
    } else {
        format!(" using {{{}}}", downs.join(", "))
    };
    let script = if let Some(code) = macos_key_code(named) {
        format!("tell application \"System Events\" to key code {code}{using}")
    } else if named.chars().count() == 1 {
        let character = normalize_shifted_char(named, &modifiers);
        format!(
            "tell application \"System Events\" to keystroke \"{}\"{using}",
            apple_script_escape(&character)
        )
    } else {
        return Err(RuntimeError::Unsupported(format!(
            "不支持的按键 `{key}`：单键可写 Return / Enter / Escape / Tab / Space / \
             BackSpace / Delete / Up / Down / Left / Right；组合键用 `Cmd+K` 这种写法"
        )));
    };
    Ok(CommandPlan {
        program: "osascript".to_string(),
        args: vec!["-e".to_string(), script],
    })
}

/// macOS 虚拟键码（`System Events` 的 `key code`）。
fn macos_key_code(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => Some(36),
        "escape" | "esc" => Some(53),
        "tab" => Some(48),
        "space" => Some(49),
        "backspace" | "back_space" => Some(51),
        // macOS 的 “Delete” 是前向删除（Fn+Delete），与 Windows 语义对齐。
        "delete" | "forwarddelete" | "forward_delete" => Some(117),
        "up" => Some(126),
        "down" => Some(125),
        "left" => Some(123),
        "right" => Some(124),
        "home" => Some(115),
        "end" => Some(119),
        "pageup" | "page_up" => Some(116),
        "pagedown" | "page_down" => Some(121),
        _ => None,
    }
}

fn split_key(key: &str) -> RuntimeResult<(Vec<&str>, &str)> {
    let parts: Vec<&str> = key
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let Some((last, modifiers)) = parts.split_last() else {
        return Err(RuntimeError::Unsupported("按键不能为空".to_string()));
    };
    Ok((modifiers.to_vec(), last))
}

fn plan_windows(action: &ComputerAction) -> RuntimeResult<CommandPlan> {
    match action {
        ComputerAction::TypeText { text } => {
            let escaped = powershell_quote(&windows_send_keys_escape(text));
            Ok(powershell_plan(format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 [System.Windows.Forms.SendKeys]::SendWait('{escaped}')"
            )))
        }
        ComputerAction::Key { key } => {
            let (modifiers, named) = split_key(key)?;
            let mut prefix = String::new();
            for modifier in &modifiers {
                match modifier.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => prefix.push('^'),
                    "shift" => prefix.push('+'),
                    "alt" | "option" => prefix.push('%'),
                    "cmd" | "command" | "meta" | "win" | "super" => {
                        return Err(RuntimeError::Unsupported(
                            "Windows 的 SendKeys 没有 Cmd/Command 键，请改用 Ctrl".to_string(),
                        ))
                    }
                    other => {
                        return Err(RuntimeError::Unsupported(format!(
                            "不认识的修饰键 `{other}`（Windows 支持 Ctrl / Alt / Shift）"
                        )))
                    }
                }
            }
            let character = normalize_shifted_char(named, &modifiers);
            let Some(token) = windows_key_token(&character) else {
                return Err(RuntimeError::Unsupported(format!(
                    "不支持的按键 `{key}`：单键可写 Return / Enter / Escape / Tab / Space / \
                     BackSpace / Delete / Up / Down / Left / Right / F1-F12"
                )));
            };
            let token = powershell_quote(&format!("{prefix}{token}"));
            Ok(powershell_plan(format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 [System.Windows.Forms.SendKeys]::SendWait('{token}')"
            )))
        }
        ComputerAction::Click { x, y } => Ok(powershell_plan(format!(
            "Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int X, int Y); [DllImport(\"user32.dll\")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, System.UIntPtr dwExtraInfo);' -Name Native -Namespace MelodyAgents; \
             [MelodyAgents.Native]::SetCursorPos({x:.0}, {y:.0}) | Out-Null; \
             [MelodyAgents.Native]::mouse_event(0x0002,0,0,0,[System.UIntPtr]::Zero); \
             [MelodyAgents.Native]::mouse_event(0x0004,0,0,0,[System.UIntPtr]::Zero)"
        ))),
        ComputerAction::Scroll { dy } => {
            // 滚轮一格 120，Windows 正数向上；本协议正数向下，所以取负。
            let delta = -((*dy).round() as i64) * 120;
            Ok(powershell_plan(format!(
                "Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, System.UIntPtr dwExtraInfo);' -Name Native -Namespace MelodyAgents; \
                 [MelodyAgents.Native]::mouse_event(0x0800,0,0,{delta},[System.UIntPtr]::Zero)"
            )))
        }
    }
}

/// `Shift+K` 的规范写法是「小写字符 + shift 修饰」，不是「大写字符 + shift」。
///
/// 两个平台都按这个规范生成：macOS `keystroke "k" using {shift down}`、
/// Windows `^+k`。不归一化的话，真实注入可能出现双 shift。
fn normalize_shifted_char(named: &str, modifiers: &[&str]) -> String {
    let has_shift = modifiers
        .iter()
        .any(|modifier| modifier.eq_ignore_ascii_case("shift"));
    if has_shift {
        if let Some(character) = named.chars().next() {
            if named.chars().count() == 1 && character.is_ascii_uppercase() {
                return character.to_ascii_lowercase().to_string();
            }
        }
    }
    named.to_string()
}

fn powershell_plan(script: String) -> CommandPlan {
    CommandPlan {
        program: "powershell".to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script,
        ],
    }
}

/// PowerShell 单引号字符串里的 `'` 要写两遍。
fn powershell_quote(text: &str) -> String {
    text.replace('\'', "''")
}

/// SendKeys 特殊字符转义（`{` `}` `+` `^` `%` `~` `(` `)` `[` `]`）。
pub fn windows_send_keys_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '+' => escaped.push_str("{+}"),
            '^' => escaped.push_str("{^}"),
            '%' => escaped.push_str("{%}"),
            '~' => escaped.push_str("{~}"),
            '(' => escaped.push_str("{(}"),
            ')' => escaped.push_str("{)}"),
            '{' => escaped.push_str("{{}"),
            '}' => escaped.push_str("{}}"),
            '[' => escaped.push_str("{[}"),
            ']' => escaped.push_str("{]}"),
            '\n' => escaped.push_str("{ENTER}"),
            '\r' => {}
            '\t' => escaped.push_str("{TAB}"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn windows_key_token(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "return" | "enter" => "{ENTER}",
        "escape" | "esc" => "{ESC}",
        "tab" => "{TAB}",
        "space" => "{SPACE}",
        "backspace" | "back_space" => "{BACKSPACE}",
        "delete" => "{DELETE}",
        "up" => "{UP}",
        "down" => "{DOWN}",
        "left" => "{LEFT}",
        "right" => "{RIGHT}",
        "home" => "{HOME}",
        "end" => "{END}",
        "pageup" | "page_up" => "{PGUP}",
        "pagedown" | "page_down" => "{PGDN}",
        other => {
            if let Some(number) = other.strip_prefix('f') {
                if let Ok(index) = number.parse::<u8>() {
                    if (1..=12).contains(&index) {
                        return Some(format!("{{F{index}}}"));
                    }
                }
            }
            if name.chars().count() == 1 {
                return Some(windows_send_keys_escape(name));
            }
            return None;
        }
    };
    Some(named.to_string())
}

fn translate_platform_failure(
    platform: HostPlatform,
    plan: &CommandPlan,
    output: &CommandOutput,
) -> RuntimeError {
    let stderr = output.stderr.trim();
    if platform == HostPlatform::Macos
        && (stderr.contains("not allowed assistive access") || stderr.contains("1002"))
    {
        return RuntimeError::CapabilityDisabled(format!(
            "macOS 拒绝辅助功能权限：请到「{MACOS_ACCESSIBILITY_HINT}」里勾选终端 / melody.agents \
             后重试（原始错误：{}）",
            if stderr.is_empty() {
                "无 stderr"
            } else {
                stderr
            }
        ));
    }
    RuntimeError::Unsupported(format!(
        "Computer Use 动作失败：`{}` 退出码 {}：{}",
        plan.program,
        output.status,
        if stderr.is_empty() {
            "无 stderr"
        } else {
            stderr
        }
    ))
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
        /// 指定程序「不存在」时返回 spawn 错误（模拟没装 cliclick）。
        refuse_program: Option<String>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((program.to_string(), args.to_vec()));
            }
            if self.refuse_program.as_deref() == Some(program) {
                return Err(RuntimeError::Unsupported(format!(
                    "无法执行命令 `{program}`：No such file or directory"
                )));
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

    // ── 系统级后端 ─────────────────────────────────────────────────────────

    fn mac_backend(runner: Arc<FakeRunner>) -> OsComputerUseBackend {
        OsComputerUseBackend::new(runner, HostPlatform::Macos)
    }

    fn windows_backend(runner: Arc<FakeRunner>) -> OsComputerUseBackend {
        OsComputerUseBackend::new(runner, HostPlatform::Windows)
    }

    #[test]
    fn apple_script_escaping_handles_backslash_quote_and_whitespace() {
        assert_eq!(apple_script_escape("a\\b"), "a\\\\b");
        assert_eq!(apple_script_escape("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(apple_script_escape("a\nb\rc\td"), "a\\nb\\rc\\td");
        // 反斜杠只转义一次，不会把 `\"` 二次变成 `\\\\\"`。
        assert_eq!(apple_script_escape("\\\""), "\\\\\\\"");
    }

    #[test]
    fn macos_type_text_uses_osascript_keystroke() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner.clone());
        let plan = backend.plan(&ComputerAction::TypeText {
            text: "你好 \"世界\"\n第二行".to_string(),
        })?;
        assert_eq!(plan.program, "osascript");
        assert_eq!(plan.args[0], "-e");
        assert!(
            plan.args[1].contains("tell application \"System Events\" to keystroke"),
            "{}",
            plan.args[1]
        );
        assert!(plan.args[1].contains("\\\"世界\\\""), "{}", plan.args[1]);
        assert!(plan.args[1].contains("\\n第二行"), "{}", plan.args[1]);
        Ok(())
    }

    #[test]
    fn macos_single_keys_map_to_virtual_key_codes() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner);
        let cases = [
            ("Return", 36u32),
            ("enter", 36),
            ("Escape", 53),
            ("Tab", 48),
            ("Space", 49),
            ("BackSpace", 51),
            ("Delete", 117),
            ("Up", 126),
            ("down", 125),
            ("Left", 123),
            ("Right", 124),
        ];
        for (key, code) in cases {
            let plan = backend.plan(&ComputerAction::Key {
                key: key.to_string(),
            })?;
            assert_eq!(
                plan.args[1],
                format!("tell application \"System Events\" to key code {code}"),
                "按键 {key}"
            );
        }
        Ok(())
    }

    #[test]
    fn macos_combo_keys_use_named_modifiers() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner);
        let plan = backend.plan(&ComputerAction::Key {
            key: "Cmd+Shift+K".to_string(),
        })?;
        assert_eq!(
            plan.args[1],
            "tell application \"System Events\" to keystroke \"k\" using {command down, shift down}"
        );

        let plan = backend.plan(&ComputerAction::Key {
            key: "Ctrl+Alt+Up".to_string(),
        })?;
        assert_eq!(
            plan.args[1],
            "tell application \"System Events\" to key code 126 using {control down, option down}"
        );
        Ok(())
    }

    #[test]
    fn unknown_keys_and_modifiers_are_rejected() {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner);
        for key in ["Hyper+K", "MysteryKey", ""] {
            let error = backend
                .plan(&ComputerAction::Key {
                    key: key.to_string(),
                })
                .err();
            assert!(error.is_some(), "`{key}` 必须被拒绝");
        }
    }

    #[tokio::test]
    async fn macos_click_uses_cliclick_and_missing_binary_is_actionable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner.clone());
        let plan = backend.plan(&ComputerAction::Click { x: 120.4, y: 339.6 })?;
        assert_eq!(plan.program, "cliclick");
        assert_eq!(plan.args, vec!["c:120,340".to_string()]);

        let missing = Arc::new(FakeRunner {
            refuse_program: Some("cliclick".to_string()),
            ..FakeRunner::default()
        });
        let backend = mac_backend(missing);
        let error = backend
            .perform(&ComputerAction::Click { x: 1.0, y: 2.0 })
            .await
            .err()
            .ok_or("缺 cliclick 必须报错")?;
        let text = error.to_string();
        assert!(text.contains("brew install cliclick"), "实际：{text}");
        assert!(text.contains("未找到 `cliclick`"), "实际：{text}");
        Ok(())
    }

    #[tokio::test]
    async fn macos_scroll_uses_jxa_coregraphics() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner);
        let plan = backend.plan(&ComputerAction::Scroll { dy: -3.4 })?;
        assert_eq!(plan.program, "osascript");
        assert_eq!(plan.args[0], "-l");
        assert_eq!(plan.args[1], "JavaScript");
        assert!(
            plan.args[3].contains("CGEventCreateScrollWheelEvent"),
            "{}",
            plan.args[3]
        );
        assert!(plan.args[3].contains(",1,-3);"), "{}", plan.args[3]);
        Ok(())
    }

    #[tokio::test]
    async fn macos_permission_errors_are_translated() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner {
            status: 1,
            stderr: "execution error: System Events got an error: osascript is not allowed assistive access. (1002)".to_string(),
            ..FakeRunner::default()
        });
        let backend = mac_backend(runner);
        let error = backend
            .perform(&ComputerAction::Key {
                key: "Return".to_string(),
            })
            .await
            .err()
            .ok_or("权限错误必须失败")?;
        let text = error.to_string();
        assert!(
            text.contains("系统设置 → 隐私与安全性 → 辅助功能"),
            "实际：{text}"
        );
        assert!(text.contains("辅助功能权限"), "实际：{text}");
        Ok(())
    }

    #[tokio::test]
    async fn failed_exit_code_is_never_reported_as_success(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner {
            status: 2,
            stderr: "boom".to_string(),
            ..FakeRunner::default()
        });
        let backend = mac_backend(runner);
        let error = backend
            .perform(&ComputerAction::TypeText {
                text: "x".to_string(),
            })
            .await
            .err()
            .ok_or("退出码非 0 必须失败")?;
        assert!(error.to_string().contains("退出码 2"), "实际：{error}");
        assert!(error.to_string().contains("boom"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn windows_type_text_escapes_send_keys_specials() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(windows_send_keys_escape("a+b^c%d~e"), "a{+}b{^}c{%}d{~}e");
        assert_eq!(
            windows_send_keys_escape("(x){y}[z]"),
            "{(}x{)}{{}y{}}{[}z{]}"
        );
        assert_eq!(
            windows_send_keys_escape("line1\nline2\tend"),
            "line1{ENTER}line2{TAB}end"
        );

        let runner = Arc::new(FakeRunner::default());
        let backend = windows_backend(runner);
        let plan = backend.plan(&ComputerAction::TypeText {
            text: "50% + {ok}".to_string(),
        })?;
        assert_eq!(plan.program, "powershell");
        assert_eq!(plan.args[0], "-NoProfile");
        assert_eq!(plan.args[1], "-NonInteractive");
        assert_eq!(plan.args[2], "-Command");
        assert!(
            plan.args[3].contains("SendKeys]::SendWait('50{%} {+} {{}ok{}}')"),
            "{}",
            plan.args[3]
        );
        Ok(())
    }

    #[test]
    fn windows_combo_keys_build_sendkeys_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = windows_backend(runner);
        let plan = backend.plan(&ComputerAction::Key {
            key: "Ctrl+Shift+K".to_string(),
        })?;
        assert!(plan.args[3].contains("SendWait('^+k')"), "{}", plan.args[3]);

        let plan = backend.plan(&ComputerAction::Key {
            key: "Alt+F4".to_string(),
        })?;
        assert!(
            plan.args[3].contains("SendWait('%{F4}')"),
            "{}",
            plan.args[3]
        );

        let error = backend
            .plan(&ComputerAction::Key {
                key: "Cmd+K".to_string(),
            })
            .err()
            .ok_or("Windows 必须拒绝 Cmd")?;
        assert!(
            error.to_string().contains("没有 Cmd/Command"),
            "实际：{error}"
        );
        Ok(())
    }

    #[test]
    fn windows_click_and_scroll_use_user32() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = windows_backend(runner);
        let click = backend.plan(&ComputerAction::Click { x: 12.4, y: -5.6 })?;
        assert_eq!(click.program, "powershell");
        assert!(
            click.args[3].contains("SetCursorPos(12, -6)"),
            "{}",
            click.args[3]
        );
        assert!(click.args[3].contains("0x0002"), "{}", click.args[3]);
        assert!(click.args[3].contains("0x0004"), "{}", click.args[3]);

        let scroll = backend.plan(&ComputerAction::Scroll { dy: 2.0 })?;
        assert!(
            scroll.args[3].contains("0x0800,0,0,-240"),
            "{}",
            scroll.args[3]
        );
        Ok(())
    }

    #[tokio::test]
    async fn linux_backend_is_explicitly_unsupported() {
        let runner = Arc::new(FakeRunner::default());
        let backend = OsComputerUseBackend::new(runner, HostPlatform::Linux);
        let error = backend
            .perform(&ComputerAction::Click { x: 1.0, y: 2.0 })
            .await
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(error.contains("Linux 上暂不支持"), "实际：{error}");
    }

    #[tokio::test]
    async fn successful_actions_are_executed_without_a_shell(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let backend = mac_backend(runner.clone());
        let report = backend
            .perform(&ComputerAction::TypeText {
                text: "hello".to_string(),
            })
            .await?;
        assert!(report.performed);
        assert_eq!(report.action, "type_text");
        let calls = runner.calls.lock().map_err(|_| "锁被污染")?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "osascript");
        assert!(
            !calls[0].0.contains("sh") && !calls[0].0.contains("cmd"),
            "必须直接执行程序，不能套 shell：{}",
            calls[0].0
        );
        Ok(())
    }
}
