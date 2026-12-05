//! 代码托管平台客户端（GitHub / GitLab / Gitea / Forgejo）。
//!
//! 仓库面板要做的事只有六件：列 Issue、列 PR、看 PR 改了哪些文件、看 CI Checks、
//! 合并 PR、建 Issue，外加「Issue 一键转待办」。四家平台把这六件事拆成了四套 REST
//! 方言，因此这里用 [`ForgeClient`] 收口：**面板层只认这一套类型**，方言差异全部压在
//! 各家实现里。
//!
//! 安全约束（`docs/07` 3.12 的硬要求）：
//!
//! - **令牌只在内存里**：[`ForgeConfig`] 的 `token` 不实现 `Serialize`，`Debug` 会打码，
//!   本 crate 没有任何落盘路径 —— 持久化由 `agents-db` 的 `repo_connections` 负责，
//!   视图 JSON 里永远只有「已配置」三个字；
//! - **域名白名单**：`plugin.toml` 里 `http_domains` 逐条列出允许的主机，宿主会校验；
//!   自建实例要另外加进清单，本 crate 不做「任意 URL」的兜底；
//! - **错误分类**：401/403/404/网络/解析各有独立变体，UI 才能给出「去配令牌」这类引导。

pub mod gitea;
pub mod github;
pub mod gitlab;
pub mod http;
pub(crate) mod json;

use std::fmt;

use crate::error::{GitError, GitResult};

pub use gitea::GiteaClient;
pub use github::GitHubClient;
pub use gitlab::GitLabClient;
pub use http::{HttpMethod, HttpRequest, HttpResponse, HttpTransport, UreqTransport};

/// 四家平台的标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForgeKind {
    /// GitHub（REST v3）。
    GitHub,
    /// GitLab（REST v4）。
    GitLab,
    /// Gitea（API v1）。
    Gitea,
    /// Forgejo（API 与 Gitea 兼容，仅默认实例不同）。
    Forgejo,
}

impl ForgeKind {
    /// 稳定的机器可读标签（入库 `repo_connections.kind`、拼 `source_ref` 都用它）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::Gitea => "gitea",
            Self::Forgejo => "forgejo",
        }
    }
}

/// 连接配置。令牌只驻留内存。
#[derive(Clone, PartialEq, Eq)]
pub struct ForgeConfig {
    /// API 根地址，例如 `https://api.github.com`、`https://gitlab.example.com`。
    pub base_url: String,
    /// 仓库所有者（GitLab 允许嵌套组，如 `group/sub`）。
    pub owner: String,
    /// 仓库名。
    pub repo: String,
    /// 个人访问令牌。空字符串表示按匿名访问（公开仓库，受平台限流约束）。
    pub token: String,
}

impl fmt::Debug for ForgeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForgeConfig")
            .field("base_url", &self.base_url)
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            // 令牌永远不进日志：只报「配没配」，不报内容，也不报长度（长度也是信息）。
            .field(
                "token",
                &if self.token.is_empty() {
                    "未配置"
                } else {
                    "已配置"
                },
            )
            .finish()
    }
}

impl ForgeConfig {
    /// 构造并校验配置。
    pub fn new(
        base_url: impl Into<String>,
        owner: impl Into<String>,
        repo: impl Into<String>,
        token: impl Into<String>,
    ) -> GitResult<Self> {
        let base_url = normalize_base_url(&base_url.into())?;
        let owner = owner.into().trim().to_string();
        let repo = repo.into().trim().to_string();
        if owner.is_empty() {
            return Err(GitError::invalid("仓库所有者不能为空"));
        }
        if repo.is_empty() {
            return Err(GitError::invalid("仓库名不能为空"));
        }
        Ok(Self {
            base_url,
            owner,
            repo,
            token: token.into(),
        })
    }

    /// 用平台默认地址构造（`base_url` 留空时填默认值）。
    pub fn with_default_base_url(
        base_url: impl Into<String>,
        default: &str,
        owner: impl Into<String>,
        repo: impl Into<String>,
        token: impl Into<String>,
    ) -> GitResult<Self> {
        let base_url = base_url.into();
        let base_url = if base_url.trim().is_empty() {
            default.to_string()
        } else {
            base_url
        };
        Self::new(base_url, owner, repo, token)
    }

