//! 仓库页：连接表单 / 连接卡 + 议题与拉取请求表格。
//!
//! 右抽屉里那份「仓库」面板只做窄版快览（下拉选议题、选 PR、一键转待办），
//! 这一页是**配置入口**：没有连接时给一张能填完的表单，有连接时给连接卡和
//! 测试/删除按钮。两处的控件 id 前缀不同（`repo-connect-*` / `repo-test-*`），
//! 因此「中间区停在仓库页、右抽屉也停在仓库页」时不会撞 id。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

impl AgentsView {
    /// 仓库页根节点。
    pub(crate) fn build_repo_page(&self) -> ViewNode {
        vstack(vec![
            hstack(vec![
                text("仓库连接"),
                ViewNode::Spacer,
                muted_text(format!(
                    "已连接 {} 个",
                    self.repo_connections.len().min(MAX_REPO_CONNECTIONS)
                )),
            ]),
            self.build_repo_page_body(),
        ])
    }

    /// 仓库页主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_repo_page_body(&self) -> ViewNode {
        let body = if self.repo_connections.is_empty() {
            self.build_repo_form()
        } else {
            self.build_repo_connections()
        };
        boxed(REPO_PAGE_BODY, Spacing::None, body)
    }

    /// 未连接时的表单。
    fn build_repo_form(&self) -> ViewNode {
        let can_connect = !self.repo_form.base_url.trim().is_empty()
            && !self.repo_form.owner.trim().is_empty()
            && !self.repo_form.repo.trim().is_empty()
            && !self.repo_form.token_env.trim().is_empty();
        vstack_gap(
            Spacing::Sm,
            vec![
                alert(
                    "还没有连接仓库",
                    Some("填好服务商与仓库信息后建立连接，这里会显示议题与拉取请求。".to_string()),
                    ColorToken::Primary,
                ),
                select(
                    REPO_CONNECT_PROVIDER,
                    Some("服务商"),
                    repo_provider_options(),
                    &self.repo_form.provider,
                ),
                ViewNode::Input {
                    id: REPO_CONNECT_BASE_URL.to_string(),
                    value: self.repo_form.base_url.clone(),
                    label: Some("服务地址".to_string()),
                    placeholder: Some("https://github.com".to_string()),
                    secret: false,
                },
                ViewNode::Input {
                    id: REPO_CONNECT_OWNER.to_string(),
                    value: self.repo_form.owner.clone(),
                    label: Some("所有者".to_string()),
                    placeholder: Some("例如：Lhy723".to_string()),
                    secret: false,
                },
                ViewNode::Input {
                    id: REPO_CONNECT_REPO.to_string(),
                    value: self.repo_form.repo.clone(),
                    label: Some("仓库".to_string()),
                    placeholder: Some("例如：melody-alpha".to_string()),
                    secret: false,
                },
                ViewNode::Input {
                    id: REPO_CONNECT_TOKEN_ENV.to_string(),
                    value: self.repo_form.token_env.clone(),
                    label: Some("令牌环境变量名".to_string()),
                    placeholder: Some("GITHUB_TOKEN".to_string()),
                    secret: false,
                },
                ViewNode::Switch {
                    id: REPO_CONNECT_TEST_FIRST.to_string(),
                    label: "连接前先测试".to_string(),
                    value: self.repo_form.test_first,
                    description: Some("用只读接口验证令牌与权限，再落库".to_string()),
                },
                hstack(vec![
                    ViewNode::Spacer,
                    ViewNode::Button {
                        id: REPO_CONNECT_SUBMIT.to_string(),
                        label: "建立连接".to_string(),
                        style: ButtonStyle::Primary,
                        disabled: !can_connect,
                        icon: Some("link".to_string()),
                        tooltip: Some(if can_connect {
                            "令牌只通过环境变量读取，UI 不保存明文".to_string()
                        } else {
                            "服务地址、所有者、仓库与令牌变量名都不能为空".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                ]),
            ],
        )
    }

    /// 已连接时的连接卡 + Issues / PRs 表格。
    fn build_repo_connections(&self) -> ViewNode {
        let mut children: Vec<ViewNode> = Vec::new();
        for (index, connection) in self
            .repo_connections
            .iter()
            .take(MAX_REPO_CONNECTIONS)
            .enumerate()
        {
            let mut card = vec![
                hstack_wrap(vec![
                    badge(
                        status_label(&connection.status),
                        repo_status_tone(&connection.status),
                    ),
                    text(format!(
                        "{}/{}",
                        crate::text::truncate_chars(&connection.owner, 32),
                        crate::text::truncate_chars(&connection.repo, 32)
                    )),
                    ViewNode::Spacer,
                    small_button(&indexed(REPO_TEST_PREFIX, index), "测试连接", Some("plug")),
                    small_button(&indexed(REPO_DELETE_PREFIX, index), "删除", Some("trash-2")),
                ]),
                muted_text(format!(
                    "{} · {}",
                    provider_label(&connection.provider),
                    crate::text::truncate_chars(&connection.base_url, 60)
                )),
            ];
            if let Some(result) = &self.repo_test {
                if result.id == connection.id {
                    card.push(alert(
                        if result.ok {
                            "连接正常"
                        } else {
                            "连接失败"
                        },
                        Some(crate::text::truncate_chars(&result.message, 200)),
                        if result.ok {
                            ColorToken::Success
                        } else {
                            ColorToken::Danger
                        },
                    ));
                }
            }
            children.push(boxed(
                &format!("repo-connection-{index}"),
                Spacing::Sm,
                vstack_gap(Spacing::Xs, card),
            ));
        }

        children.push(divider());
        children.push(text("议题"));
        if self.issues.is_empty() {
            children.push(muted_text("暂无议题"));
        } else {
            children.push(repo_issue_table(&self.issues));
        }
        children.push(text("拉取请求"));
        if self.pulls.is_empty() {
            children.push(muted_text("暂无拉取请求"));
        } else {
            children.push(repo_pull_table(&self.pulls));
        }

        vstack_gap(Spacing::Sm, children)
    }
}

/// 服务商选项。
pub(crate) fn repo_provider_options() -> Vec<ViewSelectOption> {
    vec![
        option("github", "GitHub"),
        option("gitlab", "GitLab"),
        option("gitea", "Gitea"),
        option("forgejo", "Forgejo"),
    ]
}

/// 服务商 id → 展示名。
///
/// 连接卡上直接渲染 `connection.provider` 会在中文界面里露出小写 `github`。
/// 这里与 [`repo_provider_options`] 共用同一套名字；不认识的 id 原样保留，
/// 免得新服务商落地时被显示成「未知」。
fn provider_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "github" => "GitHub".to_string(),
        "gitlab" => "GitLab".to_string(),
        "gitea" => "Gitea".to_string(),
        "forgejo" => "Forgejo".to_string(),
        _ => raw.trim().to_string(),
    }
}

