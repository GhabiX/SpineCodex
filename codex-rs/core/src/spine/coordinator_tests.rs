use super::coordinator::CodexSpineCoordinator;
use super::coordinator::CoordinatorError;
use super::coordinator::InstalledCanonicalCommit;
use super::coordinator::ReplayMode;
use super::coordinator::SpineSamplingAttempt;
use super::coordinator::decode_spine_rollout_item;
use super::coordinator::replay_mode;
use super::observer::CodexSpineObserverHandler;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use pretty_assertions::assert_eq;
use spine_core::host::ExecutionOrigin;
use spine_core::host::Feature;
use spine_core::host::SamplingArchiveRecord;
use spine_core::host::SamplingTerminal;
use spine_core::host::SpawnOutcome;
use spine_core::host::SpawnResult;
use spine_core::host::SpawnTask;
use spine_core::host::SpineChar;
use spine_core::host::SpineConfig;
use spine_core::host::SpineOperationFact;
use spine_core::host::ThreadNamespace;

fn message(role: &str, text: &str) -> ResponseItem {
    let content = if role == "assistant" {
        vec![ContentItem::OutputText {
            annotations: None,
            logprobs: None,
            text: text.to_string(),
        }]
    } else {
        vec![ContentItem::InputText {
            text: text.to_string(),
        }]
    };
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(ResponseItemId::from_server(format!("{role}-id"))),
        role: role.to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn coordinator() -> CodexSpineCoordinator {
    let config = SpineConfig::v1()
        .with_feature(Feature::Jit)
        .expect("JIT config");
    CodexSpineCoordinator::new_with_observer(
        "thread-shadow",
        config,
        CodexSpineObserverHandler::default(),
    )
    .expect("coordinator")
}

fn spawn_coordinator() -> CodexSpineCoordinator {
    let config = SpineConfig::v1()
        .with_feature(Feature::Jit)
        .and_then(|config| config.with_feature(Feature::Spawn))
        .expect("JIT and Spawn config");
    CodexSpineCoordinator::new_with_observer(
        "thread-spawn",
        config,
        CodexSpineObserverHandler::default(),
    )
    .expect("spawn coordinator")
}

fn spawn_operation() -> SpineOperationFact {
    SpineOperationFact::Spawn {
        tasks: vec![
            SpawnTask {
                summary: "first".to_string(),
                prompt: "first task".to_string(),
            },
            SpawnTask {
                summary: "second".to_string(),
                prompt: "second task".to_string(),
            },
        ],
        terminal_results: vec![
            SpawnResult {
                ordinal: 0,
                outcome: SpawnOutcome::Completed,
                memory_body: "first memory".to_string(),
                diagnostic: None,
                execution_ref: Some("00000000-0000-0000-0000-000000000001".to_string()),
            },
            SpawnResult {
                ordinal: 1,
                outcome: SpawnOutcome::Completed,
                memory_body: "second memory".to_string(),
                diagnostic: None,
                execution_ref: Some("00000000-0000-0000-0000-000000000002".to_string()),
            },
        ],
    }
}

fn install_spawn_sampling(
    coordinator: &mut CodexSpineCoordinator,
    call_id: &str,
) -> InstalledCanonicalCommit {
    coordinator
        .observe_response_items(
            &[message("user", "spawn request")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe spawn prompt source");
    let attempt = begin_sampling_for_test(coordinator).expect("begin spawn sampling");
    coordinator
        .register_execution(call_id)
        .expect("register spawn execution");
    coordinator
        .stage_execution(
            call_id,
            ExecutionOrigin::Direct {
                execution_ref: call_id.to_string(),
            },
            spawn_operation(),
        )
        .expect("stage spawn fact");
    coordinator
        .observe_response_items(
            &[message("assistant", "spawn completed")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe spawn sampling source");
    coordinator
        .finish_execution(call_id, true)
        .expect("finish spawn execution");
    install_sampling_for_test(coordinator, attempt).expect("install spawn sampling")
}

fn install_sampling_for_test(
    coordinator: &mut CodexSpineCoordinator,
    attempt: SpineSamplingAttempt,
) -> Result<InstalledCanonicalCommit, CoordinatorError> {
    let commit = coordinator.prepare_canonical_sampling(attempt)?;
    coordinator.install_canonical_sampling(commit)
}

fn begin_sampling_for_test(
    coordinator: &mut CodexSpineCoordinator,
) -> Result<SpineSamplingAttempt, CoordinatorError> {
    let attempt = coordinator.begin_sampling()?;
    coordinator.sampling_started_rollout_item(&attempt, &[])?;
    Ok(attempt)
}

fn open_source() -> [ResponseItem; 2] {
    [
        ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: Some(ResponseItemId::from_server("open-request".to_string())),
            name: "open".to_string(),
            namespace: Some("spine".to_string()),
            arguments: r#"{"summary":"scope"}"#.to_string(),
            call_id: "open-call".to_string(),
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCallOutput {
            name: None,
            namespace: None,
            id: Some(ResponseItemId::from_server("open-output".to_string())),
            call_id: Some("open-call".to_string()),
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::Text("Spine open accepted.".to_string()),
                success: Some(true),
            },
            internal_chat_message_metadata_passthrough: None,
        },
    ]
}

fn native_tool_source(
    call_id: &str,
    name: &str,
    arguments: &str,
    body: &str,
) -> [ResponseItemEnvelope; 2] {
    let namespace = matches!(name, "open" | "close").then(|| "spine".to_string());
    [
        ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: Some(ResponseItemId::from_server(format!("{call_id}-request"))),
            name: name.to_string(),
            namespace,
            arguments: arguments.to_string(),
            call_id: call_id.to_string(),
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
        ResponseItem::FunctionCallOutput {
            id: Some(ResponseItemId::from_server(format!("{call_id}-output"))),
            name: None,
            namespace: None,
            call_id: Some(call_id.to_string()),
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::Text(body.to_string()),
                success: Some(true),
            },
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ]
}

fn install_operation_source(
    coordinator: &mut CodexSpineCoordinator,
    call_id: &str,
    operation: SpineOperationFact,
    source: &[ResponseItemEnvelope],
) -> InstalledCanonicalCommit {
    let attempt = begin_sampling_for_test(coordinator).expect("begin operation");
    coordinator.register_execution(call_id).expect("register");
    coordinator
        .stage_execution(
            call_id,
            ExecutionOrigin::Direct {
                execution_ref: call_id.to_string(),
            },
            operation,
        )
        .expect("stage");
    coordinator.observe_response_items(source).expect("source");
    coordinator.finish_execution(call_id, true).expect("finish");
    install_sampling_for_test(coordinator, attempt).expect("install")
}

#[test]
fn nested_open_preserves_materialized_parent_prefix_and_cell_identities() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(&[message("user", "root request").into()])
        .expect("user");
    let first = install_operation_source(
        &mut coordinator,
        "outer-open",
        SpineOperationFact::Open {
            summary: "outer".to_string(),
        },
        &native_tool_source(
            "outer-open",
            "open",
            r#"{"summary":"outer"}"#,
            "opened outer",
        ),
    )
    .context;
    let first_plan = coordinator
        .runtime
        .preview_context_plan()
        .expect("first plan");
    assert!(
        first_plan
            .cells
            .iter()
            .any(|cell| matches!(cell, spine_core::host::ContextPlanCell::Projection { .. }))
    );
    let first_wire = first
        .items
        .iter()
        .map(|item| serde_json::to_vec(&item.item).expect("serialize first prefix item"))
        .collect::<Vec<_>>();
    let second = install_operation_source(
        &mut coordinator,
        "nested-open",
        SpineOperationFact::Open {
            summary: "nested".to_string(),
        },
        &native_tool_source(
            "nested-open",
            "open",
            r#"{"summary":"nested"}"#,
            "opened nested",
        ),
    )
    .context;
    let second_plan = coordinator
        .runtime
        .preview_context_plan()
        .expect("second plan");
    assert_eq!(&second.items[..first.items.len()], first.items.as_slice());
    assert_eq!(
        second.items[..first.items.len()]
            .iter()
            .map(|item| { serde_json::to_vec(&item.item).expect("serialize second prefix item") })
            .collect::<Vec<_>>(),
        first_wire
    );
    assert_eq!(
        &second_plan.cells[..first_plan.cells.len()],
        first_plan.cells.as_slice()
    );
    assert_eq!(second.user_messages, first.user_messages);
}

#[test]
fn close_reduces_nested_and_sibling_trajectories_to_memory_then_parent_sampling() {
    use crate::context::ContextualUserFragment;
    use crate::context::SpineMemoryFragment;

    let mut coordinator = coordinator();
    let root = coordinator
        .observe_response_items(&[message("user", "root request").into()])
        .expect("root")
        .items;
    let mut retained_users = Vec::new();
    let mut memories = Vec::new();
    for (call_id, summary, user_body) in [
        ("outer", "outer", "outer user"),
        ("nested", "nested", "nested user"),
        ("sibling", "sibling", "sibling user"),
    ] {
        install_operation_source(
            &mut coordinator,
            call_id,
            SpineOperationFact::Open {
                summary: summary.to_string(),
            },
            &native_tool_source(
                call_id,
                "open",
                &format!(r#"{{"summary":"{summary}"}}"#),
                "opened",
            ),
        );
        let user = coordinator
            .observe_response_items(&[message("user", user_body).into()])
            .expect("local user");
        retained_users.push(user.items.last().expect("anchored user").clone());
        let attempt = begin_sampling_for_test(&mut coordinator).expect("local sampling");
        coordinator
            .observe_response_items(&native_tool_source(
                &format!("{call_id}-local"),
                "shell",
                "{}",
                &format!("{call_id}-private-trajectory"),
            ))
            .expect("local trajectory");
        install_sampling_for_test(&mut coordinator, attempt).expect("local commit");
        if call_id != "outer" {
            let node = coordinator.runtime.projection().cursor.clone();
            let memory = format!("{call_id} memory");
            let close_id = format!("{call_id}-close");
            install_operation_source(
                &mut coordinator,
                &close_id,
                SpineOperationFact::Close {
                    memory: memory.clone(),
                },
                &native_tool_source(
                    &close_id,
                    "close",
                    &format!(r#"{{"memory":"{memory}"}}"#),
                    "closed child",
                ),
            );
            memories.push(ResponseItemEnvelope::from(ContextualUserFragment::into(
                SpineMemoryFragment::new(&node, Some(summary), &memory).expect("child memory"),
            )));
        }
    }
    let outer = coordinator.runtime.projection().cursor.clone();
    let carrier = native_tool_source(
        "outer-close",
        "close",
        r#"{"memory":"outer memory"}"#,
        "parent close carrier",
    );
    let closed = install_operation_source(
        &mut coordinator,
        "outer-close",
        SpineOperationFact::Close {
            memory: "outer memory".to_string(),
        },
        &carrier,
    )
    .context;
    let expected = root
        .into_iter()
        .chain([
            retained_users[0].clone(),
            retained_users[1].clone(),
            memories[0].clone(),
            retained_users[2].clone(),
            memories[1].clone(),
            ContextualUserFragment::into(
                SpineMemoryFragment::new(&outer, Some("outer"), "outer memory")
                    .expect("outer memory"),
            )
            .into(),
        ])
        .chain([ResponseItemEnvelope::from(ContextualUserFragment::into(
            crate::context::SpineNodeFragment::returned(
                &spine_core::host::NodeId::root_epoch(1),
                None,
                &outer,
            )
            .expect("return marker"),
        ))])
        .collect::<Vec<_>>();
    assert_eq!(closed.items, expected);
    let follow_up = message("assistant", "parent follow-up").into();
    let attempt = begin_sampling_for_test(&mut coordinator).expect("parent sampling");
    coordinator
        .observe_response_items(std::slice::from_ref(&follow_up))
        .expect("parent source");
    let continued = install_sampling_for_test(&mut coordinator, attempt)
        .expect("parent commit")
        .context;
    assert_eq!(
        continued.items,
        expected.into_iter().chain([follow_up]).collect::<Vec<_>>()
    );
}

#[test]
fn native_tool_items_are_opaque_across_sampling_interruption() {
    let mut coordinator = coordinator();
    let source = open_source();
    let items = [
        source[0].clone(),
        message("user", "interrupt"),
        source[1].clone(),
    ];

    coordinator
        .observe_response_items(&items.iter().cloned().map(Into::into).collect::<Vec<_>>())
        .expect("native tool interruption must remain opaque to Spine");

    let snapshot = coordinator.runtime.source_snapshot();
    let cells = snapshot.cells();
    assert!(matches!(cells[0].character(), SpineChar::Opaque { .. }));
    assert!(matches!(cells[1].character(), SpineChar::Message(_)));
    assert!(matches!(cells[2].character(), SpineChar::Opaque { .. }));
}

fn token_count(input_tokens: i64, model_context_window: i64) -> RolloutItem {
    let usage = TokenUsage {
        input_tokens,
        total_tokens: input_tokens,
        ..TokenUsage::default()
    };
    RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
        info: Some(TokenUsageInfo {
            last_usage_includes_reasoning: None,
            total_token_usage: usage.clone(),
            last_token_usage: usage,
            model_context_window: Some(model_context_window),
        }),
        rate_limits: None,
    }))
}

#[test]
fn spine_pressure_uses_committed_coordinates_across_next_and_replay() {
    fn observed_coordinator() -> (
        CodexSpineCoordinator,
        async_channel::Receiver<codex_protocol::protocol::Event>,
    ) {
        let (tx, rx) = async_channel::unbounded();
        let observer = CodexSpineObserverHandler::new(tx, "pressure-turn".to_string(), None, true);
        let coordinator = CodexSpineCoordinator::new_with_observer(
            "thread-shadow",
            SpineConfig::v1().with_feature(Feature::Jit).expect("JIT"),
            observer,
        )
        .expect("coordinator");
        (coordinator, rx)
    }

    fn receive_tree(
        rx: &async_channel::Receiver<codex_protocol::protocol::Event>,
    ) -> codex_protocol::protocol::SpineTreeUpdateEvent {
        let EventMsg::SpineTreeUpdate(tree) = rx.try_recv().expect("tree update").msg else {
            panic!("expected tree update");
        };
        tree
    }

    let (mut live, rx) = observed_coordinator();
    let mut user = message("user", "pressure regression");
    user.set_turn_id_if_missing("pressure-turn");
    let mut context = vec![ResponseItemEnvelope::from(user.clone())];
    live.observe_response_items(&context).expect("user source");
    let mut rollout = vec![RolloutItem::ResponseItem(user.into())];
    let mut previous_post = None;
    let steps = [
        (None, 450, "1", 450, 450),
        (
            Some(SpineOperationFact::Open {
                summary: "outer".to_string(),
            }),
            10_000,
            "1.1",
            10_000,
            10_000,
        ),
        (None, 20_000, "1.1", 10_000, 20_000),
        (
            Some(SpineOperationFact::Open {
                summary: "inner".to_string(),
            }),
            40_000,
            "1.1.1",
            40_000,
            40_000,
        ),
        (
            Some(SpineOperationFact::Next {
                next_summary: "sibling".to_string(),
                closed_memory: "inner result".to_string(),
            }),
            107_928,
            "1.1.2",
            40_000,
            40_000,
        ),
        (None, 42_465, "1.1.2", 40_000, 42_465),
        (None, 56_171, "1.1.2", 40_000, 56_171),
        (
            Some(SpineOperationFact::Close {
                memory: "sibling result".to_string(),
            }),
            60_000,
            "1.1",
            10_000,
            40_000,
        ),
        (
            Some(SpineOperationFact::Next {
                next_summary: "outer sibling".to_string(),
                closed_memory: "outer result".to_string(),
            }),
            70_000,
            "1.2",
            10_000,
            10_000,
        ),
        (None, 15_000, "1.2", 10_000, 15_000),
    ];
    for (index, (operation, input, cursor, open, current)) in steps.into_iter().enumerate() {
        let attempt = live.begin_sampling().expect("begin sampling");
        let prompt = context
            .iter()
            .map(|item| item.item.clone())
            .collect::<Vec<_>>();
        rollout.push(
            live.sampling_started_rollout_item(&attempt, &prompt)
                .expect("sampling started"),
        );
        let execution = format!("pressure-{index}");
        let source = if let Some(operation) = operation {
            live.register_execution(&execution).expect("register");
            live.stage_execution(
                &execution,
                ExecutionOrigin::Direct {
                    execution_ref: execution.clone(),
                },
                operation,
            )
            .expect("stage");
            let source = native_tool_source(&execution, "open", "{}", "accepted").to_vec();
            live.finish_execution(&execution, true).expect("finish");
            source
        } else {
            vec![message("assistant", "ordinary sampling").into()]
        };
        live.observe_response_items(&source)
            .expect("sampling source");
        rollout.extend(source.into_iter().map(RolloutItem::ResponseItem));
        let prepared = live
            .finish_canonical_sampling_with_input_tokens(
                attempt,
                SamplingTerminal::Completed,
                Some(input),
            )
            .expect("prepare")
            .expect("commit");
        let commit_items = prepared.rollout_items();
        let SamplingArchiveRecord::SamplingCommit(record) =
            decode_spine_rollout_item(&commit_items[0])
                .expect("decode")
                .expect("record")
        else {
            panic!("sampling commit");
        };
        if let Some(previous_post) = previous_post {
            assert_eq!(record.pre_boundary, previous_post);
        }
        assert!(record.pre_boundary.ordinal() <= record.post_boundary.ordinal());
        previous_post = Some(record.post_boundary);
        let persisted = commit_items
            .iter()
            .find_map(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::SpineTreeUpdate(tree),
                    ..
                } => Some(tree.clone()),
                _ => None,
            })
            .expect("persisted tree");
        rollout.extend(commit_items);
        let installed = live.install_canonical_sampling(prepared).expect("install");
        live.publish_canonical_sampling(&installed);
        assert_eq!(receive_tree(&rx).nodes, persisted.nodes);
        let usage_item = token_count(input, 200_000);
        let RolloutItem::EventMsg {
            event: EventMsg::TokenCount(usage),
            ..
        } = &usage_item
        else {
            unreachable!()
        };
        live.observe_token_count(usage, "pressure-turn");
        assert!(
            rx.is_empty(),
            "late native usage must not republish committed coordinates at step {index}"
        );
        rollout.push(usage_item);
        context = installed.context.items;

        let effective = rollout.iter().enumerate().collect::<Vec<_>>();
        let ReplayMode::Canonical { thread, records } =
            replay_mode(&effective).expect("replay mode")
        else {
            panic!("canonical rollout")
        };
        let (mut resumed, resumed_rx) = observed_coordinator();
        let replayed = resumed
            .replay_canonical(&effective, &context, thread, records)
            .expect("replay");
        assert_eq!(replayed.context.items, context);
        resumed.publish_current_projection();
        assert_eq!(
            receive_tree(&resumed_rx).nodes,
            persisted.nodes,
            "live/replay at step {index}"
        );
        assert_eq!(persisted.active_node_id, cursor);
        let pressure = persisted
            .nodes
            .iter()
            .find(|node| node.node_id == cursor)
            .and_then(|node| node.context_pressure.as_ref())
            .expect("live node pressure");
        assert_eq!(
            pressure.open_input_tokens,
            Some(open),
            "open baseline at step {index}"
        );
        assert_eq!(
            pressure.current_input_tokens,
            Some(current),
            "installed pressure at step {index}"
        );
        assert_eq!(pressure.context_tokens, Some(current - open));
        assert_eq!(pressure.problem, None);
    }
}

