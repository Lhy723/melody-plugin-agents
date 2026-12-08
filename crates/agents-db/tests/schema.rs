//! 迁移与连接参数：幂等、14 表齐全、WAL / 外键 / busy_timeout 生效、FTS5 可用。

mod common;

use agents_db::{
    Db, DbError, Session, SessionRepo, Workspace, WorkspaceRepo, BUSINESS_TABLES, LATEST_VERSION,
    MIGRATIONS,
};

#[test]
fn migrate_is_idempotent_and_bumps_user_version() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = common::Fixture::blank_file()?;
    fixture.db.migrate()?;
    fixture.db.migrate()?;
    fixture.db.migrate()?;

    let applied: i64 = fixture.db.with_conn(|conn| {
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })?;
        Ok(count)
    })?;
    assert_eq!(applied, MIGRATIONS.len() as i64, "每个版本只应记一行");

    let versions: Vec<i64> = {
        let mut collected = Vec::new();
        fixture.db.with_conn(|conn| {
            let mut statement =
                conn.prepare("SELECT version FROM schema_migrations ORDER BY version ASC")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                collected.push(row.get::<_, i64>(0)?);
            }
            Ok(())
        })?;
        collected
    };
    assert_eq!(
        versions,
        MIGRATIONS
            .iter()
            .map(|entry| entry.version)
            .collect::<Vec<_>>()
    );

    let user_version: i64 = fixture.db.with_conn(|conn| {
        let value: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        Ok(value)
    })?;
    assert_eq!(user_version, LATEST_VERSION);
    Ok(())
}

#[test]
fn sessions_have_acp_session_id_column_after_migration() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let columns: Vec<String> = db.with_conn(|conn| {
        let mut statement = conn.prepare("PRAGMA table_info(sessions)")?;
        let mut rows = statement.query([])?;
        let mut names = Vec::new();
        while let Some(row) = rows.next()? {
            names.push(row.get::<_, String>(1)?);
        }
        Ok(names)
    })?;
    assert!(
        columns.iter().any(|name| name == "acp_session_id"),
        "sessions 必须补上 acp_session_id：{columns:?}"
    );
    Ok(())
}

#[test]
fn migrate_keeps_existing_rows() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = common::Fixture::file()?;
    let workspaces = WorkspaceRepo::new(fixture.db.clone());
    let workspace = Workspace::new("保留", "/tmp/keep-data");
    workspaces.insert(&workspace)?;

    // 再跑一次迁移不应该动到已有数据。
    fixture.db.migrate()?;

    assert_eq!(workspaces.count()?, 1);
    let loaded = workspaces.get(&workspace.id)?;
    assert_eq!(loaded.as_ref().map(|row| row.name.as_str()), Some("保留"));
    Ok(())
}

#[test]
fn all_business_tables_and_indexes_exist() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;

    let mut expected: Vec<&str> = BUSINESS_TABLES.to_vec();
    expected.push("schema_migrations");
    for table in expected {
        let found: i64 = db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1",
                [table],
                |row| row.get(0),
            )?;
            Ok(count)
        })?;
        assert_eq!(found, 1, "缺少表 {table}");
    }

    let indexes = [
        "idx_sessions_workspace_updated",
        "idx_sessions_parent",
        "idx_messages_session_created",
        "idx_messages_created",
        "idx_session_tags_tag",
        "idx_todos_workspace_status",
        "idx_todos_session",
        "idx_automations_enabled",
        "idx_automations_workspace",
        "idx_token_usage_date",
        "idx_token_usage_workspace_date",
        "idx_token_usage_session",
    ];
    for index in indexes {
        let found: i64 = db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )?;
            Ok(count)
        })?;
        assert_eq!(found, 1, "缺少索引 {index}");
    }
    Ok(())
}

#[test]
fn file_database_uses_wal_foreign_keys_and_busy_timeout() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = common::Fixture::file()?;
    let (journal_mode, busy_timeout, foreign_keys, synchronous) = fixture.db.with_conn(|conn| {
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let busy_timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        let synchronous: i64 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        Ok((journal_mode, busy_timeout, foreign_keys, synchronous))
    })?;

    assert_eq!(journal_mode.to_lowercase(), "wal");
    assert_eq!(busy_timeout, agents_db::BUSY_TIMEOUT_MS);
    assert_eq!(foreign_keys, 1, "外键必须真的开着，否则级联全是摆设");
    assert_eq!(synchronous, 1, "WAL 下 synchronous=NORMAL 是 1");
    Ok(())
}