fn repo_issue_table(issues: &[IssueVm]) -> ViewNode {
    let headers = vec![
        "编号".to_string(),
        "标题".to_string(),
        "状态".to_string(),
        "负责人".to_string(),
    ];
    let rows: Vec<Vec<String>> = issues
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|issue| {
            vec![
                format!("#{}", issue.number),
                crate::text::truncate_chars(&issue.title, 120),
                status_label(&issue.state),
                crate::text::truncate_chars(&issue.assignee, 24),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}

fn repo_pull_table(pulls: &[PullVm]) -> ViewNode {
    let headers = vec![
        "编号".to_string(),
        "标题".to_string(),
        "状态".to_string(),
        "分支".to_string(),
    ];
    let rows: Vec<Vec<String>> = pulls
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|pull| {
            vec![
                format!("#{}", pull.number),
                crate::text::truncate_chars(&pull.title, 120),
                status_label(&pull.state),
                crate::text::truncate_chars(&pull.branch, 32),
            ]
        })
        .collect();
    ViewNode::Table { headers, rows }
}

fn repo_status_tone(status: &str) -> ColorToken {
    match status.trim().to_ascii_lowercase().as_str() {
        "ok" | "success" => ColorToken::Success,
        "failure" | "failed" | "error" => ColorToken::Danger,
        "pending" | "unknown" | "" => ColorToken::Warning,
        _ => ColorToken::Muted,
    }
}
