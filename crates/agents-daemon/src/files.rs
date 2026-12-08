//! 文件树扫描与文本读取。
//!
//! 两条硬约束来自需求：
//!
//! - **跳过重目录**：`.git` / `node_modules` / `target` 一律不进树（一个 iOS
//!   工程扫进 `node_modules` 就够把 1 MiB 帧撑爆）；
//! - **单目录 ≤ 500 项、可编辑读取 ≤ 256 KiB**：超限不是错误，而是「截断 + 中文
//!   提示」，让用户看到「这里还有东西」而不是一片空白。
//!
//! 打开（而不是「扫描」）还有三条硬规则，见 [`open_text`]：超过 8 MiB 直接
//! 拒绝；256 KiB 以上的文件只读展示（宿主的 `CodeEditor` 上限是 256 KiB 字符）；
//! 非 UTF-8 只读展示。**只读文件不允许保存** —— 否则把截断后的前 256 KiB
//! 写回去，等于亲手删掉文件尾部。
//!
//! 懒加载：根目录只扫一层，用户展开某个目录时 UI 发 `LoadTreeChildren`，
//! daemon 只读那一层（[`scan_children`]）。任意深度的项目都能按需展开，内存
//! 里始终只有「用户真正看过的目录」。文件名搜索走 [`search_files`]，按需遍历
//! 并返回匹配路径组成的树，不依赖前端已经展开到哪一层。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use agents_ui::FileNodeVm;

/// 单目录最多列出的条目数。
pub const MAX_ENTRIES_PER_DIR: usize = 500;
/// 单个文件最多读取的字节数（与宿主 `CodeEditor` 的 256 KiB 字符上限对齐）。
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// 拒绝打开的大小上限：超过它的文件不读、不进编辑区。
pub const MAX_OPEN_BYTES: u64 = 8 * 1024 * 1024;
/// `code-view`（只读高亮视图）单次 props 的字节上限：超过它的内容只截断展示。
pub const MAX_VIEW_BYTES: usize = 16 * 1024;
/// 文件名搜索的最大命中数（超出截断并提示）。
pub const MAX_SEARCH_RESULTS: usize = 200;
/// 文件名搜索的最大目录深度（防止软链接/超深仓库把搜索拖死）。
pub const MAX_SEARCH_DEPTH: usize = 12;

/// 超过 [`MAX_OPEN_BYTES`] 时的固定中文原因（调用方原样展示）。
pub const TOO_LARGE_NOTICE: &str = "文件超过 8 MiB，已拒绝打开";
/// 大文件截断预览时的固定中文提示。
pub const TRUNCATED_NOTICE: &str = "文件超过 256 KiB，只读展示前 256 KiB";
/// 非 UTF-8 文本的固定中文提示。
pub const NON_UTF8_NOTICE: &str = "非 UTF-8 文本，只读展示";

/// 文件在磁盘上的「身份」：大小 + 修改时间。
///
/// 打开时记一份，保存前重新 stat 再比一次 —— 不一致就是「外部修改」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    /// 字节数。
    pub size: u64,
    /// 修改时间（取不到时为空）。
    pub mtime: Option<SystemTime>,
}

impl FileMeta {
    /// 与另一次 stat 的结果是否一致（`mtime` 取不到时只比大小）。
    pub fn matches(&self, other: &Self) -> bool {
        self.size == other.size
            && match self.mtime {
                Some(mtime) => other.mtime == Some(mtime),
                None => true,
            }
    }
}

/// 一次成功的「打开」结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFile {
    /// 展示内容（最多前 256 KiB）。
    pub content: String,
    /// 是否允许写回（大文件 / 非 UTF-8 为 false）。
    pub editable: bool,
    /// 内容是否被截断（`size > 256 KiB`）。
    pub truncated: bool,
    /// 只读原因；可编辑时为空。
    pub notice: String,
    /// 打开时的磁盘状态（保存时用来检测外部修改）。
    pub meta: FileMeta,
}

/// 不进入文件树的目录名。
pub const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".svn", ".hg"];

/// 扫描一个工作区根目录（只扫一层；子目录在展开时再读）。
pub fn scan_tree(root: &Path) -> Vec<FileNodeVm> {
    scan_dir(root)
}

