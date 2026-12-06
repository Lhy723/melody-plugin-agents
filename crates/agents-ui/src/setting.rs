//! 设置页的 Schema 与草稿编辑。
//!
//! 宿主 `plugin.toml` 的 `[[settings]]` 已经声明了每个设置项的类型，但**插件自己
//! 也要拿到同一份声明**：设置页在插件内部渲染（`Modal` 或独立页面），没有这份
//! Schema 就只能猜「这个键该画开关还是滑块」。
//!
//! 这里刻意不复用 `melody-plugin-api::SettingField`（它是清单反序列化的产物，
//! 带 `description` / `default` / `secret` 等清单字段）。UI 需要的是「怎么画」，
//! 用一个更窄的 [`SettingKind`] 描述，daemon 负责从清单映射过来。

use serde::{Deserialize, Serialize};

use agents_protocol::{SettingValue, SettingsValues};

use crate::model::ViewSelectOption;

/// 设置项的渲染形态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingKind {
    /// 开关。
    Bool,
    /// 数值：滑块 + 范围/步长。
    Number {
        /// 最小值。
        min: f64,
        /// 最大值。
        max: f64,
        /// 步长（必须大于 0）。
        step: f64,
    },
    /// 单行文本（密钥也走这里，宿主不提供掩码差异）。
    Text,
    /// 枚举下拉。
    Select {
        /// 选项（至少一项）。
        options: Vec<ViewSelectOption>,
    },
}

impl SettingKind {
    /// 归一化数值范围：保证有限、`min < max`、`step > 0`。
    ///
    /// 清单里写错一个数就会让宿主的 `Slider` 校验拒绝整棵树，所以在 UI 侧先夹紧，
    /// 把「坏声明」降级成「能用的滑块」而不是「整页白屏」。
    pub fn number_bounds(&self) -> Option<(f64, f64, f64)> {
        match self {
            Self::Number { min, max, step } => {
                let mut low = if min.is_finite() { *min } else { 0.0 };
                let mut high = if max.is_finite() { *max } else { low + 100.0 };
                if low > high {
                    std::mem::swap(&mut low, &mut high);
                }
                if (high - low).abs() < f64::EPSILON {
                    high = low + 1.0;
                }
                let step = if step.is_finite() && *step > 0.0 {
                    *step
                } else {
                    (high - low) / 100.0
                };
                Some((low, high, step))
            }
            Self::Bool | Self::Text | Self::Select { .. } => None,
        }
    }
}

/// 一个设置项的渲染声明。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingSpec {
    /// 设置键（`plugin.toml` 里的 `key`）。
    pub key: String,
    /// 展示文案。
    pub label: String,
    /// 渲染形态。
    pub kind: SettingKind,
}

impl SettingSpec {
    /// 新建一项。
    pub fn new(key: impl Into<String>, label: impl Into<String>, kind: SettingKind) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
        }
    }

    /// 该设置项在 `values` 缺失或类型不符时使用的兜底值。
    pub fn default_value(&self) -> SettingValue {
        match &self.kind {
            SettingKind::Bool => SettingValue::Bool(false),
            SettingKind::Number { min, .. } => {
                SettingValue::Number(self.number_bounds().map(|bounds| bounds.0).unwrap_or(*min))
            }
            SettingKind::Text => SettingValue::Text(String::new()),
            SettingKind::Select { options } => SettingValue::Text(
                options
                    .first()
                    .map(|option| option.value.clone())
                    .unwrap_or_default(),
            ),
        }
    }

    /// 数值型设置项的归一化范围（其余形态返回 `None`）。
    pub fn number_bounds(&self) -> Option<(f64, f64, f64)> {
        self.kind.number_bounds()
    }

    /// 从 `values` 里读出当前值（缺失/类型不符时回落默认值）。
    pub fn read(&self, values: &SettingsValues) -> SettingValue {
        match values.get(&self.key) {
            Some(SettingValue::Bool(value)) if matches!(self.kind, SettingKind::Bool) => {
                SettingValue::Bool(*value)
            }
            Some(SettingValue::Number(value)) if self.number_bounds().is_some() => {
                SettingValue::Number(*value)
            }
            Some(SettingValue::Text(value)) if matches!(self.kind, SettingKind::Text) => {
                SettingValue::Text(value.clone())
            }
            Some(SettingValue::Text(value)) if matches!(self.kind, SettingKind::Select { .. }) => {
                SettingValue::Text(value.clone())
            }
            Some(SettingValue::Text(value)) if self.number_bounds().is_some() => {
                match value.parse::<f64>() {
                    Ok(parsed) if parsed.is_finite() => SettingValue::Number(parsed),
                    _ => self.default_value(),
                }
            }
            _ => self.default_value(),
        }
    }

    /// 把用户输入的值夹进合法区间。
    pub fn coerce(&self, value: SettingValue) -> Result<SettingValue, UiError> {
        match (&self.kind, value) {
            (SettingKind::Bool, SettingValue::Bool(value)) => Ok(SettingValue::Bool(value)),
            (SettingKind::Text, SettingValue::Text(value)) => Ok(SettingValue::Text(value)),
            (SettingKind::Select { options }, SettingValue::Text(value)) => {
                if options.iter().any(|option| option.value == value) {
                    Ok(SettingValue::Text(value))
                } else {
                    Err(UiError::UnknownOption {
                        key: self.key.clone(),
                        value,
                    })
                }
            }
            (SettingKind::Number { .. }, SettingValue::Number(value)) => {
                let Some((min, max, _step)) = self.number_bounds() else {
                    return Err(UiError::UnknownKey {
                        key: self.key.clone(),
                    });
                };
                if !value.is_finite() {
                    return Err(UiError::InvalidNumber {
                        key: self.key.clone(),
                        value: "非有限数".to_string(),
                    });
                }
                Ok(SettingValue::Number(value.clamp(min, max)))
            }
            (kind, value) => Err(UiError::TypeMismatch {
                key: self.key.clone(),
                expected: kind_name(kind).to_string(),
                actual: value.type_name().to_string(),
            }),
        }
    }
}

