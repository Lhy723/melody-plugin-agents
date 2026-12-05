//! PDF / Office / 图片 / 文本的预览计划与系统打开。
//!
//! 本模块只负责「用什么方式预览」和「调什么命令」：
//! - 识别扩展名 → [`PreviewKind`]；
//! - macOS 用 `qlmanage -t -s 1024 -o <临时目录> <文件>` 生成缩略图；
//! - Windows 交给系统文件关联（`cmd /C start "" <文件>`）；
//! - 「用系统应用打开」按平台给出命令。
//!
//! 所有命令都经过 [`CommandRunner`]，测试可以注入替身断言「方法/参数」，不真的
//! 启动 QuickLook。宿主目前没有 `image` 槽，缩略图只落盘、由 daemon 决定怎么展示。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};

/// 超过这个大小就不再内嵌预览，提示用系统应用打开。
pub const MAX_INLINE_PREVIEW_BYTES: u64 = 50 * 1024 * 1024;

/// 缩略图边长。
pub const THUMBNAIL_SIZE: u32 = 1024;

/// 预览类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewKind {
    /// PDF。
    Pdf,
    /// Office 文档（doc/docx/xls/xlsx/ppt/pptx/odt/ods/odp/rtf）。
    Office,
    /// 图片。
    Image,
    /// 纯文本/源码。
    Text,
    /// 不支持内嵌预览。
    Unsupported,
}

impl PreviewKind {
    /// 按扩展名识别（大小写不敏感）。
    pub fn from_path(path: &Path) -> Self {
        let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
            return Self::Unsupported;
        };
        match extension.to_ascii_lowercase().as_str() {
            "pdf" => Self::Pdf,
            "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf" => {
                Self::Office
            }
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tiff" | "tif" | "svg" => Self::Image,
            "txt" | "md" | "markdown" | "json" | "toml" | "yaml" | "yml" | "csv" | "log" | "rs"
            | "ts" | "tsx" | "js" | "jsx" | "py" | "sh" | "bash" | "zsh" | "html" | "css"
            | "xml" | "ini" | "conf" => Self::Text,
            _ => Self::Unsupported,
        }
    }

    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Office => "office",
            Self::Image => "image",
            Self::Text => "text",
            Self::Unsupported => "unsupported",
        }
    }

    /// 是否支持应用内预览（Office 需要转换，宿主又没有 image 槽，所以不承诺）。
    pub fn supports_inline(self) -> bool {
        matches!(self, Self::Pdf | Self::Image | Self::Text)
    }
}

/// 宿主平台（可注入，便于在任意 CI 上测三套命令）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    /// macOS。
    Macos,
    /// Windows。
    Windows,
    /// Linux。
    Linux,
}

impl HostPlatform {
    /// 当前编译目标平台。
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
        }
    }
}

/// 一次命令执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutput {
    /// 退出码（被信号杀死时为 -1）。
    pub status: i32,
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
}

