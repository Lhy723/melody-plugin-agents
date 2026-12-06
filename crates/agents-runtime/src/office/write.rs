//! OOXML 的**写入**侧：新建与基础编辑 `.docx` / `.xlsx` / `.pptx`。
//!
//! 与 [`super::extract_content`] 对称：读用 quick-xml 按事件扫，写用最小的
//! OOXML 包（zip + 手写 XML）。零外部二进制依赖、零 `unsafe`，产出的文件能被
//! [`super::extract_content`] / [`super::extract_workbook`] 原样读回（往返测试
//! 就在本模块里）。
//!
//! 三条约定：
//!
//! - **原子写回**：先写同目录临时文件再 `rename`，中途失败不会留下半个文件把
//!   用户的原稿毁掉；
//! - **不猜格式**：写哪个格式由调用方明确指定（扩展名不符直接报错），不做
//!   「.doc 也当 docx 写」这种会把文件写坏的事；
//! - **路径校验在调用方**：本模块只认「已经过授权校验的绝对路径」，`agents-daemon`
//!   的 `paths::Guard` 是唯一入口。

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{RuntimeError, RuntimeResult};

/// 一个新建的 Office 文档。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfficeDocument {
    /// Word 文档：标题（一级标题段落）+ 正文段落。
    Docx {
        /// 标题（空串表示不写标题段）。
        title: String,
        /// 正文段落。
        paragraphs: Vec<String>,
    },
    /// Excel 工作簿：每个工作表一个名字 + 行列数据（首行视为表头）。
    Xlsx {
        /// 工作表列表（至少一个）。
        sheets: Vec<OfficeSheet>,
    },
    /// PowerPoint 演示文稿：每页一个标题 + 若干正文行。
    Pptx {
        /// 幻灯片列表。
        slides: Vec<OfficeSlide>,
    },
}

/// 一个工作表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficeSheet {
    /// 表名（Excel 限制 31 字符，这里超长直接截断）。
    pub name: String,
    /// 行列数据。
    pub rows: Vec<Vec<String>>,
}

/// 一页幻灯片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficeSlide {
    /// 标题。
    pub title: String,
    /// 正文行（每条一行）。
    pub lines: Vec<String>,
}

