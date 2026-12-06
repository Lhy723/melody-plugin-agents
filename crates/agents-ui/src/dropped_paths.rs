//! 拖入路径的统一边界。
//!
//! 宿主把 `files_dropped` 的路径交给我们时只做了「存在性」校验，数量与单条
//! 长度仍由插件负责：`MentionInput.attachments` 有 16 条 / 512 字符的硬限制，
//! 页面级拖放则要复用宿主的 `MAX_DROPPED_PATHS`。UI 与 daemon 两侧都用这里的
//! 同一份过滤，避免「UI 拦住了、effect 绕过」或反过来。

use std::collections::BTreeSet;

use agents_protocol::host_api::{MAX_DROPPED_PATHS, MAX_MENTION_ATTACHMENT_LEN};

/// 过滤后的拖入路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DroppedPaths {
    /// 通过过滤的路径（已 trim、去重，保持原顺序）。
    pub accepted: Vec<String>,
    /// 超过单条长度上限、被拒绝的条数。
    pub too_long: usize,
    /// 超过数量上限、被拒绝的条数。
    pub overflow: usize,
    /// 本次过滤使用的数量上限（提示文案要写真实值，附件与页面级不同）。
    pub limit: usize,
}

impl DroppedPaths {
    /// 给用户看的中文原因；没有拒绝项时返回 `None`。
    pub fn reason(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.too_long > 0 {
            parts.push(format!(
                "{} 个路径超过长度上限（{MAX_MENTION_ATTACHMENT_LEN} 字符），已忽略",
                self.too_long
            ));
        }
        if self.overflow > 0 {
            parts.push(format!(
                "{} 个路径超出上限（最多 {} 条），已忽略",
                self.overflow, self.limit
            ));
        }
        (!parts.is_empty()).then(|| parts.join("；"))
    }
}

/// 页面级拖放的过滤：数量上限用宿主的 `MAX_DROPPED_PATHS`。
pub fn sanitize_dropped_paths(paths: Vec<String>, existing: &[String]) -> DroppedPaths {
    sanitize_with_limit(paths, existing, MAX_DROPPED_PATHS)
}

/// 按给定数量上限过滤：去重（含 `existing`）、跳过超长、截断超量。
///
/// 被拒绝的路径既不会出现在返回值里，也不会进入后续的授权 / 文件系统访问。
pub fn sanitize_with_limit(paths: Vec<String>, existing: &[String], limit: usize) -> DroppedPaths {
    let mut seen: BTreeSet<String> = existing.iter().cloned().collect();
    let mut result = DroppedPaths {
        limit,
        ..DroppedPaths::default()
    };
    for raw in paths {
        let path = raw.trim().to_string();
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        if path.chars().count() > MAX_MENTION_ATTACHMENT_LEN {
            result.too_long += 1;
            continue;
        }
        if result.accepted.len() >= limit {
            result.overflow += 1;
            continue;
        }
        result.accepted.push(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_long_and_overflow_are_dropped_with_counts() {
        let existing = vec!["/tmp/a".to_string()];
        let long = format!("/tmp/{}", "x".repeat(MAX_MENTION_ATTACHMENT_LEN));
        let mut paths = vec!["/tmp/a".to_string(), " /tmp/b ".to_string(), long];
        for index in 0..MAX_DROPPED_PATHS {
            paths.push(format!("/tmp/{index}"));
        }
        let filtered = sanitize_dropped_paths(paths, &existing);
        assert_eq!(filtered.accepted.len(), MAX_DROPPED_PATHS);
        assert_eq!(filtered.accepted[0], "/tmp/b");
        assert_eq!(filtered.too_long, 1);
        assert_eq!(filtered.overflow, 1);
        let reason = filtered.reason().unwrap_or_default();
        assert!(reason.contains("超过长度上限"), "{reason}");
        assert!(reason.contains("超出上限"), "{reason}");
    }

    #[test]
    fn clean_input_has_no_reason() {
        let filtered = sanitize_dropped_paths(vec!["/tmp/a".to_string()], &[]);
        assert_eq!(filtered.accepted, vec!["/tmp/a".to_string()]);
        assert!(filtered.reason().is_none());
    }
}
