//! 浏览器页：可调试浏览器的标签页、Computer Use 开关与审计日志。
//!
//! 检测不到浏览器时页面不能是白板：给一条 `Alert` 说明原因，再给「重新检测」。
//! 打开 URL 在 Computer Use 开启时必须先过确认弹窗（宿主里那一步会真的代用户
//! 操作浏览器）；确认弹窗把 `action_id` 原样展示出来，用户批准/拒绝回传的都是
//! 同一个 id，daemon 侧不会把两次点击配错。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 浏览器页根节点。
    pub(crate) fn build_browser_page(&self) -> ViewNode {
        // 「重新检测」只在空态里出现一次：同一个 id 在树上出现两次会被宿主拒绝。
        let mut header = vec![text("可调试浏览器"), ViewNode::Spacer];
        if self.browser_available {
            header.push(small_button(
                BROWSER_REFRESH,
                "刷新标签页",
                Some("refresh-cw"),
            ));
        }
        vstack(vec![hstack(header), self.build_browser_body()])
    }

    /// 浏览器主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_browser_body(&self) -> ViewNode {
        let body = if !self.browser_available {
            vstack_gap(
                Spacing::Sm,
                vec![
                    alert(
                        "未检测到可调试浏览器",
                        Some(if self.browser_note.trim().is_empty() {
                            "请先启动带调试端口的 Chrome 或 Edge，然后点「重新检测」。".to_string()
                        } else {
                            self.browser_note.clone()
                        }),
                        ColorToken::Warning,
                    ),
                    hstack(vec![small_button(
                        BROWSER_REDETECT,
                        "重新检测",
                        Some("search"),
                    )]),
                ],
            )
        } else {
            let mut children: Vec<ViewNode> = Vec::new();
            if !self.browser_note.trim().is_empty() {
                children.push(muted_text(self.browser_note.clone()));
            }
            children.push(text("标签页"));
            if self.browser_tabs.is_empty() {
                children.push(muted_text("没有打开的标签页"));
            } else {
                children.push(browser_tab_table(&self.browser_tabs));
            }

            children.push(hstack_wrap(vec![
                ViewNode::Input {
                    id: BROWSER_URL.to_string(),
                    value: self.browser_url.clone(),
                    label: None,
                    placeholder: Some("https://example.com".to_string()),
                    secret: false,
                },
                ViewNode::Button {
                    id: BROWSER_OPEN.to_string(),
                    label: "打开".to_string(),
                    style: ButtonStyle::Secondary,
                    disabled: self.browser_url.trim().is_empty(),
                    icon: Some("external-link".to_string()),
                    tooltip: Some(if self.browser_cua {
                        "Computer Use 已开启，打开前需要确认".to_string()
                    } else {
                        "在激活的标签页里打开".to_string()
                    }),
                    loading: false,
                    size: ControlSize::Sm,
                },
            ]));

            children.push(ViewNode::Switch {
                id: BROWSER_CUA.to_string(),
                label: "Computer Use".to_string(),
                value: self.browser_cua,
                description: Some("允许插件代你点击与输入，每次操作都要确认".to_string()),
            });

            children.push(divider());
            children.push(text(format!(
                "审计日志（最近 {} 条）",
                MAX_BROWSER_AUDIT_ROWS
            )));
            if self.browser_audit.is_empty() {
                children.push(muted_text("还没有操作记录"));
            } else {
                children.push(browser_audit_table(&self.browser_audit));
            }

            vstack_gap(Spacing::Sm, children)
        };
        boxed(BROWSER_BODY, Spacing::None, body)
    }

    /// 浏览器操作确认弹窗。
    pub(crate) fn build_browser_confirm_modal(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        if let Some(confirm) = &self.browser_confirm {
            children.push(muted_text("操作 id"));
            children.push(text(crate::text::truncate_chars(&confirm.action_id, 120)));
            if !confirm.description.trim().is_empty() {
                children.push(text(confirm.description.clone()));
            }
        } else {
            children.push(muted_text("没有待确认的操作"));
        }
        children.push(hstack(vec![
            ViewNode::Spacer,
            ViewNode::Button {
                id: BROWSER_CONFIRM_REJECT.to_string(),
                label: "拒绝".to_string(),
                style: ButtonStyle::Danger,
                disabled: false,
                icon: Some("x".to_string()),
                tooltip: Some("拒绝后这次操作不会发生".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
            ViewNode::Button {
                id: BROWSER_CONFIRM_APPROVE.to_string(),
                label: "批准".to_string(),
                style: ButtonStyle::Primary,
                disabled: false,
                icon: Some("check".to_string()),
                tooltip: Some("批准后 daemon 会真的执行这一步".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));

        ViewNode::Modal {
            id: MODAL_BROWSER_CONFIRM.to_string(),
            open: self.browser_confirm.is_some(),
            title: "确认浏览器操作".to_string(),
            child: Box::new(vstack_gap(Spacing::Sm, children)),
        }
    }
}

fn browser_tab_table(tabs: &[BrowserTabVm]) -> ViewNode {
    let headers = vec!["标题".to_string(), "地址".to_string(), "状态".to_string()];
    let rows: Vec<Vec<String>> = tabs
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|tab| {
            vec![
                crate::text::truncate_chars(&tab.title, 60),
                crate::text::truncate_chars(&tab.url, 120),
                if tab.active {
                    "当前标签".to_string()
                } else {
                    "后台标签".to_string()
                },
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}

fn browser_audit_table(audit: &[BrowserAuditVm]) -> ViewNode {
    let headers = vec!["时间".to_string(), "动作".to_string(), "结果".to_string()];
    let rows: Vec<Vec<String>> = audit
        .iter()
        .take(MAX_BROWSER_AUDIT_ROWS)
        .map(|entry| {
            vec![
                crate::text::truncate_chars(&entry.at, 24),
                crate::text::truncate_chars(&entry.action, 80),
                status_label(&entry.result),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}
