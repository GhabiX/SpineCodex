use crate::agent::api::AgentControl;
use crate::agent_communication::PENDING_MAILBOX_MESSAGES;
use crate::state::ActiveTurn;
use crate::state::MailboxDeliveryPhase;
use crate::state::TurnState;
use codex_diagnostics::GaugeGuard;
use codex_history::ResponseItemEnvelope;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use serde::Deserialize;
use serde::Serialize;
use codex_protocol::protocol::InterAgentCommunication;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// Host capture metadata belonging to one input, including steers within another turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputMetadata {
    /// Never restore a trusted live attachment from a persisted queue or caller metadata.
    #[serde(skip)]
    pub native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
    /// Private extension data carried with this queued input through completion.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extension_data: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_order: Option<u64>,
    /// Optional host-assigned UUID for this particular Responses user item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_item_uuid: Option<uuid::Uuid>,
    /// Core-assigned handoff identity carried through the input queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime_handoff_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_dictation: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "codex_history::UserInputOrigin::is_user"
    )]
    pub origin: codex_history::UserInputOrigin,
}

/// Input consumed by a regular turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TurnInput {
    UserInput {
        content: Vec<ResolvedUserInput>,
        client_id: Option<String>,
        #[serde(flatten)]
        metadata: UserInputMetadata,
    },
    FunctionCallOutput(#[serde(with = "turn_input_response_item")] ResponseItemEnvelope),
    // Preserve the existing serialized format while carrying injection API metadata
    // through the in-memory queue.
    ResponseItem(#[serde(with = "turn_input_response_item")] ResponseItemEnvelope),
    InterAgentCommunication(crate::PendingAgentMessage),
}

/// Client context attached to one submitted input.
#[derive(Debug, PartialEq)]
pub(crate) struct SubmittedAdditionalContext(pub(crate) BTreeMap<String, AdditionalContextEntry>);

/// An existing input and the optional client context submitted with it.
#[derive(Debug, PartialEq)]
pub(crate) struct InputQueueEntry {
    pub(crate) input: TurnInput,
    pub(crate) additional_context: Option<SubmittedAdditionalContext>,
}

impl InputQueueEntry {
    pub(crate) fn input_and_context(&self) -> (&TurnInput, Option<&SubmittedAdditionalContext>) {
        (&self.input, self.additional_context.as_ref())
    }
}

impl From<TurnInput> for InputQueueEntry {
    fn from(input: TurnInput) -> Self {
        Self {
            input,
            additional_context: None,
        }
    }
}

mod turn_input_response_item {
    use super::ResponseItem;
    use super::ResponseItemEnvelope;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;
    use serde::ser::Error as _;

    pub(super) fn serialize<S>(
        item: &ResponseItemEnvelope,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if item.metadata.is_some() {
            return Err(S::Error::custom(
                "annotated response items cannot cross the turn-input serialization boundary",
            ));
        }
        item.item.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<ResponseItemEnvelope, D::Error>
    where
        D: Deserializer<'de>,
    {
        ResponseItem::deserialize(deserializer).map(ResponseItemEnvelope::new)
    }
}

/// Steering takes precedence when several kinds of input are pending together.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum InputQueueActivity {
    Mailbox,
    Steer,
}

impl TurnInput {
    fn is_queue_only_mail(&self) -> bool {
        match self {
            Self::InterAgentCommunication(communication) => !communication.trigger_turn,
            Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => true,
            Self::UserInput { .. } | Self::FunctionCallOutput(_) | Self::ResponseItem(_) => false,
        }
    }

    fn wait_activity(&self) -> InputQueueActivity {
        match self {
            Self::InterAgentCommunication(_)
            | Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => InputQueueActivity::Mailbox,
            Self::UserInput { .. } | Self::FunctionCallOutput(_) | Self::ResponseItem(_) => {
                InputQueueActivity::Steer
            }
        }
    }
}

/// Turn-local pending input storage owned by the input queue flow.
#[derive(Default)]
pub(crate) struct TurnInputQueue {
    items: Vec<InputQueueEntry>,
    /// Activity from notifying writes. Passive response items do not wake a wait.
    notified_activity: Option<InputQueueActivity>,
}

/// Session-scoped pending input storage and active-turn mailbox delivery coordination.
pub(crate) struct InputQueue {
    activity_tx: watch::Sender<InputQueueActivity>,
    controller: Option<(ThreadId, Arc<dyn AgentControl>, watch::Receiver<bool>)>,
    mailbox_pending_mails: Mutex<VecDeque<PendingMailboxCommunication>>,
    pub(super) pending_work_wake: Notify,
    mailbox_submissions: Arc<MailboxSubmissionState>,
}

pub(crate) struct PendingMailboxCommunication {
    pub(crate) communication: crate::PendingAgentMessage,
    start_options: TurnStartOptions,
    injected_after: Vec<ResponseItemEnvelope>,
    _diagnostics_guard: GaugeGuard,
}

impl PendingMailboxCommunication {
    fn new(communication: crate::PendingAgentMessage, start_options: TurnStartOptions) -> Self {
        Self {
            communication,
            start_options,
            injected_after: Vec::new(),
            _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
        }
    }
}

struct MailboxSubmissionState {
    tracker: StdMutex<MailboxSubmissionTracker>,
    revision_tx: watch::Sender<u64>,
}

#[derive(Default)]
struct MailboxSubmissionTracker {
    submissions: HashMap<String, TrackedMailboxSubmission>,
    cancelled_author_subtrees: HashMap<AgentPath, usize>,
}

struct TrackedMailboxSubmission {
    author: AgentPath,
    cancelled: bool,
}

pub(crate) struct MailboxSubmissionRegistration {
    state: Arc<MailboxSubmissionState>,
    submission: Option<(String, AgentPath)>,
}

#[derive(Clone)]
pub(crate) struct MailboxSubmissionCancellation {
    inner: Arc<MailboxSubmissionCancellationInner>,
}

struct MailboxSubmissionCancellationInner {
    state: Arc<MailboxSubmissionState>,
    roots: Vec<AgentPath>,
    active: AtomicBool,
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        let (activity_tx, _) = watch::channel(InputQueueActivity::Mailbox);
        let (revision_tx, _) = watch::channel(0);
        Self {
            activity_tx,
            controller: None,
            mailbox_pending_mails: Mutex::new(VecDeque::new()),
            pending_work_wake: Notify::new(),
            mailbox_submissions: Arc::new(MailboxSubmissionState {
                tracker: StdMutex::new(MailboxSubmissionTracker::default()),
                revision_tx,
            }),
        }
    }

    pub(crate) fn register_mailbox_submission(
        &self,
        submission_id: String,
        author: AgentPath,
    ) -> MailboxSubmissionRegistration {
        self.mailbox_submissions
            .insert(submission_id.clone(), author.clone());
        MailboxSubmissionRegistration {
            state: Arc::clone(&self.mailbox_submissions),
            submission: Some((submission_id, author)),
        }
    }

    pub(crate) fn complete_mailbox_submission(&self, submission_id: &str, author: &AgentPath) {
        self.mailbox_submissions.remove(submission_id, author);
    }

    pub(crate) fn mailbox_submission_cancellation(
        &self,
        roots: &[AgentPath],
    ) -> MailboxSubmissionCancellation {
        MailboxSubmissionCancellation {
            inner: Arc::new(MailboxSubmissionCancellationInner {
                state: Arc::clone(&self.mailbox_submissions),
                roots: deduplicated_paths(roots),
                active: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn take_cancelled_mailbox_submission(
        &self,
        submission_id: &str,
        author: &AgentPath,
    ) -> bool {
        self.mailbox_submissions
            .take_cancelled(submission_id, author)
    }

    pub(crate) async fn wait_for_mailbox_submissions(
        &self,
        predicate: impl Fn(&AgentPath) -> bool,
    ) {
        let mut revision_rx = self.mailbox_submissions.revision_tx.subscribe();
        loop {
            if !self.mailbox_submissions.has_matching(&predicate) {
                return;
            }
            if revision_rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn with_controller(thread_id: ThreadId, control: Arc<dyn AgentControl>) -> Self {
        let updates = control.watch_mailbox(thread_id);
        Self {
            controller: Some((thread_id, control, updates)),
            ..Self::new()
        }
    }

    pub(crate) fn mailbox_updates(&self) -> Option<watch::Receiver<bool>> {
        self.controller
            .as_ref()
            .map(|(_, _, updates)| updates.clone())
    }

    pub(crate) fn notify_mailbox(&self) {
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    fn read_mailbox(&self, pending: &mut VecDeque<PendingMailboxCommunication>) {
        if let Some((thread_id, control, _)) = &self.controller {
            pending.extend(
                control
                    .take_mailbox(*thread_id)
                    .into_iter()
                    .map(|communication| {
                        PendingMailboxCommunication::new(communication, TurnStartOptions::default())
                    }),
            );
        }
    }

    pub(crate) async fn subscribe_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let activity_rx = self.activity_tx.subscribe();
        let turn_activity = if let Some(turn_state) = turn_state {
            turn_state.lock().await.pending_input.pending_activity()
        } else {
            None
        };
        let pending_activity = if let Some(activity) = turn_activity {
            Some(activity)
        } else if self.has_pending_mailbox_items().await {
            Some(InputQueueActivity::Mailbox)
        } else {
            None
        };
        (activity_rx, pending_activity)
    }

    pub(crate) async fn enqueue_mailbox_communication(
        &self,
        communication: crate::PendingAgentMessage,
        start_options: TurnStartOptions,
    ) {
        let mut pending = self.mailbox_pending_mails.lock().await;
        // Mail retained while unloaded precedes new submissions to the loaded session.
        self.read_mailbox(&mut pending);
        pending.push_back(PendingMailboxCommunication::new(
            communication,
            start_options,
        ));
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    /// Turn-local input drains before the mailbox. Keep queue-only mail behind a
    /// pending task, even if that task has to wait for the next turn.
    pub(super) async fn try_enqueue_after_followup(
        &self,
        items: &mut Vec<ResponseItemEnvelope>,
    ) -> bool {
        let mut pending = self.mailbox_pending_mails.lock().await;
        if pending.iter().any(|mail| mail.communication.trigger_turn)
            && items.iter().all(|item| item.metadata.is_none())
            && super::inject::plaintext_agent_messages(items.iter().map(|item| &item.item))
                .is_some()
            && let Some(tail) = pending.back_mut()
        {
            // Keep these as injected items so interruption and shutdown can save them.
            tail.injected_after.append(items);
            self.notify_mailbox();
            return true;
        }
        false
    }

    pub(super) async fn take_injected_mail(&self) -> Vec<ResponseItemEnvelope> {
        self.mailbox_pending_mails
            .lock()
            .await
            .iter_mut()
            .flat_map(|mail| std::mem::take(&mut mail.injected_after))
            .collect()
    }

    pub(crate) async fn has_pending_mailbox_items(&self) -> bool {
        !self.mailbox_pending_mails.lock().await.is_empty()
            || self
                .controller
                .as_ref()
                .is_some_and(|(_, _, updates)| *updates.borrow())
    }

    /// Native and injected mail qualify only while the matching turn still accepts mail.
    pub(crate) async fn should_preempt_sampling_for_mail(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> bool {
        let native_mail_pending = self.has_pending_mailbox_items().await;
        let Some(turn_state) = self.turn_state_for_sub_id(active_turn, sub_id).await else {
            return false;
        };
        let turn_state = turn_state.lock().await;
        turn_state.accepts_mailbox_delivery_for_current_turn()
            && (native_mail_pending
                || turn_state.pending_input.items.iter().any(|entry| {
                    matches!(
                        &entry.input,
                        TurnInput::ResponseItem(ResponseItemEnvelope {
                            item: ResponseItem::AgentMessage { .. },
                            ..
                        })
                    )
                }))
    }

    pub(crate) async fn has_trigger_turn_mailbox_items(&self) -> bool {
        self.has_mailbox_items_matching(|mail| mail.trigger_turn)
            .await
    }

    pub(crate) async fn has_mailbox_items_matching(
        &self,
        predicate: impl Fn(&crate::PendingAgentMessage) -> bool,
    ) -> bool {
        self.mailbox_pending_mails
            .lock()
            .await
            .iter()
            .any(|mail| predicate(&mail.communication))
    }

    pub(crate) async fn drain_mailbox(&self) -> Vec<PendingMailboxCommunication> {
        let mut pending = self.mailbox_pending_mails.lock().await;
        self.read_mailbox(&mut pending);
        pending.drain(..).collect()
    }

    pub(crate) async fn pending_wake_options(&self) -> Option<TurnStartOptions> {
        let mut mails = self.mailbox_pending_mails.lock().await;
        self.read_mailbox(&mut mails);
        let mut options = Self::trigger_turn_options(&mails)?;
        if let Some(mail) = mails.iter().find(|mail| mail.communication.trigger_turn) {
            options.initiating_agent_path = Some(mail.communication.author.clone());
        }
        Some(options)
    }

    fn trigger_turn_options(
        pending_mails: &VecDeque<PendingMailboxCommunication>,
    ) -> Option<TurnStartOptions> {
        // A later follow-up supersedes the earlier choice, including an omitted choice.
        let mut start_options = pending_mails
            .iter()
            .rev()
            .find(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.clone())?;
        start_options.parent_turn_id = pending_mails
            .iter()
            .filter(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.parent_turn_id.as_deref())
            .reduce(|expected, candidate| expected.filter(|id| candidate == Some(*id)))
            .and_then(|id| id.filter(|id| !id.trim().is_empty()).map(str::to_string));
        start_options.root_turn_id = pending_mails
            .iter()
            .find(|mail| mail.communication.trigger_turn)
            .and_then(|mail| {
                mail.start_options
                    .parent_turn_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .and(mail.start_options.root_turn_id.as_deref())
                    .filter(|id| !id.trim().is_empty())
            })
            .map(str::to_string);
        Some(start_options)
    }

    pub(crate) async fn drain_mailbox_input_items(&self) -> (Vec<TurnInput>, TurnStartOptions) {
        let mut pending_mails = self.mailbox_pending_mails.lock().await;
        self.read_mailbox(&mut pending_mails);
        let start_options = Self::trigger_turn_options(&pending_mails).unwrap_or_default();
        let items = pending_mails
            .drain(..)
            .flat_map(|mail| {
                std::iter::once(TurnInput::InterAgentCommunication(mail.communication))
                    .chain(mail.injected_after.into_iter().map(TurnInput::ResponseItem))
            })
            .collect();
        (items, start_options)
    }

    pub(crate) async fn extract_mailbox_communications(
        &self,
        mut predicate: impl FnMut(&InterAgentCommunication) -> bool,
    ) -> Vec<InterAgentCommunication> {
        let mut pending = self.mailbox_pending_mails.lock().await;
        let mut retained = VecDeque::with_capacity(pending.len());
        let mut extracted = Vec::new();
        while let Some(mail) = pending.pop_front() {
            if predicate(&mail.communication) {
                // Intercepted mail is corrected, not committed as parent input. Release
                // its delivery state without reporting consumption; retain other mail intact.
                extracted.push((*mail.communication).clone());
            } else {
                retained.push_back(mail);
            }
        }
        *pending = retained;
        extracted
    }

    pub(crate) async fn turn_state_for_sub_id(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> Option<Arc<Mutex<TurnState>>> {
        let active = active_turn.lock().await;
        active.as_ref().and_then(|active_turn| {
            active_turn
                .task
                .as_ref()
                .is_some_and(|task| task.turn_context.sub_id == sub_id)
                .then(|| Arc::clone(&active_turn.turn_state))
        })
    }

    pub(crate) async fn has_pending_user_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> bool {
        let Some(state) = self.turn_state_for_sub_id(active_turn, sub_id).await else {
            return false;
        };
        state.lock().await.pending_input.has_user_input()
    }

    /// Signal once a user message is queued for this sampling request.
    pub(crate) async fn watch_user_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
        interrupt: CancellationToken,
    ) -> Option<AbortOnDropHandle<()>> {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await?;
        // Subscribe before inspecting the queue so an arrival cannot be missed.
        let mut activity = self.activity_tx.subscribe();
        Some(AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                if turn_state.lock().await.pending_input.has_user_input() {
                    interrupt.cancel();
                    return;
                }
                if activity.changed().await.is_err() {
                    return;
                }
            }
        })))
    }

    /// Clear any pending waiters and input buffered for the current turn.
    pub(crate) async fn clear_pending(&self, active_turn: &ActiveTurn) {
        // Pending mail can own extension attachments whose destructors need the lock released.
        let pending_input = {
            let mut turn_state = active_turn.turn_state.lock().await;
            active_turn.prompts.clear();
            turn_state.clear_pending_waiters();
            std::mem::take(&mut turn_state.pending_input)
        };
        // A terminal result still in the queue has no writer yet. Keep it available
        // to the next turn or to the source writer during a graceful drain.
        let results: Vec<_> = pending_input
            .items
            .into_iter()
            .filter_map(|entry| match entry.input {
                TurnInput::InterAgentCommunication(message) => message.into_unread_result(),
                _ => None,
            })
            .collect();
        if !results.is_empty() {
            let mut pending = self.mailbox_pending_mails.lock().await;
            for communication in results.into_iter().rev() {
                pending.push_front(PendingMailboxCommunication::new(
                    communication,
                    TurnStartOptions::default(),
                ));
            }
        }
    }

    pub(crate) async fn defer_mailbox_delivery_to_next_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        let mut turn_state = turn_state.lock().await;
        // Explicit same-turn work still needs a follow-up. Queue-only agent mail does not: keep
        // it pending so task completion records it for the next turn without sampling again.
        if turn_state
            .pending_input
            .items
            .iter()
            .any(|entry| !entry.input.is_queue_only_mail())
        {
            return;
        }
        turn_state.set_mailbox_delivery_phase(MailboxDeliveryPhase::NextTurn);
    }

    pub(crate) async fn accept_mailbox_delivery_for_current_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        self.accept_mailbox_delivery_for_turn_state(turn_state.as_ref())
            .await;
    }

    pub(super) async fn accept_mailbox_delivery_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
    ) {
        turn_state
            .lock()
            .await
            .accept_mailbox_delivery_for_current_turn();
    }

    pub(super) async fn extend_pending_input_and_notify_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: Vec<impl Into<InputQueueEntry>>,
    ) {
        let input: Vec<InputQueueEntry> = input.into_iter().map(Into::into).collect();
        let activity = input.iter().map(|entry| entry.input.wait_activity()).max();
        let queue_only_mail =
            !input.is_empty() && input.iter().all(|entry| entry.input.is_queue_only_mail());
        {
            let mut turn_state = turn_state.lock().await;
            turn_state.pending_input.notified_activity =
                turn_state.pending_input.notified_activity.max(activity);
            turn_state.pending_input.items.extend(input);
            if !queue_only_mail {
                turn_state.accept_mailbox_delivery_for_current_turn();
            }
        }
        self.activity_tx
            .send_replace(activity.unwrap_or(InputQueueActivity::Steer));
    }

    pub(crate) async fn extend_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: Vec<impl Into<InputQueueEntry>>,
    ) {
        let input = input.into_iter().map(Into::into);
        turn_state.lock().await.pending_input.items.extend(input);
    }

    pub(crate) async fn take_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
    ) -> Vec<InputQueueEntry> {
        std::mem::take(&mut turn_state.lock().await.pending_input).items
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn get_pending_input(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
    ) -> (Vec<InputQueueEntry>, TurnStartOptions) {
        let (pending_input, accepts_mailbox_delivery) = {
            let mut active = active_turn.lock().await;
            match active.as_mut() {
                Some(active_turn) => {
                    let mut turn_state = active_turn.turn_state.lock().await;
                    let accepts_mailbox_delivery =
                        turn_state.accepts_mailbox_delivery_for_current_turn();
                    let pending_input = if accepts_mailbox_delivery {
                        std::mem::take(&mut turn_state.pending_input).items
                    } else {
                        Vec::new()
                    };
                    (pending_input, accepts_mailbox_delivery)
                }
                None => (Vec::new(), true),
            }
        };
        if !accepts_mailbox_delivery {
            return (pending_input, TurnStartOptions::default());
        }
        let (mailbox_items, start_options) = self.drain_mailbox_input_items().await;
        let mut pending_input = pending_input;
        pending_input.extend(mailbox_items.into_iter().map(InputQueueEntry::from));
        (pending_input, start_options)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state reads must remain atomic"
    )]
    pub(crate) async fn has_pending_input(&self, active_turn: &Mutex<Option<ActiveTurn>>) -> bool {
        let (has_turn_pending_input, accepts_mailbox_delivery) = {
            let active = active_turn.lock().await;
            match active.as_ref() {
                Some(active_turn) => {
                    let turn_state = active_turn.turn_state.lock().await;
                    (
                        !turn_state.pending_input.is_empty(),
                        turn_state.accepts_mailbox_delivery_for_current_turn(),
                    )
                }
                None => (false, true),
            }
        };
        if !accepts_mailbox_delivery {
            return false;
        }
        if has_turn_pending_input {
            return true;
        }
        self.has_pending_mailbox_items().await
    }
}