    /// `owner/repo`。
    pub fn repo_path(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// 拼接完整 URL（`base_url` 已去掉尾斜杠）。
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// 是否配置了令牌。
    pub fn has_token(&self) -> bool {
        !self.token.is_empty()
    }
}

fn normalize_base_url(raw: &str) -> GitResult<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(GitError::invalid("平台地址不能为空"));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(GitError::invalid(format!(
            "平台地址必须以 http:// 或 https:// 开头：{trimmed}"
        )));
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(GitError::invalid(format!(
            "平台地址不能带查询串或锚点：{trimmed}"
        )));
    }
    Ok(trimmed.to_string())
}

/// Issue / PR 的状态查询范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StateFilter {
    /// 仅未关闭。
    #[default]
    Open,
    /// 仅已关闭（PR 含已合并）。
    Closed,
    /// 全部。
    All,
}

/// Issue / PR 的状态值。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ItemState {
    /// 未关闭。
    Open,
    /// 已关闭（PR 为已合并或已关闭）。
    Closed,
    /// 平台返回的其它值（原样保留，便于排障）。
    Other(String),
}

impl ItemState {
    /// 从平台原始字符串解析。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" | "opened" => Self::Open,
            "closed" | "merged" => Self::Closed,
            other => Self::Other(other.to_string()),
        }
    }
}

/// 一条 Issue。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// 平台内唯一 id（字符串：GitHub 是数字，GitLab 是全局 id）。
    pub id: String,
    /// 仓库内编号。
    pub number: u64,
    /// 标题。
    pub title: String,
    /// 正文（Markdown）。
    pub body: String,
    /// 状态。
    pub state: ItemState,
    /// 作者用户名。
    pub author: String,
    /// 标签名。
    pub labels: Vec<String>,
    /// 网页地址。
    pub url: String,
    /// 最后更新时间（平台原始 ISO 字符串）。
    pub updated_at: String,
    /// 所属仓库（`owner/repo`），由客户端回填。
    pub repo: String,
    /// 所属平台，由客户端回填。
    pub forge: ForgeKind,
}

impl Issue {
    /// 转待办草稿（`docs/07` 3.12 的「一键转待办」）。
    pub fn to_todo(&self) -> TodoDraft {
        to_todo(self)
    }
}

/// CI 检查的汇总状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckState {
    /// 全部通过。
    Passed,
    /// 有失败。
    Failed,
    /// 还在跑 / 排队。
    Pending,
    /// 中性（跳过、取消等）。
    Neutral,
    /// 无检查。
    None,
}

/// 检查汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckSummary {
    /// 检查总数。
    pub total: u32,
    /// 通过数。
    pub passed: u32,
    /// 失败数。
    pub failed: u32,
    /// 进行中数量。
    pub pending: u32,
}

impl CheckSummary {
    /// 汇总状态。失败优先于进行中，进行中优先于通过。
    pub fn state(&self) -> CheckState {
        if self.total == 0 {
            return CheckState::None;
        }
        if self.failed > 0 {
            return CheckState::Failed;
        }
        if self.pending > 0 {
            return CheckState::Pending;
        }
        if self.passed > 0 {
            return CheckState::Passed;
        }
        CheckState::Neutral
    }

    /// 一行摘要，例如 `3/5 通过，1 失败`。
    pub fn label(&self) -> String {
        if self.total == 0 {
            return "无检查".to_string();
        }
        let mut out = format!("{}/{} 通过", self.passed, self.total);
        if self.failed > 0 {
            out.push_str(&format!("，{} 失败", self.failed));
        }
        if self.pending > 0 {
            out.push_str(&format!("，{} 进行中", self.pending));
        }
        out
    }
}

/// 一个 Pull Request。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// 仓库内编号。
    pub number: u64,
    /// 标题。
    pub title: String,
    /// 状态。
    pub state: ItemState,
    /// 是否草稿。
    pub draft: bool,
    /// 源分支名。
    pub head: String,
    /// 目标分支名。
    pub base: String,
    /// 网页地址。
    pub url: String,
    /// 检查汇总（平台列表接口不返回时为空汇总，UI 可再调 [`ForgeClient::checks`]）。
    pub checks_summary: CheckSummary,
    /// 源分支头提交 sha（拉 Checks 需要）。
    pub head_sha: String,
    /// 所属仓库，由客户端回填。
    pub repo: String,
}

