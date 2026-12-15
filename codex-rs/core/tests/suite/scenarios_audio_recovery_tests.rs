//! Responses can measure a different duration than the local preflight.

use super::super::audio_duration_store::TestAudioDurationStore;
use super::super::audio_truncation::pcm_wav_data_url_at_rate;
use super::*;
use anyhow::Context as _;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::models::AudioReference;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::ThreadHistoryMode;
use core_test_support::responses;
use core_test_support::responses::mount_response_sequence;
use core_test_support::test_codex::spine_test_codex;
use pretty_assertions::assert_eq;
use test_case::test_case;
use wiremock::ResponseTemplate;

const COMBINED: &str = "The combined audio input is too large.";

fn audio_thread() -> TestCodexBuilder {
    audio_session(/*spine*/ false)
}

fn audio_session(spine: bool) -> TestCodexBuilder {
    let builder = if spine {
        spine_test_codex()
    } else {
        test_codex()
    };
    builder
        .with_model_info_override("gpt-5.5", |model| {
            model.input_modalities.push(InputModality::Audio)
        })
        .with_image_store(Arc::new(RecordingFileAttachmentStore {
            audio_duration_ms: Some(30_000),
            ..Default::default()
        }))
}

async fn submit(test: &TestCodex, ids: &[&str]) -> Result<Option<String>> {
    let clips = ids.iter().map(|id| AudioReference::File {
        file_id: (*id).into(),
    });
    submit_clips(test, clips).await
}

async fn submit_clips(
    test: &TestCodex,
    clips: impl IntoIterator<Item = AudioReference>,
) -> Result<Option<String>> {
    let mut input = vec![text("Preserve this transcript.")];
    input.extend(clips.into_iter().map(|audio| UserInput::Audio { audio }));
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(input))
        .await?;
    Ok(wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.error.as_ref().map(|e| e.message.clone())),
        _ => None,
    })
    .await)
}

fn accepted(id: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_assistant_message(id, "Heard it."),
        ev_completed(id),
    ]))
}

fn spine_call(id: &str, name: &str, args: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_response_created(id),
        ev_function_call_with_namespace(id, "spine", name, args),
        ev_completed(id),
    ]))
}

fn rejection(message: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({
        "error": {"type": "invalid_request_error", "code": "audio_too_large", "param": "input", "message": message}
    }))
}

fn streamed_rejection(content: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_response_created("rejected"),
        responses::ev_message_item_added("partial", content),
        json!({"type": "response.failed", "response": {
            "error": {"code": "audio_too_large", "message": COMBINED}
        }}),
    ]))
}

#[test_case(false; "native")]
#[test_case(true; "Spine")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measured_audio_reaches_the_second_request(spine: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(&server, vec![accepted("first"), accepted("second")]).await;
    let test = audio_session(spine)
        .with_image_store(Arc::new(TestAudioDurationStore {
            measure_short_clips: true,
            ..Default::default()
        }))
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(submit(&test, &["file_audio_1"]).await?, None);
    assert_eq!(submit(&test, &["file_audio_7"]).await?, None);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].message_input_audio_file_ids("user"),
        ["file_audio_1", "file_audio_7"]
    );
    Ok(())
}

