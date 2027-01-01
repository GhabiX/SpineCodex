use anyhow::Context;
use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::spine_test_codex;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

fn write_first_spine_open_blocking_post_hook(home: &std::path::Path) -> Result<()> {
    let script_path = home.join("post_tool_use_spine_open.py");
    let log_path = home.join("post_tool_use_spine_open.jsonl");
    let script = format!(
        r#"import json
from pathlib import Path
import sys

log_path = Path(r"{log_path}")
payload = json.load(sys.stdin)
invocation_index = 0
if log_path.exists():
    invocation_index = len(log_path.read_text(encoding="utf-8").splitlines())
with log_path.open("a", encoding="utf-8") as handle:
    handle.write(json.dumps(payload) + "\n")
if invocation_index == 0:
    print(json.dumps({{"decision": "block", "reason": "first open blocked by test hook"}}))
"#,
        log_path = log_path.display(),
    );
    let hooks = serde_json::json!({
        "hooks": {
            "PostToolUse": [{
                "matcher": "^spineopen$",
                "hooks": [{
                    "type": "command",
                    "command": format!("python3 {}", script_path.display()),
                }]
            }]
        }
    });
    std::fs::write(&script_path, script).context("write Spine PostToolUse hook script")?;
    std::fs::write(home.join("hooks.json"), hooks.to_string())
        .context("write Spine PostToolUse hook config")?;
    Ok(())
}

fn has_namespaced_tool(tools: &[Value], namespace: &str, tool_name: &str) -> bool {
    tools.iter().any(|tool| {
        tool.get("type").and_then(Value::as_str) == Some("namespace")
            && tool.get("name").and_then(Value::as_str) == Some(namespace)
            && tool["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| tool.get("name").and_then(Value::as_str) == Some(tool_name))
            })
    })
}

fn additional_tools(body: &Value) -> Result<Vec<Value>> {
    let input = body["input"]
        .as_array()
        .context("Responses request input should be an array")?;
    let tools = input
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .flat_map(|item| item["tools"].as_array().into_iter().flatten().cloned())
        .collect::<Vec<_>>();
    if tools.is_empty() {
        anyhow::bail!("Responses request should contain additional_tools");
    }
    Ok(tools)
}

#[test_case::test_case("removed")]
#[test_case::test_case("malformed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_uses_saved_spine_tools_after_external_config_changes(
    source_change: &str,
) -> Result<()> {
    let source_dir = tempfile::tempdir()?;
    let source = source_dir.path().join("spine.toml");
    std::fs::write(
        &source,
        "[tools.open]\ndescription = 'original saved description'\n",
    )?;
    let mutable_source = source.clone();
    let mut builder = spine_test_codex()
        .with_model("gpt-5.4")
        .with_model_info_override("gpt-5.4", |model| model.use_responses_lite = true)
        .with_pre_build_hook(move |home| {
            let config_path = home.join("config.toml");
            let config = format!("spine_config_file = {}\n", json!(source));
            std::fs::write(config_path, config).expect("configure SDK source before ConfigBuilder");
        });
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("snapshot-first"),
            responses::ev_assistant_message("answer-first", "Saved."),
            responses::ev_completed("snapshot-first"),
        ]),
    )
    .await;
    let test = builder.build_with_auto_env(&server).await?;
    test.submit_turn("capture the SDK configuration").await?;
    let expected_tools =
        additional_tools(&first.single_request().body_json()).context("initial sampling tools")?;
    assert!(serde_json::to_string(&expected_tools)?.contains("original saved description"));

    match source_change {
        "removed" => std::fs::remove_file(&mutable_source)?,
        "malformed" => std::fs::write(&mutable_source, "[not valid TOML")?,
        _ => unreachable!("fixture source mutation"),
    }
    builder = builder.with_model_info_override("gpt-5.4", |model| model.use_responses_lite = true);
    let resumed = builder.restart(&server, &test).await?;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("snapshot-resumed"),
            responses::ev_assistant_message("answer-resumed", "Restored."),
            responses::ev_completed("snapshot-resumed"),
        ]),
    )
    .await;
    resumed
        .submit_turn("continue with the saved SDK configuration")
        .await?;
    assert_eq!(
        additional_tools(&second.single_request().body_json()).context("resumed sampling tools")?,
        expected_tools
    );
    Ok(())
}

