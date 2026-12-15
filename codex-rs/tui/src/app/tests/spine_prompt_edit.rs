use super::*;
use pretty_assertions::assert_eq;

async fn append_prompt_edit_turn(
    path: &std::path::Path,
    thread_id: ThreadId,
    turn_id: &str,
    message: &str,
    images: Option<Vec<String>>,
    local_images: Vec<PathBuf>,
) -> Result<()> {
    use codex_protocol::items::TurnItem;
    use codex_protocol::items::UserMessageItem;
    use codex_protocol::models::ImageReference;
    use codex_protocol::protocol::ItemCompletedEvent;
    use codex_protocol::user_input::UserInput;
    let mut content = vec![UserInput::Text {
        text: message.into(),
        text_elements: Vec::new(),
    }];
    content.extend(
        images
            .into_iter()
            .flatten()
            .map(|image_url| UserInput::Image {
                image: ImageReference::Inline { image_url },
                detail: None,
            }),
    );
    content.extend(
        local_images
            .into_iter()
            .map(|path| UserInput::LocalImage { path, detail: None }),
    );
    for item in [
        RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: turn_id.into(),
            client_turn_id: None,
            root_turn_id: None,
            turn_attribution: None,
            trace_id: None,
            started_at: None,
            model_context_window: None,
            collaboration_mode_kind: ModeKind::default(),
        })),
        RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: turn_id.into(),
            item: TurnItem::UserMessage(UserMessageItem {
                id: format!("user-{turn_id}"),
                client_id: None,
                content,
            }),
            started_at_ms: None,
            completed_at_ms: 0,
        })),
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: turn_id.into(),
            client_turn_id: None,
            root_turn_id: None,
            last_agent_message: None,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms: None,
        })),
    ] {
        codex_rollout::append_rollout_item_to_path(path, &item).await?;
    }
    Ok(())
}