fn kind_name(kind: &SettingKind) -> &'static str {
    match kind {
        SettingKind::Bool => "布尔",
        SettingKind::Number { .. } => "数值",
        SettingKind::Text => "文本",
        SettingKind::Select { .. } => "枚举",
    }
}

/// 设置相关的 UI 错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UiError {
    /// 数值不是有限数。
    #[error("设置项 `{key}` 的数值非法：{value}")]
    InvalidNumber {
        /// 设置键。
        key: String,
        /// 非法值。
        value: String,
    },
    /// 下拉值不在选项里。
    #[error("设置项 `{key}` 没有选项 `{value}`")]
    UnknownOption {
        /// 设置键。
        key: String,
        /// 非法值。
        value: String,
    },
    /// 键不存在。
    #[error("未知设置项 `{key}`")]
    UnknownKey {
        /// 设置键。
        key: String,
    },
    /// 类型与声明不符。
    #[error("设置项 `{key}` 需要{expected}，实际是{actual}")]
    TypeMismatch {
        /// 设置键。
        key: String,
        /// 期望类型（中文）。
        expected: String,
        /// 实际类型（中文）。
        actual: String,
    },
}

/// 设置草稿：用户改了但还没保存的值。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SettingsDraft {
    values: SettingsValues,
}

impl SettingsDraft {
    /// 从声明 + 落盘值构造一份草稿。
    pub fn new(schema: &[SettingSpec], values: &SettingsValues) -> Self {
        let mut draft = SettingsValues::new();
        for spec in schema {
            let value = spec
                .coerce(spec.read(values))
                .unwrap_or_else(|_| spec.default_value());
            draft.insert(spec.key.clone(), value);
        }
        Self { values: draft }
    }

    /// 读取草稿值。
    pub fn get(&self, key: &str) -> Option<&SettingValue> {
        self.values.get(key)
    }

    /// 底层快照。
    pub fn values(&self) -> &SettingsValues {
        &self.values
    }

    /// 按声明写入一个待保存的值；类型不符时报错且不修改草稿。
    pub fn set(&mut self, spec: &SettingSpec, value: SettingValue) -> Result<(), UiError> {
        let coerced = spec.coerce(value)?;
        self.values.insert(spec.key.clone(), coerced);
        Ok(())
    }

    /// 找出与落盘值不同的键（保存时只发这些）。
    pub fn dirty_keys(&self, schema: &[SettingSpec], saved: &SettingsValues) -> Vec<String> {
        schema
            .iter()
            .filter(|spec| {
                let current = self.values.get(&spec.key);
                let stored = saved.get(&spec.key);
                match (current, stored) {
                    (Some(current), Some(stored)) => current != stored,
                    (Some(_), None) => true,
                    (None, _) => false,
                }
            })
            .map(|spec| spec.key.clone())
            .collect()
    }
}

/// 插件私有设置键：默认工作区。
pub const PRIVATE_DEFAULT_WORKSPACE: &str = "default_workspace";
/// 插件私有设置键：最大并发任务数。
pub const PRIVATE_MAX_PARALLEL: &str = "max_parallel";
/// 插件私有设置键：代码托管平台。
pub const PRIVATE_GIT_PROVIDER: &str = "git_provider";
/// 插件私有设置键：看板列数。
pub const PRIVATE_BOARD_COLUMNS: &str = "board_columns";
/// 插件私有设置键：最大委托深度。
pub const PRIVATE_MAX_DELEGATION_DEPTH: &str = "max_delegation_depth";

