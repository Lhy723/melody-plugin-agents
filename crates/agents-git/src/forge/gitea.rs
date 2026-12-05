//! Gitea / Forgejo 客户端（同一套 API v1）。
//!
//! Forgejo 是 Gitea 的社区分支，API 路径与字段完全兼容，差别只在默认实例
//! （`codeberg.org`）与品牌。所以这里只用一个实现，由 [`ForgeKind`] 字段区分上报的平台，
//! 避免维护两份必然会漂移的代码。
//!
//! 两个平台特有的坑：
//!
//! - **列表端点会混入 PR**（带 `pull_request` 字段），必须过滤；
//! - **建 Issue 时 `labels` 只认标签 id（数字）**，不认名字。所以带标签创建要先把名字
//!   解析成 id；解析不到的标签直接忽略（本 crate 不负责在远端新建标签）。

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::GitResult;
use crate::forge::http::{
    query, send_json, send_optional_json, HttpMethod, HttpRequest, HttpTransport, UreqTransport,
};
use crate::forge::json::{
    array, flag, labels, nested_text, number, object, required_number, required_text, text,
};
use crate::forge::{
    truncate_patch, validate_draft, validate_page, validate_pagination, CheckRun, CheckState,
    CheckSummary, FileChange, ForgeClient, ForgeConfig, ForgeKind, Issue, IssueDraft, IssueFilter,
    ItemState, MergeMethod, MergeResult, PullRequest, StateFilter, FILE_PAGE_SIZE,
    MAX_PULL_REQUEST_FILES,
};

const USER_AGENT: &str = concat!("melody-agents/", env!("CARGO_PKG_VERSION"));

/// Gitea / Forgejo 客户端。
pub struct GiteaClient {
    config: ForgeConfig,
    transport: Arc<dyn HttpTransport>,
    kind: ForgeKind,
}

