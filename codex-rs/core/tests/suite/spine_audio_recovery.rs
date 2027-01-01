use super::super::super::audio_duration_store::TestAudioDurationStore;
use super::super::super::audio_truncation::pcm_wav_data_url_at_rate;
use super::*;
use codex_protocol::protocol::ThreadHistoryMode;
use pretty_assertions::assert_eq;
use test_case::test_case;

fn spine_call(id: &str, name: &str, args: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_response_created(id),
        ev_function_call_with_namespace(id, "spine", name, args),
        ev_completed(id),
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
        Some("Spine close accepted.\nClosed: 1.1.1 Listen\nNow in: 1.1 Investigate")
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
        Some("Spine close accepted.\nClosed: 1.1 Listen\nNow in: 1 (root)")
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