#[test]
fn canonical_commit_retains_tree_view_for_cold_history() {
    let mut coordinator = coordinator();
    let mut source = message("user", "task");
    source.set_turn_id_if_missing("turn-cold");
    coordinator
        .observe_response_items(&[source.into()])
        .expect("source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    let commit = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare");
    let items = commit.rollout_items();
    let tree = items
        .iter()
        .find_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::SpineTreeUpdate(snapshot),
                ..
            } => Some(snapshot),
            _ => None,
        })
        .expect("acknowledged append must include the tree view, not only the live notification");
    assert_eq!(tree.turn_id, "turn-cold");
    assert!(!tree.nodes.is_empty());
    assert!(matches!(&items[0], RolloutItem::SpineTransition(_)));
    let installed = coordinator
        .install_canonical_sampling(commit)
        .expect("install");
    let expected = super::observer::tree_update_from_parts(
        &installed.projection,
        &spine_core::host::tree_snapshot(&installed.projection, &[]),
        &[],
    );
    assert_eq!(tree.nodes, expected.nodes);
}

fn canonical_rollout_items() -> Vec<RolloutItem> {
    let mut coordinator = coordinator();
    let user = message("user", "question");
    coordinator
        .observe_response_items(
            &(std::slice::from_ref(&user))
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = coordinator.begin_sampling().expect("begin");
    let started = coordinator
        .sampling_started_rollout_item(&attempt, std::slice::from_ref(&user))
        .expect("sampling started");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe response source");
    let commit = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare");
    let mut rollout = vec![started];
    rollout.push(commit.rollout_item());
    rollout
}

#[test]
fn canonical_replay_mode_fails_closed_for_malformed_or_unsupported_started_record() {
    let mut records = canonical_rollout_items();
    let mut malformed = records.remove(0);
    let RolloutItem::SpineSamplingStarted(item) = &mut malformed else {
        panic!("sampling-started record must use its named rollout item");
    };
    item.payload = serde_json::json!({
        "type": "sampling_started",
        "record": {}
    });
    let malformed_effective = [(0, &malformed)];
    assert!(replay_mode(&malformed_effective).is_err());

    let mut unsupported = canonical_rollout_items().remove(0);
    let RolloutItem::SpineSamplingStarted(item) = &mut unsupported else {
        panic!("sampling-started record must use its named rollout item");
    };
    item.version = item.version.saturating_add(1);
    let unsupported_effective = [(0, &unsupported)];
    assert!(replay_mode(&unsupported_effective).is_err());
}

#[test]
fn canonical_replay_mode_uses_the_rollback_selected_prefix() {
    let started = canonical_rollout_items().remove(0);
    let rollout = vec![
        RolloutItem::ResponseItem(message("user", "legacy prefix").into()),
        RolloutItem::ResponseItem(message("user", "canonical turn").into()),
        started,
        RolloutItem::EventMsg(EventMsg::ThreadRolledBack(ThreadRolledBackEvent {
            num_turns: 1,
        })),
    ];

    let effective = super::effective_rollout(&rollout);
    assert_eq!(
        replay_mode(&effective).expect("rolled-back sampling start is absent"),
        ReplayMode::Native
    );
}

#[test]
fn spine_sampling_coordinator_seals_zero_fact_attempt() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe response source");

    let commit = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare");
    assert!(matches!(
        commit.rollout_item(),
        RolloutItem::SpineTransition(_)
    ));
    let installed = coordinator
        .install_canonical_sampling(commit)
        .expect("install");
    assert_eq!(installed.projection.nodes.len(), 1);
}

