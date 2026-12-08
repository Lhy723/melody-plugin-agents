//! 仓库页：连接表单 / 连接卡 + 议题与拉取请求表格。
//!
//! 右抽屉里那份「仓库」面板只做窄版快览（下拉选议题、选 PR、一键转待办），
//! 这一页是**配置入口**：没有连接时给一张能填完的表单，有连接时给连接卡和
//! 测试/删除按钮。两处的控件 id 前缀不同（`repo-connect-*` / `repo-test-*`），
//! 因此「中间区停在仓库页、右抽屉也停在仓库页」时不会撞 id。

use agents_protocol::{ButtonStyle, ColorToken, ControlSize, Spacing, ViewNode};

use super::*;

/// Git 面板展示的提交条数。
const MAX_COMMIT_ROWS: usize = 20;

impl AgentsView {
    /// 仓库页根节点。
    pub(crate) fn build_repo_page(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    REPO_PAGE_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            text("仓库"),
                            ViewNode::Spacer,
                            muted_text(format!(
                                "已连接 {} 个",
                                self.repo_connections.len().min(MAX_REPO_CONNECTIONS)
                            )),
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_repo_page_body()),
            ],
        )
    }

    /// 仓库页主体（带 id 的容器，补丁整块替换它）。
    pub(crate) fn build_repo_page_body(&self) -> ViewNode {
        let body = if self.repo_connections.is_empty() {
            self.build_repo_form()
        } else {
            self.build_repo_connections()
        };
        boxed(
            REPO_PAGE_BODY,
            Spacing::None,
            scroll_fill(vstack_gap(
                Spacing::Md,
                vec![
                    self.build_git_status_section(),
                    divider(),
                    self.build_worktrees_section(),
                    divider(),
                    self.build_branch_section(),
                    divider(),
                    self.build_commits_section(),
                    divider(),
                    body,
                ],
            )),
        )
    }

    /// 逐文件 Git 状态：已暂存与未暂存/未跟踪两份列表。
    pub(crate) fn build_git_status_section(&self) -> ViewNode {
        let status = &self.git_status;
        let mut header = vec![
            text("改动文件"),
            ViewNode::Spacer,
            muted_text(format!(
                "已暂存 {} · 未暂存 {}",
                status.staged.len(),
                status.unstaged.len()
            )),
        ];
        if !status.is_clean() {
            header.push(small_button(GIT_STAGE_ALL, "全部暂存", Some("plus")));
            header.push(small_button(GIT_UNSTAGE_ALL, "全部取消暂存", Some("minus")));
        }
        let mut children = vec![hstack_wrap(header)];
        if status.is_clean() {
            children.push(muted_text("工作区没有改动"));
            return vstack_gap(Spacing::Xs, children);
        }
        let staged_len = status.staged.len();
        if staged_len > 0 {
            children.push(muted_text(format!("已暂存（{staged_len}）")));
            for (index, file) in status.staged.iter().enumerate() {
                children.push(self.build_git_file_row(file, index, true, index));
            }
        }
        if !status.unstaged.is_empty() {
            children.push(muted_text(format!(
                "未暂存 / 未跟踪（{}）",
                status.unstaged.len()
            )));
            for (index, file) in status.unstaged.iter().enumerate() {
                // 打开文件的 id 要和已暂存列表共享编号空间，避免 DuplicateId。
                children.push(self.build_git_file_row(file, index, false, staged_len + index));
            }
        }
        vstack_gap(Spacing::Xs, children)
    }

    fn build_git_file_row(
        &self,
        file: &GitFileStatusVm,
        index: usize,
        staged: bool,
        open_index: usize,
    ) -> ViewNode {
        let mut row = vec![
            badge(file.status.clone(), ColorToken::Muted),
            small_button(
                &format!("{GIT_FILE_OPEN_PREFIX}{open_index}"),
                crate::text::truncate_chars(&file.path, 60),
                Some("file-code"),
            ),
            ViewNode::Spacer,
        ];
        if let Some(old) = file.old_path.as_deref().filter(|old| *old != file.path) {
            row.push(muted_text(format!(
                "← {}",
                crate::text::truncate_chars(old, 40)
            )));
        }
        if let (Some(additions), Some(deletions)) = (file.additions, file.deletions) {
            row.push(muted_text(format!("+{additions} −{deletions}")));
        }
        if staged {
            row.push(small_button(
                &format!("{GIT_FILE_UNSTAGE_PREFIX}{index}"),
                "取消暂存",
                Some("minus"),
            ));
        } else {
            row.push(small_button(
                &format!("{GIT_FILE_STAGE_PREFIX}{index}"),
                "暂存",
                Some("plus"),
            ));
            row.push(ViewNode::Button {
                id: format!("{GIT_FILE_DISCARD_PREFIX}{index}"),
                label: "丢弃".to_string(),
                style: ButtonStyle::Ghost,
                disabled: file.conflicted,
                icon: Some("trash".to_string()),
                tooltip: Some(if file.conflicted {
                    "冲突文件请先解决冲突，不能直接丢弃".to_string()
                } else {
                    "丢弃这个文件的未暂存改动（需二次确认）".to_string()
                }),
                loading: false,
                size: ControlSize::Sm,
            });
        }
        hstack_wrap(row)
    }

    /// Worktree 列表：路径、分支、主工作区 / 未提交改动标记与删除入口。
    pub(crate) fn build_worktrees_section(&self) -> ViewNode {
        let mut children = vec![hstack(vec![
            text("Worktree"),
            ViewNode::Spacer,
            muted_text(format!("{} 个", self.worktrees.len())),
        ])];
        if self.worktrees.is_empty() {
            children.push(muted_text("没有 Worktree（或当前目录不是 Git 仓库）"));
            return vstack_gap(Spacing::Xs, children);
        }
        for (index, worktree) in self.worktrees.iter().enumerate() {
            let mut row = vec![small_button(
                &format!("{WORKTREE_OPEN_PREFIX}{index}"),
                crate::text::truncate_chars(&worktree.path, 64),
                Some("folder-git-2"),
            )];
            if worktree.is_main {
                row.push(badge("主工作区", ColorToken::Accent));
            }
            if worktree.dirty {
                row.push(badge("有未提交改动", ColorToken::Warning));
            }
            if !worktree.branch.is_empty() {
                row.push(muted_text(&worktree.branch));
            }
            row.push(ViewNode::Spacer);
            if !worktree.is_main {
                row.push(small_button(
                    &format!("{WORKTREE_REMOVE_PREFIX}{index}"),
                    "删除",
                    Some("trash"),
                ));
            }
            children.push(hstack_wrap(row));
        }
        vstack_gap(Spacing::Xs, children)
    }

    /// 最近提交（Git 面板）：只读展示，不提供改写历史的入口。
    pub(crate) fn build_commits_section(&self) -> ViewNode {
        let mut children = vec![hstack_wrap(vec![
            text("最近提交"),
            ViewNode::Spacer,
            muted_text(format!("{} 条", self.commits.len())),
        ])];
        if self.commits.is_empty() {
            children.push(muted_text("没有提交记录（或当前目录不是 Git 仓库）"));
            return vstack_gap(Spacing::Xs, children);
        }
        let rows: Vec<Vec<String>> = self
            .commits
            .iter()
            .take(MAX_COMMIT_ROWS)
            .map(|commit| {
                vec![
                    crate::text::truncate_chars(&commit.short_sha, 12),
                    crate::text::truncate_chars(&commit.summary, 60),
                    crate::text::truncate_chars(&commit.author, 24),
                    crate::text::truncate_chars(&commit.time, 24),
                ]
            })
            .collect();
        children.push(ViewNode::Table {
            headers: vec![
                "提交".to_string(),
                "说明".to_string(),
                "作者".to_string(),
                "时间".to_string(),
            ],
            rows,
        });
        if self.commits.len() > MAX_COMMIT_ROWS {
            children.push(muted_text(format!(
                "只展示最近 {MAX_COMMIT_ROWS} 条（共 {} 条）",
                self.commits.len()
            )));
        }
        vstack_gap(Spacing::Xs, children)
    }

    /// 分支管理：当前分支 + 分支下拉 + 新建 / 切换 / 删除。
    ///
    /// 删除与切换都对着「下拉里选中的分支」，删除当前分支是禁用而不是报错 ——
    /// 让用户点下去再失败，等于把 daemon 的错误信息当成本地校验用。
    pub(crate) fn build_branch_section(&self) -> ViewNode {
        // 选项 value 必须非空、不重复：git 输出的分支名一般干净，但脏值在这里
        // 挡掉，别等到宿主拒绝整棵树。
        let mut seen = std::collections::BTreeSet::new();
        let options: Vec<ViewSelectOption> = self
            .branches
            .iter()
            .filter(|branch| !branch.name.trim().is_empty())
            .filter(|branch| seen.insert(branch.name.as_str()))
            .take(agents_protocol::host_api::MAX_VIEW_SELECT_OPTIONS)
            .map(|branch| {
                option(
                    crate::text::truncate_chars(&branch.name, 120),
                    if branch.current {
                        format!("{}（当前）", crate::text::truncate_chars(&branch.name, 40))
                    } else {
                        crate::text::truncate_chars(&branch.name, 40)
                    },
                )
            })
            .collect();
        let selected_known = options
            .iter()
            .any(|option| option.value == self.branch_selected);
        let selected = if selected_known {
            self.branch_selected.clone()
        } else {
            self.branch_current.clone()
        };
        let can_delete =
            !selected.is_empty() && selected != self.branch_current && options.len() > 1;
        let can_switch = !selected.is_empty() && selected != self.branch_current;
        let can_create = !self.branch_name.trim().is_empty();

        let current = if self.branch_current.trim().is_empty() {
            "未读取到分支".to_string()
        } else {
            format!(
                "当前分支：{}",
                crate::text::truncate_chars(&self.branch_current, 48)
            )
        };

        vstack_gap(
            Spacing::Xs,
            vec![
                hstack_wrap(vec![
                    text("分支"),
                    badge(current, ColorToken::Primary),
                    ViewNode::Spacer,
                    muted_text(format!("本地 {} 个", self.branches.len())),
                ]),
                hstack_wrap(vec![
                    select_compact(REPO_BRANCH_SELECT, Some("分支"), options, &selected),
                    ViewNode::Input {
                        id: REPO_BRANCH_INPUT.to_string(),
                        value: self.branch_name.clone(),
                        label: None,
                        placeholder: Some("新分支名".to_string()),
                        secret: false,
                    },
                    ViewNode::Button {
                        id: REPO_BRANCH_CREATE.to_string(),
                        label: String::new(),
                        style: ButtonStyle::Ghost,
                        disabled: !can_create,
                        icon: Some("git-branch".to_string()),
                        tooltip: Some(if can_create {
                            "基于当前分支新建".to_string()
                        } else {
                            "先输入分支名".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                    ViewNode::Button {
                        id: REPO_BRANCH_CHECKOUT.to_string(),
                        label: String::new(),
                        style: ButtonStyle::Ghost,
                        disabled: !can_switch,
                        icon: Some("arrow-left-right".to_string()),
                        tooltip: Some(if can_switch {
                            "切到下拉里选中的分支".to_string()
                        } else {
                            "已经在这个分支上".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                    ViewNode::Button {
                        id: REPO_BRANCH_DELETE.to_string(),
                        label: String::new(),
                        style: ButtonStyle::Ghost,
                        disabled: !can_delete,
                        icon: Some("trash".to_string()),
                        tooltip: Some(if can_delete {
                            "删除下拉里选中的本地分支".to_string()
                        } else {
                            "不能删除当前分支".to_string()
                        }),
                        loading: false,
                        size: ControlSize::Sm,
                    },
                ]),
            ],
        )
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
                    small_button(&indexed(REPO_DELETE_PREFIX, index), "删除", Some("trash")),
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

        // 与右抽屉共用同一份筛选状态：两处看到的是同一批数据，不该一处筛过、
        // 另一处照旧。
        let issues = self.visible_issues();
        let pulls = self.visible_pulls();
        children.push(divider());
        children.push(hstack_wrap(vec![
            self.repo_label_select(REPO_PAGE_LABEL_FILTER),
            muted_text(format!("议题 {} 条", issues.len())),
        ]));
        if issues.is_empty() {
            children.push(muted_text("暂无议题"));
        } else {
            children.push(repo_issue_table(&issues));
        }
        children.push(self.repo_pagination("issues"));
        children.push(text("拉取请求"));
        if pulls.is_empty() {
            children.push(muted_text("暂无拉取请求"));
        } else {
            children.push(repo_pull_rows(&pulls, REPO_PULL_FILES_PREFIX));
        }
        children.push(self.repo_pagination("pulls"));

        vstack_gap(Spacing::Sm, children)
    }

    /// 议题标签筛选下拉：第一项「全部」，其余是已加载议题里出现过的标签。
    pub(crate) fn repo_label_select(&self, id: &str) -> ViewNode {
        let mut options = vec![option(DEFAULT_REPO_FILTER, "全部标签")];
        // 宿主最多 64 项：给「全部」留一格。
        options.extend(
            self.repo_issue_labels()
                .iter()
                .take(63)
                .map(|label| option(label, crate::text::truncate_chars(label, 24))),
        );
        // 选中的标签可能已经被新数据刷掉：渲染时回落到「全部」，与状态机
        // 里的 reconcile 双保险。
        let selected = if options
            .iter()
            .any(|option| option.value == self.repo_label_filter)
        {
            self.repo_label_filter.clone()
        } else {
            DEFAULT_REPO_FILTER.to_string()
        };
        select(id, None, options, &selected)
    }

    /// 列表分页：`has_more` 只能推出「下一页存在」，所以页数按 `page + 1`
    /// 展示；加载中换成一行说明（宿主 `Pagination` 没有禁用态，渲染出来就
    /// 一定能点，必须整块换掉）。
    pub(crate) fn repo_pagination(&self, kind: &str) -> ViewNode {
        let id = match kind {
            "issues" => REPO_ISSUES_PAGE,
            _ => REPO_PULLS_PAGE,
        };
        let state = self.repo_pages.get(kind).cloned().unwrap_or_default();
        let page = state.page.max(1);
        if self.repo_page_loading.contains(kind) {
            return muted_text(format!("正在加载第 {page} 页…"));
        }
        let page_count = if state.has_more {
            page.saturating_add(1)
        } else {
            page
        };
        ViewNode::Pagination {
            id: id.to_string(),
            page,
            page_count: page_count.max(1),
        }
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

/// PR 行：编号 / 标题 / 状态 / 分支 / 「文件」按钮。
///
/// 用行列表而不是 `Table`，因为宿主的表格没有行内操作位 —— 而「看这个 PR 改了
/// 哪些文件」正是列表里最常用的动作。
pub(crate) fn repo_pull_rows(pulls: &[PullVm], prefix: &str) -> ViewNode {
    if pulls.is_empty() {
        return muted_text("暂无拉取请求");
    }
    let mut rows: Vec<ViewNode> = Vec::with_capacity(pulls.len().min(MAX_TABLE_ROWS) + 1);
    rows.push(muted_text("编号 · 标题 · 状态 · 分支"));
    for pull in pulls.iter().take(MAX_TABLE_ROWS) {
        rows.push(hstack_wrap(vec![
            ViewNode::Text {
                id: None,
                content: format!("#{}", pull.number),
                style: agents_protocol::TextStyle {
                    size: agents_protocol::TextSize::Sm,
                    weight: agents_protocol::TextWeight::Medium,
                    ..agents_protocol::TextStyle::default()
                },
            },
            ViewNode::Text {
                id: None,
                content: crate::text::truncate_chars(&pull.title, 80),
                style: agents_protocol::TextStyle::default(),
            },
            badge(status_label(&pull.state), repo_status_tone(&pull.state)),
            muted_text(crate::text::truncate_chars(&pull.branch, 32)),
            ViewNode::Spacer,
            ViewNode::Button {
                id: format!("{prefix}{}", pull.number),
                label: "文件".to_string(),
                style: ButtonStyle::Ghost,
                disabled: false,
                icon: Some("file-diff".to_string()),
                tooltip: Some("查看这个拉取请求的文件变更".to_string()),
                loading: false,
                size: ControlSize::Sm,
            },
        ]));
    }
    if pulls.len() > MAX_TABLE_ROWS {
        rows.push(muted_text(format!(
            "另有 {} 个拉取请求未展示",
            pulls.len() - MAX_TABLE_ROWS
        )));
    }
    vstack_gap(Spacing::Xs, rows)
}

fn repo_status_tone(status: &str) -> ColorToken {
    match status.trim().to_ascii_lowercase().as_str() {
        "ok" | "success" => ColorToken::Success,
        "failure" | "failed" | "error" => ColorToken::Danger,
        "pending" | "unknown" | "" => ColorToken::Warning,
        _ => ColorToken::Muted,
    }
}
