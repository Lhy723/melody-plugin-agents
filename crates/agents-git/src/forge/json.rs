//! JSON 取值小工具。
//!
//! 四家平台的响应结构有大量「字段可能缺失 / 可能是 null / 可能是对象也可能是字符串」
//! 的情况（例如 GitHub 的 `labels` 是 `[{name}]`，Gitea 是 `[string]`；GitLab 的作者
//! 在 `author.username`，其余在 `user.login`）。所以这里不用 `derive(Deserialize)`：
//! 强类型 DTO 遇到一个平台的字段漂移就会整页失败，而仓库面板宁可少显示一个字段。

use serde_json::{Map, Value};

use crate::error::{GitError, GitResult};

/// 断言是对象。
pub(crate) fn object<'a>(value: &'a Value, context: &str) -> GitResult<&'a Map<String, Value>> {
    value.as_object().ok_or_else(|| GitError::Decode {
        context: context.to_string(),
        detail: "期望一个 JSON 对象".to_string(),
    })
}

/// 断言是数组。
pub(crate) fn array<'a>(value: &'a Value, context: &str) -> GitResult<&'a Vec<Value>> {
    value.as_array().ok_or_else(|| GitError::Decode {
        context: context.to_string(),
        detail: "期望一个 JSON 数组".to_string(),
    })
}

/// 字符串字段，缺失或类型不对时返回空串。
pub(crate) fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// 必填字符串字段。
pub(crate) fn required_text(value: &Value, key: &str, context: &str) -> GitResult<String> {
    let text = text(value, key);
    if text.is_empty() {
        return Err(GitError::Decode {
            context: context.to_string(),
            detail: format!("缺少字段 `{key}`"),
        });
    }
    Ok(text)
}

/// 数值字段（字符串形式的数字也认）。
pub(crate) fn number(value: &Value, key: &str) -> Option<u64> {
    match value.get(key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    }
}

/// 必填数值字段。
pub(crate) fn required_number(value: &Value, key: &str, context: &str) -> GitResult<u64> {
    number(value, key).ok_or_else(|| GitError::Decode {
        context: context.to_string(),
        detail: format!("缺少数字字段 `{key}`"),
    })
}

/// 布尔字段。
pub(crate) fn flag(value: &Value, key: &str) -> bool {
    matches!(value.get(key), Some(Value::Bool(true)))
}

/// 按路径取字符串，例如 `nested_text(pr, &["head", "sha"])`。
pub(crate) fn nested_text(value: &Value, path: &[&str]) -> String {
    let mut cursor = value;
    for key in path {
        match cursor.get(*key) {
            Some(next) => cursor = next,
            None => return String::new(),
        }
    }
    match cursor {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// 按路径取布尔。
pub(crate) fn nested_flag(value: &Value, path: &[&str]) -> bool {
    let mut cursor = value;
    for key in path {
        match cursor.get(*key) {
            Some(next) => cursor = next,
            None => return false,
        }
    }
    matches!(cursor, Value::Bool(true))
}

/// 数组字段（缺失时返回空切片）。
pub(crate) fn array_at<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// 标签数组：兼容 `["bug"]` 与 `[{"name":"bug"}]` 两种形态。
pub(crate) fn labels(value: &Value) -> Vec<String> {
    array_at(value, "labels")
        .iter()
        .map(|entry| match entry {
            Value::String(text) => text.clone(),
            other => text(other, "name"),
        })
        .filter(|label| !label.is_empty())
        .collect()
}