impl std::fmt::Debug for GiteaClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GiteaClient")
            .field("config", &self.config)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl GiteaClient {
    /// gitea.com 的 API 根。
    pub const DEFAULT_BASE_URL: &'static str = "https://gitea.com/api/v1";
    /// Codeberg（Forgejo）的 API 根。
    pub const FORGEJO_BASE_URL: &'static str = "https://codeberg.org/api/v1";

    /// Gitea 客户端。
    pub fn new(config: ForgeConfig) -> Self {
        Self {
            config: normalize_config(config),
            transport: Arc::new(UreqTransport::new()),
            kind: ForgeKind::Gitea,
        }
    }

    /// Forgejo 客户端（标识为 Forgejo，API 行为一致）。
    pub fn forgejo(config: ForgeConfig) -> Self {
        Self {
            kind: ForgeKind::Forgejo,
            ..Self::new(config)
        }
    }

    /// 换一个传输层。
    pub fn with_transport(config: ForgeConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            config: normalize_config(config),
            transport,
            kind: ForgeKind::Gitea,
        }
    }

    /// 用默认地址给一个仓库建客户端。
    pub fn for_repo(owner: &str, repo: &str, token: &str) -> GitResult<Self> {
        let config = ForgeConfig::new(Self::DEFAULT_BASE_URL, owner, repo, token)?;
        Ok(Self::new(config))
    }

    /// 用 Codeberg 默认地址给一个仓库建客户端。
    pub fn for_forgejo(owner: &str, repo: &str, token: &str) -> GitResult<Self> {
        let config = ForgeConfig::new(Self::FORGEJO_BASE_URL, owner, repo, token)?;
        Ok(Self::forgejo(config))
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
            ("Accept".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
        ];
        if self.config.has_token() {
            headers.push((
                "Authorization".to_string(),
                format!("token {}", self.config.token),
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

    /// 把标签名解析成 id。Gitea 建 Issue 只接受 id。
    fn label_ids(&self, names: &[String]) -> GitResult<Vec<u64>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let query = query(&[("limit", "100".to_string())]);
        let value = self.get(&format!("{}/labels?{query}", self.repo_root()))?;
        let mut ids = Vec::new();
        for item in array(&value, "labels")? {
            let name = text(item, "name");
            if names.iter().any(|wanted| wanted == &name) {
                if let Some(id) = number(item, "id") {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }
}

impl ForgeClient for GiteaClient {
    fn kind(&self) -> ForgeKind {
        self.kind
    }

    fn list_issues(&self, filter: &IssueFilter) -> GitResult<Vec<Issue>> {
        validate_page(filter)?;
        let mut pairs = vec![
            ("state", gitea_state(filter.state).to_string()),
            ("page", filter.page.to_string()),
            ("limit", filter.per_page.to_string()),
        ];
        if !filter.labels.is_empty() {
            pairs.push(("labels", filter.labels.join(",")));
        }
        if let Some(search) = filter
            .search
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            pairs.push(("q", search.to_string()));
        }
        let query = query(&pairs);
        let value = self.get(&format!("{}/issues?{query}", self.repo_root()))?;
        let mut issues = Vec::new();
        for item in array(&value, "issues")? {
            if item.get("pull_request").is_some() {
                continue;
            }
            issues.push(parse_issue(item, &self.config, self.kind)?);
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
        let query = query(&[
            ("state", gitea_state(state).to_string()),
            ("page", page.to_string()),
            ("limit", per_page.to_string()),
        ]);
        let value = self.get(&format!("{}/pulls?{query}", self.repo_root()))?;
        let mut pulls = Vec::new();
        for item in array(&value, "pulls")? {
            pulls.push(parse_pull_request(item, &self.config)?);
        }
        Ok(pulls)
    }

    fn pull_request_files(&self, number: u64) -> GitResult<Vec<FileChange>> {
        let mut files = Vec::new();
        let mut page = 1u32;
        loop {
            let query = query(&[
                ("limit", FILE_PAGE_SIZE.to_string()),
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
        let query = query(&[("limit", "100".to_string())]);
        let value = self.get(&format!(
            "{}/commits/{sha}/statuses?{query}",
            self.repo_root()
        ))?;
        let items = array(&value, "commit statuses")?;
        Ok(items.iter().map(parse_status).collect())
    }

    fn merge_pull_request(&self, pr_number: u64, method: MergeMethod) -> GitResult<MergeResult> {
        let url = self
            .config
            .url(&format!("{}/pulls/{pr_number}/merge", self.repo_root()));
        let body = json!({ "Do": gitea_merge_method(method) }).to_string();
        let mut request = self.request(HttpMethod::Post, url);
        request.body = Some(body);
        // Gitea 成功时返回 200 + 空响应体，所以不能按「必须有 JSON」解析。
        let value = send_optional_json(self.transport.as_ref(), &request)?;
        Ok(MergeResult {
            merged: true,
            sha: value.as_ref().and_then(|value| {
                let sha = text(value, "merge_commit_sha");
                (!sha.is_empty()).then_some(sha)
            }),
            message: value
                .as_ref()
                .map(|value| text(value, "message"))
                .unwrap_or_else(|| "已合并".to_string()),
            method,
        })
    }

    fn create_issue(&self, draft: &IssueDraft) -> GitResult<Issue> {
        validate_draft(draft)?;
        let label_ids = self.label_ids(&draft.labels)?;
        let url = self.config.url(&format!("{}/issues", self.repo_root()));
        let body = json!({
            "title": draft.title.trim(),
            "body": draft.body,
            "labels": label_ids,
        })
        .to_string();
        let mut request = self.request(HttpMethod::Post, url);
        request.body = Some(body);
        let value = send_json(self.transport.as_ref(), &request)?;
        parse_issue(&value, &self.config, self.kind)
    }
}

fn normalize_config(mut config: ForgeConfig) -> ForgeConfig {
    if !config.base_url.ends_with("/api/v1") {
        config.base_url = format!("{}/api/v1", config.base_url.trim_end_matches('/'));
    }
    config
}

fn gitea_state(state: StateFilter) -> &'static str {
    match state {
        StateFilter::Open => "open",
        StateFilter::Closed => "closed",
        StateFilter::All => "all",
    }
}

fn gitea_merge_method(method: MergeMethod) -> &'static str {
    match method {
        MergeMethod::Merge => "merge",
        MergeMethod::Squash => "squash",
        MergeMethod::Rebase => "rebase",
    }
}

fn parse_issue(value: &Value, config: &ForgeConfig, kind: ForgeKind) -> GitResult<Issue> {
    let context = "Gitea issue";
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
        forge: kind,
    })
}

fn parse_pull_request(value: &Value, config: &ForgeConfig) -> GitResult<PullRequest> {
    let context = "Gitea pull request";
    Ok(PullRequest {
        number: required_number(value, "number", context)?,
        title: required_text(value, "title", context)?,
        state: ItemState::parse(&text(value, "state")),
        draft: flag(value, "draft"),
        head: nested_text(value, &["head", "ref"]),
        base: nested_text(value, &["base", "ref"]),
        url: text(value, "html_url"),
        // PR 列表不带检查汇总，展开时再调 `checks()`。
        checks_summary: CheckSummary::default(),
        head_sha: nested_text(value, &["head", "sha"]),
        repo: config.repo_path(),
    })
}

fn parse_file_change(value: &Value) -> GitResult<FileChange> {
    let context = "Gitea pull request file";
    object(value, context)?;
    let previous = text(value, "previous_filename");
    let patch = text(value, "patch");
    let status = text(value, "status");
    Ok(FileChange {
        path: required_text(value, "filename", context)?,
        old_path: (!previous.is_empty()).then_some(previous),
        // 老版本 Gitea 的 ChangedFile 没有 `status`，落到最常见的 modified。
        status: if status.is_empty() {
            "modified".to_string()
        } else {
            status
        },
        additions: number(value, "additions").unwrap_or(0),
        deletions: number(value, "deletions").unwrap_or(0),
        patch: (!patch.is_empty()).then(|| truncate_patch(patch)),
    })
}

fn parse_status(value: &Value) -> CheckRun {
    let status = text(value, "status");
    let state = match status.as_str() {
        "success" => CheckState::Passed,
        "error" | "failure" => CheckState::Failed,
        "pending" => CheckState::Pending,
        _ => CheckState::Neutral,
    };
    CheckRun {
        name: text(value, "context"),
        state,
        status: status.clone(),
        conclusion: (!status.is_empty()).then(|| status.clone()),
        started_at: {
            let created = text(value, "created_at");
            (!created.is_empty()).then_some(created)
        },
        completed_at: {
            let updated = text(value, "updated_at");
            (!updated.is_empty()).then_some(updated)
        },
        url: text(value, "target_url"),
    }
}
