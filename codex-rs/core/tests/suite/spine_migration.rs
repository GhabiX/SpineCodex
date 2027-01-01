//! Cold replay of historical Spine archives and current native provider metadata.
use anyhow::Context;
use anyhow::Result;
use codex_features::Feature;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::spine_tree::SpineSpawnOutcome;
use codex_protocol::spine_tree::SpineTreeNodeKind;
use codex_protocol::spine_tree::SpineTreeNodeSnapshot;
use codex_protocol::spine_tree::SpineTreeNodeStatus;
use codex_protocol::spine_tree::SpineTreeUpdateEvent;
use core_test_support::responses;
use core_test_support::test_codex::spine_test_codex;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_metadata_survives_spine_open_persistence_and_cold_resume() -> Result<()> {
    let server = responses::start_mock_server().await;
    let mut commentary =
        responses::ev_assistant_message("metadata-message", "metadata-before-open");
    commentary["item"]["phase"] = json!("commentary");
    commentary["item"]["status"] = json!("completed");
    commentary["item"]["encrypted_content"] = json!("encrypted-message");
    commentary["item"]["content"][0]["annotations"] = json!([{
        "type": "url_citation", "url": "https://example.test/source",
        "title": "Source", "start_index": 0, "end_index": 1
    }]);
    commentary["item"]["content"][0]["logprobs"] = json!([{
        "token": "metadata", "logprob": -0.25, "bytes": [109], "top_logprobs": []
    }]);
    let mut call = responses::ev_function_call_with_namespace(
        "metadata-open",
        "spine",
        "open",
        r#"{"summary":"metadata scope"}"#,
    );
    call["item"]["status"] = json!("completed");
    call["item"]["encrypted_content"] = json!("encrypted-open");
    let expected =
        responses::strip_response_item_ids_from_json(json!([commentary["item"], call["item"]]));
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("metadata-first"),
                commentary,
                call,
                responses::ev_completed("metadata-first"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("metadata-answer", "Opened."),
                responses::ev_completed("metadata-answer"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("metadata-resumed", "Continued."),
                responses::ev_completed("metadata-resumed"),
            ]),
        ],
    )
    .await;
    let mut builder = spine_test_codex()
        .with_model("gpt-5.4")
        .with_model_info_override("gpt-5.4", |model| model.use_responses_lite = true)
        .with_config(|config| {
            config
                .features
                .enable(Feature::OutputTokenReplay)
                .expect("enable token replay");
        });
    let test = builder.build_with_auto_env(&server).await?;
    test.submit_turn("Open a scope without dropping sampled metadata.")
        .await?;
    let rollout_path = test.codex.rollout_path().context("rollout path")?;
    let resumed = builder.restart_with_auto_env(&server, &test).await?;
    resumed
        .submit_turn("Continue the scope after cold resume.")
        .await?;

    let selected = |items: &Value| -> Value {
        json!(
            items
                .as_array()
                .expect("input items")
                .iter()
                .filter(|item| {
                    item["content"][0]["text"] == "metadata-before-open"
                        || item["call_id"] == "metadata-open" && item["type"] == "function_call"
                })
                .cloned()
                .collect::<Vec<_>>()
        )
    };
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in [&requests[1], &requests[2]] {
        let body = request.body_json();
        assert_eq!(
            responses::strip_metadata_from_json(responses::strip_response_item_ids_from_json(
                selected(&body["input"])
            )),
            json!([expected[0]]),
            "the settled call stays in the rollout only"
        );
        assert!(request.body_contains_text("<spine_node"));
    }
    let records = std::fs::read_to_string(rollout_path)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let stored = json!(
        records
            .iter()
            .filter(|record| record["type"] == "response_item")
            .map(|record| record["payload"].clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        responses::strip_metadata_from_json(responses::strip_response_item_ids_from_json(
            selected(&stored)
        )),
        expected,
    );
    resumed.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_v033_sampling_archive_preserves_branch_and_continues() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("legacy-resumed"),
            responses::ev_assistant_message("legacy-answer", "Continued the historical branch."),
            responses::ev_completed("legacy-resumed"),
        ]),
    )
    .await;
    let home = Arc::new(tempfile::tempdir()?);
    let (rollout, _) = prepare_rollout("tests/fixtures/spine/rollout-v033.jsonl", home.path())?;
    let test = spine_test_codex()
        .with_model("gpt-5.4")
        .resume(&server, home, rollout)
        .await?;
    test.submit_turn("Continue the preserved legacy migration branch.")
        .await?;
    let request = response.single_request().body_json().to_string();
    assert!(
        request.contains("Preserve this historical user request"),
        "{request}"
    );
    assert!(request.contains("legacy migration branch"), "{request}");
    assert!(
        request.contains("Continue the preserved legacy migration branch."),
        "{request}"
    );
    assert!(request.contains("<spine_node"), "{request}");
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_v060_closed_replaces_private_detail_with_memory() -> Result<()> {
    let resumed = cold_resume_v060("closed", "V060_RESUME_CLOSED").await?;
    assert_eq!(resumed.tree.active_node_id, "1");
    let closed = tree_node(&resumed.tree, "1.1");
    assert_eq!(closed.parent_id.as_deref(), Some("1"));
    assert_eq!(closed.status, SpineTreeNodeStatus::Closed);
    assert_eq!(closed.memory_summary.as_deref(), Some("V060_CLOSED_MEMORY"));
    memory_position(&resumed.input, "1.1", "V060_CLOSED_MEMORY");
    unique_message_position(&resumed.input, "V060_CLOSED_PARENT_ANSWER");
    assert_private_detail_excluded(&resumed.input, "V060_CLOSED_LOCAL_DETAIL");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_v060_nested_replays_sibling_scope() -> Result<()> {
    let resumed = cold_resume_v060("nested", "V060_RESUME_NESTED").await?;
    assert_eq!(resumed.tree.active_node_id, "1.1.2");
    let outer = tree_node(&resumed.tree, "1.1");
    assert_eq!(outer.parent_id.as_deref(), Some("1"));
    assert_eq!(outer.status, SpineTreeNodeStatus::Opened);
    let first = tree_node(&resumed.tree, "1.1.1");
    let second = tree_node(&resumed.tree, "1.1.2");
    assert_eq!(first.parent_id.as_deref(), Some(outer.node_id.as_str()));
    assert_eq!(second.parent_id.as_deref(), Some(outer.node_id.as_str()));
    assert_eq!(first.status, SpineTreeNodeStatus::Closed);
    assert_eq!(second.status, SpineTreeNodeStatus::Live);
    assert_eq!(
        first.memory_summary.as_deref(),
        Some("V060_NESTED_INNER_MEMORY")
    );
    unique_message_position(&resumed.input, "V060_NESTED_PARENT_DETAIL");
    memory_position(&resumed.input, "1.1.1", "V060_NESTED_INNER_MEMORY");
    unique_message_position(&resumed.input, "V060_NESTED_ACTIVE_DETAIL");
    assert_private_detail_excluded(&resumed.input, "V060_NESTED_DISCARDED_DETAIL");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_v060_spawn_preserves_ordered_memories_and_child_lineage() -> Result<()> {
    let resumed = cold_resume_v060("spawn", "V060_RESUME_SPAWN").await?;
    assert_eq!(resumed.tree.active_node_id, "1");
    let check_child = |node_id, assignment, memory| -> Result<_> {
        let node = tree_node(&resumed.tree, node_id);
        assert_eq!(node.parent_id.as_deref(), Some("1"));
        assert_eq!(node.status, SpineTreeNodeStatus::Closed);
        assert_eq!(node.spawn_outcome, Some(SpineSpawnOutcome::Completed));
        assert_eq!(node.memory_summary.as_deref(), Some(memory));
        let assignment_position = unique_message_position(&resumed.input, assignment);
        let memory_position = memory_position(&resumed.input, node_id, memory);
        let evidence_tag = format!("<spine_spawn_evidence node_id=\"{node_id}\">");
        let evidence = provider_message_texts(&resumed.input)
            .nth(assignment_position)
            .and_then(|text| text.strip_prefix(&evidence_tag))
            .and_then(|text| text.strip_suffix("</spine_spawn_evidence>"))
            .with_context(|| format!("missing spawn evidence for node {node_id}"))?;
        let evidence: Value = serde_json::from_str(evidence)?;
        assert_eq!(evidence["outcome"], "completed");
        assert!(
            evidence["prompt"]
                .as_str()
                .is_some_and(|text| text.contains(assignment))
        );
        let child_id = ThreadId::from_string(
            evidence["execution_ref"]
                .as_str()
                .context("spawn child thread ID")?,
        )?;
        Ok((assignment_position, memory_position, child_id))
    };
    let (left_assignment, left_memory, left_id) = check_child(
        "1.1",
        "V060_SPAWN_LEFT_ASSIGNMENT",
        "V060_SPAWN_LEFT_MEMORY",
    )?;
    let (right_assignment, right_memory, right_id) = check_child(
        "1.2",
        "V060_SPAWN_RIGHT_ASSIGNMENT",
        "V060_SPAWN_RIGHT_MEMORY",
    )?;
    assert!(
        left_assignment < right_assignment,
        "spawn assignments changed order"
    );
    assert!(left_memory < right_memory, "spawn memories changed order");
    assert_ne!(left_id, right_id);
    let child_ids = [left_id, right_id];
    assert_eq!(resumed.archived_spawn_children, child_ids);
    assert_eq!(resumed.tree.settled_spawn_thread_ids, child_ids);
    unique_message_position(&resumed.input, "V060_SPAWN_PARENT_ANSWER");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_resume_v060_compact_uses_latest_epoch_summary() -> Result<()> {
    let resumed = cold_resume_v060("compact", "V060_RESUME_COMPACT").await?;
    assert_eq!(resumed.tree.active_node_id, "2");
    let old_epoch = tree_node(&resumed.tree, "1");
    let current_epoch = tree_node(&resumed.tree, "2");
    assert_eq!(old_epoch.kind, SpineTreeNodeKind::RootEpoch);
    assert_eq!(current_epoch.kind, SpineTreeNodeKind::RootEpoch);
    assert_eq!(old_epoch.status, SpineTreeNodeStatus::Compacted);
    assert_eq!(current_epoch.status, SpineTreeNodeStatus::Live);
    unique_message_position(&resumed.input, "V060_COMPACT_MEMORY");
    assert_private_detail_excluded(&resumed.input, "V060_COMPACT_PREVIOUS_ASSISTANT_DETAIL");
    Ok(())
}

struct ResumedArchive {
    tree: SpineTreeUpdateEvent,
    input: Vec<Value>,
    archived_spawn_children: Vec<ThreadId>,
}

async fn cold_resume_v060(case: &str, prompt: &str) -> Result<ResumedArchive> {
    const ANSWER: &str = "V060_COLD_RESUMED";
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("v060-resumed"),
            responses::ev_assistant_message("v060-answer", ANSWER),
            responses::ev_completed("v060-resumed"),
        ]),
    )
    .await;
    let home = Arc::new(tempfile::tempdir()?);
    let resource = format!("tests/fixtures/spine/v060/{case}.jsonl");
    let (rollout, records) = prepare_rollout(&resource, home.path())?;
    let archived_thread_id = ThreadId::from_string(
        records
            .iter()
            .find(|record| record["type"] == "session_meta")
            .and_then(|record| record["payload"]["id"].as_str())
            .context("fixture thread ID")?,
    )?;
    let archived_spawn_children = records
        .iter()
        .rev()
        .find(|record| {
            record["type"] == "event_msg" && record["payload"]["type"] == "spine_tree_update"
        })
        .and_then(|record| record["payload"].get("settledSpawnThreadIds"))
        .map(|ids| serde_json::from_value(ids.clone()))
        .transpose()?
        .unwrap_or_default();
    let mut builder = spine_test_codex().with_model("gpt-5.4");
    if case == "spawn" {
        builder = builder.with_spine_spawn();
    }
    let test = builder.resume(&server, home, rollout.clone()).await?;
    assert_eq!(test.session_configured.thread_id, archived_thread_id);
    let tree = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::SpineTreeUpdate(tree) => Some(tree.clone()),
        _ => None,
    })
    .await;
    assert!(response.requests().is_empty());
    test.submit_turn(prompt).await?;
    let input = response.single_request().input();
    unique_message_position(&input, prompt);
    test.codex.shutdown_and_wait().await?;
    let continued = std::fs::read_to_string(rollout)?
        .lines()
        .skip(records.len())
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let continued_messages = continued
        .into_iter()
        .filter(|record| {
            record["type"] == "response_item" && record["payload"]["role"] == "assistant"
        })
        .map(|mut record| record["payload"].take())
        .collect::<Vec<_>>();
    unique_message_position(&continued_messages, ANSWER);
    Ok(ResumedArchive {
        tree,
        input,
        archived_spawn_children,
    })
}

