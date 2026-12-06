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
use agents_ui::{SettingKind, SettingSpec, ViewSelectOption};

/// 设置键：默认 Agent。
pub const KEY_DEFAULT_AGENT: &str = "default_agent";
/// 插件私有设置键：默认工作区。
///
/// 从 Wave 3 起不再声明在 `plugin.toml` 的 `[[settings]]` 里：宿主设置页不再
/// 渲染它，值只存在插件私有 `settings.json`。启动时会做一次性迁移，把旧版宿主
/// 传下来的值搬进私有文件，绝不丢用户配置。
pub const KEY_DEFAULT_WORKSPACE: &str = "default_workspace";
/// 插件私有设置键：最大并发任务数。
pub const KEY_MAX_PARALLEL: &str = "max_parallel";
/// 设置键：本地服务开关。
pub const KEY_ENABLE_LOCAL_SERVER: &str = "enable_local_server";
/// 设置键：本地服务端口。
pub const KEY_LOCAL_SERVER_PORT: &str = "local_server_port";
/// 设置键：任务完成通知。
pub const KEY_ENABLE_NOTIFICATIONS: &str = "enable_notifications";
/// 设置键：终端 Shell。
pub const KEY_TERMINAL_SHELL: &str = "terminal_shell";

/// 插件私有设置键：看板列数。
///
/// 它**不在** `plugin.toml` 的 `[[settings]]` 里（宿主设置页没有这一项，列数由
/// 看板自己的下拉改变），但需要跨重启记住，所以和整份设置一起写进
/// `$CONFIG_DIR/settings.json`，并在启动时注入回设置快照。
pub const KEY_BOARD_COLUMNS: &str = "board_columns";

/// 插件私有设置键：委托嵌套深度上限。
///
/// 与 [`KEY_BOARD_COLUMNS`] 一样**不在** `plugin.toml` 的 `[[settings]]` 里：
/// 宿主设置页没有这一项，值来自 `settings.json`；缺失时按默认 2 层、夹紧到
/// 1..=8。委托深度只影响桥接入口（有 `parent_task_id` 的任务），UI 直发的
/// 委托永远是第 0 层。
pub const KEY_MAX_DELEGATION_DEPTH: &str = "max_delegation_depth";

/// 一次性迁移标记：宿主旧设置里的插件私有键已经搬进 `settings.json`。
pub const KEY_LEGACY_MIGRATED: &str = "legacy_host_settings_migrated";

/// 旧版由宿主托管、现已迁入插件私有文件的两个键。
///
/// `git_provider` 曾经也在这份清单里，但仓库连接早已迁到 SQLite 独立管理，
/// 没有任何生产消费者；保留它只会在设置页留下一个无效控件。
pub const LEGACY_HOST_KEYS: [&str; 2] = [KEY_DEFAULT_WORKSPACE, KEY_MAX_PARALLEL];

/// 插件持久化的设置文件名。
pub const SETTINGS_FILE: &str = "settings.json";

/// 设置文件路径。
pub fn settings_path(config_dir: &std::path::Path) -> std::path::PathBuf {
    config_dir.join(SETTINGS_FILE)
}

/// 宿主旧版插件设置文件路径：`<config_root>/plugins/<plugin_id>/settings.json`。
///
/// 宿主在启动时会把 `SettingsSchema::merge` 应用到清单上；从 `plugin.toml`
/// 移除的旧键会在这一步被丢掉，因此迁移必须能直接读到宿主落盘的那份文件。
pub fn host_plugin_settings_path(
    config_dir: &std::path::Path,
    plugin_id: &str,
) -> std::path::PathBuf {
    config_dir
        .join("plugins")
        .join(plugin_id)
        .join(SETTINGS_FILE)
}

/// 读宿主旧版插件设置文件；不存在 / 坏 JSON 时返回空表。
pub fn load_host_plugin_settings(config_dir: &std::path::Path, plugin_id: &str) -> SettingsValues {
    let path = host_plugin_settings_path(config_dir, plugin_id);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return SettingsValues::new();
    };
    match serde_json::from_str::<SettingsValues>(&text) {
        Ok(values) => values,
        Err(error) => {
            eprintln!(
                "melody.agents：宿主旧设置文件 {} 无法解析，跳过文件迁移：{error}",
                path.display()
            );
            SettingsValues::new()
        }
    }
}

