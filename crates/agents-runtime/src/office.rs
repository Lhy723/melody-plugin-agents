//! PDF / Office / 图片 / 文本的预览计划、应用内文本提取与系统打开。
//!
//! 三块能力：
//! 1. **预览计划**：识别扩展名 → [`PreviewKind`]，给出缩略图与系统打开命令；
//! 2. **应用内文本提取**（[`extract_content`]）：纯 Rust 解析 `.docx` / `.xlsx` /
//!    `.pptx` / `.pdf` 的文本层，产出 Markdown 或表格行 —— 不调任何外部命令，
//!    不依赖 Office/QuickLook，Linux/Windows/macOS 行为一致；多工作表的 xlsx 用
//!    [`extract_workbook`]（其它格式退化成一张「工作表 1」）；
//! 3. **系统打开 / 缩略图**：macOS 用 `qlmanage -t -s 1024 -o <临时目录> <文件>`，
//!    Windows 交给文件关联（`cmd /C start "" <文件>`），Linux 用 `xdg-open`。
//!
//! 所有外部命令都经过 [`CommandRunner`]，测试可以注入替身断言「方法/参数」，
//! 不真的启动 QuickLook。宿主目前没有 `image` 槽，缩略图只落盘、由 daemon
//! 决定怎么展示。
//!
//! # 提取边界（[`extract_content`]）
//!
//! - 只处理**新格式**：`.docx` / `.xlsx` / `.pptx`（OOXML zip）与带文本层的 `.pdf`；
//!   `.doc` / `.xls` / `.ppt` / OpenDocument / RTF 返回带说明的「不支持」结果，
//!   由 UI 引导用户走系统应用；
//! - 输入上限 50 MiB、输出上限 20 万字符，表格 200 行 × 12 列、PPT 100 页；
//! - 扫描版 PDF（没有文本层）返回明确提示而不是错误。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::error::{RuntimeError, RuntimeResult};

/// OOXML 的写入侧（新建 / 基础编辑 `.docx` / `.xlsx` / `.pptx`）。
///
/// 与读取侧对称：读写两侧共用同一套 zip + XML 边界，往返测试保证「写出去的文件
/// 一定能被读回来」。
pub mod write;

pub use write::{
    create_document, edit_document, OfficeDocument, OfficeEdit, OfficeSheet, OfficeSlide,
};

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

    /// 执行命令并把 `input` 写进子进程的标准输入（剪贴板工具用）。
    ///
    /// 默认实现返回「不支持」：只有真正需要 stdin 的调用方（`pbcopy` / `clip`
    /// / `xclip`）才依赖它，测试替身可以覆写成一个记录器。
    fn run_with_input(
        &self,
        program: &str,
        args: &[String],
        input: &[u8],
    ) -> RuntimeResult<CommandOutput> {
        let _ = (program, args, input);
        Err(RuntimeError::Unsupported(format!(
            "`{program}` 不支持标准输入"
        )))
    }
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

    fn run_with_input(
        &self,
        program: &str,
        args: &[String],
        input: &[u8],
    ) -> RuntimeResult<CommandOutput> {
        use std::io::Write;

        let mut child = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| {
                RuntimeError::Unsupported(format!("无法执行命令 `{program}`：{error}"))
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            // 工具提前退出（例如未知参数）会得到 EPIPE：这不是「写输入失败」，
            // 真正的结论由退出码与 stderr 给出，所以这里只把错误留在管道上。
            let _ = stdin.write_all(input);
        }
        let output = child.wait_with_output().map_err(|error| {
            RuntimeError::Unsupported(format!("等待命令 `{program}` 结束失败：{error}"))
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

// ── 应用内文本提取 ─────────────────────────────────────────────────────────

/// 单次应用内提取的输入上限（50 MiB）。
pub const MAX_EXTRACT_INPUT_BYTES: u64 = 50 * 1024 * 1024;

/// 单份文档的文本输出上限（字符数）。
pub const MAX_EXTRACT_CHARS: usize = 200_000;

/// 表格最多保留的行数（含表头）。
pub const MAX_TABLE_ROWS: usize = 200;

/// 表格最多保留的列数。
pub const MAX_TABLE_COLUMNS: usize = 12;

/// PPT 最多提取的页数。
pub const MAX_SLIDES: usize = 100;

/// 应用内提取的结构化结果。
///
/// 三种形态互斥地落在 `markdown` / `rows` 上：
/// - `docx` / `pptx` / `pdf` → `markdown`；
/// - `xlsx` → `rows`（首行是表头）；
/// - 不支持的格式 → 两者都是 `None`，只有 [`OfficeContent::note`] 说明原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeContent {
    /// 预览类型（`PreviewKind::Office` / `Pdf` / `Unsupported`）。
    pub kind: PreviewKind,
    /// 标题（文件名去掉扩展名）。
    pub title: String,
    /// Markdown 文本（段落/幻灯片/PDF 页合并而成）。
    pub markdown: Option<String>,
    /// 表格行（首行视为表头；每行列数一致）。
    pub rows: Option<Vec<Vec<String>>>,
    /// 一句人话说明：提取了多少、截断了什么、为什么没有内容。
    pub note: String,
}

/// 提取一个本地文件的可预览文本内容。
///
/// 纯 Rust、跨平台、**不调用任何外部命令**；只读文件，不创建临时文件。
pub fn extract_content(path: &Path) -> RuntimeResult<OfficeContent> {
    let kind = PreviewKind::from_path(path);
    let title = title_for(path);
    let metadata = std::fs::metadata(path).map_err(|_| RuntimeError::missing(path))?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidPath(format!(
            "不是文件：{}",
            path.display()
        )));
    }
    if metadata.len() > MAX_EXTRACT_INPUT_BYTES {
        return Err(RuntimeError::Unsupported(format!(
            "文件 `{}` 为 {} 字节，超过应用内提取上限 50 MiB；请用系统应用打开",
            path.display(),
            metadata.len()
        )));
    }

    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "docx" => extract_docx(path, title),
        "xlsx" => extract_xlsx(path, title),
        "pptx" => extract_pptx(path, title),
        "pdf" => extract_pdf(path, title),
        _ => Ok(OfficeContent {
            kind: if kind == PreviewKind::Office {
                PreviewKind::Office
            } else {
                PreviewKind::Unsupported
            },
            title,
            markdown: None,
            rows: None,
            note: unsupported_note(&extension),
        }),
    }
}

