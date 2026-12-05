//! 根清单 `plugin.toml` 必须能被宿主**原样**接受。
//!
//! 这是清单的唯一自动化闸门：用 `toml` 按宿主真实结构反序列化成
//! `melody_plugin_api::PluginManifest`，再跑宿主自己的 `validate()`。
//! 任何字段名写错、域名不合法、入口不是安全相对路径，都会在这里红。

use agents_protocol::{
    is_valid_http_domain, PluginManifest, RuntimeTier, SettingValue, PLUGIN_ID, PROTOCOL_VERSION,
};

/// 根清单原文（编译期嵌入：改 plugin.toml 必然触发重新编译与重跑）。
const MANIFEST_TEXT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin.toml"));

/// 解析并校验根清单。
fn manifest() -> Result<PluginManifest, Box<dyn std::error::Error>> {
    let manifest: PluginManifest = toml::from_str(MANIFEST_TEXT)?;
    manifest.validate()?;
    Ok(manifest)
}

#[test]
fn manifest_matches_the_host_contract() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = manifest()?;

    assert_eq!(manifest.id, PLUGIN_ID);
    assert_eq!(manifest.runtime_tier, RuntimeTier::Sidecar);
    assert!(!manifest.name.trim().is_empty());
    assert!(!manifest.description.trim().is_empty());
    // 版本在本 crate、Cargo.toml 与 plugin.toml 之间必须一致（打包脚本也查一遍）。
    assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));

    assert_eq!(manifest.navigation.icon, "bot");
    assert_eq!(manifest.navigation.label, "智能体");
    assert_eq!(manifest.navigation.order, 10);
    Ok(())
}

#[test]
fn http_domains_are_explicit_and_valid() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = manifest()?;
    let mut domains = manifest.permissions.http_domains.clone();

    assert!(!domains.is_empty(), "必须显式声明需要的域名");
    for domain in &domains {
        // `*` 这种全通配会被宿主拒绝，也是安全红线：绝不允许出现。
        assert_ne!(domain, "*", "http_domains 不得使用全通配 `*`");
        assert!(is_valid_http_domain(domain), "域名非法：`{domain}`");
    }

    // 域名集合本身就是契约：少一个会让功能静默失败，多一个则是越权。
    // 仓库面板四个平台 + Release/raw 下载 + 官方 MCP Registry；IM 渠道本版明确
    // 不做（2026-12-05 决定）：IM 渠道模块已删除，域名白名单里不保留任何
    // Telegram / 飞书 / 企业微信入口，所以
    // 清单里不声明三家域名。
    let mut expected = vec![
        "*.githubusercontent.com",
        "api.github.com",
        "codeberg.org",
        "gitea.com",
        "github.com",
        "gitlab.com",
        "registry.modelcontextprotocol.io",
    ];
    assert_eq!(domains.len(), 7, "http_domains 必须恰好 7 条");
    domains.sort();
    expected.sort_unstable();
    assert_eq!(domains, expected);
    Ok(())
}

#[test]
fn sidecar_entries_cover_both_platforms_and_entry_is_consistent(
) -> Result<(), Box<dyn std::error::Error>> {
    let manifest = manifest()?;

    let macos = manifest
        .sidecar_entries
        .get("macos-aarch64")
        .ok_or("缺少 macos-aarch64 旁路入口")?;
    let windows = manifest
        .sidecar_entries
        .get("windows-x86_64")
        .ok_or("缺少 windows-x86_64 旁路入口")?;

    assert_eq!(manifest.sidecar_entries.len(), 2, "只声明两个目标平台");
    assert_eq!(macos, "bin/melody-agents-macos-aarch64");
    assert_eq!(windows, "bin/melody-agents-windows-x86_64.exe");
    // `entry` 是平台键未命中时的回退路径：在当前发布形态下它必须就是 macOS 入口，
    // 否则安装器会在「缺平台键」的分支里找不到文件。
    assert_eq!(manifest.entry, *macos);
    assert!(
        manifest.entry.starts_with("bin/"),
        "入口必须在包内 bin/ 目录下"
    );
    Ok(())
}

#[test]
fn permissions_are_declared_explicitly() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = manifest()?;
    let permissions = &manifest.permissions;

    // sidecar 需要的能力：读写授权目录、通知、子进程、PTY、开机自启守护、
    // 本地端口与系统自动化。少一项都会在运行期被宿主拒绝；`kv` 已移除
    // （全仓没有 `host:kv` 调用，声明了也只是一个空授权）。
    assert!(permissions.fs_read);
    assert!(permissions.fs_write);
    assert!(permissions.notifications);
    assert!(permissions.process_exec);
    assert!(permissions.pty);
    assert!(permissions.background_daemon);
    assert!(permissions.local_server);
    assert!(permissions.os_automation);
    // 不主动调用别的插件：白名单留空。
    assert!(permissions.bus_invoke.is_empty());
    Ok(())
}

#[test]
fn settings_schema_builds_and_exposes_the_expected_keys() -> Result<(), Box<dyn std::error::Error>>
{
    let manifest = manifest()?;
    let schema = manifest.settings_schema()?;

    let mut keys: Vec<&str> = schema.fields().iter().map(|field| field.key()).collect();
    keys.sort_unstable();
    let mut expected = vec![
        "default_agent",
        "default_workspace",
        "enable_local_server",
        "enable_notifications",
        "git_provider",
        "local_server_port",
        "max_parallel",
        "terminal_shell",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);

    // 默认值必须能直接喂给 daemon：类型错了宿主会静默回退，daemon 就永远读不到设置。
    let defaults = schema.defaults();
    match defaults.get("max_parallel") {
        Some(SettingValue::Number(value)) => assert!((*value - 4.0).abs() < f64::EPSILON),
        other => panic!("max_parallel 默认值必须是数字 4，实际：{other:?}"),
    }
    match defaults.get("enable_local_server") {
        Some(SettingValue::Bool(value)) => assert!(!value),
        other => panic!("enable_local_server 默认值必须是 false，实际：{other:?}"),
    }
    match defaults.get("default_agent") {
        Some(SettingValue::Text(value)) => assert_eq!(value, "claude-code"),
        other => panic!("default_agent 默认值必须是文本，实际：{other:?}"),
    }
    match defaults.get("git_provider") {
        Some(SettingValue::Text(value)) => assert_eq!(value, "github"),
        other => panic!("git_provider 默认值必须是选项之一，实际：{other:?}"),
    }
    Ok(())
}

#[test]
fn protocol_version_is_the_one_this_crate_was_built_against() {
    // 宿主升协议时这里会红：必须回来重新核对帧字段，而不是让 sidecar 静默半残。
    assert_eq!(PROTOCOL_VERSION, 1);
}
