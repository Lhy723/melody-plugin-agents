//! `git diff --no-color -U3` 的解析。
//!
//! 只解析 **unified** 格式（`-U3` 固定三行上下文），因为它是 git 的唯一稳定输出格式：
//! `--word-diff`、`--stat`、`--color-moved` 都会引入无法跨版本保证的细节。行内高亮交给
//! 渲染层，这里只负责「哪个文件、哪个 hunk、每一行是增是删还是上下文」。
//!
//! 三条边界：
//!
//! - **二进制文件**：`Binary files a/x and b/y differ` 只产生一个空 hunk 列表的条目
//!   （`binary = true`），不尝试解码内容；
//! - **路径引号**：统一给 git 传 `-c core.quotePath=false`，但含换行/制表符的路径仍会被
//!   引号包裹，所以 `unquote_path` 必须留在解析路径上；
//! - **未知行宽容**：`index`、`similarity index`、`old mode` 等元数据行按协议忽略，
//!   只有 hunk 头解析失败才算致命（会整条丢掉一个 hunk）。

use std::ops::Deref;

use crate::paths::unquote_path;

/// 一次 diff 的完整结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiffs {
    /// 变更文件列表。
    pub files: Vec<FileDiff>,
}

impl FileDiffs {
    /// 文件数。
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// 全部新增行数。
    pub fn added_lines(&self) -> usize {
        self.files.iter().map(FileDiff::added_lines).sum()
    }

    /// 全部删除行数。
    pub fn removed_lines(&self) -> usize {
        self.files.iter().map(FileDiff::removed_lines).sum()
    }

    /// 拼接成一份 unified diff 文本（多个文件依次排列）。
    pub fn to_unified_text(&self) -> String {
        let mut out = String::new();
        for file in &self.files {
            out.push_str(&file.to_unified_text());
        }
        out
    }

    /// 按路径查找。
    pub fn find(&self, path: &str) -> Option<&FileDiff> {
        self.files.iter().find(|file| file.path == path)
    }
}

impl Deref for FileDiffs {
    type Target = [FileDiff];

    fn deref(&self) -> &Self::Target {
        &self.files
    }
}

impl<'a> IntoIterator for &'a FileDiffs {
    type Item = &'a FileDiff;
    type IntoIter = std::slice::Iter<'a, FileDiff>;

    fn into_iter(self) -> Self::IntoIter {
        self.files.iter()
    }
}

/// 一个文件的差异。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// 新路径（删除时为被删掉的路径）。
    pub path: String,
    /// 重命名/复制前的原路径。
    pub old_path: Option<String>,
    /// 变更类型。
    pub status: DiffStatus,
    /// 差异块。
    pub hunks: Vec<Hunk>,
    /// 是否二进制文件（为真时 `hunks` 必为空）。
    pub binary: bool,
}

impl FileDiff {
    /// 新增行数。
    pub fn added_lines(&self) -> usize {
        self.hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .filter(|line| line.kind == DiffLineKind::Added)
            .count()
    }

    /// 删除行数。
    pub fn removed_lines(&self) -> usize {
        self.hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .filter(|line| line.kind == DiffLineKind::Removed)
            .count()
    }

    /// 是否没有任何内容变化（纯模式变更或空 diff）。
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    /// 供 UI 展示的 `a/… → b/…` 描述。
    pub fn display_path(&self) -> String {
        match &self.old_path {
            Some(old) => format!("{old} → {}", self.path),
            None => self.path.clone(),
        }
    }

