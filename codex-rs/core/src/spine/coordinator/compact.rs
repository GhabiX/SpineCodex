//! Prepare compact successors before persistence; install only durable checkpoints.
use super::*;
use codex_history::SpineAudioEdit;
use std::collections::HashMap;

pub(crate) struct PreparedCanonicalCompact {
    runtime: SamplingRuntime,
    next_boundary: u64,
    source_items: BTreeMap<spine_core::host::SourceCellId, ResponseItemEnvelope>,
    barrier: SpineCompactBarrierV1,
    replacement: Vec<RolloutItem>,
}

pub(crate) struct PreparedAudioCheckpoint {
    pub(crate) edits: Vec<SpineAudioEdit>,
    replacements: BTreeMap<SourceCellId, Option<ResponseItemEnvelope>>,
}

impl CodexSpineCoordinator {
    /// An audio eviction edits model input without retiring the active Spine
    /// branch. Bind the affected rows to canonical sources before persistence:
    /// projection frames and repeated recordings have no reliable text identity.
    pub(crate) fn prepare_audio_edits(
        &self,
        input: &[ResponseItemEnvelope],
        changes: &BTreeMap<usize, Option<usize>>,
        replacement: &[ResponseItemEnvelope],
    ) -> Result<Option<PreparedAudioCheckpoint>, CoordinatorError> {
        self.require_healthy()?;
        if self.replay_seed.is_some() {
            // Before the first sampling record, the replacement itself seeds replay.
            return Ok(None);
        }
        let mut positions = BTreeMap::new();
        let context = self.prepare_live_context(Some(&mut positions))?;
        let snapshot = self.runtime.source_snapshot();
        // Forked epochs can contain multiple threads with overlapping ordinals.
        let source_indices = snapshot
            .cells()
            .iter()
            .enumerate()
            .map(|(index, cell)| (&cell.id, index))
            .collect::<HashMap<_, _>>();
        let mut edits = Vec::with_capacity(changes.len());
        let mut replacements = BTreeMap::new();
        for (&position, &replacement_index) in changes {
            let invalid = || {
                CoordinatorError::Identity(format!(
                    "invalid audio edit at model position {position}"
                ))
            };
            let id = positions.remove(&position).ok_or_else(invalid)?;
            let source_index = *source_indices.get(&id).ok_or_else(invalid)?;
            let row = context.items.get(position).ok_or_else(invalid)?;
            if input.get(position).is_none_or(|item| item.item != row.item) {
                return Err(invalid());
            }
            let updated = replacement_index
                .map(|i| replacement.get(i).cloned().ok_or_else(invalid))
                .transpose()?;
            replacements.insert(id, updated);
            edits.push(SpineAudioEdit {
                source_index,
                replacement_index,
            });
        }
        Ok(Some(PreparedAudioCheckpoint {
            edits,
            replacements,
        }))
    }

    pub(crate) fn install_audio_edits(&mut self, prepared: PreparedAudioCheckpoint) {
        self.audio_edits.extend(prepared.replacements);
    }

    pub(crate) fn prepare_compact(
        &self,
        replacement_items: &[ResponseItemEnvelope],
    ) -> Result<PreparedCanonicalCompact, CoordinatorError> {
        self.require_healthy()?;
        let epoch = self.runtime.epoch();
        let next_epoch = epoch.checked_next().ok_or_else(|| {
            CoordinatorError::Identity("Spine context epoch is exhausted".to_string())
        })?;
        let boundary = RawBoundary(self.next_boundary);
        let replacement_boundaries = (0..replacement_items.len())
            .scan(boundary.0, |next, _| {
                *next = next.saturating_add(1);
                Some(RawBoundary(*next))
            })
            .collect::<Vec<_>>();
        let barrier = SpineCompactBarrierV1::new(
            self.runtime.thread().clone(),
            epoch,
            next_epoch,
            boundary,
            replacement_boundaries.clone(),
        )
        .map_err(|error| CoordinatorError::Archive(error.to_string()))?;
        let runtime = self.runtime.prepare_compact(barrier.clone())?;
        let next_boundary = replacement_boundaries.last().map_or_else(
            || boundary.0.saturating_add(1),
            |boundary| boundary.0.saturating_add(1),
        );
        let source_items = runtime
            .source_snapshot()
            .cells()
            .iter()
            .map(|cell| cell.id.clone())
            .zip(replacement_items.iter().cloned())
            .collect();
        Ok(PreparedCanonicalCompact {
            runtime,
            next_boundary,
            source_items,
            barrier,
            replacement: replacement_items
                .iter()
                .cloned()
                .map(RolloutItem::ResponseItem)
                .collect(),
        })
    }

    pub(crate) fn install_compact(&mut self, prepared: PreparedCanonicalCompact) {
        if let Some(seed) = &mut self.replay_seed {
            seed.push(ReplaySeedItem::Compact {
                barrier: prepared.barrier,
                replacement: prepared.replacement,
            });
        }
        self.runtime = prepared.runtime;
        self.next_boundary = prepared.next_boundary;
        self.source_items = prepared.source_items;
        self.audio_edits.clear();
        // User-message projections belong to the session and survive compaction.
    }
}
