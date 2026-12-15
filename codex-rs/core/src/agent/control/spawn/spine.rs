//! Reserve a complete Spine spawn batch before starting any of its children.
//! Both ordinary and batch spawns then use the same prepared-agent start path.
use super::*;

impl LocalAgentControl {
    /// Reserve every child in a Spine batch before any child thread is created.
    pub(crate) async fn prepare_agent_spawn_batch(
        &self,
        config: Config,
        requests: Vec<SpawnAgentBatchRequest>,
    ) -> CodexResult<Vec<PreparedAgentSpawn>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let spawn_started_at = Instant::now();
        let membership = self.runtime.admit_start()?;
        let state = self.runtime.upgrade()?;
        let mut batch_parent_thread_id = None;
        for request in &requests {
            if request.options.fork_mode != Some(SpawnAgentForkMode::FullHistoryAtSamplingStart)
                || request.options.fork_parent_spawn_call_id.is_none()
            {
                return Err(CodexErr::InvalidRequest(
                    "prepared agent batches require a sampling-boundary fork and parent call id"
                        .to_string(),
                ));
            }
            let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                ..
            }) = &request.session_source
            else {
                return Err(CodexErr::InvalidRequest(
                    "prepared agent batches require thread-spawn session sources".to_string(),
                ));
            };
            if agent_path.is_none() {
                return Err(CodexErr::InvalidRequest(
                    "prepared agent batches require agent paths".to_string(),
                ));
            }
            if crate::agent::exceeds_thread_spawn_depth_limit(*depth, config.agent_max_depth) {
                return Err(CodexErr::UnsupportedOperation(format!(
                    "agent depth limit reached: max depth is {}",
                    config.agent_max_depth
                )));
            }
            if request.options.parent_thread_id != Some(*parent_thread_id) {
                return Err(CodexErr::InvalidRequest(
                    "prepared agent batch parent metadata is inconsistent".to_string(),
                ));
            }
            if batch_parent_thread_id
                .replace(*parent_thread_id)
                .is_some_and(|batch_parent| batch_parent != *parent_thread_id)
            {
                return Err(CodexErr::InvalidRequest(
                    "prepared agent batches must share one parent thread".to_string(),
                ));
            }
            if !is_v2_resident_session_source(&request.session_source) {
                return Err(CodexErr::UnsupportedOperation(
                    "prepared agent batches require task-path thread-spawn sources".to_string(),
                ));
            }
        }

        let multi_agent_version = state
            .effective_multi_agent_version_for_spawn(
                &InitialHistory::New,
                Some(&requests[0].session_source),
                requests[0].options.parent_thread_id,
                /*forked_from_thread_id*/ None,
                &config,
            )
            .await;
        self.runtime.spine_spawn_limiter.initialize(
            config
                .spine_spawn
                .max_concurrent_threads_per_session
                .saturating_sub(1),
        );
        let count = requests.len();
        let execution_reservations = self.reserve_spine_spawn_slots(count)?;
        let registry_reservations = self
            .runtime
            .registry
            .reserve_spawn_slots(/*max_threads*/ None, count)?;

        let mut prepared = Vec::with_capacity(count);
        for ((request, mut reservation), execution_reservation) in requests
            .into_iter()
            .zip(registry_reservations)
            .zip(execution_reservations)
        {
            let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                agent_role,
                ..
            }) = request.session_source
            else {
                unreachable!("batch sources were validated before reservation");
            };
            let (session_source, mut agent_metadata) = self.prepare_thread_spawn(
                &mut reservation,
                &config,
                parent_thread_id,
                depth,
                agent_path,
                agent_role,
                /*preferred_agent_nickname*/ None,
            )?;
            agent_metadata.suppress_parent_completion_notification =
                request.suppress_parent_completion_notification;
            let inheritance = SpawnAgentThreadInheritance {
                environments: match &request.options.environments {
                    Some(environments) => Some(environments.clone()),
                    None => {
                        self.inherited_environments_for_source(&state, Some(&session_source))
                            .await
                    }
                },
                exec_policy: inherited_exec_policy_for_source(
                    &state,
                    Some(&session_source),
                    &config,
                )
                .await,
                disabled_plugin_ids: match request.options.disabled_plugin_ids.clone() {
                    Some(ids) => Some(ids),
                    None => Some(
                        state
                            .get_thread(parent_thread_id)
                            .await?
                            .thread_settings_snapshot()
                            .await
                            .disabled_plugin_ids,
                    ),
                },
            };
            prepared.push(PreparedAgentSpawn {
                membership: membership.clone(),
                spawn_started_at,
                residency_reservation: None,
                config: config.clone(),
                options: request.options,
                parent_thread_id: Some(parent_thread_id),
                child_thread_id: None,
                multi_agent_version,
                notification_source: Some(session_source.clone()),
                session_source: Some(session_source),
                agent_metadata,
                reservation,
                residency_slot: None,
                execution_reservation: Some(execution_reservation),
                inheritance,
            });
        }
        Ok(prepared)
    }

    pub(crate) async fn spawn_prepared_agent_with_metadata(
        &self,
        prepared: PreparedAgentSpawn,
        initial_input: Vec<UserInput>,
    ) -> CodexResult<LiveAgent> {
        let initial_input = resolve_client_inputs(initial_input)
            .await
            .map_err(|err| err.with_agent_context(AgentErrorContext::InputAdmission))?;
        let initial_input = SpawnInitialInput::UserInput(initial_input);
        let (agent, _) =
            Box::pin(self.spawn_prepared_agent_internal(initial_input, prepared)).await?;
        Ok(agent)
    }
}