impl TurnInputQueue {
    pub(crate) fn has_user_input(&self) -> bool {
        self.items
            .iter()
            .any(|entry| matches!(entry.input, TurnInput::UserInput { .. }))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn pending_activity(&self) -> Option<InputQueueActivity> {
        if self.notified_activity == Some(InputQueueActivity::Steer) {
            return self.notified_activity;
        }
        self.items
            .iter()
            .filter(|entry| !matches!(entry.input, TurnInput::ResponseItem(_)))
            .map(|entry| entry.input.wait_activity())
            .chain(self.notified_activity)
            .max()
    }
}

impl MailboxSubmissionState {
    fn insert(&self, submission_id: String, author: AgentPath) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancelled = tracker
            .cancelled_author_subtrees
            .keys()
            .any(|root| path_is_in_subtree(&author, root));
        tracker.submissions.insert(
            submission_id,
            TrackedMailboxSubmission { author, cancelled },
        );
        drop(tracker);
        self.bump_revision();
    }

    fn remove(&self, submission_id: &str, author: &AgentPath) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tracker
            .submissions
            .get(submission_id)
            .map(|submission| &submission.author)
            != Some(author)
        {
            return;
        }
        tracker.submissions.remove(submission_id);
        drop(tracker);
        self.bump_revision();
    }

    fn has_matching(&self, predicate: &impl Fn(&AgentPath) -> bool) -> bool {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .submissions
            .values()
            .any(|submission| !submission.cancelled && predicate(&submission.author))
    }

    fn cancel_author_subtrees(&self, roots: &[AgentPath]) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for root in roots {
            *tracker
                .cancelled_author_subtrees
                .entry(root.clone())
                .or_default() += 1;
        }
        let cancelled_author_subtrees = tracker
            .cancelled_author_subtrees
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut changed = !roots.is_empty();
        for submission in tracker.submissions.values_mut() {
            if !submission.cancelled
                && cancelled_author_subtrees
                    .iter()
                    .any(|root| path_is_in_subtree(&submission.author, root))
            {
                submission.cancelled = true;
                changed = true;
            }
        }
        drop(tracker);
        if changed {
            self.bump_revision();
        }
    }

    fn release_author_subtrees(&self, roots: &[AgentPath]) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for root in roots {
            match tracker.cancelled_author_subtrees.get_mut(root) {
                Some(count) if *count > 1 => *count -= 1,
                Some(_) => {
                    tracker.cancelled_author_subtrees.remove(root);
                }
                None => {}
            }
        }
    }

    fn take_cancelled(&self, submission_id: &str, author: &AgentPath) -> bool {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancelled = tracker
            .submissions
            .get(submission_id)
            .is_some_and(|submission| submission.author == *author && submission.cancelled);
        if cancelled {
            tracker.submissions.remove(submission_id);
        }
        drop(tracker);
        if cancelled {
            self.bump_revision();
        }
        cancelled
    }

    fn bump_revision(&self) {
        let next = (*self.revision_tx.borrow()).wrapping_add(1);
        self.revision_tx.send_replace(next);
    }
}

