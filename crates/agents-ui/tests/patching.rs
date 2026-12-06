//! 增量推流契约：能定位就发补丁，不能定位就整树重发。
//!
//! 每条补丁都要能被宿主的 `apply_patches` 真正应用在**刚渲染出来的那棵树**上，
//! 应用完还要再通过一次 `validate` —— 只断言「返回了某个 op」而不管它能不能
//! 落地，等于没测。

mod common;

use agents_protocol::{apply_patches, ViewNode, ViewPatchOp};
use agents_ui::{ToolCallStatus, ToolCallVm, ViewUpdate};

use common::*;

fn props_markdown(node: &ViewNode) -> String {
    let ViewNode::Widget { props, .. } = node else {
        panic!("期望 Widget");
    };
    props
        .get("markdown")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn content_delta_patches_the_rendered_message() {
    let mut view = fixture();
    let tree = view.render();

    let ops = view.apply(ViewUpdate::ContentDelta {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        delta: "补充：默认值是 30 秒。".to_string(),
    });
    assert_eq!(ops.len(), 1, "流式正文只该产生一个补丁：{ops:?}");
    match &ops[0] {
        ViewPatchOp::SetWidgetProps { id, props } => {
            assert_eq!(id, "msg-md-m2");
            let markdown = props
                .get("markdown")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            assert!(markdown.contains("补充：默认值是 30 秒。"));
        }
        other => panic!("应为 set_widget_props，实际：{other:?}"),
    }
    assert!(!view.take_full_render(), "已经能定位，不该要求整树重发");

    // 补丁必须能真正落在树上。
    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    let widget = some(find(&patched, "msg-md-m2"), "补丁后的正文");
    assert!(props_markdown(widget).contains("补充：默认值是 30 秒。"));
}

#[test]
fn content_delta_for_an_unrendered_session_requires_a_full_render() {
    let mut view = fixture();
    // 当前会话是 s1，s2 的消息不在树上。
    let _ = view.render();
    let ops = view.apply(ViewUpdate::ContentDelta {
        session_id: "s2".to_string(),
        message_id: "m3".to_string(),
        delta: "看不见的增量".to_string(),
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());
}

#[test]
fn thought_delta_patches_the_thinking_widget() {
    let mut view = fixture();
    let tree = view.render();
    let ops = view.apply(ViewUpdate::ThoughtDelta {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        delta: "再核对一下超时单位。".to_string(),
    });
    assert_eq!(ops.len(), 1);
    match &ops[0] {
        ViewPatchOp::SetWidgetProps { id, .. } => assert_eq!(id, "msg-think-md-m2"),
        other => panic!("应为 set_widget_props，实际：{other:?}"),
    }
    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
}

#[test]
fn tool_call_updates_replace_the_accordion() {
    let mut view = fixture();
    let tree = view.render();
    let ops = view.apply(ViewUpdate::ToolCallUpdated {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        call: ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: "t2".to_string(),
            name: "apply_patch".to_string(),
            status: ToolCallStatus::Success,
            summary: "已把超时改成 30 秒".to_string(),
            elapsed_label: "8 毫秒".to_string(),
        },
    });
    assert_eq!(ops.len(), 1);
    match &ops[0] {
        ViewPatchOp::ReplaceNode { id, .. } => assert_eq!(id, "msg-tools-m2"),
        other => panic!("应为 replace_node，实际：{other:?}"),
    }

    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    let text = flat_text(&patched);
    assert!(text.contains("已把超时改成 30 秒"));
    assert!(text.contains("完成"));
}

#[test]
fn a_new_tool_call_on_a_message_without_accordion_requires_a_full_render() {
    let mut view = fixture();
    // m1 没有工具调用 → 树上没有 msg-tools-m1。
    let _ = view.render();
    let ops = view.apply(ViewUpdate::ToolCallStarted {
        session_id: "s1".to_string(),
        message_id: "m1".to_string(),
        call: ToolCallVm {
            input_preview: None,
            output_preview: None,
            diff_path: None,
            elapsed_ms: None,
            id: "t9".to_string(),
            name: "grep".to_string(),
            status: ToolCallStatus::Running,
            summary: "搜索超时配置".to_string(),
            elapsed_label: "—".to_string(),
        },
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());
}

#[test]
fn oversized_patches_fall_back_to_a_full_render() {
    let mut view = fixture();
    let _ = view.render();
    let ops = view.apply(ViewUpdate::ContentDelta {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        delta: "长".repeat(200_000),
    });
    assert!(ops.is_empty(), "超过 48 KiB 的补丁不该发出去");
    assert!(view.take_full_render());
}

#[test]
fn terminal_output_never_produces_a_patch() {
    let mut view = fixture();
    let _ = view.render();
    let ops = view.apply(ViewUpdate::TerminalOutput {
        pane_id: "term-1".to_string(),
        bytes: 4096,
    });
    assert!(ops.is_empty());
    assert!(
        !view.take_full_render(),
        "终端字节流由 daemon 直发 terminal_output 帧，UI 不该要求重绘整树"
    );
}

#[test]
fn appended_message_is_inserted_at_the_tail() {
    let mut view = fixture();
    let tree = view.render();
    let ops = view.apply(ViewUpdate::MessageAppended {
        session_id: "s1".to_string(),
        message: user_message("m9"),
    });
    assert_eq!(ops.len(), 1);
    match &ops[0] {
        ViewPatchOp::InsertChild {
            parent_id,
            index,
            node,
        } => {
            assert_eq!(parent_id, "messages");
            assert_eq!(*index, 2, "应插在两条已有消息之后");
            assert_eq!(node_id_of(node), Some("msg-m9"));
        }
        other => panic!("应为 insert_child，实际：{other:?}"),
    }

    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    let list = some(find(&patched, "messages"), "消息列表");
    let ViewNode::VirtualList { children, .. } = list else {
        panic!("消息区必须是 VirtualList");
    };
    assert_eq!(children.len(), 3);
}

#[test]
fn permission_flow_patches_the_modal_and_the_panel() {
    let mut view = fixture();
    // 第一次出现待审批时模态还不存在 → 必须整树重发。
    let _ = view.render();
    let ops = view.apply(ViewUpdate::PermissionRequested {
        request: permission(),
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());

    // 重发之后再解决，就能走增量。
    let tree = view.render();
    assert!(find(&tree, "modal-approval").is_some());
    let ops = view.apply(ViewUpdate::PermissionResolved {
        request_id: "req-1".to_string(),
    });
    assert_eq!(ops.len(), 2, "应移除模态并刷新对话里的提示条：{ops:?}");
    assert!(ops
        .iter()
        .any(|op| matches!(op, ViewPatchOp::RemoveNode { id } if id == "modal-approval")));
    assert!(ops
        .iter()
        .any(|op| matches!(op, ViewPatchOp::ReplaceNode { id, .. } if id == "conv-approval")));

    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    assert!(find(&patched, "modal-approval").is_none());
}

#[test]
fn usage_and_search_updates_patch_their_regions() {
    let mut view = fixture();
    let tree = view.render();

    let ops = view.apply(ViewUpdate::UsageUpdated {
        today: agents_ui::UsageToday {
            input_tokens: 1,
            output_tokens: 2,
            cache_tokens: 3,
        },
    });
    assert!(matches!(
        ops.as_slice(),
        [ViewPatchOp::ReplaceNode { id, .. }] if id == "sidebar-usage"
    ));

    let ops = view.apply(ViewUpdate::SearchResults {
        hits: vec![agents_ui::SearchHitVm {
            session_id: "s1".to_string(),
            session_title: "修复登录超时".to_string(),
            snippet: "session.rs".to_string(),
        }],
    });
    assert!(matches!(
        ops.as_slice(),
        [ViewPatchOp::ReplaceNode { id, .. }] if id == "sidebar-hits"
    ));

    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    assert!(flat_text(&patched).contains("session.rs"));
}

#[test]
fn structural_updates_ask_for_a_full_render() {
    let mut view = fixture();
    let _ = view.render();

    let ops = view.apply(ViewUpdate::Sessions {
        sessions: sessions(),
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());

    let _ = view.render();
    let ops = view.apply(ViewUpdate::Messages {
        session_id: "s1".to_string(),
        messages: vec![user_message("m1")],
    });
    assert!(ops.is_empty());
    assert!(view.take_full_render());
}

#[test]
fn turn_finished_restores_the_composer() {
    let mut view = fixture();
    let _ = view.handle(agents_ui::UiEvent::ComposerSubmitted {
        id: "composer".to_string(),
        value: "跑一下测试".to_string(),
    });
    let tree = view.render();
    assert!(find(&tree, "composer-steer").is_some());

    let ops = view.apply(ViewUpdate::TurnFinished {
        session_id: "s1".to_string(),
    });
    assert!(matches!(
        ops.as_slice(),
        [ViewPatchOp::ReplaceNode { id, .. }] if id == "composer-region"
    ));
    let mut patched = tree;
    must(apply_patches(&mut patched, &ops));
    must(patched.validate());
    assert!(find(&patched, "composer-steer").is_none());
}

#[test]
fn content_delta_after_the_cap_never_exceeds_the_widget_budget() {
    let mut view = fixture();
    let _ = view.render();
    // 单条消息追加到远超 64 KiB：补丁里的 props 仍必须能被宿主接受。
    let ops = view.apply(ViewUpdate::ContentDelta {
        session_id: "s1".to_string(),
        message_id: "m2".to_string(),
        delta: "字".repeat(60_000),
    });
    for op in &ops {
        if let ViewPatchOp::SetWidgetProps { props, .. } = op {
            let encoded = must(serde_json::to_vec(props));
            assert!(
                encoded.len() <= 64 * 1024,
                "props 序列化后 {} 字节，超过宿主 64 KiB 上限",
                encoded.len()
            );
        }
    }
}
