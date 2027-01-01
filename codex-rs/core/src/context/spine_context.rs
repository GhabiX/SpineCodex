use super::ContextualUserFragment;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use spine_core::host::MAX_SHOWN_GOAL_CHARS;
use spine_core::host::NodeContextCost;
use spine_core::host::NodeId;
use spine_core::host::SpawnOutcome;
use spine_core::host::SpawnTask;
use spine_core::host::short_goal;

/// Maximum serialized bytes for one complete Spine-owned provider input value.
///
/// `spine_model_item_wire_bytes` serializes the exact `{"input":[item]}`
/// Responses value, including JSON escaping and structural framing. The shared
/// Spine contract reserves additional provider-created framing tokens so the
/// complete item remains strictly below 10K tokens.
pub(crate) const MAX_SPINE_MODEL_ITEM_WIRE_BYTES: usize =
    spine_core::host::MAX_MODEL_VISIBLE_PROVIDER_VALUE_BYTES;

/// Synthetic fragments leave a 1,000-byte allowance for the enclosing
/// `ResponseItem` JSON representation checked at the final model-item gate.
pub(crate) const MAX_SPINE_FRAGMENT_BYTES: usize = 8_000;

pub(crate) struct SpineMultiAgentModeInstructions(String);

impl SpineMultiAgentModeInstructions {
    pub(crate) fn new(prompt: &str) -> Self {
        Self(prompt.to_string())
    }
}

impl ContextualUserFragment for SpineMultiAgentModeInstructions {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("multi_agent.mode_instructions".to_string())
    }
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (MULTI_AGENT_MODE_OPEN_TAG, MULTI_AGENT_MODE_CLOSE_TAG)
    }

    fn body(&self) -> ContentItem {
        input_text(self.0.clone())
    }
}

macro_rules! impl_fragment {
    ($name:ident, $role:literal, $start:literal, $end:literal) => {
        impl ContextualUserFragment for $name {
            fn content_kind(&self) -> ContentItemKind {
                ContentItemKind(concat!("spine.", stringify!($name)).to_string())
            }
            fn role(&self) -> &'static str {
                $role
            }

            fn markers(&self) -> (&'static str, &'static str) {
                Self::type_markers()
            }

            fn body(&self) -> ContentItem {
                input_text(self.body.clone())
            }

            fn type_markers() -> (&'static str, &'static str) {
                ($start, $end)
            }
        }
    };
}

/// Tells the model which node it is in. The sentences are the agreed wording;
/// only the node numbers and goals vary.
pub(crate) struct SpineNodeFragment {
    body: String,
}

impl SpineNodeFragment {
    /// Starts `node_id`. `parent` is `None` when the parent is the root.
    pub(crate) fn new(
        node_id: &NodeId,
        goal: &str,
        parent: Option<(&NodeId, &str)>,
        _context_cost: NodeContextCost,
        prompt: &str,
    ) -> Result<Self, String> {
        let goal = goal.trim();
        let (place, parent) = match parent {
            Some((id, goal)) => {
                let goal = short_goal(goal, MAX_SHOWN_GOAL_CHARS);
                let stop = if goal.ends_with(['.', '!', '?', '…', '。', '！', '？']) {
                    ""
                } else {
                    "."
                };
                (format!("part of {id}: {goal}{stop}"), id.to_string())
            }
            None => (
                "directly under the root.".to_string(),
                "the root".to_string(),
            ),
        };
        let text = format!(
            "You are now in task {node_id}: {goal}\n\
             It is {place} Keep this task to this one goal. What you do from here belongs to it \
             until you finish it; then your conclusion takes the place of that work and returns \
             to {parent}. If a piece turns out to have a goal of its own, open a task for it \
             inside this one. When this goal is met, move on to the next task beside it, or close \
             it and go back to {parent}."
        );
        let prompt = prompt.trim();
        // The model has no other sign of where it is, so a configured prompt that
        // does not fit is left out rather than failing the marker.
        if !prompt.is_empty()
            && let Ok(prompted) = Self::marker(node_id, &format!("{text}\n{prompt}"))
            && validate_spine_model_item(&ContextualUserFragment::into(Self {
                body: prompted.body.clone(),
            }))
            .is_ok()
        {
            return Ok(prompted);
        }
        Self::marker(node_id, &text)
    }

    /// Returns to `node_id` after `closed`. `goal` is `None` for the root.
    pub(crate) fn returned(
        node_id: &NodeId,
        goal: Option<&str>,
        closed: &NodeId,
    ) -> Result<Self, String> {
        let text = match goal {
            Some(goal) => format!(
                "You are back in task {node_id}: {}\n\
                 {closed} is finished, and its conclusion is above. Continue with what this goal \
                 still needs. If a piece has a goal of its own, open another task for it here. \
                 Once the goal is met, move on to the next task beside it, or close it.",
                short_goal(goal, MAX_SHOWN_GOAL_CHARS),
            ),
            None => format!(
                "You are back at the root. {closed} is finished, and its conclusion is above."
            ),
        };
        Self::marker(node_id, &text)
    }

    fn marker(node_id: &NodeId, text: &str) -> Result<Self, String> {
        let body = format!(" id=\"{node_id}\">\n{text}\n");
        checked_fragment("node", "<spine_node", body, "</spine_node>").map(|body| Self { body })
    }
}

impl_fragment!(
    SpineNodeFragment,
    "developer",
    "<spine_node",
    "</spine_node>"
);

