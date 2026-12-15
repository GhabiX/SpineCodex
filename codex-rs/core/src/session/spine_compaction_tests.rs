use super::*;
use pretty_assertions::assert_eq;

// U's compact wire format emits a parallel metadata vector when any item has
// metadata. Absent entries then reload as Some(default), not None.
fn persisted_compact_history(items: &[ResponseItemEnvelope]) -> Vec<ResponseItemEnvelope> {
    let mut expected = items.to_vec();
    if expected.iter().any(|item| item.metadata.is_some()) {
        for item in &mut expected {
            item.metadata.get_or_insert_default();
        }
    }
    expected
}

#[tokio::test]
async fn prefix_compaction_preserves_live_suffix_and_rejects_stale_generation() -> anyhow::Result<()>
{
    for spine_enabled in [false, true] {
        let session = make_session_with_config(move |config| {
            if spine_enabled {
                let _ = config.features.enable(Feature::SpineJit);
            } else {
                config
                    .features
                    .disable(Feature::SpineJit)
                    .expect("disable Spine");
            }
        })
        .await?;
        let turn = session.new_default_turn().await;
        session
            .record_conversation_items(&turn, turn.model_info(), &[user_message("captured prefix")])
            .await;
        let prefix = {
            let state = session.state.lock().await;
            CompactionPrefix {
                generation: state.history.history_version(),
                len: state.history.annotated_items().len(),
                auth_owner: session.services.model_client.auth_owner(),
                spine_projection: spine_enabled
                    .then(|| Arc::new(state.clone_model_context().annotated_items().to_vec())),
            }
        };
        session
            .record_conversation_items(&turn, turn.model_info(), &[user_message("live suffix")])
            .await;
        let before = session.clone_history().await.annotated_items().to_vec();
        let expected_suffix = if let Some(captured) = &prefix.spine_projection {
            let projected = session.clone_model_context().await;
            projected.annotated_items()[captured.len()..].to_vec()
        } else {
            before[prefix.len..].to_vec()
        };
        let window_before = session.state.lock().await.auto_compact_window_ids().clone();
        for stale in [true, false] {
            let installed = session
                .replace_compacted_history(
                    vec![user_message("compacted prefix").into()],
                    turn.to_turn_context_item(),
                    WorldStateSnapshot::default(),
                    Default::default(),
                    CompactedHistoryInstallation::Prefix(PrefixCompactionInstallation {
                        reset_world_state_sections: Vec::new(),
                        prefix: CompactionPrefix {
                            generation: prefix.generation + u64::from(stale),
                            ..prefix.clone()
                        },
                        prefix_context: Vec::new(),
                        initial_context: Vec::new(),
                        model_info: turn.model_info(),
                        compaction_response_id: "prefix-response".to_string(),
                        reviewer_compaction_hash: None,
                        turn_context: &turn,
                        started_item: None,
                    }),
                )
                .await?;
            assert_eq!(installed, !stale);
            let history = session.clone_history().await.annotated_items().to_vec();
            if stale {
                assert_eq!(history, before);
                assert_eq!(
                    session.state.lock().await.auto_compact_window_ids().clone(),
                    window_before
                );
            } else {
                // ON adopts the model-visible suffix; OFF retains native history.
                assert_eq!(&history[1..], expected_suffix.as_slice());
                session.flush_rollout().await?;
                let path = session.current_rollout_path().await?.expect("rollout path");
                let (items, _, errors) = RolloutRecorder::load_rollout_items(&path).await?;
                assert_eq!(errors, 0);
                let checkpoint = items
                    .iter()
                    .rev()
                    .find_map(|item| match item {
                        RolloutItem::Compacted(item) => Some(item),
                        _ => None,
                    })
                    .expect("prefix checkpoint");
                assert_eq!(
                    checkpoint.replacement_history.as_ref(),
                    Some(&persisted_compact_history(&history))
                );
            }
        }
    }
    Ok(())
}

