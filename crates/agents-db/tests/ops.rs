//! 运维相关：在线备份、跨连接并发写、配置类实体 CRUD、模型序列化。

mod common;

use agents_db::{
    CustomAgent, CustomAgentRepo, Db, DbError, McpServer, McpServerRepo, MessageRepo,
    RepoConnection, RepoConnectionRepo, Session, SessionRepo, Skill, SkillRepo, SyncConfig,
    SyncConfigRepo, Workspace, WorkspaceRepo,
};

#[test]
fn backup_to_produces_openable_copy_with_working_fts() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = common::Fixture::file()?;
    let (workspace, session) = common::seed(&fixture.db, "备份会话")?;
    common::insert_message(&fixture.db, &session, "副本里的中文检索也要能用")?;

    let backup_path = fixture.dir().join("backups").join("copy.db");
    fixture.db.backup_to(&backup_path)?;
    assert!(backup_path.exists(), "备份文件应当被创建");

    let copy = Db::open(&backup_path)?;
    // 副本自带 schema_migrations，再迁移一次应当是无操作。
    copy.migrate()?;

    let workspaces = WorkspaceRepo::new(copy.clone());
    assert_eq!(workspaces.count()?, 1);
    assert_eq!(
        workspaces.get(&workspace.id)?.map(|row| row.name),
        Some("示例工作区".to_string())
    );

    let messages = MessageRepo::new(copy.clone());
    let hits = messages.search("中文检索", 10)?;
    assert_eq!(hits.len(), 1, "FTS 索引必须一起进备份");
    assert!(hits[0].snippet.contains("中文检索"));

    let integrity: String = copy.with_conn(|conn| {
        let value: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        Ok(value)
    })?;
    assert_eq!(integrity, "ok");
    Ok(())
}

#[test]
fn two_connections_write_concurrently_without_locked_error(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = common::Fixture::file()?;
    let workspace = Workspace::new("并发", "/tmp/concurrent-writes");
    WorkspaceRepo::new(fixture.db.clone()).insert(&workspace)?;

    let other = Db::open(&fixture.path())?;
    let busy_timeout: i64 = other.with_conn(|conn| {
        let value: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        Ok(value)
    })?;
    assert_eq!(busy_timeout, agents_db::BUSY_TIMEOUT_MS);

    let (sender, receiver) = std::sync::mpsc::channel();
    let writer = fixture.db.clone();
    let workspace_id = workspace.id.clone();
    let handle = std::thread::spawn(move || -> Result<(), DbError> {
        writer.with_tx(|tx| {
            tx.execute(
                "INSERT INTO sessions
                     (id, workspace_id, agent_id, title, status, created_at, updated_at)
                 VALUES ('concurrent-a', ?1, 'claude-code', '先到的写事务', 'running', 1, 1)",
                [workspace_id.as_str()],
            )?;
            sender
                .send(())
                .map_err(|_| DbError::Io(std::io::Error::other("测试信号通道已关闭")))?;
            // 持锁睡一会儿，逼后到的写事务走 busy_timeout 等待路径。
            std::thread::sleep(std::time::Duration::from_millis(250));
            Ok(())
        })
    });

    receiver.recv()?;

    let sessions = SessionRepo::new(other);
    let late = Session::new(workspace.id.clone(), "codex", "后到的写事务");
    sessions.insert(&late)?;

    match handle.join() {
        Ok(result) => result?,
        Err(_) => return Err("写线程 panic".into()),
    }

    assert_eq!(sessions.count()?, 2, "两个写事务都必须提交成功");
    assert!(sessions.get(&late.id)?.is_some(), "后到的写入也必须成功");
    assert!(sessions.get("concurrent-a")?.is_some());
    Ok(())
}

#[test]
fn custom_agent_crud_and_name_lookup() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = CustomAgentRepo::new(db.clone());

    let mut agent = CustomAgent::new("gemini-cli", "gemini");
    agent.args_json = Some(r#"["--acp"]"#.to_string());
    repo.insert(&agent)?;

    assert_eq!(repo.count()?, 1);
    let loaded = repo.get(&agent.id)?.ok_or("自定义 Agent 应当存在")?;
    assert_eq!(loaded, agent);
    assert_eq!(
        repo.get_by_name("gemini-cli")?.map(|row| row.id),
        Some(agent.id.clone())
    );
    assert!(repo.get_by_name("不存在的")?.is_none());
    assert_eq!(repo.list(0, 10)?.len(), 1);

    let mut edited = loaded;
    edited.command = "gemini-next".to_string();
    assert!(repo.update(&edited)?);
    assert!(repo.touch(&edited.id)?);
    assert!(repo.delete(&edited.id)?);
    assert!(repo.get(&edited.id)?.is_none());
    Ok(())
}