pub(crate) struct SpineMemoryFragment {
    body: String,
}

impl SpineMemoryFragment {
    pub(crate) fn new(
        owner_node: &NodeId,
        goal: Option<&str>,
        memory: &str,
    ) -> Result<Self, String> {
        let fragment = |goal: &str| {
            let body = format!(" node_id=\"{owner_node}\"{goal}>\n{memory}\n");
            checked_fragment("memory", "<spine_memory", body, "</spine_memory>")
                .map(|body| Self { body })
        };
        let goal = short_goal(goal.unwrap_or_default(), MAX_SHOWN_GOAL_CHARS);
        if !goal.is_empty() {
            let goal = format!(" goal=\"{}\"", escape_xml_attribute(&goal));
            // A memory that fits without its goal must not fail because of it.
            if let Ok(labelled) = fragment(&goal)
                && validate_spine_model_item(&ContextualUserFragment::into(Self {
                    body: labelled.body.clone(),
                }))
                .is_ok()
            {
                return Ok(labelled);
            }
        }
        fragment("")
    }
}

/// Compaction drops developer messages except these, the memory of closed nodes.
pub(crate) fn is_spine_memory_message(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::Message { role, content, .. }
            if role == "developer"
                && matches!(
                    content.as_slice(),
                    [ContentItem::InputText { text }] if SpineMemoryFragment::matches_text(text)
                )
    )
}

impl_fragment!(
    SpineMemoryFragment,
    "developer",
    "<spine_memory",
    "</spine_memory>"
);

pub(crate) struct SpineSpawnEvidenceFragment {
    body: String,
}

impl SpineSpawnEvidenceFragment {
    pub(crate) fn new(
        owner_node: &NodeId,
        task: &SpawnTask,
        outcome: SpawnOutcome,
        diagnostic: Option<&str>,
        execution_ref: Option<&str>,
    ) -> Result<Self, String> {
        let evidence = serde_json::to_string_pretty(&serde_json::json!({
            "summary": task.summary,
            "prompt": task.prompt,
            "outcome": outcome,
            "diagnostic": diagnostic,
            "execution_ref": execution_ref,
        }))
        .map_err(|error| format!("failed to render Spine spawn evidence: {error}"))?;
        let body = format!(" node_id=\"{owner_node}\">\n{evidence}\n");
        checked_fragment(
            "spawn evidence",
            "<spine_spawn_evidence",
            body,
            "</spine_spawn_evidence>",
        )
        .map(|body| Self { body })
    }
}

impl_fragment!(
    SpineSpawnEvidenceFragment,
    "user",
    "<spine_spawn_evidence",
    "</spine_spawn_evidence>"
);

pub(crate) struct SpineUserAnchor(u64);

impl SpineUserAnchor {
    pub(crate) fn new(anchor: u64) -> Self {
        Self(anchor)
    }

    pub(crate) fn prepend_to(self, item: &mut ResponseItem) {
        let ResponseItem::Message { role, content, .. } = item else {
            return;
        };
        if role != "user" {
            return;
        }
        let prefix = self
            .render()
            .into_text()
            .expect("Spine user anchors are text");
        if let Some(ContentItem::InputText { text }) = content
            .iter_mut()
            .find(|item| matches!(item, ContentItem::InputText { .. }))
        {
            text.insert_str(0, &prefix);
        } else {
            let Some(mut content) = to_annotated_content(item) else {
                unreachable!("the user message variant was checked before inserting its anchor");
            };
            content.insert(
                0,
                AnnotatedContent::text(prefix, self.content_kind(), self.content_metadata()),
            );
            set_annotated_content(item, content);
        }
    }
}

impl ContextualUserFragment for SpineUserAnchor {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("spine.user_anchor".to_string())
    }
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn body(&self) -> ContentItem {
        input_text(self.0.to_string())
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("[U", "]\n")
    }

    fn matches_text(text: &str) -> bool {
        text.trim()
            .strip_prefix("[U")
            .and_then(|body| body.strip_suffix(']'))
            .is_some_and(|body| body.parse::<u64>().is_ok())
    }
}

pub(crate) fn spine_model_item_wire_bytes(item: &ResponseItem) -> Result<usize, String> {
    serde_json::to_vec(&serde_json::json!({ "input": [item] }))
        .map(|encoded| encoded.len())
        .map_err(|error| format!("failed to serialize Spine provider input item: {error}"))
}

pub(crate) fn validate_spine_model_item(item: &ResponseItem) -> Result<(), String> {
    let wire_bytes = spine_model_item_wire_bytes(item)?;
    if wire_bytes > MAX_SPINE_MODEL_ITEM_WIRE_BYTES {
        return Err(format!(
            "Spine model provider value is {wire_bytes} bytes; maximum is \
             {MAX_SPINE_MODEL_ITEM_WIRE_BYTES}"
        ));
    }
    Ok(())
}

fn checked_fragment(
    kind: &'static str,
    start: &'static str,
    body: String,
    end: &'static str,
) -> Result<String, String> {
    let rendered_bytes = start
        .len()
        .saturating_add(body.len())
        .saturating_add(end.len());
    if rendered_bytes > MAX_SPINE_FRAGMENT_BYTES {
        return Err(format!(
            "Spine {kind} fragment is {rendered_bytes} bytes; maximum is {MAX_SPINE_FRAGMENT_BYTES}"
        ));
    }
    Ok(body)
}

fn escape_xml_attribute(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
#[path = "spine_context_tests.rs"]
mod tests;