#[test]
fn open_creates_missing_parent_directories() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let nested = dir.path().join("a").join("b").join("c").join("agents.db");
    let db = Db::open(&nested)?;
    db.migrate()?;
    assert!(nested.exists(), "父目录与库文件都应被创建");
    assert_eq!(db.path().map(|path| path.to_path_buf()), Some(nested));
    Ok(())
}

#[test]
fn fts5_module_is_compiled_in() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let modules: i64 = db.with_conn(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_module_list WHERE name = 'fts5'",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })?;
    assert_eq!(modules, 1, "bundled SQLite 必须带 FTS5");

    // 真的能建一张 FTS5 表并命中，比只看编译选项更硬。
    let hits: i64 = db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE fts_probe USING fts5(body);
             INSERT INTO fts_probe(body) VALUES ('hello world');",
        )?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM fts_probe WHERE fts_probe MATCH 'hello'",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })?;
    assert_eq!(hits, 1);
    Ok(())
}

#[test]
fn messages_fts_is_content_backed_so_snippet_stays_available(
) -> Result<(), Box<dyn std::error::Error>> {
    // docs/04 里的 content='' 写法会让 snippet() 恒为空；这里钉住「我们的索引表
    // 保存正文」这一事实：删掉 messages 行后 FTS 行也必须消失，而命中时摘要非空。
    let db = common::memory_db()?;
    let (_workspace, session) = common::seed(&db, "会话索引")?;
    let message = common::insert_message(&db, &session, "这段正文会被索引进 messages_fts")?;

    let raw_rows: i64 = db.with_conn(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE content IS NOT NULL AND content <> ''",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })?;
    assert_eq!(raw_rows, 1, "FTS 表必须保存 content（否则 snippet 不可用）");

    let messages = agents_db::MessageRepo::new(db.clone());
    messages.delete(&message.id)?;

    let after: i64 = db.with_conn(|conn| {
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |row| row.get(0))?;
        Ok(count)
    })?;
    assert_eq!(after, 0, "删消息必须同步删索引行");
    Ok(())
}

#[test]
fn foreign_key_violations_are_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let sessions = SessionRepo::new(db.clone());
    let orphan = Session::new("不存在的-workspace", "claude-code", "孤儿会话");
    common::expect_foreign_key_violation(sessions.insert(&orphan))?;

    // 反证：父行存在时同一份数据可以写入。
    let (workspace, _) = common::seed(&db, "正常")?;
    let ok = Session::new(workspace.id.clone(), "claude-code", "正常会话");
    sessions.insert(&ok)?;
    Ok(())
}