fn prepare_rollout(resource: &str, home: &Path) -> Result<(PathBuf, Vec<Value>)> {
    let rollout = home.join("historical-rollout.jsonl");
    let fixture = std::fs::read_to_string(codex_utils_cargo_bin::find_resource!(resource)?)?;
    let mut records = fixture
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    // Rebase host metadata while preserving sampled input, including its historical paths.
    for record in &mut records {
        if matches!(
            record["type"].as_str(),
            Some("session_meta" | "turn_context")
        ) {
            let payload = &mut record["payload"];
            payload["cwd"] = json!(home);
            for key in ["workspace_roots", "runtime_workspace_roots"] {
                if payload[key].is_array() {
                    payload[key] = json!([home]);
                }
            }
        }
    }
    let archive = records
        .iter()
        .map(serde_json::to_string)
        .collect::<serde_json::Result<Vec<_>>>()?
        .join("\n");
    std::fs::write(&rollout, format!("{archive}\n"))?;
    Ok((rollout, records))
}

fn tree_node<'a>(tree: &'a SpineTreeUpdateEvent, node_id: &str) -> &'a SpineTreeNodeSnapshot {
    tree.nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .unwrap_or_else(|| panic!("missing node {node_id} in {tree:?}"))
}

fn provider_message_texts(input: &[Value]) -> impl Iterator<Item = &str> {
    input
        .iter()
        .filter(|item| item["type"] == "message")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|part| part["text"].as_str())
}

fn unique_message_position(input: &[Value], marker: &str) -> usize {
    let mut positions = provider_message_texts(input)
        .enumerate()
        .flat_map(|(position, text)| text.matches(marker).map(move |_| position));
    let position = positions
        .next()
        .unwrap_or_else(|| panic!("missing message marker {marker}"));
    assert_eq!(positions.next(), None, "duplicate message marker {marker}");
    position
}

fn memory_position(input: &[Value], node_id: &str, marker: &str) -> usize {
    let position = unique_message_position(input, marker);
    let tag = format!("<spine_memory node_id=\"{node_id}\" goal=\"");
    assert!(
        provider_message_texts(input)
            .nth(position)
            .is_some_and(|text| text.starts_with(&tag)),
        "expected {marker} in memory for node {node_id}"
    );
    position
}

fn assert_private_detail_excluded(input: &[Value], marker: &str) {
    assert!(
        !json!(input).to_string().contains(marker),
        "provider input leaked {marker}"
    );
}
