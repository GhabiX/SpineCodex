//! Route Spine projections to their owning foreground or retained thread view.
//! A retained background thread can have different feature settings from the foreground.
use super::*;
use crate::app_event::SpineProjectionEvent;
use crate::backend_id::ThreadKey;
use crate::history_cell::SpineTreeViewState;
use codex_app_server_protocol::CollabAgentStatus;

impl AppEventSender {
    pub(super) fn spine_projection_for_notification(
        &self,
        thread_id: ThreadId,
        notification: &ServerNotification,
    ) -> Option<AppEvent> {
        let event = match notification {
            ServerNotification::SpineTreeUpdated(snapshot) => AppEvent::UpsertSpineTreeCell {
                snapshot: snapshot.clone(),
            },
            ServerNotification::SpineSpawnProgressUpdated(progress) => {
                AppEvent::UpsertSpineSpawnProgressCell {
                    notification: progress.clone(),
                }
            }
            ServerNotification::ThreadReverted(_) => {
                AppEvent::InvalidateSpineTreeView { thread_id }
            }
            ServerNotification::TurnCompleted(event) => match event.turn.status {
                TurnStatus::Completed => AppEvent::ClearCompletedTurnSpineOverlays {
                    parent_thread_id: thread_id,
                    turn_id: event.turn.id.clone(),
                },
                TurnStatus::Interrupted | TurnStatus::Failed => {
                    AppEvent::ClearIncompleteSpineOverlays {
                        parent_thread_id: thread_id,
                        turn_id: Some(event.turn.id.clone()),
                    }
                }
                TurnStatus::InProgress => return None,
            },
            ServerNotification::ThreadClosed(_) => AppEvent::ClearIncompleteSpineOverlays {
                parent_thread_id: thread_id,
                turn_id: None,
            },
            _ => return None,
        };
        Some(self.stamp_spine_projection(event))
    }
}

impl App {
    pub(super) async fn route_spine_projection_notification(
        &mut self,
        thread_id: ThreadId,
        store: &Arc<Mutex<ThreadEventStore>>,
        notification: &ServerNotification,
    ) {
        if let ServerNotification::SpineSpawnProgressUpdated(progress) = notification {
            if store.lock().await.active_turn_id() != Some(progress.turn_id.as_str()) {
                return;
            }
            // Child activity can arrive before the queued progress reaches the UI.
            self.threads
                .agent_navigation
                .admit_spine_spawn(thread_id, progress);
        }
        let Some(event) = self
            .app_event_tx
            .spine_projection_for_notification(thread_id, notification)
        else {
            return;
        };
        // Navigation can overtake this projection. Keep its original widget address
        // and use the app's rollback epoch even when the widget has its own mailbox.
        let sender = self
            .thread_views
            .get(self.thread_view_key(thread_id))
            .filter(|view| {
                view.receives_from(store) && view.chat_widget.event_sender().routes_to_view()
            })
            .map_or(&self.app_event_tx, |view| view.chat_widget.event_sender());
        sender.send(event);
    }