/// 不支持的格式给一句「为什么 + 怎么办」。
fn unsupported_note(extension: &str) -> String {
    match extension {
        "doc" | "xls" | "ppt" => format!(
            "旧版二进制 Office 格式（.{extension}）不支持应用内提取，请用系统应用打开；\
             另存为 .docx / .xlsx / .pptx 后即可内嵌预览"
        ),
        "odt" | "ods" | "odp" => {
            format!("OpenDocument 格式（.{extension}）暂不支持应用内提取，请用系统应用打开")
        }
        "rtf" => "RTF 暂不支持应用内提取，请用系统应用打开".to_string(),
        "" => "没有扩展名，无法判断格式；可以先用系统应用打开".to_string(),
        other => format!("不支持的预览格式 `.{other}`；可以先用系统应用打开"),
    }
}

/// 标题：文件名去掉扩展名（保留大小写与中文）。
fn title_for(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "未命名文档".to_string())
}

/// 打开 OOXML 压缩包（统一错误信息）。
fn open_ooxml(path: &Path, format: &str) -> RuntimeResult<ZipArchive<std::fs::File>> {
    let file = std::fs::File::open(path)?;
    ZipArchive::new(file).map_err(|error| {
        RuntimeError::Unsupported(format!(
            "不是有效的 .{format} 文件（`{}` 无法按 zip 读取）：{error}",
            path.display()
        ))
    })
}

/// 单个 XML 条目解压后的上限（64 MiB）。
///
/// 输入文件本身有 50 MiB 上限，但 zip 里的 XML 可以是高度压缩的（1 KiB 压出 1 MiB），
/// 所以按「解压后字节」再卡一道，避免一份构造过的文档把我们读爆内存。
const MAX_XML_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// 读一个 zip 条目为 UTF-8 字符串；条目不存在返回 `Ok(None)`。
fn read_zip_text(
    archive: &mut ZipArchive<std::fs::File>,
    name: &str,
) -> RuntimeResult<Option<String>> {
    match archive.by_name(name) {
        Ok(mut entry) => {
            let mut text = String::new();
            (&mut entry)
                .take(MAX_XML_ENTRY_BYTES + 1)
                .read_to_string(&mut text)?;
            if text.len() as u64 > MAX_XML_ENTRY_BYTES {
                return Err(RuntimeError::Unsupported(format!(
                    "`{name}` 解压后超过 64 MiB，已拒绝解析（文件可能是压缩炸弹）"
                )));
            }
            Ok(Some(text))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(error) => Err(RuntimeError::Zip(error)),
    }
}

/// `.docx`：读 `word/document.xml`，按 `<w:p>` 分段、`<w:t>` 收集文本。
fn extract_docx(path: &Path, title: String) -> RuntimeResult<OfficeContent> {
    let mut archive = open_ooxml(path, "docx")?;
    let xml = read_zip_text(&mut archive, "word/document.xml")?.ok_or_else(|| {
        RuntimeError::Unsupported(format!(
            "不是有效的 .docx：`{}` 缺少 word/document.xml",
            path.display()
        ))
    })?;
    let paragraphs = collect_ooxml_paragraphs(&xml, "t", "p")?;
    let markdown = paragraphs
        .iter()
        .map(|paragraph| paragraph.trim())
        .filter(|paragraph| !paragraph.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if markdown.trim().is_empty() {
        return Ok(OfficeContent {
            kind: PreviewKind::Office,
            title,
            markdown: None,
            rows: None,
            note: "文档里没有可提取的文本（可能全是图片或图形），请用系统应用打开".to_string(),
        });
    }
    let (markdown, truncated) = clamp_chars(markdown);
    let note = if truncated {
        format!(
            "已提取 {MAX_EXTRACT_CHARS} 字符（达到上限，后续内容已截断）；共 {} 个段落",
            paragraphs.len()
        )
    } else {
        format!("已提取 {} 个段落", paragraphs.len())
    };
    Ok(OfficeContent {
        kind: PreviewKind::Office,
        title,
        markdown: Some(markdown),
        rows: None,
        note,
    })
}

/// `.pptx`：按 `ppt/slides/slideN.xml` 的序号顺序提取 `<a:t>`，每页一段。
fn extract_pptx(path: &Path, title: String) -> RuntimeResult<OfficeContent> {
    let mut archive = open_ooxml(path, "pptx")?;
    let mut slides: Vec<(u32, String)> = Vec::new();
    for name in archive.file_names() {
        if let Some(index) = slide_index(name) {
            slides.push((index, name.to_string()));
        }
    }
    if slides.is_empty() {
        return Err(RuntimeError::Unsupported(format!(
            "不是有效的 .pptx：`{}` 没有 ppt/slides/slideN.xml",
            path.display()
        )));
    }
    slides.sort_by_key(|(index, _)| *index);

    let total = slides.len();
    let mut sections: Vec<String> = Vec::new();
    for (position, (index, name)) in slides.iter().take(MAX_SLIDES).enumerate() {
        let xml = read_zip_text(&mut archive, name)?.ok_or_else(|| {
            RuntimeError::Unsupported(format!("读取幻灯片 `{name}` 失败（条目消失）"))
        })?;
        let paragraphs = collect_ooxml_paragraphs(&xml, "t", "p")?;
        let text = paragraphs
            .iter()
            .map(|paragraph| paragraph.trim())
            .filter(|paragraph| !paragraph.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        // 页码用文件里的真实序号，不因缺页而跳号。
        let page = (*index).max(position as u32 + 1);
        if text.is_empty() {
            sections.push(format!("## 第 {page} 页\n\n（这一页没有文本）"));
        } else {
            sections.push(format!("## 第 {page} 页\n\n{text}"));
        }
    }
    let markdown = sections.join("\n\n");
    let (markdown, truncated) = clamp_chars(markdown);
    let mut note = format!("共 {total} 页，已提取 {} 页", total.min(MAX_SLIDES));
    if total > MAX_SLIDES {
        note.push_str(&format!("；超过 {MAX_SLIDES} 页的部分已截断"));
    }
    if truncated {
        note.push_str(&format!("；文本超过 {MAX_EXTRACT_CHARS} 字符，已截断"));
    }
    Ok(OfficeContent {
        kind: PreviewKind::Office,
        title,
        markdown: Some(markdown),
        rows: None,
        note,
    })
}

/// 从 `ppt/slides/slide12.xml` 里取出 12。
fn slide_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("ppt/slides/slide")?;
    let digits = rest.strip_suffix(".xml")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// `.xlsx`：读共享字符串 + `sheet1.xml`，输出等宽表格行。
fn extract_xlsx(path: &Path, title: String) -> RuntimeResult<OfficeContent> {
    let mut archive = open_ooxml(path, "xlsx")?;
    let shared = match read_zip_text(&mut archive, "xl/sharedStrings.xml")? {
        Some(xml) => parse_shared_strings(&xml)?,
        None => Vec::new(),
    };
    let sheet = read_zip_text(&mut archive, "xl/worksheets/sheet1.xml")?.ok_or_else(|| {
        RuntimeError::Unsupported(format!(
            "不是有效的 .xlsx：`{}` 缺少 xl/worksheets/sheet1.xml",
            path.display()
        ))
    })?;
    let parsed = parse_sheet(&sheet, &shared)?;

    if parsed.rows.is_empty() {
        return Ok(OfficeContent {
            kind: PreviewKind::Office,
            title,
            markdown: None,
            rows: None,
            note: "工作表里没有可读取的单元格".to_string(),
        });
    }
    let mut note = format!(
        "共 {} 行 × {} 列（首行为表头）",
        parsed.total_rows, parsed.total_columns
    );
    if parsed.rows_truncated {
        note.push_str(&format!("；只保留前 {MAX_TABLE_ROWS} 行"));
    }
    if parsed.columns_truncated {
        note.push_str(&format!("；只保留前 {MAX_TABLE_COLUMNS} 列"));
    }
    Ok(OfficeContent {
        kind: PreviewKind::Office,
        title,
        markdown: None,
        rows: Some(parsed.rows),
        note,
    })
}

// ── 多工作表（xlsx）──────────────────────────────────────────────────────

/// 一个工作簿最多提取的工作表数量。
pub const MAX_WORKBOOK_SHEETS: usize = 32;

/// 单个工作表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetContent {
    /// 工作表名（xlsx 里 `<sheet name="…">` 的原文；非 xlsx 固定「工作表 1」）。
    pub name: String,
    /// 行列数据（首行通常是表头；每行列数一致）。
    pub rows: Vec<Vec<String>>,
}

/// 一个工作簿的提取结果。
///
/// xlsx 按 `workbook.xml` 声明的工作表顺序逐个提取；docx / pptx / pdf 只有一张
/// 「工作表 1」（正文按行拆成单列），这样 UI 用同一张表格就能预览所有格式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkbookContent {
    /// 工作表列表（顺序与文件里一致；最多 [`MAX_WORKBOOK_SHEETS`] 个）。
    pub sheets: Vec<SheetContent>,
    /// 人话说明：提取了几个表、截断了什么。
    pub note: String,
}

/// 提取一个本地文件的**全部工作表**。
///
/// 与 [`extract_content`] 相同的输入边界（纯 Rust、不调外部命令、50 MiB 上限）；
/// 区别只是 xlsx 不再只看 `sheet1.xml`，而是顺着
/// `xl/workbook.xml` → `xl/_rels/workbook.xml.rels` 的映射逐表提取。
pub fn extract_workbook(path: &Path) -> RuntimeResult<WorkbookContent> {
    let metadata = std::fs::metadata(path).map_err(|_| RuntimeError::missing(path))?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidPath(format!(
            "不是文件：{}",
            path.display()
        )));
    }
    if metadata.len() > MAX_EXTRACT_INPUT_BYTES {
        return Err(RuntimeError::Unsupported(format!(
            "文件 `{}` 为 {} 字节，超过应用内提取上限 50 MiB；请用系统应用打开",
            path.display(),
            metadata.len()
        )));
    }

    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension == "xlsx" {
        return extract_xlsx_workbook(path);
    }

    // 非 xlsx：复用单文档提取，把 markdown 按行摊成一张单列表。
    let content = extract_content(path)?;
    let mut rows = match content.rows {
        Some(rows) => rows,
        None => markdown_rows(content.markdown.as_deref().unwrap_or_default()),
    };
    let mut note = content.note;
    if rows.len() >= MAX_TABLE_ROWS && !note.contains("只保留前 200 行") {
        rows.truncate(MAX_TABLE_ROWS);
        note.push_str(&format!("；正文按行拆成单列，只保留前 {MAX_TABLE_ROWS} 行"));
    }
    if rows.iter().all(Vec::is_empty) {
        rows.clear();
    }
    Ok(WorkbookContent {
        sheets: vec![SheetContent {
            name: "工作表 1".to_string(),
            rows,
        }],
        note,
    })
}

