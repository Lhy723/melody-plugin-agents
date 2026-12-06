//! 底部终端抽屉。
//!
//! 终端是「宿主托管」的高阶槽：插件只声明 pane 列表与当前 pane，字节流由
//! daemon 直接发 `terminal_output` 帧、输入走 `terminal_input` 帧，都不经过
//! `ViewPatchOp`。因此这里没有任何「往画布上写字符」的逻辑 —— 那样做只会和宿主
//! 的 PTY 渲染打架。
//!
//! 抽屉固定在内容区最底边：没有 pane 或用户折叠时只有一行贴边底栏，展开时用
//! 纵向 Split 贴底，`TerminalProps.fill = true` 占满抽屉剩余高度；折叠只是隐藏
//! 视图，PTY 与滚动缓冲都保留。
//!
//! id 规则是不对称的（见 `agents-protocol::pane`）：`Widget("terminal")` 的
//! `props.pane_id` **必须**带 `melody.agents:` 前缀，而 NDJSON 帧里只写局部
//! id。状态里存的是局部 id，渲染时才拼前缀。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, TextStyle, ViewNode};

use super::*;

impl AgentsView {
    /// 终端抽屉（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_terminal_region(&self) -> ViewNode {
        // 没有终端，或用户主动折叠：都只留一条单行贴底栏。
        if self.terminals.is_empty() || self.terminal_collapsed {
            return self.build_terminal_bar();
        }

        let mut header: Vec<ViewNode> = vec![tabs(
            TERMINAL_TABS,
            self.terminal_tab_specs(),
            &self.selected_terminal_id(),
        )];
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
        let has_pane = self.active_pane().is_some();
        // 清屏 / 关闭只作用在当前 pane 上：没有 pane 就没有作用对象。
        header.push(ViewNode::Button {
            id: TERMINAL_CLEAR.to_string(),
            label: String::new(),
            style: ButtonStyle::Ghost,
            disabled: !has_pane,
            icon: Some("eraser".to_string()),
            tooltip: Some(if has_pane {
                "清空当前终端的可见输出（不结束进程）".to_string()
            } else {
                "没有可清的终端".to_string()
            }),
            loading: false,
            size: ControlSize::Sm,
        });
        header.push(icon_button(TERMINAL_NEW, "plus", "新建终端"));
        header.push(icon_button(
            TERMINAL_TOGGLE,
            "chevron-down",
            "折叠终端抽屉（保留进程）",
        ));
        header.push(ViewNode::Button {
            id: TERMINAL_CLOSE.to_string(),
            label: String::new(),
            style: ButtonStyle::Ghost,
            disabled: !has_pane,
            icon: Some("x".to_string()),
            tooltip: Some("关闭当前终端".to_string()),
            loading: false,
            size: ControlSize::Sm,
        });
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
                    "fill": true,
                }),
            },
            None => empty("没有终端", "点工具条的 + 开一个 PTY"),
        };

        boxed(
            TERMINAL_REGION,
            Spacing::Xs,
            vstack_fill(
                Spacing::Xs,
                vec![
                    hstack_gap(Spacing::Xs, header),
                    fill_box(Spacing::None, body),
                ],
            ),
        )
    }

    /// 贴底单行底栏：左侧标题，右侧「展开 / 新建」纯图标。
    fn build_terminal_bar(&self) -> ViewNode {
        let mut row = vec![ViewNode::Text {
            id: None,
            content: "终端".to_string(),
            style: TextStyle {
                size: agents_protocol::TextSize::Sm,
                color: ColorToken::Muted,
                ..TextStyle::default()
            },
        }];
        if !self.terminals.is_empty() {
            row.push(badge(
                format!("{} 个", self.terminals.len()),
                ColorToken::Muted,
            ));
        }
        row.push(ViewNode::Spacer);
        if !self.terminals.is_empty() {
            row.push(icon_button(TERMINAL_TOGGLE, "chevron-up", "展开终端抽屉"));
        }
        row.push(icon_button(TERMINAL_NEW, "plus", "新建终端"));
        boxed(TERMINAL_REGION, Spacing::Xs, hstack_gap(Spacing::Xs, row))
    }

    /// 终端标签页描述。
    fn terminal_tab_specs(&self) -> Vec<agents_protocol::TabSpec> {
        self.terminals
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
            .collect()
    }

    /// 当前选中的终端 id（失效时回落到第一个）。
    fn selected_terminal_id(&self) -> String {
        self.active_terminal
            .clone()
            .filter(|id| self.terminals.iter().any(|pane| &pane.pane_id == id))
            .or_else(|| self.terminals.first().map(|pane| pane.pane_id.clone()))
            .unwrap_or_default()
    }

    /// 当前 pane 的运行状态：运行中 / 已退出（退出码）。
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
    pub(crate) fn active_pane(&self) -> Option<&TerminalPaneVm> {
        let active = self
            .active_terminal
            .as_ref()
            .and_then(|id| self.terminals.iter().find(|pane| &pane.pane_id == id));
        active.or_else(|| self.terminals.first())
    }
}
