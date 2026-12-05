//! 底部终端区。
//!
//! 终端是「宿主托管」的高阶槽：插件只声明 pane 列表与当前 pane，字节流由
//! daemon 直接发 `terminal_output` 帧、输入走 `terminal_input` 帧，都不经过
//! `ViewPatchOp`。因此这里没有任何「往画布上写字符」的逻辑 —— 那样做只会和宿主
//! 的 PTY 渲染打架。
//!
//! id 规则是不对称的（见 `agents-protocol::pane`）：`Widget("terminal")` 的
//! `props.pane_id` **必须**带 `melody.agents:` 前缀，而 NDJSON 帧里只写局部
//! id。状态里存的是局部 id，渲染时才拼前缀。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 终端区（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_terminal_region(&self) -> ViewNode {
        let mut header = Vec::new();

        if self.terminals.is_empty() {
            header.push(muted_text("终端已全部关闭"));
        } else {
            let tab_specs: Vec<agents_protocol::TabSpec> = self
                .terminals
                .iter()
                .map(|pane| {
                    let label = if pane.title.trim().is_empty() {
                        pane.pane_id.clone()
                    } else {
                        pane.title.clone()
                    };
                    agents_protocol::TabSpec {
                        id: pane.pane_id.clone(),
                        label: crate::text::truncate_chars(&label, 24),
                        badge: None,
                        closable: true,
                        dirty: false,
                    }
                })
                .collect();
            let selected = self
                .active_terminal
                .clone()
                .filter(|id| self.terminals.iter().any(|pane| &pane.pane_id == id))
                .unwrap_or_else(|| {
                    self.terminals
                        .first()
                        .map(|pane| pane.pane_id.clone())
                        .unwrap_or_default()
                });
            header.push(tabs(TERMINAL_TABS, tab_specs, &selected));
        }

        header.push(ViewNode::Spacer);
        if self.terminal_bytes > 0 {
            header.push(muted_text(format!("累计输出 {} 字节", self.terminal_bytes)));
        }
        header.push(small_button(TERMINAL_NEW, "新建终端", Some("terminal")));
        header.push(small_button(TERMINAL_CLOSE, "关闭", Some("x")));

        let body = match self.active_pane() {
            Some(pane) => ViewNode::Widget {
                kind: "terminal".to_string(),
                id: TERMINAL_VIEW.to_string(),
                props: serde_json::json!({
                    "pane_id": pane.qualified_pane_id(),
                    "title": pane.title,
                    "cols": pane.cols,
                    "rows": pane.rows,
                }),
            },
            None => empty(
                "没有终端",
                "点「新建终端」开一个 PTY；关闭最后一个标签后这里会折叠回空态",
            ),
        };

        // 标题颜色用主题 token，避免「终端区看起来像一块死掉的灰板」。
        let title = ViewNode::Text {
            content: "终端".to_string(),
            style: agents_protocol::TextStyle {
                size: agents_protocol::TextSize::Sm,
                color: ColorToken::Muted,
                ..agents_protocol::TextStyle::default()
            },
        };

        boxed(
            TERMINAL_REGION,
            Spacing::Sm,
            vstack_gap(Spacing::Xs, vec![hstack(header), title, body]),
        )
    }

    fn active_pane(&self) -> Option<&TerminalPaneVm> {
        let active = self
            .active_terminal
            .as_ref()
            .and_then(|id| self.terminals.iter().find(|pane| &pane.pane_id == id));
        active.or_else(|| self.terminals.first())
    }
}
