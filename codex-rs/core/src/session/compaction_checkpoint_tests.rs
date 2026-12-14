use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn spine_audio_checkpoint_rechecks_projection_and_late_audio_updates() -> anyhow::Result<()> {
    let session = make_session_with_config(|config| {
        config
            .features
            .enable(Feature::SpineJit)
            .expect("enable Spine");
    })
    .await?;
    let turn = session.new_default_turn().await;
    let step = session
        .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
        .await?;
    let install = async |snapshot: &ContextManager| {
        crate::compact_audio::install_checkpoint(
            &session,
            &step,
            snapshot,
            snapshot.annotated_items().to_vec(),
            BTreeMap::new(),
        )
        .await
    };
    let before_transition = session.clone_model_context().await;
    let mut returned = user_message("returned result");
    session.assign_missing_response_item_id(&mut returned);
    session
        .install_spine_model_context(vec![returned.clone().into()])
        .await;
    assert!(!install(&before_transition).await?);

    let before_duration = session.clone_model_context().await;
    session.state.lock().await.history.file_audio_durations = Arc::default();
    assert!(!install(&before_duration).await?);

    let before_rejection = session.clone_model_context().await;
    session
        .state
        .lock()
        .await
        .history
        .extend_rejected_audio_file_ids(["bad".into()]);
    assert!(!install(&before_rejection).await?);

    let current = session.clone_model_context().await;
    let sampling = session
        .begin_spine_sampling(&[])
        .await?
        .expect("Spine sampling");
    assert!(install(&current).await.is_err());
    drop(sampling);
    assert!(install(&current).await?);
    let history = session.clone_history().await;
    assert!(history.rejected_audio_file_ids().contains("bad"));
    assert_eq!(history.raw_items().collect::<Vec<_>>(), [&returned]);
    assert!(!install(&current).await?);
    session
        .record_conversation_items(&turn, turn.model_info(), &[user_message("next")])
        .await;
    let history = session.clone_history().await;
    let sequences = history
        .annotated_items()
        .iter()
        .filter_map(|item| item.metadata.as_ref()?.history_sequence)
        .collect::<Vec<_>>();
    assert_eq!(sequences.len(), 2);
    assert!(sequences[1] > sequences[0]);
    Ok(())
}

#[tokio::test]
async fn failed_checkpoint_keeps_the_previous_history_and_window() {
    let session = make_session_with_config(|config| {
        let _ = config.features.enable(Feature::SpineJit);
    })
    .await
    .expect("create Spine session");
    let turn_context = session.new_default_turn().await;
    session
        .record_conversation_items(
            &turn_context,
            turn_context.model_info(),
            &[user_message("history before compaction")],
        )
        .await;
    let step_context = session
        .capture_step_context(Arc::clone(&turn_context), &CancellationToken::new())
        .await
        .expect("capture step");
    let world_state = Arc::new(
        session
            .build_world_state_for_step(&step_context, /*new_window*/ true)
            .await
            .expect("build world state"),
    );
    let before = {
        let state = session.state.lock().await;
        (
            state.history.annotated_items().to_vec(),
            state.clone_model_context().annotated_items().to_vec(),
            state.auto_compact_window_ids().clone(),
        )
    };
    let previous_epoch = session
        .lock_spine_coordinator()
        .as_ref()
        .expect("Spine coordinator")
        .runtime
        .epoch();
    session
        .live_thread()
        .expect("persisted thread")
        .shutdown()
        .await
        .expect("close writer");

    session
        .start_new_context_window(
            &step_context,
            world_state,
            &codex_rollout_trace::CompactionTraceContext::disabled(),
        )
        .await
        .expect_err("a closed writer cannot persist a new window");

    assert_eq!(
        session
            .lock_spine_coordinator()
            .as_ref()
            .expect("Spine coordinator")
            .runtime
            .epoch(),
        previous_epoch
    );
    let state = session.state.lock().await;
    assert_eq!(
        (
            state.history.annotated_items().to_vec(),
            state.clone_model_context().annotated_items().to_vec(),
            state.auto_compact_window_ids().clone()
        ),
        before,
    );
}