impl CommandOutput {
    /// 是否成功。
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// 命令执行端口。
pub trait CommandRunner: Send + Sync {
    /// 执行命令并等待结束。
    fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput>;
}

/// 真实实现：`std::process::Command`。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCommandRunner;

impl SystemCommandRunner {
    /// 新建。
    pub fn new() -> Self {
        Self
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|error| {
                RuntimeError::Unsupported(format!("无法执行命令 `{program}`：{error}"))
            })?;
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// 预览计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewPlan {
    /// 预览类型。
    pub kind: PreviewKind,
    /// 预计生成的缩略图路径（仅 macOS；Windows 走系统关联，`None`）。
    pub thumbnail: Option<PathBuf>,
    /// 「用系统应用打开」的命令。
    pub open_command: Vec<String>,
    /// 文件超过内嵌上限，必须外部打开。
    pub too_large: bool,
}

/// 预览服务。
pub struct OfficePreview {
    runner: Arc<dyn CommandRunner>,
    platform: HostPlatform,
    thumbnail_dir: PathBuf,
}

impl OfficePreview {
    /// 用当前平台与默认临时目录构造。
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            platform: HostPlatform::current(),
            thumbnail_dir: std::env::temp_dir().join("melody-agents-preview"),
        }
    }

    /// 指定平台构造（测试用）。
    pub fn with_platform(runner: Arc<dyn CommandRunner>, platform: HostPlatform) -> Self {
        Self {
            runner,
            platform,
            thumbnail_dir: std::env::temp_dir().join("melody-agents-preview"),
        }
    }

    /// 指定缩略图目录。
    pub fn with_thumbnail_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.thumbnail_dir = dir.into();
        self
    }

    /// 平台。
    pub fn platform(&self) -> HostPlatform {
        self.platform
    }

    /// 生成预览计划（不执行任何命令）。
    pub fn plan(&self, path: &Path) -> PreviewPlan {
        let kind = PreviewKind::from_path(path);
        let too_large = std::fs::metadata(path)
            .map(|metadata| metadata.len() > MAX_INLINE_PREVIEW_BYTES)
            .unwrap_or(false);
        PreviewPlan {
            kind,
            thumbnail: self.predicted_thumbnail(path),
            open_command: self.open_command(path),
            too_large,
        }
    }

    /// 生成缩略图；非 macOS 返回 `Ok(None)`（交给系统关联）。
    pub fn generate_thumbnail(
        &self,
        path: &Path,
        out_dir: &Path,
    ) -> RuntimeResult<Option<PathBuf>> {
        if !path.is_file() {
            return Err(RuntimeError::missing(path));
        }
        if self.platform != HostPlatform::Macos {
            return Ok(None);
        }
        std::fs::create_dir_all(out_dir)?;
        let args = vec![
            "-t".to_string(),
            "-s".to_string(),
            THUMBNAIL_SIZE.to_string(),
            "-o".to_string(),
            out_dir.display().to_string(),
            path.display().to_string(),
        ];
        let output = self.runner.run("qlmanage", &args)?;
        if !output.success() {
            return Err(RuntimeError::Unsupported(format!(
                "qlmanage 生成缩略图失败（退出码 {}）：{}",
                output.status,
                output.stderr.trim()
            )));
        }
        let predicted = predicted_thumbnail_in(out_dir, path)?;
        if predicted.is_file() {
            Ok(Some(predicted))
        } else {
            Err(RuntimeError::Unsupported(format!(
                "qlmanage 返回成功但没有生成 `{}`",
                predicted.display()
            )))
        }
    }

    /// 用系统应用打开。
    pub fn open_external(&self, path: &Path) -> RuntimeResult<()> {
        if !path.exists() {
            return Err(RuntimeError::missing(path));
        }
        let command = self.open_command(path);
        let Some((program, args)) = command.split_first() else {
            return Err(RuntimeError::Unsupported("空的打开命令".to_string()));
        };
        let output = self.runner.run(program, args)?;
        if !output.success() {
            return Err(RuntimeError::Unsupported(format!(
                "打开 `{}` 失败（退出码 {}）：{}",
                path.display(),
                output.status,
                output.stderr.trim()
            )));
        }
        Ok(())
    }

    /// 平台对应的「系统打开」命令。
    pub fn open_command(&self, path: &Path) -> Vec<String> {
        let target = path.display().to_string();
        match self.platform {
            HostPlatform::Macos => vec!["open".to_string(), target],
            HostPlatform::Windows => vec![
                "cmd".to_string(),
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                target,
            ],
            HostPlatform::Linux => vec!["xdg-open".to_string(), target],
        }
    }

    fn predicted_thumbnail(&self, path: &Path) -> Option<PathBuf> {
        if self.platform != HostPlatform::Macos {
            return None;
        }
        predicted_thumbnail_in(&self.thumbnail_dir, path).ok()
    }
}