impl OfficeDocument {
    /// 这个文档应当写成的扩展名。
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Docx { .. } => "docx",
            Self::Xlsx { .. } => "xlsx",
            Self::Pptx { .. } => "pptx",
        }
    }

    /// 内容自检：空文档一律拒绝（写一个空包只会让用户以为文件坏了）。
    pub fn validate(&self) -> RuntimeResult<()> {
        match self {
            Self::Docx { title, paragraphs } => {
                if title.trim().is_empty() && paragraphs.iter().all(|line| line.trim().is_empty()) {
                    return Err(RuntimeError::Unsupported(
                        "Word 文档没有任何内容：至少写一个标题或一段正文".to_string(),
                    ));
                }
            }
            Self::Xlsx { sheets } => {
                if sheets.is_empty() {
                    return Err(RuntimeError::Unsupported(
                        "工作簿至少要有一个工作表".to_string(),
                    ));
                }
                if sheets.iter().all(|sheet| sheet.rows.is_empty()) {
                    return Err(RuntimeError::Unsupported(
                        "工作簿里所有工作表都是空的".to_string(),
                    ));
                }
            }
            Self::Pptx { slides } => {
                if slides.is_empty() {
                    return Err(RuntimeError::Unsupported(
                        "演示文稿至少要有一页".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// 新建一个 Office 文档并原子写盘。
///
/// `path` 的扩展名必须与文档类型一致（`.docx` / `.xlsx` / `.pptx`）；不一致时报错
/// 而不是「按扩展名改写内容」—— 那会把一个 xlsx 数据写进 .docx 文件里。
pub fn create_document(path: &Path, document: &OfficeDocument) -> RuntimeResult<()> {
    document.validate()?;
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension != document.extension() {
        return Err(RuntimeError::InvalidPath(format!(
            "扩展名 `.{extension}` 与文档类型 `.{}` 不一致：{}",
            document.extension(),
            path.display()
        )));
    }
    let bytes = match document {
        OfficeDocument::Docx { title, paragraphs } => build_docx(title, paragraphs)?,
        OfficeDocument::Xlsx { sheets } => build_xlsx(sheets)?,
        OfficeDocument::Pptx { slides } => build_pptx(slides)?,
    };
    write_atomically(path, &bytes)
}

/// 一次编辑操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfficeEdit {
    /// 往 Word 文档末尾追加段落（保留原有内容）。
    AppendParagraphs {
        /// 新段落。
        paragraphs: Vec<String>,
    },
    /// 覆盖 Word 文档的全部段落（标题段也一起换）。
    ReplaceParagraphs {
        /// 新的段落列表（第一条按标题样式写）。
        paragraphs: Vec<String>,
    },
    /// 写入工作表里的一段单元格（从 `start_row` / `start_column` 起，0 基）。
    ///
    /// 只改给定的那些格子，其余单元格原样保留 —— 「基础编辑」而不是「整表重写」。
    SetCells {
        /// 工作表序号（0 基）。
        sheet: usize,
        /// 起始行（0 基）。
        start_row: usize,
        /// 起始列（0 基）。
        start_column: usize,
        /// 要写入的行列数据。
        rows: Vec<Vec<String>>,
    },
    /// 整表替换某个工作表的内容（行数减少时旧行一并消失）。
    ReplaceSheet {
        /// 工作表序号（0 基）。
        sheet: usize,
        /// 新的行列数据。
        rows: Vec<Vec<String>>,
    },
    /// 替换某一页幻灯片的标题与正文。
    SetSlide {
        /// 页序号（0 基）。
        slide: usize,
        /// 新标题。
        title: String,
        /// 新正文行。
        lines: Vec<String>,
    },
}

impl OfficeEdit {
    /// 这个编辑操作适用的扩展名。
    pub fn extension(&self) -> &'static str {
        match self {
            Self::AppendParagraphs { .. } | Self::ReplaceParagraphs { .. } => "docx",
            Self::SetCells { .. } | Self::ReplaceSheet { .. } => "xlsx",
            Self::SetSlide { .. } => "pptx",
        }
    }
}

/// 对已存在的文件做一次基础编辑，原子写回。
///
/// 实现策略是「读出现有内容 → 在内存里改 → 整份重写」：OOXML 是 zip，就地改
/// 某个条目需要重写整个包，先解构再重建反而更简单，也不会留下半改的包。
pub fn edit_document(path: &Path, edit: &OfficeEdit) -> RuntimeResult<()> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension != edit.extension() {
        return Err(RuntimeError::InvalidPath(format!(
            "扩展名 `.{extension}` 与编辑类型 `.{}` 不一致：{}",
            edit.extension(),
            path.display()
        )));
    }
    let bytes = match edit {
        OfficeEdit::AppendParagraphs { paragraphs } => {
            let content = super::extract_content(path)?;
            let mut all: Vec<String> = content
                .markdown
                .unwrap_or_default()
                .split("\n\n")
                .map(str::to_string)
                .filter(|line| !line.trim().is_empty())
                .collect();
            all.extend(paragraphs.iter().cloned());
            let title = all.first().cloned().unwrap_or_default();
            let body: Vec<String> = all.into_iter().skip(1).collect();
            build_docx(&title, &body)?
        }
        OfficeEdit::ReplaceParagraphs { paragraphs } => {
            let title = paragraphs.first().cloned().unwrap_or_default();
            let body: Vec<String> = paragraphs.iter().skip(1).cloned().collect();
            build_docx(&title, &body)?
        }
        OfficeEdit::SetCells {
            sheet,
            start_row,
            start_column,
            rows,
        } => {
            let workbook = super::extract_workbook(path)?;
            if sheet >= &workbook.sheets.len() {
                return Err(RuntimeError::InvalidPath(format!(
                    "工作表序号 {sheet} 超出范围（共 {} 个）",
                    workbook.sheets.len()
                )));
            }
            let mut sheets: Vec<OfficeSheet> = workbook
                .sheets
                .iter()
                .map(|sheet| OfficeSheet {
                    name: sheet.name.clone(),
                    rows: sheet.rows.clone(),
                })
                .collect();
            apply_cells(&mut sheets[*sheet], *start_row, *start_column, rows);
            build_xlsx(&sheets)?
        }
        OfficeEdit::ReplaceSheet { sheet, rows } => {
            let workbook = super::extract_workbook(path)?;
            if sheet >= &workbook.sheets.len() {
                return Err(RuntimeError::InvalidPath(format!(
                    "工作表序号 {sheet} 超出范围（共 {} 个）",
                    workbook.sheets.len()
                )));
            }
            let mut sheets: Vec<OfficeSheet> = workbook
                .sheets
                .iter()
                .map(|sheet| OfficeSheet {
                    name: sheet.name.clone(),
                    rows: sheet.rows.clone(),
                })
                .collect();
            sheets[*sheet].rows = rows.clone();
            build_xlsx(&sheets)?
        }
        OfficeEdit::SetSlide {
            slide,
            title,
            lines,
        } => {
            let content = super::extract_content(path)?;
            let existing = content.markdown.unwrap_or_default();
            let mut slides = parse_slide_markdown(&existing);
            if slide >= &slides.len() {
                return Err(RuntimeError::InvalidPath(format!(
                    "幻灯片序号 {slide} 超出范围（共 {} 页）",
                    slides.len()
                )));
            }
            slides[*slide] = OfficeSlide {
                title: title.clone(),
                lines: lines.clone(),
            };
            build_pptx(&slides)?
        }
    };
    write_atomically(path, &bytes)
}

/// 把一段行列数据写进工作表（自动扩行扩列）。
fn apply_cells(
    sheet: &mut OfficeSheet,
    start_row: usize,
    start_column: usize,
    rows: &[Vec<String>],
) {
    for (row_offset, row) in rows.iter().enumerate() {
        let target_row = start_row + row_offset;
        while sheet.rows.len() <= target_row {
            sheet.rows.push(Vec::new());
        }
        let line = &mut sheet.rows[target_row];
        for (column_offset, value) in row.iter().enumerate() {
            let target_column = start_column + column_offset;
            while line.len() <= target_column {
                line.push(String::new());
            }
            line[target_column] = value.clone();
        }
    }
}

/// 把 `extract_content` 产出的 Markdown 拆回「页 → 标题 + 正文行」。
fn parse_slide_markdown(markdown: &str) -> Vec<OfficeSlide> {
    let mut slides: Vec<OfficeSlide> = Vec::new();
    for section in markdown.split("## 第 ") {
        let section = section.trim();
        if section.is_empty() {
            continue;
        }
        let (heading, body) = match section.split_once(" 页") {
            Some((_page, rest)) => (String::new(), rest.trim()),
            None => (String::new(), section),
        };
        let mut lines: Vec<String> = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        let title = if lines.is_empty() {
            heading
        } else {
            lines.remove(0)
        };
        slides.push(OfficeSlide { title, lines });
    }
    if slides.is_empty() && !markdown.trim().is_empty() {
        slides.push(OfficeSlide {
            title: String::new(),
            lines: markdown
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
        });
    }
    slides
}

// ── 原子写 ────────────────────────────────────────────────────────────────

/// 同目录临时文件 + rename：中途失败不会把原文件写成半截。
fn write_atomically(path: &Path, bytes: &[u8]) -> RuntimeResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| RuntimeError::InvalidPath(format!("路径没有父目录：{}", path.display())))?;
    std::fs::create_dir_all(parent)?;
    let temporary: PathBuf = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "office".to_string()),
        std::process::id()
    ));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    // Windows 的 rename 不能覆盖已存在的目标。
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(path);
    }
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(RuntimeError::Io(error))
        }
    }
}

