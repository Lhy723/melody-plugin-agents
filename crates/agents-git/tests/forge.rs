//! 四家 Forge 客户端：请求头 / URL 编码 / 解析 / 错误映射。
//!
//! 全部打本地假 HTTP 服务，**不打真实网络**。

mod common;

use agents_git::{
    to_todo, CheckState, ForgeClient, ForgeConfig, ForgeKind, GitHubClient, GitLabClient,
    GiteaClient, Issue, IssueDraft, IssueFilter, ItemState, MergeMethod, StateFilter,
};
use common::{FakeResponse, FakeServer, TestResult};
use serde_json::Value;

fn json_body(text: &str) -> TestResult<Value> {
    Ok(serde_json::from_str(text)?)
}

// ── GitHub ──────────────────────────────────────────────────────────────────

const GITHUB_ISSUES: &str = r#"[
  {
    "id": 1001,
    "number": 7,
    "title": "Windows 下路径解析失败",
    "body": "复现步骤见附件。",
    "state": "open",
    "user": {"login": "lhy"},
    "labels": [{"name": "bug"}, {"name": "windows"}],
    "html_url": "https://github.com/Lhy723/demo/issues/7",
    "updated_at": "2026-12-04T12:00:00Z"
  },
  {
    "id": 1002,
    "number": 8,
    "title": "这是一个 PR，不该出现在 Issue 列表里",
    "state": "open",
    "labels": [],
    "html_url": "https://github.com/Lhy723/demo/pull/8",
    "pull_request": {"url": "https://api.github.com/repos/Lhy723/demo/pulls/8"}
  }
]"#;

#[test]
fn github_lists_issues_and_filters_out_pull_requests() -> TestResult {
    let server = FakeServer::start(vec![FakeResponse::json(GITHUB_ISSUES)])?;
    let client = GitHubClient::new(ForgeConfig::new(
        &server.base_url,
        "Lhy723",
        "demo",
        "tok-123",
    )?);

    let filter = IssueFilter {
        labels: vec!["bug".to_string()],
        per_page: 50,
        ..IssueFilter::default()
    };
    let issues = client.list_issues(&filter)?;
    assert_eq!(issues.len(), 1, "PR 必须被过滤掉");
    let issue = issues.first().ok_or("缺少 issue")?;
    assert_eq!(issue.number, 7);
    assert_eq!(issue.title, "Windows 下路径解析失败");
    assert_eq!(issue.author, "lhy");
    assert_eq!(issue.labels, vec!["bug".to_string(), "windows".to_string()]);
    assert_eq!(issue.state, ItemState::Open);
    assert_eq!(issue.forge, ForgeKind::GitHub);
    assert_eq!(issue.repo, "Lhy723/demo");

    let requests = server.finish()?;
    assert_eq!(requests.len(), 1);
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(request.method, "GET");
    assert_eq!(request.path(), "/repos/Lhy723/demo/issues");
    assert_eq!(request.query_value("state").as_deref(), Some("open"));
    assert_eq!(request.query_value("labels").as_deref(), Some("bug"));
    assert_eq!(request.query_value("per_page").as_deref(), Some("50"));
    assert_eq!(request.header("Authorization"), Some("Bearer tok-123"));
    assert_eq!(request.header("X-GitHub-Api-Version"), Some("2022-11-28"));
    assert!(request.header("User-Agent").is_some());
    Ok(())
}

#[test]
fn github_search_uses_the_search_endpoint() -> TestResult {
    let body = r#"{"total_count":1,"items":[
        {"id":1,"number":3,"title":"崩溃","body":"","state":"open","labels":[],"html_url":"u"}
    ]}"#;
    let server = FakeServer::start(vec![FakeResponse::json(body)])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);
    let filter = IssueFilter {
        search: Some("崩溃".to_string()),
        ..IssueFilter::default()
    };
    let issues = client.list_issues(&filter)?;
    assert_eq!(issues.len(), 1);

    let requests = server.finish()?;
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(request.path(), "/search/issues");
    let query = request.query_value("q").ok_or("缺少 q")?;
    assert!(query.contains("repo:o/r"), "实际 q：{query}");
    assert!(query.contains("is:issue"), "实际 q：{query}");
    assert!(query.contains("state:open"), "实际 q：{query}");
    assert!(query.contains("崩溃"), "实际 q：{query}");
    Ok(())
}

