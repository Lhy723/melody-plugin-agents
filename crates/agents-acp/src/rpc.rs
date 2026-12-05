//! JSON-RPC 2.0 帧模型（ACP 的传输层）。
//!
//! ACP 跑在 **逐行 NDJSON** 上：一行一帧，没有 `Content-Length` 头，也不做批量
//! （JSON-RPC batch 数组在这里一律拒绝，避免出现「一次读进来 N 个响应」却只
//! 唤醒一个等待者的半实现）。
//!
//! 这一层只关心「帧的形状」，不关心方法语义 —— 方法名与参数类型在
//! [`crate::protocol`] 里。这样 Mock Agent 可以复用同一套编解码做对端，不会
//! 出现「测试里的 JSON-RPC 和生产的 JSON-RPC 不是同一个」的漂移。
//!
//! # 容错原则
//!
//! - **未知字段一律忽略**：ACP 仍在演进，Agent 多写一个 `_meta` / `title` 不能
//!   让客户端炸掉；
//! - **缺省字段按缺省值**：`params` / `result` / `error.data` 都是可选的；
//! - **未知方法名不报错**：方法语义由上层决定，帧层只保证 `method` 是字符串。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{AcpError, AcpResult};

/// JSON-RPC 版本字符串（只用于序列化；反序列化时宽松处理）。
pub const JSONRPC_VERSION: &str = "2.0";

/// JSON-RPC 的请求 id：数字或字符串都合法。
///
/// ACP 实现里两种都见过：`claude-code-acp` 用字符串 id，`codex-acp` 用递增数字。
/// 客户端自己发号用数字（[`RpcId::Number`]），回包时按原样回填。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    /// 数字 id（客户端自增发号）。
    Number(i64),
    /// 字符串 id（部分 Agent 的实现）。
    Text(String),
}

impl RpcId {
    /// 取数字形态（字符串 id 返回 `None`）。
    pub fn as_number(&self) -> Option<i64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(_) => None,
        }
    }

    /// 取字符串形态（数字 id 返回 `None`）。
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            Self::Number(_) => None,
        }
    }

    /// 是否由客户端自己发号（数字且非负）。
    pub fn is_client_generated(&self) -> bool {
        matches!(self, Self::Number(value) if *value >= 0)
    }

    /// 用于日志/事件里的人类可读形式。
    pub fn display(&self) -> String {
        match self {
            Self::Number(value) => value.to_string(),
            Self::Text(value) => format!("`{value}`"),
        }
    }
}

impl From<i64> for RpcId {
    fn from(value: i64) -> Self {
        Self::Number(value)
    }
}

impl From<String> for RpcId {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for RpcId {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl std::fmt::Display for RpcId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(value) => write!(formatter, "{value}"),
            Self::Text(value) => write!(formatter, "\"{value}\""),
        }
    }
}

/// JSON-RPC 错误对象。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    /// 错误码（JSON-RPC 保留值与 ACP 自定义值）。
    pub code: i64,
    /// 错误消息。
    pub message: String,
    /// 附加数据（可空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// 未知字段（保留下来便于日志排查）。
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl RpcErrorObject {
    /// 构造一个错误对象。
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
            extra: Map::new(),
        }
    }

    /// 带附加数据的错误对象。
    pub fn with_data(code: i64, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
            extra: Map::new(),
        }
    }

    /// 是否表示「方法不存在」（JSON-RPC 标准码 `-32601`）。
    pub fn is_method_not_found(&self) -> bool {
        self.code == METHOD_NOT_FOUND
    }
}

/// JSON-RPC 标准错误码：方法不存在。
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 标准错误码：参数非法。
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC 标准错误码：内部错误。
pub const INTERNAL_ERROR: i64 = -32603;
/// JSON-RPC 标准错误码：解析错误。
pub const PARSE_ERROR: i64 = -32700;

/// 一帧 JSON-RPC 消息。
#[derive(Clone, Debug, PartialEq)]
pub enum RpcMessage {
    /// 需要响应的请求（客户端 → Agent，或 Agent → 客户端）。
    Request {
        /// 请求 id。
        id: RpcId,
        /// 方法名。
        method: String,
        /// 参数（可空）。
        params: Option<Value>,
    },
    /// 不需要响应的通知（例如 `session/update`、`session/cancel`）。
    Notification {
        /// 方法名。
        method: String,
        /// 参数（可空）。
        params: Option<Value>,
    },
    /// 对某个请求的响应。
    Response {
        /// 被响应请求的 id。
        id: RpcId,
        /// 成功结果（与 `error` 二选一）。
        result: Option<Value>,
        /// 失败原因（与 `result` 二选一）。
        error: Option<RpcErrorObject>,
    },
}