#[test_case::test_case(false, false; "adopt_projected_suffix")]
#[test_case::test_case(true, false; "reject_rewritten_projection")]
#[test_case::test_case(false, true; "failed_checkpoint_keeps_projection")]
#[tokio::test]
async fn spine_prefix_compaction_uses_projected_suffix_atomically(
    rewrite_prefix: bool,
    fail_checkpoint: bool,
) -> anyhow::Result<()> {
    let session = make_session_with_config(|config| {
        let _ = config.features.enable(Feature::SpineJit);
    })
    .await?;
    let turn = session.new_default_turn().await;
    session
        .record_conversation_items(
            &turn,
            turn.model_info(),
            &[
                user_message("hidden raw prefix"),
                user_message("visible prefix"),
            ],
        )
        .await;
    let raw_prefix = session.clone_history().await.annotated_items().to_vec();
    // The boundary accepts a projected view, not an index into native history.
    let visible_prefix = raw_prefix.last().expect("visible prefix").clone();
    let prefix = CompactionPrefix {
        generation: session.clone_history().await.history_version(),
        len: raw_prefix.len(),
        auth_owner: session.services.model_client.auth_owner(),
        spine_projection: Some(Arc::new(vec![visible_prefix.clone()])),
    };
    let sampled_suffix = ResponseItem::Message {
        encrypted_content: Some("opaque-suffix".to_string()),
        status: Some("completed".to_string()),
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: "visible suffix".to_string(),
            annotations: Some(vec![serde_json::json!({"type": "citation", "index": 1})]),
            logprobs: Some(vec![
                serde_json::json!({"token": "visible", "logprob": -0.25}),
            ]),
        }],
        phase: Some(codex_protocol::models::MessagePhase::FinalAnswer),
        internal_chat_message_metadata_passthrough: None,
    };
    session
        .record_conversation_items(
            &turn,
            turn.model_info(),
            &[user_message("hidden raw suffix"), sampled_suffix],
        )
        .await;
    let visible_suffix = session
        .clone_history()
        .await
        .annotated_items()
        .last()
        .expect("visible suffix")
        .clone();
    let live_prefix = if rewrite_prefix {
        user_message("rewritten projected prefix").into()
    } else {
        visible_prefix
    };
    session
        .install_spine_model_context(vec![live_prefix, visible_suffix.clone()])
        .await;
    session.flush_rollout().await?;
    let rollout_path = session.current_rollout_path().await?.expect("rollout path");
    let (before_rollout, _, _) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
    let before = {
        let state = session.state.lock().await;
        (
            state.history.annotated_items().to_vec(),
            state.clone_model_context().annotated_items().to_vec(),
            state.auto_compact_window_ids().clone(),
        )
    };
    let before_epoch = session
        .lock_spine_coordinator()
        .as_ref()
        .expect("Spine coordinator")
        .runtime
        .epoch();
    if fail_checkpoint {
        session
            .live_thread()
            .expect("persisted thread")
            .shutdown()
            .await?;
    }
    let result = session
        .replace_compacted_history(
            vec![user_message("summary").into()],
            turn.to_turn_context_item(),
            WorldStateSnapshot::default(),
            Default::default(),
            CompactedHistoryInstallation::Prefix(PrefixCompactionInstallation {
                reset_world_state_sections: Vec::new(),
                prefix,
                prefix_context: Vec::new(),
                initial_context: Vec::new(),
                model_info: turn.model_info(),
                compaction_response_id: "projected-prefix".to_string(),
                reviewer_compaction_hash: None,
                turn_context: &turn,
                started_item: None,
            }),
        )
        .await;
    if rewrite_prefix || fail_checkpoint {
        if fail_checkpoint {
            assert!(result.is_err());
        } else {
            assert!(!result?);
        }
        let state = session.state.lock().await;
        assert_eq!(
            (
                state.history.annotated_items().to_vec(),
                state.clone_model_context().annotated_items().to_vec(),
                state.auto_compact_window_ids().clone()
            ),
            before
        );
        drop(state);
        assert_eq!(
            session
                .lock_spine_coordinator()
                .as_ref()
                .expect("Spine coordinator")
                .runtime
                .epoch(),
            before_epoch
        );
        let (after_rollout, _, _) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
        assert_eq!(after_rollout.len(), before_rollout.len());
    } else {
        assert!(result?);
        let history = session.clone_history().await.annotated_items().to_vec();
        assert_eq!(&history[1..], &[visible_suffix]);
        session.flush_rollout().await?;
        let (items, _, errors) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
        assert_eq!(errors, 0);
        let checkpoint = items
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::Compacted(item) => Some(item),
                _ => None,
            })
            .expect("projected prefix checkpoint");
        assert_eq!(checkpoint.replacement_history.as_ref(), Some(&history));
    }
    Ok(())
}