/// 把 markdown 正文摊成「一行一条」的单列表（跳过空行）。
fn markdown_rows(markdown: &str) -> Vec<Vec<String>> {
    markdown
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(MAX_TABLE_ROWS)
        .map(|line| vec![line.to_string()])
        .collect()
}

/// xlsx：按 workbook.xml 声明顺序提取全部工作表。
fn extract_xlsx_workbook(path: &Path) -> RuntimeResult<WorkbookContent> {
    let mut archive = open_ooxml(path, "xlsx")?;
    let shared = match read_zip_text(&mut archive, "xl/sharedStrings.xml")? {
        Some(xml) => parse_shared_strings(&xml)?,
        None => Vec::new(),
    };
    let workbook = read_zip_text(&mut archive, "xl/workbook.xml")?;
    let relationships = match read_zip_text(&mut archive, "xl/_rels/workbook.xml.rels")? {
        Some(xml) => parse_workbook_relationships(&xml)?,
        None => BTreeMap::new(),
    };

    let mut notes: Vec<String> = Vec::new();
    // (显示名, zip 内路径)
    let mut plan: Vec<(String, String)> = Vec::new();
    let mut declared_total = 0usize;
    if let Some(xml) = workbook.as_deref() {
        let declared = parse_workbook_sheets(xml)?;
        declared_total = declared.len();
        for (position, (name, relationship)) in declared.into_iter().enumerate() {
            // 关系表缺失时按「第 N 个表 = worksheets/sheetN.xml」兜底（绝大多数导出工具如此）。
            let fallback = format!("xl/worksheets/sheet{}.xml", position + 1);
            let target = relationship
                .as_deref()
                .and_then(|id| relationships.get(id))
                .and_then(|target| resolve_sheet_target(target))
                .unwrap_or(fallback);
            plan.push((name, target));
        }
    }
    if plan.is_empty() {
        let discovered = discover_sheet_files(&archive);
        if discovered.is_empty() {
            return Err(RuntimeError::Unsupported(format!(
                "不是有效的 .xlsx：`{}` 里没有工作表（缺少 xl/workbook.xml 与 xl/worksheets/sheetN.xml）",
                path.display()
            )));
        }
        declared_total = discovered.len();
        notes.push("缺少 workbook.xml 的工作表清单，已按 sheetN.xml 文件名顺序提取".to_string());
        plan = discovered;
    }

    let mut sheets: Vec<SheetContent> = Vec::new();
    for (name, target) in plan.iter().take(MAX_WORKBOOK_SHEETS) {
        let Some(xml) = read_zip_text(&mut archive, target)? else {
            notes.push(format!("「{name}」的 XML（`{target}`）不存在，已跳过"));
            continue;
        };
        let parsed = parse_sheet(&xml, &shared)?;
        if parsed.rows_truncated {
            notes.push(format!("「{name}」只保留前 {MAX_TABLE_ROWS} 行"));
        }
        if parsed.columns_truncated {
            notes.push(format!("「{name}」只保留前 {MAX_TABLE_COLUMNS} 列"));
        }
        sheets.push(SheetContent {
            name: name.clone(),
            rows: parsed.rows,
        });
    }

    let mut note = format!(
        "共 {declared_total} 个工作表，已提取 {} 个（每个工作表最多 {MAX_TABLE_ROWS} 行 × {MAX_TABLE_COLUMNS} 列）",
        sheets.len()
    );
    if declared_total > MAX_WORKBOOK_SHEETS {
        note.push_str(&format!(
            "；超过 {MAX_WORKBOOK_SHEETS} 个工作表的部分已跳过"
        ));
    }
    if !notes.is_empty() {
        note.push('；');
        note.push_str(&notes.join("；"));
    }
    Ok(WorkbookContent { sheets, note })
}

