use super::*;
use crate::app::root_view::LoadedRoot;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn failed_spine_feedback_reopens_once_in_its_retained_view() -> Result<()> {
    let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
    let thread_id = server.start_thread(&app.config).await?.session.thread_id;
    let original = server.backend_id().thread(thread_id);

    let generation = mark_feedback_in_flight(&mut app, thread_id);
    let draft = crate::bottom_pane::SpineFeedbackDraft {
        thread_id,
        note: "retain this feedback draft".to_string(),
        screenshots: Vec::new(),
    };
    park_root(&mut app, &mut tui, original).await?;
    let intermediate = app.thread_views.current_key().unwrap();
    let channel = app.ensure_thread_channel(intermediate.thread_id);
    channel.backend_id = Some(intermediate.backend_id);
    app.bind_thread_view(Some(intermediate.thread_id));
    let other = crate::backend_id::BackendId::new().thread(thread_id);
    park_root_for(&mut app, &mut tui, intermediate, other).await?;
    app.ensure_thread_channel(thread_id).backend_id = Some(other.backend_id);
    app.bind_thread_view(Some(thread_id));
    mark_feedback_in_flight(&mut app, thread_id);

    for (request, error) in [
        (0, "stale"),
        (generation, "offline"),
        (generation, "duplicate"),
    ] {
        app.handle_spine_feedback_submitted(request, draft.clone(), Err(error.to_string()))
            .await;
    }
    app.drain_outgoing_thread_events(/*reattached*/ None).await;
    assert!(app.chat_widget.no_modal_or_popup_active());
    assert!(app.chat_widget.is_spine_feedback_in_flight(thread_id));
    assert!(
        app.thread_views
            .get(original)
            .unwrap()
            .chat_widget
            .no_modal_or_popup_active()
    );

    let store = Arc::clone(&app.threads.parked_stores[&original].store);
    let prepared = LoadedRoot::from_parked_store(store).await;
    app.app_server_backend_id = Some(original.backend_id);
    Box::pin(app.activate_loaded_root(&mut tui, &mut server, original, prepared)).await;
    assert_eq!(app.thread_views.current_key(), Some(original));
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(popup.contains("retain this feedback draft"));
    assert!(popup.contains("Could not submit feedback: offline"));
    assert!(!app.chat_widget.is_spine_feedback_in_flight(thread_id));

    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.resume_thread_view_events().await;
    assert!(app.chat_widget.no_modal_or_popup_active());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn successful_spine_feedback_reaches_only_a_retained_root() -> Result<()> {
    const REPORT_ID: &str = "0123456789abcdef0123456789abcdef";
    for retained in [true, false] {
        let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
        let thread_id = ThreadId::new();
        let original = server.backend_id().thread(thread_id);
        let other = crate::backend_id::BackendId::new().thread(thread_id);
        let generation = mark_feedback_in_flight(&mut app, thread_id);
        park_root_for(&mut app, &mut tui, original, other).await?;
        app.ensure_thread_channel(thread_id).backend_id = Some(other.backend_id);
        app.bind_thread_view(Some(thread_id));
        mark_feedback_in_flight(&mut app, thread_id);
        if !retained {
            app.invalidate_parked_view(original);
        }
        let draft = crate::bottom_pane::SpineFeedbackDraft {
            thread_id,
            note: String::new(),
            screenshots: Vec::new(),
        };
        for _ in 0..2 {
            app.handle_spine_feedback_submitted(
                generation,
                draft.clone(),
                Ok(REPORT_ID.to_string()),
            )
            .await;
        }
        app.drain_outgoing_thread_events(/*reattached*/ None).await;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert!(rows(&app).iter().all(|line| !line.contains(REPORT_ID)));
        assert!(app.chat_widget.is_spine_feedback_in_flight(thread_id));
        if retained {
            let view = app.thread_views.get(original).expect("retained root");
            let report = format!("Report ID: {REPORT_ID}");
            let receipts = rows(view).into_iter().filter(|line| line.contains(&report));
            assert_eq!(receipts.count(), 1);
        } else {
            assert!(app.thread_views.get(original).is_none());
        }
        server.shutdown().await?;
    }
    Ok(())
}

fn mark_feedback_in_flight(app: &mut App, thread_id: ThreadId) -> u64 {
    let generation = app.next_spine_feedback_request_generation;
    app.next_spine_feedback_request_generation += 1;
    app.spine_feedback_in_flight.insert(thread_id, generation);
    app.spine_feedback_latest_generation
        .insert(thread_id, generation);
    app.chat_widget
        .set_spine_feedback_in_flight(thread_id, /*in_flight*/ true);
    generation
}
