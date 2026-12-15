//! Spine-specific v2 payloads and mappings from core events.

use super::CollabAgentState;
use super::CollabAgentStatus;
use crate::JsonSchema;
use crate::TS;
use codex_protocol::protocol::SpineSpawnProgressEvent;
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineTreeUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub snapshot_seq: u64,
    pub active_node_id: String,
    pub nodes: Vec<SpineTreeNode>,
    #[serde(default)]
    pub settled_spawn_call_ids: Vec<String>,
    #[serde(default)]
    pub settled_spawn_thread_ids: Vec<String>,
}

/// Durable tree view without a transport's thread envelope.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineTreeSnapshot {
    pub turn_id: String,
    pub snapshot_seq: u64,
    pub active_node_id: String,
    pub nodes: Vec<SpineTreeNode>,
    pub settled_spawn_call_ids: Vec<String>,
    pub settled_spawn_thread_ids: Vec<String>,
}

impl SpineTreeSnapshot {
    pub fn into_notification(
        self,
        thread_id: String,
        turn_id: String,
    ) -> SpineTreeUpdatedNotification {
        SpineTreeUpdatedNotification {
            thread_id,
            turn_id,
            snapshot_seq: self.snapshot_seq,
            active_node_id: self.active_node_id,
            nodes: self.nodes,
            settled_spawn_call_ids: self.settled_spawn_call_ids,
            settled_spawn_thread_ids: self.settled_spawn_thread_ids,
        }
    }
}

/// Live-only progress for an experimental `spine.spawn` transaction.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineSpawnProgressUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tasks: Vec<SpineSpawnTaskProgress>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineSpawnTaskProgress {
    pub ordinal: u32,
    pub summary: String,
    pub thread_id: String,
    pub agent_path: Option<String>,
    pub status: CollabAgentStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineTreeNode {
    pub node_id: String,
    pub parent_id: Option<String>,
    pub kind: SpineTreeNodeKind,
    pub status: SpineTreeNodeStatus,
    pub summary: Option<String>,
    pub memory_summary: Option<String>,
    #[serde(default)]
    pub spawn_outcome: Option<SpineSpawnOutcome>,
    pub start: u64,
    pub end: Option<u64>,
    pub context_pressure: Option<SpineNodeContextPressure>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum SpineSpawnOutcome {
    Completed,
    Errored,
    Aborted,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineNodeContextPressure {
    pub open_input_tokens: Option<i64>,
    pub current_input_tokens: Option<i64>,
    pub context_tokens: Option<i64>,
    pub problem: Option<SpineNodeContextPressureProblem>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum SpineNodeContextPressureProblem {
    MissingCurrentUsage,
    MissingOpenContextBaseline,
    CoordinateMismatch,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum SpineTreeNodeKind {
    RootEpoch,
    Task,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum SpineTreeNodeStatus {
    Live,
    Opened,
    Closed,
    Compacted,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineFeedbackScreenshot {
    pub png_base64: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineFeedbackUploadParams {
    pub thread_id: String,
    #[ts(optional = nullable)]
    pub note: Option<String>,
    #[ts(optional = nullable)]
    pub screenshots: Option<Vec<SpineFeedbackScreenshot>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SpineFeedbackUploadResponse {
    pub report_id: String,
}

/// Share the core-to-wire tree conversion between live notifications and durable history.
impl From<codex_protocol::protocol::SpineTreeUpdateEvent> for SpineTreeSnapshot {
    fn from(event: codex_protocol::protocol::SpineTreeUpdateEvent) -> Self {
        Self {
            turn_id: event.turn_id,
            snapshot_seq: event.snapshot_seq,
            active_node_id: event.active_node_id,
            settled_spawn_call_ids: event.settled_spawn_call_ids,
            settled_spawn_thread_ids: event
                .settled_spawn_thread_ids
                .iter()
                .map(ToString::to_string)
                .collect(),
            nodes: event
                .nodes
                .into_iter()
                .map(|node| SpineTreeNode {
                    node_id: node.node_id,
                    parent_id: node.parent_id,
                    kind: match node.kind {
                        codex_protocol::spine_tree::SpineTreeNodeKind::RootEpoch => {
                            SpineTreeNodeKind::RootEpoch
                        }
                        codex_protocol::spine_tree::SpineTreeNodeKind::Task => {
                            SpineTreeNodeKind::Task
                        }
                    },
                    status: match node.status {
                        codex_protocol::spine_tree::SpineTreeNodeStatus::Live => {
                            SpineTreeNodeStatus::Live
                        }
                        codex_protocol::spine_tree::SpineTreeNodeStatus::Opened => {
                            SpineTreeNodeStatus::Opened
                        }
                        codex_protocol::spine_tree::SpineTreeNodeStatus::Closed => {
                            SpineTreeNodeStatus::Closed
                        }
                        codex_protocol::spine_tree::SpineTreeNodeStatus::Compacted => {
                            SpineTreeNodeStatus::Compacted
                        }
                    },
                    summary: node.summary,
                    memory_summary: node.memory_summary,
                    spawn_outcome: node.spawn_outcome.map(|outcome| match outcome {
                        codex_protocol::spine_tree::SpineSpawnOutcome::Completed => {
                            SpineSpawnOutcome::Completed
                        }
                        codex_protocol::spine_tree::SpineSpawnOutcome::Errored => {
                            SpineSpawnOutcome::Errored
                        }
                        codex_protocol::spine_tree::SpineSpawnOutcome::Aborted => {
                            SpineSpawnOutcome::Aborted
                        }
                    }),
                    start: node.start,
                    end: node.end,
                    context_pressure: node.context_pressure.map(|pressure| {
                        SpineNodeContextPressure {
                            open_input_tokens: pressure.open_input_tokens,
                            current_input_tokens: pressure.current_input_tokens,
                            context_tokens: pressure.context_tokens,
                            problem: pressure.problem.map(|problem| match problem {
                                codex_protocol::spine_tree::SpineNodeContextPressureProblem::MissingCurrentUsage => {
                                    SpineNodeContextPressureProblem::MissingCurrentUsage
                                }
                                codex_protocol::spine_tree::SpineNodeContextPressureProblem::MissingOpenContextBaseline => {
                                    SpineNodeContextPressureProblem::MissingOpenContextBaseline
                                }
                                codex_protocol::spine_tree::SpineNodeContextPressureProblem::CoordinateMismatch => {
                                    SpineNodeContextPressureProblem::CoordinateMismatch
                                }
                            }),
                        }
                    }),
                })
                .collect(),
        }
    }
}

impl SpineSpawnProgressUpdatedNotification {
    pub(crate) fn from_event(
        event: SpineSpawnProgressEvent,
        thread_id: String,
        turn_id: String,
    ) -> Self {
        Self {
            thread_id,
            turn_id,
            call_id: event.call_id,
            tasks: event
                .tasks
                .into_iter()
                .map(|task| SpineSpawnTaskProgress {
                    ordinal: task.ordinal,
                    summary: task.summary,
                    thread_id: task.thread_id.to_string(),
                    agent_path: task.agent_path.map(String::from),
                    status: CollabAgentState::from(task.status).status,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests;
