//! 设置 Schema 与运行期设置快照。
//!
//! `start` / `render` / `dispatch` 帧里的 `settings` 是**唯一真源**：宿主负责
//! 渲染设置页、钳制越界值并持久化。插件侧仍然要把同一份声明再拿一遍，原因有两个：
//!
//! 1. `agents-ui` 要在插件内画设置页（它只认识 [`SettingSpec`]，不认识清单）；
//! 2. daemon 自己在每次使用设置值前必须先夹紧（宿主钳制只是第一道，坏帧不能
//!    把 PTY 尺寸、端口号这类东西带进越界区间）。
//!
//! 这份 Schema **逐条镜像** `plugin.toml` 的 `[[settings]]`（key / label / 类型 /
//! 范围 / 选项 / 默认值）。清单是 `toml` 文件、本 crate 不解析它 —— 手抄一份常量
//! 换来的是「启动不需要读插件包」；一致性由 `tests` 里的 `plugin_manifest_matches_schema`
//! 钉住（它会真的解析 `plugin.toml` 逐项比对）。

use agents_protocol::{SettingField, SettingValue, SettingsValues};
use agents_ui::{option, SettingKind, SettingSpec, ViewSelectOption};

/// 设置键：默认 Agent。
pub const KEY_DEFAULT_AGENT: &str = "default_agent";
/// 设置键：默认工作区。
pub const KEY_DEFAULT_WORKSPACE: &str = "default_workspace";
/// 设置键：最大并发。
pub const KEY_MAX_PARALLEL: &str = "max_parallel";
/// 设置键：本地服务开关。
pub const KEY_ENABLE_LOCAL_SERVER: &str = "enable_local_server";
/// 设置键：本地服务端口。
pub const KEY_LOCAL_SERVER_PORT: &str = "local_server_port";
/// 设置键：任务完成通知。
pub const KEY_ENABLE_NOTIFICATIONS: &str = "enable_notifications";
/// 设置键：代码托管平台。
pub const KEY_GIT_PROVIDER: &str = "git_provider";
/// 设置键：终端 Shell。
pub const KEY_TERMINAL_SHELL: &str = "terminal_shell";

/// 托管的平台选项（与 `plugin.toml` 的 `options` 逐项一致）。
fn git_provider_options() -> Vec<ViewSelectOption> {
    vec![
        option("github", "GitHub"),
        option("gitlab", "GitLab"),
        option("gitea", "Gitea"),
        option("codeberg", "Codeberg"),
    ]
}

/// 设置页 Schema（顺序与 `plugin.toml` 的 `[[settings]]` 一致）。
pub fn schema() -> Vec<SettingSpec> {
    vec![
        SettingSpec::new(KEY_DEFAULT_AGENT, "默认 Agent", SettingKind::Text),
        SettingSpec::new(KEY_DEFAULT_WORKSPACE, "默认工作区", SettingKind::Text),
        SettingSpec::new(
            KEY_MAX_PARALLEL,
            "最大并发任务数",
            SettingKind::Number {
                min: 1.0,
                max: 16.0,
                step: 1.0,
            },
        ),
        SettingSpec::new(
            KEY_ENABLE_LOCAL_SERVER,
            "启用本地 HTTP 服务",
            SettingKind::Bool,
        ),
        SettingSpec::new(
            KEY_LOCAL_SERVER_PORT,
            "本地服务端口",
            SettingKind::Number {
                min: 1024.0,
                max: 65535.0,
                step: 1.0,
            },
        ),
        SettingSpec::new(KEY_ENABLE_NOTIFICATIONS, "任务完成通知", SettingKind::Bool),
        SettingSpec::new(
            KEY_GIT_PROVIDER,
            "代码托管平台",
            SettingKind::Select {
                options: git_provider_options(),
            },
        ),
        SettingSpec::new(KEY_TERMINAL_SHELL, "终端 Shell", SettingKind::Text),
    ]
}