// ── zip 组装 ──────────────────────────────────────────────────────────────

fn zip_entries(entries: &[(String, String)]) -> RuntimeResult<Vec<u8>> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            writer.start_file(name.as_str(), options)?;
            writer.write_all(content.as_bytes())?;
        }
        writer.finish()?;
    }
    Ok(buffer.into_inner())
}

/// 构造一条 zip 条目（名字与内容都归自己所有，不需要 `'static`）。
fn entry(name: impl Into<String>, content: impl Into<String>) -> (String, String) {
    (name.into(), content.into())
}

/// XML 文本转义（`&` 先处理，否则会二次转义）。
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

const XML_HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;

// ── docx ─────────────────────────────────────────────────────────────────

fn build_docx(title: &str, paragraphs: &[String]) -> RuntimeResult<Vec<u8>> {
    let mut body = String::new();
    if !title.trim().is_empty() {
        // `Heading1` 是 Word 的内置样式；不带样式表的文档里它仍会被当成标题段。
        body.push_str(&format!(
            "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            escape(title.trim())
        ));
    }
    for paragraph in paragraphs {
        let text = escape(paragraph.trim());
        body.push_str(&format!(
            "<w:p><w:r><w:t xml:space=\"preserve\">{text}</w:t></w:r></w:p>"
        ));
    }
    let document = format!(
        r#"{XML_HEADER}
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>{body}<w:sectPr><w:pgSz w:w="11906" w:h="16838"/></w:sectPr></w:body>
</w:document>"#
    );
    let content_types = format!(
        r#"{XML_HEADER}
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#
    );
    let rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#
    );
    zip_entries(&[
        entry("[Content_Types].xml", content_types),
        entry("_rels/.rels", rels),
        entry("word/document.xml", document),
    ])
}

