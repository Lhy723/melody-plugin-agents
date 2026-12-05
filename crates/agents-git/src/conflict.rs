//! 冲突块的解析与逐块写回。
//!
//! 工作台不做字符级三栏联动合并（见 `docs/07` 3.6 的「不做」清单），只做**块级三选一**：
//! 把文件里的冲突块找出来，用户点「保留我的 / 保留对方 / 两边都要」，然后真实改写文件。
//!
//! 实现上有四个必须守住的点：
//!
//! 1. **逐行保留原始行尾**：解析时把每行的内容与行尾分开存（`\n` / `\r\n` / 无），
//!    未参与冲突的行按原字节写回，因此 CRLF 文件不会被「顺手」改成 LF；
//! 2. **支持 diff3**：`||||||| base` 段存在时，`Ours` 取第一段、`Theirs` 取第三段，
//!    base 段直接丢弃；
//! 3. **索引越界必须报错**，且报错里带「共有几个块」，UI 才能提示用户重新扫描；
//! 4. **原子写**：先写同目录临时文件、再 `rename`，避免写到一半崩溃留下半个文件。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{GitError, GitResult};

const MARKER_OURS: &str = "<<<<<<<";
const MARKER_BASE: &str = "|||||||";
const MARKER_SEP: &str = "=======";
const MARKER_THEIRS: &str = ">>>>>>>";

/// 冲突块的处置方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolveChoice {
    /// 保留当前分支（第一段）。
    Ours,
    /// 保留对方分支（`=======` 之后的第二段）。
    Theirs,
    /// 两段按「我的在前、对方在后」拼接。
    Both,
}

impl ResolveChoice {
    /// 稳定的机器可读标签。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::Both => "both",
        }
    }
}

/// 一个冲突块的可读形式（供 UI 渲染三栏卡片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictHunk {
    /// 块序号（0 基，写回时用它定位）。
    pub index: usize,
    /// `<<<<<<<` 所在行号（1 基）。
    pub start_line: usize,
    /// 当前分支侧正文（多行以 `\n` 连接）。
    pub ours: String,
    /// 对方分支侧正文。
    pub theirs: String,
    /// diff3 的公共祖先侧正文。
    pub base: Option<String>,
    /// `<<<<<<<` 后面的标签（通常是 `HEAD`）。
    pub ours_label: String,
    /// `>>>>>>>` 后面的标签（通常是分支名或提交号）。
    pub theirs_label: String,
    /// `|||||||` 后面的标签。
    pub base_label: Option<String>,
}

/// 写回结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveOutcome {
    /// 被改写的文件（绝对路径）。
    pub path: PathBuf,
    /// 本次选择。
    pub choice: ResolveChoice,
    /// 本次处理的块序号。
    pub resolved_index: usize,
    /// 写回后文件里还剩下的冲突块数。
    pub remaining_conflicts: usize,
    /// 写回前文件里的冲突块总数。
    pub total_conflicts: usize,
    /// 写入的字节数。
    pub bytes_written: usize,
}

impl ResolveOutcome {
    /// 文件里是否已无冲突标记（可以 `git add` 继续了）。
    pub fn is_fully_resolved(&self) -> bool {
        self.remaining_conflicts == 0
    }
}

/// 解析文本里的全部冲突块。
///
/// 没有冲突标记时返回空列表（这是列表接口，不是错误）；标记不成对才是错误。
pub fn parse_conflicts(text: &str) -> GitResult<Vec<ConflictHunk>> {
    let lines = split_lines(text);
    let blocks = scan_blocks(&lines, "")?;
    Ok(blocks
        .iter()
        .map(|block| ConflictHunk {
            index: block.index,
            start_line: block.start + 1,
            ours: join_bodies(&lines, block.ours),
            theirs: join_bodies(&lines, block.theirs),
            base: block.base.map(|range| join_bodies(&lines, range)),
            ours_label: block.ours_label.clone(),
            theirs_label: block.theirs_label.clone(),
            base_label: block.base_label.clone(),
        })
        .collect())
}