#[test_case(false, false; "native upload")]
#[test_case(true, false; "Spine upload")]
#[test_case(false, true; "native inline")]
#[test_case(true, true; "Spine inline")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_audio_stays_out_of_follow_up_and_resume(spine: bool, inline: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "invalid_audio_data", "message": "Invalid recording."}
            })),
            accepted("next"),
            accepted("resumed"),
        ],
    )
    .await;
    let test = audio_session(spine).build_with_auto_env(&server).await?;
    let clip = if inline {
        AudioReference::Inline {
            audio_url: pcm_wav_data_url_at_rate(/*sample_rate*/ 100, 3_000),
        }
    } else {
        AudioReference::File {
            file_id: "bad".into(),
        }
    };
    assert!(submit_clips(&test, [clip]).await?.is_some());
    test.submit_text_turn("Continue.").await?;
    let resumed = audio_session(spine)
        .restart_with_auto_env(&server, &test)
        .await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].message_input_audio_file_ids("user").len(),
        usize::from(!inline)
    );
    assert_eq!(
        requests[0].message_input_audio_urls("user").len(),
        usize::from(inline)
    );
    for request in &requests[1..] {
        assert!(request.body_contains_text("Preserve this transcript."));
        assert!(request.message_input_audio_file_ids("user").is_empty());
        assert!(request.message_input_audio_urls("user").is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paginated_spine_fork_excludes_rejected_recordings_after_eviction() -> Result<()> {
    use codex_core::ThreadEvictionOutcome;
    use core_test_support::ThreadIdle;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = audio_session(/*spine*/ true)
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_spine_spawn()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2)
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable multi agent");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
        })
        .build_with_auto_env(&server)
        .await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    let spawn = ev_function_call_with_namespace(
        "spawn",
        "collaboration",
        "spawn_agent",
        r#"{"message":"Review the recording.","task_name":"reviewer","fork_turns":"all"}"#,
    );
    let mock = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "invalid_audio_data", "message": "Invalid recording."}
            })),
            accepted("good"),
            responses::sse_response(sse(vec![
                ev_response_created("spawn"),
                spawn,
                ev_completed("spawn"),
            ])),
            accepted("first"),
            accepted("second"),
            accepted("resumed"),
        ],
    )
    .await;
    assert!(submit(&test, &["bad"]).await?.is_some());
    assert_eq!(submit(&test, &["good"]).await?, None);
    test.submit_text_turn("Ask a reviewer to check the recording.")
        .await?;
    let id = tokio::time::timeout(std::time::Duration::from_secs(10), created.recv()).await??;
    let child = test.thread_manager.get_thread(id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    ThreadIdle::wait(&child).await;

    assert_eq!(
        test.thread_manager.try_evict_v2_thread(child).await?,
        ThreadEvictionOutcome::Evicted
    );
    test.thread_manager
        .ensure_multi_agent_v2_child_loaded(id)
        .await?;
    let child = test.thread_manager.get_thread(id).await?;
    child
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text("Continue.")]))
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let child_id = id.to_string();
    let requests = mock.requests();
    let recordings = requests
        .iter()
        .filter(|request| request.header("thread-id").as_deref() == Some(child_id.as_str()))
        .map(|request| request.message_input_audio_file_ids("user"))
        .collect::<Vec<_>>();
    assert_eq!(recordings, [vec!["good"], vec!["good"]]);
    Ok(())
}

