//! Bounded previews of child activity in the Spine spawn overlay.
use super::*;
use crate::style::muted_text_style;
use codex_app_server_protocol::ServerNotification;
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;

const AGENT_ACTIVITY_PREVIEW_ITEMS: usize = 6;
const AGENT_ACTIVITY_PREVIEW_GRAPHEMES: usize = 240;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentActivityPreview {
    activity: Vec<String>,
}

impl AgentActivityPreview {
    fn from_summaries<'a>(summaries: impl Iterator<Item = &'a str>) -> Self {
        let mut activity = summaries
            .filter_map(bounded_agent_activity_summary)
            .collect::<Vec<_>>();
        if activity.len() > AGENT_ACTIVITY_PREVIEW_ITEMS {
            activity.drain(..activity.len() - AGENT_ACTIVITY_PREVIEW_ITEMS);
        }
        Self { activity }
    }

    pub(crate) fn lines_with_limit(&self, width: u16, max_lines: usize) -> Vec<Line<'static>> {
        if max_lines == 0 {
            return Vec::new();
        }
        let style = muted_text_style();
        let width = usize::from(width.max(1));
        let mut remaining = max_lines;
        let mut newest_first = Vec::new();
        for activity in self.activity.iter().rev() {
            let wrapped = textwrap::wrap(activity, width)
                .into_iter()
                .filter(|line| !line.trim().is_empty())
                .map(|line| Line::from(Span::styled(line.into_owned(), style)))
                .collect::<Vec<_>>();
            if wrapped.is_empty() {
                continue;
            }
            if wrapped.len() <= remaining {
                remaining -= wrapped.len();
                newest_first.push(wrapped);
                if remaining == 0 {
                    break;
                }
                continue;
            }
            if newest_first.is_empty() {
                if max_lines == 1 {
                    let inline_width = width.saturating_sub(1);
                    let preview = if inline_width == 0 {
                        String::new()
                    } else {
                        textwrap::wrap(activity, inline_width)
                            .first()
                            .map(|line| line.trim_end().to_string())
                            .unwrap_or_default()
                    };
                    newest_first.push(vec![Line::from(Span::styled(format!("{preview}…"), style))]);
                    break;
                }
                let mut clipped = wrapped
                    .into_iter()
                    .take(max_lines.saturating_sub(1))
                    .collect::<Vec<_>>();
                clipped.push(Line::from(Span::styled("…", style)));
                newest_first.push(clipped);
            } else if remaining > 0 {
                newest_first.push(vec![Line::from(Span::styled("…", style))]);
            }
            break;
        }
        newest_first.into_iter().rev().flatten().collect()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AgentActivityTracker {
    entries: VecDeque<AgentActivityEntry>,
    activity_seen: bool,
}

#[derive(Debug, Clone)]
struct AgentActivityEntry {
    item_id: String,
    summary_index: Option<i64>,
    summary: String,
}

/// Borrow the fields used by the preview. Background views use the same
/// classification before looking up the parent of a child notification.
enum Activity<'a> {
    Started(&'a ThreadItemPayload),
    Completed(&'a codex_app_server_protocol::ThreadItem),
    Delta {
        item_id: &'a str,
        summary_index: Option<i64>,
        text: &'a str,
    },
    Observed,
}

impl<'a> Activity<'a> {
    fn from_notification(notification: &'a ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ItemStarted(event) => Some(Self::Started(&event.item.payload)),
            ServerNotification::ItemCompleted(event) => Some(Self::Completed(&event.item)),
            ServerNotification::AgentMessageDelta(event) => Some(Self::Delta {
                item_id: &event.item_id,
                summary_index: None,
                text: &event.delta,
            }),
            ServerNotification::PlanDelta(event) => Some(Self::Delta {
                item_id: &event.item_id,
                summary_index: None,
                text: &event.delta,
            }),
            ServerNotification::ReasoningSummaryTextDelta(event) => Some(Self::Delta {
                item_id: &event.item_id,
                summary_index: Some(event.summary_index),
                text: &event.delta,
            }),
            // Raw reasoning and command output signal activity without exposing
            // their contents in the bounded preview.
            ServerNotification::CommandExecutionOutputDelta(_)
            | ServerNotification::CommandExecOutputDelta(_)
            | ServerNotification::ProcessOutputDelta(_)
            | ServerNotification::FileChangeOutputDelta(_)
            | ServerNotification::ReasoningTextDelta(_)
            | ServerNotification::ReasoningSummaryPartAdded(_)
            | ServerNotification::TerminalInteraction(_)
            | ServerNotification::McpToolCallProgress(_) => Some(Self::Observed),
            _ => None,
        }
    }
}

impl AgentActivityTracker {
    pub(crate) fn accepts(notification: &ServerNotification) -> bool {
        Activity::from_notification(notification).is_some()
    }