/// 读 `xl/workbook.xml` 的 `<sheet name="…" r:id="…">` 列表（保持文件里的顺序）。
fn parse_workbook_sheets(xml: &str) -> RuntimeResult<Vec<(String, Option<String>)>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut sheets: Vec<(String, Option<String>)> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                let name = event.local_name();
                if name.as_ref() != "sheet" {
                    continue;
                }
                let mut title = String::new();
                let mut relationship = None;
                for attribute in event.attributes().flatten() {
                    match attribute.key.local_name().as_ref() {
                        "name" => title = attribute.value.to_string(),
                        // `r:id` 的本地名是 `id`，和 `sheetId` 不冲突。
                        "id" => relationship = Some(attribute.value.to_string()),
                        _ => {}
                    }
                }
                if title.trim().is_empty() {
                    title = format!("工作表 {}", sheets.len() + 1);
                }
                sheets.push((title, relationship));
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(RuntimeError::Unsupported(format!(
                    "workbook.xml 解析失败：{error}"
                )));
            }
        }
    }
    Ok(sheets)
}

/// 读 `xl/_rels/workbook.xml.rels`：`rId` → `Target`。
fn parse_workbook_relationships(xml: &str) -> RuntimeResult<BTreeMap<String, String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut relationships: BTreeMap<String, String> = BTreeMap::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                let name = event.local_name();
                if name.as_ref() != "Relationship" {
                    continue;
                }
                let mut id = None;
                let mut target = None;
                for attribute in event.attributes().flatten() {
                    match attribute.key.local_name().as_ref() {
                        "Id" => id = Some(attribute.value.to_string()),
                        "Target" => target = Some(attribute.value.to_string()),
                        _ => {}
                    }
                }
                if let (Some(id), Some(target)) = (id, target) {
                    relationships.insert(id, target);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(RuntimeError::Unsupported(format!(
                    "workbook.xml.rels 解析失败：{error}"
                )));
            }
        }
    }
    Ok(relationships)
}

