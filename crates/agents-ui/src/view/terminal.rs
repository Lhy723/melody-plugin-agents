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
        // 没有终端时只留一条单行折叠栏：左侧标题、右侧唯一入口。
        // 空态卡片 + 清屏/关闭/窗口按钮全都没有作用对象，只会把主区挤小。
        if self.terminals.is_empty() {
            return boxed(
                TERMINAL_REGION,
                Spacing::Xs,
                hstack(vec![
                    muted_text("终端"),
                    ViewNode::Spacer,
                    small_button(TERMINAL_NEW, "新建终端", Some("terminal")),
                ]),
            );
        }

        let mut header = Vec::new();
        {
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

        header.push(self.build_terminal_status());
        header.push(ViewNode::Spacer);
        let active_output = self
            .active_terminal
            .as_ref()
            .and_then(|id| self.terminal_bytes.get(id))
            .copied()
            .unwrap_or(0);
        if active_output > 0 {
            header.push(badge("有输出", ColorToken::Muted));
        }
        // 清屏只作用在「当前正在显示的那个 pane」上：没有 pane 就没有可清的对象，
        // 按钮禁用，而不是发给 daemon 一个空 id。
        let active_pane_id = self.active_pane().map(|pane| pane.pane_id.clone());
        header.push(ViewNode::Button {
            id: TERMINAL_CLEAR.to_string(),
            label: "清屏".to_string(),
            style: agents_protocol::ButtonStyle::Secondary,
            disabled: active_pane_id.is_none(),
            icon: Some("eraser".to_string()),
            tooltip: Some(if active_pane_id.is_some() {
                "清空当前终端的可见输出（不结束进程）".to_string()
            } else {
                "没有可清的终端".to_string()
            }),
            loading: false,
            size: agents_protocol::ControlSize::Sm,
        });
        header.push(small_button(TERMINAL_NEW, "新建终端", Some("terminal")));
        header.push(small_button(TERMINAL_CLOSE, "关闭", Some("x")));
        // 终端区在子窗口里会再渲染一份；那里 `popped` 里是 Terminal 自己，
        // 所以只出现「收回」，不会出现「弹出自己」。
        header.extend(self.window_controls(&WindowContent::Terminal));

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
            id: None,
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

    /// 当前 pane 的运行状态：运行中 / 已退出（退出码）。
    ///
    /// 终端里的命令跑没跑完、上一次退出码是多少，是「这条命令到底成没成」唯一
    /// 的答案；没有它，用户只能去终端里敲 `echo $?`。
    fn build_terminal_status(&self) -> ViewNode {
        let Some(pane) = self.active_pane() else {
            return ViewNode::Spacer;
        };
        let state = self
            .terminal_state
            .get(&pane.pane_id)
            .copied()
            .unwrap_or_default();
        let (label, tone) = if state.running {
            ("运行中".to_string(), ColorToken::Primary)
        } else {
            match state.exit_code {
                Some(0) => ("已退出（0）".to_string(), ColorToken::Success),
                Some(code) => (format!("已退出（{code}）"), ColorToken::Danger),
                None => ("已退出".to_string(), ColorToken::Muted),
            }
        };
        boxed(TERMINAL_STATUS, Spacing::None, badge(label, tone))
    }

    /// 当前显示的 pane（活动 id 失效时回落到第一个）。
    ///
    /// `pub(crate)`：清屏按钮在对话事件入口里也要用它，否则「界面显示 A、
    /// 事件清的却是 B」。
    pub(crate) fn active_pane(&self) -> Option<&TerminalPaneVm> {
        let active = self
            .active_terminal
            .as_ref()
            .and_then(|id| self.terminals.iter().find(|pane| &pane.pane_id == id));
        active.or_else(|| self.terminals.first())
    }
}