/// `qlmanage` 的输出命名规则：`<原文件名>.png`（含原扩展名）。
fn predicted_thumbnail_in(out_dir: &Path, path: &Path) -> RuntimeResult<PathBuf> {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return Err(RuntimeError::InvalidPath(format!(
            "无法从 `{}` 取得文件名",
            path.display()
        )));
    };
    Ok(out_dir.join(format!("{name}.png")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        status: i32,
        stderr: String,
        create_thumbnail: bool,
    }

    impl FakeRunner {
        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> RuntimeResult<CommandOutput> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push((program.to_string(), args.to_vec()));
            }
            if self.create_thumbnail {
                if let (Some(file), Some(out_dir)) =
                    (args.last(), args.get(args.len().saturating_sub(2)))
                {
                    let name = Path::new(file)
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("out");
                    let target = Path::new(out_dir).join(format!("{name}.png"));
                    let _ = std::fs::write(&target, b"png");
                }
            }
            Ok(CommandOutput {
                status: self.status,
                stdout: String::new(),
                stderr: self.stderr.clone(),
            })
        }
    }

    #[test]
    fn extension_recognition_covers_all_kinds() {
        assert_eq!(PreviewKind::from_path(Path::new("a.pdf")), PreviewKind::Pdf);
        assert_eq!(PreviewKind::from_path(Path::new("A.PDF")), PreviewKind::Pdf);
        assert_eq!(
            PreviewKind::from_path(Path::new("报告.docx")),
            PreviewKind::Office
        );
        assert_eq!(
            PreviewKind::from_path(Path::new("shot.PNG")),
            PreviewKind::Image
        );
        assert_eq!(
            PreviewKind::from_path(Path::new("notes.md")),
            PreviewKind::Text
        );
        assert_eq!(
            PreviewKind::from_path(Path::new("archive.bin")),
            PreviewKind::Unsupported
        );
        assert_eq!(
            PreviewKind::from_path(Path::new("no-extension")),
            PreviewKind::Unsupported
        );
        assert!(PreviewKind::Pdf.supports_inline());
        assert!(!PreviewKind::Office.supports_inline());
    }

    /// 拆开断言「打开命令的第二个参数就是目标路径本身」。
    ///
    /// `open_command` 里放的是 `path.display()` 的字符串，Windows 上的分隔符是 `\`
    /// （`/tmp/报告.pdf` 会变成 `\tmp\报告.pdf`），所以不能拿 `vec!["open", "/tmp/…"]`
    /// 这种字面量比：把那个字符串再交给 `Path::new` 解析回来比较，才是平台无关的语义断言。
    fn assert_opens_target(command: &[String], program: &str, target: &Path) {
        assert_eq!(
            command.len(),
            2,
            "打开命令应当只有程序名与目标路径：{command:?}"
        );
        assert_eq!(command[0], program);
        assert_eq!(Path::new(&command[1]), target);
    }

    #[test]
    fn macos_plan_points_at_qlmanage_thumbnail() -> Result<(), Box<dyn std::error::Error>> {
        let runner = Arc::new(FakeRunner::default());
        let preview = OfficePreview::with_platform(runner, HostPlatform::Macos)
            .with_thumbnail_dir("/tmp/thumbs");
        let target = Path::new("/tmp/报告.pdf");
        let plan = preview.plan(target);
        assert_eq!(plan.kind, PreviewKind::Pdf);
        assert_opens_target(&plan.open_command, "open", target);
        // 缩略图落在缩略图目录下，文件名保留原扩展名。
        assert_eq!(
            plan.thumbnail,
            Some(Path::new("/tmp/thumbs").join("报告.pdf.png"))
        );
        Ok(())
    }

    #[test]
    fn windows_and_linux_open_commands_are_platform_specific() {
        let runner = Arc::new(FakeRunner::default());
        let windows = OfficePreview::with_platform(runner.clone(), HostPlatform::Windows);
        // 反斜杠在 Unix 上只是普通文件名字符，这条字面量在两个平台都能原样往返。
        let target = Path::new("C:\\docs\\a.docx");
        assert_eq!(
            windows.plan(target).open_command,
            vec!["cmd", "/C", "start", "", "C:\\docs\\a.docx"]
        );
        assert!(windows.plan(target).thumbnail.is_none());

        let linux = OfficePreview::with_platform(runner, HostPlatform::Linux);
        let target = Path::new("/home/u/a.xlsx");
        assert_opens_target(&linux.plan(target).open_command, "xdg-open", target);
    }

    #[test]
    fn macos_thumbnail_invokes_qlmanage_with_expected_args(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let file = temp.path().join("报表.xlsx");
        std::fs::write(&file, b"data")?;
        let out_dir = temp.path().join("thumbs");
        let runner = Arc::new(FakeRunner {
            create_thumbnail: true,
            ..FakeRunner::default()
        });
        let preview = OfficePreview::with_platform(runner.clone(), HostPlatform::Macos);
        let produced = preview.generate_thumbnail(&file, &out_dir)?;
        let produced = produced.ok_or("macOS 必须产出缩略图路径")?;
        assert_eq!(produced, out_dir.join("报表.xlsx.png"));
        assert!(produced.is_file());

        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "qlmanage");
        assert_eq!(
            calls[0].1,
            vec![
                "-t".to_string(),
                "-s".to_string(),
                "1024".to_string(),
                "-o".to_string(),
                out_dir.display().to_string(),
                file.display().to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn non_macos_thumbnail_is_a_no_op() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let file = temp.path().join("a.pdf");
        std::fs::write(&file, b"pdf")?;
        let runner = Arc::new(FakeRunner::default());
        let preview = OfficePreview::with_platform(runner.clone(), HostPlatform::Windows);
        assert!(preview.generate_thumbnail(&file, temp.path())?.is_none());
        assert!(runner.calls().is_empty());
        Ok(())
    }

    #[test]
    fn thumbnail_failure_surfaces_stderr() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let file = temp.path().join("a.pdf");
        std::fs::write(&file, b"pdf")?;
        let runner = Arc::new(FakeRunner {
            status: 1,
            stderr: "qlmanage: 无法读取文件".to_string(),
            ..FakeRunner::default()
        });
        let preview = OfficePreview::with_platform(runner, HostPlatform::Macos);
        let error = preview
            .generate_thumbnail(&file, temp.path())
            .err()
            .ok_or("失败必须报错")?;
        assert!(error.to_string().contains("无法读取文件"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn open_external_checks_existence_and_exit_code() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let runner = Arc::new(FakeRunner::default());
        let preview = OfficePreview::with_platform(runner.clone(), HostPlatform::Macos);
        let missing = preview
            .open_external(&temp.path().join("nope.pdf"))
            .err()
            .ok_or("不存在的文件必须报错")?;
        assert!(missing.to_string().contains("路径不存在"));

        let file = temp.path().join("real.pdf");
        std::fs::write(&file, b"pdf")?;
        preview.open_external(&file)?;
        let calls = runner.calls();
        assert_eq!(calls[0].0, "open");
        assert_eq!(calls[0].1, vec![file.display().to_string()]);
        Ok(())
    }
}