/// Pull Request 里改动的一个文件。
///
/// 四家平台的字段名不同（GitHub `filename` / GitLab `new_path` / Gitea `filename`），
/// 但语义一致；`status` 统一成 `added` / `removed` / `modified` / `renamed` 四种
/// （GitHub 还可能原样返回 `copied` / `changed` 等少见值，保留原文便于排障）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// 当前路径（重命名后是新路径）。
    pub path: String,
    /// 重命名前的路径；未重命名时为 `None`。
    pub old_path: Option<String>,
    /// 变更类型：`added` / `removed` / `modified` / `renamed`（平台少见值原样保留）。
    pub status: String,
    /// 新增行数（平台不提供时为 0）。
    pub additions: u64,
    /// 删除行数（平台不提供时为 0）。
    pub deletions: u64,
    /// 补丁文本；二进制文件或平台省略时为 `None`。**最多 4 KiB**，超出部分被截断。
    pub patch: Option<String>,
}

/// 一条 CI 检查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    /// 检查名（GitHub 是 workflow job 名，GitLab 是 job 名，Gitea 是 context）。
    pub name: String,
    /// 归一化状态。
    pub state: CheckState,
    /// 平台原始状态字符串（`queued` / `in_progress` / `completed` …）。
    pub status: String,
    /// 平台原始结论字符串（`success` / `failure` …）。
    pub conclusion: Option<String>,
    /// 开始时间。
    pub started_at: Option<String>,
    /// 结束时间。
    pub completed_at: Option<String>,
    /// 详情页地址。
    pub url: String,
}

/// 合并方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MergeMethod {
    /// 普通合并（保留全部提交）。
    #[default]
    Merge,
    /// 压缩成一个提交。
    Squash,
    /// 变基后合并。
    Rebase,
}

impl MergeMethod {
    /// 稳定的机器可读标签。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

/// 合并结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// 平台是否确认已合并。
    pub merged: bool,
    /// 合并后的提交 sha（平台未返回时为空）。
    pub sha: Option<String>,
    /// 平台消息。
    pub message: String,
    /// 使用的合并方式。
    pub method: MergeMethod,
}

/// 新建 Issue 的草稿。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueDraft {
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
    /// 标签。
    pub labels: Vec<String>,
}

/// Issue 过滤条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueFilter {
    /// 状态范围。
    pub state: StateFilter,
    /// 标签（多标签为「与」关系，各平台语义略有差异）。
    pub labels: Vec<String>,
    /// 关键词（服务端搜索）。
    pub search: Option<String>,
    /// 页码（1 基）。
    pub page: u32,
    /// 每页条数。
    pub per_page: u32,
}

impl Default for IssueFilter {
    fn default() -> Self {
        Self {
            state: StateFilter::Open,
            labels: Vec::new(),
            search: None,
            page: 1,
            per_page: 30,
        }
    }
}

/// 待办草稿：`todos` 表要的四个字段，一次给全。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoDraft {
    /// 标题（Issue 标题）。
    pub title: String,
    /// 交给 Agent 的提示词。
    pub prompt: String,
    /// 来源引用，形如 `github:owner/repo#12`，落 `todos.source_ref`。
    pub source_ref: String,
    /// 原始链接。
    pub url: String,
}

/// Issue 正文进提示词时的长度上限。超长正文多半是日志堆砌，截断比整段塞进去更有用。
const MAX_PROMPT_BODY_CHARS: usize = 4000;

/// 把 Issue 转成待办草稿。
pub fn to_todo(issue: &Issue) -> TodoDraft {
    let source_ref = format!("{}:{}#{}", issue.forge.as_str(), issue.repo, issue.number);
    let mut prompt = String::new();
    prompt.push_str(
        "请处理下面这个 issue，并把改动做到可审查的程度（能编译、有测试、说明改动范围）。\n\n",
    );
    prompt.push_str(&format!("平台：{}\n", issue.forge.as_str()));
    prompt.push_str(&format!("仓库：{}\n", issue.repo));
    prompt.push_str(&format!("编号：#{}\n", issue.number));
    prompt.push_str(&format!("标题：{}\n", issue.title.trim()));
    prompt.push_str(&format!("链接：{}\n", issue.url));
    if !issue.labels.is_empty() {
        prompt.push_str(&format!("标签：{}\n", issue.labels.join("、")));
    }
    prompt.push_str("\n正文：\n");
    let body = issue.body.trim();
    if body.is_empty() {
        prompt.push_str("（该 issue 没有正文）\n");
    } else if body.chars().count() > MAX_PROMPT_BODY_CHARS {
        let cut: String = body.chars().take(MAX_PROMPT_BODY_CHARS).collect();
        prompt.push_str(&cut);
        prompt.push_str("\n…（正文已截断）\n");
    } else {
        prompt.push_str(body);
        prompt.push('\n');
    }
    TodoDraft {
        title: issue.title.trim().to_string(),
        prompt,
        source_ref,
        url: issue.url.clone(),
    }
}