    /// 还原成 unified diff 文本。
    ///
    /// 开头带一条 `diff --git`：解析器靠它切分文件，少了这条，`to_unified_text` 的
    /// 输出就不能再被 [`parse_unified_diff`] 吃回去。
    pub fn to_unified_text(&self) -> String {
        let mut out = String::new();
        let old_path = self.old_path.as_deref().unwrap_or(&self.path);
        out.push_str("diff --git a/");
        out.push_str(old_path);
        out.push_str(" b/");
        out.push_str(&self.path);
        out.push('\n');
        if self.status == DiffStatus::Added {
            out.push_str("--- /dev/null\n");
        } else {
            out.push_str("--- a/");
            out.push_str(old_path);
            out.push('\n');
        }
        if self.status == DiffStatus::Deleted {
            out.push_str("+++ /dev/null\n");
        } else {
            out.push_str("+++ b/");
            out.push_str(&self.path);
            out.push('\n');
        }
        for hunk in &self.hunks {
            out.push_str(&hunk.header_line());
            out.push('\n');
            for line in &hunk.lines {
                out.push(line.kind.prefix());
                out.push_str(&line.text);
                out.push('\n');
            }
            if hunk.missing_newline_at_eof {
                out.push_str("\\ No newline at end of file\n");
            }
        }
        out
    }
}

/// 变更类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffStatus {
    /// 内容修改。
    Modified,
    /// 新增文件。
    Added,
    /// 删除文件。
    Deleted,
    /// 重命名。
    Renamed,
    /// 复制。
    Copied,
    /// 仅文件模式（权限位）变化。
    TypeChanged,
}

impl DiffStatus {
    /// 稳定的机器可读标签（入库/日志用，不走 UI 文案）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Copied => "copied",
            Self::TypeChanged => "type-changed",
        }
    }
}

/// 一个差异块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// 旧文件起始行号（1 基；`@@ -0,0` 时为 0）。
    pub old_start: u32,
    /// 旧文件行数。
    pub old_lines: u32,
    /// 新文件起始行号。
    pub new_start: u32,
    /// 新文件行数。
    pub new_lines: u32,
    /// `@@ … @@` 之后的那段函数上下文。
    pub header: String,
    /// 块内每一行。
    pub lines: Vec<DiffLine>,
    /// 块内是否出现了 `\ No newline at end of file`。
    pub missing_newline_at_eof: bool,
}

impl Hunk {
    /// 还原 `@@ -a,b +c,d @@ header` 行。
    pub fn header_line(&self) -> String {
        let mut line = format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_lines, self.new_start, self.new_lines
        );
        if !self.header.is_empty() {
            line.push(' ');
            line.push_str(&self.header);
        }
        line
    }
}

/// 块内一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// 行的种类。
    pub kind: DiffLineKind,
    /// 去掉前导标记后的正文（不含换行符）。
    pub text: String,
}

/// 行的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLineKind {
    /// 上下文行（两侧都有）。
    Context,
    /// 新增行（仅右侧）。
    Added,
    /// 删除行（仅左侧）。
    Removed,
}

impl DiffLineKind {
    /// unified 文本里的行首标记。
    pub fn prefix(self) -> char {
        match self {
            Self::Context => ' ',
            Self::Added => '+',
            Self::Removed => '-',
        }
    }
}

