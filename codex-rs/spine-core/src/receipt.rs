//! Tool output of a successful open, close or next.
//!
//! The first line is the fixed carrier that older sessions stored on its own.
//! The lines after it state where the transition left the model. The text is
//! written once, when the tool runs, and is never rewritten afterwards.

use crate::NodeId;
use crate::NodeKind;
use crate::NodeSnapshot;
use crate::NodeStatus;
use crate::SpineOperationFact;
use crate::SpineProjection;
use crate::SpineTool;
use crate::tools::success_carrier;

/// Longest goal shown in full, in characters. Longer goals end in `…`.
pub const MAX_SHOWN_GOAL_CHARS: usize = 200;
const MAX_SIBLING_GOAL_CHARS: usize = 60;
const MAX_SIBLINGS: usize = 8;

const CLOSED: &str = "Closed: ";
const CURRENT: &str = "Now in: ";
const EARLIER: &str = "Closed earlier in ";

/// One line, at most `max_chars` characters.
pub fn short_goal(goal: &str, max_chars: usize) -> String {
    let goal = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    if goal.chars().count() <= max_chars {
        return goal;
    }
    let kept = goal
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    format!("{}…", kept.trim_end())
}

/// Describes the tree as it will be once `operation` commits on `projection`.
///
/// Returns `None` for an operation that cannot apply there, and for spawn,
/// which has a structured receipt.
pub fn control_receipt(
    projection: &SpineProjection,
    operation: &SpineOperationFact,
) -> Option<String> {
    let node = |id: &NodeId| projection.nodes.iter().find(|node| &node.id == id);
    let cursor = node(&projection.cursor)?;
    let (tool, closed, parent) = match operation {
        SpineOperationFact::Open { .. } => (SpineTool::Open, None, cursor),
        SpineOperationFact::Close { .. } => (
            SpineTool::Close,
            Some(cursor),
            node(cursor.parent.as_ref()?)?,
        ),
        SpineOperationFact::Next { .. } => (
            SpineTool::Next,
            Some(cursor),
            node(cursor.parent.as_ref()?)?,
        ),
        SpineOperationFact::Spawn { .. } => return None,
    };

    let mut lines = vec![success_carrier(tool)?.to_string()];
    if let Some(closed) = closed {
        lines.push(format!("{CLOSED}{}", label(closed, MAX_SHOWN_GOAL_CHARS)));
    }
    let current = match operation {
        SpineOperationFact::Open { summary: goal }
        | SpineOperationFact::Next {
            next_summary: goal, ..
        } => {
            // The reducer numbers a new child the same way.
            let ordinal = u32::try_from(parent.children.len()).ok()?.checked_add(1)?;
            format!(
                "{} {}",
                parent.id.child(ordinal),
                short_goal(goal, MAX_SHOWN_GOAL_CHARS)
            )
        }
        _ => label(parent, MAX_SHOWN_GOAL_CHARS),
    };
    lines.push(format!("{CURRENT}{current}"));

    let earlier = parent
        .children
        .iter()
        .filter_map(node)
        .filter(|sibling| {
            sibling.status == NodeStatus::Closed
                && closed.is_none_or(|closed| closed.id != sibling.id)
        })
        .collect::<Vec<_>>();
    if !earlier.is_empty() {
        let shown = &earlier[earlier.len().saturating_sub(MAX_SIBLINGS)..];
        let count = if shown.len() < earlier.len() {
            format!(" (last {} of {})", shown.len(), earlier.len())
        } else {
            String::new()
        };
        let shown = shown
            .iter()
            .map(|sibling| label(sibling, MAX_SIBLING_GOAL_CHARS))
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!("{EARLIER}{}{count}: {shown}", parent.id));
    }
    Some(lines.join("\n"))
}

/// Whether `body` is a success receipt that states a position.
pub fn is_position_receipt(tool: SpineTool, body: &str) -> bool {
    let Some(rest) = success_carrier(tool)
        .and_then(|carrier| body.strip_prefix(carrier))
        .and_then(|rest| rest.strip_prefix('\n'))
    else {
        return false;
    };
    let mut lines = rest.split('\n');
    if tool != SpineTool::Open && !lines.next().is_some_and(|line| line.starts_with(CLOSED)) {
        return false;
    }
    lines.next().is_some_and(|line| line.starts_with(CURRENT))
        && lines.next().is_none_or(|line| line.starts_with(EARLIER))
        && lines.next().is_none()
}

/// Whether `body` reports success, with or without a position.
pub fn is_success_receipt(tool: SpineTool, body: &str) -> bool {
    success_carrier(tool) == Some(body) || is_position_receipt(tool, body)
}

fn label(node: &NodeSnapshot, max_goal_chars: usize) -> String {
    if node.kind == NodeKind::RootEpoch {
        return format!("{} (root)", node.id);
    }
    let goal = short_goal(node.summary.as_deref().unwrap_or_default(), max_goal_chars);
    format!("{} {goal}", node.id)
}

#[cfg(test)]
#[path = "receipt_tests.rs"]
mod tests;
