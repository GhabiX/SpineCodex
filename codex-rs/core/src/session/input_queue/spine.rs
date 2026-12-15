//! Track mailbox submissions until a Spine spawn transaction commits or cancels.
use super::*;
use codex_protocol::AgentPath;
use codex_protocol::protocol::InterAgentCommunication;
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub(super) struct MailboxSubmissionState {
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

impl Default for MailboxSubmissionState {
    fn default() -> Self {
        Self {
            tracker: StdMutex::default(),
            revision_tx: watch::channel(0).0,
        }
    }
}

impl InputQueue {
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
    use super::super::tests::make_mail;
    use super::*;
    use pretty_assertions::assert_eq;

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