/// 解析 unified diff 文本。
pub fn parse_unified_diff(text: &str) -> FileDiffs {
    let mut builder = Builder::default();
    // 一条 `diff --git` 之后的文件构建中；`None` 表示当前还没有文件。
    let mut current: Option<FileAccumulator> = None;
    // 先摘掉结尾换行，否则 `split('\n')` 会多出一个空元素，被当成一行空上下文。
    let text = text.strip_suffix('\n').unwrap_or(text);

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            builder.flush(&mut current);
            let (old_path, new_path) = parse_diff_git_line(rest);
            current = Some(FileAccumulator {
                old_path,
                path: new_path,
                ..FileAccumulator::default()
            });
            continue;
        }
        let Some(acc) = current.as_mut() else {
            continue;
        };
        if line.starts_with("new file mode ") {
            acc.status = Some(DiffStatus::Added);
            continue;
        }
        if line.starts_with("deleted file mode ") {
            acc.status = Some(DiffStatus::Deleted);
            continue;
        }
        if line.starts_with("old mode ") || line.starts_with("new mode ") {
            acc.status.get_or_insert(DiffStatus::TypeChanged);
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            acc.old_path = Some(unquote_path(rest));
            acc.status = Some(DiffStatus::Renamed);
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            acc.path = Some(unquote_path(rest));
            acc.status = Some(DiffStatus::Renamed);
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy from ") {
            acc.old_path = Some(unquote_path(rest));
            acc.status = Some(DiffStatus::Copied);
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy to ") {
            acc.path = Some(unquote_path(rest));
            acc.status = Some(DiffStatus::Copied);
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            acc.binary = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            if parse_is_null(rest) {
                // 新增文件没有「旧路径」：`diff --git a/x b/x` 里那个 a/x 只是占位。
                acc.old_path = None;
                acc.status.get_or_insert(DiffStatus::Added);
            } else if let Some(path) = parse_diff_path(rest) {
                acc.old_path = Some(path);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(path) = parse_diff_path(rest) {
                acc.path = Some(path);
            } else {
                acc.status = Some(DiffStatus::Deleted);
            }
            continue;
        }
        if line.starts_with("@@ ") {
            if let Some(hunk) = parse_hunk_header(line) {
                acc.hunks.push(hunk);
            }
            continue;
        }
        if line == "\\ No newline at end of file" {
            if let Some(hunk) = acc.hunks.last_mut() {
                hunk.missing_newline_at_eof = true;
            }
            continue;
        }
        // 其余元数据行（`index`、`similarity index`、`dissimilarity index`、
        // `---` 之外的空白行）不影响结构。
        if let Some(hunk) = acc.hunks.last_mut() {
            let Some(kind) = line_char_kind(line) else {
                continue;
            };
            hunk.lines.push(DiffLine {
                kind,
                text: line.get(1..).unwrap_or_default().to_string(),
            });
        }
    }
    builder.flush(&mut current);
    FileDiffs {
        files: builder.files,
    }
}

fn line_char_kind(line: &str) -> Option<DiffLineKind> {
    match line.chars().next() {
        Some('+') => Some(DiffLineKind::Added),
        Some('-') => Some(DiffLineKind::Removed),
        Some(' ') => Some(DiffLineKind::Context),
        // 完全是空行：只可能是上下文行为空但前缀被吞掉的情况，按空上下文处理。
        None => Some(DiffLineKind::Context),
        _ => None,
    }
}

fn parse_is_null(field: &str) -> bool {
    field.trim() == "/dev/null"
}

/// `--- a/x` / `+++ b/x` / `--- /dev/null` 里的路径。
fn parse_diff_path(field: &str) -> Option<String> {
    let field = field.trim_end();
    if parse_is_null(field) {
        return None;
    }
    let unquoted = unquote_path(field);
    let stripped = unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(&unquoted);
    Some(stripped.to_string())
}

/// `diff --git a/old b/new` 里的两个路径。
fn parse_diff_git_line(rest: &str) -> (Option<String>, Option<String>) {
    let rest = rest.trim_end();
    // 引号包裹时两段路径各自是一个 C 风格字面量：`"a/带 空格.txt" "b/带 空格.txt"`。
    let strip_prefixes = |value: &str| -> String {
        let unquoted = unquote_path(value);
        unquoted
            .strip_prefix("a/")
            .or_else(|| unquoted.strip_prefix("b/"))
            .map_or_else(|| unquoted.clone(), ToString::to_string)
    };
    if rest.starts_with('"') {
        let (old, new) = split_quoted_pair(rest);
        return (
            old.map(|value| strip_prefixes(&value)),
            new.map(|value| strip_prefixes(&value)),
        );
    }
    match rest.rfind(" b/") {
        Some(index) => {
            let old = rest.get(..index).unwrap_or_default();
            let new = rest.get(index + 1..).unwrap_or_default();
            let old = old.strip_prefix("a/").unwrap_or(old);
            let new = new.strip_prefix("b/").unwrap_or(new);
            (Some(old.to_string()), Some(new.to_string()))
        }
        None => (None, None),
    }
}

