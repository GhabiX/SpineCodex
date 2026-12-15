//! Local Spine execution uses the tree's runtime handles and dedicated admission capacity.
//! Native agent backends retain their shared `AgentControl` contract and snapshot streams.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::codex_thread::resolve_client_inputs;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::turn_input::TurnStartOptions;
use codex_protocol::user_input::UserInput;

use super::AgentStatus;
use super::CodexErr;
use super::LocalAgentControl;
use super::Op;
use super::ThreadManagerState;
use codex_protocol::error::CodexErrorDetails;
use codex_thread_store::PersistContext;

impl LocalAgentControl {
    /// Spine waits for local turn settlement using the runtime's existing status channel.
    pub(crate) async fn subscribe_spine_status(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<tokio::sync::watch::Receiver<crate::agent::AgentStatus>> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(thread_id).await?;
        Ok(thread.subscribe_status())
    }
    pub(crate) async fn wait_for_spine_spawn_turn_idle(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(thread_id).await?;
        loop {
            if thread.session.active_turn.lock().await.is_none() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Sends a continuation after the caller has atomically reserved a Spine execution slot.
    pub(crate) async fn send_spine_spawn_continuation(
        &self,
        thread_id: ThreadId,
        agent_path: &AgentPath,
        input: Vec<UserInput>,
        start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        let result = match resolve_client_inputs(input).await {
            Ok(input) => self.send_input(thread_id, input, start_options).await,
            Err(error) => Err(error),
        };
        if result.is_err() {
            self.release_execution_reservation(agent_path);
        }
        result
    }
}

impl LocalAgentControl {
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
                        .send_pinned_op(
                            &thread,
                            Op::Shutdown {},
                            /*parent_turn_id*/ None,
                            /*root_turn_id*/ None,
                            /*residency_guard*/ None,
                            /*message_delivery*/ None,
                        )
                        .await
                {
                    failures.push(error.to_string());
                }
                thread.wait_until_terminated().await;
                let _ = state.remove_thread_if_matches(&agent_id, &thread).await;
            }
            Err(error)
                if matches!(
                    error.details(),
                    CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                ) => {}
            Err(error) => failures.push(error.to_string()),
        }
        let threads = state.threads.read().await;
        if !threads.contains_key(&agent_id) {
            self.runtime.forget_v2_residency(agent_id);
            self.release_agent_registration(agent_id);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CodexErr::Fatal(format!(
                "agent {agent_id} shutdown completed with errors: {}",
                failures.join("; ")
            )))
        }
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