#[test]
fn github_maps_auth_and_not_found_errors() -> TestResult {
    let server = FakeServer::start(vec![
        FakeResponse::status(401, r#"{"message":"Bad credentials"}"#),
        FakeResponse::status(404, r#"{"message":"Not Found"}"#),
        FakeResponse::status(403, r#"{"message":"Forbidden"}"#),
    ])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "bad")?);

    let unauthorized = client
        .list_issues(&IssueFilter::default())
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(unauthorized, Err(agents_git::GitErrorKind::Unauthorized));

    let not_found = client
        .list_pull_requests(StateFilter::Open)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(not_found, Err(agents_git::GitErrorKind::NotFound));

    let forbidden = client.checks(1).map(|_| ()).map_err(|error| error.kind());
    assert_eq!(forbidden, Err(agents_git::GitErrorKind::Forbidden));
    Ok(())
}

#[test]
fn github_checks_fetches_the_pull_then_check_runs() -> TestResult {
    let pull = r#"{"number":9,"title":"改动","state":"open","draft":false,
        "head":{"ref":"feature/x","sha":"abc1234"},"base":{"ref":"main"},"html_url":"u"}"#;
    let runs = r#"{"total_count":2,"check_runs":[
        {"name":"构建","status":"completed","conclusion":"success","started_at":"2026-12-04T00:00:00Z","completed_at":"2026-12-04T00:01:00Z","html_url":"https://ci/1"},
        {"name":"测试","status":"completed","conclusion":"failure","html_url":"https://ci/2"}
    ]}"#;
    let server = FakeServer::start(vec![FakeResponse::json(pull), FakeResponse::json(runs)])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);

    let checks = client.checks(9)?;
    assert_eq!(checks.len(), 2);
    assert_eq!(
        checks.first().map(|c| c.name.clone()),
        Some("构建".to_string())
    );
    assert_eq!(checks.first().map(|c| c.state), Some(CheckState::Passed));
    assert_eq!(checks.get(1).map(|c| c.state), Some(CheckState::Failed));

    let requests = server.finish()?;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests.first().map(|r| r.path().to_string()),
        Some("/repos/o/r/pulls/9".to_string())
    );
    assert_eq!(
        requests.get(1).map(|r| r.path().to_string()),
        Some("/repos/o/r/commits/abc1234/check-runs".to_string())
    );
    Ok(())
}

#[test]
fn github_merge_maps_each_method_to_the_api() -> TestResult {
    let merged = r#"{"merged":true,"sha":"deadbeef","message":"Pull Request successfully merged"}"#;
    let server = FakeServer::start(vec![
        FakeResponse::json(merged),
        FakeResponse::json(merged),
        FakeResponse::json(merged),
    ])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);

    for method in [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase] {
        let result = client.merge_pull_request(11, method)?;
        assert!(result.merged);
        assert_eq!(result.sha.as_deref(), Some("deadbeef"));
        assert_eq!(result.method, method);
    }

    let requests = server.finish()?;
    assert_eq!(requests.len(), 3);
    let expected = ["merge", "squash", "rebase"];
    for (request, want) in requests.iter().zip(expected) {
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path(), "/repos/o/r/pulls/11/merge");
        let body = json_body(&request.body)?;
        assert_eq!(body.get("merge_method").and_then(Value::as_str), Some(want));
        assert_eq!(request.header("Content-Type"), Some("application/json"));
    }
    Ok(())
}

#[test]
fn github_create_issue_posts_the_draft() -> TestResult {
    let created = r#"{"id":42,"number":15,"title":"新问题","body":"描述","state":"open",
        "user":{"login":"lhy"},"labels":[{"name":"bug"}],"html_url":"https://github.com/o/r/issues/15"}"#;
    let server = FakeServer::start(vec![FakeResponse::status(201, created)])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);

    let draft = IssueDraft {
        title: "新问题".to_string(),
        body: "描述".to_string(),
        labels: vec!["bug".to_string()],
    };
    let issue = client.create_issue(&draft)?;
    assert_eq!(issue.number, 15);

    let requests = server.finish()?;
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(request.method, "POST");
    let body = json_body(&request.body)?;
    assert_eq!(body.get("title").and_then(Value::as_str), Some("新问题"));
    assert_eq!(
        body.get("labels").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
    Ok(())
}