/// 读取一个目录的直接子节点（懒加载用）。
///
/// 路径必须是一个已存在的目录；文件返回空列表而不是错误（展开事件可能来自
/// 一棵已经过期的树，报错只会制造噪音）。
pub fn scan_children(dir: &Path) -> Vec<FileNodeVm> {
    if !dir.is_dir() {
        return Vec::new();
    }
    scan_dir(dir)
}

fn scan_dir(dir: &Path) -> Vec<FileNodeVm> {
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
        .map(|(name, path, is_dir)| FileNodeVm {
            path: path.to_string_lossy().to_string(),
            label: name,
            is_dir,
            expanded: false,
            children: Vec::new(),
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

/// 按文件名递归搜索（大小写不敏感），返回只包含命中链路的树。
///
/// 只收普通文件：目录名命中不代表用户想打开它，反而会把整棵子树拖进来。
/// 命中上限 [`MAX_SEARCH_RESULTS`]、深度上限 [`MAX_SEARCH_DEPTH`]，两者都是
/// 「截断而不是报错」——搜索是辅助功能，不该因为仓库大就失败。
pub fn search_files(root: &Path, query: &str) -> Vec<FileNodeVm> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    walk_matches(root, &needle, 0, &mut matches);
    if matches.is_empty() {
        return Vec::new();
    }
    build_search_tree(root, &matches)
}

fn walk_matches(dir: &Path, needle: &str, depth: usize, matches: &mut Vec<PathBuf>) {
    if depth >= MAX_SEARCH_DEPTH || matches.len() >= MAX_SEARCH_RESULTS {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in read_dir.flatten().take(MAX_ENTRIES_PER_DIR + 1) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && name != ".github" {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let is_dir = file_type.is_dir();
        if is_dir && SKIP_DIRS.contains(&name.as_str()) {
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
    for (name, path, is_dir) in entries {
        if matches.len() >= MAX_SEARCH_RESULTS {
            return;
        }
        if is_dir {
            walk_matches(&path, needle, depth + 1, matches);
        } else if name.to_lowercase().contains(needle) {
            matches.push(path);
        }
    }
}

/// 把命中路径合并成一棵「只含祖先目录 + 命中文件」的树。
#[derive(Default)]
struct SearchTrie {
    dirs: std::collections::BTreeMap<String, SearchTrie>,
    files: std::collections::BTreeMap<String, PathBuf>,
}

fn build_search_tree(root: &Path, matches: &[PathBuf]) -> Vec<FileNodeVm> {
    let mut trie = SearchTrie::default();
    for path in matches {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let components: Vec<String> = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_string())
            .collect();
        let Some((file, dirs)) = components.split_last() else {
            continue;
        };
        let mut node = &mut trie;
        for dir in dirs {
            node = node.dirs.entry(dir.clone()).or_default();
        }
        node.files.insert(file.clone(), path.clone());
    }
    trie_to_nodes(root, &trie)
}

fn trie_to_nodes(root: &Path, trie: &SearchTrie) -> Vec<FileNodeVm> {
    let mut nodes = Vec::new();
    for (name, child) in &trie.dirs {
        let path = root.join(name);
        nodes.push(FileNodeVm {
            path: path.to_string_lossy().to_string(),
            label: name.clone(),
            is_dir: true,
            expanded: true,
            children: trie_to_nodes(&path, child),
        });
    }
    for (name, path) in &trie.files {
        nodes.push(FileNodeVm {
            path: path.to_string_lossy().to_string(),
            label: name.clone(),
            is_dir: false,
            expanded: false,
            children: Vec::new(),
        });
    }
    nodes
}

/// 打开前的元信息探测：只 stat、不读内容。
///
/// 超过 [`MAX_OPEN_BYTES`] 直接返回 [`TOO_LARGE_NOTICE`]（调用方原样展示）。
/// 标签恢复用它跳过「超限」文件，不必把内容读进来。
pub fn inspect(path: &Path) -> Result<FileMeta, String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("读取文件信息失败：{error}"))?;
    if !metadata.is_file() {
        return Err(format!("`{}` 不是普通文件", path.display()));
    }
    let meta = FileMeta {
        size: metadata.len(),
        mtime: metadata.modified().ok(),
    };
    if meta.size > MAX_OPEN_BYTES {
        return Err(TOO_LARGE_NOTICE.to_string());
    }
    Ok(meta)
}

/// 打开一个文本文件，按三条规则决定「可不可编辑」。
///
/// - `size > 8 MiB` → `Err(`[`TOO_LARGE_NOTICE`]`)`，**不读内容**；
/// - `size > 256 KiB` → 只读，内容取前 256 KiB，提示 [`TRUNCATED_NOTICE`]；
/// - 非 UTF-8 → 只读，内容做有损解码，提示 [`NON_UTF8_NOTICE`]。
///
/// 返回的 [`OpenedFile::meta`] 是**读之前**的 stat 快照：保存时以它为准做
/// 外部修改检测，宁可多拒一次，也不拿旧内容覆盖别人的新改动。
pub fn open_text(path: &Path) -> Result<OpenedFile, String> {
    let meta = inspect(path)?;
    let truncated = meta.size > MAX_FILE_BYTES as u64;
    let limit = if truncated {
        MAX_FILE_BYTES
    } else {
        meta.size as usize
    };
    let mut file = std::fs::File::open(path).map_err(|error| format!("读取文件失败：{error}"))?;
    let mut buffer = vec![0u8; limit];
    let mut filled = 0usize;
    while filled < limit {
        let read = file
            .read(&mut buffer[filled..])
            .map_err(|error| format!("读取文件失败：{error}"))?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    buffer.truncate(filled);

    let (content, non_utf8) = if truncated {
        // 截断点可能落在多字节字符中间：丢掉不完整的尾巴，别让半个汉字
        // 让宿主的 `code-view` 报错。
        (decode_prefix(&buffer), false)
    } else {
        match String::from_utf8(buffer) {
            Ok(text) => (text, false),
            Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), true),
        }
    };
    let (editable, notice) = if truncated {
        (false, TRUNCATED_NOTICE.to_string())
    } else if non_utf8 {
        (false, NON_UTF8_NOTICE.to_string())
    } else {
        (true, String::new())
    };
    Ok(OpenedFile {
        content,
        editable,
        truncated,
        notice,
        meta,
    })
}

/// 把一段「可能被截断」的字节解码成 UTF-8。
///
/// 只在末尾缺字符时报错（`error_len()` 为空）就丢掉尾巴；中间有非法字节则
/// 整体做有损解码，保证预览不中断。
fn decode_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(error) if error.error_len().is_none() => {
            String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// 保存前复核 + 原子写回。
///
/// 依次检查：文件还在 → `size`/`mtime` 与打开时一致 → 当前文件不超过 256 KiB
/// → 当前文件是合法 UTF-8。任何一条不过都**不碰磁盘**；全过才走
/// [`write_atomic`]，成功后返回新的 [`FileMeta`]（覆盖下一轮的比对基准）。
pub fn verify_and_write(
    path: &Path,
    opened_at: FileMeta,
    bytes: &[u8],
) -> Result<FileMeta, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|_| "文件已被删除或不可访问，请重新打开后再保存".to_string())?;
    if !metadata.is_file() {
        return Err("目标不是普通文件，已拒绝保存".to_string());
    }
    let current = FileMeta {
        size: metadata.len(),
        mtime: metadata.modified().ok(),
    };
    if !opened_at.matches(&current) {
        return Err("文件已被外部修改，请重新打开后再保存".to_string());
    }
    // 双保险：打开之后即便元信息对得上，也不允许把大文件 / 二进制文件
    // 当成普通文本覆盖。
    if current.size > MAX_FILE_BYTES as u64 {
        return Err("当前文件已超过 256 KiB，已拒绝保存，请重新打开后只读查看".to_string());
    }
    let existing = std::fs::read(path).map_err(|error| format!("读取文件失败：{error}"))?;
    if std::str::from_utf8(&existing).is_err() {
        return Err("当前文件不是 UTF-8 文本，已拒绝保存".to_string());
    }
    write_atomic(path, bytes, metadata.permissions())
}

