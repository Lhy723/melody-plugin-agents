//! GitLab REST v4 客户端。
//!
//! 与 GitHub 的三处硬差异：
//!
//! - **项目用路径寻址**：`/projects/{urlencoded path}`，`group/sub/project` 要整段
//!   百分号编码成 `group%2Fsub%2Fproject`（斜杠也是字段的一部分，不能当路径分隔符）；
//! - **认证头是 `PRIVATE-TOKEN`**，不是 `Authorization: Bearer`；
//! - **CI 是 Pipeline/Job 模型**：MR 上只有 `head_pipeline.status` 这种粗粒度状态，
//!   要看具体检查得先拿 `head_pipeline.id` 再列 jobs。
//!
//! 另：GitLab 没有「变基合并」这个合并方式（rebase 是独立端点），因此
//! [`MergeMethod::Rebase`] 在这里返回 [`crate::GitError::Unsupported`] 而不是偷偷降级 ——
//! 用户点的是「变基」，做成普通合并属于欺骗。

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::{GitError, GitResult};
use crate::forge::http::{send_json, HttpMethod, HttpRequest, HttpTransport, UreqTransport};
use crate::forge::json::{
    array, flag, labels, nested_flag, nested_text, number, object, required_number, required_text,
    text,
};
use crate::forge::{
    truncate_patch, validate_draft, validate_page, validate_pagination, CheckRun, CheckState,
    CheckSummary, FileChange, ForgeClient, ForgeConfig, ForgeKind, Issue, IssueDraft, IssueFilter,
    ItemState, MergeMethod, MergeResult, PullRequest, StateFilter,
};

const USER_AGENT: &str = concat!("melody-agents/", env!("CARGO_PKG_VERSION"));

/// GitLab 客户端。
pub struct GitLabClient {
    config: ForgeConfig,
    transport: Arc<dyn HttpTransport>,
}

impl std::fmt::Debug for GitLabClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLabClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GitLabClient {
    /// gitlab.com 的 API 根。
    pub const DEFAULT_BASE_URL: &'static str = "https://gitlab.com/api/v4";

    /// 用配置构造（`base_url` 可以是实例地址，缺 `/api/v4` 时自动补）。
    pub fn new(config: ForgeConfig) -> Self {
        Self {
            config: normalize_config(config),
            transport: Arc::new(UreqTransport::new()),
        }
    }

    /// 换一个传输层。
    pub fn with_transport(config: ForgeConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            config: normalize_config(config),
            transport,
        }
    }

    /// 用默认地址给一个项目建客户端。
    pub fn for_repo(owner: &str, repo: &str, token: &str) -> GitResult<Self> {
        let config = ForgeConfig::new(Self::DEFAULT_BASE_URL, owner, repo, token)?;
        Ok(Self::new(config))
    }

    /// 当前配置。
    pub fn config(&self) -> &ForgeConfig {
        &self.config
    }

    fn project(&self) -> String {
        urlencoding::encode(&self.config.repo_path()).into_owned()
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
        ];
        if self.config.has_token() {
            headers.push(("PRIVATE-TOKEN".to_string(), self.config.token.clone()));
        }
        headers
    }

    fn request(&self, method: HttpMethod, url: String) -> HttpRequest {
        let mut request = HttpRequest {
            method,
            url,
            headers: self.headers(),
            body: None,
        };
        if method != HttpMethod::Get {
            request
                .headers
                .push(("Content-Type".to_string(), "application/json".to_string()));
        }
        request
    }

    fn get(&self, path: &str) -> GitResult<Value> {
        send_json(
            self.transport.as_ref(),
            &self.request(HttpMethod::Get, self.config.url(path)),
        )
    }
}

impl ForgeClient for GitLabClient {
    fn kind(&self) -> ForgeKind {
        ForgeKind::GitLab
    }

