//! Checkpoint native fork context edits without rewriting canonical Spine source records.
use super::*;

impl Session {
    pub(crate) async fn project_spine_fork_context(
        &self,
        prefix: &[RolloutItem],
    ) -> CodexResult<Vec<RolloutItem>> {
        use crate::spine::coordinator::CodexSpineCoordinator;
        use crate::spine::coordinator::ReplayMode;
        use crate::spine::coordinator::replay_mode;
        use crate::spine::observer::CodexSpineObserverHandler;

        let turn = self.new_default_turn().await;
        let reconstruction = self.reconstruct_history_from_rollout(&turn, prefix).await;
        let effective = crate::spine::effective_rollout(prefix);
        let ReplayMode::Canonical { thread, records } =
            replay_mode(&effective).map_err(|error| CodexErr::Fatal(error.to_string()))?
        else {
            return Err(CodexErr::Fatal(
                "Spine fork requires canonical history".to_string(),
            ));
        };
        let mut coordinator = CodexSpineCoordinator::new_with_observer(
            self.thread_id.to_string(),
            turn.config.spine.sdk().clone(),
            CodexSpineObserverHandler::default(),
        )
        .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        let projection = coordinator
            .replay_canonical(&effective, &reconstruction.history, thread, records)
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        let mut history = prefix
            .iter()
            .filter(|item| matches!(item, RolloutItem::SessionMeta(_)))
            .cloned()
            .collect::<Vec<_>>();
        if let Some(snapshot) = reconstruction.world_state_baseline {
            history.push(RolloutItem::WorldState(WorldStateItem::full(
                snapshot.into_object(),
            )));
        }
        if let Some(context) = reconstruction.reference_context_item {
            history.push(RolloutItem::TurnContext(context));
        }
        history.extend(
            projection
                .context
                .items
                .into_iter()
                .map(RolloutItem::ResponseItem),
        );
        Ok(history)
    }

    pub(crate) async fn checkpoint_spine_fork_context(
        &self,
        prefix: &[RolloutItem],
        transformed: &[RolloutItem],
    ) -> Vec<RolloutItem> {
        let turn = self.new_default_turn().await;
        let reconstruction = self
            .reconstruct_history_from_rollout(&turn, transformed)
            .await;
        // Projected rows omit the parent's rejection events and checkpoints.
        // A paginated child may resume from this checkpoint alone.
        let mut rejected_audio_file_ids =
            rollout_reconstruction::collect_rejected_audio_file_ids(prefix);
        rejected_audio_file_ids.extend(reconstruction.rejected_audio_file_ids);
        let (window_number, window_ids) = self.next_auto_compact_window().await;
        let mut clock = crate::observation_clock::ObservationClock::default();
        clock.restore(prefix);
        let mut history = prefix.to_vec();
        history.push(RolloutItem::Compacted(Box::new(CompactedItem {
            message: String::new(),
            replacement_history: Some(reconstruction.history),
            guardian_history: reconstruction.guardian_history,
            retained_context: Some(reconstruction.retained_context),
            mcp_resource_origins: self.services.mcp_runtime.resource_origin_checkpoint(),
            window_number: Some(window_number),
            first_window_id: Some(window_ids.first_window_id),
            previous_window_id: window_ids.previous_window_id,
            window_id: Some(window_ids.window_id),
            compaction_response_id: None,
            latest_token_usage_record: None,
            resume_metadata: Some(CompactionResumeMetadata {
                multi_agent_version: self.multi_agent_version(),
                last_started_turn_id: reconstruction.last_started_turn_id,
                turn_attribution: reconstruction.turn_attribution,
                previous_turn_settings: reconstruction.previous_turn_settings,
                rejected_audio_file_ids: rejected_audio_file_ids.into(),
                spine_audio_edits: None,
                next_item_ordinal: Some(codex_history::next_model_id_ordinals(prefix).0),
                spawn_environment_grant: None,
                dynamic_tools: None,
                observation_clock_floor_ms: clock.floor_ms(),
            }),
        })));
        if let Some(snapshot) = reconstruction.world_state_baseline {
            history.push(RolloutItem::WorldState(WorldStateItem::full(
                snapshot.into_object(),
            )));
        }
        if let Some(context) = reconstruction.reference_context_item {
            history.push(RolloutItem::TurnContext(context));
        }
        history
    }
}
