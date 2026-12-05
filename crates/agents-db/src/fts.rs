//! 全文检索的文本处理：中文切分、MATCH 查询构造、snippet 清理。
//!
//! # 为什么需要「切分」这一步
//!
//! SQLite 自带的两个分词器都喂不动中文搜索框：
//!
//! | 分词器 | 中文行为 | 后果 |
//! | :--- | :--- | :--- |
//! | `unicode61` | 一段连续汉字算**一个** token | 搜「会话」匹配不到「我的会话记录」 |
//! | `trigram` | 3 字符起步 | 搜「会话」（2 字）**永远**匹配不到 |
//!
//! 所以这里把 CJK 字符**逐字用空格隔开**再进索引（`我们来` → `我 们 来`），
//! 查询侧同样切分并把整个词包成短语（`"会 话"`）。因为每个汉字都是独立 token，
//! 短语匹配「相邻」就等价于原文里的**子串**匹配 —— 2 字、4 字、任意长度都能命中，
//! 而且 `snippet()` 拿到的仍是真 FTS5 的命中位置，不是自己写 LIKE 扫出来的。
//!
//! 日文假名与韩文音节同理（`unicode61` 也把它们当字母连成一片），一并切分。
//!
//! # 为什么不用 `content=''` 的 contentless 表（docs/04 的原始写法）
//!
//! 实测（SQLite 3.54，`contentless_delete=1`）：行能插、`MATCH` 能命中，
//! 但 `snippet()` **恒返回空串** —— contentless 表不存原文，辅助函数没有文本可切。
//! 搜索结果没有摘要等于不可用，故本 crate 采用**内容存储型** FTS5 表 + 触发器同步，
//! 并在 `tests/message_fts.rs` 里用真实断言钉住 snippet 的命中文本。

/// `snippet()` 高亮起止标记。
///
/// 选 `«` / `»` 而不是 `<b>` / `[]`：正文是 Markdown，可能自带 HTML 片段与方括号，
/// 用这对拉丁扩展标点几乎不会与真实内容撞车，UI 侧也容易 split。
pub const SNIPPET_OPEN: &str = "«";

/// `snippet()` 高亮结束标记。
pub const SNIPPET_CLOSE: &str = "»";

/// 省略号，`snippet()` 在截断上下文时插入。
pub const SNIPPET_ELLIPSIS: &str = "…";

/// `snippet()` 的 token 预算（约等于展示长度，UI 再按字符数截断）。
pub const SNIPPET_TOKENS: i64 = 32;

/// 该字符是否需要逐字切分（CJK 表意文字、日文假名、韩文音节）。
pub fn needs_split(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x3400..=0x4DBF      // CJK 扩展 A
        | 0x4E00..=0x9FFF    // CJK 基本区
        | 0xF900..=0xFAFF    // CJK 兼容表意文字
        | 0x3040..=0x30FF    // 平假名 + 片假名
        | 0xAC00..=0xD7AF    // 韩文音节
        | 0x20000..=0x2FA1F // CJK 扩展 B 及以后
    )
}