/// The texts that tell the model which node it is in.
fn markers(request: &responses::ResponsesRequest) -> Vec<String> {
    request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("<spine_node "))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_spine_controls_admit_only_the_first_valid_native_ordinal() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-direct-ordinal"),
                responses::ev_function_call_with_namespace(
                    "direct-open-first",
                    "spine",
                    "open",
                    r#"{"summary":"first child"}"#,
                ),
                responses::ev_function_call_with_namespace(
                    "direct-open-second",
                    "spine",
                    "open",
                    r#"{"summary":"second child"}"#,
                ),
                responses::ev_completed("resp-direct-ordinal"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-direct-ordinal", "done"),
                responses::ev_completed("resp-direct-ordinal-followup"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .build(&server)
        .await?;

    test.submit_turn("run two direct Spine controls").await?;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1].body_contains_text("direct-open-first"));
    assert_eq!(markers(&requests[1]).len(), 1);
    assert!(markers(&requests[1])[0].contains("You are now in task 1.1: first child\n"));
    let second = requests[1]
        .function_call_output_text("direct-open-second")
        .expect("second direct control output");
    assert!(second.contains("already has a validated Spine control"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_spine_controls_skip_runtime_invalid_earlier_call() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-direct-invalid-first"),
                responses::ev_function_call_with_namespace(
                    "direct-close-root",
                    "spine",
                    "close",
                    r#"{"memory":"root cannot close"}"#,
                ),
                responses::ev_function_call_with_namespace(
                    "direct-open-after-invalid",
                    "spine",
                    "open",
                    r#"{"summary":"valid child"}"#,
                ),
                responses::ev_completed("resp-direct-invalid-first"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-direct-invalid-first", "done"),
                responses::ev_completed("resp-direct-invalid-first-followup"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .build(&server)
        .await?;

    test.submit_turn("skip invalid direct Spine control")
        .await?;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    let close_root = requests[1]
        .function_call_output_text("direct-close-root")
        .context("invalid root close output")?;
    assert!(close_root.contains("no open Spine node is available to close"));
    assert!(!requests[1].body_contains_text("direct-open-after-invalid"));
    assert_eq!(markers(&requests[1]).len(), 1);
    assert!(markers(&requests[1])[0].contains("You are now in task 1.1: valid child\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_spine_control_post_hook_failure_releases_next_ordinal() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-direct-post-hook"),
                responses::ev_function_call_with_namespace(
                    "direct-open-blocked",
                    "spine",
                    "open",
                    r#"{"summary":"blocked child"}"#,
                ),
                responses::ev_function_call_with_namespace(
                    "direct-open-after-hook",
                    "spine",
                    "open",
                    r#"{"summary":"hook survivor"}"#,
                ),
                responses::ev_completed("resp-direct-post-hook"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-direct-post-hook", "done"),
                responses::ev_completed("resp-direct-post-hook-followup"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .with_pre_build_hook(|home| {
            write_first_spine_open_blocking_post_hook(home)
                .expect("write blocking Spine PostToolUse hook fixture");
        })
        .with_config(trust_discovered_hooks)
        .build(&server)
        .await?;

    test.submit_turn("run direct Spine controls through a blocking post hook")
        .await?;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .function_call_output_text("direct-open-blocked")
            .as_deref(),
        Some("first open blocked by test hook")
    );
    assert!(!requests[1].body_contains_text("direct-open-after-hook"));
    assert_eq!(markers(&requests[1]).len(), 1);
    assert!(markers(&requests[1])[0].contains("You are now in task 1.1: hook survivor\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_resumes_with_child_results_and_configured_node_prompt() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const NODE_PROMPT: &str = "test parent node instructions";
    let server = responses::start_mock_server().await;
    let step = |id: &str, name: &str, args: Value| {
        responses::sse(vec![
            responses::ev_response_created(id),
            responses::ev_function_call_with_namespace(id, "spine", name, &args.to_string()),
            responses::ev_completed(id),
        ])
    };
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            step("parent", "open", json!({"goal": "Fix billing"})),
            step("child", "open", json!({"goal": "Verify billing"})),
            step("return", "close", json!({"memory": "Both checks passed"})),
            responses::sse(vec![
                responses::ev_assistant_message("answer", "Done."),
                responses::ev_completed("done"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model| model.use_responses_lite = true)
        .with_pre_build_hook(|home| {
            let source = home.join("spine.toml");
            std::fs::write(&source, format!("[prompt]\nnode = '{NODE_PROMPT}'\n"))
                .expect("write node prompt");
            std::fs::write(
                home.join("config.toml"),
                format!("spine_config_file = {}\n", json!(source)),
            )
            .expect("configure Spine prompt source");
        })
        .build(&server)
        .await?;
    test.submit_turn("Fix billing and run both checks.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    let resumed = &requests[3];
    let nodes = markers(resumed);
    assert_eq!(nodes.len(), 2);
    let parent = &nodes[0];
    assert!(parent.contains("You are now in task 1.1: Fix billing\n"));
    assert!(resumed.message_input_texts("developer").iter().any(|text| {
        text == "<spine_memory node_id=\"1.1.1\" goal=\"Verify billing\">\nBoth checks passed\n</spine_memory>"
    }));
    assert!(nodes[1].contains("You are back in task 1.1: Fix billing\n1.1.1 is finished"));
    assert!(!nodes[1].contains(NODE_PROMPT));
    // Each reply was a lone control, so each request ends with the marker it left.
    for (request, position) in requests[1..].iter().zip([
        "You are now in task 1.1: ",
        "You are now in task 1.1.1: ",
        "You are back in task 1.1: ",
    ]) {
        let input = request.input();
        let last = input.last().expect("input")["content"][0]["text"].to_string();
        assert!(last.contains(position), "{last}");
        assert!(request.inputs_of_type("function_call").is_empty());
    }
    let (first, second) = (requests[1].input(), requests[2].input());
    assert_eq!(&second[..first.len()], first.as_slice());
    assert_eq!(
        resumed
            .body_json()
            .to_string()
            .matches("Both checks passed")
            .count(),
        1
    );
    assert!(parent.contains(NODE_PROMPT));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampling_source_is_projected_once_in_order() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("sampling-source-open"),
                responses::ev_function_call_with_namespace(
                    "sampling-source-open-call",
                    "spine",
                    "open",
                    r#"{"summary":"sampling source child"}"#,
                ),
                responses::ev_completed("sampling-source-open"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("sampling-source-tools"),
                responses::ev_reasoning_item(
                    "sampling-source-reasoning",
                    &["sampling source reasoning"],
                    &[],
                ),
                responses::ev_function_call(
                    "sampling-source-first-call",
                    "shell_command",
                    &serde_json::json!({"command": "echo sampling-source-first"}).to_string(),
                ),
                responses::ev_function_call(
                    "sampling-source-second-call",
                    "shell_command",
                    &serde_json::json!({"command": "echo sampling-source-second"}).to_string(),
                ),
                responses::ev_completed("sampling-source-tools"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("sampling-source-close"),
                responses::ev_function_call_with_namespace(
                    "sampling-source-close-call",
                    "spine",
                    "close",
                    r#"{"memory":"sampling source complete"}"#,
                ),
                responses::ev_completed("sampling-source-close"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("sampling-source-done"),
                responses::ev_completed("sampling-source-done"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .build(&server)
        .await?;

    test.submit_turn("project one complete sampling source")
        .await?;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 4);
    let close_input = requests[2].input();
    let reasoning_index = close_input
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
        .context("missing leading reasoning item")?;
    let first_call_index = close_input
        .iter()
        .position(|item| {
            item.get("call_id").and_then(Value::as_str) == Some("sampling-source-first-call")
        })
        .context("missing first tool request")?;
    let second_call_index = close_input
        .iter()
        .position(|item| {
            item.get("call_id").and_then(Value::as_str) == Some("sampling-source-second-call")
        })
        .context("missing second tool request")?;
    let first_output_index = close_input
        .iter()
        .position(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                && item.get("call_id").and_then(Value::as_str) == Some("sampling-source-first-call")
        })
        .context("missing first tool output")?;
    let second_output_index = close_input
        .iter()
        .position(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                && item.get("call_id").and_then(Value::as_str)
                    == Some("sampling-source-second-call")
        })
        .context("missing second tool output")?;
    assert_eq!(
        [
            reasoning_index,
            first_call_index,
            second_call_index,
            first_output_index,
            second_output_index,
        ],
        [
            reasoning_index,
            reasoning_index + 1,
            reasoning_index + 2,
            reasoning_index + 3,
            reasoning_index + 4,
        ]
    );

    let rendered = serde_json::to_string(&requests[3].input())?;
    assert!(rendered.contains("sampling source complete"));
    assert!(!rendered.contains("sampling-source-close-call"));
    assert!(!rendered.contains("sampling-source-reasoning"));
    assert!(!rendered.contains("sampling-source-first-call"));
    assert!(!rendered.contains("sampling-source-second-call"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_position_holds_beside_other_calls_and_a_rejected_control() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let plan = |call_id: &str| {
        responses::ev_function_call(
            call_id,
            "update_plan",
            &json!({"plan": [{"step": call_id, "status": "pending"}]}).to_string(),
        )
    };
    let control = |call_id: &str, name: &str, args: Value| {
        responses::ev_function_call_with_namespace(call_id, "spine", name, &args.to_string())
    };
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("open"),
                control("open", "open", json!({"goal": "Read \"a\" & <b>"})),
                responses::ev_completed("open"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("mixed"),
                plan("plan-before"),
                control("close", "close", json!({"memory": "read both"})),
                plan("plan-after"),
                control("late-open", "open", json!({"goal": "too soon"})),
                responses::ev_completed("mixed"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("answer", "Done."),
                responses::ev_completed("done"),
            ]),
        ],
    )
    .await;
    let test = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model| model.use_responses_lite = true)
        .with_config(|config| config.update_plan_enabled = true)
        .build(&server)
        .await?;
    test.submit_turn("read both files").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let output = |call_id: &str| requests[2].function_call_output_text(call_id);
    assert_eq!(output("close"), None);
    assert_eq!(
        markers(&requests[2]),
        [
            "<spine_node id=\"1\">\nYou are back at the root. 1.1 is finished, and its conclusion is above.\n</spine_node>"
        ]
    );
    for call_id in ["plan-before", "plan-after"] {
        assert_eq!(output(call_id).as_deref(), Some("Plan updated"));
    }
    let rejected = output("late-open").context("rejected open output")?;
    assert!(rejected.contains("already has a validated Spine control"));
    assert!(!rejected.contains("Now in"));
    assert!(requests[2].message_input_texts("developer").iter().any(|text| {
        text == "<spine_memory node_id=\"1.1\" goal=\"Read &quot;a&quot; &amp; &lt;b&gt;\">\nread both\n</spine_memory>"
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampling_retry_preserves_input_and_commits_only_the_successful_attempt() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let failed_stream = responses::sse(vec![responses::ev_response_created(
        "sampling-retry-failed",
    )]);
    let successful_stream = responses::sse(vec![
        responses::ev_response_created("sampling-retry-success"),
        responses::ev_assistant_message("sampling-retry-message", "retry complete"),
        responses::ev_completed("sampling-retry-success"),
    ]);
    let (server, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: failed_stream,
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: successful_stream,
        }],
    ])
    .await;
    let mut builder = spine_test_codex().with_config(|config| {
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.stream_max_retries = Some(1);
        config.model_provider.supports_websockets = false;
    });
    let test = builder.build_with_streaming_server(&server).await?;

    test.submit_turn("retry this exact Spine sampling input")
        .await?;

    let requests = server.requests().await;
    assert_eq!(requests.len(), 2, "expected one normal stream retry");
    let request_bodies = requests
        .iter()
        .map(|body| serde_json::from_slice::<Value>(body))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(
        request_bodies[0]["input"], request_bodies[1]["input"],
        "the retry must preserve the first attempt input exactly"
    );
    assert!(
        !request_bodies[1]
            .to_string()
            .contains("sampling-retry-failed")
    );

    test.codex.flush_rollout().await?;
    let rollout_path = test.codex.rollout_path().context("rollout path")?;
    let rollout = std::fs::read_to_string(&rollout_path)
        .with_context(|| format!("read rollout {}", rollout_path.display()))?;
    let items = rollout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).and_then(codex_rollout::decode_rollout_line))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|line| line.item)
        .collect::<Vec<_>>();
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, RolloutItem::SpineSamplingStarted(_)))
            .count(),
        2,
        "each admitted sampling attempt must be durable"
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, RolloutItem::SpineTransition(_)))
            .count(),
        1,
        "the empty failed attempt must not publish a canonical transition"
    );

    server.shutdown().await;
    Ok(())
}

#[test_case::test_matrix([false, true], [false, true])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spine_tools_remain_native_and_unique(
    code_mode: bool,
    incremental_tools: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        (0..3)
            .map(|index| {
                let id = format!("resp-tools-{index}");
                responses::sse(vec![
                    responses::ev_response_created(&id),
                    responses::ev_completed(&id),
                ])
            })
            .collect(),
    )
    .await;
    let mut builder = spine_test_codex()
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::CodeMode, code_mode)
                .expect("configure CodeMode");
            config
                .features
                .set_enabled(Feature::IncrementalTools, incremental_tools)
                .expect("configure incremental tools");
        });
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("inspect Spine tools").await?;
    test.submit_turn("inspect Spine tools again").await?;
    builder = builder
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::CodeMode, code_mode)
                .expect("configure resumed CodeMode");
            config
                .features
                .set_enabled(Feature::IncrementalTools, incremental_tools)
                .expect("configure resumed incremental tools");
        });
    let resumed = builder.restart(&server, &test).await?;
    resumed.submit_turn("inspect resumed Spine tools").await?;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 3);
    for request in requests {
        let body = request.body_json();
        let tools = additional_tools(&body)?;
        for tool_name in ["open", "close", "next"] {
            assert!(has_namespaced_tool(&tools, "spine", tool_name));
        }
        let rendered_tools = serde_json::to_string(&tools)?;
        assert!(!rendered_tools.contains("spine__open"));
        assert!(!rendered_tools.contains("spine__close"));
        assert!(!rendered_tools.contains("spine__next"));

        let additional_items = body["input"]
            .as_array()
            .context("Responses request input should be an array")?
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
            .collect::<Vec<_>>();
        let spine_items = additional_items
            .iter()
            .copied()
            .filter(|item| {
                item["tools"].as_array().is_some_and(|tools| {
                    has_namespaced_tool(tools, spine_core::host::SPINE_NAMESPACE, "open")
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            spine_items.len(),
            1,
            "Spine declarations must not be duplicated in incremental history"
        );
        let spine_item = spine_items[0];
        assert_eq!(
            spine_item["tools"]
                .as_array()
                .context("Spine tool catalog")?
                .len(),
            1
        );
        assert!(
            serde_json::to_vec(&serde_json::json!({ "input": [spine_item] }))?.len()
                <= spine_core::host::MAX_MODEL_VISIBLE_PROVIDER_VALUE_BYTES
        );
    }
    Ok(())
}

#[test_case::test_case(false; "static_tools")]
#[test_case::test_case(true; "incremental_tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feature_off_same_named_namespace_stays_in_the_base_tools_item(
    incremental_tools: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-feature-off-same-name"),
            responses::ev_completed("resp-feature-off-same-name"),
        ]),
    )
    .await;
    let base_test = test_codex()
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::IncrementalTools, incremental_tools)
                .expect("configure incremental tools");
        })
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
        })
        .build_with_auto_env(&server)
        .await?;
    let dynamic_tool = DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
        name: spine_core::host::SPINE_NAMESPACE.to_string(),
        description: "Unrelated client-owned tools.".to_string(),
        tools: vec![DynamicToolNamespaceTool::Function(
            DynamicToolFunctionSpec {
                name: "unrelated".to_string(),
                description: "A non-Spine tool in a same-named namespace.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }),
                output_schema: None,
                defer_loading: false,
            },
        )],
    });
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![dynamic_tool],
            ..StartThreadOptions::new(base_test.config.clone())
        })
        .await?;
    let mut test = base_test;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;

    test.submit_turn("inspect unrelated same-named tools")
        .await?;

    let body = response_mock.single_request().body_json();
    let additional_items = body["input"]
        .as_array()
        .context("Responses request input should be an array")?
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .collect::<Vec<_>>();
    assert_eq!(additional_items.len(), 1);
    let tools = additional_items[0]["tools"]
        .as_array()
        .context("Base AdditionalTools item should contain tools")?;
    assert!(has_namespaced_tool(
        tools,
        spine_core::host::SPINE_NAMESPACE,
        "unrelated"
    ));
    Ok(())
}