fn path_is_in_subtree(candidate: &AgentPath, root: &AgentPath) -> bool {
    candidate == root
        || candidate
            .as_str()
            .strip_prefix(root.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn deduplicated_paths(paths: &[AgentPath]) -> Vec<AgentPath> {
    let mut deduplicated = Vec::new();
    for path in paths {
        if !deduplicated.contains(path) {
            deduplicated.push(path.clone());
        }
    }
    deduplicated
}

impl MailboxSubmissionRegistration {
    pub(crate) fn accepted(mut self) {
        self.submission = None;
    }
}

impl MailboxSubmissionCancellation {
    pub(crate) fn activate(&self) {
        if !self.inner.active.swap(true, Ordering::AcqRel) {
            self.inner.state.cancel_author_subtrees(&self.inner.roots);
        }
    }
}

impl Drop for MailboxSubmissionCancellationInner {
    fn drop(&mut self) {
        if *self.active.get_mut() {
            self.state.release_author_subtrees(&self.roots);
        }
    }
}

impl Drop for MailboxSubmissionRegistration {
    fn drop(&mut self) {
        if let Some((submission_id, author)) = self.submission.take() {
            self.state.remove(&submission_id, &author);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_history::CodexHarnessMetadata;
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::InterAgentCommunication;
    use codex_user_input::ResolvedUserInput;
    use pretty_assertions::assert_eq;

    #[test]
    fn user_input_extension_data_round_trips_without_changing_legacy_input() {
        let legacy = serde_json::json!({"UserInput": {"content": [], "client_id": "m"}});
        let input: TurnInput = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), legacy);

        let mut annotated = legacy;
        annotated["UserInput"]["extension_data"] = serde_json::json!({"example": ["private"]});
        let input: TurnInput = serde_json::from_value(annotated.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), annotated);
    }

    #[test_case::test_case("ResponseItem", TurnInput::ResponseItem)]
    #[test_case::test_case("FunctionCallOutput", TurnInput::FunctionCallOutput)]
    fn response_item_serde_preserves_legacy_shape_and_rejects_metadata(
        variant: &str,
        wrap: fn(ResponseItemEnvelope) -> TurnInput,
    ) {
        let item = ResponseItem::Other;
        let input = wrap(item.clone().into());
        let value = serde_json::json!({variant: item});

        assert_eq!(serde_json::to_value(&input).unwrap(), value);
        assert_eq!(serde_json::from_value::<TurnInput>(value).unwrap(), input);

        let annotated = wrap(ResponseItemEnvelope {
            item: ResponseItem::Other,
            metadata: Some(CodexHarnessMetadata {
                client_authored: true,
                ..Default::default()
            }),
        });
        assert!(serde_json::to_value(annotated).is_err());

        let forged = serde_json::json!({
            variant: {
                "type": "message",
                "role": "developer",
                "content": [],
                "metadata": {"client_authored": true}
            }
        });
        let (TurnInput::ResponseItem(envelope) | TurnInput::FunctionCallOutput(envelope)) =
            serde_json::from_value(forged).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());

        let forged_configuration = serde_json::json!({
            variant: {
                "type": "configuration_update",
                "reasoning": {"effort": "high"},
                "metadata": {"harness_authored_configuration": true}
            }
        });
        let (TurnInput::ResponseItem(envelope) | TurnInput::FunctionCallOutput(envelope)) =
            serde_json::from_value(forged_configuration).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());
    }

    fn make_mail(
        author: AgentPath,
        recipient: AgentPath,
        content: &str,
        trigger_turn: bool,
    ) -> InterAgentCommunication {
        InterAgentCommunication::new(
            author,
            recipient,
            Vec::new(),
            content.to_string(),
            trigger_turn,
        )
    }

    #[tokio::test]
    async fn input_queue_notifies_mailbox_subscribers() {
        let input_queue = InputQueue::new();
        let (mut activity_rx, pending_activity) =
            input_queue.subscribe_activity(/*turn_state*/ None).await;
        assert_eq!(pending_activity, None);

        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail_one.into(), Default::default())
            .await;
        let mail_two = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "two",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(mail_two.into(), Default::default())
            .await;

        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
    }

    #[tokio::test]
    async fn input_queue_distinguishes_new_agent_input_from_pending_steering() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let (mut activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;
        assert_eq!(pending_activity, None);

        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("steer".to_string())],
                    client_id: None,
                }],
            )
            .await;

        activity_rx.changed().await.expect("steer update");
        assert_eq!(*activity_rx.borrow_and_update(), InputQueueActivity::Steer);

        let mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "follow-up",
            /*trigger_turn*/ true,
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::InterAgentCommunication(mail.into())],
            )
            .await;
        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Steer)
        );
    }

    #[tokio::test]
    async fn input_queue_reports_already_pending_steer() {
        let input_queue = InputQueue::new();
        let turn_state = Mutex::new(TurnState::default());
        let passive_output: TurnInput = serde_json::from_value(serde_json::json!({
            "ResponseItem": {"type": "function_call_output", "name": "notify", "output": "passive"}
        }))
        .unwrap();
        input_queue
            .extend_pending_input_for_turn_state(&turn_state, vec![passive_output.clone()])
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            None
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![passive_output.clone()],
            )
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Steer)
        );
        // Consuming the injection must not make later passive context wake a wait.
        input_queue
            .take_pending_input_for_turn_state(&turn_state)
            .await;
        input_queue
            .extend_pending_input_for_turn_state(&turn_state, vec![passive_output])
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            None
        );
        let communication = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "already pending mail",
            /*trigger_turn*/ false,
        );
        input_queue
            .extend_pending_input_for_turn_state(
                &turn_state,
                vec![TurnInput::InterAgentCommunication(communication.into())],
            )
            .await;
        assert_eq!(
            input_queue.subscribe_activity(Some(&turn_state)).await.1,
            Some(InputQueueActivity::Mailbox)
        );
        input_queue
            .extend_pending_input_and_notify_for_turn_state(
                &turn_state,
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("already pending".to_string())],
                    client_id: None,
                }],
            )
            .await;

        let (_activity_rx, pending_activity) =
            input_queue.subscribe_activity(Some(&turn_state)).await;

        assert_eq!(pending_activity, Some(InputQueueActivity::Steer));
    }

    #[tokio::test]
    async fn input_queue_drains_mailbox_in_delivery_order() {
        let input_queue = InputQueue::new();
        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        let mail_two = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "two",
            /*trigger_turn*/ true,
        );

        input_queue
            .enqueue_mailbox_communication(mail_one.clone().into(), Default::default())
            .await;
        input_queue
            .enqueue_mailbox_communication(mail_two.clone().into(), Default::default())
            .await;

        assert_eq!(
            input_queue.drain_mailbox_input_items().await.0,
            vec![
                TurnInput::InterAgentCommunication(mail_one.into()),
                TurnInput::InterAgentCommunication(mail_two.into())
            ]
        );
        assert!(!input_queue.has_pending_mailbox_items().await);
    }

    #[tokio::test]
    async fn input_queue_uses_unambiguous_trigger_parent_and_first_root() {
        let (parent, peer, root, root2) = (Some("a"), Some("b"), Some("r"), Some("s"));
        for (pending_mails, expected_parent_turn_id, expected_root_turn_id) in [
            (Vec::new(), None, None),
            (vec![(false, Some("q"), root)], None, None),
            (vec![(true, Some(""), root)], None, None),
            (vec![(true, Some("   "), root)], None, None),
            (vec![(true, None, root)], None, None),
            (vec![(true, parent, None)], parent, None),
            (vec![(true, parent, Some(""))], parent, None),
            (vec![(true, parent, root), (true, peer, root)], None, root),
            (vec![(true, parent, root), (true, peer, root2)], None, root),
            (vec![(true, parent, root), (true, None, root)], None, root),
            (
                vec![(true, parent, root), (true, parent, root)],
                parent,
                root,
            ),
            (
                vec![(false, Some("q"), root2), (true, parent, root)],
                parent,
                root,
            ),
        ] {
            let input_queue = InputQueue::new();
            for (trigger_turn, parent_turn_id, root_turn_id) in pending_mails {
                input_queue
                    .enqueue_mailbox_communication(
                        make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn)
                            .into(),
                        TurnStartOptions {
                            parent_turn_id: parent_turn_id.map(str::to_string),
                            root_turn_id: root_turn_id.map(str::to_string),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            let (_, start_options) = input_queue.drain_mailbox_input_items().await;
            assert_eq!(
                start_options.parent_turn_id.as_deref(),
                expected_parent_turn_id
            );
            assert_eq!(start_options.root_turn_id.as_deref(), expected_root_turn_id);
        }
    }

    #[tokio::test]
    async fn input_queue_uses_latest_followup_choice_and_ignores_queue_only_mail() {
        use codex_protocol::turn_input::CyberAccessProgram;

        for latest in [Some(CyberAccessProgram::Standard), None] {
            let input_queue = InputQueue::new();
            for (trigger_turn, program) in [
                (true, Some(CyberAccessProgram::DaybreakBlue)),
                (true, latest),
                (false, Some(CyberAccessProgram::DaybreakRed)),
            ] {
                input_queue
                    .enqueue_mailbox_communication(
                        make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn)
                            .into(),
                        TurnStartOptions {
                            cyber_access_program: program,
                            ..Default::default()
                        },
                    )
                    .await;
            }
            let (_, start_options) = input_queue.drain_mailbox_input_items().await;
            assert_eq!(start_options.cyber_access_program, latest);
        }
    }

    #[tokio::test]
    async fn input_queue_tracks_pending_trigger_turn_mail() {
        let input_queue = InputQueue::new();

        let queued_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "queued",
            /*trigger_turn*/ false,
        );
        input_queue
            .enqueue_mailbox_communication(queued_mail.into(), Default::default())
            .await;
        assert!(!input_queue.has_trigger_turn_mailbox_items().await);

        let trigger_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "wake",
            /*trigger_turn*/ true,
        );
        input_queue
            .enqueue_mailbox_communication(trigger_mail.into(), Default::default())
            .await;
        assert!(input_queue.has_trigger_turn_mailbox_items().await);
    }

    #[tokio::test]
    async fn mailbox_predicate_extraction_preserves_unrelated_order() {
        use crate::agent_communication::AgentCommunicationContext;
        use crate::agent_communication::AgentCommunicationKind;

        #[derive(Default)]
        struct Observer(StdMutex<Vec<ThreadId>>);

        impl codex_extension_api::MessageLifecycleContributor for Observer {
            fn on_consumed(
                &self,
                input: &codex_extension_api::MessageLifecycleInput,
                _recipient: ThreadId,
            ) {
                self.0.lock().unwrap().push(input.sender);
            }
        }

        let observer = Arc::new(Observer::default());
        let observers: Vec<Arc<dyn codex_extension_api::MessageLifecycleContributor>> =
            vec![observer.clone()];
        let recipient = ThreadId::new();
        let mut retained_ids = Vec::new();
        let input_queue = InputQueue::new();
        let transaction_child = AgentPath::try_from("/root/spawn_a").expect("agent path");
        let unrelated_child = AgentPath::try_from("/root/ordinary").expect("agent path");
        for (author, content) in [
            (unrelated_child.clone(), "before"),
            (transaction_child.clone(), "extract one"),
            (unrelated_child.clone(), "after"),
            (transaction_child.clone(), "extract two"),
        ] {
            let sender = ThreadId::new();
            if author == unrelated_child {
                retained_ids.push(sender);
            }
            let delivery = crate::agent_communication::MessageDelivery::publish(
                &AgentCommunicationContext::new(AgentCommunicationKind::Message, sender),
                &observers,
                /*unconfirmed_results*/ None,
            );
            input_queue
                .enqueue_mailbox_communication(
                    crate::PendingAgentMessage::new(
                        make_mail(
                            author,
                            AgentPath::root(),
                            content,
                            /*trigger_turn*/ false,
                        ),
                        Some(delivery),
                    ),
                    TurnStartOptions::default(),
                )
                .await;
        }

        let extracted = input_queue
            .extract_mailbox_communications(|mail| mail.author == transaction_child)
            .await;
        assert_eq!(
            extracted
                .iter()
                .map(|mail| mail.content.as_str())
                .collect::<Vec<_>>(),
            vec!["extract one", "extract two"]
        );
        let retained = input_queue.drain_mailbox_input_items().await.0;
        assert_eq!(
            retained
                .iter()
                .map(|item| match item {
                    TurnInput::InterAgentCommunication(mail) => mail.content.as_str(),
                    _ => panic!("expected mailbox communication"),
                })
                .collect::<Vec<_>>(),
            vec!["before", "after"]
        );
        assert!(observer.0.lock().unwrap().is_empty());
        for item in retained {
            let TurnInput::InterAgentCommunication(mail) = item else {
                panic!("expected mailbox communication");
            };
            mail.delivery
                .expect("retained mail must preserve its delivery state")
                .consumed(recipient);
        }
        assert_eq!(*observer.0.lock().unwrap(), retained_ids);
    }

    #[tokio::test]
    async fn mailbox_submission_waits_for_matching_delivery_only() {
        let input_queue = InputQueue::new();
        let branch = AgentPath::try_from("/root/spawn_a/worker").expect("agent path");
        let unrelated = AgentPath::try_from("/root/ordinary").expect("agent path");
        let branch_submission = input_queue
            .register_mailbox_submission("branch-submission".to_string(), branch.clone());
        branch_submission.accepted();
        let unrelated_submission = input_queue
            .register_mailbox_submission("unrelated-submission".to_string(), unrelated.clone());
        unrelated_submission.accepted();

        let matching = input_queue.wait_for_mailbox_submissions(|author| author == &branch);
        tokio::pin!(matching);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut matching)
                .await
                .is_err()
        );

        input_queue
            .enqueue_mailbox_communication(
                make_mail(
                    branch.clone(),
                    AgentPath::root(),
                    "late branch message",
                    /*trigger_turn*/ false,
                )
                .into(),
                TurnStartOptions::default(),
            )
            .await;
        input_queue.complete_mailbox_submission("branch-submission", &branch);
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut matching)
            .await
            .expect("matching submission should quiesce");
        assert_eq!(
            input_queue
                .extract_mailbox_communications(|mail| mail.author == branch)
                .await
                .len(),
            1
        );
        assert!(!input_queue.has_pending_mailbox_items().await);

        input_queue.complete_mailbox_submission("unrelated-submission", &unrelated);
    }

    #[tokio::test]
    async fn cancelling_mailbox_subtree_tombstones_late_delivery() {
        let input_queue = InputQueue::new();
        let transaction_root = AgentPath::try_from("/root/spawn_a").expect("agent path");
        let descendant = AgentPath::try_from("/root/spawn_a/worker/deep").expect("agent path");
        let unrelated = AgentPath::try_from("/root/spawn_b").expect("agent path");

        let descendant_submission =
            input_queue.register_mailbox_submission("descendant".to_string(), descendant.clone());
        descendant_submission.accepted();
        let unrelated_submission =
            input_queue.register_mailbox_submission("unrelated".to_string(), unrelated.clone());
        unrelated_submission.accepted();

        let matching = input_queue.wait_for_mailbox_submissions(|author| author == &descendant);
        tokio::pin!(matching);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut matching)
                .await
                .is_err()
        );

        let cancellation =
            input_queue.mailbox_submission_cancellation(std::slice::from_ref(&transaction_root));
        cancellation.activate();
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut matching)
            .await
            .expect("cancelled subtree submission should no longer block quiescence");
        assert!(input_queue.take_cancelled_mailbox_submission("descendant", &descendant));
        assert!(!input_queue.take_cancelled_mailbox_submission("unrelated", &unrelated));

        let late_submission =
            input_queue.register_mailbox_submission("late".to_string(), descendant.clone());
        late_submission.accepted();
        assert!(input_queue.take_cancelled_mailbox_submission("late", &descendant));

        drop(cancellation);
        let reused_path_submission =
            input_queue.register_mailbox_submission("reused".to_string(), descendant.clone());
        reused_path_submission.accepted();
        assert!(!input_queue.take_cancelled_mailbox_submission("reused", &descendant));
        input_queue.complete_mailbox_submission("reused", &descendant);
        input_queue.complete_mailbox_submission("unrelated", &unrelated);
    }
}
