//! 右抽屉：文件树与仓库面板。
//!
//! 右抽屉宽度只有内容区的 28%（1440 下约 320px），所以这里一律用「树 + 表格 +
//! 一行小按钮」的窄版式，不放大卡片。

use agents_protocol::{ColorToken, Spacing, ViewNode};

use super::repo_page::repo_pull_rows;
use super::*;

impl AgentsView {
    /// 文件页：过滤框 + 文件树。
    pub(crate) fn build_files_pane(&self) -> ViewNode {
        // 文件区也能把「当前文件」弹成独立窗（双屏对代码时，对话窗留在主屏）。
        let mut header = vec![muted_text("文件"), ViewNode::Spacer];
        header.extend(self.window_controls_with(
            &WindowContent::Editor,
            (FILES_POPOUT, FILES_FLOAT, FILES_RECALL),
        ));
        vstack(vec![
            hstack(header),
            ViewNode::Input {
                id: RIGHT_FILE_FILTER.to_string(),
                value: self.file_filter.clone(),
                label: None,
                placeholder: Some("过滤文件".to_string()),
                secret: false,
            },
            self.build_files_body(),
        ])
    }

    /// 文件面板主体（带 id 的容器）。
    ///
    /// 过滤输入非空时优先展示服务端搜索结果（覆盖未展开的深层目录）；结果
    /// 还没回来就先对已加载的树做本地收窄，保证输入即时生效。
    pub(crate) fn build_files_body(&self) -> ViewNode {
        let query = self.file_filter.trim();
        let nodes = if !query.is_empty() {
            match &self.file_search_results {
                Some(nodes) => nodes.clone(),
                None => filter_file_nodes(&self.file_tree_source, query),
            }
        } else {
            self.file_tree_source.clone()
        };
        let body = if nodes.is_empty() {
            if query.is_empty() {
                empty("没有文件", "工作区还没扫描，或过滤条件太严")
            } else {
                empty(
                    "没有匹配的文件",
                    "换一个文件名片段试试；搜索会跳过 .git / node_modules / target",
                )
            }
        } else {
            let mut used = std::collections::BTreeSet::new();
            let mut paths = std::collections::BTreeMap::new();
            let expanded = self.file_expanded.clone();
            let tree = build_file_nodes(&nodes, &mut used, &mut paths, &expanded);
            ViewNode::Tree {
                id: RIGHT_FILE_TREE.to_string(),
                nodes: tree,
                selected: self.file_selected.clone(),
            }
        };
        // 右键菜单挂在容器上：文件树节点本身不支持 `context_menu`，但容器可以。
        // 菜单项的动作按「当前选中的文件」解析（见 `on_context_menu`）。
        ViewNode::Box {
            id: Some(RIGHT_FILES_BODY.to_string()),
            padding: Spacing::None,
            radius: agents_protocol::RadiusToken::None,
            background: None,
            border: None,
            max_width: None,
            clickable: false,
            accept_drops: true,
            context_menu: vec![agents_protocol::host_api::ContextMenuItem {
                id: CONTEXT_COPY_PATH.to_string(),
                label: "复制路径".to_string(),
                disabled: self.file_selected.is_none(),
            }],
            child: Box::new(body),
        }
    }

    /// 仓库页：议题 / 拉取请求 / 检查。
    pub(crate) fn build_repo_pane(&self) -> ViewNode {
        vstack(vec![
            hstack(vec![
                ViewNode::Text {
                    id: None,
                    content: "仓库".to_string(),
                    style: agents_protocol::TextStyle::default(),
                },
                ViewNode::Spacer,
                small_button(REPO_REFRESH, "刷新", Some("refresh-cw")),
                small_button(REPO_NEW_ISSUE, "新建议题", Some("plus")),
            ]),
            self.build_repo_body(),
        ])
    }