/// 把文本整理成「每个 CJK 字符一个 token」的索引形态。
///
/// 非 CJK 文本原样保留（拉丁词仍按 `unicode61` 的规则成词），空白折叠成单空格，
/// 首尾不留空格。
pub fn cjk_split(text: &str) -> String {
    let mut spaced = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if needs_split(ch) {
            spaced.push(' ');
            spaced.push(ch);
            spaced.push(' ');
        } else if ch.is_whitespace() {
            spaced.push(' ');
        } else {
            spaced.push(ch);
        }
    }

    let mut out = String::with_capacity(spaced.len());
    let mut previous_space = true; // 起始为 true：顺手吃掉开头的空格
    for ch in spaced.chars() {
        if ch == ' ' {
            if !previous_space {
                out.push(' ');
                previous_space = true;
            }
        } else {
            out.push(ch);
            previous_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// 把搜索框里的一个词整理成可安全嵌入 MATCH 的短语文本。
///
/// 只保留字母/数字/汉字/下划线/空格，其余字符（`"`、`*`、`(`、`-`、`:` 等）
/// 全部丢弃 —— 它们要么是 FTS5 的查询语法，要么会让查询直接报语法错。
/// 清理后没有任何有效字符时返回 `None`。
pub fn cjk_query_term(raw: &str) -> Option<String> {
    let mut kept = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_alphanumeric() || needs_split(ch) || ch == '_' {
            kept.push(ch);
        } else if ch.is_whitespace() {
            kept.push(' ');
        }
    }
    let term = cjk_split(&kept);
    if term.is_empty() {
        None
    } else {
        Some(term)
    }
}

/// 把用户输入拼成 FTS5 的 MATCH 表达式。
///
/// 每个词一段短语查询、词之间 `AND`：`会话 检索` → `"会 话"* AND "检 索"*`。
/// 末尾的 `*` 对中文是「最后一个字的前缀」，等价于精确（单字 token 没有更长的
/// 同前缀词）；对拉丁词则是「按词前缀」，符合搜索框的直觉。
///
/// 输入里没有任何有效字符时返回 `None`，调用方应直接返回空结果，而不是把
/// 空字符串丢给 SQLite（那会抛 `fts5: syntax error`）。
pub fn build_match_query(query: &str) -> Option<String> {
    let mut terms = Vec::new();
    for raw in query.split_whitespace() {
        if let Some(term) = cjk_query_term(raw) {
            terms.push(format!("\"{term}\"*"));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
}

/// 清理 `snippet()` 的输出，让它读起来像原文。
///
/// 两件脏活：
/// 1. **缝合逐字高亮**：索引里每个汉字是独立 token，`snippet()` 会给每个字单独
///    打标记（`«会» «话»`），缝成 `«会话»` 才像正常的命中高亮；
/// 2. **去掉索引空格**：`我 们 来` 里的空格是给分词器看的，不该出现在摘要里。
///
/// 两个循环都以「本轮有没有变短/变干净」为终止条件，因此对任意输入都收敛。
pub fn tidy_snippet(raw: &str) -> String {
    let mut text = raw.to_string();

    loop {
        let next = text.replace("» «", "").replace("»«", "");
        if next == text {
            break;
        }
        text = next;
    }

    loop {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut removed = false;
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            // 高亮标记本身不算「词边界」：`下 «会话» 记` 里的两个空格正是逐字索引
            // 产生的，应当一起去掉；而 `下 hello` 这种真边界要保留。
            let left_glued =
                index > 0 && (needs_split(chars[index - 1]) || chars[index - 1] == '»');
            let right_glued = index + 1 < chars.len()
                && (needs_split(chars[index + 1]) || chars[index + 1] == '«');
            let between_cjk = ch == ' ' && left_glued && right_glued;
            if between_cjk {
                removed = true;
                index += 1;
                continue;
            }
            out.push(ch);
            index += 1;
        }
        text = out;
        if !removed {
            break;
        }
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_split_separates_ideographs_and_collapses_spaces() {
        assert_eq!(cjk_split("我们来讨论"), "我 们 来 讨 论");
        assert_eq!(cjk_split("hello 会话  world"), "hello 会 话 world");
        assert_eq!(cjk_split("  前后空白\n\n换行  "), "前 后 空 白 换 行");
        assert_eq!(cjk_split("纯 ASCII text"), "纯 ASCII text");
        assert_eq!(cjk_split(""), "");
    }

    #[test]
    fn cjk_split_covers_kana_and_hangul() {
        assert_eq!(cjk_split("テスト"), "テ ス ト");
        assert_eq!(cjk_split("한글"), "한 글");
    }

    #[test]
    fn query_terms_strip_fts_syntax() {
        assert_eq!(cjk_query_term("\"会话\"").as_deref(), Some("会 话"));
        assert_eq!(cjk_query_term("a*b(c)").as_deref(), Some("abc"));
        assert_eq!(cjk_query_term("---"), None);
        assert_eq!(cjk_query_term("   "), None);
    }

    #[test]
    fn match_query_joins_terms_with_and() {
        assert_eq!(
            build_match_query("会话 检索").as_deref(),
            Some("\"会 话\"* AND \"检 索\"*")
        );
        assert_eq!(
            build_match_query("hello world").as_deref(),
            Some("\"hello\"* AND \"world\"*")
        );
        assert_eq!(build_match_query("！！"), None);
    }

    #[test]
    fn tidy_snippet_stitches_char_highlights() {
        assert_eq!(tidy_snippet("…一 下 «会» «话» 记 录…"), "…一下«会话»记录…");
        assert_eq!(tidy_snippet("纯拉丁 hello"), "纯拉丁 hello");
        assert_eq!(tidy_snippet(""), "");
    }
}