/// 把关系里的 `Target` 解析成 zip 内的绝对条目名（zip 里没有工作目录，统一成 `xl/…`）。
fn resolve_sheet_target(target: &str) -> Option<String> {
    let trimmed = target.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }
    let joined = if let Some(rest) = trimmed.strip_prefix('/') {
        rest.to_string()
    } else if trimmed.starts_with("xl/") {
        trimmed
    } else {
        format!("xl/{trimmed}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 没有 workbook.xml 时：按 `xl/worksheets/sheetN.xml` 的序号排序兜底。
fn discover_sheet_files(archive: &ZipArchive<std::fs::File>) -> Vec<(String, String)> {
    let mut found: Vec<(u32, String)> = archive
        .file_names()
        .filter_map(|name| sheet_file_index(name).map(|index| (index, name.to_string())))
        .collect();
    found.sort_by_key(|(index, _)| *index);
    found
        .into_iter()
        .map(|(index, name)| (format!("工作表 {index}"), name))
        .collect()
}

/// 从 `xl/worksheets/sheet12.xml` 里取出 12。
fn sheet_file_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("xl/worksheets/sheet")?;
    let digits = rest.strip_suffix(".xml")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// `.pdf`：用 `lopdf` 提取文本层；扫描件没有文本层时返回说明而不是错误。
fn extract_pdf(path: &Path, title: String) -> RuntimeResult<OfficeContent> {
    let bytes = std::fs::read(path)?;
    let document = lopdf::Document::load_mem(&bytes).map_err(|error| {
        RuntimeError::Unsupported(format!("无法解析 PDF `{}`：{error}", path.display()))
    })?;
    let page_numbers: Vec<u32> = document.get_pages().keys().copied().collect();
    if page_numbers.is_empty() {
        return Ok(OfficeContent {
            kind: PreviewKind::Pdf,
            title,
            markdown: None,
            rows: None,
            note: "这个 PDF 没有页面".to_string(),
        });
    }
    let page_count = page_numbers.len();
    let text = document.extract_text(&page_numbers).map_err(|error| {
        RuntimeError::Unsupported(format!(
            "PDF `{}` 的文本层提取失败：{error}",
            path.display()
        ))
    })?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    if text.is_empty() {
        return Ok(OfficeContent {
            kind: PreviewKind::Pdf,
            title,
            markdown: None,
            rows: None,
            note: format!(
                "这个 PDF（{page_count} 页）没有可提取的文本层，可能是扫描件；\
                 请用系统应用打开，或先用 OCR 工具转换"
            ),
        });
    }
    let (markdown, truncated) = clamp_chars(text.to_string());
    let mut note = format!("共 {page_count} 页，已提取文本层");
    if truncated {
        note.push_str(&format!("；文本超过 {MAX_EXTRACT_CHARS} 字符，已截断"));
    }
    Ok(OfficeContent {
        kind: PreviewKind::Pdf,
        title,
        markdown: Some(markdown),
        rows: None,
        note,
    })
}

/// 按字符截断到 [`MAX_EXTRACT_CHARS`]。
fn clamp_chars(text: String) -> (String, bool) {
    if text.chars().count() <= MAX_EXTRACT_CHARS {
        return (text, false);
    }
    let mut clamped: String = text.chars().take(MAX_EXTRACT_CHARS).collect();
    clamped.push_str("\n\n…（内容过长，已截断）");
    (clamped, true)
}

/// 收集 OOXML 里「按段落组织」的文本（docx 的 `w:t`/`w:p`、pptx 的 `a:t`/`a:p`）。
///
/// 只认本地名（忽略命名空间前缀），因此 `w:t` / `a:t` / 任意前缀的 `t` 都能命中。
fn collect_ooxml_paragraphs(
    xml: &str,
    text_element: &str,
    paragraph_element: &str,
) -> RuntimeResult<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name();
                let name = name.as_ref();
                if name == paragraph_element {
                    current.clear();
                } else if name == text_element {
                    in_text = true;
                } else if name == "tab" {
                    current.push('\t');
                } else if name == "br" || name == "cr" {
                    current.push('\n');
                }
            }
            Ok(Event::Empty(event)) => {
                let name = event.local_name();
                let name = name.as_ref();
                if name == "tab" {
                    current.push('\t');
                } else if name == "br" || name == "cr" {
                    current.push('\n');
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                let name = name.as_ref();
                if name == text_element {
                    in_text = false;
                } else if name == paragraph_element {
                    paragraphs.push(current.trim_end().to_string());
                    current.clear();
                }
            }
            Ok(Event::Text(event)) => {
                if in_text {
                    current.push_str(event.as_ref());
                }
            }
            Ok(Event::CData(event)) => {
                if in_text {
                    current.push_str(event.as_ref());
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if in_text {
                    current.push_str(&resolve_reference(&event));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(RuntimeError::Unsupported(format!(
                    "OOXML 文本解析失败：{error}"
                )));
            }
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    Ok(paragraphs)
}

/// 解析 `&amp;` / `&#65;` 这类引用。
fn resolve_reference(reference: &quick_xml::events::BytesRef<'_>) -> String {
    if let Ok(Some(character)) = reference.resolve_char_ref() {
        return character.to_string();
    }
    match reference.as_ref() {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        // 未知实体不展开（保留为空），避免把占位符当成正文。
        _ => String::new(),
    }
}

/// 是否只由数字组成（`<v>` 里的整数）。
fn parse_index(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    trimmed.parse().ok()
}

/// `xl/sharedStrings.xml` → 按顺序的字符串表。
fn parse_shared_strings(xml: &str) -> RuntimeResult<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut strings: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_item = false;
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    "si" => {
                        in_item = true;
                        current.clear();
                    }
                    "t" => in_text = true,
                    _ => {}
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    "t" => in_text = false,
                    "si" => {
                        strings.push(std::mem::take(&mut current));
                        in_item = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(event)) => {
                if in_item && in_text {
                    current.push_str(event.as_ref());
                }
            }
            Ok(Event::CData(event)) => {
                if in_item && in_text {
                    current.push_str(event.as_ref());
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if in_item && in_text {
                    current.push_str(&resolve_reference(&event));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(RuntimeError::Unsupported(format!(
                    "共享字符串表（sharedStrings.xml）解析失败：{error}"
                )));
            }
        }
    }
    Ok(strings)
}

/// `sheet1.xml` 的解析结果。
struct SheetData {
    rows: Vec<Vec<String>>,
    total_rows: usize,
    total_columns: usize,
    rows_truncated: bool,
    columns_truncated: bool,
}

/// 一行里解析出的单元格。
struct ParsedCell {
    column: usize,
    value: String,
}

/// 解析工作表：`A1` 引用、共享字符串（`t="s"`）、内联字符串（`t="inlineStr"`）。
fn parse_sheet(xml: &str, shared: &[String]) -> RuntimeResult<SheetData> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut rows: BTreeMap<usize, Vec<ParsedCell>> = BTreeMap::new();
    let mut max_row = 0usize;
    let mut max_column = 0usize;
    let mut next_column = 1usize;

    let mut reference: Option<String> = None;
    let mut cell_type: Option<String> = None;
    let mut value = String::new();
    let mut inline = String::new();
    let mut in_value = false;
    let mut in_inline_text = false;
    let mut current_row = 1usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    // `<row r="3">` 给出当前行号，并让「没有 r 属性的单元格」
                    // 从这一行的第一列重新开始计数。
                    "row" => {
                        let mut row_number = None;
                        for attribute in event.attributes().flatten() {
                            if attribute.key.local_name().as_ref() == "r" {
                                row_number = parse_index(&attribute.value);
                            }
                        }
                        if let Some(number) = row_number {
                            current_row = number;
                        }
                        next_column = 1;
                    }
                    "c" => {
                        reference = None;
                        cell_type = None;
                        value.clear();
                        inline.clear();
                        for attribute in event.attributes().flatten() {
                            let key = attribute.key.local_name();
                            match key.as_ref() {
                                "r" => reference = Some(attribute.value.to_string()),
                                "t" => cell_type = Some(attribute.value.to_string()),
                                _ => {}
                            }
                        }
                    }
                    "v" => in_value = true,
                    "t" => in_inline_text = true,
                    _ => {}
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                match name.as_ref() {
                    "v" => in_value = false,
                    "t" => in_inline_text = false,
                    "c" => {
                        let (row, column) = reference
                            .as_deref()
                            .and_then(cell_position)
                            .unwrap_or((current_row, next_column));
                        current_row = row;
                        next_column = column + 1;
                        max_row = max_row.max(row);
                        max_column = max_column.max(column);
                        let text = match cell_type.as_deref() {
                            Some("s") => parse_index(&value)
                                .and_then(|index| shared.get(index).cloned())
                                .unwrap_or_default(),
                            Some("inlineStr") => std::mem::take(&mut inline),
                            // 布尔与错误值原样显示，数字保留原始字符串（不做精度改写）。
                            _ => std::mem::take(&mut value),
                        };
                        if !text.trim().is_empty() {
                            rows.entry(row).or_default().push(ParsedCell {
                                column,
                                value: text,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(event)) => {
                if in_value {
                    value.push_str(event.as_ref());
                } else if in_inline_text {
                    inline.push_str(event.as_ref());
                }
            }
            Ok(Event::CData(event)) => {
                if in_value {
                    value.push_str(event.as_ref());
                } else if in_inline_text {
                    inline.push_str(event.as_ref());
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if in_value || in_inline_text {
                    let text = resolve_reference(&event);
                    if in_value {
                        value.push_str(&text);
                    } else {
                        inline.push_str(&text);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(RuntimeError::Unsupported(format!(
                    "工作表（sheet1.xml）解析失败：{error}"
                )));
            }
        }
    }

    let rows_truncated = max_row > MAX_TABLE_ROWS;
    let columns_truncated = max_column > MAX_TABLE_COLUMNS;
    let width = max_column.min(MAX_TABLE_COLUMNS);
    let mut table: Vec<Vec<String>> = Vec::new();
    for (_, mut cells) in rows.into_iter().take(MAX_TABLE_ROWS) {
        let mut line = vec![String::new(); width];
        cells.sort_by_key(|cell| cell.column);
        for cell in cells {
            if cell.column == 0 || cell.column > width {
                continue;
            }
            line[cell.column - 1] = cell.value;
        }
        table.push(line);
    }
    Ok(SheetData {
        rows: table,
        total_rows: max_row,
        total_columns: max_column,
        rows_truncated,
        columns_truncated,
    })
}

/// `A1` / `B2` / `AA10` → `(行, 列)`，都是 1 基。
fn cell_position(reference: &str) -> Option<(usize, usize)> {
    let mut column = 0usize;
    let mut row = 0usize;
    let mut seen_digit = false;
    for character in reference.chars() {
        if character.is_ascii_alphabetic() && !seen_digit {
            column = column
                .checked_mul(26)?
                .checked_add(usize::from(character.to_ascii_uppercase() as u8 - b'A' + 1))?;
        } else if character.is_ascii_digit() {
            seen_digit = true;
            row = row
                .checked_mul(10)?
                .checked_add(usize::from(character as u8 - b'0'))?;
        } else {
            return None;
        }
    }
    if column == 0 || row == 0 {
        return None;
    }
    Some((row, column))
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

    // ── 应用内文本提取 ─────────────────────────────────────────────────────

    use std::io::Write as _;

    /// 用给定条目写一个 zip（测试夹具的 .docx/.xlsx/.pptx 都是 zip）。
    fn write_zip(path: &Path, entries: &[(&str, &str)]) -> Result<(), Box<dyn std::error::Error>> {
        let file = std::fs::File::create(path)?;
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in entries {
            writer.start_file(*name, options)?;
            writer.write_all(content.as_bytes())?;
        }
        writer.finish()?;
        Ok(())
    }

    const DOCX_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>项目周报</w:t></w:r></w:p>
    <w:p><w:r><w:t xml:space="preserve">第一段</w:t></w:r><w:r><w:t>接着写</w:t></w:r></w:p>
    <w:p><w:r><w:t>含有 &amp; 转义 &lt;尖括号&gt;</w:t></w:r></w:p>
  </w:body>
</w:document>"#;

    #[test]
    fn docx_extracts_paragraphs_and_entities() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("周报.docx");
        write_zip(&path, &[("word/document.xml", DOCX_XML)])?;

        let content = extract_content(&path)?;
        assert_eq!(content.kind, PreviewKind::Office);
        assert_eq!(content.title, "周报");
        let markdown = content.markdown.ok_or("docx 必须产出 markdown")?;
        assert!(markdown.contains("项目周报"), "{markdown}");
        // 同一段里的多个 run 拼在一起，段与段之间空行分隔。
        assert!(markdown.contains("第一段接着写"), "{markdown}");
        assert!(
            markdown.contains("含有 & 转义 <尖括号>"),
            "实体必须还原：{markdown}"
        );
        assert!(markdown.contains("\n\n"), "段落之间应有空行：{markdown}");
        assert!(content.note.contains("3 个段落"), "{}", content.note);
        Ok(())
    }

    #[test]
    fn docx_rejects_broken_or_incomplete_archives() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let broken = temp.path().join("broken.docx");
        std::fs::write(&broken, b"this is not a zip")?;
        let error = extract_content(&broken).err().ok_or("坏 zip 必须报错")?;
        assert!(error.to_string().contains("不是有效的 .docx"), "{error}");

        let incomplete = temp.path().join("incomplete.docx");
        write_zip(&incomplete, &[("word/styles.xml", "<styles/>")])?;
        let error = extract_content(&incomplete)
            .err()
            .ok_or("缺少 document.xml 必须报错")?;
        assert!(error.to_string().contains("word/document.xml"), "{error}");
        Ok(())
    }

    const SHARED_STRINGS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>姓名</t></si>
  <si><t>年龄</t></si>
  <si><r><t>张</t></r><r><t>三</t></r></si>
</sst>"#;

    const SHEET_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="B1" t="s"><v>1</v></c>
    </row>
    <row r="2">
      <c r="A2" t="s"><v>2</v></c>
      <c r="B2"><v>30</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>李四</t></is></c>
      <c r="C3" t="inlineStr"><is><t>备注 &amp; 说明</t></is></c>
    </row>
  </sheetData>
</worksheet>"#;

    #[test]
    fn xlsx_extracts_shared_inline_and_numeric_cells() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("表格.xlsx");
        write_zip(
            &path,
            &[
                ("xl/sharedStrings.xml", SHARED_STRINGS_XML),
                ("xl/worksheets/sheet1.xml", SHEET_XML),
            ],
        )?;

        let content = extract_content(&path)?;
        let rows = content.rows.ok_or("xlsx 必须产出 rows")?;
        assert_eq!(
            rows,
            vec![
                vec!["姓名".to_string(), "年龄".to_string(), String::new()],
                vec!["张三".to_string(), "30".to_string(), String::new()],
                vec!["李四".to_string(), String::new(), "备注 & 说明".to_string()],
            ],
            "共享字符串 / 数字 / 内联字符串都要按 A1 引用落位"
        );
        assert!(content.note.contains("3 行 × 3 列"), "{}", content.note);
        assert!(content.markdown.is_none());
        Ok(())
    }

    #[test]
    fn xlsx_truncates_rows_and_columns_with_note() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("大表.xlsx");
        let mut sheet = String::from(r#"<?xml version="1.0"?><worksheet><sheetData>"#);
        for row in 1..=(MAX_TABLE_ROWS + 5) {
            sheet.push_str(&format!("<row r=\"{row}\">"));
            for column in 1..=(MAX_TABLE_COLUMNS + 2) {
                sheet.push_str(&format!(
                    "<c r=\"{}{}\"><v>{}</v></c>",
                    column_name(column),
                    row,
                    row * column
                ));
            }
            sheet.push_str("</row>");
        }
        sheet.push_str("</sheetData></worksheet>");
        write_zip(&path, &[("xl/worksheets/sheet1.xml", &sheet)])?;

        let content = extract_content(&path)?;
        let rows = content.rows.ok_or("大表也必须产出 rows")?;
        assert_eq!(rows.len(), MAX_TABLE_ROWS);
        assert_eq!(rows[0].len(), MAX_TABLE_COLUMNS);
        assert!(content.note.contains("只保留前 200 行"), "{}", content.note);
        assert!(content.note.contains("只保留前 12 列"), "{}", content.note);
        Ok(())
    }

    /// 列号 → Excel 字母（1 → A，27 → AA）。
    fn column_name(mut column: usize) -> String {
        let mut name = String::new();
        while column > 0 {
            let remainder = (column - 1) % 26;
            name.insert(0, char::from(b'A' + remainder as u8));
            column = (column - 1) / 26;
        }
        name
    }

    fn slide_xml(lines: &[&str]) -> String {
        let paragraphs: String = lines
            .iter()
            .map(|line| format!("<a:p><a:r><a:t>{line}</a:t></a:r></a:p>"))
            .collect();
        format!(
            r#"<?xml version="1.0"?><p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody>{paragraphs}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
        )
    }

    #[test]
    fn pptx_extracts_slides_in_numeric_order() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("汇报.pptx");
        let slide_one = slide_xml(&["季度目标", "增长 20%"]);
        let slide_two = slide_xml(&["结尾页"]);
        // 故意用 10 与 2：字符串排序会把 slide10 排到 slide2 前面。
        write_zip(
            &path,
            &[
                ("ppt/slides/slide10.xml", &slide_two),
                ("ppt/slides/slide2.xml", &slide_one),
            ],
        )?;

        let content = extract_content(&path)?;
        let markdown = content.markdown.ok_or("pptx 必须产出 markdown")?;
        assert!(markdown.contains("## 第 2 页"), "{markdown}");
        assert!(markdown.contains("季度目标"), "{markdown}");
        assert!(markdown.contains("增长 20%"), "{markdown}");
        assert!(markdown.contains("## 第 10 页"), "{markdown}");
        assert!(markdown.contains("结尾页"), "{markdown}");
        assert!(
            markdown.find("## 第 2 页") < markdown.find("## 第 10 页"),
            "必须按数字序号排序：{markdown}"
        );
        assert!(content.note.contains("共 2 页"), "{}", content.note);
        Ok(())
    }

    /// 构造一个带文本层的最小 PDF（Helvetica + Tj）。
    fn write_pdf_with_text(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        use lopdf::content::{Content, Operation};
        use lopdf::{dictionary, Document, Object, Stream};

        let mut document = Document::with_version("1.5");
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![72.into(), 720.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello PDF")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = document.add_object(Stream::new(dictionary! {}, content.encode()?));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        document.save(path)?;
        Ok(())
    }

    #[test]
    fn pdf_extracts_text_layer() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("报告.pdf");
        write_pdf_with_text(&path)?;

        let content = extract_content(&path)?;
        assert_eq!(content.kind, PreviewKind::Pdf);
        let markdown = content.markdown.ok_or("PDF 必须产出 markdown")?;
        assert!(markdown.contains("Hello PDF"), "{markdown}");
        assert!(content.note.contains("共 1 页"), "{}", content.note);
        Ok(())
    }

    #[test]
    fn oversized_files_are_rejected_before_reading() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("超大.docx");
        let file = std::fs::File::create(&path)?;
        // 稀疏文件：只改长度，不真的写 50 MiB。
        file.set_len(MAX_EXTRACT_INPUT_BYTES + 1)?;
        let error = extract_content(&path).err().ok_or("超大文件必须拒绝")?;
        assert!(error.to_string().contains("超过应用内提取上限"), "{error}");
        Ok(())
    }

    #[test]
    fn unsupported_extensions_return_a_note_not_an_error() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::TempDir::new()?;
        for (name, expected) in [
            ("旧文档.doc", "旧版二进制"),
            ("表格.xls", "旧版二进制"),
            ("演示.ppt", "旧版二进制"),
            ("说明.odt", "OpenDocument"),
            ("备注.rtf", "RTF"),
            ("未知.bin", "不支持的预览格式"),
        ] {
            let path = temp.path().join(name);
            std::fs::write(&path, b"x")?;
            let content = extract_content(&path)?;
            assert!(
                content.markdown.is_none() && content.rows.is_none(),
                "{name} 不应产出内容"
            );
            assert!(
                content.note.contains(expected),
                "{name} 的说明不对：{}",
                content.note
            );
        }
        // `.doc` 仍属于 Office 类型（UI 会显示「用系统应用打开」）。
        let path = temp.path().join("旧文档.doc");
        assert_eq!(extract_content(&path)?.kind, PreviewKind::Office);
        Ok(())
    }

    #[test]
    fn extraction_is_bounded_by_char_limit() {
        let text = "长".repeat(MAX_EXTRACT_CHARS + 10);
        let (clamped, truncated) = clamp_chars(text);
        assert!(truncated);
        assert!(clamped.ends_with("（内容过长，已截断）"));
        let length = clamped.chars().count();
        assert!(
            length > MAX_EXTRACT_CHARS && length <= MAX_EXTRACT_CHARS + 20,
            "截断后的长度应在上限附近：{length}"
        );
        let (short, truncated) = clamp_chars("短文本".to_string());
        assert!(!truncated);
        assert_eq!(short, "短文本");
    }

    #[test]
    fn cell_positions_parse_excel_references() {
        assert_eq!(cell_position("A1"), Some((1, 1)));
        assert_eq!(cell_position("B2"), Some((2, 2)));
        assert_eq!(cell_position("Z10"), Some((10, 26)));
        assert_eq!(cell_position("AA1"), Some((1, 27)));
        assert_eq!(cell_position("A"), None);
        assert_eq!(cell_position("1"), None);
        assert_eq!(cell_position("A1:B2"), None);
        assert_eq!(cell_position(""), None);
    }

    #[test]
    fn missing_file_is_reported() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let error = extract_content(&temp.path().join("nope.docx"))
            .err()
            .ok_or("不存在的文件必须报错")?;
        assert!(error.to_string().contains("路径不存在"), "{error}");
        Ok(())
    }

    // ── 多工作表 ───────────────────────────────────────────────────────────

    /// 同 [`write_zip`]，但接收拥有所有权的条目名（测试里要动态生成）。
    fn write_zip_owned(
        path: &Path,
        entries: &[(String, String)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let borrowed: Vec<(&str, &str)> = entries
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_str()))
            .collect();
        write_zip(path, &borrowed)
    }

    const WORKBOOK_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="一月" sheetId="1" r:id="rId1"/>
    <sheet name="汇总" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;

    /// 第二个表故意指向 `data2.xml`（不是 sheet2.xml），证明走的是关系映射。
    const WORKBOOK_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/data2.xml"/>