#[test_case::test_case(false; "spine_off")]
#[test_case::test_case(true; "spine_on")]
#[tokio::test]
async fn local_compaction_token_budget_matches_checkpoint_and_live_window(
    spine_enabled: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mut provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.supports_websockets = false;
    let session = make_session_with_config(move |config| {
        config.model_provider = provider;
        config.model_context_window = Some(64_000);
        config.features.enable(Feature::TokenBudget).unwrap();
        config
            .features
            .set_enabled(Feature::SpineJit, spine_enabled)
            .expect("configure Spine mode");
    })
    .await?;
    let turn = session.new_default_turn().await;
    let step = StepContext::for_test(Arc::clone(&turn));
    assert!(step.settings.model_info.resolved_context_window().is_some());
    session
        .record_conversation_items(
            &turn,
            turn.model_info(),
            &[user_message("local compaction input")],
        )
        .await;
    let before = {
        let state = session.state.lock().await;
        (
            session.current_window_from_state(&state).1,
            state.auto_compact_window_ids().clone(),
        )
    };
    let request = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("local-compact"),
            ev_assistant_message("summary", "local summary"),
            ev_completed("local-compact"),
        ]),
    )
    .await;
    let world = session
        .build_world_state_for_step(&step, /*new_window*/ true)
        .await?;
    // Exercise the actual local compaction path, not a test-built replacement.
    crate::compact::run_compact_task(
        Arc::clone(&session),
        Arc::clone(&step),
        Arc::new(world),
        vec![ResolvedUserInput::from_client(UserInput::Text {
            text: "summarize".to_string(),
            text_elements: Vec::new(),
        })],
    )
    .await?;
    assert_eq!(request.requests().len(), 1);
    session.flush_rollout().await?;
    let path = session.current_rollout_path().await?.expect("rollout path");
    let (items, _, errors) = RolloutRecorder::load_rollout_items(&path).await?;
    assert_eq!(errors, 0);
    let checkpoint = items
        .iter()
        .rev()
        .find_map(|item| match item {
            RolloutItem::Compacted(item) => Some(item),
            _ => None,
        })
        .expect("local checkpoint");
    let live = session.clone_history().await.annotated_items().to_vec();
    assert_eq!(
        checkpoint.replacement_history.as_ref(),
        Some(&persisted_compact_history(&live))
    );
    let window = session.state.lock().await.auto_compact_window_ids().clone();
    assert_eq!(checkpoint.window_number, Some(before.0 + 1));
    assert_eq!(window.first_window_id, before.1.first_window_id);
    assert_eq!(window.previous_window_id, Some(before.1.window_id.clone()));
    assert_ne!(window.window_id, before.1.window_id);
    assert_eq!(
        (
            checkpoint.first_window_id.as_ref(),
            checkpoint.previous_window_id.as_ref(),
            checkpoint.window_id.as_ref(),
        ),
        (
            Some(&window.first_window_id),
            window.previous_window_id.as_ref(),
            Some(&window.window_id),
        )
    );
    // Compare the full multipart message rendered from the installed IDs.
    let expected_context = crate::context::TokenBudgetContext::new(
        AgentPath::root(),
        window,
        step.token_budget.as_ref(),
    );
    let expected_kind = expected_context.content_kind();
    let mut expected = expected_context.render_with_hints(Vec::new());
    expected.set_turn_id_if_missing(&turn.sub_id);
    let projected = session
        .clone_model_context()
        .await
        .annotated_items()
        .to_vec();
    for history in [&live, &projected] {
        let hints = history
            .iter()
            .filter_map(|envelope| {
                let ResponseItem::Message {
                    internal_chat_message_metadata_passthrough: Some(metadata),
                    ..
                } = &envelope.item
                else {
                    return None;
                };
                metadata
                    .content_item_kinds
                    .as_ref()
                    .is_some_and(|kinds| kinds.contains(&expected_kind))
                    .then(|| envelope.item.clone())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            strip_response_item_ids(&hints),
            strip_response_item_ids(std::slice::from_ref(&expected)),
        );
    }
    Ok(())
}

#[tokio::test]
async fn local_compaction_reserved_window_is_not_installed_on_checkpoint_failure()
-> anyhow::Result<()> {
    let session = make_session_with_config(|config| {
        config.features.enable(Feature::SpineJit).unwrap();
        config.features.enable(Feature::TokenBudget).unwrap();
        config.model_context_window = Some(64_000);
    })
    .await?;
    let turn = session.new_default_turn().await;
    session
        .record_conversation_items(
            &turn,
            turn.model_info(),
            &[user_message("before checkpoint")],
        )
        .await;
    let step = StepContext::for_test(Arc::clone(&turn));
    let world = session
        .build_world_state_for_step(&step, /*new_window*/ true)
        .await?;
    let before = session.clone_history().await.annotated_items().to_vec();
    let window_before = session.state.lock().await.auto_compact_window_ids().clone();
    let (window_number, window_ids) = session.next_auto_compact_window().await;
    let (updates, baseline) = session
        .build_initial_context_for_window(&step, &world, window_ids.clone())
        .await;
    assert_ne!(window_ids.window_id, window_before.window_id);
    assert_eq!(
        session.state.lock().await.auto_compact_window_ids().clone(),
        window_before
    );
    session.flush_rollout().await?;
    let path = session.current_rollout_path().await?.expect("rollout path");
    let (rollout_before, _, _) = RolloutRecorder::load_rollout_items(&path).await?;
    session
        .live_thread()
        .expect("persisted thread")
        .shutdown()
        .await?;
    let result = session
        .replace_compacted_history(
            crate::context_manager::updates::merge_world_state_updates(updates)
                .into_iter()
                .map(ResponseItemEnvelope::new)
                .collect(),
            turn.to_turn_context_item(),
            baseline,
            Default::default(),
            CompactedHistoryMetadata {
                input_goal_ids: Default::default(),
                message: "summary".to_string(),
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: None,
                reviewer_compaction_hash: None,
            },
        )
        .await;
    assert!(result.is_err());
    assert_eq!(
        session.state.lock().await.auto_compact_window_ids().clone(),
        window_before
    );
    assert_eq!(
        session.clone_history().await.annotated_items(),
        before.as_slice()
    );
    let (rollout_after, _, errors) = RolloutRecorder::load_rollout_items(&path).await?;
    assert_eq!(errors, 0);
    assert_eq!(rollout_after.len(), rollout_before.len());
    Ok(())
}