#[test_case(false, ThreadHistoryMode::Legacy; "native")]
#[test_case(true, ThreadHistoryMode::Legacy; "Spine")]
#[test_case(false, ThreadHistoryMode::Paginated; "native paginated")]
#[test_case(true, ThreadHistoryMode::Paginated; "Spine paginated")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn combined_audio_limit_retries_with_only_the_current_clip(
    spine: bool,
    mode: ThreadHistoryMode,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            rejection(COMBINED),
            accepted("retry"),
            accepted("resumed"),
        ],
    )
    .await;
    let builder = || audio_session(spine).with_history_mode(mode);
    let test = builder().build_with_auto_env(&server).await?;
    let first = pcm_wav_data_url_at_rate(/*sample_rate*/ 100, 3_000);
    let current = pcm_wav_data_url_at_rate(/*sample_rate*/ 100, 3_002);
    for clip in [&first, &current] {
        let audio = AudioReference::Inline {
            audio_url: clip.clone(),
        };
        assert_eq!(submit_clips(&test, [audio]).await?, None);
    }
    let resumed = builder().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].message_input_audio_urls("user") == [first.clone()]);
    assert!(requests[1].message_input_audio_urls("user") == [first, current.clone()]);
    for request in &requests[2..] {
        assert!(request.message_input_audio_urls("user") == [current.clone()]);
    }
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy, false; "legacy rejected")]
#[test_case(ThreadHistoryMode::Legacy, true; "legacy previously sampled")]
#[test_case(ThreadHistoryMode::Paginated, false; "paginated rejected")]
#[test_case(ThreadHistoryMode::Paginated, true; "paginated previously sampled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spine_inline_rejection_in_a_nested_scope_preserves_sampled_audio(
    mode: ThreadHistoryMode,
    previously_sampled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            spine_call("outer", "open", r#"{"summary":"Investigate"}"#),
            spine_call("inner", "open", r#"{"summary":"Listen"}"#),
            accepted("opened"),
            ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "invalid_audio_data", "message": "Invalid recording."}
            })),
            accepted("next"),
            spine_call("close", "close", r#"{"memory":"Transcript only."}"#),
            accepted("done"),
        ],
    )
    .await;
    let builder = || audio_session(/*spine*/ true).with_history_mode(mode);
    let test = builder().build_with_auto_env(&server).await?;
    let audio = AudioReference::Inline {
        audio_url: pcm_wav_data_url_at_rate(/*sample_rate*/ 100, 3_000),
    };
    assert_eq!(
        submit_clips(&test, previously_sampled.then_some(audio.clone())).await?,
        None
    );
    assert!(
        submit_clips(&test, (!previously_sampled).then_some(audio))
            .await?
            .is_some()
    );
    test.submit_text_turn("Continue with text.").await?;
    let resumed = builder().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("Close the inner task.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 7);
    assert_eq!(requests[3].message_input_audio_urls("user").len(), 1);
    for request in &requests[4..] {
        assert_eq!(
            request.message_input_audio_urls("user").len(),
            usize::from(previously_sampled)
        );
    }
    assert_eq!(
        requests[6].function_call_output_text("close").as_deref(),
        Some("Spine close accepted.")
    );
    assert!(requests[6].body_contains_text("Transcript only."));
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy; "legacy")]
#[test_case(ThreadHistoryMode::Paginated; "paginated")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spine_audio_retry_preserves_the_open_scope(mode: ThreadHistoryMode) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            spine_call("open", "open", r#"{"summary":"Listen"}"#),
            responses::sse_response(sse(vec![
                responses::ev_reasoning_item("stale", &["Earlier reasoning"], &[]),
                ev_assistant_message("child", "Private child notes."),
                ev_completed("child"),
            ])),
            rejection(COMBINED),
            streamed_rejection(""),
            spine_call("close", "close", r#"{"memory":"Recording verified."}"#),
            accepted("done"),
            accepted("resumed"),
        ],
    )
    .await;
    let builder = || audio_session(/*spine*/ true).with_history_mode(mode);
    let test = builder().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["old", "old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?, None);
    let resumed = builder().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("Continue.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[2].message_input_audio_file_ids("user"),
        ["old", "old", "recent", "current"]
    );
    assert_eq!(
        requests[3].message_input_audio_file_ids("user"),
        ["old", "recent", "current"]
    );
    assert_eq!(requests[2].inputs_of_type("reasoning").len(), 1);
    assert!(requests[4].body_contains_text("Private child notes."));
    assert_eq!(
        requests[5].function_call_output_text("close").as_deref(),
        Some("Spine close accepted.")
    );
    for request in &requests[4..] {
        assert_eq!(
            request.message_input_audio_file_ids("user"),
            ["recent", "current"]
        );
        assert!(request.inputs_of_type("reasoning").is_empty());
    }
    for request in &requests[5..] {
        assert!(request.body_contains_text("Recording verified."));
        assert!(!request.body_contains_text("Private child notes."));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn underestimated_audio_evicts_one_occurrence_per_checkpoint() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            responses::sse_response(sse(vec![
                responses::ev_reasoning_item("stale", &["Earlier reasoning"], &[]),
                ev_assistant_message("first", "Heard it."),
                ev_completed("first"),
            ])),
            rejection(COMBINED),
            streamed_rejection(""),
            accepted("fits"),
            accepted("follow-up"),
            accepted("resumed"),
        ],
    )
    .await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["old", "old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?, None);
    test.submit_text_turn("Continue.").await?;
    let resumed = audio_thread().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 6);
    let expected: &[&[&str]] = &[
        &["old", "old", "recent"],
        &["old", "old", "recent", "current"],
        &["old", "recent", "current"],
        &["recent", "current"],
        &["recent", "current"],
        &["recent", "current"],
    ];
    for (i, (request, ids)) in requests.iter().zip(expected).enumerate() {
        assert_eq!(request.message_input_audio_file_ids("user"), *ids);
        assert!(request.body_contains_text("Preserve this transcript."));
        assert_eq!(
            request.inputs_of_type("reasoning").len(),
            usize::from(i == 1)
        );
        let window = request
            .header("x-codex-window-id")
            .context("missing window ID")?;
        assert!(
            window.ends_with([":0", ":0", ":1", ":2", ":2", ":2"][i]),
            "{i}: {window}"
        );
    }
    insta::assert_snapshot!(
        "combined_audio_retry",
        context_snapshot::format_request_history_snapshot(
            "Each combined rejection permanently evicts one historical occurrence. Follow-up and restart keep the same surviving clips.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[test_case(true, false; "only the accepted retry survives")]
#[test_case(false, false; "evicted clips and the invalid replacement all stay out")]
#[test_case(true, true; "Spine keeps only the accepted retry")]
#[test_case(false, true; "Spine evicts the old clips and the invalid replacement")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_rejection_after_preflight_reconciles_both_edits(
    accepted_retry: bool,
    spine: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            rejection(COMBINED),
            if accepted_retry {
                accepted("fits")
            } else {
                rejection("The audio input is too long.")
            },
            accepted("resumed"),
        ],
    )
    .await;
    // Two eight-minute clips fit the local estimate, three do not.
    let builder = || {
        audio_session(spine).with_image_store(Arc::new(RecordingFileAttachmentStore {
            audio_duration_ms: Some(480_000),
            ..Default::default()
        }))
    };
    let test = builder().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?.is_none(), accepted_retry);
    let resumed = builder().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    let after: &[&str] = if accepted_retry { &["current"] } else { &[] };
    let expected: &[&[&str]] = &[
        &["old", "recent"],
        &["recent", "current"],
        &["current"],
        after,
    ];
    assert_eq!(requests.len(), expected.len());
    for (request, expected) in requests.iter().zip(expected) {
        assert_eq!(request.message_input_audio_file_ids("user"), *expected);
    }
    Ok(())
}