#[test]
fn skills_are_unique_per_agent_and_upsert_keeps_id() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = SkillRepo::new(db.clone());

    let mut skill = Skill::new("claude-code", "pdf");
    skill.version = Some("1.0.0".to_string());
    repo.insert(&skill)?;

    common::expect_unique_violation(repo.insert(&Skill::new("claude-code", "pdf")))?;

    // 另一个 Agent 可以装同名 Skill。
    assert!(repo.insert(&Skill::new("codex", "pdf")).is_ok());
    assert!(repo.get_by_agent_name("codex", "pdf")?.is_some());

    let mut upgrade = Skill::new("claude-code", "pdf");
    upgrade.version = Some("2.0.0".to_string());
    upgrade.source = Some("registry".to_string());
    repo.upsert(&upgrade)?;

    let stored = repo
        .get_by_agent_name("claude-code", "pdf")?
        .ok_or("Skill 应当存在")?;
    assert_eq!(stored.id, skill.id, "upsert 必须保留原 id");
    assert_eq!(stored.version.as_deref(), Some("2.0.0"));
    assert_eq!(stored.source.as_deref(), Some("registry"));

    assert!(repo.set_enabled(&stored.id, false)?);
    assert_eq!(repo.get(&stored.id)?.map(|row| row.enabled), Some(false));
    assert_eq!(repo.count_by_agent("claude-code")?, 1);
    assert_eq!(repo.list_by_agent("claude-code", 0, 10)?.len(), 1);
    assert!(repo.delete(&stored.id)?);
    assert!(repo.get(&stored.id)?.is_none());
    Ok(())
}

#[test]
fn mcp_servers_are_unique_per_agent() -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let repo = McpServerRepo::new(db.clone());

    let mut server = McpServer::new("claude-code", "filesystem", "stdio");
    server.command = Some("npx".to_string());
    server.args_json = Some(r#"["-y","@modelcontextprotocol/server-filesystem"]"#.to_string());
    repo.insert(&server)?;

    common::expect_unique_violation(repo.insert(&McpServer::new(
        "claude-code",
        "filesystem",
        "stdio",
    )))?;

    let mut updated = McpServer::new("claude-code", "filesystem", "sse");
    updated.url = Some("http://127.0.0.1:7801/sse".to_string());
    repo.upsert(&updated)?;

    let stored = repo
        .get_by_agent_name("claude-code", "filesystem")?
        .ok_or("MCP Server 应当存在")?;
    assert_eq!(stored.id, server.id);
    assert_eq!(stored.transport, "sse");
    assert_eq!(stored.url.as_deref(), Some("http://127.0.0.1:7801/sse"));

    assert!(repo.set_enabled(&stored.id, false)?);
    assert_eq!(repo.count_by_agent("claude-code")?, 1);
    assert!(repo.delete(&stored.id)?);
    Ok(())
}

#[test]
fn repo_connections_and_sync_configs_are_unique_by_binding(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = common::memory_db()?;
    let connections = RepoConnectionRepo::new(db.clone());
    let syncs = SyncConfigRepo::new(db.clone());

    let mut connection =
        RepoConnection::new("github", "https://github.com", "Lhy723", "melody-alpha");
    connection.token_ref = Some("keychain:github-lhy723".to_string());
    connections.insert(&connection)?;

    common::expect_unique_violation(connections.insert(&RepoConnection::new(
        "github",
        "https://github.com",
        "Lhy723",
        "melody-alpha",
    )))?;

    assert_eq!(
        connections
            .get_by_binding("github", "https://github.com", "Lhy723", "melody-alpha")?
            .map(|row| row.id),
        Some(connection.id.clone())
    );
    assert_eq!(connections.list(0, 10)?.len(), 1);
    assert!(connections.delete(&connection.id)?);
    assert_eq!(connections.count()?, 0);

    let mut config = SyncConfig::new("webdav", "https://dav.example.com/agents");
    config.username = Some("lhy".to_string());
    config.secret_ref = Some("keychain:webdav-lhy".to_string());
    syncs.insert(&config)?;

    common::expect_unique_violation(
        syncs.insert(&SyncConfig::new("webdav", "https://dav.example.com/agents")),
    )?;

    assert!(syncs.mark_synced(&config.id, 1_700_000_000_000)?);
    let stored = syncs.get(&config.id)?.ok_or("同步配置应当存在")?;
    assert_eq!(stored.last_sync_at, Some(1_700_000_000_000));
    assert_eq!(
        syncs
            .get_by_provider_url("webdav", "https://dav.example.com/agents")?
            .map(|row| row.id),
        Some(config.id.clone())
    );
    assert_eq!(syncs.count()?, 1);
    Ok(())
}

#[test]
fn domain_models_serialize_to_snake_case_json() -> Result<(), Box<dyn std::error::Error>> {
    let session = Session::new("ws-1", "claude-code", "标题");
    let value = serde_json::to_value(&session)?;
    assert_eq!(value["status"], "idle");
    assert_eq!(value["workspace_id"], "ws-1");
    assert!(value.get("created_at").is_some());

    let role = serde_json::to_value(agents_db::MessageRole::Assistant)?;
    assert_eq!(role, "assistant");
    let status = serde_json::to_value(agents_db::TodoStatus::Queued)?;
    assert_eq!(status, "queued");
    Ok(())
}