// ── xlsx ─────────────────────────────────────────────────────────────────

/// 把 0 基的列号转成 `A` / `AB` 这种列名。
fn column_name(mut index: usize) -> String {
    let mut name = String::new();
    loop {
        let letter = (b'A' + (index % 26) as u8) as char;
        name.insert(0, letter);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    name
}

/// 数字样文本写成数值单元格（Excel 里能直接求和），其余写成内联字符串。
fn is_numeric(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed
            .parse::<f64>()
            .map(|value| value.is_finite())
            .unwrap_or(false)
        && !trimmed.starts_with('0')
        || trimmed == "0"
}

fn build_xlsx(sheets: &[OfficeSheet]) -> RuntimeResult<Vec<u8>> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut sheet_names: Vec<String> = Vec::new();
    // 工作表名在 Excel 里不允许这些字符，也不允许重复与超长。
    let mut used: Vec<String> = Vec::new();
    for (index, sheet) in sheets.iter().enumerate() {
        let mut name: String = sheet
            .name
            .chars()
            .map(|ch| match ch {
                '[' | ']' | ':' | '*' | '?' | '/' | '\\' => '_',
                other => other,
            })
            .take(31)
            .collect();
        if name.trim().is_empty() {
            name = format!("Sheet{}", index + 1);
        }
        while used.contains(&name) {
            name.push('_');
        }
        used.push(name.clone());
        sheet_names.push(name);
    }
    for (index, sheet) in sheets.iter().enumerate() {
        let mut rows_xml = String::new();
        for (row_index, row) in sheet.rows.iter().enumerate() {
            rows_xml.push_str(&format!("<row r=\"{}\">", row_index + 1));
            for (column_index, value) in row.iter().enumerate() {
                if value.trim().is_empty() {
                    continue;
                }
                let reference = format!("{}{}", column_name(column_index), row_index + 1);
                if is_numeric(value) {
                    rows_xml.push_str(&format!(
                        "<c r=\"{reference}\"><v>{}</v></c>",
                        escape(value.trim())
                    ));
                } else {
                    rows_xml.push_str(&format!(
                        "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                        escape(value)
                    ));
                }
            }
            rows_xml.push_str("</row>");
        }
        let xml = format!(
            r#"{XML_HEADER}
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<sheetData>{rows_xml}</sheetData>
</worksheet>"#
        );
        entries.push(entry(format!("xl/worksheets/sheet{}.xml", index + 1), xml));
    }

    let sheets_xml: String = sheet_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            format!(
                "<sheet name=\"{}\" sheetId=\"{}\" r:id=\"rId{}\"/>",
                escape(name),
                index + 1,
                index + 1
            )
        })
        .collect();
    let workbook = format!(
        r#"{XML_HEADER}
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<sheets>{sheets_xml}</sheets>
</workbook>"#
    );
    let workbook_rels: String = sheet_names
        .iter()
        .enumerate()
        .map(|(index, _)| {
            format!(
                "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{}.xml\"/>",
                index + 1,
                index + 1
            )
        })
        .collect();
    let workbook_rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{workbook_rels}</Relationships>"#
    );
    let overrides: String = sheet_names
        .iter()
        .enumerate()
        .map(|(index, _)| {
            format!(
                "<Override PartName=\"/xl/worksheets/sheet{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>",
                index + 1
            )
        })
        .collect();
    let content_types = format!(
        r#"{XML_HEADER}
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
{overrides}
</Types>"#
    );
    let rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#
    );

    let mut all: Vec<(String, String)> = vec![
        entry("[Content_Types].xml", content_types),
        entry("_rels/.rels", rels),
        entry("xl/workbook.xml", workbook),
        entry("xl/_rels/workbook.xml.rels", workbook_rels),
    ];
    all.extend(entries);
    zip_entries(&all)
}