// ── GitLab ──────────────────────────────────────────────────────────────────

#[test]
fn gitlab_encodes_the_project_path_and_uses_private_token() -> TestResult {
    let body = r#"[{
        "id": 9001,
        "iid": 5,
        "title": "中文标题",
        "description": "正文",
        "state": "opened",
        "author": {"username": "lhy"},
        "labels": ["bug"],
        "web_url": "https://gitlab.com/group/sub/demo/-/issues/5",
        "updated_at": "2026-12-04T00:00:00Z"
    }]"#;
    let server = FakeServer::start(vec![FakeResponse::json(body)])?;
    let client = GitLabClient::new(ForgeConfig::new(
        &server.base_url,
        "group/sub",
        "demo",
        "glpat",
    )?);

    let issues = client.list_issues(&IssueFilter::default())?;
    let issue = issues.first().ok_or("缺少 issue")?;
    assert_eq!(issue.number, 5);
    assert_eq!(issue.id, "9001");
    assert_eq!(issue.title, "中文标题");
    assert_eq!(issue.author, "lhy");
    assert_eq!(issue.state, ItemState::Open);
    assert_eq!(issue.forge, ForgeKind::GitLab);

    let requests = server.finish()?;
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(
        request.path(),
        "/api/v4/projects/group%2Fsub%2Fdemo/issues",
        "项目路径的斜杠必须编码"
    );
    assert_eq!(request.header("PRIVATE-TOKEN"), Some("glpat"));
    assert!(request.header("Authorization").is_none());
    assert_eq!(request.query_value("state").as_deref(), Some("opened"));
    Ok(())
}

#[test]
fn gitlab_merge_requests_carry_the_pipeline_summary() -> TestResult {
    let body = r#"[{
        "iid": 12,
        "title": "草稿：新功能",
        "state": "opened",
        "draft": true,
        "source_branch": "feature/x",
        "target_branch": "main",
        "web_url": "https://gitlab.com/g/p/-/merge_requests/12",
        "sha": "beef",
        "head_pipeline": {"id": 77, "status": "failed"}
    }]"#;
    let server = FakeServer::start(vec![FakeResponse::json(body)])?;
    let client = GitLabClient::new(ForgeConfig::new(&server.base_url, "g", "p", "t")?);

    let pulls = client.list_pull_requests(StateFilter::All)?;
    let pull = pulls.first().ok_or("缺少 MR")?;
    assert_eq!(pull.number, 12);
    assert!(pull.draft);
    assert_eq!(pull.head, "feature/x");
    assert_eq!(pull.base, "main");
    assert_eq!(pull.head_sha, "beef");
    assert_eq!(pull.checks_summary.state(), CheckState::Failed);

    let requests = server.finish()?;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests.first().map(|r| r.path().to_string()),
        Some("/api/v4/projects/g%2Fp/merge_requests".to_string())
    );
    Ok(())
}

#[test]
fn gitlab_checks_read_pipeline_jobs() -> TestResult {
    let merge =
        r#"{"iid":12,"title":"t","state":"opened","head_pipeline":{"id":77,"status":"running"}}"#;
    let jobs = r#"[
        {"name":"build","status":"success","web_url":"https://ci/1","started_at":"2026-12-04T00:00:00Z"},
        {"name":"test","status":"failed","web_url":"https://ci/2"}
    ]"#;
    let server = FakeServer::start(vec![FakeResponse::json(merge), FakeResponse::json(jobs)])?;
    let client = GitLabClient::new(ForgeConfig::new(&server.base_url, "g", "p", "t")?);

    let checks = client.checks(12)?;
    assert_eq!(checks.len(), 2);
    assert_eq!(checks.first().map(|c| c.state), Some(CheckState::Passed));
    assert_eq!(checks.get(1).map(|c| c.state), Some(CheckState::Failed));

    let requests = server.finish()?;
    assert_eq!(
        requests.get(1).map(|r| r.path().to_string()),
        Some("/api/v4/projects/g%2Fp/pipelines/77/jobs".to_string())
    );
    Ok(())
}