/// 看起来像密钥的键名（绝不写入 `settings.json`）。
///
/// 插件的设置 Schema 目前没有 `secret` 类型的项，但「以后新增一个」不该以
/// 泄露为代价才发现：这一层用最保守的命名匹配挡住明显的密钥键。
fn looks_like_secret_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "api_key",
        "apikey",
        "passphrase",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

/// 读插件持久化的设置（文件不存在 / 坏 JSON 时返回空表）。
///
/// 坏文件只影响「记住的值」，不影响启动：调用方拿空表和宿主值合并即可。
pub fn load_persisted(config_dir: &std::path::Path) -> SettingsValues {
    let path = settings_path(config_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return SettingsValues::new();
    };
    match serde_json::from_str::<SettingsValues>(&text) {
        Ok(values) => values,
        Err(error) => {
            eprintln!(
                "melody.agents：设置文件 {} 无法解析，按空设置继续：{error}",
                path.display()
            );
            SettingsValues::new()
        }
    }
}

/// 原子写插件设置（先写临时文件再 rename）。
///
/// 返回错误时调用方只需要提示用户，内存里的值已经是新的 —— 「设置生效了但
/// 没记住」比「设置没生效」好排查得多。
pub fn save_persisted(config_dir: &std::path::Path, values: &SettingsValues) -> Result<(), String> {
    let mut safe = SettingsValues::new();
    for (key, value) in values.iter() {
        // 宿主托管的键由宿主自己持久化：写进插件私有文件只会制造第二个真源。
        if is_host_key(key) || looks_like_secret_key(key) {
            continue;
        }
        safe.insert(key.clone(), value.clone());
    }
    let encoded = serde_json::to_vec_pretty(&safe).map_err(|error| error.to_string())?;
    let path = settings_path(config_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, encoded).map_err(|error| error.to_string())?;
    // Windows 的 rename 不能覆盖已存在的目标。
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&temporary, &path).map_err(|error| error.to_string())
}

/// 一次性迁移的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyMigration {
    /// 真正写进 `settings.json` 的键（用于提示用户）。
    pub migrated: Vec<String>,
    /// 已经迁移过、这次什么都没做。
    pub already_migrated: bool,
}

/// 把旧版宿主设置里的插件私有键一次性搬进 `settings.json`。
///
/// 规则（无损优先）：
/// - 优先读宿主落盘的 `<config_root>/plugins/<plugin_id>/settings.json`：
///   从 `plugin.toml` 删除的键不会出现在 `start` 帧里，只读快照会漏数据；
/// - 文件里没有时再用 `start` 帧的旧快照兜底；
/// - 私有文件里已经有该键的值时**不覆盖**：文件是用户后来在插件设置页改的，
///   宿主的旧快照更旧；
/// - 值非空、且不是 Schema 默认值才搬（默认值不算用户配置）；
/// - 搬完写标记 [`KEY_LEGACY_MIGRATED`]，之后启动不再重复扫描；
/// - 两边都没有旧键时不动标记：老版本升级路径可能晚一轮才把旧值送进来。
pub fn migrate_legacy_host_settings(
    config_dir: &std::path::Path,
    plugin_id: &str,
    host: &SettingsValues,
) -> LegacyMigration {
    let mut persisted = load_persisted(config_dir);
    if persisted
        .get(KEY_LEGACY_MIGRATED)
        .and_then(SettingValue::as_bool)
        .unwrap_or(false)
    {
        return LegacyMigration {
            migrated: Vec::new(),
            already_migrated: true,
        };
    }
    let legacy_host_file = load_host_plugin_settings(config_dir, plugin_id);
    let private_defaults = private_defaults();
    let explicit = |value: &SettingValue, key: &str| {
        !value_is_empty(value)
            && !private_defaults
                .iter()
                .find(|(name, _)| *name == key)
                .is_some_and(|(_, default)| value == default)
    };
    let mut migrated = Vec::new();
    for key in LEGACY_HOST_KEYS {
        // 宿主文件是最接近用户真实配置的来源：`start` 快照会丢已删除的键。
        let value = legacy_host_file
            .get(key)
            .filter(|value| explicit(value, key))
            .or_else(|| host.get(key).filter(|value| explicit(value, key)))
            .cloned();
        let Some(value) = value else {
            continue;
        };
        if persisted
            .get(key)
            .is_some_and(|existing| !value_is_empty(existing))
        {
            continue;
        }
        persisted.insert(key.to_string(), value);
        migrated.push(key.to_string());
    }
    if migrated.is_empty() {
        return LegacyMigration::default();
    }
    persisted.insert(KEY_LEGACY_MIGRATED.to_string(), SettingValue::Bool(true));
    // 写失败时内存合并仍会用到宿主旧值（`from_host_and_persisted` 兜底），
    // 下次启动还会再试一次迁移，因此这里只报告、不 panic。
    if let Err(error) = save_persisted(config_dir, &persisted) {
        eprintln!("melody.agents：迁移旧设置失败：{error}");
    }
    LegacyMigration {
        migrated,
        already_migrated: false,
    }
}

