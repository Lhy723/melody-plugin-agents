//! 源码守卫：色值、I/O 与时间 API、英文文案。
//!
//! 这三条是「UI 纯状态机 + 零硬编码颜色 + 全中文」的自动化闸门。运行时断言只能
//! 证明「这一条路径没出问题」，源码扫描才能挡住「下一个人顺手加了一行」。

mod common;

use std::path::{Path, PathBuf};

use agents_ui::{PageId, ViewNode, ViewUpdate};

use common::*;

/// 递归读出 `src/` 下的全部 Rust 源码。
fn source_files() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => panic!("读不了目录 {}：{error}", dir.display()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => panic!("读不了目录项：{error}"),
            };
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().map(|ext| ext == "rs").unwrap_or(false) {
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(error) => panic!("读不了 {}：{error}", path.display()),
                };
                out.push((path, text));
            }
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&root, &mut files);
    assert!(!files.is_empty(), "扫描不到任何源码，路径写错了");
    files
}

fn is_hex(ch: char) -> bool {
    ch.is_ascii_hexdigit()
}

/// 一行里是否出现颜色字面量。
fn color_literal(line: &str) -> Option<String> {
    if let Some(index) = line.find("rgb(") {
        return Some(line[index..].to_string());
    }
    if let Some(index) = line.find("rgba(") {
        return Some(line[index..].to_string());
    }
    if let Some(index) = line.find("hsl(") {
        return Some(line[index..].to_string());
    }
    if let Some(index) = line.find("hsla(") {
        return Some(line[index..].to_string());
    }
    // 0x 十六进制字面量（颜色常量最常见的伪装）。
    if let Some(index) = line.find("0x") {
        let rest: Vec<char> = line[index + 2..].chars().take(1).collect();
        if rest.first().map(|ch| is_hex(*ch)).unwrap_or(false) {
            return Some(line[index..].to_string());
        }
    }
    // #rgb / #rrggbb / #rrggbbaa
    let chars: Vec<char> = line.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != '#' {
            continue;
        }
        let digits: String = chars[index + 1..]
            .iter()
            .take_while(|ch| is_hex(**ch))
            .collect();
        if matches!(digits.len(), 3 | 4 | 6 | 8) {
            let after = chars.get(index + 1 + digits.len());
            if after.map(|ch| ch.is_ascii_alphanumeric()).unwrap_or(false) {
                continue;
            }
            return Some(chars[index..].iter().take(10).collect());
        }
    }
    None
}

#[test]
fn src_has_no_color_literals() {
    for (path, text) in source_files() {
        for (number, line) in text.lines().enumerate() {
            if let Some(found) = color_literal(line) {
                panic!(
                    "{}:{} 出现颜色字面量 `{found}`；颜色只能走 ColorToken",
                    path.display(),
                    number + 1
                );
            }
        }
    }
}

#[test]
fn src_has_no_io_time_or_process_apis() {
    // 与需求一一对应：时间（`std::time` / `Instant` / `SystemTime`）、睡眠、
    // 文件系统、网络、子进程（`Command`，包含 `std::process::Command`）。
    const FORBIDDEN: [&str; 8] = [
        "std::time",
        "Instant",
        "SystemTime",
        "thread::sleep",
        "std::fs",
        "std::net",
        "std::process",
        "Command",
    ];
    for (path, text) in source_files() {
        for (number, line) in text.lines().enumerate() {
            for needle in FORBIDDEN {
                if line.contains(needle) {
                    panic!(
                        "{}:{} 出现 `{needle}`；UI 必须是纯状态机（无 I/O、无时间、无子进程）",
                        path.display(),
                        number + 1
                    );
                }
            }
        }
    }
}

#[test]
fn src_has_no_async_runtime_dependency() {
    // UI 不依赖 tokio / 任何异步运行时；一旦有人加进来，这里先红。
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let text = match std::fs::read_to_string(&manifest) {
        Ok(text) => text,
        Err(error) => panic!("读不了 Cargo.toml：{error}"),
    };
    let dependencies = text.split("[dependencies]").nth(1).unwrap_or_default();
    let dependencies = dependencies.split('[').next().unwrap_or_default();
    // 注释里可以提「不需要 tokio」，声明里不行 —— 只看非注释行。
    let declared: String = dependencies
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in ["tokio", "async-std", "smol", "futures"] {
        assert!(
            !declared.contains(forbidden),
            "agents-ui 不能依赖 {forbidden}：UI 是纯函数式状态机"
        );
    }
}

/// 从源码里抽出所有普通字符串字面量（跳过行注释）。
fn string_literals(text: &str) -> Vec<String> {
    let mut literals = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let mut current = String::new();
        let mut in_string = false;
        let mut escaped = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_string {
                if escaped {
                    current.push(ch);
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    '"' => {
                        literals.push(current.clone());
                        current.clear();
                        in_string = false;
                    }
                    _ => current.push(ch),
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '/' if chars.peek() == Some(&'/') => break,
                _ => {}
            }
        }
    }
    literals
}

const ENGLISH_UI_WORDS: [&str; 24] = [
    "Submit", "Cancel", "Settings", "Send", "Save", "Delete", "Close", "Open", "New", "Search",
    "Loading", "Error", "Success", "Retry", "Warning", "Confirm", "Remove", "Edit", "Copy",
    "Paste", "Clear", "Refresh", "Download", "Upload",
];

#[test]
fn src_string_literals_contain_no_english_ui_words() {
    for (path, text) in source_files() {
        for literal in string_literals(&text) {
            for word in ENGLISH_UI_WORDS {
                assert!(
                    !literal.contains(word),
                    "{}: 文案常量 `{literal}` 里出现英文 UI 词 `{word}`",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn rendered_copy_is_chinese() {
    let mut view = fixture();
    // 把模态全部打开，保证弹窗里的文案也在扫描范围里。
    view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });
    view.handle(agents_ui::UiEvent::ButtonClick {
        id: "sidebar-new-workspace".to_string(),
    });
    view.handle(agents_ui::UiEvent::ButtonClick {
        id: "right-commit-open".to_string(),
    });
    view.handle(agents_ui::UiEvent::ButtonClick {
        id: "sidebar-settings".to_string(),
    });

    let mut trees: Vec<ViewNode> = vec![view.render()];
    for page in [
        PageId::Conversation,
        PageId::Code,
        PageId::Diff,
        PageId::Board,
        PageId::Tokens,
        PageId::Settings,
    ] {
        trees.push(view.render_page(page));
    }

    for tree in &trees {
        must(tree.validate());
        let mut copy = Vec::new();
        ui_copy(tree, &mut copy);
        for text in copy {
            for word in ENGLISH_UI_WORDS {
                assert!(
                    !text.contains(word),
                    "渲染文案 `{text}` 里出现英文 UI 词 `{word}`"
                );
            }
        }
    }
}

#[test]
fn every_rendered_text_node_is_within_the_host_limits() {
    let view = fixture();
    let tree = view.render();
    walk_all(&tree, &mut |node| {
        if let ViewNode::Text { content, .. } = node {
            assert!(
                content.chars().count() <= 16 * 1024,
                "Text 超过宿主的 16K 字符上限"
            );
        }
    });
}

#[test]
fn development_jargon_never_reaches_the_interface() {
    let forbidden = [
        "累计输出",
        "数据由 daemon 聚合",
        "在弹窗中选择允许或拒绝",
        "界面只负责画图",
    ];
    for (path, text) in source_files() {
        for phrase in forbidden {
            assert!(
                !text.contains(phrase),
                "{} 里还残留开发期文案「{phrase}」",
                path.display()
            );
        }
    }
}