/// 从带引号的 `"a/old" "b/new"` 里切出两段（保持引号，交给 `unquote_path` 处理）。
fn split_quoted_pair(input: &str) -> (Option<String>, Option<String>) {
    let bytes = input.as_bytes();
    let mut index = 0;
    // 第一段
    let Some(first) = scan_quoted(bytes, &mut index) else {
        return (None, None);
    };
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    if index >= bytes.len() {
        return (Some(first), None);
    }
    let second = scan_quoted(bytes, &mut index);
    (Some(first), second)
}

fn scan_quoted(bytes: &[u8], index: &mut usize) -> Option<String> {
    if bytes.get(*index) != Some(&b'"') {
        return None;
    }
    let start = *index;
    *index += 1;
    while *index < bytes.len() {
        match bytes.get(*index) {
            Some(b'\\') => *index += 2,
            Some(b'"') => {
                *index += 1;
                let slice = bytes.get(start..*index)?;
                return Some(String::from_utf8_lossy(slice).into_owned());
            }
            _ => *index += 1,
        }
    }
    None
}

fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_spec, rest) = rest.split_once(" +")?;
    let (new_spec, rest) = rest.split_once(" @@")?;
    let (old_start, old_lines) = parse_range(old_spec)?;
    let (new_start, new_lines) = parse_range(new_spec)?;
    let header = rest.strip_prefix(' ').unwrap_or(rest).trim().to_string();
    Some(Hunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        header,
        lines: Vec::new(),
        missing_newline_at_eof: false,
    })
}

fn parse_range(spec: &str) -> Option<(u32, u32)> {
    match spec.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((spec.parse().ok()?, 1)),
    }
}

#[derive(Default)]
struct FileAccumulator {
    path: Option<String>,
    old_path: Option<String>,
    status: Option<DiffStatus>,
    hunks: Vec<Hunk>,
    binary: bool,
}

#[derive(Default)]
struct Builder {
    files: Vec<FileDiff>,
}