/// 临时文件名里自增的序号（同一进程内区分并发保存）。
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 同目录的临时文件名（`.名字.alma-进程-序号.tmp`）。
fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.alma-{}-{unique}.tmp", std::process::id()))
}

/// 原子写：同目录临时文件 → 写满 → 复制原权限 → `rename` 覆盖。
///
/// 目标文件必须已经存在（`permissions` 来自它）。任何一步失败都会删掉临时
/// 文件，原文件保持不变。
pub fn write_atomic(
    path: &Path,
    bytes: &[u8],
    permissions: std::fs::Permissions,
) -> Result<FileMeta, String> {
    let temp = temp_sibling(path);
    let outcome = write_temp(&temp, bytes, permissions).and_then(|()| {
        std::fs::rename(&temp, path).map_err(|error| format!("替换文件失败：{error}"))
    });
    if outcome.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    outcome?;
    let metadata = std::fs::metadata(path).map_err(|error| format!("读取文件信息失败：{error}"))?;
    Ok(FileMeta {
        size: metadata.len(),
        mtime: metadata.modified().ok(),
    })
}

fn write_temp(temp: &Path, bytes: &[u8], permissions: std::fs::Permissions) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .map_err(|error| format!("创建临时文件失败：{error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("写入临时文件失败：{error}"))?;
    file.set_permissions(permissions)
        .map_err(|error| format!("保留文件权限失败：{error}"))?;
    file.sync_all()
        .map_err(|error| format!("刷新临时文件失败：{error}"))?;
    Ok(())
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

/// 把用户给的相对路径拼到根目录下，并拒绝越界写法。
///
/// 只接受普通路径段：绝对路径、`..`、盘符前缀一律拒绝。真正的「解析后仍
/// 在根目录内」由 [`ensure_inside`] 用 canonicalize 再验证一次（防符号链接）。
fn relative_target(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("路径不能为空".to_string());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err("拒绝操作：只接受工作区内的相对路径".to_string());
    }
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            std::path::Component::CurDir => {}
            _ => return Err("拒绝操作：路径不能包含 `..` 或盘符".to_string()),
        }
    }
    Ok(root.join(path))
}