#[test]
fn gitlab_rebase_merge_is_reported_as_unsupported() -> TestResult {
    let server = FakeServer::start(vec![])?;
    let client = GitLabClient::new(ForgeConfig::new(&server.base_url, "g", "p", "t")?);

    let result = client
        .merge_pull_request(1, MergeMethod::Rebase)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(agents_git::GitErrorKind::Unsupported));

    let requests = server.finish()?;
    assert!(requests.is_empty(), "不支持的操作不该发出请求");
    Ok(())
}

// ── Gitea / Forgejo ─────────────────────────────────────────────────────────

#[test]
fn gitea_lists_issues_and_skips_pull_requests() -> TestResult {
    let body = r#"[
        {"id":1,"number":2,"title":"问题","body":"正文","state":"open",
         "user":{"login":"lhy"},"labels":[{"id":11,"name":"bug"}],
         "html_url":"https://gitea.com/o/r/issues/2","updated_at":"2026-12-04T00:00:00Z"},
        {"id":2,"number":3,"title":"PR","state":"open","labels":[],
         "pull_request":{"merged":false},"html_url":"https://gitea.com/o/r/pulls/3"}
    ]"#;
    let server = FakeServer::start(vec![FakeResponse::json(body)])?;
    let client = GiteaClient::new(ForgeConfig::new(&server.base_url, "o", "r", "gitea-token")?);

    let issues = client.list_issues(&IssueFilter::default())?;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues.first().map(|i| i.number), Some(2));
    assert_eq!(issues.first().map(|i| i.forge), Some(ForgeKind::Gitea));

    let requests = server.finish()?;
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(request.path(), "/api/v1/repos/o/r/issues");
    assert_eq!(request.header("Authorization"), Some("token gitea-token"));
    Ok(())
}

#[test]
fn gitea_merge_accepts_an_empty_success_body() -> TestResult {
    let server = FakeServer::start(vec![FakeResponse::status(200, "")])?;
    let client = GiteaClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);

    let result = client.merge_pull_request(4, MergeMethod::Squash)?;
    assert!(result.merged);
    assert_eq!(result.sha, None);

    let requests = server.finish()?;
    let request = requests.first().ok_or("缺少请求")?;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path(), "/api/v1/repos/o/r/pulls/4/merge");
    let body = json_body(&request.body)?;
    assert_eq!(body.get("Do").and_then(Value::as_str), Some("squash"));
    Ok(())
}

#[test]
fn gitea_create_issue_resolves_label_names_to_ids() -> TestResult {
    let label_list = r#"[{"id":11,"name":"bug"},{"id":12,"name":"docs"}]"#;
    let created = r#"{"id":5,"number":9,"title":"新问题","body":"","state":"open",
        "user":{"login":"lhy"},"labels":[{"id":11,"name":"bug"}],"html_url":"u"}"#;
    let server = FakeServer::start(vec![
        FakeResponse::json(label_list),
        FakeResponse::status(201, created),
    ])?;
    let client = GiteaClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);

    let draft = IssueDraft {
        title: "新问题".to_string(),
        body: String::new(),
        labels: vec!["bug".to_string(), "不存在的标签".to_string()],
    };
    let issue = client.create_issue(&draft)?;
    assert_eq!(issue.number, 9);

    let requests = server.finish()?;
    assert_eq!(requests.len(), 2);
    let create = requests.get(1).ok_or("缺少创建请求")?;
    let body = json_body(&create.body)?;
    let labels = body
        .get("labels")
        .and_then(Value::as_array)
        .ok_or("缺少 labels")?;
    assert_eq!(labels.len(), 1, "查不到的标签必须被丢掉");
    assert_eq!(labels.first().and_then(Value::as_u64), Some(11));
    Ok(())
}

#[test]
fn forgejo_client_reports_its_own_kind() -> TestResult {
    let config = ForgeConfig::new("https://codeberg.org", "o", "r", "t")?;
    let client = GiteaClient::forgejo(config);
    assert_eq!(client.kind(), ForgeKind::Forgejo);
    assert_eq!(client.config().base_url, "https://codeberg.org/api/v1");
    Ok(())
}

