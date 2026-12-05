//! IM 渠道适配：Telegram / 飞书自定义机器人 / 企业微信机器人。
//!
//! 三家都是「一次 HTTP POST 发一条文本」，差别只在 URL 与报文形状：
//!
//! | 渠道 | URL | 成功判据 |
//! | :--- | :--- | :--- |
//! | Telegram | `https://api.telegram.org/bot<token>/sendMessage` | `ok == true` |
//! | 飞书 | 自定义机器人 webhook | `code == 0` |
//! | 企业微信 | `https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…` | `errcode == 0` |
//!
//! 所有请求走 [`HttpTransport`]，测试用替身断言 URL / body / 头，不真的发消息。
//! 错误码映射成中文可读原因（token 失效、被限流、参数错误），方便直接显示在设置页。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};
use crate::http::HttpTransport;

/// 渠道类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Telegram Bot。
    Telegram,
    /// 飞书/Lark 自定义机器人。
    Lark,
    /// 企业微信群机器人。
    WeCom,
}

impl ChannelKind {
    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Lark => "lark",
            Self::WeCom => "wecom",
        }
    }

    /// 展示名。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Telegram => "Telegram",
            Self::Lark => "飞书",
            Self::WeCom => "企业微信",
        }
    }
}

/// 一条收到的消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundMessage {
    /// 来源渠道。
    pub channel: ChannelKind,
    /// 会话 id（Telegram chat.id / 飞书 chat_id）。
    pub chat_id: String,
    /// 发送者展示名。
    pub sender: String,
    /// 文本内容。
    pub text: String,
    /// 平台消息 id。
    pub message_id: Option<String>,
}

/// 发送结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSendReport {
    /// 渠道。
    pub channel: ChannelKind,
    /// 平台返回的消息 id（有的渠道没有）。
    pub message_id: Option<String>,
    /// 是否确认送达。
    pub delivered: bool,
}

/// 渠道适配器端口。
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    /// 渠道类型。
    fn kind(&self) -> ChannelKind;

    /// 发一条文本。
    async fn send_text(&self, text: &str) -> RuntimeResult<ChannelSendReport>;

    /// 解析入站回调；不支持的形状返回 `Ok(None)`。
    fn parse_inbound(&self, payload: &serde_json::Value) -> RuntimeResult<Option<InboundMessage>>;
}

// ── Telegram ────────────────────────────────────────────────────────────────

/// Telegram Bot 适配器。
pub struct TelegramAdapter {
    transport: Arc<dyn HttpTransport>,
    bot_token: String,
    chat_id: String,
    api_base: String,
}

impl TelegramAdapter {
    /// 默认走 `https://api.telegram.org`。
    pub fn new(
        transport: Arc<dyn HttpTransport>,
        bot_token: impl Into<String>,
        chat_id: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            bot_token: bot_token.into(),
            chat_id: chat_id.into(),
            api_base: "https://api.telegram.org".to_string(),
        }
    }

    /// 覆盖 API 基址（自建反代/测试）。
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    /// 发送 URL。
    pub fn endpoint(&self) -> String {
        format!("{}/bot{}/sendMessage", self.api_base, self.bot_token)
    }
}