/// 相对路径的最后一段（提示文案用）。
fn display_name(rel: &str) -> &str {
    rel.rsplit(['/', '\\']).next().unwrap_or(rel)
}

/// 解析根目录；“根目录”必须真实存在并且是目录。
fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    let canonical = root
        .canonicalize()
        .map_err(|_| "工作区目录不存在或不可访问".to_string())?;
    if !canonical.is_dir() {
        return Err("工作区根路径不是目录".to_string());
    }
    Ok(canonical)
}

/// 已存在的路径必须落在根目录内（canonicalize 会展开符号链接）。
fn ensure_inside(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|_| "目标不存在或不可访问".to_string())?;
    if !canonical.starts_with(root) {
        return Err("拒绝操作：路径越界，不在工作区内".to_string());
    }
    Ok(canonical)
}

/// 待创建目标的父目录必须落在根目录内。
fn ensure_parent_inside(root: &Path, path: &Path) -> Result<(), String> {
    let Some(mut current) = path.parent() else {
        return Err("路径缺少父目录".to_string());
    };
    // 目标允许尚不存在（新建文件/多级目录）：向上找到最近一个真实存在的
    // 祖先再做 canonicalize，避免「父目录还不存在」被误判成越界。
    loop {
        if current.exists() {
            let canonical = current
                .canonicalize()
                .map_err(|_| "父目录不存在或不可访问".to_string())?;
            if !canonical.starts_with(root) {
                return Err("拒绝操作：路径越界，不在工作区内".to_string());
            }
            return Ok(());
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return Err("父目录不存在或不可访问".to_string()),
        }
    }
}