    pub(crate) fn apply(&mut self, notification: &ServerNotification) -> bool {
        match Activity::from_notification(notification) {
            Some(Activity::Started(item)) => {
                self.activity_seen = true;
                self.touch_started_item(item)
            }
            Some(Activity::Completed(item)) => {
                self.activity_seen = true;
                let item_id = item.id().to_string();
                let removed = self.remove_item(&item_id);
                let inserted =
                    self.push_summary(item_id, None, agent_activity_summary(&item.payload));
                removed || inserted
            }
            Some(Activity::Delta {
                item_id,
                summary_index,
                text,
            }) => self.append_delta(item_id, summary_index, text),
            Some(Activity::Observed) => {
                self.activity_seen = true;
                true
            }
            None => false,
        }
    }

    pub(crate) fn activity_seen(&self) -> bool {
        self.activity_seen
    }

    pub(crate) fn preview(&self) -> AgentActivityPreview {
        AgentActivityPreview::from_summaries(
            self.entries.iter().map(|entry| entry.summary.as_str()),
        )
    }

    fn touch_started_item(&mut self, item: &ThreadItemPayload) -> bool {
        let item_id = item.id().to_string();
        let summary = agent_activity_summary(item);
        let Some(summary) = summary.and_then(|summary| bounded_agent_activity_summary(&summary))
        else {
            return false;
        };
        if let Some(position) = self.position(&item_id, None) {
            let entry = self.entries.remove(position).expect("position must exist");
            self.entries.push_back(entry);
        } else {
            self.entries.push_back(AgentActivityEntry {
                item_id,
                summary_index: None,
                summary,
            });
            self.trim();
        }
        true
    }

    fn push_summary(
        &mut self,
        item_id: String,
        summary_index: Option<i64>,
        summary: Option<String>,
    ) -> bool {
        let Some(summary) = summary.and_then(|summary| bounded_agent_activity_summary(&summary))
        else {
            return false;
        };
        self.entries.push_back(AgentActivityEntry {
            item_id,
            summary_index,
            summary,
        });
        self.trim();
        true
    }

    fn append_delta(&mut self, item_id: &str, summary_index: Option<i64>, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        let mut entry = self
            .position(item_id, summary_index)
            .and_then(|position| self.entries.remove(position))
            .unwrap_or_else(|| AgentActivityEntry {
                item_id: item_id.to_string(),
                summary_index,
                summary: String::new(),
            });
        entry.summary.push_str(delta);
        entry.summary = truncate_activity_summary(&entry.summary);
        self.entries.push_back(entry);
        self.trim();
        true
    }

    fn remove_item(&mut self, item_id: &str) -> bool {
        let old_len = self.entries.len();
        self.entries.retain(|entry| entry.item_id != item_id);
        old_len != self.entries.len()
    }

    fn position(&self, item_id: &str, summary_index: Option<i64>) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.item_id == item_id && entry.summary_index == summary_index)
    }

    fn trim(&mut self) {
        while self.entries.len() > AGENT_ACTIVITY_PREVIEW_ITEMS {
            self.entries.pop_front();
        }
    }
}

fn agent_activity_summary(item: &ThreadItemPayload) -> Option<String> {
    let summary = match item {
        ThreadItemPayload::AgentMessage { text, .. } | ThreadItemPayload::Plan { text, .. } => text,
        ThreadItemPayload::Reasoning { summary, .. } => summary.last()?,
        ThreadItemPayload::CommandExecution { command, .. } => {
            let command = truncate_text(
                command,
                AGENT_ACTIVITY_PREVIEW_GRAPHEMES.saturating_sub("$ ".len()),
            );
            return bounded_agent_activity_summary(&format!("$ {command}"));
        }
        ThreadItemPayload::FileChange { changes, .. } => {
            return bounded_agent_activity_summary(&format!("Updated {} file(s)", changes.len()));
        }
        ThreadItemPayload::McpToolCall { server, tool, .. } => {
            return bounded_agent_activity_summary(&format!("MCP {server}/{tool}"));
        }
        ThreadItemPayload::DynamicToolCall {
            namespace, tool, ..
        } => {
            let tool = namespace
                .as_ref()
                .map(|namespace| format!("{namespace}/{tool}"))
                .unwrap_or_else(|| tool.clone());
            return bounded_agent_activity_summary(&format!("Tool {tool}"));
        }
        ThreadItemPayload::CollabAgentToolCall { tool, .. } => {
            let action = match tool {
                CollabAgentTool::SpawnAgent => "Spawned an agent",
                CollabAgentTool::SendInput => "Sent input to an agent",
                CollabAgentTool::ResumeAgent => "Resumed an agent",
                CollabAgentTool::Wait => "Waited for an agent",
                CollabAgentTool::CloseAgent => "Closed an agent",
                CollabAgentTool::SendMessage => "Sent a message to an agent",
                CollabAgentTool::FollowupTask => "Assigned a follow-up task",
                CollabAgentTool::InterruptAgent => "Interrupted an agent",
                CollabAgentTool::ListAgents => "Listed agents",
            };
            return Some(action.to_string());
        }
        ThreadItemPayload::SubAgentActivity { kind, .. } => {
            let action = match kind {
                SubAgentActivityKind::Started => "Started",
                SubAgentActivityKind::Interacted => "Contacted",
                SubAgentActivityKind::Interrupted => "Interrupted",
                SubAgentActivityKind::Completed => "Completed",
            };
            return Some(format!("{action} sub-agent"));
        }
        ThreadItemPayload::WebSearch(item) => {
            return bounded_agent_activity_summary(&format!("Web search: {}", item.query));
        }
        ThreadItemPayload::ImageView { path, .. } => {
            return bounded_agent_activity_summary(&format!("Viewed {}", path.render_for_ui()));
        }
        ThreadItemPayload::ImageGeneration(_) => return Some("Generated an image".to_string()),
        ThreadItemPayload::EnteredReviewMode { .. } => {
            return Some("Entered review mode".to_string());
        }
        ThreadItemPayload::ExitedReviewMode { .. } => {
            return Some("Exited review mode".to_string());
        }
        ThreadItemPayload::SpineTree { .. } => return None,
        ThreadItemPayload::ContextCompaction { .. } => {
            return Some("Compacted context".to_string());
        }
        ThreadItemPayload::UserMessage { .. }
        | ThreadItemPayload::HookPrompt { .. }
        | ThreadItemPayload::FunctionCallOutput { .. }
        | ThreadItemPayload::Sleep { .. } => return None,
    };
    bounded_agent_activity_summary(summary)
}