// Spine prompt-edit regressions use upstream's in-place revert contract. Buffered live
// turns and restored image attachments remain observable, without reviving prompt-fork APIs.
#[tokio::test]
async fn prompt_edit_reverts_buffered_turn_and_preserves_attachments() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = Box::pin(make_test_app_with_channels()).await;
    let config = app.chat_widget.config_ref().clone();
    let filename_ts = "2025-01-05T12-00-00";
    let source_thread_id = app_test_support::create_fake_paginated_rollout(
        config.codex_home.as_path(),
        filename_ts,
        "2025-01-05T12:00:00Z",
        "unused preview",
        Some(&config.model_provider_id),
        /*git_info*/ None,
    )
    .expect("materialized rollout should be created");
    let source_path =
        app_test_support::rollout_path(config.codex_home.as_path(), filename_ts, &source_thread_id);
    let session_meta = std::fs::read_to_string(&source_path)?
        .lines()
        .next()
        .expect("fake rollout should have session metadata")
        .to_string();
    std::fs::write(&source_path, format!("{session_meta}\n"))?;
    for (turn_id, message, images, local_images) in [
        ("turn-1", "retained prompt", None, Vec::new()),
        (
            "turn-2",
            "selected prompt [Image #1]",
            Some(vec!["https://example.com/backtrack.png".to_string()]),
            vec![PathBuf::from("/tmp/fake-image.png")],
        ),
    ] {
        append_prompt_edit_turn(
            &source_path,
            ThreadId::from_string(&source_thread_id)?,
            turn_id,
            message,
            images,
            local_images,
        )
        .await?;
    }

    let source_thread_id = ThreadId::from_string(&source_thread_id)?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            config.clone(),
            source_thread_id,
            crate::app_server_session::ResumeModelSettings::Launch {
                model: config.model.clone(),
                effort: config
                    .model_reasoning_effort
                    .map(|effort| serde_json::json!(effort)),
            },
        )
        .await?;
    let selected_turn = started.turns[1].clone();
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    {
        let mut store = app
            .threads
            .thread_event_channels
            .get(&source_thread_id)
            .expect("source thread event channel")
            .store
            .lock()
            .await;
        store.turns.pop();
        store.push_notification(turn_started_notification(
            source_thread_id,
            &selected_turn.id,
        ));
        for item in selected_turn.items {
            store.push_notification(ServerNotification::ItemCompleted(
                codex_app_server_protocol::ItemCompletedNotification {
                    content_token_count: None,
                    thread_id: source_thread_id.to_string(),
                    turn_id: selected_turn.id.clone(),
                    completed_at_ms: 0,
                    item,
                },
            ));
        }
        store.push_notification(turn_completed_notification(
            source_thread_id,
            &selected_turn.id,
            TurnStatus::Interrupted,
        ));
    }
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while let Ok(event) = app_event_rx.try_recv() {
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
    }
    let prompt = crate::chatwidget::UserMessage {
        text: "selected prompt [Image #1]".to_string(),
        local_images: vec![crate::bottom_pane::LocalImageAttachment {
            placeholder: "[Image #1]".to_string(),
            path: PathBuf::from("/tmp/fake-image.png"),
        }],
        remote_image_urls: vec!["https://example.com/backtrack.png".to_string()],
        text_elements: Vec::new(),
        mention_bindings: Vec::new(),
    };

    let control = Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::RevertSessionForPromptEdit {
            thread_id: source_thread_id,
            selected_cell: Arc::clone(
                &app.transcript_cells[nth_user_position(&app.transcript_cells, /*nth*/ 1).unwrap()],
            ),
            prompt: prompt.clone(),
        },
    ))
    .await?;

    assert!(matches!(control, AppRunControl::Continue));
    let reverted_thread_id = app
        .chat_widget
        .thread_id()
        .expect("prompt edit should retain the current thread");
    assert_eq!(reverted_thread_id, source_thread_id);
    assert_eq!(app.chat_widget.composer_text_with_pending(), prompt.text);
    assert_eq!(
        app.chat_widget.remote_image_urls(),
        prompt.remote_image_urls
    );
    let restored_input = app.chat_widget.capture_thread_input_state();
    app.chat_widget.restore_thread_input_state(
        /*input_state*/ None,
        crate::chatwidget::ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    app.chat_widget
        .restore_user_message_to_composer(prompt.clone());
    assert_eq!(restored_input, app.chat_widget.capture_thread_input_state());
    // Paginated history is revisioned in the thread store; immediate JSONL byte changes
    // are not the native revert contract. Read its authoritative retained turns.
    assert_eq!(
        app_server
            .thread_read(reverted_thread_id, /*include_turns*/ true)
            .await?
            .turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec!["turn-1"]
    );

    while let Ok(event) = app_event_rx.try_recv() {
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
    }
    let history = app
        .transcript_cells
        .iter()
        .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 120)))
        .collect::<Vec<_>>();
    let retained_index = history
        .iter()
        .position(|line| line.contains("retained prompt"))
        .expect("reverted history should retain the earlier prompt");
    assert_eq!(
        app.transcript_cells
            .iter()
            .filter_map(|cell| cell
                .as_any()
                .downcast_ref::<UserHistoryCell>()
                .map(|user| user.message.as_str()))
            .collect::<Vec<_>>(),
        vec!["retained prompt"]
    );
    let notice_index = history
        .iter()
        .position(|line| {
            line == "• Conversation reverted to this point. File changes are unchanged."
        })
        .expect("prompt edit should emit the native revert notice");
    assert!(retained_index < notice_index);
    assert!(
        !history
            .iter()
            .any(|line| line.contains("Thread forked from"))
    );
    app_server.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn prompt_edit_before_first_prompt_reverts_current_thread() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = Box::pin(make_test_app_with_channels()).await;
    let config = app.chat_widget.config_ref().clone();
    let source_thread_id = app_test_support::create_fake_paginated_rollout(
        config.codex_home.as_path(),
        "2025-01-05T12-00-00",
        "2025-01-05T12:00:00Z",
        "first prompt",
        Some(&config.model_provider_id),
        /*git_info*/ None,
    )
    .expect("materialized rollout should be created");
    let source_path = app_test_support::rollout_path(
        config.codex_home.as_path(),
        "2025-01-05T12-00-00",
        &source_thread_id,
    );
    let session_meta = std::fs::read_to_string(&source_path)?
        .lines()
        .next()
        .expect("session metadata")
        .to_string();
    std::fs::write(&source_path, format!("{session_meta}\n"))?;
    let source_thread_id = ThreadId::from_string(&source_thread_id)?;
    append_prompt_edit_turn(
        &source_path,
        source_thread_id,
        "turn-1",
        "first prompt",
        /*images*/ None,
        Vec::new(),
    )
    .await?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            config.clone(),
            source_thread_id,
            crate::app_server_session::ResumeModelSettings::Launch {
                model: config.model.clone(),
                effort: config
                    .model_reasoning_effort
                    .map(|effort| serde_json::json!(effort)),
            },
        )
        .await?;
    let selected_turn = started.turns[0].clone();
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    {
        let mut store = app
            .threads
            .thread_event_channels
            .get(&source_thread_id)
            .expect("source thread event channel")
            .store
            .lock()
            .await;
        store.turns.clear();
        store.push_notification(turn_started_notification(
            source_thread_id,
            &selected_turn.id,
        ));
        for item in selected_turn.items {
            store.push_notification(ServerNotification::ItemCompleted(
                codex_app_server_protocol::ItemCompletedNotification {
                    content_token_count: None,
                    thread_id: source_thread_id.to_string(),
                    turn_id: selected_turn.id.clone(),
                    completed_at_ms: 0,
                    item,
                },
            ));
        }
        store.push_notification(turn_completed_notification(
            source_thread_id,
            &selected_turn.id,
            TurnStatus::Completed,
        ));
    }
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while let Ok(event) = app_event_rx.try_recv() {
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
    }

    let control = Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::RevertSessionForPromptEdit {
            thread_id: source_thread_id,
            selected_cell: Arc::clone(
                &app.transcript_cells[nth_user_position(&app.transcript_cells, /*nth*/ 0).unwrap()],
            ),
            prompt: crate::chatwidget::UserMessage::from("first prompt"),
        },
    ))
    .await?;

    assert!(matches!(control, AppRunControl::Continue));
    assert_eq!(app.chat_widget.thread_id(), Some(source_thread_id));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "first prompt");
    while let Ok(event) = app_event_rx.try_recv() {
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
    }
    assert_eq!(user_count(&app.transcript_cells), 0);
    assert!(
        app_server
            .thread_read(source_thread_id, /*include_turns*/ true)
            .await?
            .turns
            .is_empty()
    );
    let history = app
        .transcript_cells
        .iter()
        .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 120)))
        .collect::<Vec<_>>();
    assert!(history.iter().any(|line| {
        line == "• Conversation reverted to this point. File changes are unchanged."
    }));
    assert!(
        !history
            .iter()
            .any(|line| line.contains("Thread forked from"))
    );
    app_server.shutdown().await?;

    Ok(())
}
