//! What the model keeps of a reply whose control has taken effect.

use crate::context::ContextualUserFragment;
use crate::context::SpineNodeFragment;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ResponseItem;
use spine_core::host::ExecutionOrigin;
use spine_core::host::MemorySlot;
use spine_core::host::NodeKind;
use spine_core::host::SamplingCommit;
use spine_core::host::SpineOperationFact;
use spine_core::host::SpineProjection;

/// Row edits that settle the control committed by `commit`, if there is one.
///
/// The tree already holds what `open`, `close` and `next` did, so the call, its
/// receipt and the reasoning of that reply leave the model's context. Everything
/// else in the reply stays. The marker of the new node stands for `open` and
/// `next`; for `close`, a marker in the first row that leaves says where it
/// returned to, so that it comes before what ran beside the call.
/// The rollout and the tree keep the whole reply.
pub(super) fn settled_rows<'a, K>(
    projection: &SpineProjection,
    commit: &SamplingCommit,
    reply: impl IntoIterator<Item = (K, &'a ResponseItem)>,
) -> Vec<(K, Option<ResponseItemEnvelope>)> {
    let Some((control, mut marker)) = commit.executions.iter().find_map(|execution| {
        let ExecutionOrigin::Direct { execution_ref } = &execution.origin;
        let marker = match execution.operation {
            SpineOperationFact::Open { .. } | SpineOperationFact::Next { .. } => None,
            SpineOperationFact::Close { .. } => Some(return_marker(projection, commit)?),
            SpineOperationFact::Spawn { .. } => return None,
        };
        Some((execution_ref.as_str(), marker))
    }) else {
        return Vec::new();
    };
    reply
        .into_iter()
        .filter_map(|(key, item)| match item {
            ResponseItem::Reasoning { .. } => Some((key, marker.take())),
            ResponseItem::FunctionCall { call_id, .. } if call_id == control => {
                Some((key, marker.take()))
            }
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                ..
            } if call_id == control => Some((key, None)),
            _ => None,
        })
        .collect()
}

/// Words the return from the node whose own memory was written by `commit`.
fn return_marker(
    projection: &SpineProjection,
    commit: &SamplingCommit,
) -> Option<ResponseItemEnvelope> {
    let closed = projection.nodes.iter().find(|node| {
        matches!(
            node.memory.as_ref().and_then(|memory| memory.last()),
            Some(MemorySlot::Summary { owner_node, source, .. })
                if *owner_node == node.id
                    && commit.pre_boundary.ordinal() < source.start.0
                    && source.end.0 <= commit.post_boundary.ordinal()
        )
    })?;
    let parent_id = closed.parent.as_ref()?;
    let parent = projection.nodes.iter().find(|node| node.id == *parent_id)?;
    let goal =
        (parent.kind == NodeKind::Task).then(|| parent.summary.as_deref().unwrap_or_default());
    let marker = SpineNodeFragment::returned(parent_id, goal, &closed.id).ok()?;
    Some(ContextualUserFragment::into(marker).into())
}
