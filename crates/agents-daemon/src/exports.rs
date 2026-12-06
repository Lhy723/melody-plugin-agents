//! `[[exports]]` 能力总线的服务端实现。
//!
//! 宿主转发过来的 `invoke` 帧在这里落到真实服务上：每个方法都直接读写同一个
//! SQLite / 委托表，返回**真实**结果，而不是回一条「已受理」。这与 `plugin.toml`
//! 里声明的四个能力一一对应：
//!
//! | 方法 | 作用 |
//! | --- | --- |
//! | `agents.list_sessions` | 按工作区 / 数量列会话（给外部 Agent 找上下文） |
//! | `agents.create_todo` | 往待办队列里塞一条任务 |
//! | `agents.delegate_task` | 派一个一次性委托给别的 Agent |
//! | `agents.get_status` | 查一个委托 / 待办 / 会话的当前状态 |
//!
//! 约定：
//!
//! - 参数一律走 JSON 对象；缺字段用默认值，类型不对报明确错误（不静默吞掉）；
//! - 未知方法返回 `Err`，由调用方转成 `ok = false` 的应答，宿主据此判定失败；
//! - 所有数据库访问走 `crate::blocking`，不阻塞主循环。

use serde_json::{json, Value};

use crate::bus::Services;

/// 能力方法名（与 `plugin.toml` 的 `[[exports]]` 逐字一致）。
pub const METHOD_LIST_SESSIONS: &str = "agents.list_sessions";
/// 见 [`METHOD_LIST_SESSIONS`]。
pub const METHOD_CREATE_TODO: &str = "agents.create_todo";
/// 见 [`METHOD_LIST_SESSIONS`]。
pub const METHOD_DELEGATE_TASK: &str = "agents.delegate_task";
/// 见 [`METHOD_LIST_SESSIONS`]。
pub const METHOD_GET_STATUS: &str = "agents.get_status";

/// 本插件导出的全部方法名。
pub const EXPORTED_METHODS: [&str; 4] = [
    METHOD_LIST_SESSIONS,
    METHOD_CREATE_TODO,
    METHOD_DELEGATE_TASK,
    METHOD_GET_STATUS,
];

/// 是否导出了某个方法。
pub fn is_exported(method: &str) -> bool {
    EXPORTED_METHODS.contains(&method)
}

/// 未知方法的标准错误文案。
pub fn unknown_method_error(method: &str) -> String {
    format!(
        "未知能力 `{method}`：本插件只导出 {}",
        EXPORTED_METHODS.join(" / ")
    )
}

/// 默认返回条数（列表类方法）。
const DEFAULT_LIMIT: i64 = 20;
/// 单次返回条数上限（宿主一次 `invoke` 不该拉回几千行）。
const MAX_LIMIT: i64 = 200;

/// 分发一次能力调用。
///
/// 返回的 `Value` 就是 `response.result`；`Err` 里的中文原因会原样进
/// `response.error`，调用方（另一个插件或宿主）能直接展示。
pub async fn invoke(services: &Services, method: &str, params: &Value) -> Result<Value, String> {
    match method {
        METHOD_LIST_SESSIONS => list_sessions(services, params).await,
        METHOD_CREATE_TODO => create_todo(services, params).await,
        METHOD_DELEGATE_TASK => delegate_task(services, params).await,
        METHOD_GET_STATUS => get_status(services, params).await,
        other => Err(unknown_method_error(other)),
    }
}

/// 从参数里取字符串（必填）。
fn required_str(params: &Value, key: &str) -> Result<String, String> {
    match params.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Some(Value::String(_)) => Err(format!("参数 `{key}` 不能是空字符串")),
        Some(_) => Err(format!("参数 `{key}` 必须是字符串")),
        None => Err(format!("缺少必填参数 `{key}`")),
    }
}

/// 从参数里取字符串（可选，空串视作未提供）。
fn optional_str(params: &Value, key: &str) -> Result<Option<String>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_string())),
        Some(_) => Err(format!("参数 `{key}` 必须是字符串")),
    }
}

/// 从参数里取整数（可选，带上下界钳制）。
fn optional_int(params: &Value, key: &str, min: i64, max: i64) -> Result<Option<i64>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let raw = number
                .as_i64()
                .ok_or_else(|| format!("参数 `{key}` 必须是整数"))?;
            Ok(Some(raw.clamp(min, max)))
        }
        Some(_) => Err(format!("参数 `{key}` 必须是整数")),
    }
}

/// 从参数里取布尔（可选，默认 `false`）。
fn optional_bool(params: &Value, key: &str) -> Result<bool, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("参数 `{key}` 必须是布尔值")),
    }
}