fn bounded_agent_activity_summary(summary: &str) -> Option<String> {
    let summary = truncate_text(summary, AGENT_ACTIVITY_PREVIEW_GRAPHEMES);
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    (!summary.is_empty()).then_some(summary)
}

fn truncate_activity_summary(summary: &str) -> String {
    let grapheme_count = summary.graphemes(true).count();
    if grapheme_count <= AGENT_ACTIVITY_PREVIEW_GRAPHEMES {
        summary.to_string()
    } else {
        let suffix = summary
            .graphemes(true)
            .skip(grapheme_count - AGENT_ACTIVITY_PREVIEW_GRAPHEMES + 1)
            .collect::<String>();
        format!("…{suffix}")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn activity_preview_drops_whole_older_entries_at_line_limit() {
        let preview = AgentActivityPreview::from_summaries(
            ["older one two three four five six", "newest complete"].into_iter(),
        );

        let rendered = preview
            .lines_with_limit(/*width*/ 8, /*max_lines*/ 4)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert_eq!(rendered, vec!["…", "newest", "complete"]);
    }

    #[test]
    fn activity_preview_marks_a_truncated_newest_entry() {
        let preview =
            AgentActivityPreview::from_summaries(["alpha beta gamma delta epsilon"].into_iter());

        let rendered = preview
            .lines_with_limit(/*width*/ 7, /*max_lines*/ 3)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert_eq!(rendered, vec!["alpha", "beta", "…"]);
    }

    #[test]
    fn activity_preview_preserves_text_with_a_single_line_limit() {
        let preview = AgentActivityPreview::from_summaries(["alpha beta gamma delta"].into_iter());

        let rendered = preview
            .lines_with_limit(/*width*/ 7, /*max_lines*/ 1)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert_eq!(rendered, vec!["alpha…"]);
    }

    #[test]
    fn completed_invisible_item_still_reports_removed_preview() {
        let mut tracker = AgentActivityTracker::default();
        assert!(tracker.append_delta("item-1", None, "partial response"));
        let notification = ServerNotification::ItemCompleted(
            codex_app_server_protocol::ItemCompletedNotification::new(
                ThreadId::new().to_string(),
                "turn-1".to_string(),
                ThreadItemPayload::UserMessage {
                    id: "item-1".to_string(),
                    client_id: None,
                    content: vec![],
                },
                None,
                1,
            ),
        );

        assert!(tracker.apply(&notification));
        assert_eq!(tracker.preview(), AgentActivityPreview::default());
    }

    #[test]
    fn spine_spawn_activity_tracker_bounds_entries_and_text() {
        let mut tracker = AgentActivityTracker::default();
        for index in 0..=AGENT_ACTIVITY_PREVIEW_ITEMS {
            assert!(tracker.append_delta(
                &format!("message-{index}"),
                None,
                &format!("activity {index}"),
            ));
        }
        assert_eq!(tracker.entries.len(), AGENT_ACTIVITY_PREVIEW_ITEMS);
        assert_eq!(tracker.entries.front().unwrap().item_id, "message-1");

        assert!(tracker.append_delta(
            "message-long",
            None,
            &"界".repeat(AGENT_ACTIVITY_PREVIEW_GRAPHEMES + 40),
        ));
        let summary = &tracker.entries.back().unwrap().summary;
        assert_eq!(
            summary.graphemes(true).count(),
            AGENT_ACTIVITY_PREVIEW_GRAPHEMES
        );
        assert!(summary.starts_with('…'));
    }
}
