use super::*;
use crate::agent::api::AgentInfo;
use codex_protocol::error::CodexErrorDetails;
use codex_thread_store::PersistContext;
use codex_thread_store::ThreadStoreError;
use std::collections::HashSet;

impl LocalAgentControl {
    /// Submit a shutdown request for a live agent without marking it explicitly closed in
    /// persisted spawn-edge state.
    #[cfg(test)]
    pub(crate) async fn shutdown_live_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        self.shutdown_live_thread(&state, &thread).await
    }

    async fn shutdown_live_thread(
        &self,
        state: &ThreadManagerState,
        thread: &Arc<CodexThread>,
    ) -> CodexResult<String> {
        let agent_id = thread.session.thread_id;
        thread
            .session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
        if let Some(live_thread) = thread.session.live_thread() {
            match live_thread.flush().await {
                Ok(()) => {}
                // Flush can also report missing metadata while a writer is still live.
                Err(ThreadStoreError::ThreadNotFound { thread_id })
                    if thread_id == agent_id
                        && (matches!(
                            live_thread.local_rollout_path().await,
                            Err(ThreadStoreError::ThreadNotFound { .. })
                        ) || !thread.is_running()) => {}
                Err(err) => return Err(std::io::Error::other(err).into()),
            }
        }
        let result = if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
            Ok(String::new())
        } else {
            state
                .send_pinned_op(
                    thread,
                    Op::Shutdown {},
                    /*parent_turn_id*/ None,
                    /*root_turn_id*/ None,
                    /*residency_guard*/ None,
                    /*message_delivery*/ None,
                )
                .await
        };
        thread.wait_until_terminated().await;
        let _ = state.remove_thread_if_matches(&agent_id, thread).await;
        let threads = state.threads.read().await;
        if threads.get(&agent_id).is_none_or(|thread| {
            !Arc::ptr_eq(
                &self.runtime.registry,
                &thread.session.services.local_agent_runtime.registry,
            )
        }) {
            self.release_agent_registration(agent_id);
        }
        result
    }

    fn release_agent_registration(&self, agent_id: ThreadId) {
        if let Some(agent_path) = self
            .runtime
            .registry
            .agent_metadata_for_thread(agent_id)
            .and_then(|metadata| metadata.agent_path)
        {
            self.release_execution_reservation(&agent_path);
        }
        self.runtime.registry.release_spawned_thread(agent_id);
        self.runtime.mailboxes.remove(agent_id);
    }

    async fn shutdown_live_agent_for_spine_spawn(
        &self,
        state: &Arc<ThreadManagerState>,
        agent_id: ThreadId,
    ) -> CodexResult<()> {
        let mut failures = Vec::new();
        match state.get_thread(agent_id).await {
            Ok(thread) => {
                thread
                    .session
                    .ensure_rollout_materialized(PersistContext::Standard)
                    .await;
                if let Err(error) = thread.session.flush_rollout().await {
                    failures.push(error.to_string());
                }
                if !matches!(thread.agent_status().await, AgentStatus::Shutdown)
                    && let Err(error) = state
                        .send_op(
                            agent_id,
                            Op::Shutdown {},
                            /*parent_turn_id*/ None,
                            /*root_turn_id*/ None,
                            /*message_delivery*/ None,
                        )
                        .await
                {
                    failures.push(error.to_string());
                }
                thread.wait_until_terminated().await;
            }
            Err(error)
                if matches!(
                    error.details(),
                    CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                ) => {}
            Err(error) => failures.push(error.to_string()),
        }
        let _ = state.remove_thread(&agent_id).await;
        self.forget_v2_residency(agent_id);
        if let Some(agent_path) = self
            .runtime
            .registry
            .agent_metadata_for_thread(agent_id)
            .and_then(|metadata| metadata.agent_path)
        {
            self.release_execution_reservation(&agent_path);
        }
        self.runtime.registry.release_spawned_thread(agent_id);
        self.runtime.mailboxes.remove(agent_id);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CodexErr::Fatal(format!(
                "agent {agent_id} shutdown completed with errors: {}",
                failures.join("; ")
            )))
        }
    }

    /// Mark `agent_id` as explicitly closed in persisted spawn-edge state, then shut down the
    /// agent and any live descendants reached from the in-memory tree.
    pub(crate) async fn close_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let state = self.runtime.upgrade()?;
        let metadata = self.get_agent_metadata(agent_id);
        let known_agent = metadata.is_some();
        let (snapshot, thread) = match state.get_thread(agent_id).await {
            Ok(thread) => {
                if thread.session.session_id() != self.session_id() {
                    return Err(CodexErr::ThreadNotFound(agent_id));
                }
                let agent = LiveAgent {
                    thread_id: agent_id,
                    metadata: metadata.unwrap_or_default(),
                    status: thread.agent_status().await,
                };
                let config = Box::new(thread.config_snapshot().await);
                if !config.ephemeral
                    && let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    warn!("failed to persist thread-spawn edge status for {agent_id}: {err}");
                }
                (AgentInfo::Loaded { agent, config }, Some(thread))
            }
            Err(err)
                if known_agent && matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) =>
            {
                if let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    return Err(CodexErr::Fatal(format!(
                        "failed to persist stale thread-spawn edge status for {agent_id}: {err}"
                    )));
                }
                (AgentInfo::Unloaded(metadata.unwrap_or_default()), None)
            }
            Err(err) => return Err(err),
        };
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let result = if let Some(thread) = thread {
            self.shutdown_live_thread(&state, &thread).await.map(drop)
        } else {
            let threads = state.threads.read().await;
            if !threads.contains_key(&agent_id) {
                self.release_agent_registration(agent_id);
            }
            Ok(())
        };
        self.shutdown_descendants(descendant_ids).await?;
        match result {
            Err(err)
                if known_agent
                    && matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) =>
            {
                Ok(snapshot)
            }
            result => result.map(|_| snapshot),
        }
    }

    /// Release an unloaded agent's slot and close any live descendants it owns.
    pub(crate) async fn close_unloaded_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let state = self.runtime.upgrade()?;
        let metadata = self.runtime.ensure_agent_known(agent_id)?;
        {
            let threads = state.threads.read().await;
            if threads.contains_key(&agent_id) {
                return Err(CodexErr::ThreadNotFound(agent_id));
            }
            self.release_agent_registration(agent_id);
        }
        self.shutdown_descendants(descendant_ids).await?;
        Ok(AgentInfo::Unloaded(metadata))
    }

    /// Shut down `agent_id` and any live descendants reachable from the in-memory spawn tree.
    #[cfg(test)]
    pub(crate) async fn shutdown_agent_tree(&self, agent_id: ThreadId) -> CodexResult<String> {
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let result = self.shutdown_live_agent(agent_id).await;
        self.shutdown_descendants(descendant_ids).await?;
        result
    }

    pub(super) async fn shutdown_descendants(&self, ids: Vec<ThreadId>) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        for descendant_id in ids {
            let thread = match state.threads.read().await.get(&descendant_id) {
                Some(thread)
                    if !thread.session_source().is_internal()
                        && thread.session.session_id() == self.session_id() =>
                {
                    Arc::clone(thread)
                }
                Some(_) => continue,
                None => {
                    // The app-server may have unloaded this runtime. Drop its slot in this tree.
                    self.release_agent_registration(descendant_id);
                    continue;
                }
            };
            match self.shutdown_live_thread(&state, &thread).await {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Stop every live agent in the supplied Spine Spawn subtrees at a topology fixed point.
    pub(crate) async fn shutdown_spine_spawn_subtrees(
        &self,
        roots: &[ThreadId],
    ) -> CodexResult<()> {
        let _settlement = self.runtime.registry.begin_spine_spawn_settlement().await;
        let state = self.runtime.upgrade()?;
        let mut failures = Vec::new();
        let mut transaction_threads = HashSet::new();
        loop {
            for root in roots {
                transaction_threads.insert(*root);
                if let Some(agent_graph_store) = state.agent_graph_store() {
                    match agent_graph_store
                        .list_thread_spawn_descendants(*root, /*status_filter*/ None)
                        .await
                    {
                        Ok(descendants) => transaction_threads.extend(descendants),
                        Err(error) => failures.push(format!(
                            "{root}: failed to load persisted spawn descendants: {error}"
                        )),
                    }
                }
                transaction_threads
                    .extend(self.runtime.live_thread_spawn_descendants(*root).await?);
            }

            let mut edge_close_failed = false;
            if let Some(agent_graph_store) = state.agent_graph_store() {
                let mut current_threads = transaction_threads.iter().copied().collect::<Vec<_>>();
                current_threads.sort_by_key(std::string::ToString::to_string);
                for thread_id in current_threads {
                    if let Err(error) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            thread_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                    {
                        edge_close_failed = true;
                        failures.push(format!(
                            "{thread_id}: failed to close persisted spawn edge: {error}"
                        ));
                    }
                }
            }

            let mut live = Vec::new();
            for thread_id in &transaction_threads {
                if state.get_thread(*thread_id).await.is_ok() {
                    live.push(*thread_id);
                }
            }
            let had_live_threads = !live.is_empty();
            live.sort_by_key(std::string::ToString::to_string);
            for thread_id in live {
                if let Err(error) = self
                    .shutdown_live_agent_for_spine_spawn(&state, thread_id)
                    .await
                {
                    failures.push(format!("{thread_id}: {error}"));
                }
            }
            if had_live_threads {
                continue;
            }

            if let Some(agent_graph_store) = state.agent_graph_store() {
                let mut open_descendants = HashSet::new();
                let mut current_threads = transaction_threads.iter().copied().collect::<Vec<_>>();
                current_threads.sort_by_key(std::string::ToString::to_string);
                for thread_id in current_threads {
                    match agent_graph_store
                        .list_thread_spawn_children(
                            thread_id,
                            Some(codex_agent_graph_store::ThreadSpawnEdgeStatus::Open),
                        )
                        .await
                    {
                        Ok(children) => open_descendants.extend(children),
                        Err(error) => failures.push(format!(
                            "{thread_id}: failed to verify persisted spawn children: {error}"
                        )),
                    }
                }
                if !open_descendants.is_empty() {
                    transaction_threads.extend(open_descendants);
                    if edge_close_failed {
                        break;
                    }
                    continue;
                }
            }
            break;
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CodexErr::Fatal(format!(
                "spine.spawn subtree shutdown completed with errors: {}",
                failures.join("; ")
            )))
        }
    }
}
