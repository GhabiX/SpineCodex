//! Receipts of controls whose sampling never committed.

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseItem;
use spine_core::host::SPINE_NAMESPACE;
use spine_core::host::SpineTool;
use std::collections::BTreeMap;

/// Withdraws positions that the tree never reached from the model's context.
///
/// Feed it the items of one uncommitted sampling in order. The rollout keeps
/// the text the tool wrote, and no later request has carried that text yet.
#[derive(Default)]
pub(super) struct UnsavedReceipts {
    calls: BTreeMap<String, SpineTool>,
}

impl UnsavedReceipts {
    pub(super) fn withdraw(&mut self, item: &mut ResponseItem) {
        match item {
            ResponseItem::FunctionCall {
                namespace: Some(namespace),
                name,
                call_id,
                ..
            } if namespace == SPINE_NAMESPACE => {
                let tool = match name.as_str() {
                    "open" => SpineTool::Open,
                    "close" => SpineTool::Close,
                    "next" => SpineTool::Next,
                    _ => return,
                };
                self.calls.insert(call_id.clone(), tool);
            }
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                output,
                ..
            } => {
                if let Some(tool) = self.calls.remove(call_id)
                    && let FunctionCallOutputBody::Text(text) = &mut output.body
                    && spine_core::host::is_position_receipt(tool, text)
                {
                    *text = format!(
                        "Spine {} was not saved. The active branch did not change.",
                        tool.name()
                    );
                }
            }
            _ => {}
        }
    }
}