#[tokio::test]
async fn fork_checkpoint_preserves_transformed_resume_and_retained_metadata() -> anyhow::Result<()>
{
    let session = make_session_with_config(|config| {
        let _ = config.features.enable(Feature::SpineJit);
    })
    .await?;
    let child_item = user_message("child-visible task");
    let mut transformed = session
        .checkpoint_spine_fork_context(&[], &[RolloutItem::ResponseItem(child_item.into())])
        .await;
    let answer = codex_history::VerifiedAnswer {
        turn_id: "answered-turn".to_string(),
        call_id: "question-call".to_string(),
        questions: vec![codex_history::VerifiedQuestionAnswer {
            question: "Which scope?".to_string(),
            answer: "Child scope".to_string(),
        }],
    };
    let expected_metadata = CompactionResumeMetadata {
        next_item_ordinal: Some(0),
        observation_clock_floor_ms: None,
        spawn_environment_grant: None,
        rejected_audio_file_ids: Default::default(),
        spine_audio_edits: None,
        dynamic_tools: None,
        multi_agent_version: session.multi_agent_version(),
        last_started_turn_id: Some("answered-turn".to_string()),
        turn_attribution: None,
        previous_turn_settings: Some(codex_history::PreviousTurnSettings {
            model: "gpt-6.1-sol".to_string(),
            cyber_access_program: None,
            comp_hash: Some("child-compaction".to_string()),
            realtime_active: Some(false),
        }),
    };
    let RolloutItem::Compacted(source) = &mut transformed[0] else {
        panic!("source checkpoint");
    };
    source.resume_metadata = Some(expected_metadata.clone());
    source
        .retained_context
        .as_mut()
        .expect("retained context checkpoint")
        .record(
            &codex_history::RetainedContextEvent::VerifiedAnswer {
                answer: answer.clone(),
                acceptance_order: Some(1),
            },
            &session.context_ids,
        );

    let history = session
        .checkpoint_spine_fork_context(&[], &transformed)
        .await;
    let RolloutItem::Compacted(checkpoint) = &history[0] else {
        panic!("fork checkpoint");
    };
    assert_eq!(checkpoint.resume_metadata, Some(expected_metadata));
    assert_eq!(
        checkpoint
            .retained_context
            .as_ref()
            .expect("retained context")
            .verified_answers()
            .cloned()
            .collect::<Vec<_>>(),
        vec![answer]
    );
    Ok(())
}

#[tokio::test]
async fn fork_checkpoint_keeps_parent_guardian_evidence_local() -> anyhow::Result<()> {
    let session = make_session_with_config(|config| {
        let _ = config.features.enable(Feature::SpineJit);
    })
    .await?;
    let parent_checkpoint = codex_history::GuardianHistoryCheckpoint(vec![
        user_message("parent-local review evidence").into(),
    ]);
    session.state.lock().await.history.restore_review_context(
        /*retained_context*/ None,
        Some(&parent_checkpoint),
        /*reviewer_compaction_hash*/ None,
    );
    let child_item = user_message("child-visible task");
    let history = session
        .checkpoint_spine_fork_context(&[], &[RolloutItem::ResponseItem(child_item.clone().into())])
        .await;
    let RolloutItem::Compacted(checkpoint) = &history[0] else {
        panic!("fork checkpoint");
    };
    assert_eq!(checkpoint.guardian_history, None);
    assert_eq!(
        checkpoint.replacement_history,
        Some(vec![ResponseItemEnvelope {
            item: child_item,
            metadata: Some(CodexHarnessMetadata {
                history_sequence: Some(1),
                sampled_through_sequence: Some(0),
                ..Default::default()
            }),
        }])
    );
    assert_eq!(
        session.clone_history().await.guardian_history_checkpoint(),
        Some(parent_checkpoint)
    );
    Ok(())
}
