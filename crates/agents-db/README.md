# agents-db

`melody.agents` 的存储层：SQLite（WAL + FTS5）终态 Schema、原子迁移与仓储。

- 依赖方向：**只依赖外部 crate**（rusqlite / serde / serde_json / thiserror / uuid），不依赖
  `agents-protocol`，也不感知任何 UI/运行时类型。
- 红线：零 `unsafe`、零 `unwrap` / `expect`（含测试）、错误一律中文 [`DbError`](src/error.rs)。

## 快速上手

```rust
use agents_db::{Db, DbError, Message, MessageRepo, MessageRole, Session, SessionRepo, Workspace, WorkspaceRepo};

fn main() -> Result<(), DbError> {
    let db = Db::open(std::path::Path::new("/tmp/agents.db"))?;
    db.migrate()?; // 幂等：重复调用是空操作

    let workspaces = WorkspaceRepo::new(db.clone());
    let sessions = SessionRepo::new(db.clone());
    let messages = MessageRepo::new(db.clone());

    let workspace = Workspace::new("melody-alpha", "/Users/me/Project/melody-alpha");
    workspaces.insert(&workspace)?;
    let session = Session::new(workspace.id.clone(), "claude-code", "修登录崩溃");
    sessions.insert(&session)?;
    messages.insert(&Message::new(session.id.clone(), MessageRole::User, "点提交没有反应"))?;

    for hit in messages.search("提交", 20)? {
        println!("{}：{}", hit.title, hit.snippet);
    }
    Ok(())
}
```

## 连接参数（`Db::open` 强制设置）

| PRAGMA | 值 | 原因 |
| :--- | :--- | :--- |
| `journal_mode` | `WAL` | 读写并发；切不过去直接报 `WalUnavailable`，不静默降级 |
| `foreign_keys` | `ON` | 连接级开关，默认关闭；不开则所有级联都是摆设 |
| `busy_timeout` | `5000` | 并发写等锁，而不是立刻 `database is locked` |
| `synchronous` | `NORMAL` | WAL 下的推荐档位 |

`Db` 是 `Arc<Mutex<Connection>>` 的薄封装，`Clone` 共享同一条连接，因此 **`with_conn` /
`with_tx` 的闭包里不能再调用任何加锁方法**（会自锁死）。

## Schema（14 张业务表 + `schema_migrations`）

| 分组 | 表 |
| :--- | :--- |
| 工作区 / 会话 / 消息 | `workspaces`、`sessions`、`messages`、`messages_fts` |
| 标签 | `tags`、`session_tags` |
| 任务与调度 | `todos`、`automations`、`token_usage` |
| 配置 | `custom_agents`、`skills`、`mcp_servers`、`repo_connections`、`sync_configs` |

字段与类型逐字对齐 `docs/04`，由 `tests/schema.rs::schema_columns_match_the_contract` 钉住；
删除语义（会话删→消息/标签关联删；工作区删→会话/待办/自动化/用量删；`repo_connections`
不级联）由 `tests/schema.rs::foreign_keys_have_expected_delete_actions` 与
`tests/workspace_session.rs` 的级联用例共同覆盖。

## 全文检索的两次裁决

1. **不用 `content=''`**：实测 contentless 表（含 `contentless_delete=1`）的 `snippet()`
   恒返回空串，搜索没有摘要等于不可用。改用**存储内容的独立 FTS5 表 + 触发器**，
   `messages` 增/改/删与 `sessions.title` 改名都会同步索引。
2. **不用 `trigram` 分词器**：trigram 最少 3 字符，2 字中文（「会话」「登录」）永远搜不到。
   改为把 CJK 逐字用空格隔开再进索引（`agents_cjk_split`），查询侧同样切分并包成短语，
   于是「短语相邻」等价于「原文子串」，2 字/4 字/任意长度都能命中，且 `snippet()`
   仍是真 FTS5 的输出（只是把逐字高亮缝成整词）。

`SearchHit.snippet` 用 `«` / `»` 标记命中片段，`«会话»` 这样读起来就是原文 + 高亮。

## 测试

```bash
export CARGO_TARGET_DIR=/tmp/melody-agents-target-db
cargo fmt -p agents-db -- --check
cargo clippy -p agents-db --all-targets -- -D warnings
cargo test -p agents-db
```

53 个用例（10 单元 + 42 集成 + 1 文档测试）：迁移幂等、14 表/12 索引/外键动作、级联、
唯一约束、分页、中英文 FTS 与 snippet、增删改与改名同步、标签多对多、Todo 状态机、
按日/Agent/模型聚合、在线备份可打开、WAL 与并发写不报 locked。
