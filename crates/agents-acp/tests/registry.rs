//! Agent 预设注册表测试。

use std::error::Error;

use agents_acp::{AgentRegistry, CustomAgentSpec, Distribution, DistributionKind};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn builtin_registry_covers_twenty_presets_with_unique_ids() -> TestResult {
    let registry = AgentRegistry::builtin();
    assert!(
        registry.len() >= 20,
        "预设必须 ≥20 个，实际 {}",
        registry.len()
    );
    let mut ids = std::collections::HashSet::new();
    for preset in registry.list() {
        assert!(ids.insert(preset.id.clone()), "id 重复：{}", preset.id);
        assert!(!preset.name.trim().is_empty());
        assert!(!preset.description.trim().is_empty());
        assert!(
            !preset.launch_command().program.trim().is_empty(),
            "{} 没有启动命令",
            preset.id
        );
        assert!(!preset.website.trim().is_empty(), "{} 缺少官网", preset.id);
        assert!(!preset.docs_url.trim().is_empty(), "{} 缺少文档", preset.id);
    }
    Ok(())
}

#[test]
fn presets_cover_all_distribution_kinds() -> TestResult {
    let registry = AgentRegistry::builtin();
    let kinds: std::collections::HashSet<DistributionKind> = registry
        .list()
        .iter()
        .map(|preset| preset.distribution.kind)
        .collect();
    assert!(kinds.contains(&DistributionKind::Npx));
    assert!(kinds.contains(&DistributionKind::Uvx));
    assert!(kinds.contains(&DistributionKind::Binary));
    Ok(())
}

#[test]
fn commands_are_not_reskinned() -> TestResult {
    let registry = AgentRegistry::builtin();
    let mut signatures = std::collections::HashSet::new();
    for preset in registry.list() {
        let command = preset.launch_command();
        let signature = format!("{} {:?}", command.program, command.args);
        assert!(
            signatures.insert(signature.clone()),
            "两条预设定命令行完全相同：{signature}"
        );
    }
    Ok(())
}

#[test]
fn resolves_ids_case_insensitively_and_reports_unknown() -> TestResult {
    let registry = AgentRegistry::builtin();
    assert!(registry.resolve("claude-code").is_some());
    assert!(registry.resolve("Claude-Code").is_some());
    assert!(registry.resolve("  claude-code  ").is_some());
    assert!(registry.resolve("no-such-agent").is_none());
    assert!(registry.require("no-such-agent").is_err());
    Ok(())
}

#[test]
fn custom_agent_overrides_and_can_be_removed() -> TestResult {
    let mut registry = AgentRegistry::builtin();
    let before = registry.len();
    let spec = CustomAgentSpec {
        id: "claude-code".to_string(),
        name: "内网 Claude".to_string(),
        description: "公司代理".to_string(),
        command: "/opt/claude/claude-acp".to_string(),
        args: vec!["--profile".to_string(), "corp".to_string()],
        ..CustomAgentSpec::default()
    };
    let preset = registry.register_custom(spec)?;
    assert_eq!(preset.command, "/opt/claude/claude-acp");
    assert_eq!(registry.len(), before, "覆写不应新增条目");

    let launch = registry.require("claude-code")?.launch_command();
    assert_eq!(launch.program, "/opt/claude/claude-acp");
    assert_eq!(launch.args, vec!["--profile", "corp"]);

    assert!(registry.remove("claude-code"));
    assert!(registry.resolve("claude-code").is_none());
    assert!(!registry.remove("claude-code"));
    Ok(())
}

#[test]
fn custom_agent_json_roundtrip_ignores_unknown_fields() -> TestResult {
    let value = serde_json::json!({
        "id": "corp-agent",
        "name": "公司 Agent",
        "command": "corp-acp",
        "args": ["--acp"],
        "env": { "CORP_TOKEN": "x" },
        "distribution": { "type": "npx", "package": "@corp/agent", "unknown": 1 },
        "future_field": { "nested": true }
    });
    let spec = CustomAgentSpec::from_json(&value)?;
    let preset = spec.into_preset()?;
    assert_eq!(preset.id, "corp-agent");
    assert_eq!(preset.env.get("CORP_TOKEN").map(String::as_str), Some("x"));
    assert_eq!(preset.distribution.kind, DistributionKind::Npx);
    assert_eq!(preset.distribution.package, "@corp/agent");
    Ok(())
}

#[test]
fn custom_agent_without_command_or_distribution_is_rejected() -> TestResult {
    let spec = CustomAgentSpec {
        id: "empty".to_string(),
        name: "空".to_string(),
        ..CustomAgentSpec::default()
    };
    assert!(spec.into_preset().is_err());

    let bad_id = CustomAgentSpec {
        id: "Bad ID".to_string(),
        name: "x".to_string(),
        command: "x".to_string(),
        ..CustomAgentSpec::default()
    };
    assert!(bad_id.into_preset().is_err());
    Ok(())
}

#[test]
fn distribution_json_variants_parse() -> TestResult {
    let npx = Distribution::from_json(&serde_json::json!({
        "distribution": { "type": "npx", "package": "@zed-industries/codex-acp", "version": "0.2.0" }
    }))?;
    assert_eq!(npx.kind, DistributionKind::Npx);
    assert_eq!(
        npx.launch_command().args,
        vec!["-y", "@zed-industries/codex-acp@0.2.0"]
    );

    let uvx = Distribution::from_json(&serde_json::json!({
        "type": "uvx", "package": "openhands-ai", "args": ["--from", "openhands-ai"]
    }))?;
    assert_eq!(uvx.kind, DistributionKind::Uvx);
    assert_eq!(uvx.launch_command().program, "uvx");

    let binary = Distribution::from_json(&serde_json::json!({
        "distribution": { "type": "binary", "package": "gemini" }
    }))?;
    assert_eq!(binary.launch_command().program, "gemini");

    assert!(
        Distribution::from_json(&serde_json::json!({ "type": "apt", "package": "x" })).is_err()
    );
    assert!(Distribution::from_json(&serde_json::json!({ "type": "npx" })).is_err());
    Ok(())
}

#[test]
fn install_hint_mentions_the_package() -> TestResult {
    let registry = AgentRegistry::builtin();
    let preset = registry.require("claude-code")?;
    let hint = preset.install_hint();
    assert!(hint.contains("npx"));
    assert!(hint.contains("claude-code-acp"));
    Ok(())
}