    /// 仓库面板主体（带 id 的容器）。
    pub(crate) fn build_repo_body(&self) -> ViewNode {
        let body = if self.issues.is_empty() && self.pulls.is_empty() && self.checks.is_empty() {
            empty(
                "尚未连接仓库",
                "配置 GitHub / GitLab / Gitea 连接后，这里会显示议题、拉取请求与检查结果",
            )
        } else {
            // 筛选是客户端行为：列表本来就在内存里，再请求一次既慢又会闪。
            let issues = self.visible_issues();
            let pulls = self.visible_pulls();
            let mut children: Vec<ViewNode> = vec![
                hstack_wrap(vec![
                    select(
                        REPO_FILTER_STATE,
                        None,
                        repo_filter_options(),
                        &self.repo_filter_state,
                    ),
                    ViewNode::Input {
                        id: REPO_FILTER_QUERY.to_string(),
                        value: self.repo_filter_query.clone(),
                        label: None,
                        placeholder: Some("筛选标题 / 分支".to_string()),
                        secret: false,
                    },
                ]),
                hstack_wrap(vec![
                    self.repo_label_select(REPO_LABEL_FILTER),
                    muted_text(format!("议题 {} 条", self.issues.len())),
                ]),
            ];

            children.push(hstack_wrap(vec![
                text("议题"),
                ViewNode::Spacer,
                select(
                    REPO_ISSUE_SELECT,
                    None,
                    issue_options(&issues),
                    &self
                        .issue_select
                        .map(|number| number.to_string())
                        .unwrap_or_default(),
                ),
                small_button(REPO_ISSUE_TO_TODO, "转待办", Some("list-todo")),
            ]));
            children.push(issue_table(&issues));
            children.push(divider());

            children.push(hstack_wrap(vec![
                text("拉取请求"),
                ViewNode::Spacer,
                select(
                    REPO_PR_SELECT,
                    None,
                    pull_options(&pulls),
                    &self
                        .pull_select
                        .map(|number| number.to_string())
                        .unwrap_or_default(),
                ),
                small_button(REPO_MERGE_PR, "合并", Some("git-merge")),
                small_button(REPO_OPEN_PR, "打开", Some("external-link")),
            ]));
            children.push(repo_pull_rows(&pulls, RIGHT_PULL_FILES_PREFIX));
            children.push(divider());

            children.push(text("检查"));
            if self.checks.is_empty() {
                children.push(muted_text("暂无检查结果"));
            } else {
                let mut chips = Vec::new();
                for check in self.checks.iter().take(24) {
                    chips.push(badge(
                        format!(
                            "{} · {}",
                            status_label(&check.conclusion),
                            crate::text::truncate_chars(&check.name, 24)
                        ),
                        check_tone(&check.conclusion),
                    ));
                }
                children.push(hstack_wrap(chips));
            }

            vstack_gap(Spacing::Sm, children)
        };
        boxed(REPO_BODY, Spacing::None, body)
    }
}

fn issue_options(issues: &[IssueVm]) -> Vec<ViewSelectOption> {
    issues
        .iter()
        .take(64)
        .map(|issue| {
            option(
                issue.number.to_string(),
                format!(
                    "#{} {}",
                    issue.number,
                    crate::text::truncate_chars(&issue.title, 24)
                ),
            )
        })
        .collect()
}

fn pull_options(pulls: &[PullVm]) -> Vec<ViewSelectOption> {
    pulls
        .iter()
        .take(64)
        .map(|pull| {
            option(
                pull.number.to_string(),
                format!(
                    "#{} {}",
                    pull.number,
                    crate::text::truncate_chars(&pull.title, 24)
                ),
            )
        })
        .collect()
}

fn issue_table(issues: &[IssueVm]) -> ViewNode {
    let headers = vec![
        "编号".to_string(),
        "标题".to_string(),
        "状态".to_string(),
        "负责人".to_string(),
    ];
    let rows: Vec<Vec<String>> = issues
        .iter()
        .take(200)
        .map(|issue| {
            vec![
                format!("#{}", issue.number),
                crate::text::truncate_chars(&issue.title, 120),
                status_label(&issue.state),
                crate::text::truncate_chars(&issue.assignee, 24),
            ]
        })
        .collect();
    table(headers, rows, "暂无议题")
}

/// 宿主 `Table` 不接受空表头，但接受「零数据行」；空数据时退化成一行说明，
/// 避免在 320px 宽的抽屉里摆一张只有表头的空表格。
fn table(headers: Vec<String>, rows: Vec<Vec<String>>, placeholder: &str) -> ViewNode {
    if rows.is_empty() {
        return muted_text(placeholder);
    }
    ViewNode::Table { headers, rows }
}

fn check_tone(conclusion: &str) -> ColorToken {
    match conclusion {
        "success" => ColorToken::Success,
        "failure" => ColorToken::Danger,
        "pending" => ColorToken::Warning,
        _ => ColorToken::Muted,
    }
}