#[test]
fn migrate_failure_is_atomic() -> Result<(), Box<dyn std::error::Error>> {
    // 迁移在单事务里执行：这里用一条会失败的自定义事务验证「失败即回滚」的语义，
    // 保证以后加迁移时不会留下半个 Schema。
    let db = common::memory_db()?;
    let result: Result<(), DbError> = db.with_tx(|tx| {
        tx.execute_batch("CREATE TABLE half_baked (id TEXT PRIMARY KEY);")?;
        // 语法错：整批必须回滚。
        tx.execute_batch("CREATE TABLE broken (;")?;
        Ok(())
    });
    assert!(result.is_err());

    let remaining: i64 = db.with_conn(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('half_baked', 'broken')",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })?;
    assert_eq!(remaining, 0, "失败的事务不应留下任何表");
    Ok(())
}

/// 契约：每张关系表的列名与类型都必须与 `docs/04` 的字段清单逐字一致。
///
/// 这条测试的价值在于「改名/改类型会被立刻挡住」：上层 crate 与 daemon 都是按
/// 这些列名直接读写的，Schema 漂移会以最难查的方式炸在运行时。
#[test]
fn schema_columns_match_the_contract() -> Result<(), Box<dyn std::error::Error>> {
    // (表名, [(列名, 声明类型)])
    let expected: &[(&str, &[(&str, &str)])] = &[
        (
            "workspaces",
            &[
                ("id", "TEXT"),
                ("name", "TEXT"),
                ("root_path", "TEXT"),
                ("default_agent", "TEXT"),
                ("split_ratio", "REAL"),
                ("bottom_ratio", "REAL"),
                ("open_tabs_json", "TEXT"),
                ("updated_at", "INTEGER"),
            ],
        ),
        (
            "sessions",
            &[
                ("id", "TEXT"),
                ("workspace_id", "TEXT"),
                ("agent_id", "TEXT"),
                ("external_path", "TEXT"),
                ("title", "TEXT"),
                ("model", "TEXT"),
                ("reasoning_effort", "TEXT"),
                ("mode", "TEXT"),
                ("parent_session_id", "TEXT"),
                ("status", "TEXT"),
                ("created_at", "INTEGER"),
                ("updated_at", "INTEGER"),
                // 迁移 4 追加（ALTER TABLE 只能把新列加在末尾）。
                ("acp_session_id", "TEXT"),
            ],
        ),
        (
            "messages",
            &[
                ("id", "TEXT"),
                ("session_id", "TEXT"),
                ("role", "TEXT"),
                ("content_md", "TEXT"),
                ("thinking_md", "TEXT"),
                ("tool_calls_json", "TEXT"),
                ("inline_diffs_json", "TEXT"),
                ("ui_render_json", "TEXT"),
                ("input_tokens", "INTEGER"),
                ("output_tokens", "INTEGER"),
                ("cache_read_tokens", "INTEGER"),
                ("created_at", "INTEGER"),
            ],
        ),
        (
            "tags",
            &[("id", "TEXT"), ("name", "TEXT"), ("created_at", "INTEGER")],
        ),
        (
            "session_tags",
            &[("session_id", "TEXT"), ("tag_id", "TEXT")],
        ),
        (
            "todos",
            &[
                ("id", "TEXT"),
                ("workspace_id", "TEXT"),
                ("title", "TEXT"),
                ("prompt", "TEXT"),
                ("agent_id", "TEXT"),
                ("model", "TEXT"),
                ("source_ref", "TEXT"),
                ("worktree_path", "TEXT"),
                ("branch_name", "TEXT"),
                ("delete_worktree_on_merge", "INTEGER"),
                ("auto_merge", "INTEGER"),
                ("status", "TEXT"),
                ("session_id", "TEXT"),
                ("created_at", "INTEGER"),
                ("updated_at", "INTEGER"),
                // V6 迁移用 ALTER 追加，列序在末尾。
                ("priority", "INTEGER"),
            ],
        ),
        (
            "automations",
            &[
                ("id", "TEXT"),
                ("workspace_id", "TEXT"),
                ("name", "TEXT"),
                ("cron_expr", "TEXT"),
                ("composer_json", "TEXT"),
                ("enabled", "INTEGER"),
                ("last_run_at", "INTEGER"),
                ("last_status", "TEXT"),
                ("catch_up_missed", "INTEGER"),
            ],
        ),
        (
            "token_usage",
            &[
                ("id", "TEXT"),
                ("date", "INTEGER"),
                ("workspace_id", "TEXT"),
                ("agent_id", "TEXT"),
                ("model", "TEXT"),
                ("session_id", "TEXT"),
                ("input_tokens", "INTEGER"),
                ("output_tokens", "INTEGER"),
                ("cache_read", "INTEGER"),
                ("cache_write", "INTEGER"),
                ("estimated_cost_usd", "REAL"),
            ],
        ),
        (
            "custom_agents",
            &[
                ("id", "TEXT"),
                ("name", "TEXT"),
                ("command", "TEXT"),
                ("args_json", "TEXT"),
                ("env_json", "TEXT"),
                ("distribution_json", "TEXT"),
                ("created_at", "INTEGER"),
                ("updated_at", "INTEGER"),
            ],
        ),
        (
            "skills",
            &[
                ("id", "TEXT"),
                ("agent_id", "TEXT"),
                ("name", "TEXT"),
                ("source", "TEXT"),
                ("path", "TEXT"),
                ("version", "TEXT"),
                ("enabled", "INTEGER"),
                ("installed_at", "INTEGER"),
            ],
        ),
        (
            "mcp_servers",
            &[
                ("id", "TEXT"),
                ("agent_id", "TEXT"),
                ("name", "TEXT"),
                ("transport", "TEXT"),
                ("command", "TEXT"),
                ("args_json", "TEXT"),
                ("env_json", "TEXT"),
                ("url", "TEXT"),
                ("enabled", "INTEGER"),
                ("source", "TEXT"),
            ],
        ),
        (
            "repo_connections",
            &[
                ("id", "TEXT"),
                ("provider", "TEXT"),
                ("base_url", "TEXT"),
                ("token_ref", "TEXT"),
                ("owner", "TEXT"),
                ("repo", "TEXT"),
                ("created_at", "INTEGER"),
            ],
        ),
        (
            "sync_configs",
            &[
                ("id", "TEXT"),
                ("provider", "TEXT"),
                ("url", "TEXT"),
                ("username", "TEXT"),
                ("secret_ref", "TEXT"),
                ("last_sync_at", "INTEGER"),
                ("metadata_json", "TEXT"),
            ],
        ),
        (
            "delegations",
            &[
                ("id", "TEXT"),
                ("parent_session_id", "TEXT"),
                ("workspace_id", "TEXT"),
                ("target_agent", "TEXT"),
                ("agent_name", "TEXT"),
                ("prompt", "TEXT"),
                ("status", "TEXT"),
                ("depth", "INTEGER"),
                ("percent", "INTEGER"),
                ("message", "TEXT"),
                ("result_summary", "TEXT"),
                ("error", "TEXT"),
                ("created_at", "INTEGER"),
                ("updated_at", "INTEGER"),
            ],
        ),
    ];

    let db = common::memory_db()?;
    assert_eq!(expected.len(), 14, "14 张关系表 + messages_fts = 15");

    for (table, columns) in expected {
        let actual: Vec<(String, String)> = {
            let mut collected = Vec::new();
            db.with_conn(|conn| {
                let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    collected.push((row.get::<_, String>(1)?, row.get::<_, String>(2)?));
                }
                Ok(())
            })?;
            collected
        };
        let wanted: Vec<(String, String)> = columns
            .iter()
            .map(|(name, kind)| ((*name).to_string(), (*kind).to_string()))
            .collect();
        assert_eq!(actual, wanted, "{table} 的列名/类型与契约不一致");
    }
    Ok(())
}