impl Builder {
    fn flush(&mut self, current: &mut Option<FileAccumulator>) {
        let Some(acc) = current.take() else {
            return;
        };
        let Some(path) = acc.path.clone().or_else(|| acc.old_path.clone()) else {
            return;
        };
        let status = acc.status.unwrap_or(DiffStatus::Modified);
        // 只有重命名/复制才有「旧路径」语义：普通修改也带着 `a/x b/x` 的两段路径，
        // 把 a 侧原样留下会让 UI 显示成「x → x」。
        let old_path = match status {
            DiffStatus::Renamed | DiffStatus::Copied => acc.old_path,
            _ => None,
        };
        self.files.push(FileDiff {
            path,
            old_path,
            status,
            hunks: acc.hunks,
            binary: acc.binary,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn parses_two_hunks_with_numbers() -> TestResult {
        let text = concat!(
            "diff --git a/src/main.rs b/src/main.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/main.rs\n",
            "+++ b/src/main.rs\n",
            "@@ -1,3 +1,4 @@ fn main() {\n",
            " line one\n",
            "-old line\n",
            "+new line\n",
            "+added line\n",
            " tail\n",
            "@@ -20,2 +21,2 @@ fn tail() {\n",
            " keep\n",
            "-gone\n",
            "+here\n",
        );
        let diffs = parse_unified_diff(text);
        assert_eq!(diffs.len(), 1);
        let file = diffs.find("src/main.rs").ok_or("缺少文件条目")?;
        assert_eq!(file.status, DiffStatus::Modified);
        assert_eq!(file.hunks.len(), 2);
        let first = file.hunks.first().ok_or("缺少第一个 hunk")?;
        assert_eq!(
            (
                first.old_start,
                first.old_lines,
                first.new_start,
                first.new_lines
            ),
            (1, 3, 1, 4)
        );
        assert_eq!(first.header, "fn main() {");
        assert_eq!(file.added_lines(), 3);
        assert_eq!(file.removed_lines(), 2);
        Ok(())
    }

    #[test]
    fn detects_added_and_deleted_files() -> TestResult {
        let text = concat!(
            "diff --git a/新文件.txt b/新文件.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/新文件.txt\n",
            "@@ -0,0 +1,1 @@\n",
            "+内容\n",
            "diff --git a/gone.txt b/gone.txt\n",
            "deleted file mode 100644\n",
            "--- a/gone.txt\n",
            "+++ /dev/null\n",
            "@@ -1,1 +0,0 @@\n",
            "-旧内容\n",
        );
        let diffs = parse_unified_diff(text);
        assert_eq!(diffs.len(), 2);
        let added = diffs.find("新文件.txt").ok_or("缺少新增条目")?;
        assert_eq!(added.status, DiffStatus::Added);
        let deleted = diffs.find("gone.txt").ok_or("缺少删除条目")?;
        assert_eq!(deleted.status, DiffStatus::Deleted);
        Ok(())
    }

    #[test]
    fn detects_rename_without_hunks() -> TestResult {
        let text = concat!(
            "diff --git a/old.txt b/new.txt\n",
            "similarity index 100%\n",
            "rename from old.txt\n",
            "rename to new.txt\n",
        );
        let diffs = parse_unified_diff(text);
        let file = diffs.find("new.txt").ok_or("缺少重命名条目")?;
        assert_eq!(file.status, DiffStatus::Renamed);
        assert_eq!(file.old_path.as_deref(), Some("old.txt"));
        assert!(file.is_empty());
        Ok(())
    }

    #[test]
    fn marks_binary_files_without_hunks() -> TestResult {
        let text = concat!(
            "diff --git a/图片.png b/图片.png\n",
            "index 1111111..2222222 100644\n",
            "Binary files a/图片.png and b/图片.png differ\n",
        );
        let diffs = parse_unified_diff(text);
        let file = diffs.find("图片.png").ok_or("缺少二进制条目")?;
        assert!(file.binary);
        assert!(file.hunks.is_empty());
        Ok(())
    }

    #[test]
    fn parses_single_line_hunk_ranges() -> TestResult {
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -7 +7 @@\n-a\n+b\n";
        let diffs = parse_unified_diff(text);
        let file = diffs.find("x").ok_or("缺少条目")?;
        let hunk = file.hunks.first().ok_or("缺少 hunk")?;
        assert_eq!((hunk.old_start, hunk.old_lines), (7, 1));
        assert_eq!((hunk.new_start, hunk.new_lines), (7, 1));
        assert_eq!(hunk.header, "");
        Ok(())
    }

    #[test]
    fn quoted_paths_are_unquoted() -> TestResult {
        let text = concat!(
            "diff --git \"a/\\346\\226\\207.txt\" \"b/\\346\\226\\207.txt\"\n",
            "--- \"a/\\346\\226\\207.txt\"\n",
            "+++ \"b/\\346\\226\\207.txt\"\n",
        );
        let diffs = parse_unified_diff(text);
        assert!(diffs.find("文.txt").is_some());
        Ok(())
    }

    #[test]
    fn missing_newline_marker_is_recorded_not_parsed_as_a_line() -> TestResult {
        let text = concat!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,1 +1,1 @@\n-a\n+b\n",
            "\\ No newline at end of file\n",
        );
        let diffs = parse_unified_diff(text);
        let file = diffs.find("x").ok_or("缺少条目")?;
        let hunk = file.hunks.first().ok_or("缺少 hunk")?;
        assert!(hunk.missing_newline_at_eof);
        assert_eq!(hunk.lines.len(), 2);
        Ok(())
    }

    #[test]
    fn unified_text_round_trips_through_the_parser() -> TestResult {
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";
        let first = parse_unified_diff(text);
        let second = parse_unified_diff(&first.to_unified_text());
        assert_eq!(first, second);
        Ok(())
    }
}