#[test_case("The audio input is too long.", &["good"], false; "per recording duration")]
#[test_case("The audio input is too long.", &["good"], true; "Spine per recording duration")]
#[test_case("The audio input is too large.", &["good"], false; "per recording size")]
#[test_case("Audio size limit exceeded.", &["good", "new"], false; "unknown limit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_audio_errors_never_retry_or_drop_valid_history(
    message: &str,
    surviving: &[&str],
    spine: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![accepted("first"), rejection(message), accepted("follow-up")],
    )
    .await;
    let test = audio_session(spine).build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["good"]).await?, None);
    assert!(submit(&test, &["new"]).await?.is_some());
    assert_eq!(mock.requests().len(), 2);
    test.submit_text_turn("What did you hear?").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].message_input_audio_file_ids("user"), surviving);
    Ok(())
}

#[test_case(true; "already streamed output")]
#[test_case(false; "three unsuccessful retries")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_retries_stop_after_visible_output_or_three_evictions(partial: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = vec![accepted("first")];
    if partial {
        replies.push(streamed_rejection("I heard"));
    } else {
        // A response ID and an empty item header aren't visible output.
        replies.push(streamed_rejection(""));
        replies.extend((0..3).map(|_| rejection(COMBINED)));
    }
    let before_resume = replies.len();
    replies.push(accepted("resumed"));
    let mock = mount_response_sequence(&server, replies).await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    let ids = ["a", "b", "c", "d", "e"];
    assert_eq!(submit(&test, &ids[..4]).await?, None);
    let error = submit(&test, &ids[4..])
        .await?
        .context("expected aggregate rejection")?;
    assert!(error.contains("send fewer recordings together"), "{error}");
    assert_eq!(mock.requests().len(), before_resume);
    let resumed = audio_thread().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    for (removed, request) in requests[1..before_resume].iter().enumerate() {
        assert_eq!(request.message_input_audio_file_ids("user"), ids[removed..]);
    }
    let last = &requests[before_resume];
    let evicted = if partial { 0 } else { 3 };
    assert_eq!(last.message_input_audio_file_ids("user"), ids[evicted..]);
    let window = last
        .header("x-codex-window-id")
        .context("missing restored window ID")?;
    assert!(window.ends_with(&format!(":{evicted}")), "{window}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_audio_stays_together_until_a_later_text_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![rejection(COMBINED), rejection(COMBINED), accepted("fits")],
    )
    .await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    assert!(submit(&test, &["a", "b"]).await?.is_some());
    assert_eq!(mock.requests().len(), 1);
    test.submit_text_turn("Try again.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].message_input_audio_file_ids("user"), ["a", "b"]);
    assert_eq!(requests[1].message_input_audio_file_ids("user"), ["a", "b"]);
    assert_eq!(requests[2].message_input_audio_file_ids("user"), ["b"]);
    Ok(())
}

