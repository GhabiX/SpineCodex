//! Keep native resume context and canonical Spine lineage distinct at every entrypoint.
use super::*;

impl ThreadManagerState {
    pub(crate) async fn load_resumed_history(
        &self,
        metadata: &StoredThread,
        config: &Config,
    ) -> CodexResult<ResumedHistory> {
        let thread_id = metadata.thread_id;
        let params = LoadThreadHistoryParams {
            thread_id,
            include_archived: true,
        };
        let context = match (metadata.history_mode, &metadata.rollout_path) {
            (ThreadHistoryMode::Legacy, Some(rollout_path)) => {
                let stored = self
                    .thread_store
                    .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                        rollout_path: rollout_path.clone(),
                        include_archived: true,
                        include_history: true,
                    })
                    .await
                    .map_err(thread_store_rollout_read_error)?;
                let history = stored.history.ok_or_else(|| {
                    CodexErr::Fatal(format!(
                        "thread {thread_id} did not include persisted history"
                    ))
                })?;
                StoredModelContext {
                    thread_id,
                    items: history.items,
                    revision: history.revision,
                }
            }
            (ThreadHistoryMode::Legacy, None) => self.load_legacy_model_context(params).await?,
            (ThreadHistoryMode::Paginated, _) => self.load_latest_model_context(params).await?,
        };
        self.resumed_history_from_context(metadata, config, context)
            .await
    }

    /// Keep the exact context and revision checked by the caller. Only paginated
    /// Spine replay needs earlier records outside that model window.
    pub(crate) async fn resumed_history_from_context(
        &self,
        metadata: &StoredThread,
        config: &Config,
        context: StoredModelContext,
    ) -> CodexResult<ResumedHistory> {
        let thread_id = metadata.thread_id;
        let spine_history = if metadata.history_mode == ThreadHistoryMode::Paginated
            && config.features.enabled(codex_features::Feature::SpineJit)
        {
            let complete = self
                .thread_store
                .load_complete_history(LoadThreadHistoryParams {
                    thread_id,
                    include_archived: true,
                })
                .await
                .map_err(thread_store_rollout_read_error)?;
            Some(Arc::new(complete.items))
        } else {
            None
        };
        Ok(ResumedHistory {
            conversation_id: thread_id,
            history: Arc::new(context.items),
            history_revision: context.revision,
            spine_history,
            rollout_path: metadata.rollout_path.clone(),
        })
    }
}
