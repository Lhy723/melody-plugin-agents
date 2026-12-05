//! 并排（side-by-side）视图的行对齐。
//!
//! 对齐规则只有一条：**在一个 hunk 内，连续的删除段与紧随其后的连续新增段逐行配对**。
//! 这是所有代码托管平台并排视图的共同做法 —— 一段 3 删 1 增的替换会渲染成
//! 「3 行变更，其中后两行只有左侧有内容」，而不是「1 行变更 + 2 行凭空消失」。
//!
//! 行号两套各自独立计数：左侧数旧文件、右侧数新文件，空位保留 `None` 交给渲染层画占位。

use crate::diff::{DiffLineKind, FileDiff};

/// 一份文件的并排视图。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SideBySide {
    /// 逐行对齐结果。
    pub rows: Vec<SideRow>,
}

impl SideBySide {
    /// 行数。
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// 并排视图的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideRow {
    /// 左侧（旧文件）行号。
    pub left_no: Option<u32>,
    /// 左侧正文。
    pub left_text: Option<String>,
    /// 右侧（新文件）行号。
    pub right_no: Option<u32>,
    /// 右侧正文。
    pub right_text: Option<String>,
    /// 行的种类。
    pub kind: SideRowKind,
    /// 所属 hunk 序号（0 基），用于渲染 hunk 分隔条。
    pub hunk_index: usize,
}

/// 并排视图的行种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SideRowKind {
    /// 两侧相同。
    Context,
    /// 仅右侧有（新增）。
    Added,
    /// 仅左侧有（删除）。
    Removed,
    /// 两侧都有但内容不同（变更）。
    Changed,
}

/// 把一个文件的 diff 排成并排视图。
pub fn to_side_by_side(file: &FileDiff) -> SideBySide {
    let mut rows = Vec::new();
    for (hunk_index, hunk) in file.hunks.iter().enumerate() {
        let mut old_no = hunk.old_start;
        let mut new_no = hunk.new_start;
        let mut cursor = 0;
        while cursor < hunk.lines.len() {
            let line = &hunk.lines[cursor];
            if line.kind == DiffLineKind::Context {
                rows.push(SideRow {
                    left_no: Some(old_no),
                    left_text: Some(line.text.clone()),
                    right_no: Some(new_no),
                    right_text: Some(line.text.clone()),
                    kind: SideRowKind::Context,
                    hunk_index,
                });
                old_no += 1;
                new_no += 1;
                cursor += 1;
                continue;
            }

            let removed_start = cursor;
            while cursor < hunk.lines.len() && hunk.lines[cursor].kind == DiffLineKind::Removed {
                cursor += 1;
            }
            let removed = hunk.lines.get(removed_start..cursor).unwrap_or_default();
            let added_start = cursor;
            while cursor < hunk.lines.len() && hunk.lines[cursor].kind == DiffLineKind::Added {
                cursor += 1;
            }
            let added = hunk.lines.get(added_start..cursor).unwrap_or_default();

            let pairs = removed.len().max(added.len());
            for offset in 0..pairs {
                let left = removed.get(offset);
                let right = added.get(offset);
                let left_no = left.map(|_| {
                    let number = old_no;
                    old_no += 1;
                    number
                });
                let right_no = right.map(|_| {
                    let number = new_no;
                    new_no += 1;
                    number
                });
                let kind = match (left.is_some(), right.is_some()) {
                    (true, true) => SideRowKind::Changed,
                    (true, false) => SideRowKind::Removed,
                    (false, true) => SideRowKind::Added,
                    (false, false) => continue,
                };
                rows.push(SideRow {
                    left_no,
                    left_text: left.map(|line| line.text.clone()),
                    right_no,
                    right_text: right.map(|line| line.text.clone()),
                    kind,
                    hunk_index,
                });
            }
        }
    }
    SideBySide { rows }
}

impl FileDiff {
    /// 便捷方法：等价于 [`to_side_by_side`]。
    pub fn to_side_by_side(&self) -> SideBySide {
        to_side_by_side(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn aligns_replaced_lines_into_changed_rows() -> TestResult {
        let text = concat!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,4 +1,4 @@\n",
            " keep\n",
            "-old one\n",
            "-old two\n",
            "+new one\n",
            "+new two\n",
            " tail\n",
        );
        let diffs = parse_unified_diff(text);
        let file = diffs.find("x").ok_or("缺少文件条目")?;
        let side = to_side_by_side(file);
        assert_eq!(side.len(), 4);
        let second = side.rows.get(1).ok_or("缺少第二行")?;
        assert_eq!(second.kind, SideRowKind::Changed);
        assert_eq!(second.left_no, Some(2));
        assert_eq!(second.right_no, Some(2));
        assert_eq!(second.left_text.as_deref(), Some("old one"));
        assert_eq!(second.right_text.as_deref(), Some("new one"));
        Ok(())
    }

    #[test]
    fn pad_rows_when_one_side_is_shorter() -> TestResult {
        let text = concat!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,3 +1,1 @@\n",
            "-a\n",
            "-b\n",
            "+c\n",
        );
        let diffs = parse_unified_diff(text);
        let file = diffs.find("x").ok_or("缺少文件条目")?;
        let side = to_side_by_side(file);
        assert_eq!(side.len(), 2);
        let first = side.rows.first().ok_or("缺少首行")?;
        assert_eq!(first.kind, SideRowKind::Changed);
        assert_eq!(first.right_text.as_deref(), Some("c"));
        let second = side.rows.get(1).ok_or("缺少次行")?;
        assert_eq!(second.kind, SideRowKind::Removed);
        assert_eq!(second.right_no, None);
        assert_eq!(second.left_no, Some(2));
        Ok(())
    }

    #[test]
    fn pure_insertion_has_no_left_numbers() -> TestResult {
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,0 +1,2 @@\n+a\n+b\n";
        let diffs = parse_unified_diff(text);
        let file = diffs.find("x").ok_or("缺少文件条目")?;
        let side = to_side_by_side(file);
        assert_eq!(side.len(), 2);
        assert!(side.rows.iter().all(|row| row.kind == SideRowKind::Added));
        assert!(side.rows.iter().all(|row| row.left_no.is_none()));
        assert_eq!(side.rows.first().and_then(|row| row.right_no), Some(1));
        Ok(())
    }
}
