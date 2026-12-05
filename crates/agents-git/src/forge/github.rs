//! GitHub REST v3 客户端。
//!
//! 几个必须知道的平台细节（都影响实现，不是注释里的废话）：
//!
//! - `GET /repos/{o}/{r}/issues` **会返回 Pull Request**，用 `pull_request` 字段区分，
//!   必须过滤掉，否则面板里会出现一堆重复项；
//! - 列 PR 的响应里**没有** CI 信息，`checks_summary` 只能留空；要看 Checks 得先取
//!   `head.sha`，再打 `/commits/{sha}/check-runs`（`checks()` 内部就是这两步）；
//! - 关键词搜索走的是另一个端点 `/search/issues`（`?q=repo:o/r is:issue …`），
//!   返回结构是 `{total_count, items}` 而不是裸数组；
//! - 认证头是 `Authorization: Bearer <PAT>`，同时要求 `Accept` 与版本头，否则
//!   企业实例可能回落到老行为。

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::GitResult;
use crate::forge::http::{send_json, HttpMethod, HttpRequest, HttpTransport, UreqTransport};
use crate::forge::json::{
    array, array_at, flag, labels, nested_text, number, object, required_number, required_text,
    text,
};
use crate::forge::{
    truncate_patch, validate_draft, validate_page, validate_pagination, CheckRun, CheckState,
    CheckSummary, FileChange, ForgeClient, ForgeConfig, ForgeKind, Issue, IssueDraft, IssueFilter,
    ItemState, MergeMethod, MergeResult, PullRequest, StateFilter, FILE_PAGE_SIZE,
    MAX_PULL_REQUEST_FILES,
};

/// `User-Agent`：GitHub 对无 UA 的请求直接 403。
const USER_AGENT: &str = concat!("melody-agents/", env!("CARGO_PKG_VERSION"));

/// GitHub 客户端。
pub struct GitHubClient {
    config: ForgeConfig,
    transport: Arc<dyn HttpTransport>,
}

impl std::fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GitHubClient {
    /// 官方 API 根地址。
    pub const DEFAULT_BASE_URL: &'static str = "https://api.github.com";

    /// 用配置构造（`config.base_url` 必须已经是 API 根）。
    pub fn new(config: ForgeConfig) -> Self {
        Self {
            config: normalize_config(config),
            transport: Arc::new(UreqTransport::new()),
        }
    }

