//! 终端 pane id 的加/剥前缀规则。
//!
//! 宿主与插件对 `pane_id` 的约定是**不对称**的（真源：
//! `melody-plugin-host/src/sidecar_backend.rs` 的 `qualify_pane_id` /
//! `split_pane_id`）：
//!
//! - `ViewNode::Widget { kind: "terminal" }` 的 `props.pane_id` **必须**带插件前缀：
//!   `melody.agents:<local>`；
//! - NDJSON 的 `terminal_output` / `terminal_input` / `terminal_resize` 帧里只写
//!   **局部 id** `<local>`，前缀由宿主自动加/剥。
//!
//! 因此 `local_pane_id` 必须拒绝外来前缀 —— 否则一个写错的 id 会被宿主拼成
//! `melody.agents:other.plugin:pane`，输出永远到不了目标终端。

use crate::error::ProtocolError;

/// 终端 pane id 的插件前缀（= [`crate::PLUGIN_ID`] + `:`）。
pub const PANE_PREFIX: &str = "melody.agents:";

/// 局部 pane id 的字节上限（`term-<n>` 远用不到这么长，留出可读余量）。
pub const MAX_LOCAL_PANE_ID_BYTES: usize = 64;

/// 局部 pane id 是否是合法形态（不分配内存的判定）。
///
/// 规则：非空、不超过 [`MAX_LOCAL_PANE_ID_BYTES`] 字节、只含小写字母/数字/`-`/`_`。
/// 不允许 `:`，也就天然排除了「已经带前缀的完整 id」。
pub fn is_local_pane_id(local: &str) -> bool {
    !local.is_empty()
        && local.len() <= MAX_LOCAL_PANE_ID_BYTES
        && local.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

/// 校验局部 pane id，失败时返回带上下文的错误。
pub fn validate_local_pane_id(local: &str) -> Result<(), ProtocolError> {
    if local.is_empty() {
        return Err(ProtocolError::EmptyPaneId);
    }
    if local.len() > MAX_LOCAL_PANE_ID_BYTES {
        return Err(ProtocolError::PaneIdTooLong {
            value: local.to_string(),
            limit: MAX_LOCAL_PANE_ID_BYTES,
        });
    }
    if !is_local_pane_id(local) {
        return Err(ProtocolError::InvalidPaneId {
            value: local.to_string(),
        });
    }
    Ok(())
}

/// 给局部 id 加插件前缀，得到 `props.pane_id` 需要的完整 id。
pub fn qualify_pane_id(local: &str) -> Result<String, ProtocolError> {
    validate_local_pane_id(local)?;
    Ok(format!("{PANE_PREFIX}{local}"))
}

/// 剥掉插件前缀，得到帧里使用的局部 id。
///
/// 前缀不是本插件的（含完全不带前缀、或带了 `other.plugin:` 这类）一律报
/// [`ProtocolError::ForeignPaneId`]，绝不做「宽容地按 `:` 切一刀」的猜测。
pub fn local_pane_id(full: &str) -> Result<&str, ProtocolError> {
    let Some(local) = full.strip_prefix(PANE_PREFIX) else {
        return Err(ProtocolError::ForeignPaneId {
            prefix: PANE_PREFIX,
            value: full.to_string(),
        });
    };
    validate_local_pane_id(local)?;
    Ok(local)
}

/// 完整 id 是否属于本插件（不报错的探测，供日志/路由快速分流）。
pub fn is_this_plugin_pane(full: &str) -> bool {
    local_pane_id(full).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_matches_the_plugin_id() -> Result<(), ProtocolError> {
        // 前缀必须是 `PLUGIN_ID` + `:`：两处写死会漂移，这里钉住。
        assert_eq!(PANE_PREFIX, format!("{}:", crate::PLUGIN_ID));
        Ok(())
    }

    #[test]
    fn qualify_and_strip_roundtrip() -> Result<(), ProtocolError> {
        let full = qualify_pane_id("term-1")?;
        assert_eq!(full, "melody.agents:term-1");
        assert_eq!(local_pane_id(&full)?, "term-1");
        assert!(is_this_plugin_pane(&full));
        Ok(())
    }

    #[test]
    fn foreign_prefix_is_rejected() -> Result<(), ProtocolError> {
        // 其它插件的 pane 必须拒绝，否则输出会被路由到别人的终端。
        for value in [
            "melody.notes:term-1",
            "term-1",
            "melody.agents.term-1",
            "Melody.Agents:term-1",
        ] {
            match local_pane_id(value) {
                Err(ProtocolError::ForeignPaneId { prefix, .. }) => assert_eq!(prefix, PANE_PREFIX),
                other => panic!("`{value}` 必须被判为外来前缀，实际：{other:?}"),
            }
            assert!(!is_this_plugin_pane(value));
        }
        Ok(())
    }

    #[test]
    fn malformed_local_ids_are_rejected() -> Result<(), ProtocolError> {
        // 空局部 id、带冒号、带空格、带大写、带非 ASCII 都是非法形态。
        for value in [
            "melody.agents:",
            "melody.agents:term:1",
            "melody.agents:term 1",
            "melody.agents:Term-1",
            "melody.agents:终端-1",
        ] {
            assert!(local_pane_id(value).is_err(), "`{value}` 必须被拒绝");
        }
        Ok(())
    }

    #[test]
    fn overlong_local_id_is_rejected() -> Result<(), ProtocolError> {
        let long = "a".repeat(MAX_LOCAL_PANE_ID_BYTES + 1);
        match validate_local_pane_id(&long) {
            Err(ProtocolError::PaneIdTooLong { limit, .. }) => {
                assert_eq!(limit, MAX_LOCAL_PANE_ID_BYTES)
            }
            other => panic!("超长局部 id 必须报 PaneIdTooLong，实际：{other:?}"),
        }
        // 恰好等于上限是合法的。
        let exact = "a".repeat(MAX_LOCAL_PANE_ID_BYTES);
        validate_local_pane_id(&exact)?;
        Ok(())
    }
}
