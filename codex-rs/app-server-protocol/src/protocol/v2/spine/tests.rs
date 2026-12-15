use super::SpineNodeContextPressure;
use super::SpineSpawnOutcome;
use super::SpineTreeNode;
use super::SpineTreeNodeKind;
use super::SpineTreeNodeStatus;
use super::SpineTreeUpdatedNotification;
use crate::ClientRequest;
use crate::ClientRequestSerializationScope;
use crate::RequestId;
use crate::ServerNotification;
use crate::ThreadHistoryChangeSet;
use crate::ThreadHistoryItemChange;
use crate::ThreadItem;
use crate::ThreadItemPayload;
use crate::item_event_to_server_notification;
use crate::project_rollout_line;
use crate::protocol::v2;
use anyhow::Result;
use codex_history::RolloutEventMetadata;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SpineSpawnProgressEvent;
use codex_protocol::protocol::SpineSpawnTaskProgress;
use codex_protocol::protocol::SpineTreeNodeSnapshot;
use codex_protocol::protocol::SpineTreeUpdateEvent;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn spine_tree_update_maps_to_app_server_notification() {
    let child_thread_id = codex_protocol::ThreadId::new();
    let notification = item_event_to_server_notification(
        EventMsg::SpineTreeUpdate(SpineTreeUpdateEvent {
            turn_id: "turn-1".to_string(),
            snapshot_seq: 12,
            active_node_id: "3.2".to_string(),
            settled_spawn_call_ids: vec!["spawn-2".to_string()],
            settled_spawn_thread_ids: vec![child_thread_id],
            nodes: vec![SpineTreeNodeSnapshot {
                node_id: "3.2".to_string(),
                parent_id: Some("3".to_string()),
                kind: codex_protocol::spine_tree::SpineTreeNodeKind::Task,
                status: codex_protocol::spine_tree::SpineTreeNodeStatus::Closed,
                summary: Some("mapped node".to_string()),
                memory_summary: Some("mapped memory".to_string()),
                spawn_outcome: Some(codex_protocol::spine_tree::SpineSpawnOutcome::Errored),
                start: 10,
                end: Some(12),
                context_pressure: Some(
                    codex_protocol::spine_tree::SpineNodeContextPressureSnapshot {
                        open_input_tokens: Some(10_000),
                        current_input_tokens: Some(42_000),
                        context_tokens: Some(32_000),
                        problem: None,
                    },
                ),
            }],
        }),
        "thread-3",
        "turn-3",
    );

    let expected = SpineTreeUpdatedNotification {
        thread_id: "thread-3".to_string(),
        turn_id: "turn-3".to_string(),
        snapshot_seq: 12,
        active_node_id: "3.2".to_string(),
        settled_spawn_call_ids: vec!["spawn-2".to_string()],
        settled_spawn_thread_ids: vec![child_thread_id.to_string()],
        nodes: vec![SpineTreeNode {
            node_id: "3.2".to_string(),
            parent_id: Some("3".to_string()),
            kind: SpineTreeNodeKind::Task,
            status: SpineTreeNodeStatus::Closed,
            summary: Some("mapped node".to_string()),
            memory_summary: Some("mapped memory".to_string()),
            spawn_outcome: Some(SpineSpawnOutcome::Errored),
            start: 10,
            end: Some(12),
            context_pressure: Some(SpineNodeContextPressure {
                open_input_tokens: Some(10_000),
                current_input_tokens: Some(42_000),
                context_tokens: Some(32_000),
                problem: None,
            }),
        }],
    };
    match notification {
        ServerNotification::SpineTreeUpdated(payload) => assert_eq!(payload, expected),
        other => panic!("expected Spine tree notification, got {other:?}"),
    }
}

#[test]
fn spine_spawn_progress_maps_child_thread_ids() {
    let child_thread_id = ThreadId::new();
    let notification = item_event_to_server_notification(
        EventMsg::SpineSpawnProgress(SpineSpawnProgressEvent {
            call_id: "spawn-1".to_string(),
            tasks: vec![SpineSpawnTaskProgress {
                ordinal: 0,
                summary: "child".to_string(),
                thread_id: child_thread_id,
                agent_path: None,
                status: codex_protocol::protocol::AgentStatus::Running,
            }],
        }),
        "parent",
        "turn",
    );

    match notification {
        ServerNotification::SpineSpawnProgressUpdated(progress) => {
            assert_eq!(progress.thread_id, "parent");
            assert_eq!(progress.turn_id, "turn");
            assert_eq!(progress.tasks[0].thread_id, child_thread_id.to_string());
        }
        other => panic!("expected spawn progress notification, got {other:?}"),
    }
}