/// 宿主 `SettingField` → `agents-ui::SettingSpec`。
///
/// 类型折叠规则（audit C14）：
/// - `bool` → `Bool`；
/// - `text` / `secret` / `path` → `Text`（UI 只有一种文本框；密钥掩码由宿主
///   设置页负责，插件内嵌设置页不重复实现）；
/// - `select` → `Select`（选项值/文案原样搬）；
/// - `number` → `Number`（min/max/step 原样搬）。
///
/// 这个函数是「清单与插件内嵌设置页不漂移」的机械保证：单测会拿真实的
/// `plugin.toml` 解析出 `PluginManifest`，逐项比对转换结果与 [`schema`]。
pub fn spec_from_field(field: &SettingField) -> SettingSpec {
    match field {
        SettingField::Bool { key, label, .. } => {
            SettingSpec::new(key.clone(), label.clone(), SettingKind::Bool)
        }
        SettingField::Text { key, label, .. }
        | SettingField::Secret { key, label, .. }
        | SettingField::Path { key, label, .. } => {
            SettingSpec::new(key.clone(), label.clone(), SettingKind::Text)
        }
        SettingField::Select {
            key,
            label,
            options,
            ..
        } => SettingSpec::new(
            key.clone(),
            label.clone(),
            SettingKind::Select {
                options: options
                    .iter()
                    .map(|option| ViewSelectOption {
                        value: option.value.clone(),
                        label: option.label.clone(),
                    })
                    .collect(),
            },
        ),
        SettingField::Number {
            key,
            label,
            min,
            max,
            step,
            ..
        } => SettingSpec::new(
            key.clone(),
            label.clone(),
            SettingKind::Number {
                min: *min,
                max: *max,
                step: *step,
            },
        ),
    }
}

/// 清单默认值（缺失键时补上，保证行为与设置页显示一致）。
fn defaults() -> Vec<(&'static str, SettingValue)> {
    vec![
        (
            KEY_DEFAULT_AGENT,
            SettingValue::Text("claude-code".to_string()),
        ),
        (KEY_DEFAULT_WORKSPACE, SettingValue::Text(String::new())),
        (KEY_MAX_PARALLEL, SettingValue::Number(4.0)),
        (KEY_ENABLE_LOCAL_SERVER, SettingValue::Bool(false)),
        (KEY_LOCAL_SERVER_PORT, SettingValue::Number(8790.0)),
        (KEY_ENABLE_NOTIFICATIONS, SettingValue::Bool(true)),
        (KEY_GIT_PROVIDER, SettingValue::Text("github".to_string())),
        (KEY_TERMINAL_SHELL, SettingValue::Text(String::new())),
    ]
}

/// 运行期设置快照。
///
/// 与 [`SettingsValues`] 的区别：这里是**已夹紧、已补默认值**的强类型视图，
/// 业务代码只读这里，不再自己写 `unwrap_or` 和 `clamp`。
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    values: SettingsValues,
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_values(SettingsValues::new())
    }
}

impl Settings {
    /// 用宿主给的快照构造：缺失键补默认值，越界值按 Schema 夹紧。
    pub fn from_values(values: SettingsValues) -> Self {
        let schema = schema();
        let mut merged = SettingsValues::new();
        for (key, default) in defaults() {
            let spec = schema.iter().find(|spec| spec.key == key);
            let raw = values.get(key).cloned().unwrap_or(default);
            let coerced = spec
                .map(|spec| {
                    spec.coerce(raw.clone())
                        .unwrap_or_else(|_| spec.default_value())
                })
                .unwrap_or(raw);
            merged.insert(key, coerced);
        }
        // 未知键（宿主以后新增的设置项）原样保留：插件不认识不等于要丢掉。
        for (key, value) in values.iter() {
            if merged.get(key).is_none() {
                merged.insert(key.clone(), value.clone());
            }
        }
        Self { values: merged }
    }