impl RpcMessage {
    /// 构造请求帧。
    pub fn request(id: impl Into<RpcId>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self::Request {
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    /// 构造通知帧。
    pub fn notification(method: impl Into<String>, params: Option<Value>) -> Self {
        Self::Notification {
            method: method.into(),
            params,
        }
    }

    /// 构造成功响应。
    pub fn success(id: impl Into<RpcId>, result: Value) -> Self {
        Self::Response {
            id: id.into(),
            result: Some(result),
            error: None,
        }
    }

    /// 构造错误响应。
    pub fn failure(id: impl Into<RpcId>, error: RpcErrorObject) -> Self {
        Self::Response {
            id: id.into(),
            result: None,
            error: Some(error),
        }
    }

    /// 这一帧是否携带 id（请求或响应）。
    pub fn id(&self) -> Option<&RpcId> {
        match self {
            Self::Request { id, .. } | Self::Response { id, .. } => Some(id),
            Self::Notification { .. } => None,
        }
    }

    /// 方法名（响应帧返回 `None`）。
    pub fn method(&self) -> Option<&str> {
        match self {
            Self::Request { method, .. } | Self::Notification { method, .. } => Some(method),
            Self::Response { .. } => None,
        }
    }

    /// 是否是响应帧。
    pub fn is_response(&self) -> bool {
        matches!(self, Self::Response { .. })
    }

    /// 从 JSON 值解析一帧。
    ///
    /// 判定顺序：有 `method` → 请求/通知；否则有 `id` 且带 `result` 或 `error`
    /// → 响应；其余一律协议错误。
    pub fn from_value(value: Value) -> AcpResult<Self> {
        let Value::Object(mut object) = value else {
            return Err(AcpError::protocol("JSON-RPC 帧顶层必须是对象"));
        };

        if let Some(version) = object.get("jsonrpc") {
            if let Some(text) = version.as_str() {
                if text != JSONRPC_VERSION {
                    return Err(AcpError::protocol(format!(
                        "JSON-RPC 版本必须是 `{JSONRPC_VERSION}`，收到 `{text}`"
                    )));
                }
            }
        }

        if let Some(method_value) = object.get("method") {
            let method = method_value
                .as_str()
                .ok_or_else(|| AcpError::protocol("JSON-RPC 的 `method` 必须是字符串"))?
                .to_string();
            let params = object.remove("params");
            return match object.remove("id") {
                Some(id_value) => {
                    let id = RpcId::from_value(&id_value)?;
                    Ok(Self::Request { id, method, params })
                }
                None => Ok(Self::Notification { method, params }),
            };
        }

        let Some(id_value) = object.remove("id") else {
            return Err(AcpError::protocol(
                "JSON-RPC 帧既没有 `method` 也没有 `id`，无法归类",
            ));
        };
        let id = RpcId::from_value(&id_value)?;
        let error = match object.remove("error") {
            None | Some(Value::Null) => None,
            Some(value) => Some(serde_json::from_value::<RpcErrorObject>(value).map_err(
                |error| AcpError::protocol(format!("JSON-RPC `error` 字段结构非法：{error}")),
            )?),
        };
        let result = object.remove("result");

        if result.is_none() && error.is_none() {
            return Err(AcpError::protocol(
                "JSON-RPC 响应必须带 `result` 或 `error` 之一",
            ));
        }
        if result.is_some() && error.is_some() {
            return Err(AcpError::protocol(
                "JSON-RPC 响应不能同时带 `result` 与 `error`",
            ));
        }
        Ok(Self::Response { id, result, error })
    }

    /// 从一行文本解析一帧（自动跳过首尾空白；行内裸换行视为协议错误）。
    pub fn parse_line(line: &str) -> AcpResult<Self> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(AcpError::protocol("收到空行，不是合法 JSON-RPC 帧"));
        }
        if trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(AcpError::protocol("JSON-RPC 帧内出现换行"));
        }
        let value: Value = serde_json::from_str(trimmed)?;
        Self::from_value(value)
    }

    /// 序列化成一行（无结尾换行）。
    pub fn to_line(&self) -> AcpResult<String> {
        let value = self.to_value();
        let line = serde_json::to_string(&value)?;
        if line.contains('\n') || line.contains('\r') {
            return Err(AcpError::protocol("JSON-RPC 帧序列化后包含裸换行"));
        }
        Ok(line)
    }

    /// 转成 JSON 值。
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "jsonrpc".to_string(),
            Value::String(JSONRPC_VERSION.to_string()),
        );
        match self {
            Self::Request { id, method, params } => {
                object.insert(
                    "id".to_string(),
                    serde_json::to_value(id).unwrap_or(Value::Null),
                );
                object.insert("method".to_string(), Value::String(method.clone()));
                if let Some(params) = params {
                    object.insert("params".to_string(), params.clone());
                }
            }
            Self::Notification { method, params } => {
                object.insert("method".to_string(), Value::String(method.clone()));
                if let Some(params) = params {
                    object.insert("params".to_string(), params.clone());
                }
            }
            Self::Response { id, result, error } => {
                object.insert(
                    "id".to_string(),
                    serde_json::to_value(id).unwrap_or(Value::Null),
                );
                match (result, error) {
                    (_, Some(error)) => {
                        object.insert(
                            "error".to_string(),
                            serde_json::to_value(error).unwrap_or(Value::Null),
                        );
                    }
                    (Some(result), None) => {
                        object.insert("result".to_string(), result.clone());
                    }
                    (None, None) => {
                        object.insert("result".to_string(), Value::Null);
                    }
                }
            }
        }
        Value::Object(object)
    }
}

impl RpcId {
    /// 从 JSON 值解析 id（只接受数字或字符串）。
    pub fn from_value(value: &Value) -> AcpResult<Self> {
        match value {
            Value::Number(number) => number.as_i64().map(Self::Number).ok_or_else(|| {
                AcpError::protocol(format!("JSON-RPC 数字 id 超出 i64 范围：{number}"))
            }),
            Value::String(text) => Ok(Self::Text(text.clone())),
            other => Err(AcpError::protocol(format!(
                "JSON-RPC id 必须是数字或字符串，收到 {other}"
            ))),
        }
    }
}
