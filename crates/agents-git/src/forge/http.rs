//! HTTP 传输层。
//!
//! 之所以先抽一层 trait 再写客户端：四家平台的差异全在 URL 与 JSON，而「发请求」这件事
//! 只有一种做法。抽出来之后，客户端可以拿 `UreqTransport` 打真实实例，也可以换任何
//! 自定义实现（企业代理、审计日志、录制回放）。
//!
//! 传输层只做三件事：发请求、把非 2xx 映射成 [`GitError`] 的分类变体、把响应体解成
//! `serde_json::Value`。**不重试**：仓库面板的每个动作都是用户点出来的，静默重试只会让
//! 「点了没反应」变得更难解释；瞬时错误交给 UI 提示用户再点一次。

use std::time::Duration;

use serde_json::Value;

use crate::error::{GitError, GitResult};

/// 默认超时：30 秒，与 [`crate::runner::DEFAULT_TIMEOUT`] 保持一致。
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// 错误信息里保留的响应体字节上限。
const MAX_ERROR_BODY_BYTES: usize = 512;

/// HTTP 方法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    /// GET。
    Get,
    /// POST。
    Post,
    /// PUT。
    Put,
    /// DELETE。
    Delete,
}

impl HttpMethod {
    /// 大写方法名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// 一次 HTTP 请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// 方法。
    pub method: HttpMethod,
    /// 完整 URL。
    pub url: String,
    /// 头部（同名多值按顺序追加）。
    pub headers: Vec<(String, String)>,
    /// 请求体（JSON 字符串）。
    pub body: Option<String>,
}

impl HttpRequest {
    /// 构造 GET。
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: HttpMethod::Get,
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    /// 构造带 JSON 体的请求。
    pub fn with_json(method: HttpMethod, url: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Some(body.into()),
        }
    }

    /// 追加头部。
    #[must_use]
    pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    /// 便于报错的「方法 + URL」描述。
    pub fn context(&self) -> String {
        format!("{} {}", self.method.as_str(), self.url)
    }
}

/// 一次 HTTP 响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码。
    pub status: u16,
    /// 响应体文本。
    pub body: String,
}

/// 传输层接口。
pub trait HttpTransport: Send + Sync {
    /// 发送请求。网络层失败返回 [`GitError::Network`]；HTTP 状态码**不**在这里报错，
    /// 由调用方用 [`ensure_success`] 统一映射。
    fn send(&self, request: &HttpRequest) -> GitResult<HttpResponse>;
}

/// 基于 `ureq` 的阻塞式传输层。
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::with_timeout(DEFAULT_HTTP_TIMEOUT)
    }
}

impl std::fmt::Debug for UreqTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UreqTransport").finish_non_exhaustive()
    }
}

impl UreqTransport {
    /// 默认 30 秒超时。
    pub fn new() -> Self {
        Self::default()
    }

    /// 自定义超时。
    pub fn with_timeout(timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            // 4xx/5xx 交给我们自己映射：只有这里才知道 401 该提示「令牌过期」还是
            // 「没配令牌」，ureq 只会给一个 `StatusCode(u16)`。
            .http_status_as_error(false)
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl HttpTransport for UreqTransport {
    fn send(&self, request: &HttpRequest) -> GitResult<HttpResponse> {
        let response = match request.method {
            HttpMethod::Get => apply_headers(self.agent.get(&request.url), &request.headers).call(),
            HttpMethod::Delete => {
                apply_headers(self.agent.delete(&request.url), &request.headers).call()
            }
            HttpMethod::Post => apply_headers(self.agent.post(&request.url), &request.headers)
                .send(request.body.as_deref().unwrap_or("")),
            HttpMethod::Put => apply_headers(self.agent.put(&request.url), &request.headers)
                .send(request.body.as_deref().unwrap_or("")),
        }
        .map_err(|source| GitError::Network {
            context: request.context(),
            detail: source.to_string(),
        })?;

        let status = response.status().as_u16();
        let mut response = response;
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|source| GitError::Network {
                context: request.context(),
                detail: format!("读取响应体失败：{source}"),
            })?;
        Ok(HttpResponse { status, body })
    }
}

fn apply_headers<B>(
    mut builder: ureq::RequestBuilder<B>,
    headers: &[(String, String)],
) -> ureq::RequestBuilder<B> {
    for (key, value) in headers {
        builder = builder.header(key.as_str(), value.as_str());
    }
    builder
}

/// 把非 2xx 状态映射成分类错误。
pub(crate) fn ensure_success(request: &HttpRequest, response: &HttpResponse) -> GitResult<()> {
    match response.status {
        200..=299 => Ok(()),
        401 => Err(GitError::Unauthorized {
            context: request.context(),
        }),
        403 => Err(GitError::Forbidden {
            context: request.context(),
        }),
        404 => Err(GitError::NotFound {
            context: request.context(),
        }),
        status => Err(GitError::HttpStatus {
            status,
            context: request.context(),
            body: truncate(&response.body, MAX_ERROR_BODY_BYTES),
        }),
    }
}

/// 解析响应体为 JSON。
pub(crate) fn parse_json(request: &HttpRequest, response: &HttpResponse) -> GitResult<Value> {
    serde_json::from_str(&response.body).map_err(|source| GitError::Decode {
        context: request.context(),
        detail: format!(
            "{source}（响应前 {MAX_ERROR_BODY_BYTES} 字节：{}）",
            truncate(&response.body, MAX_ERROR_BODY_BYTES)
        ),
    })
}

/// 发送 + 状态校验 + JSON 解析，三步一次做完。
pub(crate) fn send_json(transport: &dyn HttpTransport, request: &HttpRequest) -> GitResult<Value> {
    let response = transport.send(request)?;
    ensure_success(request, &response)?;
    parse_json(request, &response)
}

/// 拼接查询串（值做百分号编码，键一律是字面量）。
pub(crate) fn query(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencoding::encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 与 [`send_json`] 相同，但允许空响应体（Gitea 的合并接口就是 200 + 空体）。
pub(crate) fn send_optional_json(
    transport: &dyn HttpTransport,
    request: &HttpRequest,
) -> GitResult<Option<Value>> {
    let response = transport.send(request)?;
    ensure_success(request, &response)?;
    if response.body.trim().is_empty() {
        return Ok(None);
    }
    parse_json(request, &response).map(Some)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut cut = limit;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text.get(..cut).unwrap_or_default().to_string();
    out.push_str("…（已截断）");
    out
}