    /// 换一个传输层（单测/企业代理）。
    pub fn with_transport(config: ForgeConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            config: normalize_config(config),
            transport,
        }
    }

    /// 用默认地址给一个仓库建客户端。
    pub fn for_repo(owner: &str, repo: &str, token: &str) -> GitResult<Self> {
        let config = ForgeConfig::new(Self::DEFAULT_BASE_URL, owner, repo, token)?;
        Ok(Self::new(config))
    }

    /// 当前配置。
    pub fn config(&self) -> &ForgeConfig {
        &self.config
    }

    fn repo_root(&self) -> String {
        format!("/repos/{}", self.config.repo_path())
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
            ("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
        ];
        if self.config.has_token() {
            headers.push((
                "Authorization".to_string(),
                format!("Bearer {}", self.config.token),
            ));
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

impl ForgeClient for GitHubClient {
    fn kind(&self) -> ForgeKind {
        ForgeKind::GitHub
    }

    fn list_issues(&self, filter: &IssueFilter) -> GitResult<Vec<Issue>> {
        validate_page(filter)?;
        let search = filter
            .search
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let page = filter.page;
        let per_page = filter.per_page;

        let value = if let Some(keyword) = search {
            // 搜索端点：状态与标签都要写进 `q`，另外必须限定 repo 与 is:issue。
            let mut qualifiers = vec![
                format!("repo:{}", self.config.repo_path()),
                "is:issue".to_string(),
            ];
            match filter.state {
                StateFilter::Open => qualifiers.push("state:open".to_string()),
                StateFilter::Closed => qualifiers.push("state:closed".to_string()),
                StateFilter::All => {}
            }
            for label in &filter.labels {
                qualifiers.push(format!("label:\"{label}\""));
            }
            qualifiers.push(keyword.to_string());
            let query = crate::forge::http::query(&[
                ("q", qualifiers.join(" ")),
                ("per_page", per_page.to_string()),
                ("page", page.to_string()),
            ]);
            self.get(&format!("/search/issues?{query}"))?
        } else {
            let mut pairs = vec![
                ("state", github_state(filter.state).to_string()),
                ("per_page", per_page.to_string()),
                ("page", page.to_string()),
            ];
            if !filter.labels.is_empty() {
                pairs.push(("labels", filter.labels.join(",")));
            }
            let query = crate::forge::http::query(&pairs);
            self.get(&format!("{}/issues?{query}", self.repo_root()))?
        };

        let items = match value.get("items") {
            Some(items) => array(items, "search/issues")?.clone(),
            None => array(&value, "issues")?.clone(),
        };
        let mut issues = Vec::new();
        for item in &items {
            // 列表端点会把 PR 混进来，这里必须剔掉。
            if item.get("pull_request").is_some() {
                continue;
            }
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
            ("state", github_state(state).to_string()),
            ("per_page", per_page.to_string()),
            ("page", page.to_string()),
        ]);
        let value = self.get(&format!("{}/pulls?{query}", self.repo_root()))?;
        let items = array(&value, "pulls")?;
        let mut pulls = Vec::new();
        for item in items {
            pulls.push(parse_pull_request(item, &self.config)?);
        }
        Ok(pulls)
    }

    fn pull_request_files(&self, number: u64) -> GitResult<Vec<FileChange>> {
        let mut files = Vec::new();
        let mut page = 1u32;
        loop {
            let query = crate::forge::http::query(&[
                ("per_page", FILE_PAGE_SIZE.to_string()),
                ("page", page.to_string()),
            ]);
            let value = self.get(&format!(
                "{}/pulls/{number}/files?{query}",
                self.repo_root()
            ))?;
            let items = array(&value, "files")?;
            let received = items.len();
            for item in items {
                if files.len() >= MAX_PULL_REQUEST_FILES {
                    break;
                }
                files.push(parse_file_change(item)?);
            }
            // 不足一页说明已经到底；到 300 条上限后也不再翻页（GitHub 最多只给到这里）。
            if received < FILE_PAGE_SIZE as usize || files.len() >= MAX_PULL_REQUEST_FILES {
                break;
            }
            page += 1;
        }
        Ok(files)
    }

    fn checks(&self, pr_number: u64) -> GitResult<Vec<CheckRun>> {
        let pull = self.get(&format!("{}/pulls/{pr_number}", self.repo_root()))?;
        let sha = nested_text(&pull, &["head", "sha"]);
        if sha.is_empty() {
            return Ok(Vec::new());
        }
        let query = crate::forge::http::query(&[("per_page", "100".to_string())]);
        let value = self.get(&format!(
            "{}/commits/{sha}/check-runs?{query}",
            self.repo_root()
        ))?;
        Ok(array_at(&value, "check_runs")
            .iter()
            .map(parse_check_run)
            .collect())
    }

    fn merge_pull_request(&self, pr_number: u64, method: MergeMethod) -> GitResult<MergeResult> {
        let url = self
            .config
            .url(&format!("{}/pulls/{pr_number}/merge", self.repo_root()));
        let body = json!({ "merge_method": method.as_str() }).to_string();
        let mut request = self.request(HttpMethod::Put, url);
        request.body = Some(body);
        let value = send_json(self.transport.as_ref(), &request)?;
        Ok(MergeResult {
            merged: flag(&value, "merged"),
            sha: {
                let sha = text(&value, "sha");
                (!sha.is_empty()).then_some(sha)
            },
            message: text(&value, "message"),
            method,
        })
    }

    fn create_issue(&self, draft: &IssueDraft) -> GitResult<Issue> {
        validate_draft(draft)?;
        let url = self.config.url(&format!("{}/issues", self.repo_root()));
        let body = json!({
            "title": draft.title.trim(),
            "body": draft.body,
            "labels": draft.labels,
        })
        .to_string();
        let mut request = self.request(HttpMethod::Post, url);
        request.body = Some(body);
        let value = send_json(self.transport.as_ref(), &request)?;
        parse_issue(&value, &self.config)
    }
}

fn normalize_config(mut config: ForgeConfig) -> ForgeConfig {
    // 直接把网页地址当 API 根是最常见的配置错误，这里顺手纠正一次。
    if config.base_url == "https://github.com" || config.base_url == "http://github.com" {
        config.base_url = GitHubClient::DEFAULT_BASE_URL.to_string();
    }
    config
}

fn github_state(state: StateFilter) -> &'static str {
    match state {
        StateFilter::Open => "open",
        StateFilter::Closed => "closed",
        StateFilter::All => "all",
    }
}