/// `SettingValue` 是否为空值（空文本 / 没有数字）。
fn value_is_empty(value: &SettingValue) -> bool {
    match value {
        SettingValue::Text(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// headless（Docker）模式的初始设置快照。
///
/// 没有宿主推 `start` 帧，因此这里给出一份「打开本地服务」的默认值：容器里唯一
/// 有意义的入口就是 HTTP API，服务关着等于部署完什么也做不了。端口默认取
/// `AGENTS_SERVER_PORT`（缺省 8790），token 由服务自己生成或读
/// `AGENTS_SERVER_TOKEN`。
pub fn headless_settings() -> SettingsValues {
    let mut values = SettingsValues::new();
    for (key, value) in defaults() {
        values.insert(key.to_string(), value);
    }
    values.insert(
        KEY_ENABLE_LOCAL_SERVER.to_string(),
        SettingValue::Bool(true),
    );
    let port = std::env::var("AGENTS_SERVER_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|port| *port >= 1024)
        .unwrap_or(8790);
    values.insert(
        KEY_LOCAL_SERVER_PORT.to_string(),
        SettingValue::Number(f64::from(port)),
    );
    values
}

/// 宿主设置页 Schema（顺序与 `plugin.toml` 的 `[[settings]]` 一致）。
///
/// 只有宿主托管的 5 项策略/边界配置。纯插件域配置见 [`private_schema`]。
pub fn schema() -> Vec<SettingSpec> {
    vec![
        SettingSpec::new(KEY_DEFAULT_AGENT, "默认 Agent", SettingKind::Text),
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
        SettingSpec::new(KEY_TERMINAL_SHELL, "终端 Shell", SettingKind::Text),
    ]
}

/// 插件私有设置 Schema（宿主设置页不渲染，只存在 `settings.json`）。
///
/// 与 [`schema`] 的区别是「谁来管」：这几项由插件自己的设置页编辑，改完立即
/// 落盘；宿主再发整份设置快照也不会覆盖它们。
pub fn private_schema() -> Vec<SettingSpec> {
    vec![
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
            KEY_BOARD_COLUMNS,
            "看板列数",
            SettingKind::Number {
                min: 2.0,
                max: 4.0,
                step: 1.0,
            },
        ),
        SettingSpec::new(
            KEY_MAX_DELEGATION_DEPTH,
            "最大委托深度",
            SettingKind::Number {
                min: 1.0,
                max: 8.0,
                step: 1.0,
            },
        ),
    ]
}

/// 某个键是否由宿主托管（不在插件私有文件里持久化）。
pub fn is_host_key(key: &str) -> bool {
    schema().iter().any(|spec| spec.key == key)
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

/// 宿主托管设置的清单默认值（缺失键时补上）。
fn defaults() -> Vec<(&'static str, SettingValue)> {
    vec![
        (
            KEY_DEFAULT_AGENT,
            SettingValue::Text("claude-code".to_string()),
        ),
        (KEY_ENABLE_LOCAL_SERVER, SettingValue::Bool(false)),
        (KEY_LOCAL_SERVER_PORT, SettingValue::Number(8790.0)),
        (KEY_ENABLE_NOTIFICATIONS, SettingValue::Bool(true)),
        (KEY_TERMINAL_SHELL, SettingValue::Text(String::new())),
    ]
}

/// 插件私有设置的默认值。
fn private_defaults() -> Vec<(&'static str, SettingValue)> {
    vec![
        (KEY_DEFAULT_WORKSPACE, SettingValue::Text(String::new())),
        (KEY_MAX_PARALLEL, SettingValue::Number(4.0)),
        (
            KEY_BOARD_COLUMNS,
            SettingValue::Number(agents_ui::DEFAULT_BOARD_COLUMNS as f64),
        ),
        (KEY_MAX_DELEGATION_DEPTH, SettingValue::Number(2.0)),
    ]
}

/// 所有设置键的默认值（宿主 + 私有），按 Schema 顺序。
fn all_defaults() -> Vec<(&'static str, SettingValue)> {
    let mut all = defaults();
    all.extend(private_defaults());
    all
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
        let host_schema = schema();
        let private_schema = private_schema();
        let mut merged = SettingsValues::new();
        for (key, default) in all_defaults() {
            let spec = host_schema
                .iter()
                .chain(private_schema.iter())
                .find(|spec| spec.key == key);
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

    /// 用「宿主快照 + 插件持久化值」构造。
    ///
    /// 设置只有一份真源，两类键的裁决不同：
    ///
    /// - **宿主托管的 5 项**：以 Schema 默认值为底，宿主显式值（与默认值不同）
    ///   覆盖持久化值，否则沿用持久化值。宿主总是把整份快照发过来，全量覆盖会让
    ///   插件刚保存的值在下次启动时被宿主那份「从没改过」的默认值冲掉。
    /// - **插件私有的 3 项**：`settings.json` 是唯一真源，持久化值优先；只有文件
    ///   里没有时才用宿主旧值兜底（一次性迁移写入文件失败时也不丢配置）。
    ///
    /// 未知键（两边都可能带）原样保留：插件不认识不等于要丢掉。
    pub fn from_host_and_persisted(host: SettingsValues, persisted: SettingsValues) -> Self {
        let host_schema = schema();
        let private_schema = private_schema();
        let mut merged = SettingsValues::new();
        for (key, default) in defaults() {
            let spec = host_schema.iter().find(|spec| spec.key == key);
            let persisted_value = persisted.get(key).cloned();
            let host_value = host.get(key).cloned();
            let chosen = match (host_value, persisted_value) {
                (Some(host_value), Some(persisted_value)) => {
                    let host_is_explicit = spec
                        .map(|spec| host_value != spec.default_value())
                        .unwrap_or(true);
                    if host_is_explicit {
                        host_value
                    } else {
                        persisted_value
                    }
                }
                (Some(host_value), None) => host_value,
                (None, Some(persisted_value)) => persisted_value,
                (None, None) => default,
            };
            let coerced = spec
                .map(|spec| {
                    spec.coerce(chosen.clone())
                        .unwrap_or_else(|_| spec.default_value())
                })
                .unwrap_or(chosen);
            merged.insert(key, coerced);
        }
        for (key, default) in private_defaults() {
            let spec = private_schema.iter().find(|spec| spec.key == key);
            let chosen = persisted
                .get(key)
                .cloned()
                .or_else(|| host.get(key).cloned())
                .unwrap_or(default);
            let coerced = spec
                .map(|spec| {
                    spec.coerce(chosen.clone())
                        .unwrap_or_else(|_| spec.default_value())
                })
                .unwrap_or(chosen);
            merged.insert(key, coerced);
        }
        for (key, value) in persisted.iter().chain(host.iter()) {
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

    /// 写入一个插件私有键（不经过 Schema 校验，值必须已经是标量）。
    pub fn insert_extra(&mut self, key: &str, value: SettingValue) {
        self.values.insert(key, value);
    }

    /// 读一个数值型的插件私有键。
    pub fn extra_number(&self, key: &str) -> Option<f64> {
        self.values
            .get(key)
            .and_then(SettingValue::as_number)
            .filter(|value| value.is_finite())
    }

    /// 看板列数（2..=4，默认 3）。
    pub fn board_columns(&self) -> u8 {
        self.extra_number(KEY_BOARD_COLUMNS)
            .map(|value| value.round().clamp(2.0, 4.0) as u8)
            .unwrap_or(agents_ui::DEFAULT_BOARD_COLUMNS)
    }

    /// 底层快照的可变引用。
    pub fn values_mut(&mut self) -> &mut SettingsValues {
        &mut self.values
    }

    /// 写入一个宿主托管设置项：按 Schema 校验并夹紧，未知键拒绝。
    pub fn set(&mut self, key: &str, value: SettingValue) -> Result<SettingValue, String> {
        let schema = schema();
        let Some(spec) = schema.iter().find(|spec| spec.key == key) else {
            return Err(format!("未知的设置项 `{key}`"));
        };
        let coerced = spec.coerce(value).map_err(|error| error.to_string())?;
        self.values.insert(key, coerced.clone());
        Ok(coerced)
    }

    /// 写入一个插件私有设置项：按私有 Schema 校验并夹紧，未知键拒绝。
    pub fn set_private(&mut self, key: &str, value: SettingValue) -> Result<SettingValue, String> {
        let schema = private_schema();
        let Some(spec) = schema.iter().find(|spec| spec.key == key) else {
            return Err(format!("未知的插件设置项 `{key}`"));
        };
        let coerced = spec.coerce(value).map_err(|error| error.to_string())?;
        self.values.insert(key, coerced.clone());
        Ok(coerced)
    }

    /// 键是否属于插件私有设置。
    pub fn is_private_key(key: &str) -> bool {
        private_schema().iter().any(|spec| spec.key == key)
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

    /// 委托嵌套深度上限（1..=8，默认 2）。
    ///
    /// 插件私有设置，不在宿主 Schema 里；没有持久化值时按 2 层。上限的作用是
    /// 防止「一个委托再委托」指数级拉起子进程。
    pub fn max_delegation_depth(&self) -> u8 {
        let value = self.number(KEY_MAX_DELEGATION_DEPTH, 2.0);
        value.clamp(1.0, 8.0).round() as u8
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
    fn headless_settings_enable_the_http_api() {
        let settings = headless_settings();
        assert_eq!(
            settings
                .get(KEY_ENABLE_LOCAL_SERVER)
                .and_then(SettingValue::as_bool),
            Some(true),
            "headless 部署里 HTTP API 是唯一入口，必须默认打开"
        );
        let port = settings
            .get(KEY_LOCAL_SERVER_PORT)
            .and_then(SettingValue::as_number)
            .unwrap_or(0.0);
        assert!(
            (1024.0..=65535.0).contains(&port),
            "端口要落在合法区间：{port}"
        );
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
        // 插件私有设置：不在 Schema 里，也要按同一套夹紧规则处理。
        values.insert(KEY_MAX_DELEGATION_DEPTH, SettingValue::Number(999.0));
        let settings = Settings::from_values(values);
        assert_eq!(settings.max_parallel(), 16);
        assert_eq!(settings.local_server_port(), 1024);
        assert_eq!(settings.max_delegation_depth(), 8, "深度上限是 1..=8");
    }

    #[test]
    fn missing_values_fall_back_to_manifest_defaults() {
        let settings = Settings::default();
        assert_eq!(settings.default_agent(), "claude-code");
        assert_eq!(settings.max_parallel(), 4);
        assert_eq!(settings.max_delegation_depth(), 2, "默认允许一层嵌套");
        assert!(!settings.enable_local_server());
        assert_eq!(settings.local_server_port(), 8790);
        assert!(settings.enable_notifications());
        assert!(settings.terminal_shell().is_none());
    }

    #[test]
    fn set_rejects_unknown_keys_and_unknown_options() {
        let mut settings = Settings::default();
        assert!(settings
            .set("nope", SettingValue::Text("x".to_string()))
            .is_err());
        assert!(settings
            .set_private("nope", SettingValue::Text("x".to_string()))
            .is_err());
        assert!(settings
            .set_private(KEY_MAX_PARALLEL, SettingValue::Number(6.0))
            .is_ok());
        assert_eq!(settings.max_parallel(), 6);
    }

    #[test]
    fn persisted_settings_never_write_secret_like_keys() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut values = SettingsValues::new();
        values.insert(KEY_MAX_PARALLEL, SettingValue::Number(6.0));
        values.insert("github_token", SettingValue::Text("ghp_secret".to_string()));
        values.insert("webdav_password", SettingValue::Text("hunter2".to_string()));
        save_persisted(dir.path(), &values)?;
        let text = std::fs::read_to_string(settings_path(dir.path()))?;
        assert!(!text.contains("ghp_secret"), "密钥不能落盘：{text}");
        assert!(!text.contains("hunter2"), "口令不能落盘：{text}");
        assert!(text.contains("max_parallel"), "普通设置要保留：{text}");

        let loaded = load_persisted(dir.path());
        assert!(loaded.get("github_token").is_none());
        assert_eq!(
            loaded
                .get(KEY_MAX_PARALLEL)
                .and_then(SettingValue::as_number),
            Some(6.0)
        );
        Ok(())
    }

    #[test]
    fn missing_or_broken_settings_file_falls_back_to_empty(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        assert!(load_persisted(dir.path()).is_empty(), "文件不存在按空表");
        std::fs::write(settings_path(dir.path()), b"{not json")?;
        assert!(load_persisted(dir.path()).is_empty(), "坏 JSON 也按空表");
        Ok(())
    }

    #[test]
    fn private_schema_has_no_dead_git_provider() {
        let keys: Vec<String> = private_schema().into_iter().map(|spec| spec.key).collect();
        assert_eq!(
            keys,
            vec![
                KEY_DEFAULT_WORKSPACE.to_string(),
                KEY_MAX_PARALLEL.to_string(),
                KEY_BOARD_COLUMNS.to_string(),
                KEY_MAX_DELEGATION_DEPTH.to_string()
            ],
            "仓库连接由 SQLite 独立管理，设置页不再有无效的 git_provider"
        );
    }

    #[test]
    fn manifest_only_declares_host_managed_settings() -> Result<(), Box<dyn std::error::Error>> {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin.toml"))?;
        let manifest: agents_protocol::PluginManifest = toml::from_str(&text)?;
        let keys: Vec<&str> = manifest.settings.iter().map(|field| field.key()).collect();
        assert_eq!(
            keys,
            vec![
                KEY_DEFAULT_AGENT,
                KEY_ENABLE_LOCAL_SERVER,
                KEY_LOCAL_SERVER_PORT,
                KEY_ENABLE_NOTIFICATIONS,
                KEY_TERMINAL_SHELL
            ],
            "宿主设置只剩 5 项由宿主托管的策略/边界配置"
        );
        for private in private_schema() {
            assert!(
                !keys.contains(&private.key.as_str()),
                "私有项 {} 不能再出现在清单里",
                private.key
            );
        }
        Ok(())
    }

    #[test]
    fn private_schema_matches_the_ui_schema() {
        let daemon: Vec<String> = private_schema().into_iter().map(|spec| spec.key).collect();
        let ui: Vec<String> = agents_ui::private_setting_schema()
            .into_iter()
            .map(|spec| spec.key)
            .collect();
        assert_eq!(daemon, ui, "daemon 校验与 UI 渲染必须是同一组私有键");
    }

    #[test]
    fn host_managed_keys_are_not_written_to_the_private_file(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut values = SettingsValues::new();
        values.insert(
            KEY_DEFAULT_AGENT,
            SettingValue::Text("codex-cli".to_string()),
        );
        values.insert(KEY_LOCAL_SERVER_PORT, SettingValue::Number(9000.0));
        values.insert(KEY_MAX_PARALLEL, SettingValue::Number(6.0));
        save_persisted(dir.path(), &values)?;
        let text = std::fs::read_to_string(settings_path(dir.path()))?;
        assert!(
            !text.contains("default_agent"),
            "宿主键不写私有文件：{text}"
        );
        assert!(
            !text.contains("local_server_port"),
            "宿主键不写私有文件：{text}"
        );
        assert!(text.contains("max_parallel"), "私有键必须保留：{text}");
        Ok(())
    }

    #[test]
    fn legacy_host_settings_migrate_once_without_loss() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut host = SettingsValues::new();
        host.insert(
            KEY_DEFAULT_WORKSPACE,
            SettingValue::Text("/Users/me/code".to_string()),
        );
        host.insert(KEY_MAX_PARALLEL, SettingValue::Number(9.0));
        let report = migrate_legacy_host_settings(dir.path(), "melody.agents", &host);
        assert_eq!(
            report.migrated,
            vec![
                KEY_DEFAULT_WORKSPACE.to_string(),
                KEY_MAX_PARALLEL.to_string()
            ]
        );
        let persisted = load_persisted(dir.path());
        assert_eq!(
            persisted
                .get(KEY_DEFAULT_WORKSPACE)
                .and_then(SettingValue::as_text),
            Some("/Users/me/code")
        );
        assert_eq!(
            persisted
                .get(KEY_MAX_PARALLEL)
                .and_then(SettingValue::as_number),
            Some(9.0)
        );
        assert_eq!(
            persisted
                .get(KEY_LEGACY_MIGRATED)
                .and_then(SettingValue::as_bool),
            Some(true)
        );

        // 第二次启动：标记已迁移，不再重复搬；宿主旧值也不能覆盖文件里的值。
        let mut host_later = SettingsValues::new();
        host_later.insert(KEY_MAX_PARALLEL, SettingValue::Number(2.0));
        let second = migrate_legacy_host_settings(dir.path(), "melody.agents", &host_later);
        assert!(second.already_migrated);
        assert!(second.migrated.is_empty());
        let settings = Settings::from_host_and_persisted(host_later, load_persisted(dir.path()));
        assert_eq!(settings.max_parallel(), 9.0 as usize, "私有文件是真源");

        // 已经存在的私有值不能被迁移覆盖（文件里是用户后来改的值）。
        std::fs::write(settings_path(dir.path()), "{}")?;
        let mut private = SettingsValues::new();
        private.insert(KEY_MAX_PARALLEL, SettingValue::Number(5.0));
        save_persisted(dir.path(), &private)?;
        let mut host_old = SettingsValues::new();
        host_old.insert(KEY_MAX_PARALLEL, SettingValue::Number(12.0));
        let report = migrate_legacy_host_settings(dir.path(), "melody.agents", &host_old);
        assert!(report.migrated.is_empty(), "已有私有值优先，不覆盖");
        assert_eq!(
            load_persisted(dir.path())
                .get(KEY_MAX_PARALLEL)
                .and_then(SettingValue::as_number),
            Some(5.0)
        );
        Ok(())
    }

    #[test]
    fn legacy_host_file_is_read_even_when_the_start_snapshot_dropped_its_keys(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let host_path = host_plugin_settings_path(dir.path(), "melody.agents");
        if let Some(parent) = host_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut host_file = SettingsValues::new();
        host_file.insert(
            KEY_DEFAULT_WORKSPACE,
            SettingValue::Text("/Users/me/legacy-code".to_string()),
        );
        host_file.insert(KEY_MAX_PARALLEL, SettingValue::Number(7.0));
        std::fs::write(&host_path, serde_json::to_vec_pretty(&host_file)?)?;

        // `start` 帧只剩新的 5 项：旧键在宿主 merge 时已被丢弃。
        let report =
            migrate_legacy_host_settings(dir.path(), "melody.agents", &SettingsValues::new());
        assert_eq!(
            report.migrated,
            vec![
                KEY_DEFAULT_WORKSPACE.to_string(),
                KEY_MAX_PARALLEL.to_string()
            ],
            "必须从宿主旧插件设置文件里读到被 start 帧丢掉的键"
        );
        let persisted = load_persisted(dir.path());
        assert_eq!(
            persisted
                .get(KEY_DEFAULT_WORKSPACE)
                .and_then(SettingValue::as_text),
            Some("/Users/me/legacy-code")
        );
        assert_eq!(
            persisted
                .get(KEY_MAX_PARALLEL)
                .and_then(SettingValue::as_number),
            Some(7.0)
        );
        assert_eq!(
            persisted
                .get(KEY_LEGACY_MIGRATED)
                .and_then(SettingValue::as_bool),
            Some(true)
        );
        Ok(())
    }

    #[test]
    fn empty_legacy_values_do_not_mark_migration_done() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut host = SettingsValues::new();
        host.insert(KEY_DEFAULT_WORKSPACE, SettingValue::Text(String::new()));
        let report = migrate_legacy_host_settings(dir.path(), "melody.agents", &host);
        assert!(report.migrated.is_empty());
        let persisted = load_persisted(dir.path());
        assert!(
            persisted.get(KEY_LEGACY_MIGRATED).is_none(),
            "没搬东西不写标记"
        );
        Ok(())
    }
}