/// 新建文件：自动创建父目录，已存在则拒绝（不覆盖用户文件）。
pub fn create_file(root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let root = canonical_root(root)?;
    let target = relative_target(&root, rel_path)?;
    ensure_parent_inside(&root, &target)?;
    if target.exists() {
        return Err(format!("{} 已存在，请换一个名字", display_name(rel_path)));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建父目录失败：{error}"))?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|error| format!("新建文件失败：{error}"))?;
    Ok(target)
}

/// 新建目录（允许一次创建多级父目录）。
pub fn create_dir(root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let root = canonical_root(root)?;
    let target = relative_target(&root, rel_path)?;
    if target.exists() {
        return Err(format!("{} 已存在", display_name(rel_path)));
    }
    ensure_parent_inside(&root, &target)?;
    std::fs::create_dir_all(&target).map_err(|error| format!("新建目录失败：{error}"))?;
    Ok(target)
}

/// 重命名/移动一条路径（文件或目录），目标已存在时拒绝。
pub fn rename_entry(root: &Path, old_rel: &str, new_rel: &str) -> Result<PathBuf, String> {
    let root = canonical_root(root)?;
    let source = relative_target(&root, old_rel)?;
    let source = ensure_inside(&root, &source)?;
    if source == root {
        return Err("不能重命名工作区根目录".to_string());
    }
    let target = relative_target(&root, new_rel)?;
    ensure_parent_inside(&root, &target)?;
    if target.exists() {
        return Err(format!("{} 已存在，请换一个名字", display_name(new_rel)));
    }
    std::fs::rename(&source, &target).map_err(|error| format!("重命名失败：{error}"))?;
    Ok(target)
}

/// 删除文件或目录（不跟随符号链接，工作区根目录绝对拒绝）。
pub fn delete_entry(root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let root_canonical = canonical_root(root)?;
    let target = relative_target(&root_canonical, rel_path)?;
    let target = ensure_inside(&root_canonical, &target)?;
    if target == root_canonical {
        return Err("拒绝删除：不能删除工作区根目录".to_string());
    }
    let metadata =
        std::fs::symlink_metadata(&target).map_err(|error| format!("读取目标失败：{error}"))?;
    if metadata.file_type().is_symlink() || metadata.is_file() {
        std::fs::remove_file(&target).map_err(|error| format!("删除失败：{error}"))?;
    } else if metadata.is_dir() {
        std::fs::remove_dir_all(&target).map_err(|error| format!("删除目录失败：{error}"))?;
    } else {
        return Err("目标既不是文件也不是目录".to_string());
    }
    Ok(target)
}

/// 把一条路径移动到目标目录下（保留原文件名）。
pub fn move_entry(root: &Path, src_rel: &str, dst_dir_rel: &str) -> Result<PathBuf, String> {
    let root = canonical_root(root)?;
    let source = relative_target(&root, src_rel)?;
    let source = ensure_inside(&root, &source)?;
    if source == root {
        return Err("不能移动工作区根目录".to_string());
    }
    let dest_dir = relative_target(&root, dst_dir_rel)?;
    let dest_dir = ensure_inside(&root, &dest_dir)?;
    if !dest_dir.is_dir() {
        return Err("目标位置不是目录".to_string());
    }
    let Some(name) = source.file_name() else {
        return Err("无法确定文件名".to_string());
    };
    let target = dest_dir.join(name);
    if target == source {
        return Ok(target);
    }
    if target.exists() {
        return Err(format!("目标目录里已有 {}", name.to_string_lossy()));
    }
    std::fs::rename(&source, &target).map_err(|error| format!("移动失败：{error}"))?;
    Ok(target)
}

/// 在系统文件管理器里定位一条路径（不打开文件本身）。
pub fn reveal_command(path: &Path) -> (&'static str, Vec<String>) {
    #[cfg(target_os = "macos")]
    {
        (
            "open",
            vec!["-R".to_string(), path.to_string_lossy().to_string()],
        )
    }
    #[cfg(target_os = "windows")]
    {
        (
            "explorer",
            vec![format!("/select,{}", path.to_string_lossy())],
        )
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let dir = path.parent().unwrap_or(path);
        ("xdg-open", vec![dir.to_string_lossy().to_string()])
    }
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
        // 根只扫一层：子目录内容等用户展开时再读（懒加载）。
        let src = nodes
            .iter()
            .find(|node| node.label == "src")
            .ok_or("缺少 src")?;
        assert!(src.children.is_empty(), "根扫描不该预读子目录");
        let children = scan_children(&dir.path().join("src"));
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].label, "main.rs");
        Ok(())
    }

    #[test]
    fn search_returns_only_matching_files_and_their_ancestors(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("src/deep"))?;
        std::fs::create_dir_all(dir.path().join("node_modules/pkg"))?;
        std::fs::write(dir.path().join("src/deep/main.rs"), b"fn main() {}")?;
        std::fs::write(dir.path().join("src/lib.rs"), b"")?;
        std::fs::write(dir.path().join("README.md"), b"# hi")?;
        std::fs::write(dir.path().join("node_modules/pkg/main.js"), b"")?;

        let nodes = search_files(dir.path(), "MAIN");
        assert_eq!(nodes.len(), 1, "根下只保留命中链路：{nodes:?}");
        assert_eq!(nodes[0].label, "src");
        assert!(nodes[0].expanded);
        assert_eq!(nodes[0].children[0].label, "deep");
        assert_eq!(nodes[0].children[0].children[0].label, "main.rs");
        assert!(
            search_files(dir.path(), "main")
                .iter()
                .all(|node| node.label != "node_modules"),
            "重目录必须跳过"
        );
        assert!(search_files(dir.path(), "   ").is_empty());
        Ok(())
    }

    #[test]
    fn oversized_preview_truncates_on_char_boundary() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("big.txt");
        // 256 KiB / 3 字节一个汉字：截断点正好落在第三个字节中间。
        let content = "汉".repeat(MAX_FILE_BYTES);
        std::fs::write(&path, content.as_bytes())?;
        let opened = open_text(&path)?;
        assert!(!opened.editable, "超过 256 KiB 必须只读");
        assert!(opened.truncated);
        assert_eq!(opened.notice, TRUNCATED_NOTICE);
        assert!(
            opened.content.len() <= MAX_FILE_BYTES,
            "预览不能超过 256 KiB"
        );
        assert!(
            !opened.content.contains('\u{FFFD}'),
            "截断点必须落在字符边界上"
        );
        assert!(opened.content.starts_with('汉'));
        Ok(())
    }

    #[test]
    fn small_file_is_editable() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.rs");
        std::fs::write(&path, b"fn a() {}")?;
        let opened = open_text(&path)?;
        assert_eq!(opened.content, "fn a() {}");
        assert!(opened.editable);
        assert!(!opened.truncated);
        assert!(opened.notice.is_empty());
        assert_eq!(opened.meta.size, 9);
        assert!(opened.meta.mtime.is_some());
        Ok(())
    }

    #[test]
    fn files_over_five_mib_are_rejected_without_reading() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("huge.bin");
        // 稀疏文件：只占元数据，不真的写 9 MiB 到测试盘。
        let file = std::fs::File::create(&path)?;
        file.set_len(MAX_OPEN_BYTES + 1)?;
        drop(file);
        let error = match open_text(&path) {
            Ok(_) => return Err("超过 8 MiB 必须拒绝打开".into()),
            Err(error) => error,
        };
        assert_eq!(error, TOO_LARGE_NOTICE);
        Ok(())
    }

    #[test]
    fn non_utf8_files_are_read_only_and_lossy() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bin.txt");
        std::fs::write(&path, [0xff, 0xfe, b'h', b'i'])?;
        let opened = open_text(&path)?;
        assert!(!opened.editable);
        assert_eq!(opened.notice, NON_UTF8_NOTICE);
        assert!(opened.content.contains('\u{FFFD}'));
        assert!(opened.content.ends_with("hi"));
        Ok(())
    }

    #[test]
    fn atomic_write_replaces_content_and_keeps_permissions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("note.md");
        std::fs::write(&path, "旧内容")?;
        // 显式设定一个与 umask 无关的权限位，断言写的正是这一位。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path)?.permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&path, permissions)?;
        }
        let permissions = std::fs::metadata(&path)?.permissions();
        let meta = write_atomic(&path, "新内容".as_bytes(), permissions)?;
        assert_eq!(std::fs::read_to_string(&path)?, "新内容");
        assert_eq!(meta.size, "新内容".len() as u64);
        assert!(meta.mtime.is_some());
        // 临时文件不能留在目录里。
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".alma-"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留：{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600,
                "写入不能改变文件权限"
            );
        }
        Ok(())
    }

    #[test]
    fn verify_and_write_refuses_when_metadata_changed() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("note.md");
        std::fs::write(&path, "原始")?;
        let opened = open_text(&path)?;
        std::fs::write(&path, "外部版本")?;
        let error = match verify_and_write(&path, opened.meta, b"mine") {
            Ok(_) => return Err("外部修改后必须拒绝保存".into()),
            Err(error) => error,
        };
        assert!(error.contains("文件已被外部修改"), "{error}");
        assert_eq!(std::fs::read_to_string(&path)?, "外部版本");
        Ok(())
    }

    #[test]
    fn verify_and_write_refuses_non_utf8_even_when_metadata_matches(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bin.dat");
        std::fs::write(&path, [0xff, 0xfe, 0xfd, 0xfc])?;
        let metadata = std::fs::metadata(&path)?;
        let current = FileMeta {
            size: metadata.len(),
            mtime: metadata.modified().ok(),
        };
        let error = match verify_and_write(&path, current, b"mine") {
            Ok(_) => return Err("非 UTF-8 必须拒绝".into()),
            Err(error) => error,
        };
        assert!(error.contains("不是 UTF-8"), "{error}");
        assert_eq!(std::fs::read(&path)?, [0xff, 0xfe, 0xfd, 0xfc]);
        Ok(())
    }

    #[test]
    fn verify_and_write_refuses_oversized_targets_as_a_second_check(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("big.txt");
        std::fs::write(&path, "a".repeat(MAX_FILE_BYTES + 1))?;
        let metadata = std::fs::metadata(&path)?;
        let current = FileMeta {
            size: metadata.len(),
            mtime: metadata.modified().ok(),
        };
        let error = match verify_and_write(&path, current, b"mine") {
            Ok(_) => return Err("超过 16 KiB 必须拒绝".into()),
            Err(error) => error,
        };
        assert!(error.contains("已超过 256 KiB"), "{error}");
        Ok(())
    }

    #[test]
    fn create_file_and_dir_build_parents_but_refuse_overwrites(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let created = create_file(root, "src/nested/main.rs")?;
        assert!(created.is_file());
        assert_eq!(std::fs::read_to_string(&created)?, "");
        assert!(create_file(root, "src/nested/main.rs").is_err());

        let folder = create_dir(root, "assets/icons")?;
        assert!(folder.is_dir());
        assert!(create_dir(root, "assets/icons").is_err());
        Ok(())
    }

    #[test]
    fn rename_move_and_delete_stay_inside_the_workspace() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        create_file(root, "a.txt")?;
        create_dir(root, "docs")?;

        let renamed = rename_entry(root, "a.txt", "b.txt")?;
        assert!(renamed.is_file());
        assert!(!root.join("a.txt").exists());

        let moved = move_entry(root, "b.txt", "docs")?;
        assert!(moved.is_file());
        assert!(root.join("docs/b.txt").exists());
        assert!(move_entry(root, "docs/b.txt", "docs").is_ok());

        delete_entry(root, "docs/b.txt")?;
        assert!(!root.join("docs/b.txt").exists());
        delete_entry(root, "docs")?;
        assert!(!root.join("docs").exists());

        // 根目录不可删除。
        assert!(delete_entry(root, ".").is_err());
        assert!(delete_entry(root, "").is_err());

        // 路径越界/绝对路径都在进入 `rename` 前被拦下。
        create_file(root, "escape.txt")?;
        assert!(rename_entry(root, "escape.txt", "../escape.txt").is_err());
        assert!(create_file(root, "../outside.txt").is_err());
        assert!(create_dir(root, "/tmp/outside").is_err());
        assert!(move_entry(root, "escape.txt", "..").is_err());
        Ok(())
    }

    #[test]
    fn reveal_command_targets_the_system_file_manager() {
        let (program, args) = reveal_command(Path::new("/tmp/demo.txt"));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(program, "open");
            assert_eq!(args, vec!["-R".to_string(), "/tmp/demo.txt".to_string()]);
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(program, "explorer");
            assert!(args[0].starts_with("/select,"));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(program, "xdg-open");
            assert_eq!(args, vec!["/tmp".to_string()]);
        }
    }

    #[test]
    fn languages_are_guessed_from_extensions() {
        assert_eq!(language_for(Path::new("a.rs")), "rust");
        assert_eq!(language_for(Path::new("a.unknownext")), "text");
    }
}