    fn list_issues(&self, filter: &IssueFilter) -> GitResult<Vec<Issue>> {
        validate_page(filter)?;
        let mut pairs = vec![
            ("state", gitlab_issue_state(filter.state).to_string()),
            ("page", filter.page.to_string()),
            ("per_page", filter.per_page.to_string()),
            ("order_by", "updated_at".to_string()),
        ];
        if !filter.labels.is_empty() {
            pairs.push(("labels", filter.labels.join(",")));
        }
        if let Some(search) = filter
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pairs.push(("search", search.to_string()));
        }
        let query = crate::forge::http::query(&pairs);
        let value = self.get(&format!("/projects/{}/issues?{query}", self.project()))?;
        let items = array(&value, "issues")?;
        let mut issues = Vec::new();
        for item in items {
            issues.push(parse_issue(item, &self.config)?);
        }
        Ok(issues)
    }

    fn list_pull_requests_page(
        &self,
        state: StateFilter,
        page: u32,
        per_page: u32,
    ) -> GitResult<Vec<PullRequest>> {
        validate_pagination(page, per_page)?;
        let query = crate::forge::http::query(&[
            ("state", gitlab_merge_state(state).to_string()),
            ("page", page.to_string()),
            ("per_page", per_page.to_string()),
            ("order_by", "updated_at".to_string()),
        ]);
        let value = self.get(&format!(
            "/projects/{}/merge_requests?{query}",
            self.project()
        ))?;
        let items = array(&value, "merge_requests")?;
        let mut pulls = Vec::new();
        for item in items {
            pulls.push(parse_merge_request(item, &self.config)?);
        }
        Ok(pulls)
    }

    fn pull_request_files(&self, number: u64) -> GitResult<Vec<FileChange>> {
        // GitLab 的 `/changes` 一次返回全部改动，没有分页参数；大 MR 可能带 `overflow`
        // 标记，此时平台本身也只给部分 diff，原样返回，不假装完整。
        let value = self.get(&format!(
            "/projects/{}/merge_requests/{number}/changes",
            self.project()
        ))?;
        // 响应是 `{changes: [...]}` 的包装对象，不是裸数组；缺字段算解析失败，
        // 不能静默变成空列表（那会被 UI 误解成「没改文件」）。
        let changes = value.get("changes").ok_or_else(|| GitError::Decode {
            context: "GitLab merge request changes".to_string(),
            detail: "缺少字段 `changes`".to_string(),
        })?;
        array(changes, "GitLab merge request changes")?
            .iter()
            .map(parse_file_change)
            .collect()
    }

    fn checks(&self, pr_number: u64) -> GitResult<Vec<CheckRun>> {
        let merge = self.get(&format!(
            "/projects/{}/merge_requests/{pr_number}",
            self.project()
        ))?;
        let Some(pipeline_id) = merge
            .get("head_pipeline")
            .filter(|pipeline| pipeline.is_object())
            .and_then(|pipeline| number(pipeline, "id"))
        else {
            return Ok(Vec::new());
        };
        let query = crate::forge::http::query(&[("per_page", "100".to_string())]);
        let value = self.get(&format!(
            "/projects/{}/pipelines/{pipeline_id}/jobs?{query}",
            self.project()
        ))?;
        Ok(array(&value, "jobs")?.iter().map(parse_job).collect())
    }

    fn merge_pull_request(&self, pr_number: u64, method: MergeMethod) -> GitResult<MergeResult> {
        if method == MergeMethod::Rebase {
            return Err(GitError::Unsupported {
                feature: "GitLab 没有「变基合并」这种合并方式，请改用普通合并或压缩合并"
                    .to_string(),
            });
        }
        let url = self.config.url(&format!(
            "/projects/{}/merge_requests/{pr_number}/merge",
            self.project()
        ));
        let body = json!({
            "squash": method == MergeMethod::Squash,
            "should_remove_source_branch": false,
        })
        .to_string();
        let mut request = self.request(HttpMethod::Put, url);
        request.body = Some(body);
        let value = send_json(self.transport.as_ref(), &request)?;
        let state = ItemState::parse(&text(&value, "state"));
        let sha = text(&value, "merge_commit_sha");
        Ok(MergeResult {
            merged: state == ItemState::Closed,
            sha: (!sha.is_empty()).then_some(sha),
            message: text(&value, "message"),
            method,
        })
    }

    fn create_issue(&self, draft: &IssueDraft) -> GitResult<Issue> {
        validate_draft(draft)?;
        let url = self
            .config
            .url(&format!("/projects/{}/issues", self.project()));
        let body = json!({
            "title": draft.title.trim(),
            "description": draft.body,
            // GitLab 的 labels 是逗号分隔字符串，不是数组。
            "labels": draft.labels.join(","),
        })
        .to_string();
        let mut request = self.request(HttpMethod::Post, url);
        request.body = Some(body);
        let value = send_json(self.transport.as_ref(), &request)?;
        parse_issue(&value, &self.config)
    }
}

fn normalize_config(mut config: ForgeConfig) -> ForgeConfig {
    if !config.base_url.ends_with("/api/v4") {
        config.base_url = format!("{}/api/v4", config.base_url.trim_end_matches('/'));
    }
    config
}

fn gitlab_issue_state(state: StateFilter) -> &'static str {
    match state {
        StateFilter::Open => "opened",
        StateFilter::Closed => "closed",
        StateFilter::All => "all",
    }
}

