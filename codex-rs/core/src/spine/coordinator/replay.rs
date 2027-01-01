use super::super::context_handler::response_item_to_source;
use super::*;

impl CodexSpineCoordinator {
    pub(crate) fn replay_canonical(
        &mut self,
        effective: &[(usize, &RolloutItem)],
        native_history: &[ResponseItemEnvelope],
        replay_thread: ThreadNamespace,
        records: Vec<SamplingArchiveRecord>,
    ) -> Result<InstalledCanonicalCommit, CoordinatorError> {
        self.require_healthy()?;
        let mut records = records.into_iter();
        let mut inputs = Vec::new();
        let mut epoch = ContextEpoch::ZERO;
        let mut projected_source_items = Vec::new();
        let mut row_edits = BTreeMap::new();
        // Commits of the current epoch and the sources of their replies.
        let mut replies = Vec::new();
        let mut next_boundary = 0u64;
        let mut context_window_samples = Vec::new();
        let mut replay_record_thread = replay_thread.clone();
        let continuation_thread = self.runtime.thread().clone();

        let first_started =
            effective
                .iter()
                .enumerate()
                .find_map(|(index, (_, item))| match item {
                    RolloutItem::SpineSamplingStarted(started) => Some((index, started)),
                    _ => None,
                });
        let start_index = if let Some((index, started)) = first_started
            && let Some(seed) = &started.replay_seed
        {
            let seed: Vec<ReplaySeedItem> =
                serde_json::from_value(seed.clone()).map_err(|error| {
                    CoordinatorError::Replay(format!("invalid initialization seed: {error}"))
                })?;
            for item in seed {
                match item {
                    ReplaySeedItem::Source { boundary, item } => {
                        let item = super::archive::seed_response_item(item)?;
                        let (input, projected) =
                            response_item_to_source(&item, RawBoundary(boundary));
                        inputs.push(input.into());
                        projected_source_items.push(projected);
                        next_boundary = boundary.saturating_add(1);
                    }
                    ReplaySeedItem::Compact {
                        barrier,
                        replacement,
                    } => {
                        epoch = barrier.next_epoch;
                        next_boundary = barrier
                            .replacement_boundaries
                            .last()
                            .map_or(barrier.boundary.0, |boundary| boundary.0)
                            .saturating_add(1);
                        inputs.push(ReplayInput::Compact(barrier));
                        projected_source_items = replacement
                            .into_iter()
                            .map(super::archive::seed_response_item)
                            .collect::<Result<Vec<_>, _>>()?;
                    }
                    ReplaySeedItem::Usage {
                        boundary,
                        input_tokens,
                        model_context_window,
                    } => {
                        inputs.push(ReplayInput::Usage(TokenUsageSample {
                            boundary: RawBoundary(boundary),
                            input_tokens,
                        }));
                        if let Some(model_context_window) = model_context_window {
                            context_window_samples.push(ContextWindowSample {
                                boundary: RawBoundary(boundary),
                                model_context_window,
                            });
                        }
                    }
                }
            }
            index
        } else {
            0
        };
        // The sampling that has started but not committed, and its first source.
        let mut open_sampling = None;
        let withdraw_unsaved = |items: &mut [ResponseItemEnvelope]| {
            let mut unsaved = super::unsaved::UnsavedReceipts::default();
            for item in items {
                unsaved.withdraw(&mut item.item);
            }
        };
        for (_, item) in &effective[start_index..] {
            let source = match item {
                RolloutItem::ResponseItem(item) => Some(item.clone()),
                RolloutItem::InterAgentCommunication(communication) => {
                    Some(communication.to_model_input_item().into())
                }
                _ => None,
            };
            if let Some(item) = source {
                let boundary = RawBoundary(next_boundary);
                let (input, projected) = response_item_to_source(&item, boundary);
                projected_source_items.push(projected);
                next_boundary = boundary.0.saturating_add(1);
                inputs.push(input.into());
                continue;
            }
            match item {
                RolloutItem::SpineSamplingStarted(_) | RolloutItem::SpineTransition(_) => {
                    if decode_spine_rollout_item(item)?.is_none() {
                        continue;
                    }
                    let record = records.next().ok_or_else(|| {
                        CoordinatorError::Replay(
                            "canonical replay record order diverged".to_string(),
                        )
                    })?;
                    replay_record_thread = match &record {
                        SamplingArchiveRecord::SamplingStarted(started) => {
                            if let Some((attempt, start)) = &open_sampling
                                && *attempt != started.attempt_id
                            {
                                withdraw_unsaved(&mut projected_source_items[*start..]);
                                open_sampling = None;
                            }
                            open_sampling.get_or_insert_with(|| {
                                (started.attempt_id.clone(), projected_source_items.len())
                            });
                            started.attempt_id.thread().clone()
                        }
                        SamplingArchiveRecord::SamplingCommit(commit) => {
                            if let Some((_, start)) = open_sampling.take() {
                                replies.push((start..projected_source_items.len(), commit.clone()));
                            }
                            commit.commit_id.thread().clone()
                        }
                    };
                    inputs.push(ReplayInput::Archive(record));
                }
                RolloutItem::Compacted(compacted) => {
                    if let Some(edits) = compacted
                        .resume_metadata
                        .as_ref()
                        .and_then(|metadata| metadata.spine_audio_edits.as_ref())
                    {
                        let replacement =
                            compacted.replacement_history.as_deref().ok_or_else(|| {
                                CoordinatorError::Replay("missing audio checkpoint history".into())
                            })?;
                        for edit in edits {
                            let row =
                                replay_audio_edit(edit, &projected_source_items, replacement)?;
                            row_edits.insert(edit.source_index, row);
                        }
                        continue;
                    }
                    row_edits.clear();
                    replies.clear();
                    open_sampling = None;
                    let boundary = RawBoundary(next_boundary);
                    let replacement_items =
                        compacted.replacement_history.clone().unwrap_or_else(|| {
                            vec![
                                ResponseItem::Message {
                                    status: None,
                                    encrypted_content: None,
                                    id: None,
                                    role: "assistant".to_string(),
                                    content: vec![
                                        codex_protocol::models::ContentItem::OutputText {
                                            annotations: None,
                                            logprobs: None,
                                            text: compacted.message.clone(),
                                        },
                                    ],
                                    phase: None,
                                    internal_chat_message_metadata_passthrough: None,
                                }
                                .into(),
                            ]
                        });
                    let replacement_boundaries = (0..replacement_items.len())
                        .scan(boundary.0, |next, _| {
                            *next = next.saturating_add(1);
                            Some(RawBoundary(*next))
                        })
                        .collect::<Vec<_>>();
                    let next_epoch = epoch.checked_next().ok_or_else(|| {
                        CoordinatorError::Replay("Spine replay epoch exhausted".to_string())
                    })?;
                    inputs.push(ReplayInput::Compact(
                        SpineCompactBarrierV1::new(
                            replay_record_thread.clone(),
                            epoch,
                            next_epoch,
                            boundary,
                            replacement_boundaries.clone(),
                        )
                        .map_err(|error| CoordinatorError::Replay(error.to_string()))?,
                    ));
                    epoch = next_epoch;
                    projected_source_items = replacement_items;
                    next_boundary = replacement_boundaries.last().map_or_else(
                        || boundary.0.saturating_add(1),
                        |boundary| boundary.0.saturating_add(1),
                    );
                }
                RolloutItem::EventMsg {
                    event: codex_protocol::protocol::EventMsg::TokenCount(event),
                    ..
                } => {
                    if let Some(info) = event.info.as_ref() {
                        if let Some(model_context_window) = info.model_context_window {
                            context_window_samples.push(ContextWindowSample {
                                boundary: RawBoundary(next_boundary),
                                model_context_window,
                            });
                        }
                        inputs.push(ReplayInput::Usage(TokenUsageSample {
                            boundary: RawBoundary(next_boundary),
                            input_tokens: info.last_token_usage.input_tokens,
                        }));
                    }
                }
                RolloutItem::SessionMeta(_)
                | RolloutItem::ResponseItem(_)
                | RolloutItem::InterAgentCommunication(_)
                | RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::DynamicToolsUpdated { .. }
                | RolloutItem::TurnContext(_)
                | RolloutItem::TokenUsageRecord(_)
                | RolloutItem::SecurityRiskScore(_)
                | RolloutItem::RealtimeItem(_)
                | RolloutItem::RetainedContext(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::EventMsg { .. } => {}
            }
        }

        if let Some((_, start)) = open_sampling {
            withdraw_unsaved(&mut projected_source_items[start..]);
        }

        let prepared = CanonicalReplay::new(replay_thread)
            .map_err(|error| CoordinatorError::Replay(error.to_string()))?
            .with_runtime_config(self.runtime_config.clone())
            .map_err(|error| CoordinatorError::Replay(error.to_string()))?
            .prepare(inputs)
            .map_err(|error| CoordinatorError::Replay(error.to_string()))?;
        let projection = prepared.projection.clone();
        let usage_samples = prepared.usage_samples.clone();
        let live_plan = prepared.live_plan.clone();
        let mut runtime = prepared.into_runtime();
        let snapshot = runtime.source_snapshot();
        if snapshot.cells().len() != projected_source_items.len() {
            return Err(CoordinatorError::Replay(
                "canonical source identities diverged from native source items".to_string(),
            ));
        }
        let source_items = snapshot
            .cells()
            .iter()
            .map(|cell| cell.id.clone())
            .zip(projected_source_items.iter().cloned())
            .collect::<BTreeMap<_, _>>();
        for (reply, commit) in replies {
            row_edits.extend(super::settled::settled_rows(
                &projection,
                &commit,
                reply.map(|index| (index, &projected_source_items[index].item)),
            ));
        }
        let bind_row_edits = |runtime: &SamplingRuntime| {
            if row_edits.is_empty() {
                return BTreeMap::new();
            }
            let snapshot = runtime.source_snapshot();
            snapshot
                .cells()
                .iter()
                .enumerate()
                .filter_map(|(index, cell)| {
                    row_edits
                        .get(&index)
                        .map(|item| (cell.id.clone(), item.clone()))
                })
                .collect()
        };
        let context = match live_plan {
            Some(plan) => {
                let nodes = NodeLabels::new(
                    runtime.projection(),
                    runtime.node_context_costs(&context_window_samples),
                );
                prepare_codex_context_plan(
                    &plan,
                    &runtime.source_snapshot(),
                    &source_items,
                    &bind_row_edits(&runtime),
                    None,
                    &nodes,
                    &self.node_prompt,
                )?
            }
            None => PreparedCodexContextPlan {
                items: native_history.to_vec(),
                user_messages: Vec::new(),
            },
        };
        runtime.continue_in_namespace(continuation_thread)?;
        let source_items = runtime
            .source_snapshot()
            .cells()
            .iter()
            .map(|cell| cell.id.clone())
            .zip(projected_source_items)
            .collect();

        self.replay_seed = None;
        self.row_edits = bind_row_edits(&runtime);
        self.runtime = runtime;
        self.next_boundary = next_boundary;
        self.source_items = source_items;
        self.usage_samples = usage_samples;
        self.context_window_samples = context_window_samples;
        self.user_messages = context.user_messages.clone();
        Ok(InstalledCanonicalCommit {
            context,
            projection,
            settled_spawn_call_ids: Vec::new(),
        })
    }
}

fn replay_audio_edit(
    edit: &codex_history::SpineAudioEdit,
    sources: &[ResponseItemEnvelope],
    replacement: &[ResponseItemEnvelope],
) -> Result<Option<ResponseItemEnvelope>, CoordinatorError> {
    let invalid = || CoordinatorError::Replay(format!("invalid audio checkpoint edit {edit:?}"));
    let source = sources.get(edit.source_index).ok_or_else(invalid)?;
    let Some(index) = edit.replacement_index else {
        if matches!(source.item, ResponseItem::Reasoning { .. })
            || source.audio_parts().next().is_some()
        {
            return Ok(None);
        }
        return Err(invalid());
    };
    let row = replacement.get(index).ok_or_else(invalid)?;
    if (source.id().is_some() && source.id() != row.id())
        || row.audio_parts().count() >= source.audio_parts().count()
    {
        return Err(invalid());
    }
    Ok(Some(row.clone()))
}