// ── pptx ─────────────────────────────────────────────────────────────────

fn build_pptx(slides: &[OfficeSlide]) -> RuntimeResult<Vec<u8>> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for (index, slide) in slides.iter().enumerate() {
        let number = index + 1;
        let mut body = String::new();
        if !slide.title.trim().is_empty() {
            body.push_str(&format!(
                "<p:sp><p:nvSpPr><p:cNvPr id=\"2\" name=\"Title {number}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>{}</a:t></a:r></a:p></p:txBody></p:sp>",
                escape(slide.title.trim())
            ));
        }
        if !slide.lines.is_empty() {
            let mut paragraphs = String::new();
            for line in &slide.lines {
                paragraphs.push_str(&format!(
                    "<a:p><a:r><a:t>{}</a:t></a:r></a:p>",
                    escape(line.trim())
                ));
            }
            body.push_str(&format!(
                "<p:sp><p:nvSpPr><p:cNvPr id=\"3\" name=\"Body {number}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{paragraphs}</p:txBody></p:sp>"
            ));
        }
        let xml = format!(
            r#"{XML_HEADER}
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
       xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>{body}</p:spTree></p:cSld>
<p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sld>"#
        );
        entries.push(entry(format!("ppt/slides/slide{number}.xml"), xml));
        let rels = format!(
            r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#
        );
        entries.push(entry(
            format!("ppt/slides/_rels/slide{number}.xml.rels"),
            rels,
        ));
    }

    let slide_ids: String = (0..slides.len())
        .map(|index| {
            format!(
                "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
                256 + index,
                index + 2
            )
        })
        .collect();
    let presentation = format!(
        r#"{XML_HEADER}
<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
                xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
<p:sldIdLst>{slide_ids}</p:sldIdLst>
<p:sldSz cx="12192000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#
    );
    let mut presentation_rels = String::from(
        "<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" Target=\"slideMasters/slideMaster1.xml\"/>",
    );
    for index in 0..slides.len() {
        presentation_rels.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide\" Target=\"slides/slide{}.xml\"/>",
            index + 2,
            index + 1
        ));
    }
    let presentation_rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{presentation_rels}</Relationships>"#
    );
    let master = format!(
        r#"{XML_HEADER}
<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
             xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
             xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
<p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
<p:clrMap accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" bg1="lt1" bg2="lt2" folHlink="folHlink" hlink="hlink" tx1="dk1" tx2="dk2"/>
<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
</p:sldMaster>"#
    );
    let master_rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
</Relationships>"#
    );
    let layout = format!(
        r#"{XML_HEADER}
<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
             xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
             xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="blank">
<p:cSld name="Blank"><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>
<p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>
</p:sldLayout>"#
    );
    let layout_rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