fn gitlab_merge_state(state: StateFilter) -> &'static str {
    // GitLab 的 `closed` 不含已合并；面板里的「已关闭」应当也把已合并的 PR 收进去，
    // 所以这里用 `all` + 前端过滤，而不是漏掉一半数据。
    match state {
        StateFilter::Open => "opened",
        StateFilter::Closed => "closed",
        StateFilter::All => "all",
    }
}

fn parse_issue(value: &Value, config: &ForgeConfig) -> GitResult<Issue> {
    let context = "GitLab issue";
    let issue_number = required_number(value, "iid", context)?;
    let id = number(value, "id")
        .map(|id| id.to_string())
        .unwrap_or_else(|| issue_number.to_string());
    Ok(Issue {
        id,
        number: issue_number,
        title: required_text(value, "title", context)?,
        body: text(value, "description"),
        state: ItemState::parse(&text(value, "state")),
        author: nested_text(value, &["author", "username"]),
        labels: labels(value),
        url: text(value, "web_url"),
        updated_at: text(value, "updated_at"),
        repo: config.repo_path(),
        forge: ForgeKind::GitLab,
    })
}

fn parse_merge_request(value: &Value, config: &ForgeConfig) -> GitResult<PullRequest> {
    let context = "GitLab merge request";
    let state = ItemState::parse(&text(value, "state"));
    // 字段几经改名：老版本是 `work_in_progress`，现在 `title` 也可能带 `Draft:` 前缀。
    let draft =
        flag(value, "draft") || flag(value, "work_in_progress") || nested_flag(value, &["draft"]);
    let pipeline_status = nested_text(value, &["head_pipeline", "status"]);
    Ok(PullRequest {
        number: required_number(value, "iid", context)?,
        title: required_text(value, "title", context)?,
        state,
        draft,
        head: text(value, "source_branch"),
        base: text(value, "target_branch"),
        url: text(value, "web_url"),
        checks_summary: summary_from_pipeline(&pipeline_status),
        head_sha: text(value, "sha"),
        repo: config.repo_path(),
    })
}

fn parse_file_change(value: &Value) -> GitResult<FileChange> {
    let context = "GitLab merge request change";
    object(value, context)?;
    let new_path = text(value, "new_path");
    let old_path = text(value, "old_path");
    let renamed = flag(value, "renamed_file");
    // GitLab 不给 `status`，只给三个布尔；优先级与平台语义一致：新增/删除优先，
    // 其次才是重命名（一个文件不会同时是新增和重命名）。
    let status = if flag(value, "new_file") {
        "added"
    } else if flag(value, "deleted_file") {
        "removed"
    } else if renamed {
        "renamed"
    } else {
        "modified"
    };
    let path = if new_path.is_empty() {
        old_path.clone()
    } else {
        new_path
    };
    let diff = text(value, "diff");
    // 未重命名时 GitLab 的 `old_path` 与 `new_path` 相同，不该上报成「旧路径」。
    let old_path = (renamed && !old_path.is_empty() && old_path != path).then_some(old_path);
    Ok(FileChange {
        path,
        old_path,
        status: status.to_string(),
        additions: number(value, "additions").unwrap_or(0),
        deletions: number(value, "deletions").unwrap_or(0),
        patch: (!diff.is_empty()).then(|| truncate_patch(diff)),
    })
}

fn parse_job(value: &Value) -> CheckRun {
    let status = text(value, "status");
    let state = match status.as_str() {
        "success" => CheckState::Passed,
        "failed" => CheckState::Failed,
        "canceled" | "cancelled" | "skipped" | "manual" => CheckState::Neutral,
        "" => CheckState::Neutral,
        _ => CheckState::Pending,
    };
    CheckRun {
        name: text(value, "name"),
        state,
        status: status.clone(),
        conclusion: (!status.is_empty()).then(|| status.clone()),
        started_at: {
            let started = text(value, "started_at");
            (!started.is_empty()).then_some(started)
        },
        completed_at: {
            let finished = text(value, "finished_at");
            (!finished.is_empty()).then_some(finished)
        },
        url: text(value, "web_url"),
    }
}

fn summary_from_pipeline(status: &str) -> CheckSummary {
    match status {
        "" => CheckSummary::default(),
        "success" => CheckSummary {
            total: 1,
            passed: 1,
            failed: 0,
            pending: 0,
        },
        "failed" => CheckSummary {
            total: 1,
            passed: 0,
            failed: 1,
            pending: 0,
        },
        "running" | "pending" | "created" | "preparing" | "waiting_for_resource" | "scheduled" => {
            CheckSummary {
                total: 1,
                passed: 0,
                failed: 0,
                pending: 1,
            }
        }
        _ => CheckSummary {
            total: 1,
            passed: 0,
            failed: 0,
            pending: 0,
        },
    }
}
