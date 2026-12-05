//! 文件树扫描与文本读取。
//!
//! 两条硬约束来自需求：
//!
//! - **跳过重目录**：`.git` / `node_modules` / `target` 一律不进树（一个 iOS
//!   工程扫进 `node_modules` 就够把 1 MiB 帧撑爆）；
//! - **单目录 ≤ 500 项、读取 ≤ 16 KiB**：超限不是错误，而是「截断 + 中文提示」，
//!   让用户看到「这里还有东西」而不是一片空白。
//!
//! 限制：宿主目前没有把文件树展开事件回传给插件（`TreeNodeToggled` 只在 UI
//! 内部折叠），因此这里预扫两层：根 + 每个子目录的一层。既保持「打开工作区
//! 立即可用」，又不会把整棵树读进内存。

use std::path::{Path, PathBuf};

use agents_ui::FileNodeVm;

/// 单目录最多列出的条目数。
pub const MAX_ENTRIES_PER_DIR: usize = 500;
/// 单个文件最多读取的字节数（与 `code-view` 的上限一致）。
pub const MAX_FILE_BYTES: usize = 16 * 1024;
/// 预扫深度：根 + 一层子目录。
pub const TREE_DEPTH: usize = 2;

/// 不进入文件树的目录名。
pub const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".svn", ".hg"];

/// 扫描一个工作区根目录。
pub fn scan_tree(root: &Path) -> Vec<FileNodeVm> {
    scan_dir(root, 0)
}

fn scan_dir(dir: &Path, depth: usize) -> Vec<FileNodeVm> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in read_dir.flatten().take(MAX_ENTRIES_PER_DIR + 1) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && name != ".github" {
            // 隐藏文件不进树（`.DS_Store` 之类只会制造噪音）；`.github` 例外，
            // 它是工程配置而不是缓存。
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        if is_dir && SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        // 不跟随符号链接：一个指向 `/` 的链接会让扫描无限展开。
        if file_type.is_symlink() {
            continue;
        }
        entries.push((name, path, is_dir));
    }
    entries.sort_by(|left, right| {
        right
            .2
            .cmp(&left.2)
            .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
    });
    let truncated = entries.len() > MAX_ENTRIES_PER_DIR;
    entries.truncate(MAX_ENTRIES_PER_DIR);

    let mut nodes: Vec<FileNodeVm> = entries
        .into_iter()
        .map(|(name, path, is_dir)| {
            let children = if is_dir && depth + 1 < TREE_DEPTH {
                scan_dir(&path, depth + 1)
            } else {
                Vec::new()
            };
            FileNodeVm {
                path: path.to_string_lossy().to_string(),
                label: name,
                is_dir,
                expanded: false,
                children,
            }
        })
        .collect();

    if truncated {
        nodes.push(FileNodeVm {
            path: dir.join("__truncated__").to_string_lossy().to_string(),
            label: format!("（仅显示前 {MAX_ENTRIES_PER_DIR} 项）"),
            is_dir: false,
            expanded: false,
            children: Vec::new(),
        });
    }
    nodes
}

/// 读取文本文件，最多 [`MAX_FILE_BYTES`] 字节。
///
/// 返回 `(内容, 是否被截断)`。截断保证落在 UTF-8 字符边界上，并在末尾追加
/// 一条中文提示 —— 半个汉字会让宿主的 `code-view` 直接报错。
pub fn read_text_limited(path: &Path) -> std::io::Result<(String, bool)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; MAX_FILE_BYTES + 1];
    let mut filled = 0usize;
    loop {
        if filled == buffer.len() {
            break;
        }
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    let truncated = filled > MAX_FILE_BYTES;
    let used = filled.min(MAX_FILE_BYTES);
    let mut text = match std::str::from_utf8(&buffer[..used]) {
        Ok(text) => text.to_string(),
        Err(error) => {
            let valid = error.valid_up_to();
            std::str::from_utf8(&buffer[..valid])
                .map(str::to_string)
                .unwrap_or_default()
        }
    };
    if truncated {
        text.push_str(&format!(
            "\n\n…（文件超过 {} KiB，已截断；请在本地编辑器中查看完整内容）",
            MAX_FILE_BYTES / 1024
        ));
    }
    Ok((text, truncated))
}

/// 根据扩展名猜一个 `code-view` 的 `language`。
pub fn language_for(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let language = match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "py" => "python",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "swift" => "swift",
        "c" => "c",
        "h" => "c",
        "cc" | "cpp" | "hpp" | "cxx" => "cpp",
        "sh" | "bash" | "zsh" => "bash",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "sql" => "sql",
        "xml" => "xml",
        "diff" | "patch" => "diff",
        _ => "text",
    };
    language.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_skips_heavy_dirs_and_hidden_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("src"))?;
        std::fs::create_dir_all(dir.path().join("node_modules/pkg"))?;
        std::fs::create_dir_all(dir.path().join(".git"))?;
        std::fs::write(dir.path().join("src/main.rs"), b"fn main() {}")?;
        std::fs::write(dir.path().join("README.md"), b"# hi")?;
        std::fs::write(dir.path().join(".DS_Store"), b"x")?;
        let nodes = scan_tree(dir.path());
        assert!(nodes.iter().any(|node| node.label == "src"));
        assert!(nodes.iter().any(|node| node.label == "README.md"));
        assert!(!nodes.iter().any(|node| node.label == "node_modules"));
        assert!(!nodes.iter().any(|node| node.label == ".git"));
        assert!(!nodes.iter().any(|node| node.label == ".DS_Store"));
        let src = nodes.iter().find(|node| node.label == "src");
        assert!(src.map(|node| node.children.len() == 1).unwrap_or(false));
        Ok(())
    }

    #[test]
    fn text_reader_truncates_on_char_boundary() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("big.txt");
        let content = "汉".repeat(MAX_FILE_BYTES);
        std::fs::write(&path, content.as_bytes())?;
        let (text, truncated) = read_text_limited(&path)?;
        assert!(truncated);
        assert!(text.contains("已截断"));
        assert!(text.len() > MAX_FILE_BYTES);
        Ok(())
    }

    #[test]
    fn small_file_is_not_truncated() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.rs");
        std::fs::write(&path, b"fn a() {}")?;
        let (text, truncated) = read_text_limited(&path)?;
        assert_eq!(text, "fn a() {}");
        assert!(!truncated);
        Ok(())
    }

    #[test]
    fn languages_are_guessed_from_extensions() {
        assert_eq!(language_for(Path::new("a.rs")), "rust");
        assert_eq!(language_for(Path::new("a.unknownext")), "text");
    }
}