/// `agents.list_sessions`：按工作区（可选）列最近更新的会话。
async fn list_sessions(services: &Services, params: &Value) -> Result<Value, String> {
    let workspace_id = optional_str(params, "workspace_id")?;
    let limit = optional_int(params, "limit", 1, MAX_LIMIT)?.unwrap_or(DEFAULT_LIMIT);
    let repos = services.repos.clone();
    let rows = crate::blocking(move || {
        let loaded = match workspace_id.as_deref() {
            Some(id) => repos.sessions.list_by_workspace(id, 0, limit),
            None => repos.sessions.list(0, limit),
        };
        loaded.map_err(|error| format!("读取会话失败：{error}"))
    })
    .await?;
    let sessions: Vec<Value> = rows
        .iter()
        .map(|session| {
            json!({
                "id": session.id,
                "workspace_id": session.workspace_id,
                "agent_id": session.agent_id,
                "title": session.title,
                "model": session.model,
                "status": session.status.as_str(),
                "parent_session_id": session.parent_session_id,
                "imported": session.external_path.is_some(),
                "resumable": session.acp_session_id.is_some(),
                "updated_at": session.updated_at,
            })
        })
        .collect();
    Ok(json!({ "count": sessions.len(), "sessions": sessions }))
}

/// `agents.create_todo`：往某个工作区的待办队列塞一条任务。
async fn create_todo(services: &Services, params: &Value) -> Result<Value, String> {
    let workspace_id = required_str(params, "workspace_id")?;
    let title = required_str(params, "title")?;
    let prompt = optional_str(params, "prompt")?;
    let agent_id = optional_str(params, "agent_id")?;
    let model = optional_str(params, "model")?;
    let auto_merge = optional_bool(params, "auto_merge")?;
    let repos = services.repos.clone();
    let todo = crate::blocking(move || {
        repos
            .workspaces
            .get(&workspace_id)
            .map_err(|error| format!("读取工作区失败：{error}"))?
            .ok_or_else(|| format!("工作区 `{workspace_id}` 不存在"))?;
        let mut todo = agents_db::Todo::new(workspace_id, title);
        todo.prompt = prompt;
        todo.agent_id = agent_id;
        todo.model = model;
        todo.auto_merge = auto_merge;
        repos
            .todos
            .insert(&todo)
            .map_err(|error| format!("写入待办失败：{error}"))?;
        Ok(todo)
    })
    .await?;
    let _ = services.reload(crate::bus::ReloadWhat::Todos).await;
    Ok(json!({
        "id": todo.id,
        "workspace_id": todo.workspace_id,
        "title": todo.title,
        "status": todo.status.as_str(),
    }))
}

/// `agents.delegate_task`：派一个一次性委托。
///
/// 委托是异步的：这里只等到「已受理 / 已排队」就返回任务 id，调用方再用
/// `agents.get_status` 轮询（或直接看 UI 的进度卡）。
async fn delegate_task(services: &Services, params: &Value) -> Result<Value, String> {
    let workspace_id = required_str(params, "workspace_id")?;
    let prompt = required_str(params, "prompt")?;
    let agent_id = match optional_str(params, "agent_id")? {
        Some(agent_id) => agent_id,
        None => services.default_agent(),
    };
    let parent_session_id = optional_str(params, "parent_session_id")?;
    services
        .registry
        .require(&agent_id)
        .map_err(|error| format!("Agent `{agent_id}` 不可用：{error}"))?;
    let workspace_label = workspace_id.clone();
    let before: Vec<String> = services
        .delegations
        .snapshot()
        .into_iter()
        .map(|delegation| delegation.task_id)
        .collect();
    let max_parallel = services.settings_hint().max_parallel();
    crate::delegations::start_with_parent(
        services,
        &services.delegations,
        prompt,
        agent_id.clone(),
        workspace_id,
        max_parallel,
        parent_session_id,
    )
    .await;
    // `start` 成功与否体现在表里有没有新任务：没有新任务就说明它在内部报了错
    // （Agent 不可用 / 工作区目录失效），把原因捞回来当失败应答。
    let created = services
        .delegations
        .snapshot()
        .into_iter()
        .find(|delegation| !before.contains(&delegation.task_id));
    match created {
        Some(delegation) => Ok(json!({
            "task_id": delegation.task_id,
            "agent": delegation.agent,
            "status": delegation.status,
            "queue_position": delegation.queue_position,
        })),
        None => Err(format!(
            "委托未能受理（Agent `{agent_id}` 或工作区 `{workspace_label}` 不可用）"
        )),
    }
}

