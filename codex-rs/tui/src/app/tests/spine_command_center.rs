use super::*;
use pretty_assertions::assert_eq;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_center_restores_the_latest_spine_tree_to_its_root() -> Result<()> {
    use super::super::spine_cold_resume::tree_cells;
    use super::super::spine_cold_resume::tree_snapshot;
    use super::super::spine_spawn_live::active_transcript;
    use super::super::spine_spawn_live::spawn_progress;
    use crate::backend_id::BackendId;
    use crate::slash_command::SlashCommand;

    core_test_support::skip_if_no_network!(Ok(()));
    let (model, _) = start_streaming_sse_server(Vec::new()).await;
    for update_while_away in [false, true] {
        let (mut app, _tui, mut events) = make_routed_test_app().await?;
        let folder = tempdir()?;
        let cwd = folder.path().canonicalize()?;
        configure_local_task(&mut app, &model, &cwd).await?;
        let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let mut tui = open_local_task(&mut app, &mut server, &cwd).await?;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        let first = app.chat_widget.thread_id().expect("first task");
        let view = app.chat_widget.view_id().clone();
        let notify = |n| AppServerEvent::ServerNotification(Box::new(n));
        let tree = |seq, summary| {
            tree_snapshot("turn", seq, summary)
                .into_notification(first.to_string(), "turn".to_string())
        };
        let child = ThreadId::new();
        let progress = spawn_progress(first, "turn", child);
        let mut settled = tree(2, "Settled task");
        settled.settled_spawn_thread_ids.push(child.to_string());
        settled
            .settled_spawn_call_ids
            .push(progress.call_id.clone());
        for event in [
            turn_started_notification(first, "turn"),
            ServerNotification::SpineTreeUpdated(tree(1, "Original task")),
            ServerNotification::SpineSpawnProgressUpdated(progress),
        ] {
            app.handle_app_server_event(&server, notify(event)).await;
            drain_active_thread_events(&mut app);
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        }
        let before = active_transcript(&app);
        assert!(before.contains("visible child task"), "{before}");

        app.open_agents_overview(&server);
        app.start_agents_overview_session(
            &mut tui,
            &mut server,
            Some(cwd),
            /*managed_worktree*/ None,
            /*startup_draft*/ None,
        )
        .await?;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_ne!(app.chat_widget.thread_id(), Some(first));
        let foreign = ServerNotification::SpineTreeUpdated(tree(3, "Other backend"));
        app.observe_parked_root_event(BackendId::new(), &notify(foreign))
            .await;
        let expected = if update_while_away {
            let mut latest = tree(3, "Updated task");
            latest.settled_spawn_thread_ids = settled.settled_spawn_thread_ids.clone();
            for snapshot in [settled, latest, tree(1, "Stale task")] {
                let update = ServerNotification::SpineTreeUpdated(snapshot);
                app.handle_app_server_event(&server, notify(update)).await;
            }
            "Updated task"
        } else {
            "Original task"
        };
        let done = turn_completed_notification(first, "turn", TurnStatus::Completed);
        app.handle_app_server_event(&server, notify(done)).await;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert!(tree_cells(&app).is_empty());

        app.select_agents_overview_thread(&mut tui, &mut server, first)
            .await?;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_eq!(app.chat_widget.view_id(), &view);
        let after = active_transcript(&app);
        assert!(!after.contains("visible child task"), "{after}");
        let cards = tree_cells(&app);
        let history: String = cards
            .iter()
            .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 120)))
            .collect();
        assert_eq!(history.matches(expected).count(), 1, "{history}");
        let count = cards.len();

        app.chat_widget.dispatch_command(SlashCommand::SpineTree);
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        let trees = tree_cells(&app);
        assert_eq!(trees.len(), count + 1);
        let latest = lines_to_single_string(&trees[count].display_lines(/*width*/ 120));
        assert!(latest.contains(expected), "{latest}");

        let late = agent_message_delta_notification(child, "child-turn", "reply", "Late result");
        app.handle_app_server_event(&server, notify(late)).await;
        assert!(!app.threads.thread_event_channels.contains_key(&child));
        server.shutdown().await?;
    }
    model.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_center_routes_queued_trees_and_live_child_replies() -> Result<()> {
    use super::super::spine_cold_resume::tree_cells;
    use super::super::spine_cold_resume::tree_snapshot;
    use super::super::spine_spawn_live::active_transcript;
    use super::super::spine_spawn_live::spawn_progress;
    use crate::backend_id::BackendId;

    core_test_support::skip_if_no_network!(Ok(()));
    let (model, _) = start_streaming_sse_server(Vec::new()).await;
    let (mut app, _tui, mut events) = make_routed_test_app().await?;
    let folder = tempdir()?;
    let cwd = folder.path().canonicalize()?;
    configure_local_task(&mut app, &model, &cwd).await?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = open_local_task(&mut app, &mut server, &cwd).await?;
    let first = app.chat_widget.thread_id().expect("first task");
    let view = app.chat_widget.view_id().clone();
    let notify = |n| AppServerEvent::ServerNotification(Box::new(n));
    let start = turn_started_notification(first, "turn");
    app.handle_app_server_event(&server, notify(start)).await;
    drain_active_thread_events(&mut app);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    // The backend can receive a snapshot while the user's switch is still in the mailbox.
    app.open_agents_overview(&server);
    app.app_event_tx.send(AppEvent::NewAgentsOverviewSession {
        backend_id: Some(server.backend_id()),
        cwd: Some(cwd),
    });
    let snapshot = tree_snapshot("turn", 1, "Queued task")
        .into_notification(first.to_string(), "turn".to_string());
    let queued = ServerNotification::SpineTreeUpdated(snapshot);
    app.handle_app_server_event(&server, notify(queued)).await;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_ne!(app.chat_widget.thread_id(), Some(first));

    let child = ThreadId::new();
    for event in [
        ServerNotification::SpineSpawnProgressUpdated(spawn_progress(first, "turn", child)),
        turn_started_notification(child, "child-turn"),
        agent_message_delta_notification(child, "child-turn", "reply", "Child result"),
    ] {
        app.handle_app_server_event(&server, notify(event)).await;
    }
    let foreign = agent_message_delta_notification(child, "child-turn", "reply", "Foreign result");
    app.observe_parked_root_event(BackendId::new(), &notify(foreign))
        .await;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(tree_cells(&app).is_empty());
    assert!(!active_transcript(&app).contains("visible child task"));

    app.select_agents_overview_thread(&mut tui, &mut server, first)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.view_id(), &view);
    let cards = tree_cells(&app);
    assert_eq!(cards.len(), 1);
    let card = lines_to_single_string(&cards[0].display_lines(/*width*/ 120));
    assert!(card.contains("Queued task"), "{card}");
    let live = active_transcript(&app);
    assert!(live.contains("visible child task"), "{live}");
    assert!(live.contains("Child result"), "{live}");
    assert!(!live.contains("Foreign result"), "{live}");

    let more = agent_message_delta_notification(child, "child-turn", "reply", " continues");
    app.handle_app_server_event(&server, notify(more)).await;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let resumed = active_transcript(&app);
    assert!(resumed.contains("Child result continues"), "{resumed}");
    server.shutdown().await?;
    model.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn returning_to_a_retained_root_keeps_the_server_version_notice() -> Result<()> {
    use super::super::view_routing_tests::live_app;
    use super::super::view_routing_tests::park_root;
    use crate::app::root_view::LoadedRoot;
    use crate::status::remote_connection::remote_connection_status_value;
    use crate::version::CODEX_CLIENT_VERSION;

    let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
    let thread = server.start_thread(&app.config).await?.session.thread_id;
    let key = server.backend_id().thread(thread);
    app.local_settings.tui.show_server_version_notice = true;
    app.app_server_target = crate::AppServerTarget::Cloud;
    // The previous Codex release is older than the service protocol but newer
    // than the independent Spine product version.
    app.chat_widget.remote_connection =
        remote_connection_status_value(&app.app_server_target, Some("0.170.0"));
    let notice = |app: &App| {
        app.agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .server_version_notice
            .clone()
    };
    app.refresh_server_version_overview_notice(CODEX_CLIENT_VERSION);
    let before = notice(&app);
    assert!(before.is_some());

    park_root(&mut app, &mut tui, key).await?;
    let store = Arc::clone(&app.threads.parked_stores[&key].store);
    let prepared = LoadedRoot::from_parked_store(store).await;
    app.app_server_backend_id = Some(key.backend_id);
    app.update_server_version_overview_notice(CODEX_CLIENT_VERSION, None);
    Box::pin(app.activate_loaded_root(&mut tui, &mut server, key, prepared)).await;
    assert_eq!(notice(&app), before);
    server.shutdown().await?;
    Ok(())
}