/// 契约：外键的 `ON DELETE` 动作必须符合语义（会话删→消息删除，工作区删→用量删除，
/// 仓库连接不挂外键……）。
#[test]
fn foreign_keys_have_expected_delete_actions() -> Result<(), Box<dyn std::error::Error>> {
    // (子表, 父表, on_delete)
    let expected: &[(&str, &str, &str)] = &[
        ("sessions", "workspaces", "CASCADE"),
        ("sessions", "sessions", "SET NULL"),
        ("messages", "sessions", "CASCADE"),
        ("session_tags", "sessions", "CASCADE"),
        ("session_tags", "tags", "CASCADE"),
        ("todos", "workspaces", "CASCADE"),
        ("todos", "sessions", "SET NULL"),
        ("automations", "workspaces", "CASCADE"),
        ("token_usage", "workspaces", "CASCADE"),
        ("token_usage", "sessions", "CASCADE"),
    ];

    let db = common::memory_db()?;
    for (child, parent, action) in expected {
        let actual: Vec<(String, String)> = {
            let mut collected = Vec::new();
            db.with_conn(|conn| {
                let mut statement = conn.prepare(&format!("PRAGMA foreign_key_list({child})"))?;
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    collected.push((row.get::<_, String>(2)?, row.get::<_, String>(6)?));
                }
                Ok(())
            })?;
            collected
        };
        assert!(
            actual
                .iter()
                .any(|(table, on_delete)| table == parent && on_delete == action),
            "{child} → {parent} 应当声明 ON DELETE {action}，实际：{actual:?}"
        );
    }

    // repo_connections 刻意不挂外键：账号级配置跨工作区复用。
    let repo_connection_fks: i64 = db.with_conn(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_foreign_key_list('repo_connections')",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })?;
    assert_eq!(repo_connection_fks, 0);
    Ok(())
}
