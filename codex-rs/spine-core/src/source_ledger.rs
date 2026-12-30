use crate::BoundaryId;
use crate::ContextEpoch;
use crate::ContextItem;
use crate::Message;
use crate::NativeItemRef;
use crate::RawBoundary;
use crate::SourceCellId;
use crate::SpineChar;
use crate::ThreadNamespace;
use crate::context_plan::ContextPlanSource;
use serde::Serialize;
use thiserror::Error;

/// A host can persist a row without admitting it to the model context.
/// Both kinds occupy the same stable source coordinates across live and replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceInput {
    Context(SpineChar),
    RawOnly(RawBoundary),
}

impl From<SpineChar> for SourceInput {
    fn from(character: SpineChar) -> Self {
        Self::Context(character)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLedger {
    thread: ThreadNamespace,
    epoch: ContextEpoch,
    cells: Vec<SourceCell>,
    last_raw_boundary: Option<RawBoundary>,
    next_ordinal: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSnapshot {
    thread: ThreadNamespace,
    epoch: ContextEpoch,
    cells: Vec<SourceCell>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceCell {
    pub id: SourceCellId,
    pub boundary: BoundaryId,
    pub payload: SourceCellPayload,
    /// A raw-only position has no model item and cannot resolve in a context plan.
    pub item: Option<ContextItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceCellPayload {
    Message(Message),
    Opaque,
    Synthetic(ContextItem),
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SourceLedgerError {
    #[error("source boundary {} precedes {}", next.0, previous.0)]
    NonMonotonicBoundary {
        previous: RawBoundary,
        next: RawBoundary,
    },
    #[error(
        "source epoch {} cannot advance to {}",
        current.value(),
        next.value()
    )]
    EpochNotNext {
        current: ContextEpoch,
        next: ContextEpoch,
    },
    #[error("source epoch is exhausted")]
    EpochExhausted,
    #[error("source continuation prefix {committed} exceeds {actual} cells")]
    InvalidContinuationPrefix { committed: usize, actual: usize },
}

impl SourceLedger {
    pub fn new(thread: ThreadNamespace, epoch: ContextEpoch) -> Result<Self, SourceLedgerError> {
        Ok(Self {
            thread,
            epoch,
            cells: Vec::new(),
            last_raw_boundary: None,
            next_ordinal: 0,
        })
    }

    pub fn thread(&self) -> &ThreadNamespace {
        &self.thread
    }

    pub const fn epoch(&self) -> ContextEpoch {
        self.epoch
    }

    pub fn snapshot(&self) -> SourceSnapshot {
        SourceSnapshot {
            thread: self.thread.clone(),
            epoch: self.epoch,
            cells: self.cells.clone(),
        }
    }

    pub fn append<I>(&mut self, inputs: I) -> Result<Vec<SourceCellId>, SourceLedgerError>
    where
        I: IntoIterator,
        I::Item: Into<SourceInput>,
    {
        let mut inserted = Vec::new();
        for input in inputs {
            inserted.push(self.append_one(input.into())?);
        }
        Ok(inserted)
    }

    pub fn advance_epoch(
        &mut self,
        next: ContextEpoch,
    ) -> Result<SourceSnapshot, SourceLedgerError> {
        let expected = self
            .epoch
            .checked_next()
            .ok_or(SourceLedgerError::EpochExhausted)?;
        if next != expected {
            return Err(SourceLedgerError::EpochNotNext {
                current: self.epoch,
                next,
            });
        }
        let archived = self.snapshot();
        *self = Self::new(self.thread.clone(), next)?;
        Ok(archived)
    }

    pub(crate) fn continue_in_namespace(
        &mut self,
        thread: ThreadNamespace,
        committed_prefix: usize,
    ) -> Result<(), SourceLedgerError> {
        if committed_prefix > self.cells.len() {
            return Err(SourceLedgerError::InvalidContinuationPrefix {
                committed: committed_prefix,
                actual: self.cells.len(),
            });
        }
        if thread == self.thread {
            return Ok(());
        }
        let mut candidate = self.clone();
        candidate.thread = thread.clone();
        candidate.next_ordinal = 0;
        for cell in &mut candidate.cells[committed_prefix..] {
            cell.id = SourceCellId::new(thread.clone(), candidate.epoch, candidate.next_ordinal);
            cell.boundary =
                BoundaryId::new(thread.clone(), candidate.epoch, cell.boundary.ordinal());
            candidate.next_ordinal = candidate.next_ordinal.saturating_add(1);
        }
        *self = candidate;
        Ok(())
    }

    pub(crate) fn current_boundary(&self) -> BoundaryId {
        BoundaryId::new(
            self.thread.clone(),
            self.epoch,
            self.last_raw_boundary.map_or(0, |boundary| boundary.0),
        )
    }

    pub(crate) fn append_one(
        &mut self,
        input: SourceInput,
    ) -> Result<SourceCellId, SourceLedgerError> {
        let (raw_boundary, payload, item) = match input {
            SourceInput::Context(character) => {
                let boundary = character.boundary();
                let (payload, item) = source_parts(character);
                (boundary, payload, Some(item))
            }
            SourceInput::RawOnly(boundary) => (boundary, SourceCellPayload::Opaque, None),
        };
        if let Some(previous) = self.last_raw_boundary
            && raw_boundary <= previous
        {
            return Err(SourceLedgerError::NonMonotonicBoundary {
                previous,
                next: raw_boundary,
            });
        }
        let id = SourceCellId::new(self.thread.clone(), self.epoch, self.next_ordinal);
        let boundary = BoundaryId::new(self.thread.clone(), self.epoch, raw_boundary.0);
        self.cells.push(SourceCell {
            id: id.clone(),
            boundary,
            payload,
            item,
        });
        self.last_raw_boundary = Some(raw_boundary);
        self.next_ordinal = self.next_ordinal.saturating_add(1);
        Ok(id)
    }
}

impl SourceSnapshot {
    pub fn cells(&self) -> &[SourceCell] {
        &self.cells
    }

    pub fn boundary(&self, source_id: &SourceCellId) -> Option<&BoundaryId> {
        self.cells
            .iter()
            .find(|cell| &cell.id == source_id)
            .map(|cell| &cell.boundary)
    }

    pub fn payload(&self, source_id: &SourceCellId) -> Option<&SourceCellPayload> {
        self.cells
            .iter()
            .find(|cell| &cell.id == source_id)
            .map(|cell| &cell.payload)
    }

    pub fn last_boundary(&self) -> Option<&BoundaryId> {
        self.cells.last().map(|cell| &cell.boundary)
    }

    pub fn source_at_raw_boundary(&self, boundary: RawBoundary) -> Option<&SourceCell> {
        self.cells
            .iter()
            .find(|cell| cell.boundary.ordinal() == boundary.0)
    }
}

impl SourceCell {
    pub(crate) fn in_context(&self) -> bool {
        self.item.is_some()
    }

    pub fn character(&self) -> SpineChar {
        let boundary = RawBoundary(self.boundary.ordinal());
        match &self.payload {
            SourceCellPayload::Message(message) => SpineChar::Message(message.clone()),
            SourceCellPayload::Opaque => SpineChar::Opaque { boundary },
            SourceCellPayload::Synthetic(item) => SpineChar::Synthetic {
                boundary,
                item: item.clone(),
            },
        }
    }
}

impl ContextPlanSource for SourceSnapshot {
    fn thread(&self) -> &ThreadNamespace {
        &self.thread
    }

    fn epoch(&self) -> ContextEpoch {
        self.epoch
    }

    fn resolve(&self, source_id: &SourceCellId) -> Option<&ContextItem> {
        self.cells
            .iter()
            .find(|cell| &cell.id == source_id)
            .and_then(|cell| cell.item.as_ref())
    }
}

fn source_parts(character: SpineChar) -> (SourceCellPayload, ContextItem) {
    match character {
        SpineChar::Message(message) => (
            SourceCellPayload::Message(message.clone()),
            ContextItem::Message {
                message,
                user_anchor: None,
            },
        ),
        SpineChar::Opaque { boundary } => (SourceCellPayload::Opaque, native_item(boundary)),
        SpineChar::Synthetic { item, .. } => (SourceCellPayload::Synthetic(item.clone()), item),
    }
}

fn native_item(boundary: RawBoundary) -> ContextItem {
    ContextItem::Native {
        source: NativeItemRef::Rollout { ordinal: boundary },
    }
}