    pub(super) async fn route_spine_activity(
        &mut self,
        child_thread_id: ThreadId,
        notification: &ServerNotification,
        status: Option<CollabAgentStatus>,
    ) {
        let Some(store) = self
            .threads
            .thread_event_channels
            .get(&child_thread_id)
            .map(|channel| Arc::clone(&channel.store))
        else {
            return;
        };
        let child_thread_id = child_thread_id.to_string();
        let Some((parent_thread_id, turn_id, call_id)) =
            self.spine_tree_views
                .iter()
                .find_map(|(parent_thread_id, state)| {
                    state
                        .overlay_key_for_child_thread(&child_thread_id)
                        .map(|(turn_id, call_id)| (*parent_thread_id, turn_id, call_id))
                })
        else {
            return;
        };
        let seeded = self
            .spine_tree_views
            .get(&parent_thread_id)
            .is_some_and(|state| state.is_activity_seeded(&turn_id, &call_id, &child_thread_id));
        let changed = if !seeded {
            let notifications = {
                let store = store.lock().await;
                store
                    .buffer
                    .iter()
                    .filter_map(|event| match event {
                        ThreadBufferedEvent::Notification(notification) => {
                            Some(notification.as_ref().clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            if let Some(state) = self.spine_tree_views.get_mut(&parent_thread_id) {
                let mut changed = state.seed_activity(
                    &turn_id,
                    &call_id,
                    &child_thread_id,
                    notifications.into_iter(),
                );
                if let Some(status) = status {
                    changed |= state.update_status(&turn_id, &call_id, &child_thread_id, status);
                }
                changed
            } else {
                false
            }
        } else if let Some(state) = self.spine_tree_views.get_mut(&parent_thread_id) {
            state.apply_activity(&turn_id, &call_id, &child_thread_id, notification, status)
        } else {
            false
        };
        if changed {
            self.app_event_tx
                .send(AppEvent::SpineTreeViewChanged { parent_thread_id });
        }
    }

    pub(super) async fn spine_activity_seed_notifications(
        &self,
        child_thread_id: ThreadId,
    ) -> Option<Vec<ServerNotification>> {
        let store = self
            .threads
            .thread_event_channels
            .get(&child_thread_id)
            .map(|channel| Arc::clone(&channel.store))?;
        let store = store.lock().await;
        Some(
            store
                .buffer
                .iter()
                .filter_map(|event| match event {
                    ThreadBufferedEvent::Notification(notification) => {
                        Some(notification.as_ref().clone())
                    }
                    _ => None,
                })
                .collect(),
        )
    }

    pub(super) async fn apply_spine_projection(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        epoch: u64,
        event: SpineProjectionEvent,
    ) -> Result<()> {
        let Some(thread_id) = event.thread_id() else {
            return Ok(());
        };
        if epoch != self.app_event_tx.current_spine_projection_epoch(thread_id)
            || !self.owns_spine_projection_state(thread_id)
        {
            return Ok(());
        }

        match event {
            SpineProjectionEvent::TreeUpdated(snapshot) => {
                let settled_thread_ids = snapshot
                    .settled_spawn_thread_ids
                    .iter()
                    .filter_map(|thread_id| ThreadId::from_string(thread_id).ok())
                    .collect::<Vec<_>>();
                let can_publish = self.chat_widget.thread_id() == Some(thread_id)
                    && self.initial_history_replay_buffer.is_none();
                let animations_enabled = self.config.animations;
                let settled_roots = {
                    let state = self
                        .spine_tree_views
                        .entry(thread_id)
                        .or_insert_with(|| SpineTreeViewState::new(animations_enabled));
                    let settled_roots = state.settling_spawn_root_thread_ids(
                        &snapshot.turn_id,
                        &snapshot.settled_spawn_call_ids,
                    );
                    state.apply_tree_update_awaiting_terminal_activity(snapshot);
                    settled_roots
                };
                self.retire_spine_spawn_subtrees(tui, app_server, thread_id, &settled_roots)
                    .await;
                if !settled_thread_ids.is_empty() {
                    self.threads
                        .agent_navigation
                        .retire_spawn_subtrees(&settled_thread_ids);
                    self.refresh_agent_picker();
                }
                let activity_pending = self
                    .settling_spine_spawn_threads
                    .values()
                    .any(|owner_thread_id| *owner_thread_id == thread_id);
                let (history, snapshot, live_cell) = {
                    let state = self
                        .spine_tree_views
                        .get_mut(&thread_id)
                        .expect("tree state must exist after applying an update");
                    state.set_pending_handoff_activity_pending(activity_pending);
                    state.promote_due_handoff_to_pending(Instant::now());
                    (
                        can_publish
                            .then(|| state.take_pending_history_cell())
                            .flatten(),
                        state.snapshot().cloned(),
                        state.render_cell(),
                    )
                };
                if can_publish {
                    if let Some(cell) = history {
                        self.upsert_spine_tree_history(tui, cell)?;
                    }
                    self.chat_widget.set_spine_tree_view(snapshot, live_cell);
                    tui.frame_requester().schedule_frame();
                }
            }
            SpineProjectionEvent::SpawnProgressUpdated(notification) => {
                if self.active_turn_id_for_thread(thread_id).await.as_deref()
                    != Some(notification.turn_id.as_str())
                {
                    return Ok(());
                }
                let child_threads = notification
                    .tasks
                    .iter()
                    .filter_map(|task| ThreadId::from_string(&task.thread_id).ok())
                    .collect::<Vec<_>>();
                for child_thread_id in &child_threads {
                    self.threads
                        .agent_navigation
                        .record_parent(*child_thread_id, thread_id);
                    self.threads
                        .agent_navigation
                        .mark_parent_owned(*child_thread_id);
                }
                let mut seeds = Vec::new();
                for child_thread_id in child_threads {
                    if let Some(notifications) = self
                        .spine_activity_seed_notifications(child_thread_id)
                        .await
                    {
                        seeds.push((child_thread_id.to_string(), notifications));
                    }
                }
                let animations_enabled = self.config.animations;
                let (snapshot, live_cell) = {
                    let state = self
                        .spine_tree_views
                        .entry(thread_id)
                        .or_insert_with(|| SpineTreeViewState::new(animations_enabled));
                    state.apply_spawn_progress(notification.clone());
                    for (child_thread_id, notifications) in seeds {
                        state.seed_activity(
                            &notification.turn_id,
                            &notification.call_id,
                            &child_thread_id,
                            notifications.into_iter(),
                        );
                    }
                    (state.snapshot().cloned(), state.render_cell())
                };
                if self.chat_widget.thread_id() == Some(thread_id)
                    && self.initial_history_replay_buffer.is_none()
                {
                    self.chat_widget.set_spine_tree_view(snapshot, live_cell);
                    tui.frame_requester().schedule_frame();
                }
            }
            SpineProjectionEvent::ViewChanged { .. } => {
                if self.chat_widget.thread_id() != Some(thread_id)
                    || self.initial_history_replay_buffer.is_some()
                {
                    return Ok(());
                }
                let view = self.spine_tree_views.get_mut(&thread_id).map(|state| {
                    state.promote_due_handoff_to_pending(Instant::now());
                    (
                        state.take_pending_history_cell(),
                        state.snapshot().cloned(),
                        state.render_cell(),
                    )
                });
                let Some((history, snapshot, live_cell)) = view else {
                    return Ok(());
                };
                if let Some(cell) = history {
                    self.upsert_spine_tree_history(tui, cell)?;
                }
                self.chat_widget.set_spine_tree_view(snapshot, live_cell);
                tui.frame_requester().schedule_frame();
            }
            SpineProjectionEvent::ClearIncompleteOverlays { turn_id, .. } => {
                let can_publish = self.chat_widget.thread_id() == Some(thread_id)
                    && self.initial_history_replay_buffer.is_none();
                let (update, retired_roots) = self
                    .spine_tree_views
                    .get_mut(&thread_id)
                    .map(|state| {
                        let retired_roots =
                            state.incomplete_spawn_root_thread_ids(turn_id.as_deref());
                        let update = state
                            .clear_incomplete_spawn_overlays(turn_id.as_deref())
                            .then(|| {
                                (
                                    can_publish
                                        .then(|| state.take_pending_history_cell())
                                        .flatten(),
                                    state.snapshot().cloned(),
                                    state.render_cell(),
                                )
                            });
                        (update, retired_roots)
                    })
                    .unwrap_or_default();
                self.retire_spine_spawn_subtrees(tui, app_server, thread_id, &retired_roots)
                    .await;
                if can_publish && let Some((history, snapshot, live_cell)) = update {
                    if let Some(cell) = history {
                        self.upsert_spine_tree_history(tui, cell)?;
                    }
                    self.chat_widget.set_spine_tree_view(snapshot, live_cell);
                    tui.frame_requester().schedule_frame();
                }
            }
            SpineProjectionEvent::ClearCompletedTurnOverlays { turn_id, .. } => {
                let can_publish = self.chat_widget.thread_id() == Some(thread_id)
                    && self.initial_history_replay_buffer.is_none();
                let (update, retired_roots) = self
                    .spine_tree_views
                    .get_mut(&thread_id)
                    .map(|state| {
                        let retired_roots = state.incomplete_spawn_root_thread_ids(Some(&turn_id));
                        let update = state
                            .clear_completed_spawn_overlays(&turn_id)
                            .then(|| (state.snapshot().cloned(), state.render_cell()));
                        (update, retired_roots)
                    })
                    .unwrap_or_default();
                self.retire_spine_spawn_subtrees(tui, app_server, thread_id, &retired_roots)
                    .await;
                if can_publish && let Some((snapshot, live_cell)) = update {
                    self.chat_widget.set_spine_tree_view(snapshot, live_cell);
                    tui.frame_requester().schedule_frame();
                }
            }
            SpineProjectionEvent::Invalidate { .. } => {
                self.spine_tree_views.remove(&thread_id);
                if self.chat_widget.thread_id() == Some(thread_id) {
                    self.chat_widget.set_spine_tree_view(None, None);
                    tui.frame_requester().schedule_frame();
                }
            }
        }
        Ok(())
    }

    fn owns_spine_projection_state(&self, thread_id: ThreadId) -> bool {
        !self.threads.abandoned_side_threads.contains(&thread_id)
            && (self.primary_thread_id == Some(thread_id)
                || self.active_thread_id() == Some(thread_id)
                || self.chat_widget.thread_id() == Some(thread_id)
                || self.threads.thread_event_channels.contains_key(&thread_id)
                || self.threads.side_threads.contains_key(&thread_id))
    }

    async fn retire_spine_spawn_subtrees(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        owner_thread_id: ThreadId,
        roots: &[ThreadId],
    ) {
        let retired = self.threads.agent_navigation.retire_spawn_subtrees(roots);
        let displayed_thread_retired = self
            .chat_widget
            .thread_id()
            .is_some_and(|thread_id| retired.contains(&thread_id));
        for thread_id in retired {
            if self.terminal_spine_spawn_threads.remove(&thread_id) {
                self.threads.abandoned_side_threads.insert(thread_id);
                self.discard_thread_local_state(thread_id).await;
            } else {
                self.settling_spine_spawn_threads
                    .insert(thread_id, owner_thread_id);
            }
        }
        if displayed_thread_retired
            && let Err(error) = self
                .select_agent_thread(tui, app_server, owner_thread_id)
                .await
        {
            tracing::warn!(
                thread_id = %owner_thread_id,
                "failed to return from settled Spine branch: {error}"
            );
            self.chat_widget.add_error_message(format!(
                "Failed to return to the parent session after Spine branch settlement: {error}"
            ));
        }
    }

    pub(super) async fn finish_settling_spine_spawn_thread(&mut self, thread_id: ThreadId) {
        let Some(owner_thread_id) = self.settling_spine_spawn_threads.remove(&thread_id) else {
            return;
        };
        self.terminal_spine_spawn_threads.remove(&thread_id);
        self.threads.abandoned_side_threads.insert(thread_id);
        self.discard_thread_local_state(thread_id).await;

        if self
            .settling_spine_spawn_threads
            .values()
            .any(|candidate| *candidate == owner_thread_id)
        {
            return;
        }
        if let Some(state) = self.spine_tree_views.get_mut(&owner_thread_id) {
            state.set_pending_handoff_activity_pending(/*activity_pending*/ false);
        }
        self.app_event_tx.send(AppEvent::SpineTreeViewChanged {
            parent_thread_id: owner_thread_id,
        });
    }

    pub(super) fn observe_parked_spine_activity(
        &mut self,
        key: ThreadKey,
        notification: &ServerNotification,
    ) {
        let status = crate::history_cell::spine_spawn_status(notification);
        if status.is_none() && !crate::multi_agents::AgentActivityTracker::accepts(notification) {
            return;
        }
        let mut owners = self.thread_views.iter_mut().filter_map(|(owner, view)| {
            let owner = owner.filter(|root| root.backend_id == key.backend_id && *root != key)?;
            let parked = self.threads.parked_stores.get(&owner)?;
            if !view.receives_from(&parked.store) || !view.chat_widget.is_agent_turn_running() {
                return None;
            }
            let root = view.parked.as_mut()?;
            if !root.navigation.is_parent_owned(key.thread_id) {
                return None;
            }
            let tree = root.spine_tree.as_mut()?;
            let child = key.thread_id.to_string();
            let (turn, call) = tree.overlay_key_for_child_thread(&child)?;
            (view.chat_widget.last_turn_id() == Some(&turn)).then_some((tree, turn, call, child))
        });
        if let Some((tree, turn, call, child)) = owners.next()
            && owners.next().is_none()
        {
            tree.apply_activity(&turn, &call, &child, notification, status);
        }
    }
}

impl ThreadView {
    pub(super) fn apply_parked_spine_projection(
        &mut self,
        parent: ThreadId,
        projection: SpineProjectionEvent,
    ) {
        let Some(root) = self.parked.as_mut() else {
            return;
        };
        let new_tree = || SpineTreeViewState::new(self.chat_widget.config_ref().animations);
        match projection {
            SpineProjectionEvent::TreeUpdated(snapshot) => {
                let tree = root.spine_tree.get_or_insert_with(new_tree);
                tree.apply_tree_update_awaiting_terminal_activity(snapshot);
                // A later snapshot can replace the handoff before turn completion.
                // Retire only the children in the accepted snapshot.
                if let Some(current) = tree.snapshot()
                    && !current.settled_spawn_thread_ids.is_empty()
                {
                    let children = current
                        .settled_spawn_thread_ids
                        .iter()
                        .filter_map(|id| ThreadId::from_string(id).ok())
                        .collect::<Vec<_>>();
                    root.navigation.retire_spawn_subtrees(&children);
                }
            }
            SpineProjectionEvent::SpawnProgressUpdated(progress)
                if self.chat_widget.is_agent_turn_running()
                    && self.chat_widget.last_turn_id() == Some(&progress.turn_id) =>
            {
                root.navigation.admit_spine_spawn(parent, &progress);
                root.spine_tree
                    .get_or_insert_with(new_tree)
                    .apply_spawn_progress(progress);
            }
            SpineProjectionEvent::ClearCompletedTurnOverlays { turn_id, .. } => {
                if let Some(tree) = &mut root.spine_tree {
                    let children = tree.incomplete_spawn_root_thread_ids(Some(&turn_id));
                    tree.clear_completed_spawn_overlays(&turn_id);
                    root.navigation.retire_spawn_subtrees(&children);
                }
            }
            SpineProjectionEvent::ClearIncompleteOverlays { turn_id, .. } => {
                if let Some(tree) = &mut root.spine_tree {
                    let children = tree.incomplete_spawn_root_thread_ids(turn_id.as_deref());
                    tree.clear_incomplete_spawn_overlays(turn_id.as_deref());
                    root.navigation.retire_spawn_subtrees(&children);
                }
            }
            SpineProjectionEvent::Invalidate { .. } => root.spine_tree = None,
            SpineProjectionEvent::SpawnProgressUpdated(_)
            | SpineProjectionEvent::ViewChanged { .. } => {}
        }
    }
}