// ── 通用：错误映射、待办、令牌打码 ──────────────────────────────────────────

#[test]
fn network_failures_are_classified() -> TestResult {
    // 1 号端口没人在听：连接会被立刻拒绝。
    let client = GitHubClient::new(ForgeConfig::new("http://127.0.0.1:1", "o", "r", "t")?);
    let result = client
        .list_issues(&IssueFilter::default())
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(agents_git::GitErrorKind::Network));
    Ok(())
}

#[test]
fn malformed_json_is_classified_as_decode_error() -> TestResult {
    let server = FakeServer::start(vec![FakeResponse::json("这不是 JSON")])?;
    let client = GitHubClient::new(ForgeConfig::new(&server.base_url, "o", "r", "t")?);
    let result = client
        .list_pull_requests(StateFilter::Open)
        .map(|_| ())
        .map_err(|error| error.kind());
    assert_eq!(result, Err(agents_git::GitErrorKind::Decode));
    Ok(())
}

#[test]
fn to_todo_carries_source_ref_and_prompt() -> TestResult {
    let issue = Issue {
        id: "1".to_string(),
        number: 12,
        title: "修复 Windows 路径解析".to_string(),
        body: "在 Windows 上 `C:\\a\\b` 会被当成转义。".to_string(),
        state: ItemState::Open,
        author: "lhy".to_string(),
        labels: vec!["bug".to_string(), "windows".to_string()],
        url: "https://github.com/Lhy723/demo/issues/12".to_string(),
        updated_at: "2026-12-04T00:00:00Z".to_string(),
        repo: "Lhy723/demo".to_string(),
        forge: ForgeKind::GitHub,
    };
    let draft = to_todo(&issue);
    assert_eq!(draft.title, "修复 Windows 路径解析");
    assert_eq!(draft.source_ref, "github:Lhy723/demo#12");
    assert_eq!(draft.url, issue.url);
    assert!(draft.prompt.contains("修复 Windows 路径解析"));
    assert!(draft.prompt.contains("#12"));
    assert!(draft
        .prompt
        .contains("https://github.com/Lhy723/demo/issues/12"));
    assert!(draft.prompt.contains("bug、windows"));
    assert_eq!(draft, issue.to_todo());
    Ok(())
}

#[test]
fn long_issue_bodies_are_truncated_in_the_prompt() -> TestResult {
    let issue = Issue {
        id: "1".to_string(),
        number: 1,
        title: "长正文".to_string(),
        body: "啊".repeat(5000),
        state: ItemState::Open,
        author: String::new(),
        labels: Vec::new(),
        url: "u".to_string(),
        updated_at: String::new(),
        repo: "o/r".to_string(),
        forge: ForgeKind::Gitea,
    };
    let draft = to_todo(&issue);
    assert!(draft.prompt.contains("正文已截断"));
    assert!(draft.prompt.chars().count() < 5000);
    Ok(())
}

#[test]
fn config_debug_output_never_leaks_the_token() -> TestResult {
    let config = ForgeConfig::new("https://api.github.com", "o", "r", "超级机密-token")?;
    let text = format!("{config:?}");
    assert!(!text.contains("超级机密"), "实际输出：{text}");
    assert!(text.contains("已配置"));
    assert!(config.has_token());

    let empty = ForgeConfig::new("https://api.github.com", "o", "r", "")?;
    assert!(format!("{empty:?}").contains("未配置"));
    Ok(())
}

#[test]
fn invalid_config_is_rejected() -> TestResult {
    for base in ["", "  ", "ftp://example.com", "https://x.com?q=1"] {
        let result = ForgeConfig::new(base, "o", "r", "t")
            .map(|_| ())
            .map_err(|error| error.kind());
        assert_eq!(
            result,
            Err(agents_git::GitErrorKind::InvalidArgument),
            "地址 {base:?}"
        );
    }
    assert_eq!(
        ForgeConfig::new("https://api.github.com/", "o", "r", "t")?.base_url,
        "https://api.github.com"
    );
    assert_eq!(
        ForgeConfig::new("https://api.github.com", "o", "r", "t")
            .map(|_| ())
            .map_err(|error| error.kind()),
        Ok(())
    );
    Ok(())
}