#[test_case(RemoteCompactionSupport::V2, false; "remote")]
#[test_case(RemoteCompactionSupport::V2, true; "remote then expired file")]
#[test_case(RemoteCompactionSupport::Unsupported, false; "local")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_limit_during_compaction_retries_the_private_prompt(
    mode: RemoteCompactionSupport,
    expire: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let remote = mode == RemoteCompactionSupport::V2;
    let summary = if remote {
        json!({"type":"response.output_item.done","item":{"type":"compaction","encrypted_content":"AUDIO_SUMMARY"}})
    } else {
        ev_assistant_message("answer", "Summary of the recordings.")
    };
    let mut replies = vec![accepted("first"), rejection(COMBINED)];
    if expire {
        replies.push(
            ResponseTemplate::new(404)
                .set_body_string("Invalid input: Unknown `file_id` in input content."),
        );
    }
    replies.extend([
        responses::sse_response(sse(vec![summary, ev_completed("compacted")])),
        accepted("after"),
    ]);
    let mock = mount_response_sequence(&server, replies).await;
    let test = audio_thread()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config
                .model_provider
                .capabilities
                .get_or_insert_default()
                .remote_compaction = Some(mode);
        })
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(submit(&test, &["old", "new"]).await?, None);
    test.codex.submit(Op::Compact).await?;
    let done = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.clone()),
        _ => None,
    })
    .await;
    assert!(done.error.is_none(), "{done:?}");
    test.submit_text_turn("Continue.").await?;
    let requests = mock.requests();
    let after = 3 + usize::from(expire);
    assert_eq!(requests.len(), after + 1);
    assert_eq!(
        requests[1].message_input_audio_file_ids("user"),
        ["old", "new"]
    );
    assert_eq!(requests[2].message_input_audio_file_ids("user"), ["new"]);
    for request in &requests[1..after] {
        assert!(request.body_contains_text("Preserve this transcript."));
        assert_eq!(
            request.inputs_of_type("compaction_trigger").len(),
            usize::from(remote)
        );
    }
    if remote {
        let kept = if expire { "old" } else { "new" };
        assert_eq!(
            requests[after - 1].message_input_audio_file_ids("user"),
            [kept]
        );
        assert_eq!(requests[after].message_input_audio_file_ids("user"), [kept]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_retry_protects_the_active_upload_and_unsampled_tool_output() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            responses::sse_response(sse(vec![
                responses::ev_function_call("listen", "recording", "{}"),
                ev_completed("requested"),
            ])),
            rejection(COMBINED),
            rejection(COMBINED),
            accepted("follow-up"),
        ],
    )
    .await;
    let test = audio_thread()
        .with_config(|config| {
            config.allow_persistent_dynamic_tool_updates = true;
            config
                .features
                .disable(Feature::FileBackedToolAudio)
                .expect("use inline tool audio");
        })
        .with_model_info_override("gpt-5.5", |model| model.tool_mode = Some(ToolMode::Direct))
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .replace_dynamic_tools(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: "recording".into(),
            description: "Return a recording.".into(),
            input_schema: json!({"type":"object","properties":{}}),
            output_schema: None,
            defer_loading: false,
        })])
        .await?;
    assert_eq!(submit(&test, &["old"]).await?, None);
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Compare my upload to the tool recording."),
            UserInput::Audio {
                audio: AudioReference::File {
                    file_id: "current".into(),
                },
            },
        ]))
        .await?;
    let call = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(call) => Some(call.clone()),
        _ => None,
    })
    .await;
    let wav = super::super::audio_truncation::pcm_wav_data_url(/*sample_count*/ 4_000);
    test.codex
        .submit(Op::DynamicToolResponse {
            id: call.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputAudio {
                    audio_url: wav.clone(),
                }],
                success: true,
            },
        })
        .await?;
    let done = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.clone()),
        _ => None,
    })
    .await;
    assert!(done.error.is_some());
    assert_eq!(mock.requests().len(), 4);
    test.submit_text_turn("Continue.").await?;
    let requests = mock.requests();
    assert_eq!(
        requests[2].message_input_audio_file_ids("user"),
        ["old", "current"]
    );
    assert_eq!(
        requests[3].message_input_audio_file_ids("user"),
        ["current"]
    );
    assert_eq!(
        requests[4].message_input_audio_file_ids("user"),
        ["current"]
    );
    for request in &requests[2..] {
        assert_eq!(
            request.function_call_output("listen")["output"],
            json!([{"type":"input_audio", "audio_url":wav}])
        );
    }
    Ok(())
}