/// 默认每页条数（与 [`IssueFilter::default`] 保持一致）。
pub const DEFAULT_PER_PAGE: u32 = 30;

/// PR 文件列表的单次分页条数（GitHub / Gitea 的上限都是 100）。
pub const FILE_PAGE_SIZE: u32 = 100;

/// PR 文件列表的最大条数：GitHub 的 `/files` 最多只让翻到 300 条，其余平台对齐同一上限，
/// 避免面板被超大 PR 拖垮。
pub const MAX_PULL_REQUEST_FILES: usize = 300;

/// 单条 `patch` 保留的字节上限（4 KiB）。超出部分直接丢弃，不追加省略标记 ——
/// 标记同样要占字节，会让「不超过 4 KiB」这条约束变得含糊。
pub const MAX_PATCH_BYTES: usize = 4 * 1024;

/// 四家平台的统一接口。
///
/// 实现者只需关心「怎么把自家 JSON 变成这几个返回值」，超时、错误分类、令牌头部
/// 都在 [`http`] 与各家实现里收口。
pub trait ForgeClient {
    /// 平台标识。
    fn kind(&self) -> ForgeKind;

    /// 列 Issue。
    fn list_issues(&self, filter: &IssueFilter) -> GitResult<Vec<Issue>>;

    /// 列 Pull Request / Merge Request（第一页，每页 [`DEFAULT_PER_PAGE`] 条）。
    ///
    /// 默认转发到 [`ForgeClient::list_pull_requests_page`]，保留这个签名是为了
    /// 不打断既有调用方。
    fn list_pull_requests(&self, state: StateFilter) -> GitResult<Vec<PullRequest>> {
        self.list_pull_requests_page(state, 1, DEFAULT_PER_PAGE)
    }

    /// 分页列 Pull Request / Merge Request。
    fn list_pull_requests_page(
        &self,
        state: StateFilter,
        page: u32,
        per_page: u32,
    ) -> GitResult<Vec<PullRequest>>;

    /// 列某个 PR 改动的文件。
    ///
    /// 默认返回 [`GitError::Unsupported`]：新增平台若没实现，UI 应显示「当前平台不支持」
    /// 而不是一个空列表 —— 空列表会被误解成「这个 PR 没改文件」。
    fn pull_request_files(&self, number: u64) -> GitResult<Vec<FileChange>> {
        let _ = number;
        Err(GitError::Unsupported {
            feature: "当前平台不支持查看 Pull Request 文件列表".to_string(),
        })
    }

    /// 列某个 PR 的 CI 检查。
    fn checks(&self, number: u64) -> GitResult<Vec<CheckRun>>;

    /// 合并 PR。
    fn merge_pull_request(&self, number: u64, method: MergeMethod) -> GitResult<MergeResult>;

    /// 新建 Issue。
    fn create_issue(&self, draft: &IssueDraft) -> GitResult<Issue>;
}

/// 分页参数校验（Issue 与 PR 共用）。
pub(crate) fn validate_pagination(page: u32, per_page: u32) -> GitResult<()> {
    if page == 0 {
        return Err(GitError::invalid("页码从 1 开始"));
    }
    if per_page == 0 || per_page > 100 {
        return Err(GitError::invalid("每页条数必须在 1..=100 之间"));
    }
    Ok(())
}

/// 各平台共用的页面参数校验。
pub(crate) fn validate_page(filter: &IssueFilter) -> GitResult<()> {
    validate_pagination(filter.page, filter.per_page)
}

/// 把补丁截到 [`MAX_PATCH_BYTES`] 字节以内，且不切断 UTF-8 字符。
pub(crate) fn truncate_patch(patch: String) -> String {
    if patch.len() <= MAX_PATCH_BYTES {
        return patch;
    }
    let mut cut = MAX_PATCH_BYTES;
    while cut > 0 && !patch.is_char_boundary(cut) {
        cut -= 1;
    }
    patch.get(..cut).unwrap_or_default().to_string()
}

/// 各平台共用的 Issue 草稿校验。
pub(crate) fn validate_draft(draft: &IssueDraft) -> GitResult<()> {
    if draft.title.trim().is_empty() {
        return Err(GitError::invalid("Issue 标题不能为空"));
    }
    Ok(())
}
