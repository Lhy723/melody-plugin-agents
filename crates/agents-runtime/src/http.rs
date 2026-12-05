//! 共享 HTTP 抽象（`mcp_registry` / `webdav` 共用）。
//!
//! 运行时层不直接持有 `reqwest::Client`：所有对外请求都经过 [`HttpTransport`]，
//! 这样测试可以注入「只记录请求、不回网」的替身，断言方法、URL、报文形状与鉴权头。
//! 生产实现是 [`ReqwestTransport`]（rustls，无 OpenSSL 依赖）。

use async_trait::async_trait;

use crate::error::{RuntimeError, RuntimeResult};

/// 一条待发送的 HTTP 请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// 方法（大写）：`GET` / `POST` / `PUT` / `MKCOL` / `PROPFIND` …
    pub method: String,
    /// 完整 URL（已包含查询串）。
    pub url: String,
    /// 附加请求头（键值均按原样发送）。
    pub headers: Vec<(String, String)>,
    /// 请求体（`None` 表示空体）。
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    /// 构造一个空体请求。
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    /// 追加一个请求头。
    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    /// 设置请求体。
    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);
        self
    }

    /// 取某个请求头的值（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// 一条 HTTP 响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码。
    pub status: u16,
    /// 响应头。
    pub headers: Vec<(String, String)>,
    /// 原始响应体。
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// 构造响应（测试替身用）。
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// 以 UTF-8 文本读取响应体（非法字节用替换字符）。
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// 状态码是否属于 2xx。
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// 取某个响应头的值（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// HTTP 传输端口：测试替身与生产实现共用同一签名。
#[async_trait]
pub trait HttpTransport: Send + Sync {
    /// 发送一条请求并等待完整响应。
    async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse>;

    /// 便捷方法：POST 一段 JSON。
    async fn post_json(&self, url: &str, body: &serde_json::Value) -> RuntimeResult<HttpResponse> {
        let encoded = serde_json::to_vec(body)?;
        let request = HttpRequest::new("POST", url)
            .with_header("content-type", "application/json; charset=utf-8")
            .with_body(encoded);
        self.send(request).await
    }
}

/// 生产实现：`reqwest` + rustls。
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// 用 30s 总超时构造（配置同步、机器人发消息都不该无限等）。
    pub fn new() -> RuntimeResult<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|error| RuntimeError::http(format!("初始化 HTTP 客户端失败：{error}")))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse> {
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|error| RuntimeError::http(format!("非法 HTTP 方法：{error}")))?;
        let mut builder = self.client.request(method, &request.url);
        for (key, value) in &request.headers {
            builder = builder.header(key, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| RuntimeError::http(format!("请求 `{}` 失败：{error}", request.url)))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(key, value)| {
                (
                    key.as_str().to_string(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let body = response
            .bytes()
            .await
            .map_err(|error| RuntimeError::http(format!("读取响应体失败：{error}")))?
            .to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// 标准 Base64 编码（`webdav` 的 Basic 鉴权头用）。
///
/// 只实现编码、不实现解码：Basic 头是单向产出，没有反向需求；多引一个 base64
/// crate 只会让依赖树更长。
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let triple = ((first as u32) << 16) | ((second as u32) << 8) | third as u32;
        output.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

/// 把 `user:password` 编码成 `Basic …` 头的值。
pub fn basic_auth_header(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{user}:{password}").as_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(
            base64_encode("用户:密码".as_bytes()),
            "55So5oi3OuWvhueggQ=="
        );
    }

    #[test]
    fn basic_auth_header_prefixes_scheme() -> RuntimeResult<()> {
        let header = basic_auth_header("alice", "s3cret");
        assert!(header.starts_with("Basic "));
        assert_eq!(header, "Basic YWxpY2U6czNjcmV0");
        let request = HttpRequest::new("PUT", "https://dav.example.com/a")
            .with_header("authorization", header);
        assert_eq!(
            request.header("Authorization"),
            Some("Basic YWxpY2U6czNjcmV0")
        );
        Ok(())
    }
}