fn parse_issue(value: &Value, config: &ForgeConfig) -> GitResult<Issue> {
    let context = "GitHub issue";
    object(value, context)?;
    let issue_number = required_number(value, "number", context)?;
    let id = number(value, "id")
        .map(|id| id.to_string())
        .unwrap_or_else(|| issue_number.to_string());
    Ok(Issue {
        id,
        number: issue_number,
        title: required_text(value, "title", context)?,
        body: text(value, "body"),
        state: ItemState::parse(&text(value, "state")),
        author: nested_text(value, &["user", "login"]),
        labels: labels(value),
        url: text(value, "html_url"),
        updated_at: text(value, "updated_at"),
        repo: config.repo_path(),
        forge: ForgeKind::GitHub,
    })
}

fn parse_pull_request(value: &Value, config: &ForgeConfig) -> GitResult<PullRequest> {
    let context = "GitHub pull request";
    Ok(PullRequest {
        number: required_number(value, "number", context)?,
        title: required_text(value, "title", context)?,
        state: ItemState::parse(&text(value, "state")),
        draft: flag(value, "draft"),
        head: nested_text(value, &["head", "ref"]),
        base: nested_text(value, &["base", "ref"]),
        url: text(value, "html_url"),
        // 列表接口不返回检查信息：留空汇总，UI 展开时再调 `checks()`。
        checks_summary: CheckSummary::default(),
        head_sha: nested_text(value, &["head", "sha"]),
        repo: config.repo_path(),
    })
}

fn parse_file_change(value: &Value) -> GitResult<FileChange> {
    let context = "GitHub pull request file";
    object(value, context)?;
    // 只有重命名/复制时才有 `previous_filename`；其余情况缺失或为空都按「没有旧路径」。
    let previous = text(value, "previous_filename");
    let patch = text(value, "patch");
    Ok(FileChange {
        path: required_text(value, "filename", context)?,
        old_path: (!previous.is_empty()).then_some(previous),
        status: text(value, "status"),
        additions: number(value, "additions").unwrap_or(0),
        deletions: number(value, "deletions").unwrap_or(0),
        patch: (!patch.is_empty()).then(|| truncate_patch(patch)),
    })
}

fn parse_check_run(value: &Value) -> CheckRun {
    let status = text(value, "status");
    let conclusion = text(value, "conclusion");
    let state = match status.as_str() {
        "completed" => match conclusion.as_str() {
            "success" => CheckState::Passed,
            "failure" | "timed_out" | "action_required" => CheckState::Failed,
            "neutral" | "skipped" | "cancelled" | "stale" => CheckState::Neutral,
            _ => CheckState::Neutral,
        },
        _ => CheckState::Pending,
    };
    CheckRun {
        name: text(value, "name"),
        state,
        status,
        conclusion: (!conclusion.is_empty()).then_some(conclusion),
        started_at: {
            let started = text(value, "started_at");
            (!started.is_empty()).then_some(started)
        },
        completed_at: {
            let completed = text(value, "completed_at");
            (!completed.is_empty()).then_some(completed)
        },
        url: text(value, "html_url"),
    }
}
