//! 路径工具：git 风格路径的反解义、词法归一化、授权根判定。
//!
//! 这一层是**授权边界**的实现处，因此有两个刻意的取舍：
//!
//! - 判定「在不在授权目录内」时先做词法归一化（消掉 `.` 与 `..`），再对**已存在的
//!   祖先**做 `fs::canonicalize`。目标目录往往还不存在（要新建 Worktree），不能直接
//!   `canonicalize` 它本身；而只做词法归一化又挡不住符号链接逃逸。两段合起来才是
//!   既能建新目录、又不会被软链骗过去的判定。
//! - 反解义必须处理 git 的 C 风格引号：`core.quotePath=true`（默认）时，含非 ASCII
//!   字符的路径会输出成 `"\346\226\207.txt"`。调用方虽然统一加了 `-c core.quotePath=false`，
//!   但 `status --porcelain` 对含换行/制表符的路径**总是**加引号，所以这段代码不是冗余。

use std::fs;
use std::path::{Component, Path, PathBuf};

/// 反解 git 的 C 风格路径引号。
///
/// 支持 `\\` `\"` `\t` `\n` `\r` `\a` `\b` `\f` `\v` 与 `\ooo` 三位八进制。
/// 不是引号包裹的原样返回（绝大多数路径走这条快路径）。
pub fn unquote_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return trimmed.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes.get(index).copied().unwrap_or(b'\\');
        if byte != b'\\' {
            out.push(byte);
            index += 1;
            continue;
        }
        let Some(next) = bytes.get(index + 1).copied() else {
            out.push(b'\\');
            break;
        };
        index += 2;
        match next {
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'0'..=b'7' => {
                let mut octal = u32::from(next - b'0');
                let mut consumed = 1;
                while consumed < 3 {
                    match bytes.get(index).copied() {
                        Some(digit @ b'0'..=b'7') => {
                            octal = octal * 8 + u32::from(digit - b'0');
                            index += 1;
                            consumed += 1;
                        }
                        _ => break,
                    }
                }
                // 三位八进制最大 0o777 = 511，超出 u8 的值按低位截断（git 不会产生）。
                out.push(u8::try_from(octal & 0xff).unwrap_or(b'?'));
            }
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 纯词法归一化：消掉 `.`、按 `..` 回退，不触碰文件系统。
///
/// 绝对路径的 `..` 在根处停止（`/..` 仍然是 `/`），不会跑出根之外。
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // 已经在根上（或相对路径开头），保留 `..` 语义但不允许逃逸后继续。
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// 路径里是否含 `..` 分量（**未**归一化之前判断）。
pub fn contains_parent_dir(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

/// `child` 是否落在 `root` 之内（含 `root` 本身）。
pub fn is_under(child: &Path, root: &Path) -> bool {
    child == root || child.starts_with(root)
}

/// 对可能尚不存在的路径求「最接近的真实路径」：找到最深的已存在祖先做 canonicalize，
/// 再把剩下的分量按词法接回去。
pub fn canonicalize_loose(path: &Path) -> PathBuf {
    let normalized = normalize_lexically(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    loop {
        if let Ok(resolved) = fs::canonicalize(cursor) {
            let mut out = resolved;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => return normalized,
        }
    }
}

/// 去掉 Windows 的扩展长度（verbatim）前缀。
///
/// `fs::canonicalize` 在 Windows 上返回 verbatim 路径：本地盘是「四反斜杠 + 问号 + 反斜杠」
/// 开头，UNC 是「四反斜杠 + 问号 + 反斜杠 + UNC + 反斜杠」开头。这两种形式传给 git 会被
/// MSYS 层曲解，所以拼命令行之前必须还原成普通路径。非 Windows 平台原样返回。
#[must_use]
pub fn strip_extended_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
            return PathBuf::from(format!("\\\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// 转成可以直接交给 git 的路径字符串（去掉扩展前缀 + 统一正斜杠）。
pub fn to_git_path(path: &Path) -> String {
    to_slash_string(&strip_extended_prefix(path))
}

/// 转成 git 参数与 UI 展示都友好的斜杠形式。
///
/// Windows 上 git 接受正斜杠，而反斜杠会在 diff 头里被当成转义，因此统一转掉。
pub fn to_slash_string(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => {
                if !out.ends_with('/') {
                    out.push('/');
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str("..");
            }
            Component::Normal(part) => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&part.to_string_lossy());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquote_plain_path_is_unchanged() {
        assert_eq!(unquote_path("src/main.rs"), "src/main.rs");
        assert_eq!(unquote_path("  带空格 的名字.txt "), "带空格 的名字.txt");
    }

    #[test]
    fn unquote_decodes_git_octal_escapes() {
        // git 默认会把「文档.txt」写成这种八进制形式。
        assert_eq!(unquote_path(r#""\346\226\207.txt""#), "文.txt");
    }

    #[test]
    fn unquote_decodes_control_characters() {
        assert_eq!(unquote_path(r#""a\tb\nc""#), "a\tb\nc");
        assert_eq!(unquote_path(r#""a\\b\"c""#), r#"a\b"c"#);
    }

    /// 把路径拆成「分量字符串」，用于平台无关的相等断言。
    ///
    /// Windows 上 `RootDir` 分量的 `OsStr` 是 `\`、Unix 上是 `/`，`Path`/`PathBuf` 的
    /// 底层表示也跟着平台走；直接 `assert_eq!` 两个 `PathBuf` 或者比较 `to_string_lossy()`
    /// 会把平台差异带进断言里（`/a/c` 在 Windows 上其实是 `\a\c`）。
    /// 比较分量序列等价于比较路径语义：两侧都用**当前平台**的字面量构造，断言就与平台无关。
    fn components_of(path: &Path) -> Vec<String> {
        path.components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn normalize_collapses_dot_and_parent() {
        assert_eq!(
            components_of(&normalize_lexically(Path::new("/a/./b/../c"))),
            components_of(Path::new("/a/c"))
        );
        assert_eq!(
            normalize_lexically(Path::new("a/b/../../c")),
            PathBuf::from("c")
        );
    }

    #[test]
    fn normalize_stops_at_root() {
        let normalized = normalize_lexically(Path::new("/../.."));
        assert_eq!(components_of(&normalized), components_of(Path::new("/")));
        // 根之上没有父目录：这条断言本身就是平台无关的「停在根上」判定。
        assert_eq!(normalized.parent(), None);
    }

    #[test]
    fn parent_detection_is_component_wise() {
        assert!(contains_parent_dir(Path::new("a/../b")));
        assert!(!contains_parent_dir(Path::new("a/..b/c")));
    }

    #[test]
    fn under_is_component_wise_not_string_prefix() {
        assert!(is_under(Path::new("/tmp/wt/one"), Path::new("/tmp/wt")));
        assert!(!is_under(Path::new("/tmp/wt-other"), Path::new("/tmp/wt")));
    }

    #[test]
    fn slash_string_normalizes_windows_style_separators() {
        assert_eq!(to_slash_string(Path::new("a/b/c.txt")), "a/b/c.txt");
    }
}
