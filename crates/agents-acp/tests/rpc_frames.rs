//! JSON-RPC 2.0 帧编解码测试。

use std::error::Error;

use agents_acp::{RpcErrorObject, RpcId, RpcMessage};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn parses_request_with_number_id() -> TestResult {
    let line = r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s1"}}"#;
    let frame = RpcMessage::parse_line(line)?;
    match frame {
        RpcMessage::Request { id, method, params } => {
            assert_eq!(id, RpcId::Number(7));
            assert_eq!(method, "session/prompt");
            assert_eq!(
                params
                    .and_then(|value| value["sessionId"].as_str().map(str::to_string))
                    .as_deref(),
                Some("s1")
            );
        }
        other => return Err(format!("期望请求帧，实际 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn parses_notification_with_string_id_free_shape() -> TestResult {
    let line = r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{}}}"#;
    let frame = RpcMessage::parse_line(line)?;
    match frame {
        RpcMessage::Notification { method, .. } => assert_eq!(method, "session/update"),
        other => return Err(format!("期望通知帧，实际 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn parses_reverse_request_with_text_id() -> TestResult {
    let line =
        r#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{}}"#;
    let frame = RpcMessage::parse_line(line)?;
    match frame {
        RpcMessage::Request { id, method, .. } => {
            assert_eq!(id, RpcId::Text("perm-1".to_string()));
            assert_eq!(method, "session/request_permission");
        }
        other => return Err(format!("期望请求帧，实际 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn parses_success_response() -> TestResult {
    let line = r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#;
    let frame = RpcMessage::parse_line(line)?;
    match frame {
        RpcMessage::Response { result, error, .. } => {
            assert!(error.is_none());
            assert_eq!(
                result.and_then(|value| value["stopReason"].as_str().map(str::to_string)),
                Some("end_turn".to_string())
            );
        }
        other => return Err(format!("期望响应帧，实际 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn parses_error_response_with_data() -> TestResult {
    let line = r#"{"jsonrpc":"2.0","id":"x","error":{"code":-32601,"message":"不支持","data":{"method":"session/fork"}}}"#;
    let frame = RpcMessage::parse_line(line)?;
    match frame {
        RpcMessage::Response { error, .. } => {
            let error = error.ok_or("缺少 error")?;
            assert_eq!(error.code, -32601);
            assert!(error.is_method_not_found());
            assert_eq!(
                error
                    .data
                    .and_then(|value| value["method"].as_str().map(str::to_string))
                    .as_deref(),
                Some("session/fork")
            );
        }
        other => return Err(format!("期望响应帧，实际 {other:?}").into()),
    }
    Ok(())
}

#[test]
fn tolerates_unknown_fields_everywhere() -> TestResult {
    let line = concat!(
        r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{},"#,
        r#""_meta":{"trace":"abc"},"futureField":[1,2,3]}"#
    );
    let frame = RpcMessage::parse_line(line)?;
    assert_eq!(frame.id(), Some(&RpcId::Number(3)));

    let response = r#"{"jsonrpc":"2.0","id":4,"result":null,"extra":{"a":1}}"#;
    let frame = RpcMessage::parse_line(response)?;
    assert!(matches!(frame, RpcMessage::Response { .. }));
    Ok(())
}

#[test]
fn rejects_malformed_frames() -> TestResult {
    for line in [
        r#"[{"jsonrpc":"2.0","id":1,"method":"x"}]"#,
        r#"{"jsonrpc":"2.0"}"#,
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"x"}}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"x"}"#,
        "",
    ] {
        assert!(RpcMessage::parse_line(line).is_err(), "应拒绝：{line}");
    }
    Ok(())
}

#[test]
fn roundtrips_through_line_encoding() -> TestResult {
    let frames = vec![
        RpcMessage::request(1_i64, "session/prompt", Some(serde_json::json!({"a":1}))),
        RpcMessage::notification("session/cancel", Some(serde_json::json!({"sessionId":"s"}))),
        RpcMessage::success(2_i64, serde_json::json!({"ok":true})),
        RpcMessage::failure(3_i64, RpcErrorObject::new(-32000, "失败")),
    ];
    for frame in frames {
        let line = frame.to_line()?;
        assert!(!line.contains('\n'));
        let parsed = RpcMessage::parse_line(&line)?;
        assert_eq!(parsed, frame);
    }
    Ok(())
}

#[test]
fn encodes_null_result_as_result_null() -> TestResult {
    let frame = RpcMessage::success(9_i64, serde_json::Value::Null);
    let line = frame.to_line()?;
    assert!(line.contains("\"result\":null"));
    Ok(())
}