    /// 底层快照（回推给 UI / 宿主时用）。
    pub fn values(&self) -> &SettingsValues {
        &self.values
    }

    /// 底层快照的可变引用。
    pub fn values_mut(&mut self) -> &mut SettingsValues {
        &mut self.values
    }

    /// 写入一个设置项：按 Schema 校验并夹紧，未知键拒绝。
    pub fn set(&mut self, key: &str, value: SettingValue) -> Result<SettingValue, String> {
        let schema = schema();
        let Some(spec) = schema.iter().find(|spec| spec.key == key) else {
            return Err(format!("未知的设置项 `{key}`"));
        };
        let coerced = spec.coerce(value).map_err(|error| error.to_string())?;
        self.values.insert(key, coerced.clone());
        Ok(coerced)
    }

    /// 默认 Agent（空串回落到内置兜底）。
    pub fn default_agent(&self) -> String {
        let value = self.text(KEY_DEFAULT_AGENT);
        if value.trim().is_empty() {
            agents_ui::DEFAULT_AGENT.to_string()
        } else {
            value
        }
    }

    /// 默认工作区路径（可能为空）。
    pub fn default_workspace(&self) -> String {
        self.text(KEY_DEFAULT_WORKSPACE)
    }

    /// 最大并发（1..=16）。
    pub fn max_parallel(&self) -> usize {
        let value = self.number(KEY_MAX_PARALLEL, 4.0);
        value.clamp(1.0, 16.0).round() as usize
    }

    /// 是否启用本地服务。
    pub fn enable_local_server(&self) -> bool {
        self.boolean(KEY_ENABLE_LOCAL_SERVER, false)
    }

    /// 本地服务端口（1024..=65535）。
    pub fn local_server_port(&self) -> u16 {
        let value = self.number(KEY_LOCAL_SERVER_PORT, 8790.0);
        value.clamp(1024.0, 65535.0).round() as u16
    }

    /// 是否发送任务完成通知。
    pub fn enable_notifications(&self) -> bool {
        self.boolean(KEY_ENABLE_NOTIFICATIONS, true)
    }

    /// 托管平台 id。
    pub fn git_provider(&self) -> String {
        let value = self.text(KEY_GIT_PROVIDER);
        if value.is_empty() {
            "github".to_string()
        } else {
            value
        }
    }

