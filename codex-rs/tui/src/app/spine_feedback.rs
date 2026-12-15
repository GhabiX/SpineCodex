//! Keep the Spine report upload and its originating view together across thread switches.
use super::*;
use crate::bottom_pane::SpineFeedbackDraft;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SpineFeedbackScreenshot;
use codex_app_server_protocol::SpineFeedbackUploadParams;
use codex_app_server_protocol::SpineFeedbackUploadResponse;

impl App {
    pub(super) fn submit_spine_feedback(
        &mut self,
        app_server: &AppServerSession,
        draft: SpineFeedbackDraft,
    ) {
        if self.spine_feedback_in_flight.contains_key(&draft.thread_id) {
            self.chat_widget.add_error_message(
                "Feedback is already being submitted for this thread.".to_string(),
            );
            return;
        }
        let request_generation = self.next_spine_feedback_request_generation;
        let Some(next_generation) = request_generation.checked_add(1) else {
            self.chat_widget.add_error_message(
                "Feedback could not be submitted because the local request counter is exhausted."
                    .to_string(),
            );
            return;
        };
        self.next_spine_feedback_request_generation = next_generation;
        self.spine_feedback_in_flight
            .insert(draft.thread_id, request_generation);
        self.spine_feedback_latest_generation
            .insert(draft.thread_id, request_generation);
        self.chat_widget
            .set_spine_feedback_in_flight(draft.thread_id, /*in_flight*/ true);
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        let params = build_spine_feedback_upload_params(&draft);
        tokio::spawn(async move {
            let result = fetch_spine_feedback_upload(request_handle, params)
                .await
                .map(|response| response.report_id)
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::SpineFeedbackSubmitted {
                request_generation,
                draft,
                result,
            });
        });
    }

    pub(super) async fn handle_spine_feedback_submitted(
        &mut self,
        request_generation: u64,
        draft: SpineFeedbackDraft,
        result: Result<String, String>,
    ) {
        let thread_id = draft.thread_id;
        let parked_stores = &self.threads.parked_stores;
        let parked = self.thread_views.iter_mut().find_map(|(key, view)| {
            let key = key.filter(|key| key.thread_id == thread_id)?;
            let store = &parked_stores.get(&key)?.store;
            if !view.receives_from(store) {
                return None;
            }
            let feedback = view.parked.as_mut()?.spine_feedback.as_mut()?;
            if feedback.generation != request_generation || !feedback.in_flight {
                return None;
            }
            feedback.in_flight = false;
            view.chat_widget
                .set_spine_feedback_in_flight(thread_id, /*in_flight*/ false);
            Some((key, Arc::clone(store)))
        });
        if parked.is_none()
            && self.spine_feedback_in_flight.get(&thread_id) != Some(&request_generation)
        {
            tracing::warn!(
                thread_id = %thread_id,
                request_generation,
                "discarding stale Spine feedback completion"
            );
            return;
        }
        let event = match result {
            Ok(report_id) => FeedbackThreadEvent::SpineSuccess {
                thread_id,
                request_generation,
                report_id,
            },
            Err(error) => FeedbackThreadEvent::SpineFailure {
                request_generation,
                draft,
                error,
            },
        };
        if let Some((key, store)) = parked {
            let mut store = store.lock().await;
            store.replay_may_have_output = true;
            if event.is_one_shot_replay() {
                store.buffer_feedback_event(event);
            } else {
                store.buffer_feedback_event(event.clone());
                drop(store);
                self.handle_feedback_thread_event_in_view(Some(key), event);
            }
        } else {
            self.enqueue_thread_feedback_event(thread_id, event).await;
        }
    }
}

fn build_spine_feedback_upload_params(draft: &SpineFeedbackDraft) -> SpineFeedbackUploadParams {
    let note = draft.note.trim();
    SpineFeedbackUploadParams {
        thread_id: draft.thread_id.to_string(),
        note: (!note.is_empty()).then(|| note.to_string()),
        screenshots: Some(
            draft
                .screenshots
                .iter()
                .map(|screenshot| SpineFeedbackScreenshot {
                    png_base64: BASE64_STANDARD.encode(&screenshot.png),
                })
                .collect(),
        ),
    }
}

async fn fetch_spine_feedback_upload(
    request_handle: AppServerRequestHandle,
    params: SpineFeedbackUploadParams,
) -> Result<SpineFeedbackUploadResponse> {
    let request_id = RequestId::String(format!("spine-feedback-upload-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::SpineFeedbackUpload { request_id, params })
        .await
        .wrap_err("feedback/spineUpload failed in TUI")
}

pub(super) fn success_cell(report_id: &str) -> history_cell::WebHyperlinkHistoryCell {
    let mut issue_url =
        url::Url::parse(codex_install_context::distribution::GITHUB_ISSUE_TEMPLATE_URL)
            .expect("SpineCodex issue template URL must be valid");
    issue_url
        .query_pairs_mut()
        .append_pair("steps", &format!("Spine feedback report ID: {report_id}"));
    history_cell::WebHyperlinkHistoryCell::new(vec![
        Line::from("• Feedback submitted."),
        "".into(),
        Line::from(vec!["  Report ID: ".into(), report_id.to_string().bold()]),
        "".into(),
        Line::from("  Open a SpineCodex issue using this report ID:"),
        Line::from(vec!["  ".into(), issue_url.to_string().cyan().underlined()]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn build_spine_feedback_upload_params_wraps_screenshots_for_optional_wire_field() {
        let thread_id = ThreadId::new();
        let draft = SpineFeedbackDraft {
            thread_id,
            note: "  report note  ".to_string(),
            screenshots: vec![crate::clipboard_paste::PreparedFeedbackScreenshot {
                png: b"png".to_vec(),
                width: 1,
                height: 1,
            }],
        };

        assert_eq!(
            build_spine_feedback_upload_params(&draft),
            SpineFeedbackUploadParams {
                thread_id: thread_id.to_string(),
                note: Some("report note".to_string()),
                screenshots: Some(vec![SpineFeedbackScreenshot {
                    png_base64: "cG5n".to_string(),
                }]),
            }
        );
        let without_screenshot = SpineFeedbackDraft {
            screenshots: Vec::new(),
            ..draft
        };
        assert_eq!(
            build_spine_feedback_upload_params(&without_screenshot),
            SpineFeedbackUploadParams {
                thread_id: thread_id.to_string(),
                note: Some("report note".to_string()),
                screenshots: Some(Vec::new()),
            }
        );
    }
}