/// 在文本上就地解决第 `hunk_index` 个冲突块，返回改写后的完整文本。
pub(crate) fn resolve_text(
    text: &str,
    hunk_index: usize,
    choice: ResolveChoice,
    display_path: &str,
) -> GitResult<ResolvedText> {
    let lines = split_lines(text);
    let blocks = scan_blocks(&lines, display_path)?;
    if blocks.is_empty() {
        return Err(GitError::NoConflictMarkers {
            path: display_path.to_string(),
        });
    }
    if hunk_index >= blocks.len() {
        return Err(GitError::HunkOutOfRange {
            path: display_path.to_string(),
            index: hunk_index,
            count: blocks.len(),
        });
    }
    let dominant = dominant_eol(text);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut next_block = 0;
    while cursor < lines.len() {
        let pending = blocks.get(next_block).filter(|block| block.start == cursor);
        let Some(current) = pending else {
            if let Some(line) = lines.get(cursor) {
                out.push_str(line.body);
                out.push_str(line.ending);
            }
            cursor += 1;
            continue;
        };
        if current.index == hunk_index {
            let pieces = match choice {
                ResolveChoice::Ours => slice_of(&lines, current.ours),
                ResolveChoice::Theirs => slice_of(&lines, current.theirs),
                ResolveChoice::Both => {
                    let mut joined = slice_of(&lines, current.ours);
                    joined.extend_from_slice(&slice_of(&lines, current.theirs));
                    joined
                }
            };
            push_pieces(&mut out, &pieces, dominant);
        } else {
            // 未选中的块原样保留（含标记行），这样下一次还能继续列举。
            for line in lines.get(cursor..=current.end).unwrap_or_default() {
                out.push_str(line.body);
                out.push_str(line.ending);
            }
        }
        cursor = current.end + 1;
        next_block += 1;
    }
    Ok(ResolvedText {
        // 恰好少一个：本次解决的是一个完整的块，其余块原样保留。这里刻意不用
        // 「重新扫描输出文本」来数，因为正文里可能自带一行 `<<<<<<<`（例如有人把
        // 冲突标记提交进了仓库），重扫会把它当成新块而给出永远不归零的计数。
        remaining_conflicts: blocks.len() - 1,
        total_conflicts: blocks.len(),
        text: out,
    })
}

/// 原子写回：同目录临时文件 + `rename`，并保留原文件权限位。
pub(crate) fn write_atomic(path: &Path, contents: &str) -> GitResult<usize> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "conflict".to_string());
    let suffix = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{file_name}.melody-{}-{suffix}.tmp",
        std::process::id()
    ));

    let permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    if let Err(source) = fs::write(&temp, contents.as_bytes()) {
        let _ = fs::remove_file(&temp);
        return Err(GitError::io(temp.display(), &source));
    }
    if let Some(permissions) = permissions {
        // 权限设置失败不影响内容正确性，但会让脚本丢掉可执行位，所以要报错。
        if let Err(source) = fs::set_permissions(&temp, permissions) {
            let _ = fs::remove_file(&temp);
            return Err(GitError::io(temp.display(), &source));
        }
    }
    if let Err(source) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(GitError::io(path.display(), &source));
    }
    Ok(contents.len())
}

/// `resolve_text` 的产物。
pub(crate) struct ResolvedText {
    pub text: String,
    pub remaining_conflicts: usize,
    pub total_conflicts: usize,
}

// ── 内部实现 ────────────────────────────────────────────────────────────────

/// 一行（正文 + 行尾）。行尾单独存是为了原样写回，不改变文件的换行风格。
struct RawLine<'a> {
    body: &'a str,
    ending: &'a str,
}

struct Block {
    index: usize,
    start: usize,
    end: usize,
    ours: (usize, usize),
    base: Option<(usize, usize)>,
    theirs: (usize, usize),
    ours_label: String,
    theirs_label: String,
    base_label: Option<String>,
}

fn split_lines(text: &str) -> Vec<RawLine<'_>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        if byte != b'\n' {
            continue;
        }
        let line = text.get(start..index).unwrap_or_default();
        let (body, ending) = match line.strip_suffix('\r') {
            Some(body) => (body, "\r\n"),
            None => (line, "\n"),
        };
        lines.push(RawLine { body, ending });
        start = index + 1;
    }
    if start < text.len() {
        lines.push(RawLine {
            body: text.get(start..).unwrap_or_default(),
            ending: "",
        });
    }
    lines
}

fn marker_label<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(marker)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix(' ').map(str::trim)
}