/// 插件私有设置的渲染声明。
///
/// 这 5 项**不在** `plugin.toml` 的 `[[settings]]` 里：它们属于插件自己的
/// 领域配置，和 `board_columns` / `max_delegation_depth` 一样只存
/// `settings.json`。设置页把它们和宿主托管的 5 项分开渲染，改完立即落盘。
///
/// daemon 侧 `settings::private_schema()` 是校验用的同一份声明，键集合由单测钉住。
pub fn private_setting_schema() -> Vec<SettingSpec> {
    vec![
        SettingSpec::new(PRIVATE_DEFAULT_WORKSPACE, "默认工作区", SettingKind::Text),
        SettingSpec::new(
            PRIVATE_MAX_PARALLEL,
            "最大并发任务数",
            SettingKind::Number {
                min: 1.0,
                max: 16.0,
                step: 1.0,
            },
        ),
        SettingSpec::new(
            PRIVATE_GIT_PROVIDER,
            "代码托管平台",
            SettingKind::Select {
                options: vec![
                    crate::model::ViewSelectOption {
                        value: "github".to_string(),
                        label: "GitHub".to_string(),
                    },
                    crate::model::ViewSelectOption {
                        value: "gitlab".to_string(),
                        label: "GitLab".to_string(),
                    },
                    crate::model::ViewSelectOption {
                        value: "gitea".to_string(),
                        label: "Gitea".to_string(),
                    },
                    crate::model::ViewSelectOption {
                        value: "codeberg".to_string(),
                        label: "Codeberg".to_string(),
                    },
                ],
            },
        ),
        SettingSpec::new(
            PRIVATE_BOARD_COLUMNS,
            "看板列数",
            SettingKind::Number {
                min: 2.0,
                max: 4.0,
                step: 1.0,
            },
        ),
        SettingSpec::new(
            PRIVATE_MAX_DELEGATION_DEPTH,
            "最大委托深度",
            SettingKind::Number {
                min: 1.0,
                max: 8.0,
                step: 1.0,
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::option;

    fn schema() -> Vec<SettingSpec> {
        vec![
            SettingSpec::new("general.auto_start", "自动启动", SettingKind::Bool),
            SettingSpec::new(
                "general.concurrency",
                "并发数",
                SettingKind::Number {
                    min: 1.0,
                    max: 16.0,
                    step: 1.0,
                },
            ),
            SettingSpec::new("general.model", "默认模型", SettingKind::Text),
            SettingSpec::new(
                "general.mode",
                "默认模式",
                SettingKind::Select {
                    options: vec![option("agent", "执行"), option("plan", "规划")],
                },
            ),
        ]
    }

    #[test]
    fn draft_falls_back_to_declared_defaults() {
        let draft = SettingsDraft::new(&schema(), &SettingsValues::new());
        assert_eq!(
            draft.get("general.auto_start"),
            Some(&SettingValue::Bool(false))
        );
        assert_eq!(
            draft.get("general.concurrency"),
            Some(&SettingValue::Number(1.0))
        );
        assert_eq!(
            draft.get("general.mode"),
            Some(&SettingValue::Text("agent".to_string()))
        );
    }

    #[test]
    fn numbers_are_clamped_into_the_declared_range() {
        let spec = &schema()[1];
        assert_eq!(
            spec.coerce(SettingValue::Number(99.0)),
            Ok(SettingValue::Number(16.0))
        );
        assert!(matches!(
            spec.coerce(SettingValue::Number(f64::INFINITY)),
            Err(UiError::InvalidNumber { .. })
        ));
    }

    #[test]
    fn unknown_select_values_are_rejected() {
        let spec = &schema()[3];
        assert!(matches!(
            spec.coerce(SettingValue::Text("不存在".to_string())),
            Err(UiError::UnknownOption { .. })
        ));
    }

    #[test]
    fn dirty_keys_only_contain_real_changes() {
        let schema = schema();
        // 落盘值 = 声明里的默认值，此时草稿不该有任何脏键。
        let mut saved = SettingsValues::new();
        for spec in &schema {
            saved.insert(spec.key.clone(), spec.default_value());
        }
        let mut draft = SettingsDraft::new(&schema, &saved);
        assert!(draft.dirty_keys(&schema, &saved).is_empty());

        assert!(draft.set(&schema[1], SettingValue::Number(4.0)).is_ok());
        assert_eq!(
            draft.dirty_keys(&schema, &saved),
            vec!["general.concurrency"]
        );
    }

    #[test]
    fn keys_missing_from_the_store_count_as_dirty() {
        // 从未落盘的键在保存时应该被写一次，否则用户改了也永远存不下来。
        let schema = schema();
        let saved = SettingsValues::new();
        let draft = SettingsDraft::new(&schema, &saved);
        assert_eq!(draft.dirty_keys(&schema, &saved).len(), schema.len());
    }

    #[test]
    fn broken_number_declarations_are_normalised() {
        let kind = SettingKind::Number {
            min: f64::NAN,
            max: 5.0,
            step: 0.0,
        };
        let (min, max, step) = kind.number_bounds().unwrap_or((0.0, 1.0, 1.0));
        assert!(min.is_finite() && max > min && step > 0.0);
    }
}
