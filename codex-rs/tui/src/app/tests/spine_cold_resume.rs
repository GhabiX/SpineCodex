use super::*;
use codex_app_server_protocol::SpineTreeNode;
use codex_app_server_protocol::SpineTreeNodeKind;
use codex_app_server_protocol::SpineTreeNodeStatus;
use codex_app_server_protocol::SpineTreeSnapshot;
use pretty_assertions::assert_eq;

pub(super) fn tree_snapshot(turn_id: &str, snapshot_seq: u64, summary: &str) -> SpineTreeSnapshot {
    SpineTreeSnapshot {
        turn_id: turn_id.to_string(),
        snapshot_seq,
        active_node_id: "root.1".to_string(),
        nodes: vec![
            SpineTreeNode {
                node_id: "root".to_string(),
                parent_id: None,
                kind: SpineTreeNodeKind::RootEpoch,
                status: SpineTreeNodeStatus::Live,
                summary: None,
                memory_summary: None,
                spawn_outcome: None,
                start: 0,
                end: None,
                context_pressure: None,
            },
            SpineTreeNode {
                node_id: "root.1".to_string(),
                parent_id: Some("root".to_string()),
                kind: SpineTreeNodeKind::Task,
                status: SpineTreeNodeStatus::Live,
                summary: Some(summary.to_string()),
                memory_summary: None,
                spawn_outcome: None,
                start: 0,
                end: None,
                context_pressure: None,
            },
        ],
        settled_spawn_call_ids: Vec::new(),
        settled_spawn_thread_ids: Vec::new(),
    }
}

async fn replay_cold_tree(spine_enabled: bool, reverted: bool) -> Result<()> {
    let (mut app, mut tui, mut events) = make_routed_test_app().await?;
    app.config
        .features
        .set_enabled(Feature::SpineJit, spine_enabled)?;
    while events.try_recv().is_ok() {}
    let thread_id = ThreadId::new();
    let snapshot = ThreadEventSnapshot {
        delegated_turns: Vec::new(),
        session: Some(test_thread_session(
            thread_id,
            test_path_buf("/tmp/project"),
        )),
        turns: vec![test_turn(
            "cold-turn",
            TurnStatus::Completed,
            vec![
                codex_app_server_protocol::ThreadItemPayload::UserMessage {
                    id: "cold-user".to_string(),
                    client_id: None,
                    content: vec![AppServerUserInput::Text {
                        text: "Resume the saved work".to_string(),
                        text_elements: Vec::new(),
                    }],
                },
                codex_app_server_protocol::ThreadItemPayload::SpineTree {
                    id: "spine-tree:cold-turn".to_string(),
                    snapshot: tree_snapshot("cold-turn", 7, "Saved cold tree"),
                },
            ],
        )],
        events: Vec::new(),
        active_reasoning_item: None,
        input_state: None,
    };
    assert!(
        app.spine_tree_views.is_empty(),
        "must start with no live prior"
    );
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.ensure_thread_channel(thread_id);
    let initial_view = app.chat_widget.view_id().clone();
    assert!(app.chat_widget.event_sender().routes_to_view());
    if reverted {
        app.enqueue_thread_notification(
            thread_id,
            ServerNotification::SpineTreeUpdated(
                tree_snapshot("cold-turn", 10, "Queued tree before revert")
                    .into_notification(thread_id.to_string(), "cold-turn".to_string()),
            ),
        )
        .await?;
        app.enqueue_thread_notification(
            thread_id,
            ServerNotification::ThreadReverted(ThreadRevertedNotification {
                thread_id: thread_id.to_string(),
            }),
        )
        .await?;
        let stale_tree = events.try_recv()?;
        boxed_future!(app.handle_event(&mut tui, &mut app_server, stale_tree)).await?;
        assert!(
            app.spine_tree_views.is_empty(),
            "a queued pre-revert tree must be rejected before the invalidation is dispatched"
        );
        drain_app_events(&mut app, &mut tui, &mut app_server, &mut events).await?;
    }
    app.render_thread_snapshot(
        &mut tui,
        &mut app_server,
        thread_id,
        snapshot,
        /*resume_restored_queue*/ false,
    )
    .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
    assert_ne!(app.chat_widget.view_id(), &initial_view);
    assert!(app.pending_thread_switch_resets > 0);
    drain_app_events(&mut app, &mut tui, &mut app_server, &mut events).await?;
    assert_eq!(app.pending_thread_switch_resets, 0);
    app_server.shutdown().await?;

    let tree_cells = tree_cells(&app);
    let rendered = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 120))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Resume the saved work"), "{rendered}");
    if spine_enabled {
        assert_eq!(
            tree_cells.len(),
            1,
            "cold replay must publish a history card: {rendered}"
        );
        let card = lines_to_single_string(&tree_cells[0].display_lines(/*width*/ 120));
        assert!(card.contains("Spine Tree"), "{card}");
        assert!(card.contains("Saved cold tree"), "{card}");
    } else {
        assert!(
            tree_cells.is_empty(),
            "OFF must not resurrect Spine UI: {rendered}"
        );
        assert!(app.spine_tree_views.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn cold_resume_renders_saved_spine_tree_in_app_history() -> Result<()> {
    replay_cold_tree(/*spine_enabled*/ true, /*reverted*/ false).await
}

#[tokio::test]
async fn cold_resume_spine_off_keeps_native_history_without_tree() -> Result<()> {
    replay_cold_tree(/*spine_enabled*/ false, /*reverted*/ false).await
}

pub(super) fn tree_cells(app: &App) -> Vec<&dyn HistoryCell> {
    app.transcript_cells
        .iter()
        .filter(|cell| cell.as_any().is::<history_cell::SpineTreeUpdateCell>())
        .map(AsRef::as_ref)
        .collect()
}

#[tokio::test]
async fn tree_presentation_replays_saved_tree_after_revert() -> Result<()> {
    replay_cold_tree(/*spine_enabled*/ true, /*reverted*/ true).await
}

#[tokio::test]
async fn tree_presentation_restores_deferred_card_on_resident_selection() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) =
        boxed_future!(view_routing_tests::live_app()).await?;
    app.config.features.set_enabled(Feature::SpineJit, true)?;
    let (first, second) =
        agents_navigation_tests::start_agent_thread_pair(&mut app, &mut server).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let first_view = app.chat_widget.view_id().clone();
    assert!(tree_cells(&app).is_empty());

    app.select_agent_thread(&mut tui, &mut server, second)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(second));
    app.enqueue_thread_notification(
        first,
        ServerNotification::SpineTreeUpdated(
            tree_snapshot("parked-turn", 1, "Tree received while away")
                .into_notification(first.to_string(), "parked-turn".to_string()),
        ),
    )
    .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(
        tree_cells(&app).is_empty(),
        "the other view gets no tree card"
    );
    assert!(app.can_select_resident_view(first));

    app.select_agent_thread(&mut tui, &mut server, first)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(first));
    assert_eq!(app.chat_widget.view_id(), &first_view);
    let cells = tree_cells(&app);
    assert_eq!(
        cells.len(),
        1,
        "the resident view gets its deferred tree card"
    );
    let card = lines_to_single_string(&cells[0].display_lines(/*width*/ 120));
    assert!(card.contains("Tree received while away"), "{card}");
    server.shutdown().await?;
    Ok(())
}