#[test]
fn projects_spine_tree_with_and_without_rollout_metadata() {
    let snapshot = SpineTreeUpdateEvent {
        turn_id: "turn-tree".to_string(),
        snapshot_seq: 2,
        active_node_id: "root".to_string(),
        nodes: Vec::new(),
        settled_spawn_call_ids: vec!["call-1".to_string()],
        settled_spawn_thread_ids: vec![ThreadId::new()],
    };
    for metadata in [
        None,
        Some(RolloutEventMetadata {
            rejected_audio_file_ids: vec!["file_rejected".to_string()],
        }),
    ] {
        let changes = project_rollout_line(&RolloutLine {
            timestamp: "2026-07-09T00:00:00.000Z".to_string(),
            ordinal: Some(7),
            item: RolloutItem::EventMsg {
                event: EventMsg::SpineTreeUpdate(snapshot.clone()),
                metadata,
            },
        });
        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "turn-tree".to_string(),
                    item: ThreadItem::untimed(ThreadItemPayload::SpineTree {
                        id: "spine-tree:turn-tree".to_string(),
                        snapshot: snapshot.clone().into(),
                    }),
                }],
                ..Default::default()
            }
        );
    }
}

#[test]
fn spine_feedback_request_preserves_thread_serialization_and_wire_shape() -> Result<()> {
    let request = ClientRequest::SpineFeedbackUpload {
        request_id: RequestId::Integer(9),
        params: v2::SpineFeedbackUploadParams {
            thread_id: "thread-1".to_string(),
            note: Some("note".to_string()),
            screenshots: Some(vec![v2::SpineFeedbackScreenshot {
                png_base64: "cG5n".to_string(),
            }]),
        },
    };
    assert_eq!(
        request.serialization_scope(),
        Some(ClientRequestSerializationScope::Thread {
            thread_id: "thread-1".to_string(),
        })
    );
    assert_eq!(
        serde_json::to_value(request)?,
        json!({
            "method": "feedback/spineUpload",
            "id": 9,
            "params": {
                "threadId": "thread-1",
                "note": "note",
                "screenshots": [{"pngBase64": "cG5n"}],
            },
        })
    );

    let params: v2::SpineFeedbackUploadParams = serde_json::from_value(json!({
        "threadId": "thread-1",
    }))?;
    assert_eq!(
        params,
        v2::SpineFeedbackUploadParams {
            thread_id: "thread-1".to_string(),
            note: None,
            screenshots: None,
        }
    );
    let params: v2::SpineFeedbackUploadParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "screenshots": null,
    }))?;
    assert_eq!(
        params,
        v2::SpineFeedbackUploadParams {
            thread_id: "thread-1".to_string(),
            note: None,
            screenshots: None,
        }
    );
    Ok(())
}

#[test]
fn spine_notification_methods_keep_stable_and_experimental_wire_shapes() -> Result<()> {
    let reverted = ServerNotification::ThreadReverted(v2::ThreadRevertedNotification {
        thread_id: "thread-1".to_string(),
    });
    assert_eq!(
        serde_json::to_value(reverted)?,
        json!({
            "method": "thread/reverted",
            "params": {"threadId": "thread-1"},
        })
    );

    let tree = ServerNotification::SpineTreeUpdated(v2::SpineTreeUpdatedNotification {
        thread_id: "thread-1".to_string(),
        turn_id: "turn-1".to_string(),
        snapshot_seq: 7,
        active_node_id: "1.2".to_string(),
        nodes: Vec::new(),
        settled_spawn_call_ids: vec!["spawn-1".to_string()],
        settled_spawn_thread_ids: vec!["child-1".to_string()],
    });
    assert_eq!(
        serde_json::to_value(tree)?,
        json!({
            "method": "turn/spineTree/updated",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "snapshotSeq": 7,
                "activeNodeId": "1.2",
                "nodes": [],
                "settledSpawnCallIds": ["spawn-1"],
                "settledSpawnThreadIds": ["child-1"],
            },
        })
    );

    let progress =
        ServerNotification::SpineSpawnProgressUpdated(v2::SpineSpawnProgressUpdatedNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            call_id: "spawn-1".to_string(),
            tasks: Vec::new(),
        });
    assert_eq!(
        serde_json::to_value(progress)?,
        json!({
            "method": "turn/spineSpawnProgress/updated",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "callId": "spawn-1",
                "tasks": [],
            },
        })
    );
    Ok(())
}