</Relationships>"#;

    const SHEET_TWO_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>项目</t></is></c>
      <c r="B1" t="inlineStr"><is><t>数值</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>合计</t></is></c>
      <c r="B2"><v>42</v></c>
    </row>
  </sheetData>
</worksheet>"#;

    fn two_sheet_workbook() -> Vec<(String, String)> {
        vec![
            (
                "xl/sharedStrings.xml".to_string(),
                SHARED_STRINGS_XML.to_string(),
            ),
            ("xl/workbook.xml".to_string(), WORKBOOK_XML.to_string()),
            (
                "xl/_rels/workbook.xml.rels".to_string(),
                WORKBOOK_RELS.to_string(),
            ),
            (
                "xl/worksheets/sheet1.xml".to_string(),
                SHEET_XML.to_string(),
            ),
            (
                "xl/worksheets/data2.xml".to_string(),
                SHEET_TWO_XML.to_string(),
            ),
        ]
    }

    #[test]
    fn workbook_reads_every_sheet_in_declared_order() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("多表.xlsx");
        write_zip_owned(&path, &two_sheet_workbook())?;

        let workbook = extract_workbook(&path)?;
        assert_eq!(workbook.sheets.len(), 2, "{}", workbook.note);
        assert_eq!(workbook.sheets[0].name, "一月");
        assert_eq!(
            workbook.sheets[0].rows,
            vec![
                vec!["姓名".to_string(), "年龄".to_string(), String::new()],
                vec!["张三".to_string(), "30".to_string(), String::new()],
                vec!["李四".to_string(), String::new(), "备注 & 说明".to_string()],
            ]
        );
        // 第二页来自关系表映射到的 data2.xml。
        assert_eq!(workbook.sheets[1].name, "汇总");
        assert_eq!(
            workbook.sheets[1].rows,
            vec![
                vec!["项目".to_string(), "数值".to_string()],
                vec!["合计".to_string(), "42".to_string()],
            ]
        );
        assert!(workbook.note.contains("共 2 个工作表"), "{}", workbook.note);
        assert!(workbook.note.contains("已提取 2 个"), "{}", workbook.note);

        // `extract_content` 的老行为不变：仍然只取 sheet1。
        let single = extract_content(&path)?;
        assert!(single.rows.is_some());
        assert!(single.note.contains("3 行 × 3 列"), "{}", single.note);
        Ok(())
    }

    #[test]
    fn workbook_falls_back_to_sheet_files_without_manifest(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let path = temp.path().join("无清单.xlsx");
        write_zip(
            &path,
            &[
                ("xl/worksheets/sheet10.xml", SHEET_TWO_XML),
                ("xl/worksheets/sheet2.xml", SHEET_XML),
            ],
        )?;

        let workbook = extract_workbook(&path)?;
        let names: Vec<&str> = workbook
            .sheets
            .iter()
            .map(|sheet| sheet.name.as_str())
            .collect();
        // 按数字序号排序：sheet2 在前、sheet10 在后（字符串排序会反过来）。
        assert_eq!(names, vec!["工作表 2", "工作表 10"]);
        assert!(
            workbook.note.contains("缺少 workbook.xml"),
            "{}",
            workbook.note
        );
        Ok(())
    }

    #[test]
    fn workbook_truncates_rows_and_sheet_count() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;

        // 单表超行：205 行只保留 200 行，并在 note 里点名是哪个表。
        let wide = temp.path().join("超行.xlsx");
        let mut tall_sheet = String::from(r#"<?xml version="1.0"?><worksheet><sheetData>"#);
        for row in 1..=205 {
            tall_sheet.push_str(&format!(
                "<row r=\"{row}\"><c r=\"A{row}\"><v>{row}</v></c></row>"
            ));
        }
        tall_sheet.push_str("</sheetData></worksheet>");
        write_zip_owned(
            &wide,
            &[
                ("xl/workbook.xml".to_string(), WORKBOOK_XML.to_string()),
                (
                    "xl/_rels/workbook.xml.rels".to_string(),
                    WORKBOOK_RELS.to_string(),
                ),
                ("xl/worksheets/sheet1.xml".to_string(), tall_sheet),
                (
                    "xl/worksheets/data2.xml".to_string(),
                    SHEET_TWO_XML.to_string(),
                ),
            ],
        )?;
        let workbook = extract_workbook(&wide)?;
        let january = workbook
            .sheets
            .iter()
            .find(|sheet| sheet.name == "一月")
            .ok_or("缺少一月")?;
        assert_eq!(january.rows.len(), MAX_TABLE_ROWS);
        assert!(
            workbook.note.contains("「一月」只保留前 200 行"),
            "{}",
            workbook.note
        );

        // 33 个工作表：只提取前 32 个。
        let many = temp.path().join("多表超限.xlsx");
        let mut workbook_xml = String::from(r#"<?xml version="1.0"?><workbook><sheets>"#);
        let mut rels = String::from(r#"<?xml version="1.0"?><Relationships>"#);
        let mut entries: Vec<(String, String)> = Vec::new();
        for index in 1..=33 {
            workbook_xml.push_str(&format!(
                r#"<sheet name="S{index}" sheetId="{index}" r:id="rId{index}"/>"#
            ));
            rels.push_str(&format!(
                r#"<Relationship Id="rId{index}" Target="worksheets/sheet{index}.xml"/>"#
            ));
            entries.push((
                format!("xl/worksheets/sheet{index}.xml"),
                format!(
                    r#"<?xml version="1.0"?><worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>数据{index}</t></is></c></row></sheetData></worksheet>"#
                ),
            ));
        }
        workbook_xml.push_str("</sheets></workbook>");
        rels.push_str("</Relationships>");
        entries.push(("xl/workbook.xml".to_string(), workbook_xml));
        entries.push(("xl/_rels/workbook.xml.rels".to_string(), rels));
        write_zip_owned(&many, &entries)?;

        let workbook = extract_workbook(&many)?;
        assert_eq!(workbook.sheets.len(), MAX_WORKBOOK_SHEETS);
        assert_eq!(workbook.sheets[0].name, "S1");
        assert!(
            workbook.note.contains("超过 32 个工作表"),
            "{}",
            workbook.note
        );
        Ok(())
    }

    #[test]
    fn workbook_rejects_broken_archives_and_sheet_less_books(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let broken = temp.path().join("broken.xlsx");
        std::fs::write(&broken, b"not a zip")?;
        let error = extract_workbook(&broken).err().ok_or("坏 zip 必须报错")?;
        assert!(error.to_string().contains("不是有效的 .xlsx"), "{error}");

        let empty = temp.path().join("empty.xlsx");
        write_zip(&empty, &[("xl/styles.xml", "<styles/>")])?;
        let error = extract_workbook(&empty).err().ok_or("没有工作表必须报错")?;
        assert!(error.to_string().contains("没有工作表"), "{error}");

        let missing = temp.path().join("nope.xlsx");
        let error = extract_workbook(&missing)
            .err()
            .ok_or("不存在的文件必须报错")?;
        assert!(error.to_string().contains("路径不存在"), "{error}");
        Ok(())
    }

    #[test]
    fn non_xlsx_documents_become_a_single_sheet() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::TempDir::new()?;
        let docx = temp.path().join("周报.docx");
        write_zip(&docx, &[("word/document.xml", DOCX_XML)])?;
        let workbook = extract_workbook(&docx)?;
        assert_eq!(workbook.sheets.len(), 1);
        assert_eq!(workbook.sheets[0].name, "工作表 1");
        assert_eq!(
            workbook.sheets[0].rows,
            vec![
                vec!["项目周报".to_string()],
                vec!["第一段接着写".to_string()],
                vec!["含有 & 转义 <尖括号>".to_string()],
            ]
        );
        assert!(workbook.note.contains("3 个段落"), "{}", workbook.note);

        // 不支持的老格式：仍然给一张空表 + 说明，UI 不用特判。
        let legacy = temp.path().join("旧文档.doc");
        std::fs::write(&legacy, b"x")?;
        let workbook = extract_workbook(&legacy)?;
        assert_eq!(workbook.sheets.len(), 1);
        assert_eq!(workbook.sheets[0].name, "工作表 1");
        assert!(workbook.sheets[0].rows.is_empty());
        assert!(workbook.note.contains("旧版二进制"), "{}", workbook.note);
        Ok(())
    }
}