#[test]
fn spine_sampling_coordinator_retry_abort_isolated() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let failed = begin_sampling_for_test(&mut coordinator).expect("begin failed attempt");
    coordinator
        .abort_sampling(&failed)
        .expect("abort failed attempt");

    let retry = begin_sampling_for_test(&mut coordinator).expect("begin retry");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe retry response");
    let commit = coordinator
        .prepare_canonical_sampling(retry)
        .expect("prepare retry");
    let installed = coordinator
        .install_canonical_sampling(commit)
        .expect("install");
    assert_eq!(installed.projection.nodes.len(), 1);
}

#[test]
fn spine_durability_fault_is_sticky_and_rejects_sampling() {
    let mut coordinator = coordinator();
    coordinator.latch_durability_fault("write failed");
    coordinator.latch_durability_fault("later failure");

    assert_eq!(
        coordinator.durability_fault.as_deref(),
        Some("write failed")
    );
    assert!(coordinator.begin_sampling().is_err());
}

#[test]
fn spine_canonical_equivalence_preserves_ordinary_context() {
    let mut coordinator = coordinator();
    let expected = [message("user", "question"), message("assistant", "answer")];
    coordinator
        .observe_response_items(
            &expected[..1]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .observe_response_items(
            &expected[1..]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe response source");

    let commit = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare");
    let installed = coordinator
        .install_canonical_sampling(commit)
        .expect("install");
    assert_eq!(installed.projection.cursor.to_string(), "1");
    assert_eq!(installed.projection.nodes.len(), 1);
    assert_eq!(installed.projection.visible_context.len(), 2);
    assert_eq!(installed.context.items.len(), expected.len());
}

#[test]
fn spine_canonical_equivalence_uses_explicit_fact_for_transition() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("execution-open")
        .expect("register execution");
    coordinator
        .stage_execution(
            "execution-open",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("execution-open", true)
        .expect("finish execution");

    let commit = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare");
    let installed = coordinator
        .install_canonical_sampling(commit)
        .expect("install");
    assert_eq!(installed.projection.cursor.to_string(), "1.1");
    assert_eq!(installed.projection.nodes.len(), 2);
}

#[test]
fn spawn_settlement_is_local_to_the_live_sampling_commit() {
    let (tx_event, rx_event) = async_channel::unbounded();
    let config = SpineConfig::v1()
        .with_feature(Feature::Jit)
        .and_then(|config| config.with_feature(Feature::Spawn))
        .expect("JIT and Spawn config");
    let observer = CodexSpineObserverHandler::new(
        tx_event,
        "fallback-event".to_string(),
        None,
        /*jit_enabled*/ true,
    );
    let mut coordinator =
        CodexSpineCoordinator::new_with_observer("thread-spawn-events", config, observer)
            .expect("spawn coordinator with observer");

    let spawn = install_spawn_sampling(&mut coordinator, "reused-call");
    assert_eq!(spawn.settled_spawn_call_ids, ["reused-call"]);
    coordinator.publish_canonical_sampling(&spawn);
    let EventMsg::SpineTreeUpdate(spawn_update) = rx_event.try_recv().expect("spawn update").msg
    else {
        panic!("spawn commit must publish a tree update");
    };
    assert_eq!(spawn_update.settled_spawn_call_ids, ["reused-call"]);
    assert_eq!(spawn_update.settled_spawn_thread_ids.len(), 2);

    let open = begin_sampling_for_test(&mut coordinator).expect("begin open sampling");
    coordinator
        .register_execution("open-execution")
        .expect("register open execution");
    coordinator
        .stage_execution(
            "open-execution",
            ExecutionOrigin::Direct {
                execution_ref: "reused-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage open fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe open source");
    coordinator
        .finish_execution("open-execution", true)
        .expect("finish open execution");
    let open = install_sampling_for_test(&mut coordinator, open).expect("install open sampling");
    assert_eq!(open.settled_spawn_call_ids, Vec::<String>::new());
    coordinator.publish_canonical_sampling(&open);
    let EventMsg::SpineTreeUpdate(open_update) = rx_event.try_recv().expect("open update").msg
    else {
        panic!("open commit must publish a tree update");
    };
    assert_eq!(open_update.settled_spawn_call_ids, Vec::<String>::new());
    assert_eq!(
        open_update.settled_spawn_thread_ids,
        spawn_update.settled_spawn_thread_ids
    );

    let compact = coordinator.prepare_compact(&[]).expect("prepare compact");
    coordinator.install_compact(compact);
    coordinator.publish_current_projection();
    let EventMsg::SpineTreeUpdate(compact_update) =
        rx_event.try_recv().expect("compact update").msg
    else {
        panic!("compact publication must emit a tree update");
    };
    assert_eq!(compact_update.settled_spawn_call_ids, Vec::<String>::new());
    assert_eq!(compact_update.active_node_id, "2");
    assert_eq!(
        compact_update.settled_spawn_thread_ids,
        spawn_update.settled_spawn_thread_ids
    );

    let RolloutItem::EventMsg {
        event: EventMsg::TokenCount(usage),
        ..
    } = token_count(10_001, 80_000)
    else {
        panic!("token count helper must produce a token event");
    };
    coordinator.observe_token_count(&usage, "usage-turn");
    let usage_event = rx_event.try_recv().expect("usage update");
    let EventMsg::SpineTreeUpdate(usage_update) = usage_event.msg else {
        panic!("usage publication must emit a tree update");
    };
    assert_eq!(
        (usage_event.id, usage_update.settled_spawn_call_ids),
        ("usage-turn".to_string(), Vec::<String>::new())
    );
    assert_eq!(
        usage_update.settled_spawn_thread_ids,
        spawn_update.settled_spawn_thread_ids
    );
}

#[test]
fn canonical_replay_does_not_resettle_historical_spawn_calls() {
    let user = message("user", "question");
    let response = message("assistant", "spawn completed");
    let mut live = spawn_coordinator();
    live.observe_response_items(
        &(std::slice::from_ref(&user))
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe prompt source");
    let attempt = live.begin_sampling().expect("begin spawn sampling");
    let started = live
        .sampling_started_rollout_item(&attempt, std::slice::from_ref(&user))
        .expect("sampling started");
    live.register_execution("spawn-call")
        .expect("register spawn execution");
    live.stage_execution(
        "spawn-call",
        ExecutionOrigin::Direct {
            execution_ref: "spawn-call".to_string(),
        },
        spawn_operation(),
    )
    .expect("stage spawn fact");
    live.observe_response_items(
        &(std::slice::from_ref(&response))
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe spawn source");
    live.finish_execution("spawn-call", true)
        .expect("finish spawn execution");
    let prepared = live
        .prepare_canonical_sampling(attempt)
        .expect("prepare spawn commit");
    let rollout = [
        RolloutItem::ResponseItem(user.into()),
        started,
        RolloutItem::ResponseItem(response.into()),
        prepared.rollout_item(),
    ];
    let live_commit = live
        .install_canonical_sampling(prepared)
        .expect("install live spawn commit");
    assert_eq!(live_commit.settled_spawn_call_ids, ["spawn-call"]);

    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let mut resumed = spawn_coordinator();
    let replayed = resumed
        .replay_canonical(&effective, &live_commit.context.items, thread, records)
        .expect("replay spawn commit");

    assert_eq!(replayed.projection, live_commit.projection);
    assert_eq!(replayed.settled_spawn_call_ids, Vec::<String>::new());
    let snapshot = super::observer::tree_update_from_parts(
        &replayed.projection,
        &spine_core::host::tree_snapshot(&replayed.projection, &[]),
        &[],
    );
    assert_eq!(
        snapshot
            .settled_spawn_thread_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [
            "00000000-0000-0000-0000-000000000001",
            "00000000-0000-0000-0000-000000000002"
        ]
    );
}

#[test]
fn spine_sampling_commit_is_self_contained() {
    let mut coordinator = coordinator();
    let user = message("user", "question");
    coordinator
        .observe_response_items(
            &(std::slice::from_ref(&user))
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("open-call", true)
        .expect("finish execution");

    let prepared = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare canonical commit");
    let item = prepared.rollout_item();
    let RolloutItem::SpineTransition(_) = &item else {
        panic!("sampling must emit one canonical commit");
    };
    let spine_core::host::SamplingArchiveRecord::SamplingCommit(record) =
        decode_spine_rollout_item(&item)
            .expect("decode")
            .expect("Spine transition")
    else {
        panic!("sampling must emit a commit record");
    };
    let [execution] = record.executions.as_slice() else {
        panic!("open commit must archive exactly one execution");
    };
    assert_eq!(
        execution.operation,
        SpineOperationFact::Open {
            summary: "scope".to_string(),
        }
    );
    let installed = coordinator
        .install_canonical_sampling(prepared)
        .expect("install");
    assert_eq!(installed.projection.cursor.to_string(), "1.1");
    assert_eq!(installed.projection.nodes.len(), 2);
    // The question and the marker of the new node; the settled call is gone.
    assert_eq!(installed.context.items.len(), 2);

    let second = begin_sampling_for_test(&mut coordinator).expect("begin second sampling");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe second response");
    let second = coordinator
        .prepare_canonical_sampling(second)
        .expect("prepare second canonical commit");
    let item = second.rollout_item();
    let item @ RolloutItem::SpineTransition(_) = &item else {
        panic!("canonical record must use a Spine transition");
    };
    assert!(matches!(
        decode_spine_rollout_item(item)
            .expect("decode")
            .expect("Spine transition"),
        spine_core::host::SamplingArchiveRecord::SamplingCommit(_)
    ));
}

#[test]
fn spine_compatibility_release_replays_and_continues_canonical_rollout() {
    let user = message("user", "question");
    let mut live = coordinator();
    live.observe_response_items(
        &(std::slice::from_ref(&user))
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe prompt source");
    let attempt = live.begin_sampling().expect("begin");
    let started = live
        .sampling_started_rollout_item(&attempt, std::slice::from_ref(&user))
        .expect("sampling started");
    live.register_execution("open-call")
        .expect("register execution");
    live.stage_execution(
        "open-call",
        ExecutionOrigin::Direct {
            execution_ref: "open-call".to_string(),
        },
        SpineOperationFact::Open {
            summary: "scope".to_string(),
        },
    )
    .expect("stage fact");
    live.observe_response_items(
        &open_source()
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe transition source");
    live.finish_execution("open-call", true)
        .expect("finish execution");
    live.record_context_window(80_000);
    let prepared = live
        .finish_canonical_sampling_with_input_tokens(
            attempt,
            SamplingTerminal::Completed,
            /*input_tokens*/ Some(10_001),
        )
        .expect("prepare canonical commit")
        .expect("completed sampling commit");
    let mut rollout = vec![RolloutItem::ResponseItem(user.into()), started];
    rollout.extend(
        open_source()
            .into_iter()
            .map(|item| RolloutItem::ResponseItem(item.into())),
    );
    rollout.push(prepared.rollout_item());
    rollout.push(token_count(10_001, 80_000));
    let installed = live.install_canonical_sampling(prepared).expect("install");
    let installed_context = serde_json::to_string(
        &installed
            .context
            .items
            .iter()
            .map(|envelope| &envelope.item)
            .collect::<Vec<_>>(),
    )
    .expect("context json");
    assert!(installed_context.contains("<spine_node id=\\\"1.1\\\""));
    assert!(!installed_context.contains("Current Remaining Context Windows"));

    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let mut resumed = coordinator();
    let replayed = resumed
        .replay_canonical(&effective, &installed.context.items, thread, records)
        .expect("replay canonical rollout");
    assert_eq!(replayed.projection, installed.projection);
    assert_eq!(replayed.context, installed.context);

    let continued = resumed.begin_sampling().expect("continue after replay");
    resumed
        .sampling_started_rollout_item(
            &continued,
            &replayed
                .context
                .items
                .iter()
                .map(|envelope| envelope.item.clone())
                .collect::<Vec<_>>(),
        )
        .expect("continued sampling started");
    resumed
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe continued source");
    let continued = resumed
        .prepare_canonical_sampling(continued)
        .expect("prepare continued commit");
    let item = continued.rollout_item();
    let item @ RolloutItem::SpineTransition(_) = &item else {
        panic!("continued canonical record must use a Spine transition");
    };
    assert!(matches!(
        decode_spine_rollout_item(item)
            .expect("decode")
            .expect("Spine transition"),
        spine_core::host::SamplingArchiveRecord::SamplingCommit(_)
    ));
}

#[test]
fn ordinary_observation_and_token_accounting_preserve_the_model_context_prefix() {
    let user = message("user", "question");
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &(std::slice::from_ref(&user))
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("open-call", true)
        .expect("finish execution");
    coordinator.record_context_window(80_000);
    let first = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare first commit");
    let first = coordinator
        .install_canonical_sampling(first)
        .expect("install first commit")
        .context
        .items;

    coordinator.record_context_window(40_000);
    let second = coordinator
        .observe_response_items(
            &[message("assistant", "follow-up")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("ordinary observation");

    assert_eq!(&second.items[..first.len()], first.as_slice());
}

#[test]
fn canonical_replay_continues_after_orphan_sampling_started() {
    let user = message("user", "question");
    let mut interrupted = coordinator();
    interrupted
        .observe_response_items(
            &(std::slice::from_ref(&user))
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let orphan_attempt = interrupted.begin_sampling().expect("begin orphan sampling");
    let orphan_started = interrupted
        .sampling_started_rollout_item(&orphan_attempt, std::slice::from_ref(&user))
        .expect("orphan sampling started");
    let mut rollout = vec![
        RolloutItem::ResponseItem(user.clone().into()),
        orphan_started,
    ];

    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let mut resumed = coordinator();
    let replayed = resumed
        .replay_canonical(&effective, &[user.clone().into()], thread, records)
        .expect("replay orphan sampling start");

    let continued_attempt = resumed.begin_sampling().expect("continue after orphan");
    let continued_started = resumed
        .sampling_started_rollout_item(
            &continued_attempt,
            &replayed
                .context
                .items
                .iter()
                .map(|envelope| envelope.item.clone())
                .collect::<Vec<_>>(),
        )
        .expect("continued sampling started");
    resumed
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe continued source");
    let prepared = resumed
        .prepare_canonical_sampling(continued_attempt)
        .expect("prepare continued commit");
    rollout.push(continued_started);
    rollout.push(RolloutItem::ResponseItem(
        message("assistant", "answer").into(),
    ));
    rollout.push(prepared.rollout_item());
    let installed = resumed
        .install_canonical_sampling(prepared)
        .expect("install");

    let started_attempts = rollout
        .iter()
        .filter_map(
            |item| match decode_spine_rollout_item(item).ok().flatten()? {
                spine_core::host::SamplingArchiveRecord::SamplingStarted(started) => {
                    Some(started.attempt_id)
                }
                spine_core::host::SamplingArchiveRecord::SamplingCommit(_) => None,
            },
        )
        .collect::<Vec<_>>();
    assert_eq!(started_attempts.len(), 2);
    assert_ne!(started_attempts[0], started_attempts[1]);

    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let replayed = coordinator()
        .replay_canonical(&effective, &installed.context.items, thread, records)
        .expect("replay continued sampling after orphan");
    assert_eq!(replayed.projection, installed.projection);
    assert_eq!(replayed.context, installed.context);
}

#[test]
fn canonical_replay_accepts_persisted_reasoning_with_omitted_empty_content() {
    let user = message("user", "question");
    let reasoning = ResponseItem::Reasoning {
        id: Some(ResponseItemId::from_server("reasoning-id".to_string())),
        summary: vec![ReasoningItemReasoningSummary::SummaryText {
            text: "planning".to_string(),
        }],
        content: Some(Vec::new()),
        encrypted_content: Some("ciphertext".to_string()),
        internal_chat_message_metadata_passthrough: None,
    };
    let persisted_reasoning =
        serde_json::from_value(serde_json::to_value(&reasoning).expect("serialize live reasoning"))
            .expect("deserialize persisted reasoning");
    assert!(matches!(
        persisted_reasoning,
        ResponseItem::Reasoning { content: None, .. }
    ));

    let mut live = coordinator();
    live.observe_response_items(
        &(std::slice::from_ref(&user))
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe prompt source");
    let attempt = live.begin_sampling().expect("begin");
    let started = live
        .sampling_started_rollout_item(&attempt, std::slice::from_ref(&user))
        .expect("sampling started");
    live.register_execution("open-call")
        .expect("register execution");
    live.stage_execution(
        "open-call",
        ExecutionOrigin::Direct {
            execution_ref: "open-call".to_string(),
        },
        SpineOperationFact::Open {
            summary: "scope".to_string(),
        },
    )
    .expect("stage fact");
    live.observe_response_items(
        &(std::slice::from_ref(&reasoning))
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe live reasoning");
    live.observe_response_items(
        &open_source()
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe transition source");
    live.finish_execution("open-call", true)
        .expect("finish execution");
    let prepared = live
        .prepare_canonical_sampling(attempt)
        .expect("prepare canonical commit");
    let mut rollout = vec![
        RolloutItem::ResponseItem(user.into()),
        started,
        RolloutItem::ResponseItem(persisted_reasoning.into()),
    ];
    rollout.extend(
        open_source()
            .into_iter()
            .map(|item| RolloutItem::ResponseItem(item.into())),
    );
    rollout.push(prepared.rollout_item());
    let installed = live.install_canonical_sampling(prepared).expect("install");

    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let mut resumed = coordinator();
    let replayed = resumed
        .replay_canonical(&effective, &installed.context.items, thread, records)
        .expect("persisted reasoning must preserve canonical source identity");

    assert_eq!(replayed.projection, installed.projection);
}

#[test]
fn canonical_replay_accepts_host_tool_output_presentation_difference() {
    let mut live = coordinator();
    let request = ResponseItem::FunctionCall {
        status: None,
        encrypted_content: None,
        id: Some(ResponseItemId::from_server("large-request".to_string())),
        name: "shell".to_string(),
        namespace: None,
        arguments: r#"{"cmd":"large-output"}"#.to_string(),
        call_id: "large-call".to_string(),
        encrypted_function_args: None,
        internal_chat_message_metadata_passthrough: None,
    };
    let processed_output = ResponseItem::FunctionCallOutput {
        name: None,
        namespace: None,
        id: Some(ResponseItemId::from_server("large-output".to_string())),
        call_id: Some("large-call".to_string()),
        output: FunctionCallOutputPayload::from_text("host-truncated".to_string()),
        internal_chat_message_metadata_passthrough: None,
    };
    live.observe_response_items(
        &[request.clone(), processed_output.clone()]
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
    )
    .expect("observe host-processed source");
    let attempt = live.begin_sampling().expect("begin");
    let started = live
        .sampling_started_rollout_item(&attempt, &[])
        .expect("sampling started");
    let prepared = live
        .prepare_canonical_sampling(attempt)
        .expect("prepare canonical commit");
    let transition = prepared.rollout_item();
    let expected = live
        .install_canonical_sampling(prepared)
        .expect("install canonical commit");

    let raw_body = "raw persisted output".repeat(1_000);
    let raw_output = ResponseItem::FunctionCallOutput {
        name: None,
        namespace: None,
        id: Some(ResponseItemId::from_server("large-output".to_string())),
        call_id: Some("large-call".to_string()),
        output: FunctionCallOutputPayload::from_text(raw_body),
        internal_chat_message_metadata_passthrough: None,
    };
    let mut rollout = vec![
        RolloutItem::ResponseItem(request.clone().into()),
        RolloutItem::ResponseItem(raw_output.into()),
        started,
    ];
    rollout.push(transition);
    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let replayed = coordinator()
        .replay_canonical(&effective, &expected.context.items, thread, records)
        .expect("replay canonical rollout");
    assert_eq!(replayed.projection, expected.projection);
    assert_eq!(
        replayed.context.items,
        vec![
            codex_history::ResponseItemEnvelope::new(request),
            codex_history::ResponseItemEnvelope::new(processed_output)
        ]
    );
}

#[test]
fn canonical_fork_preserves_prefix_ids_and_uses_child_suffix_namespace() {
    let user = message("user", "question");
    let mut parent = coordinator();
    parent
        .observe_response_items(
            &(std::slice::from_ref(&user))
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = parent.begin_sampling().expect("begin");
    let started = parent
        .sampling_started_rollout_item(&attempt, std::slice::from_ref(&user))
        .expect("sampling started");
    parent
        .register_execution("open-call")
        .expect("register execution");
    parent
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    parent
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    parent
        .finish_execution("open-call", true)
        .expect("finish execution");
    let prepared = parent
        .prepare_canonical_sampling(attempt)
        .expect("prepare parent commit");
    let mut rollout = vec![RolloutItem::ResponseItem(user.into()), started];
    rollout.extend(
        open_source()
            .into_iter()
            .map(|item| RolloutItem::ResponseItem(item.into())),
    );
    rollout.push(prepared.rollout_item());
    let installed = parent
        .install_canonical_sampling(prepared)
        .expect("install");

    let config = SpineConfig::v1()
        .with_feature(Feature::Jit)
        .expect("JIT config");
    let mut child = CodexSpineCoordinator::new_with_observer(
        "thread-child",
        config,
        CodexSpineObserverHandler::default(),
    )
    .expect("child coordinator");
    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    child
        .replay_canonical(&effective, &installed.context.items, thread, records)
        .expect("replay parent prefix");
    let attempt = begin_sampling_for_test(&mut child).expect("continue child");
    child
        .observe_response_items(
            &[message("assistant", "child answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe child source");
    let prepared = child
        .prepare_canonical_sampling(attempt)
        .expect("prepare child commit");
    let item = prepared.rollout_item();
    let item @ RolloutItem::SpineTransition(_) = &item else {
        panic!("child commit must use a Spine transition");
    };
    let record = match decode_spine_rollout_item(item)
        .expect("decode child record")
        .expect("child sampling record")
    {
        spine_core::host::SamplingArchiveRecord::SamplingCommit(record) => record,
        spine_core::host::SamplingArchiveRecord::SamplingStarted(_) => {
            panic!("child continuation must produce a sampling commit")
        }
    };
    let child_namespace = ThreadNamespace::parse("thread-child").expect("child namespace");
    let parent_namespace = ThreadNamespace::parse("thread-shadow").expect("parent namespace");

    assert_eq!(record.attempt_id.thread(), &child_namespace);
    assert_eq!(record.commit_id.thread(), &child_namespace);
    assert_eq!(
        record
            .previous_commit_id
            .as_ref()
            .map(spine_core::host::SamplingCommitId::thread),
        Some(&parent_namespace)
    );
}

#[test]
fn spine_sampling_atomic_prepare_is_not_visible_until_install() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("open-call", true)
        .expect("finish execution");

    let prepared = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare canonical commit");
    assert_eq!(coordinator.runtime.projection().nodes.len(), 1);
    assert!(
        coordinator
            .validate_control(spine_core::host::SpineTool::Close)
            .is_err()
    );

    let installed = coordinator
        .install_canonical_sampling(prepared)
        .expect("install");
    assert_eq!(coordinator.runtime.projection(), &installed.projection);
    assert_eq!(installed.projection.nodes.len(), 2);
    assert!(
        coordinator
            .validate_control(spine_core::host::SpineTool::Close)
            .is_ok()
    );
}

#[test]
fn codex_context_materialization_failure_discards_sdk_candidate() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let open = begin_sampling_for_test(&mut coordinator).expect("begin open");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage open fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe open source");
    coordinator
        .finish_execution("open-call", true)
        .expect("finish execution");
    install_sampling_for_test(&mut coordinator, open).expect("install open");

    let close = begin_sampling_for_test(&mut coordinator).expect("begin close");
    coordinator
        .register_execution("close-call")
        .expect("register close execution");
    coordinator
        .stage_execution(
            "close-call",
            ExecutionOrigin::Direct {
                execution_ref: "close-call".to_string(),
            },
            SpineOperationFact::Close {
                memory: "\0".repeat(20_000),
            },
        )
        .expect("stage bounded close fact");
    coordinator
        .observe_response_items(
            &[
                ResponseItem::FunctionCall {
                    status: None,
                    encrypted_content: None,
                    id: Some(ResponseItemId::from_server("close-request".to_string())),
                    name: "close".to_string(),
                    namespace: Some("spine".to_string()),
                    arguments: r#"{"memory":"finished"}"#.to_string(),
                    call_id: "close-call".to_string(),
                    encrypted_function_args: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    name: None,
                    namespace: None,
                    id: Some(ResponseItemId::from_server("close-output".to_string())),
                    call_id: Some("close-call".to_string()),
                    output: FunctionCallOutputPayload {
                        body: FunctionCallOutputBody::Text("closed".to_string()),
                        success: Some(true),
                    },
                    internal_chat_message_metadata_passthrough: None,
                },
            ]
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<_>>(),
        )
        .expect("observe close source");
    coordinator
        .finish_execution("close-call", true)
        .expect("finish close execution");

    let projection_before = coordinator.runtime.projection().clone();
    assert!(matches!(
        coordinator.prepare_canonical_sampling(close),
        Err(CoordinatorError::ContextPlan(_))
    ));
    assert_eq!(coordinator.runtime.projection(), &projection_before);
    assert!(!coordinator.runtime.has_pending_durable_sampling());

    let retry = begin_sampling_for_test(&mut coordinator).expect("begin valid close");
    coordinator
        .observe_response_items(
            &[message("assistant", "ordinary retry")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe retry source");
    install_sampling_for_test(&mut coordinator, retry).expect("runtime remains reusable");
}

#[test]
fn spine_prepared_commit_rejects_racing_source_until_install() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe response source");
    let prepared = coordinator
        .prepare_canonical_sampling(attempt)
        .expect("prepare canonical commit");

    assert!(matches!(
        coordinator.observe_response_items(
            &[message("assistant", "racing source")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>()
        ),
        Err(super::coordinator::CoordinatorError::Planner(
            spine_core::host::PlannerError::SamplingCommitPendingInstall
        ))
    ));
    coordinator
        .install_canonical_sampling(prepared)
        .expect("install prepared commit");
    coordinator
        .observe_response_items(
            &[message("assistant", "source after install")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("source after install");
}

#[test]
fn spine_compact_live_advances_the_epoch_atomically() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "before compact")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe source");
    let replacement = [message("assistant", "compact summary")];
    let previous = coordinator.runtime.projection().clone();
    let prepared = coordinator
        .prepare_compact(
            &replacement
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("prepare compact context");
    assert_eq!(coordinator.runtime.projection(), &previous);
    coordinator.install_compact(prepared);
    assert!(
        coordinator
            .runtime
            .projection()
            .nodes
            .iter()
            .any(|node| { node.status == spine_core::host::NodeStatus::Compacted })
    );
}

#[test]
fn spine_compact_live_preserves_session_user_message_projection() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "before compact")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin sampling");
    coordinator
        .observe_response_items(
            &[message("assistant", "answer")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe response source");
    let installed = install_sampling_for_test(&mut coordinator, attempt).expect("install");
    coordinator.publish_canonical_sampling(&installed);
    assert_eq!(coordinator.user_message_projection().len(), 1);

    let prepared = coordinator
        .prepare_compact(
            &[message("assistant", "compact summary")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("prepare compact context");
    coordinator.install_compact(prepared);

    assert_eq!(coordinator.user_message_projection().len(), 1);
    assert_eq!(
        coordinator.user_message_projection()[0].body,
        "before compact"
    );
}

#[test]
fn spine_execution_fact_commits_only_after_lifecycle_success() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("open-call", true)
        .expect("finish execution");

    let commit = install_sampling_for_test(&mut coordinator, attempt).expect("install");
    assert_eq!(commit.projection.cursor.to_string(), "1.1");
    assert_eq!(commit.projection.nodes.len(), 2);
}

#[test]
fn spine_execution_fact_is_discarded_when_lifecycle_rejects_result() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    coordinator
        .stage_execution(
            "open-call",
            ExecutionOrigin::Direct {
                execution_ref: "open-call".to_string(),
            },
            SpineOperationFact::Open {
                summary: "scope".to_string(),
            },
        )
        .expect("stage fact");
    coordinator
        .observe_response_items(
            &open_source()
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe transition source");
    coordinator
        .finish_execution("open-call", false)
        .expect("discard execution");

    let commit = install_sampling_for_test(&mut coordinator, attempt).expect("install");

    assert_eq!(commit.projection.nodes.len(), 1);
}

#[test]
fn spine_sampling_rejects_unfinished_execution_slot() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");

    let error = install_sampling_for_test(&mut coordinator, attempt)
        .expect_err("pending execution must reject seal");

    assert!(matches!(
        error,
        super::coordinator::CoordinatorError::Planner(
            spine_core::host::PlannerError::PendingExecutions(1)
        )
    ));
}

#[test]
fn spine_sampling_rejects_success_without_staged_fact() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(
            &[message("user", "question")]
                .iter()
                .cloned()
                .map(Into::into)
                .collect::<Vec<_>>(),
        )
        .expect("observe prompt source");
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .register_execution("open-call")
        .expect("register execution");
    assert!(
        coordinator.finish_execution("open-call", true).is_err(),
        "successful execution without a typed fact must fail the batch"
    );

    let error = install_sampling_for_test(&mut coordinator, attempt)
        .expect_err("failed execution batch must reject seal");

    assert!(matches!(
        error,
        super::coordinator::CoordinatorError::Planner(spine_core::host::PlannerError::Sampling(
            spine_core::host::SamplingError::TransactionAborted
        ))
    ));
}

/// Runs one control the way the tool handler does and returns its receipt.
fn run_control(
    coordinator: &mut CodexSpineCoordinator,
    call_id: &str,
    operation: SpineOperationFact,
) -> (String, InstalledCanonicalCommit) {
    let (tool, name) = control_tool(&operation);
    let receipt = coordinator
        .control_receipt(tool, &operation)
        .expect("receipt");
    let installed = install_operation_source(
        coordinator,
        call_id,
        operation,
        &control_source(call_id, name, &receipt),
    );
    (receipt, installed)
}

fn control_tool(operation: &SpineOperationFact) -> (spine_core::host::SpineTool, &'static str) {
    use spine_core::host::SpineTool;
    match operation {
        SpineOperationFact::Open { .. } => (SpineTool::Open, "open"),
        SpineOperationFact::Close { .. } => (SpineTool::Close, "close"),
        SpineOperationFact::Next { .. } => (SpineTool::Next, "next"),
        SpineOperationFact::Spawn { .. } => unreachable!("spawn is not a control"),
    }
}

fn control_source(call_id: &str, name: &str, receipt: &str) -> [ResponseItemEnvelope; 2] {
    let mut source = native_tool_source(call_id, name, "{}", receipt);
    if let ResponseItem::FunctionCall { namespace, .. } = &mut source[0].item {
        *namespace = Some("spine".to_string());
    }
    source
}

fn open_goal(goal: &str) -> SpineOperationFact {
    SpineOperationFact::Open {
        summary: goal.to_string(),
    }
}

fn close_with(memory: &str) -> SpineOperationFact {
    SpineOperationFact::Close {
        memory: memory.to_string(),
    }
}

/// The text of every item, tagged with its role or item kind.
fn rendered(items: &[ResponseItemEnvelope]) -> Vec<(String, String)> {
    items
        .iter()
        .filter_map(|item| match &item.item {
            ResponseItem::Message { role, content, .. } => match content.as_slice() {
                [ContentItem::InputText { text } | ContentItem::OutputText { text, .. }] => {
                    Some((role.clone(), text.clone()))
                }
                _ => None,
            },
            ResponseItem::FunctionCallOutput { output, .. } => match &output.body {
                FunctionCallOutputBody::Text(text) => Some(("output".to_string(), text.clone())),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn replay(rollout: &[RolloutItem]) -> (CodexSpineCoordinator, InstalledCanonicalCommit) {
    let effective = rollout.iter().enumerate().collect::<Vec<_>>();
    let ReplayMode::Canonical { thread, records } =
        replay_mode(&effective).expect("canonical replay mode")
    else {
        panic!("rollout must be canonical");
    };
    let mut resumed = coordinator();
    let installed = resumed
        .replay_canonical(&effective, &[], thread, records)
        .expect("replay");
    (resumed, installed)
}

#[test]
fn receipts_name_the_committed_node_and_memory_names_its_goal() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(&[message("user", "request").into()])
        .expect("user");
    run_control(&mut coordinator, "a", open_goal("outer"));
    run_control(&mut coordinator, "b", open_goal("read \"raw\" <csv>"));
    let (next, _) = run_control(
        &mut coordinator,
        "c",
        SpineOperationFact::Next {
            closed_memory: "read it".to_string(),
            next_summary: "check it".to_string(),
        },
    );
    assert_eq!(
        next,
        "Spine next accepted.\nClosed: 1.1.1 read \"raw\" <csv>\nNow in: 1.1.2 check it"
    );
    let (close, installed) = run_control(&mut coordinator, "d", close_with("checked"));
    assert_eq!(
        close,
        "Spine close accepted.\nClosed: 1.1.2 check it\nNow in: 1.1 outer\nClosed earlier in 1.1: 1.1.1 read \"raw\" <csv>"
    );
    assert_eq!(installed.projection.cursor.to_string(), "1.1");
    let memories = rendered(&installed.context.items)
        .into_iter()
        .filter(|(_, text)| text.starts_with("<spine_memory"))
        .collect::<Vec<_>>();
    assert_eq!(
        memories,
        [
            (
                "developer".to_string(),
                "<spine_memory node_id=\"1.1.1\" goal=\"read &quot;raw&quot; &lt;csv&gt;\">\nread it\n</spine_memory>".to_string()
            ),
            (
                "developer".to_string(),
                "<spine_memory node_id=\"1.1.2\" goal=\"check it\">\nchecked\n</spine_memory>".to_string()
            ),
        ]
    );
    let (root, installed) = run_control(&mut coordinator, "e", close_with("all done"));
    assert_eq!(
        root,
        "Spine close accepted.\nClosed: 1.1 outer\nNow in: 1 (root)"
    );
    assert_eq!(installed.projection.cursor.to_string(), "1");
    assert!(
        coordinator
            .control_receipt(spine_core::host::SpineTool::Close, &close_with("again"))
            .expect_err("root cannot close")
            .contains("no open Spine node")
    );
}

#[test]
fn a_written_receipt_stays_byte_identical_as_the_tree_moves_on() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(&[message("user", "request").into()])
        .expect("user");
    run_control(&mut coordinator, "a", open_goal("outer"));
    run_control(&mut coordinator, "b", open_goal("inner"));
    let (_, closed) = run_control(&mut coordinator, "c", close_with("inner done"));
    let (_, opened) = run_control(&mut coordinator, "d", open_goal("another"));
    assert_eq!(
        &opened.context.items[..closed.context.items.len()],
        closed.context.items.as_slice()
    );
}

#[test]
fn spawned_memory_names_its_task() {
    let mut coordinator = spawn_coordinator();
    let installed = install_spawn_sampling(&mut coordinator, "spawn-call");
    let rendered = rendered(&installed.context.items);
    for (node, task) in [("1.1", "first"), ("1.2", "second")] {
        assert!(rendered.contains(&(
            "developer".to_string(),
            format!(
                "<spine_memory node_id=\"{node}\" goal=\"{task}\">\n{task} memory\n</spine_memory>"
            )
        )));
    }
}

/// A rollout whose last control wrote `receipt` but never committed.
fn rollout_with_uncommitted_close(receipt: &str) -> Vec<RolloutItem> {
    let mut live = coordinator();
    let user: ResponseItemEnvelope = message("user", "request").into();
    live.observe_response_items(std::slice::from_ref(&user))
        .expect("user");
    let attempt = live.begin_sampling().expect("begin");
    let mut rollout = vec![
        RolloutItem::ResponseItem(user),
        live.sampling_started_rollout_item(&attempt, &[])
            .expect("started"),
    ];
    let operation = open_goal("only child");
    let source = control_source("open", "open", "Spine open accepted.");
    live.register_execution("open").expect("register");
    live.stage_execution(
        "open",
        ExecutionOrigin::Direct {
            execution_ref: "open".to_string(),
        },
        operation,
    )
    .expect("stage");
    live.observe_response_items(&source).expect("source");
    live.finish_execution("open", true).expect("finish");
    rollout.extend(source.map(RolloutItem::ResponseItem));
    let commit = live.prepare_canonical_sampling(attempt).expect("commit");
    rollout.push(commit.rollout_item());
    live.install_canonical_sampling(commit).expect("install");
    let attempt = live.begin_sampling().expect("begin close");
    rollout.push(
        live.sampling_started_rollout_item(&attempt, &[])
            .expect("close started"),
    );
    rollout.extend(control_source("close", "close", receipt).map(RolloutItem::ResponseItem));
    rollout
}

#[test]
fn a_receipt_whose_sampling_never_committed_states_no_position() {
    let rollout = rollout_with_uncommitted_close(
        "Spine close accepted.\nClosed: 1.1 only child\nNow in: 1 (root)",
    );
    let withdrawn = (
        "output".to_string(),
        "Spine close was not saved. The active branch did not change.".to_string(),
    );
    let (mut resumed, installed) = replay(&rollout);
    assert_eq!(installed.projection.cursor.to_string(), "1.1");
    let first = rendered(&installed.context.items);
    assert_eq!(first.last(), Some(&withdrawn));
    assert!(!first.contains(&("output".to_string(), "Spine open accepted.".to_string())));

    // The withdrawn text is what every later request and every later resume sees.
    let (_, continued) = run_control(&mut resumed, "retry", close_with("closed for real"));
    assert_eq!(continued.projection.cursor.to_string(), "1");
    let mut extended = rollout;
    let (mut resumed, _) = replay(&extended);
    let attempt = resumed.begin_sampling().expect("begin");
    extended.push(
        resumed
            .sampling_started_rollout_item(&attempt, &[])
            .expect("started"),
    );
    let answer: ResponseItemEnvelope = message("assistant", "still in the child").into();
    resumed
        .observe_response_items(std::slice::from_ref(&answer))
        .expect("answer");
    extended.push(RolloutItem::ResponseItem(answer));
    let commit = resumed.prepare_canonical_sampling(attempt).expect("commit");
    extended.push(commit.rollout_item());
    let live = resumed.install_canonical_sampling(commit).expect("install");
    let (_, replayed) = replay(&extended);
    assert!(rendered(&live.context.items).contains(&withdrawn));
    assert_eq!(replayed.context.items, live.context.items);
}

#[test]
fn older_sessions_keep_their_receipts_and_gain_goals_on_resume() {
    let rollout = rollout_with_uncommitted_close("Spine close accepted.");
    let (mut resumed, installed) = replay(&rollout);
    assert_eq!(
        rendered(&installed.context.items).last(),
        Some(&("output".to_string(), "Spine close accepted.".to_string()))
    );
    let (receipt, closed) = run_control(&mut resumed, "close-now", close_with("done"));
    assert_eq!(
        receipt,
        "Spine close accepted.\nClosed: 1.1 only child\nNow in: 1 (root)"
    );
    assert!(rendered(&closed.context.items).contains(&(
        "developer".to_string(),
        "<spine_memory node_id=\"1.1\" goal=\"only child\">\ndone\n</spine_memory>".to_string()
    )));
}

#[test]
fn an_aborted_live_sampling_withdraws_its_receipt() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(&[message("user", "request").into()])
        .expect("user");
    run_control(&mut coordinator, "a", open_goal("child"));
    let attempt = begin_sampling_for_test(&mut coordinator).expect("begin");
    coordinator
        .observe_response_items(&control_source(
            "lost",
            "close",
            "Spine close accepted.\nClosed: 1.1 child\nNow in: 1 (root)",
        ))
        .expect("source");
    coordinator.abort_sampling(&attempt).expect("abort");
    let context = coordinator
        .observe_response_items(&[message("user", "go on").into()])
        .expect("next input");
    let rendered = rendered(&context.items);
    assert!(rendered.contains(&(
        "output".to_string(),
        "Spine close was not saved. The active branch did not change.".to_string()
    )));
    assert!(
        !rendered
            .iter()
            .any(|(_, text)| text.starts_with("Spine open accepted."))
    );
}

#[test]
fn memory_kept_by_compaction_is_not_numbered_as_a_user_message() {
    let mut coordinator = coordinator();
    coordinator
        .observe_response_items(&[message("user", "request").into()])
        .expect("user");
    run_control(&mut coordinator, "a", open_goal("child"));
    let (_, closed) = run_control(&mut coordinator, "b", close_with("done"));
    let replacement = closed
        .context
        .items
        .iter()
        .filter(|item| matches!(item.item, ResponseItem::Message { .. }))
        .cloned()
        .collect::<Vec<_>>();
    let prepared = coordinator.prepare_compact(&replacement).expect("prepare");
    coordinator.install_compact(prepared);
    let (receipt, opened) = run_control(&mut coordinator, "c", open_goal("after"));
    assert_eq!(receipt, "Spine open accepted.\nNow in: 2.1 after");
    assert!(rendered(&opened.context.items).contains(&(
        "developer".to_string(),
        "<spine_memory node_id=\"1.1\" goal=\"child\">\ndone\n</spine_memory>".to_string()
    )));
}

/// A session whose every reply also thinks, talks and runs a shell command.
struct BusySession {
    live: CodexSpineCoordinator,
    rollout: Vec<RolloutItem>,
    context: Vec<ResponseItemEnvelope>,
}

impl BusySession {
    fn start() -> Self {
        let mut live = coordinator();
        let user = ResponseItemEnvelope::from(message("user", "request"));
        let context = live
            .observe_response_items(std::slice::from_ref(&user))
            .expect("user")
            .items;
        Self {
            live,
            rollout: vec![RolloutItem::ResponseItem(user)],
            context,
        }
    }

    fn reasoning(name: &str) -> ResponseItemEnvelope {
        ResponseItem::Reasoning {
            id: Some(ResponseItemId::from_server(format!("{name}-thought"))),
            summary: vec![ReasoningItemReasoningSummary::SummaryText {
                text: format!("{name} thought"),
            }],
            content: Some(Vec::new()),
            encrypted_content: Some("ciphertext".to_string()),
            internal_chat_message_metadata_passthrough: None,
        }
        .into()
    }

    fn reply(&mut self, name: &str, operation: Option<SpineOperationFact>) {
        self.run(name, operation, true);
    }

    /// A reply that only thinks and calls its control.
    fn lone_reply(&mut self, name: &str, operation: SpineOperationFact) {
        self.run(name, Some(operation), false);
    }

    /// Runs one reply as a turn of its own and checks that a cold resume shows
    /// the model the same and knows the turn.
    fn run(&mut self, name: &str, operation: Option<SpineOperationFact>, busy: bool) {
        let attempt = self.live.begin_sampling().expect("begin");
        self.rollout.push(
            self.live
                .sampling_started_rollout_item(&attempt, &[])
                .expect("started"),
        );
        let [shell, shell_output] =
            native_tool_source(&format!("{name}-shell"), "shell", "{}", "shell output");
        let mut source = vec![
            Self::reasoning(name),
            message("assistant", &format!("{name} says")).into(),
            shell,
        ];
        if let Some(operation) = &operation {
            let (tool, tool_name) = control_tool(operation);
            let receipt = self.live.control_receipt(tool, operation).expect("receipt");
            self.live.register_execution(name).expect("register");
            self.live
                .stage_execution(
                    name,
                    ExecutionOrigin::Direct {
                        execution_ref: name.to_string(),
                    },
                    operation.clone(),
                )
                .expect("stage");
            let [call, output] = control_source(name, tool_name, &receipt);
            source.extend([call, shell_output, output]);
        } else {
            source.push(shell_output);
        }
        if !busy {
            let shell = format!("{name}-shell");
            source.retain(|item| match &item.item {
                ResponseItem::Message { .. } => false,
                ResponseItem::FunctionCall { call_id, .. } => *call_id != shell,
                ResponseItem::FunctionCallOutput { call_id, .. } => {
                    call_id.as_deref() != Some(shell.as_str())
                }
                _ => true,
            });
        }
        for item in &mut source {
            item.item.set_turn_id_if_missing(name);
        }
        self.live.observe_response_items(&source).expect("source");
        if operation.is_some() {
            self.live.finish_execution(name, true).expect("finish");
        }
        self.rollout
            .extend(source.into_iter().map(RolloutItem::ResponseItem));
        let commit = self
            .live
            .prepare_canonical_sampling(attempt)
            .expect("commit");
        self.rollout.push(commit.rollout_item());
        self.context = self
            .live
            .install_canonical_sampling(commit)
            .expect("install")
            .context
            .items;
        let (resumed, replayed) = replay(&self.rollout);
        assert_eq!(replayed.context.items, self.context);
        assert_eq!(self.live.latest_turn_id(), Some(name));
        assert_eq!(resumed.latest_turn_id(), Some(name));
    }

    /// Every item in order, in short form.
    fn outline(&self) -> Vec<String> {
        self.context
            .iter()
            .map(|item| match &item.item {
                ResponseItem::Reasoning { id, .. } => id.as_ref().expect("id").to_string(),
                ResponseItem::FunctionCall { call_id, .. } => format!("call {call_id}"),
                ResponseItem::FunctionCallOutput { call_id, .. } => {
                    format!("output {}", call_id.as_deref().expect("call id"))
                }
                _ => rendered(std::slice::from_ref(item)).remove(0).1,
            })
            .collect()
    }

    fn occurrences(&self, text: &str) -> usize {
        self.context
            .iter()
            .map(|item| {
                let item = serde_json::to_string(&item.item).expect("serialize item");
                item.matches(text).count()
            })
            .sum()
    }
}

fn next_with(memory: &str, goal: &str) -> SpineOperationFact {
    SpineOperationFact::Next {
        closed_memory: memory.to_string(),
        next_summary: goal.to_string(),
    }
}

#[test]
fn a_settled_control_leaves_its_marker_and_the_rest_of_its_reply() {
    let task = |parent: &str| {
        format!(
            "Keep this task to this one goal. What you do from here belongs to it until you finish it; then your conclusion takes the place of that work and returns to {parent}. If a piece turns out to have a goal of its own, open a task for it inside this one. When this goal is met, move on to the next task beside it, or close it and go back to {parent}."
        )
    };
    let marker = |id: &str, text: &str| format!("<spine_node id=\"{id}\">\n{text}\n</spine_node>");
    let node_prompt = SpineConfig::v1()
        .with_feature(Feature::Jit)
        .expect("JIT config")
        .node_prompt()
        .expect("bundled node prompt")
        .trim()
        .to_string();
    let rest = |name: &str| {
        [
            format!("{name} says"),
            format!("call {name}-shell"),
            format!("output {name}-shell"),
        ]
    };
    let mut session = BusySession::start();

    session.reply("one", Some(open_goal("Finish the login flow")));
    let outer = marker(
        "1.1",
        &format!(
            "You are now in task 1.1: Finish the login flow\nIt is directly under the root. {}\n{node_prompt}",
            task("the root")
        ),
    );
    let mut expected = vec!["[U1]\nrequest".to_string(), outer];
    expected.extend(rest("one"));
    assert_eq!(session.outline(), expected);

    session.reply("two", Some(open_goal("Find the cause.")));
    let parent = expected.clone();
    expected.push(marker(
        "1.1.1",
        &format!(
            "You are now in task 1.1.1: Find the cause.\nIt is part of 1.1: Finish the login flow. {}\n{node_prompt}",
            task("1.1")
        ),
    ));
    expected.extend(rest("two"));
    assert_eq!(session.outline(), expected);

    session.reply(
        "three",
        Some(next_with("cause found", "Fix the \"error\" <now>")),
    );
    let mut expected = parent.clone();
    expected.push(
        "<spine_memory node_id=\"1.1.1\" goal=\"Find the cause.\">\ncause found\n</spine_memory>"
            .to_string(),
    );
    let after_first = expected.clone();
    expected.push(marker(
        "1.1.2",
        &format!(
            "You are now in task 1.1.2: Fix the \"error\" <now>\nIt is part of 1.1: Finish the login flow. {}\n{node_prompt}",
            task("1.1")
        ),
    ));
    expected.extend(rest("three"));
    assert_eq!(session.outline(), expected);

    // The marker comes before everything else the reply left.
    session.reply("four", Some(close_with("error fixed")));
    let mut expected = after_first;
    expected.extend([
        "<spine_memory node_id=\"1.1.2\" goal=\"Fix the &quot;error&quot; &lt;now&gt;\">\nerror fixed\n</spine_memory>".to_string(),
        marker(
            "1.1",
            "You are back in task 1.1: Finish the login flow\n1.1.2 is finished, and its conclusion is above. Continue with what this goal still needs. If a piece has a goal of its own, open another task for it here. Once the goal is met, move on to the next task beside it, or close it.",
        ),
        "four says".to_string(),
        "call four-shell".to_string(),
        "output four-shell".to_string(),
    ]);
    assert_eq!(session.outline(), expected);

    // The parent's own return marker folds away with the parent.
    session.reply("five", Some(close_with("login works")));
    assert_eq!(
        session.outline(),
        [
            "[U1]\nrequest",
            "<spine_memory node_id=\"1.1.1\" goal=\"Find the cause.\">\ncause found\n</spine_memory>",
            "<spine_memory node_id=\"1.1.2\" goal=\"Fix the &quot;error&quot; &lt;now&gt;\">\nerror fixed\n</spine_memory>",
            "<spine_memory node_id=\"1.1\" goal=\"Finish the login flow\">\nlogin works\n</spine_memory>",
            "<spine_node id=\"1\">\nYou are back at the root. 1.1 is finished, and its conclusion is above.\n</spine_node>",
            "five says",
            "call five-shell",
            "output five-shell",
        ]
    );
}

#[test]
fn each_conclusion_appears_once_and_the_context_only_grows_between_controls() {
    let mut session = BusySession::start();
    let steps = [
        ("a", Some(open_goal("outer"))),
        ("b", None),
        ("c", Some(open_goal("first"))),
        ("d", None),
        ("e", Some(next_with("conclusion-one", "second"))),
        ("f", Some(next_with("conclusion-two", "third"))),
        ("g", None),
        ("h", Some(open_goal("deep"))),
        ("i", Some(close_with("conclusion-deep"))),
        ("j", None),
        ("k", Some(close_with("conclusion-three"))),
        ("l", Some(close_with("conclusion-outer"))),
        ("m", None),
        ("n", Some(open_goal("later"))),
    ];
    let mut conclusions = Vec::new();
    for (name, operation) in steps {
        let before = session.context.clone();
        let closed = match &operation {
            Some(
                SpineOperationFact::Close { memory: closed }
                | SpineOperationFact::Next {
                    closed_memory: closed,
                    ..
                },
            ) => Some(closed.clone()),
            _ => None,
        };
        let cursor = session.live.runtime.projection().cursor.to_string();
        session.reply(name, operation);
        // Nothing before the node that closed may change; otherwise nothing at all.
        let kept = if closed.is_some() {
            let start = format!("<spine_node id=\"{cursor}\">\nYou are now in");
            before
                .iter()
                .position(|item| {
                    rendered(std::slice::from_ref(item))
                        .iter()
                        .any(|(_, text)| text.starts_with(&start))
                })
                .expect("marker of the closed node")
        } else {
            before.len()
        };
        assert_eq!(&session.context[..kept], &before[..kept], "after {name}");
        conclusions.extend(closed);
        for conclusion in &conclusions {
            assert_eq!(
                session.occurrences(conclusion),
                1,
                "{conclusion} after {name}"
            );
        }
    }
    assert_eq!(conclusions.len(), 5);
}

#[test]
fn a_lone_control_leaves_only_its_marker_and_keeps_its_turn() {
    let mut session = BusySession::start();
    session.lone_reply("a", open_goal("child"));
    assert_eq!(session.context.len(), 2);
    session.reply("b", None);
    session.lone_reply("c", close_with("conclusion-child"));
    assert_eq!(session.context.len(), 3);
    assert_eq!(
        session.outline().last().map(String::as_str),
        Some(
            "<spine_node id=\"1\">\nYou are back at the root. 1.1 is finished, and its conclusion is above.\n</spine_node>"
        )
    );
}

#[test]
fn a_rejected_control_stays_beside_a_settled_one() {
    let mut live = coordinator();
    live.observe_response_items(&[message("user", "request").into()])
        .expect("user");
    let mut source =
        control_source("good", "open", "Spine open accepted.\nNow in: 1.1 child").to_vec();
    source.extend(control_source(
        "late",
        "close",
        "already has a validated Spine control",
    ));
    let installed = install_operation_source(&mut live, "good", open_goal("child"), &source);
    let kept = installed
        .context
        .items
        .iter()
        .filter_map(|item| match &item.item {
            ResponseItem::FunctionCall { call_id, .. } => Some(call_id.as_str()),
            ResponseItem::FunctionCallOutput { call_id, .. } => call_id.as_deref(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(kept, ["late", "late"]);
}

#[test]
fn compaction_starts_clean_after_settled_controls() {
    let mut session = BusySession::start();
    session.reply("a", Some(open_goal("child")));
    session.reply("b", Some(close_with("conclusion-child")));
    let replacement = session
        .context
        .iter()
        .filter(|item| {
            crate::context::is_spine_memory_message(&item.item)
                || matches!(&item.item, ResponseItem::Message { role, .. } if role == "user")
        })
        .cloned()
        .collect::<Vec<_>>();
    let prepared = session
        .live
        .prepare_compact(&replacement)
        .expect("prepare compact");
    session.live.install_compact(prepared);
    session.rollout.push(RolloutItem::Compacted(Box::new(
        codex_history::CompactedItem {
            message: String::new(),
            replacement_history: Some(replacement),
            guardian_history: None,
            retained_context: None,
            mcp_resource_origins: None,
            window_number: None,
            first_window_id: None,
            previous_window_id: None,
            window_id: None,
            compaction_response_id: None,
            latest_token_usage_record: None,
            resume_metadata: None,
        },
    )));
    session.reply("c", Some(open_goal("after")));
    session.reply("d", Some(close_with("conclusion-after")));
    for conclusion in ["conclusion-child", "conclusion-after"] {
        assert_eq!(session.occurrences(conclusion), 1);
    }
    assert!(session.outline().contains(
        &"<spine_node id=\"2\">\nYou are back at the root. 2.1 is finished, and its conclusion is above.\n</spine_node>".to_string()
    ));
}