/// `agents.get_status`：按 id 查委托 / 待办 / 会话。
///
/// `kind` 可省略：省略时依次尝试委托 → 待办 → 会话（三张表的 id 前缀不冲突，
/// 猜错的概率极低，而调用方通常只知道「我拿到的那个 id」）。
async fn get_status(services: &Services, params: &Value) -> Result<Value, String> {
    let id = required_str(params, "id")?;
    let kind = optional_str(params, "kind")?;
    let wants = |name: &str| kind.as_deref().is_none_or(|value| value == name);

    if wants("delegation") {
        if let Some(delegation) = services
            .delegations
            .snapshot()
            .into_iter()
            .find(|delegation| delegation.task_id == id)
        {
            return Ok(json!({
                "kind": "delegation",
                "id": delegation.task_id,
                "status": delegation.status,
                "percent": delegation.percent,
                "message": delegation.message,
                "agent": delegation.agent,
                "queue_position": delegation.queue_position,
                "parent_session_id": delegation.parent_session_id,
            }));
        }
    }
    let repos = services.repos.clone();
    let id_for_query = id.clone();
    let persisted = crate::blocking(move || {
        repos
            .delegations
            .get(&id_for_query)
            .map_err(|error| format!("读取委托失败：{error}"))
    })
    .await?;
    if wants("delegation") {
        if let Some(row) = persisted {
            return Ok(json!({
                "kind": "delegation",
                "id": row.id,
                "status": row.status,
                "percent": row.percent,
                "message": row.message,
                "agent": row.agent_name,
                "parent_session_id": row.parent_session_id,
                "result_summary": row.result_summary,
                "error": row.error,
            }));
        }
    }
    if wants("todo") {
        let repos = services.repos.clone();
        let id_for_query = id.clone();
        let todo = crate::blocking(move || {
            repos
                .todos
                .get(&id_for_query)
                .map_err(|error| format!("读取待办失败：{error}"))
        })
        .await?;
        if let Some(todo) = todo {
            return Ok(json!({
                "kind": "todo",
                "id": todo.id,
                "status": todo.status.as_str(),
                "title": todo.title,
                "workspace_id": todo.workspace_id,
                "session_id": todo.session_id,
            }));
        }
    }
    if wants("session") {
        let repos = services.repos.clone();
        let id_for_query = id.clone();
        let session = crate::blocking(move || {
            repos
                .sessions
                .get(&id_for_query)
                .map_err(|error| format!("读取会话失败：{error}"))
        })
        .await?;
        if let Some(session) = session {
            return Ok(json!({
                "kind": "session",
                "id": session.id,
                "status": session.status.as_str(),
                "title": session.title,
                "agent_id": session.agent_id,
                "resumable": session.acp_session_id.is_some(),
            }));
        }
    }
    Err(format!("找不到 id 为 `{id}` 的委托 / 待办 / 会话"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 清单里的 `[[exports]]` 必须与代码里的方法常量逐条对上。
    ///
    /// 这是「清单声明了但服务端没实现」与「服务端实现了但清单没声明」两个方向的
    /// 唯一守卫：前者宿主会转发一个必然失败的调用，后者调用方永远发现不了它。
    #[test]
    fn manifest_exports_match_the_router() -> Result<(), Box<dyn std::error::Error>> {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin.toml"))?;
        let manifest: agents_protocol::PluginManifest = toml::from_str(&text)?;
        let declared: Vec<&str> = manifest
            .exports
            .iter()
            .map(|spec| spec.method.as_str())
            .collect();
        assert_eq!(
            declared, EXPORTED_METHODS,
            "plugin.toml 的 [[exports]] 与 exports 模块的方法列表不一致"
        );
        for spec in &manifest.exports {
            let schema = spec
                .input_schema
                .as_ref()
                .unwrap_or_else(|| panic!("能力 `{}` 必须声明 input_schema", spec.method));
            assert!(
                schema.is_object(),
                "能力 `{}` 的 input_schema 必须是 JSON 对象",
                spec.method
            );
            assert_eq!(
                schema.get("type").and_then(Value::as_str),
                Some("object"),
                "能力 `{}` 的 input_schema.type 必须是 object",
                spec.method
            );
        }
        Ok(())
    }

    #[test]
    fn unknown_method_is_rejected_with_a_readable_reason() {
        assert!(!is_exported("agents.nope"));
        assert!(is_exported(METHOD_DELEGATE_TASK));
        let error = unknown_method_error("agents.nope");
        assert!(error.contains("未知能力"), "{error}");
        for method in EXPORTED_METHODS {
            assert!(error.contains(method), "错误文案要列出全部方法：{error}");
        }
    }

    #[test]
    fn required_and_typed_parameters_are_validated() {
        assert!(required_str(&json!({}), "workspace_id").is_err());
        assert!(required_str(&json!({ "workspace_id": "   " }), "workspace_id").is_err());
        assert!(required_str(&json!({ "workspace_id": 7 }), "workspace_id").is_err());
        assert_eq!(
            required_str(&json!({ "workspace_id": " w1 " }), "workspace_id").ok(),
            Some("w1".to_string())
        );

        assert_eq!(
            optional_str(&json!({ "agent_id": "" }), "agent_id").ok(),
            Some(None)
        );
        assert!(optional_str(&json!({ "agent_id": 3 }), "agent_id").is_err());
        assert_eq!(
            optional_int(&json!({ "limit": 9999 }), "limit", 1, MAX_LIMIT).ok(),
            Some(Some(MAX_LIMIT)),
            "超上界的 limit 被钳到上限，而不是报错"
        );
        assert!(optional_int(&json!({ "limit": 1.5 }), "limit", 1, MAX_LIMIT).is_err());
        assert!(optional_bool(&json!({ "auto_merge": "yes" }), "auto_merge").is_err());
    }
}