    /// 终端 Shell（空串表示系统默认）。
    pub fn terminal_shell(&self) -> Option<String> {
        let value = self.text(KEY_TERMINAL_SHELL);
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn text(&self, key: &str) -> String {
        self.values
            .get(key)
            .and_then(SettingValue::as_text)
            .unwrap_or_default()
            .to_string()
    }

    fn number(&self, key: &str, fallback: f64) -> f64 {
        self.values
            .get(key)
            .and_then(SettingValue::as_number)
            .filter(|value| value.is_finite())
            .unwrap_or(fallback)
    }

    fn boolean(&self, key: &str, fallback: bool) -> bool {
        self.values
            .get(key)
            .and_then(SettingValue::as_bool)
            .unwrap_or(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用**真实清单**解析出的 `SettingField` 逐项比对 [`schema`]。
    ///
    /// 这是「手抄常量」的代价控制：清单改了而这里没跟上时，测试直接失败，
    /// 而不是等到设置页画出一个不存在的键。同时它也验证了
    /// [`spec_from_field`]（audit C14）的类型折叠规则。
    #[test]
    fn plugin_manifest_matches_schema() -> Result<(), Box<dyn std::error::Error>> {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin.toml"))?;
        let manifest: agents_protocol::PluginManifest = toml::from_str(&text)?;
        let schema = schema();
        assert_eq!(
            manifest.settings.len(),
            schema.len(),
            "plugin.toml 的 [[settings]] 条数与 agents-daemon 的 schema 不一致"
        );
        for (index, field) in manifest.settings.iter().enumerate() {
            let converted = spec_from_field(field);
            assert_eq!(
                converted, schema[index],
                "第 {index} 个设置项的转换结果与 schema 不一致"
            );
        }
        Ok(())
    }

    #[test]
    fn manifest_defaults_match_settings_defaults() -> Result<(), Box<dyn std::error::Error>> {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin.toml"))?;
        let manifest: agents_protocol::PluginManifest = toml::from_str(&text)?;
        let defaults = Settings::default();
        for field in &manifest.settings {
            match field {
                agents_protocol::SettingField::Bool { key, default, .. } => {
                    assert_eq!(
                        defaults.values().get(key).and_then(SettingValue::as_bool),
                        Some(*default),
                        "设置项 `{key}` 的布尔默认值与清单不一致"
                    );
                }
                agents_protocol::SettingField::Text { key, default, .. }
                | agents_protocol::SettingField::Secret { key, default, .. }
                | agents_protocol::SettingField::Path { key, default, .. } => {
                    assert_eq!(
                        defaults.values().get(key).and_then(SettingValue::as_text),
                        Some(default.as_str()),
                        "设置项 `{key}` 的文本默认值与清单不一致"
                    );
                }
                agents_protocol::SettingField::Select { key, default, .. } => {
                    let expected = default.clone().unwrap_or_default();
                    let actual = defaults
                        .values()
                        .get(key)
                        .and_then(SettingValue::as_text)
                        .unwrap_or_default()
                        .to_string();
                    if !expected.is_empty() {
                        assert_eq!(actual, expected, "设置项 `{key}` 的下拉默认值不一致");
                    }
                }
                agents_protocol::SettingField::Number {
                    key, default, min, ..
                } => {
                    let expected = default.unwrap_or(*min);
                    assert_eq!(
                        defaults.values().get(key).and_then(SettingValue::as_number),
                        Some(expected),
                        "设置项 `{key}` 的数值默认值与清单不一致"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn out_of_range_numbers_are_clamped() {
        let mut values = SettingsValues::new();
        values.insert(KEY_MAX_PARALLEL, SettingValue::Number(999.0));
        values.insert(KEY_LOCAL_SERVER_PORT, SettingValue::Number(1.0));
        let settings = Settings::from_values(values);
        assert_eq!(settings.max_parallel(), 16);
        assert_eq!(settings.local_server_port(), 1024);
    }

    #[test]
    fn missing_values_fall_back_to_manifest_defaults() {
        let settings = Settings::default();
        assert_eq!(settings.default_agent(), "claude-code");
        assert_eq!(settings.max_parallel(), 4);
        assert!(!settings.enable_local_server());
        assert_eq!(settings.local_server_port(), 8790);
        assert!(settings.enable_notifications());
        assert_eq!(settings.git_provider(), "github");
        assert!(settings.terminal_shell().is_none());
    }

    #[test]
    fn set_rejects_unknown_keys_and_unknown_options() {
        let mut settings = Settings::default();
        assert!(settings
            .set("nope", SettingValue::Text("x".to_string()))
            .is_err());
        assert!(settings
            .set(
                KEY_GIT_PROVIDER,
                SettingValue::Text("sourcehut".to_string())
            )
            .is_err());
        assert!(settings
            .set(KEY_GIT_PROVIDER, SettingValue::Text("gitlab".to_string()))
            .is_ok());
    }

    #[test]
    fn ui_schema_is_built_from_the_same_options() {
        let schema = schema();
        let provider = schema
            .iter()
            .find(|spec| spec.key == KEY_GIT_PROVIDER)
            .map(|spec| &spec.kind);
        match provider {
            Some(SettingKind::Select { options }) => {
                assert_eq!(options.len(), 4);
                assert_eq!(options[0].value, "github");
            }
            other => panic!("git_provider 必须是 select：{other:?}"),
        }
    }
}