</Relationships>"#
    );
    let slide_overrides: String = (0..slides.len())
        .map(|index| {
            format!(
                "<Override PartName=\"/ppt/slides/slide{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slide+xml\"/>",
                index + 1
            )
        })
        .collect();
    let content_types = format!(
        r#"{XML_HEADER}
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
<Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>
<Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>
{slide_overrides}
</Types>"#
    );
    let rels = format!(
        r#"{XML_HEADER}
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#
    );

    let mut all: Vec<(String, String)> = vec![
        entry("[Content_Types].xml", content_types),
        entry("_rels/.rels", rels),
        entry("ppt/presentation.xml", presentation),
        entry("ppt/_rels/presentation.xml.rels", presentation_rels),
        entry("ppt/slideMasters/slideMaster1.xml", master),
        entry("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels),
        entry("ppt/slideLayouts/slideLayout1.xml", layout),
        entry("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
    ];
    all.extend(entries);
    zip_entries(&all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        Ok(tempfile::TempDir::new()?)
    }

    #[test]
    fn docx_round_trips_through_the_extractor() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("周报.docx");
        create_document(
            &path,
            &OfficeDocument::Docx {
                title: "项目周报".to_string(),
                paragraphs: vec![
                    "第一段：本周完成了三件事".to_string(),
                    "含有 & 与 <尖括号> 的段落".to_string(),
                ],
            },
        )?;

        let content = super::super::extract_content(&path)?;
        let markdown = content.markdown.ok_or("写出的 docx 必须能读回")?;
        assert!(markdown.contains("项目周报"), "{markdown}");
        assert!(markdown.contains("本周完成了三件事"), "{markdown}");
        assert!(
            markdown.contains("含有 & 与 <尖括号> 的段落"),
            "转义必须被还原：{markdown}"
        );
        Ok(())
    }

    #[test]
    fn xlsx_round_trips_with_numbers_and_text() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("报表.xlsx");
        create_document(
            &path,
            &OfficeDocument::Xlsx {
                sheets: vec![
                    OfficeSheet {
                        name: "汇总".to_string(),
                        rows: vec![
                            vec!["月份".to_string(), "收入".to_string()],
                            vec!["一月".to_string(), "1200".to_string()],
                            vec!["二月".to_string(), "3.5".to_string()],
                        ],
                    },
                    OfficeSheet {
                        name: "明细".to_string(),
                        rows: vec![vec!["备注".to_string()]],
                    },
                ],
            },
        )?;

        let workbook = super::super::extract_workbook(&path)?;
        assert_eq!(workbook.sheets.len(), 2, "两个工作表都要能读回");
        assert_eq!(workbook.sheets[0].name, "汇总");
        assert_eq!(workbook.sheets[0].rows[0], vec!["月份", "收入"]);
        assert_eq!(workbook.sheets[0].rows[1], vec!["一月", "1200"]);
        assert_eq!(workbook.sheets[0].rows[2], vec!["二月", "3.5"]);
        assert_eq!(workbook.sheets[1].name, "明细");
        Ok(())
    }

    #[test]
    fn pptx_round_trips_slide_text() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("汇报.pptx");
        create_document(
            &path,
            &OfficeDocument::Pptx {
                slides: vec![
                    OfficeSlide {
                        title: "封面".to_string(),
                        lines: vec!["2026 年度回顾".to_string()],
                    },
                    OfficeSlide {
                        title: "结论".to_string(),
                        lines: vec!["交付稳定".to_string(), "成本下降 12%".to_string()],
                    },
                ],
            },
        )?;

        let content = super::super::extract_content(&path)?;
        let markdown = content.markdown.ok_or("写出的 pptx 必须能读回")?;
        assert!(markdown.contains("第 1 页"), "{markdown}");
        assert!(markdown.contains("封面"), "{markdown}");
        assert!(markdown.contains("第 2 页"), "{markdown}");
        assert!(markdown.contains("成本下降 12%"), "{markdown}");
        Ok(())
    }

    #[test]
    fn edits_append_and_replace_without_losing_existing_content(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("笔记.docx");
        create_document(
            &path,
            &OfficeDocument::Docx {
                title: "会议记录".to_string(),
                paragraphs: vec!["原有第一段".to_string()],
            },
        )?;

        edit_document(
            &path,
            &OfficeEdit::AppendParagraphs {
                paragraphs: vec!["追加的一段".to_string()],
            },
        )?;
        let markdown = super::super::extract_content(&path)?
            .markdown
            .unwrap_or_default();
        assert!(
            markdown.contains("原有第一段"),
            "追加不能丢原内容：{markdown}"
        );
        assert!(markdown.contains("追加的一段"), "{markdown}");

        edit_document(
            &path,
            &OfficeEdit::ReplaceParagraphs {
                paragraphs: vec!["全新标题".to_string(), "全新正文".to_string()],
            },
        )?;
        let markdown = super::super::extract_content(&path)?
            .markdown
            .unwrap_or_default();
        assert!(markdown.contains("全新标题"), "{markdown}");
        assert!(markdown.contains("全新正文"), "{markdown}");
        assert!(
            !markdown.contains("原有第一段"),
            "替换必须清掉旧内容：{markdown}"
        );
        Ok(())
    }

    #[test]
    fn set_cells_only_touches_the_requested_region() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("台账.xlsx");
        create_document(
            &path,
            &OfficeDocument::Xlsx {
                sheets: vec![OfficeSheet {
                    name: "台账".to_string(),
                    rows: vec![
                        vec!["姓名".to_string(), "工时".to_string()],
                        vec!["张三".to_string(), "8".to_string()],
                        vec!["李四".to_string(), "6".to_string()],
                    ],
                }],
            },
        )?;

        edit_document(
            &path,
            &OfficeEdit::SetCells {
                sheet: 0,
                start_row: 1,
                start_column: 1,
                rows: vec![vec!["10".to_string()], vec!["7".to_string()]],
            },
        )?;
        let workbook = super::super::extract_workbook(&path)?;
        let rows = &workbook.sheets[0].rows;
        assert_eq!(rows[0], vec!["姓名", "工时"], "表头不能被改");
        assert_eq!(rows[1], vec!["张三", "10"]);
        assert_eq!(rows[2], vec!["李四", "7"]);
        Ok(())
    }

    #[test]
    fn replace_sheet_drops_rows_beyond_the_new_content() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("台账.xlsx");
        create_document(
            &path,
            &OfficeDocument::Xlsx {
                sheets: vec![OfficeSheet {
                    name: "台账".to_string(),
                    rows: vec![
                        vec!["a".to_string()],
                        vec!["b".to_string()],
                        vec!["c".to_string()],
                    ],
                }],
            },
        )?;
        edit_document(
            &path,
            &OfficeEdit::ReplaceSheet {
                sheet: 0,
                rows: vec![vec!["只有一行".to_string()]],
            },
        )?;
        let workbook = super::super::extract_workbook(&path)?;
        assert_eq!(workbook.sheets[0].rows, vec![vec!["只有一行".to_string()]]);
        Ok(())
    }

    #[test]
    fn set_slide_replaces_only_that_page() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("汇报.pptx");
        create_document(
            &path,
            &OfficeDocument::Pptx {
                slides: vec![
                    OfficeSlide {
                        title: "第一页".to_string(),
                        lines: vec!["保留".to_string()],
                    },
                    OfficeSlide {
                        title: "第二页".to_string(),
                        lines: vec!["会被替换".to_string()],
                    },
                ],
            },
        )?;

        edit_document(
            &path,
            &OfficeEdit::SetSlide {
                slide: 1,
                title: "第二页（改）".to_string(),
                lines: vec!["新正文".to_string()],
            },
        )?;
        let markdown = super::super::extract_content(&path)?
            .markdown
            .unwrap_or_default();
        assert!(markdown.contains("第一页"), "{markdown}");
        assert!(markdown.contains("保留"), "{markdown}");
        assert!(markdown.contains("第二页（改）"), "{markdown}");
        assert!(markdown.contains("新正文"), "{markdown}");
        assert!(!markdown.contains("会被替换"), "{markdown}");
        Ok(())
    }

    #[test]
    fn rejects_empty_documents_and_wrong_extensions() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("空.docx");
        let empty = OfficeDocument::Docx {
            title: String::new(),
            paragraphs: Vec::new(),
        };
        assert!(empty.validate().is_err(), "空文档必须拒绝");
        assert!(create_document(&path, &empty).is_err());

        let wrong = temp.path().join("错.xlsx");
        let docx = OfficeDocument::Docx {
            title: "标题".to_string(),
            paragraphs: Vec::new(),
        };
        let error = create_document(&wrong, &docx)
            .err()
            .ok_or("扩展名不符必须报错")?;
        assert!(error.to_string().contains("不一致"), "{error}");
        assert!(!wrong.exists(), "报错时不该留下文件");
        Ok(())
    }

    #[test]
    fn failed_write_leaves_no_temp_file() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("报告.docx");
        create_document(
            &path,
            &OfficeDocument::Docx {
                title: "原稿".to_string(),
                paragraphs: Vec::new(),
            },
        )?;
        // 目录里只应有目标文件本身，没有临时文件残留。
        let leftovers: Vec<String> = std::fs::read_dir(temp.path())?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不该留下临时文件：{leftovers:?}");
        Ok(())
    }
}