fn scan_blocks(lines: &[RawLine<'_>], path: &str) -> GitResult<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut cursor = 0;
    while cursor < lines.len() {
        let Some(ours_label) =
            marker_label(lines.get(cursor).map(|l| l.body).unwrap_or(""), MARKER_OURS)
        else {
            cursor += 1;
            continue;
        };
        let start = cursor;
        let mut probe = cursor + 1;
        let ours_start = probe;
        while probe < lines.len() {
            let body = lines.get(probe).map(|line| line.body).unwrap_or("");
            if marker_label(body, MARKER_SEP).is_some()
                || marker_label(body, MARKER_BASE).is_some()
                || marker_label(body, MARKER_THEIRS).is_some()
            {
                break;
            }
            probe += 1;
        }
        if probe >= lines.len() {
            return Err(malformed(path, start));
        }
        let ours_end = probe;
        let mut base = None;
        let mut base_label = None;
        if let Some(label) =
            marker_label(lines.get(probe).map(|l| l.body).unwrap_or(""), MARKER_BASE)
        {
            base_label = Some(label.to_string());
            probe += 1;
            let base_start = probe;
            while probe < lines.len() {
                let body = lines.get(probe).map(|line| line.body).unwrap_or("");
                if marker_label(body, MARKER_SEP).is_some() {
                    break;
                }
                probe += 1;
            }
            if probe >= lines.len() {
                return Err(malformed(path, start));
            }
            base = Some((base_start, probe));
        }
        if marker_label(lines.get(probe).map(|l| l.body).unwrap_or(""), MARKER_SEP).is_none() {
            return Err(malformed(path, start));
        }
        probe += 1;
        let theirs_start = probe;
        while probe < lines.len() {
            let body = lines.get(probe).map(|line| line.body).unwrap_or("");
            if marker_label(body, MARKER_THEIRS).is_some() {
                break;
            }
            probe += 1;
        }
        if probe >= lines.len() {
            return Err(malformed(path, start));
        }
        let theirs_end = probe;
        let theirs_label = marker_label(
            lines.get(probe).map(|l| l.body).unwrap_or(""),
            MARKER_THEIRS,
        )
        .unwrap_or("")
        .to_string();
        let end = probe;
        blocks.push(Block {
            index: blocks.len(),
            start,
            end,
            ours: (ours_start, ours_end),
            base,
            theirs: (theirs_start, theirs_end),
            ours_label: ours_label.to_string(),
            theirs_label,
            base_label,
        });
        cursor = end + 1;
    }
    Ok(blocks)
}

fn malformed(path: &str, start: usize) -> GitError {
    GitError::MalformedConflict {
        path: path.to_string(),
        line: start + 1,
    }
}

fn slice_of<'a>(lines: &'a [RawLine<'a>], range: (usize, usize)) -> Vec<&'a RawLine<'a>> {
    lines
        .get(range.0..range.1)
        .map(|slice| slice.iter().collect())
        .unwrap_or_default()
}

fn push_pieces(out: &mut String, pieces: &[&RawLine<'_>], dominant: &str) {
    for (index, line) in pieces.iter().enumerate() {
        out.push_str(line.body);
        let is_last = index + 1 == pieces.len();
        if is_last {
            // 最后一行保留它原本的行尾：只有它可能真的位于文件末尾（无换行）。
            out.push_str(line.ending);
        } else if line.ending.is_empty() {
            out.push_str(dominant);
        } else {
            out.push_str(line.ending);
        }
    }
}

fn join_bodies(lines: &[RawLine<'_>], range: (usize, usize)) -> String {
    lines
        .get(range.0..range.1)
        .map(|slice| {
            slice
                .iter()
                .map(|line| line.body)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn dominant_eol(text: &str) -> &'static str {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        if index > 0 && bytes.get(index - 1) == Some(&b'\r') {
            crlf += 1;
        } else {
            lf += 1;
        }
    }
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const CONFLICTED: &str = concat!(
        "头部\n",
        "<<<<<<< HEAD\n",
        "我们的第一行\n",
        "我们的第二行\n",
        "=======\n",
        "对方的第一行\n",
        ">>>>>>> feature/x\n",
        "尾部\n",
    );

    #[test]
    fn lists_hunks_with_labels_and_sides() -> TestResult {
        let hunks = parse_conflicts(CONFLICTED)?;
        assert_eq!(hunks.len(), 1);
        let hunk = hunks.first().ok_or("缺少冲突块")?;
        assert_eq!(hunk.index, 0);
        assert_eq!(hunk.start_line, 2);
        assert_eq!(hunk.ours_label, "HEAD");
        assert_eq!(hunk.theirs_label, "feature/x");
        assert_eq!(hunk.ours, "我们的第一行\n我们的第二行");
        assert_eq!(hunk.theirs, "对方的第一行");
        assert!(hunk.base.is_none());
        Ok(())
    }

    #[test]
    fn resolves_ours_theirs_and_both() -> TestResult {
        let ours = resolve_text(CONFLICTED, 0, ResolveChoice::Ours, "x")?;
        assert_eq!(ours.text, "头部\n我们的第一行\n我们的第二行\n尾部\n");
        assert_eq!(ours.remaining_conflicts, 0);

        let theirs = resolve_text(CONFLICTED, 0, ResolveChoice::Theirs, "x")?;
        assert_eq!(theirs.text, "头部\n对方的第一行\n尾部\n");

        let both = resolve_text(CONFLICTED, 0, ResolveChoice::Both, "x")?;
        assert_eq!(
            both.text,
            "头部\n我们的第一行\n我们的第二行\n对方的第一行\n尾部\n"
        );
        Ok(())
    }

    #[test]
    fn keeps_unselected_hunks_byte_for_byte() -> TestResult {
        let text = concat!(
            "<<<<<<< HEAD\n",
            "a1\n",
            "=======\n",
            "b1\n",
            ">>>>>>> other\n",
            "中间\n",
            "<<<<<<< HEAD\n",
            "a2\n",
            "=======\n",
            "b2\n",
            ">>>>>>> other\n",
        );
        let resolved = resolve_text(text, 1, ResolveChoice::Theirs, "x")?;
        assert_eq!(
            resolved.text,
            "<<<<<<< HEAD\na1\n=======\nb1\n>>>>>>> other\n中间\nb2\n"
        );
        assert_eq!(resolved.remaining_conflicts, 1);
        assert_eq!(resolved.total_conflicts, 2);
        Ok(())
    }

    #[test]
    fn preserves_crlf_line_endings() -> TestResult {
        let text = "<<<<<<< HEAD\r\nours\r\n=======\r\ntheirs\r\n>>>>>>> other\r\n尾\r\n";
        let resolved = resolve_text(text, 0, ResolveChoice::Both, "x")?;
        assert_eq!(resolved.text, "ours\r\ntheirs\r\n尾\r\n");
        Ok(())
    }

    #[test]
    fn handles_diff3_base_section() -> TestResult {
        let text = concat!(
            "<<<<<<< HEAD\n",
            "ours\n",
            "||||||| merged common ancestors\n",
            "base\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> other\n",
        );
        let hunks = parse_conflicts(text)?;
        let hunk = hunks.first().ok_or("缺少冲突块")?;
        assert_eq!(hunk.base.as_deref(), Some("base"));
        assert_eq!(hunk.base_label.as_deref(), Some("merged common ancestors"));
        let resolved = resolve_text(text, 0, ResolveChoice::Theirs, "x")?;
        assert_eq!(resolved.text, "theirs\n");
        Ok(())
    }

    #[test]
    fn rejects_out_of_range_index() -> TestResult {
        let Err(error) = resolve_text(CONFLICTED, 3, ResolveChoice::Ours, "x") else {
            return Err("越界索引必须报错".into());
        };
        assert_eq!(error.kind(), crate::error::GitErrorKind::HunkOutOfRange);
        Ok(())
    }

    #[test]
    fn rejects_file_without_markers() -> TestResult {
        let Err(error) = resolve_text("干干净净\n", 0, ResolveChoice::Ours, "x") else {
            return Err("无冲突标记必须报错".into());
        };
        assert_eq!(error.kind(), crate::error::GitErrorKind::NoConflictMarkers);
        Ok(())
    }

    #[test]
    fn rejects_unterminated_block() -> TestResult {
        let Err(error) = resolve_text("<<<<<<< HEAD\nours\n", 0, ResolveChoice::Ours, "x") else {
            return Err("不完整冲突块必须报错".into());
        };
        assert_eq!(error.kind(), crate::error::GitErrorKind::MalformedConflict);
        Ok(())
    }

    #[test]
    fn eight_equals_is_not_a_separator() -> TestResult {
        let text = concat!(
            "<<<<<<< HEAD\n",
            "========\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> other\n",
        );
        let hunks = parse_conflicts(text)?;
        let hunk = hunks.first().ok_or("缺少冲突块")?;
        // `========` 是正文，不是分隔符。
        assert_eq!(hunk.ours, "========");
        Ok(())
    }
}
