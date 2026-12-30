use super::message_from_response_item;
use crate::session::turn::get_last_assistant_message_from_turn;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use spine_core::host::RawBoundary;
use spine_core::host::SourceInput;
use spine_core::host::SpineChar;

/// A completed local compact can still contain only progress or reasoning.
pub(crate) fn local_compaction_summary(output: &[ResponseItem]) -> Option<String> {
    get_last_assistant_message_from_turn(output.iter().filter(|item| {
        matches!(
            item,
            ResponseItem::Message {
                phase: None | Some(MessagePhase::FinalAnswer),
                ..
            }
        )
    }))
}

pub(crate) fn response_item_to_source(
    item: &ResponseItemEnvelope,
    boundary: RawBoundary,
) -> (SourceInput, ResponseItemEnvelope) {
    // Reserve the recorded position for old sampling, tool and audio references.
    // Only a committed replacement history supplies the compacted context.
    if item
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.compaction_output)
    {
        return (SourceInput::RawOnly(boundary), item.clone());
    }
    let mut source_item = item.clone();
    if let ResponseItem::Reasoning { content, .. } = &mut source_item.item
        && content.is_none()
    {
        // Request serialization omits an empty reasoning content list. Preserve that wire shape
        // after rollout replay, where an omitted field deserializes as `None`.
        *content = Some(Vec::new());
    }
    let character = match &item.item {
        ResponseItem::Message { .. } | ResponseItem::Reasoning { .. } => {
            SpineChar::Message(message_from_response_item(boundary.0 as usize, item))
        }
        _ => SpineChar::Opaque { boundary },
    };
    (SourceInput::Context(character), source_item)
}