#[async_trait]
impl ChannelAdapter for TelegramAdapter {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Telegram
    }

    async fn send_text(&self, text: &str) -> RuntimeResult<ChannelSendReport> {
        if text.trim().is_empty() {
            return Err(RuntimeError::http("消息内容不能为空"));
        }
        let payload = serde_json::json!({
            "chat_id": self.chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        let response = self.transport.post_json(&self.endpoint(), &payload).await?;
        if response.status != 200 {
            return Err(map_telegram_status(response.status, &response.text()));
        }
        let body: serde_json::Value = serde_json::from_slice(&response.body)
            .map_err(|error| RuntimeError::http(format!("Telegram 返回非 JSON：{error}")))?;
        if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            let description = body
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未提供原因");
            return Err(RuntimeError::http(format!(
                "Telegram 拒绝发送：{description}"
            )));
        }
        let message_id = body
            .get("result")
            .and_then(|result| result.get("message_id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());
        Ok(ChannelSendReport {
            channel: ChannelKind::Telegram,
            message_id,
            delivered: true,
        })
    }

    fn parse_inbound(&self, payload: &serde_json::Value) -> RuntimeResult<Option<InboundMessage>> {
        let Some(message) = payload.get("message") else {
            return Ok(None);
        };
        let Some(text) = message.get("text").and_then(serde_json::Value::as_str) else {
            return Ok(None);
        };
        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .map(|id| id.to_string())
            .unwrap_or_default();
        let sender = message
            .get("from")
            .and_then(|from| {
                from.get("username")
                    .or_else(|| from.get("first_name"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("unknown")
            .to_string();
        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());
        Ok(Some(InboundMessage {
            channel: ChannelKind::Telegram,
            chat_id,
            sender,
            text: text.to_string(),
            message_id,
        }))
    }
}

fn map_telegram_status(status: u16, body: &str) -> RuntimeError {
    match status {
        401 | 404 => {
            RuntimeError::http(format!("Telegram bot token 无效或已失效（HTTP {status}）"))
        }
        429 => RuntimeError::http("Telegram 请求被限流（HTTP 429），请稍后重试"),
        400 => RuntimeError::http(format!("Telegram 请求参数错误（HTTP 400）：{body}")),
        500..=599 => RuntimeError::http(format!("Telegram 服务端错误（HTTP {status}）")),
        _ => RuntimeError::http(format!("Telegram 发送失败（HTTP {status}）：{body}")),
    }
}

// ── 飞书 ────────────────────────────────────────────────────────────────────

/// 飞书自定义机器人（webhook）。
pub struct LarkWebhookAdapter {
    transport: Arc<dyn HttpTransport>,
    webhook_url: String,
}

impl LarkWebhookAdapter {
    /// 用 webhook 地址构造。
    pub fn new(transport: Arc<dyn HttpTransport>, webhook_url: impl Into<String>) -> Self {
        Self {
            transport,
            webhook_url: webhook_url.into(),
        }
    }
}

#[async_trait]
impl ChannelAdapter for LarkWebhookAdapter {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Lark
    }

    async fn send_text(&self, text: &str) -> RuntimeResult<ChannelSendReport> {
        if text.trim().is_empty() {
            return Err(RuntimeError::http("消息内容不能为空"));
        }
        let payload = serde_json::json!({
            "msg_type": "text",
            "content": {"text": text},
        });
        let response = self
            .transport
            .post_json(&self.webhook_url, &payload)
            .await?;
        if response.status != 200 {
            return Err(RuntimeError::http(format!(
                "飞书机器人发送失败（HTTP {}）：{}",
                response.status,
                response.text()
            )));
        }
        let body: serde_json::Value = serde_json::from_slice(&response.body)
            .map_err(|error| RuntimeError::http(format!("飞书返回非 JSON：{error}")))?;
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        if code != 0 {
            let message = body
                .get("msg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未提供原因");
            return Err(RuntimeError::http(format!(
                "飞书机器人发送失败（code {code}）：{message}"
            )));
        }
        Ok(ChannelSendReport {
            channel: ChannelKind::Lark,
            message_id: body
                .get("data")
                .and_then(|data| data.get("message_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            delivered: true,
        })
    }

    fn parse_inbound(&self, payload: &serde_json::Value) -> RuntimeResult<Option<InboundMessage>> {
        let Some(event) = payload.get("event") else {
            return Ok(None);
        };
        let Some(message) = event.get("message") else {
            return Ok(None);
        };
        // 飞书的 content 是「JSON 字符串」，需要二次解析。
        let text = match message.get("content") {
            Some(serde_json::Value::String(raw)) => {
                let nested: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
                    RuntimeError::http(format!("飞书消息 content 非法：{error}"))
                })?;
                nested
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            }
            Some(value) => value
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            None => None,
        };
        let Some(text) = text else {
            return Ok(None);
        };
        let sender = event
            .get("sender")
            .and_then(|sender| sender.get("sender_id"))
            .and_then(|ids| ids.get("open_id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let chat_id = message
            .get("chat_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        Ok(Some(InboundMessage {
            channel: ChannelKind::Lark,
            chat_id,
            sender,
            text,
            message_id,
        }))
    }
}

// ── 企业微信 ────────────────────────────────────────────────────────────────

/// 企业微信群机器人（webhook）。
pub struct WeComWebhookAdapter {
    transport: Arc<dyn HttpTransport>,
    webhook_url: String,
}

impl WeComWebhookAdapter {
    /// 用 webhook 地址构造（通常形如 `…/send?key=…`）。
    pub fn new(transport: Arc<dyn HttpTransport>, webhook_url: impl Into<String>) -> Self {
        Self {
            transport,
            webhook_url: webhook_url.into(),
        }
    }
}

#[async_trait]
impl ChannelAdapter for WeComWebhookAdapter {
    fn kind(&self) -> ChannelKind {
        ChannelKind::WeCom
    }

    async fn send_text(&self, text: &str) -> RuntimeResult<ChannelSendReport> {
        if text.trim().is_empty() {
            return Err(RuntimeError::http("消息内容不能为空"));
        }
        let payload = serde_json::json!({
            "msgtype": "text",
            "text": {"content": text},
        });
        let response = self
            .transport
            .post_json(&self.webhook_url, &payload)
            .await?;
        if response.status != 200 {
            return Err(RuntimeError::http(format!(
                "企业微信机器人发送失败（HTTP {}）：{}",
                response.status,
                response.text()
            )));
        }
        let body: serde_json::Value = serde_json::from_slice(&response.body)
            .map_err(|error| RuntimeError::http(format!("企业微信返回非 JSON：{error}")))?;
        let errcode = body
            .get("errcode")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        if errcode != 0 {
            let message = body
                .get("errmsg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未提供原因");
            return Err(RuntimeError::http(format!(
                "企业微信机器人发送失败（errcode {errcode}）：{message}"
            )));
        }
        Ok(ChannelSendReport {
            channel: ChannelKind::WeCom,
            message_id: None,
            delivered: true,
        })
    }

    fn parse_inbound(&self, _payload: &serde_json::Value) -> RuntimeResult<Option<InboundMessage>> {
        // 群机器人只支持「出」，不支持接收消息。
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpRequest, HttpResponse};
    use std::sync::Mutex;

    struct FakeTransport {
        requests: Mutex<Vec<HttpRequest>>,
        status: u16,
        body: Vec<u8>,
    }

    impl FakeTransport {
        fn new(status: u16, body: serde_json::Value) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                status,
                body: serde_json::to_vec(&body).unwrap_or_default(),
            })
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl HttpTransport for FakeTransport {
        async fn send(&self, request: HttpRequest) -> RuntimeResult<HttpResponse> {
            if let Ok(mut guard) = self.requests.lock() {
                guard.push(request);
            }
            Ok(HttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone(),
            })
        }
    }

    fn body_of(request: &HttpRequest) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let Some(body) = &request.body else {
            return Err("请求没有 body".into());
        };
        Ok(serde_json::from_slice(body)?)
    }

    #[tokio::test]
    async fn telegram_posts_expected_url_and_body() -> Result<(), Box<dyn std::error::Error>> {
        let transport = FakeTransport::new(
            200,
            serde_json::json!({
                "ok": true,
                "result": {"message_id": 42, "chat": {"id": 7}, "text": "hi"}
            }),
        );
        let adapter = TelegramAdapter::new(transport.clone(), "123:ABC", "7");
        let report = adapter.send_text("构建完成").await?;
        assert!(report.delivered);
        assert_eq!(report.message_id.as_deref(), Some("42"));
        assert_eq!(report.channel, ChannelKind::Telegram);

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://api.telegram.org/bot123:ABC/sendMessage"
        );
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].header("content-type"),
            Some("application/json; charset=utf-8")
        );
        let body = body_of(&requests[0])?;
        assert_eq!(body["chat_id"], "7");
        assert_eq!(body["text"], "构建完成");
        Ok(())
    }

    #[tokio::test]
    async fn telegram_maps_error_codes() -> Result<(), Box<dyn std::error::Error>> {
        let unauthorized = FakeTransport::new(401, serde_json::json!({"ok": false}));
        let adapter = TelegramAdapter::new(unauthorized, "bad-token", "7");
        let error = adapter.send_text("x").await.err().ok_or("401 必须报错")?;
        assert!(error.to_string().contains("token 无效"), "实际：{error}");

        let limited = FakeTransport::new(429, serde_json::json!({"ok": false}));
        let adapter = TelegramAdapter::new(limited, "t", "7");
        let error = adapter.send_text("x").await.err().ok_or("429 必须报错")?;
        assert!(error.to_string().contains("限流"), "实际：{error}");

        let rejected = FakeTransport::new(
            200,
            serde_json::json!({"ok": false, "description": "chat not found"}),
        );
        let adapter = TelegramAdapter::new(rejected, "t", "7");
        let error = adapter
            .send_text("x")
            .await
            .err()
            .ok_or("ok=false 必须报错")?;
        assert!(
            error.to_string().contains("chat not found"),
            "实际：{error}"
        );

        let empty = FakeTransport::new(200, serde_json::json!({"ok": true}));
        let adapter = TelegramAdapter::new(empty, "t", "7");
        assert!(adapter.send_text("  ").await.is_err(), "空消息必须被拒绝");
        Ok(())
    }

    #[tokio::test]
    async fn lark_posts_text_message_and_maps_code() -> Result<(), Box<dyn std::error::Error>> {
        let transport = FakeTransport::new(200, serde_json::json!({"code": 0, "msg": "success"}));
        let adapter = LarkWebhookAdapter::new(transport.clone(), "https://open.feishu.cn/hook/abc");
        let report = adapter.send_text("你好").await?;
        assert!(report.delivered);
        let requests = transport.requests();
        assert_eq!(requests[0].url, "https://open.feishu.cn/hook/abc");
        let body = body_of(&requests[0])?;
        assert_eq!(body["msg_type"], "text");
        assert_eq!(body["content"]["text"], "你好");

        let failed = FakeTransport::new(
            200,
            serde_json::json!({"code": 19021, "msg": "sign match fail"}),
        );
        let adapter = LarkWebhookAdapter::new(failed, "https://open.feishu.cn/hook/abc");
        let error = adapter
            .send_text("x")
            .await
            .err()
            .ok_or("code!=0 必须报错")?;
        assert!(error.to_string().contains("19021"), "实际：{error}");
        assert!(error.to_string().contains("sign match fail"));
        Ok(())
    }

    #[tokio::test]
    async fn wecom_posts_text_message_and_maps_errcode() -> Result<(), Box<dyn std::error::Error>> {
        let transport = FakeTransport::new(200, serde_json::json!({"errcode": 0, "errmsg": "ok"}));
        let adapter = WeComWebhookAdapter::new(
            transport.clone(),
            "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=k",
        );
        let report = adapter.send_text("部署完成").await?;
        assert!(report.delivered);
        let requests = transport.requests();
        assert!(requests[0].url.ends_with("?key=k"));
        let body = body_of(&requests[0])?;
        assert_eq!(body["msgtype"], "text");
        assert_eq!(body["text"]["content"], "部署完成");

        let failed = FakeTransport::new(
            200,
            serde_json::json!({"errcode": 93000, "errmsg": "invalid key"}),
        );
        let adapter = WeComWebhookAdapter::new(failed, "https://qyapi.weixin.qq.com/send?key=bad");
        let error = adapter
            .send_text("x")
            .await
            .err()
            .ok_or("errcode!=0 必须报错")?;
        assert!(error.to_string().contains("93000"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn parse_inbound_shapes() -> Result<(), Box<dyn std::error::Error>> {
        let transport = FakeTransport::new(200, serde_json::json!({}));
        let telegram = TelegramAdapter::new(transport.clone(), "t", "7");
        let update = serde_json::json!({
            "update_id": 1,
            "message": {
                "message_id": 11,
                "from": {"first_name": "小明", "username": "ming"},
                "chat": {"id": -100},
                "text": "跑一下测试"
            }
        });
        let message = telegram
            .parse_inbound(&update)?
            .ok_or("Telegram 消息必须能解析")?;
        assert_eq!(message.channel, ChannelKind::Telegram);
        assert_eq!(message.chat_id, "-100");
        assert_eq!(message.sender, "ming");
        assert_eq!(message.text, "跑一下测试");
        assert_eq!(message.message_id.as_deref(), Some("11"));

        let lark = LarkWebhookAdapter::new(transport.clone(), "https://x");
        let callback = serde_json::json!({
            "schema": "2.0",
            "event": {
                "sender": {"sender_id": {"open_id": "ou_123"}},
                "message": {
                    "message_id": "om_1",
                    "chat_id": "oc_1",
                    "content": "{\"text\":\"发版了\"}"
                }
            }
        });
        let message = lark.parse_inbound(&callback)?.ok_or("飞书消息必须能解析")?;
        assert_eq!(message.channel, ChannelKind::Lark);
        assert_eq!(message.text, "发版了");
        assert_eq!(message.sender, "ou_123");

        let wecom = WeComWebhookAdapter::new(transport, "https://x");
        assert!(wecom.parse_inbound(&callback)?.is_none());
        Ok(())
    }
}
