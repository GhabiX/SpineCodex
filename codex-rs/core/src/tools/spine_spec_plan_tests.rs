use super::*;
use codex_protocol::config_types::ModeKind;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn spine_tools_follow_feature_mode_and_source_boundaries() {
    let disabled = probe(|turn| set_spine_features(turn, &[])).await;
    disabled.assert_visible_lacks(&[spine_core::host::SPINE_NAMESPACE]);
    assert!(
        disabled
            .registered_names
            .iter()
            .all(|name| !name.starts_with("spine."))
    );
    assert_eq!(disabled.spine_owned_spec, None);

    let feature_off_same_name = probe_with(
        |_| {},
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "dynamic",
                spine_core::host::SPINE_NAMESPACE,
                "unrelated",
                ToolExposure::Direct,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;
    assert_eq!(
        feature_off_same_name.namespace_function_names(spine_core::host::SPINE_NAMESPACE),
        ["unrelated"]
    );
    assert_eq!(feature_off_same_name.spine_owned_spec, None);

    let enabled = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
    })
    .await;
    assert_eq!(
        enabled.namespace_function_names(spine_core::host::SPINE_NAMESPACE),
        ["close", "next", "open", "spawn"]
    );
    assert!(enabled.spine_owned_spec.is_some());
    for name in enabled.namespace_function_names(spine_core::host::SPINE_NAMESPACE) {
        assert_eq!(
            enabled.exposure(
                &ToolName::namespaced(spine_core::host::SPINE_NAMESPACE, name.as_str()).to_string()
            ),
            ToolExposure::DirectModelOnly
        );
    }

    let plan = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
        crate::session::tests::update_turn_settings_for_test(turn, |settings| {
            crate::session::tests::update_selected_settings_for_test(settings, |selected| {
                selected.collaboration_mode.mode = ModeKind::Plan;
            });
        });
    })
    .await;
    plan.assert_visible_lacks(&[spine_core::host::SPINE_NAMESPACE]);
    assert!(
        plan.registered_names
            .iter()
            .all(|name| !name.starts_with("spine."))
    );
    assert_eq!(plan.spine_owned_spec, None);

    let guardian = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
        // A source marker alone is not the reviewer security boundary. Exercise
        // the actual reviewer configuration and session SDK resolution instead.
        let mut config = crate::guardian::test_host::build_guardian_review_session_config(
            (*turn.config).clone(),
            /*live_network_config*/ None,
            &turn.model_info().slug,
            /*reasoning_effort*/ None,
            codex_protocol::config_types::ReasoningSummary::default(),
            /*personality*/ None,
            codex_prompts::ResolvedModelMessages::bundled(),
            /*deny_threshold_basis_points*/ None,
            crate::guardian_review::ReviewRetrieval::ConversationHistory,
        )
        .expect("Guardian configuration");
        crate::spine::config::restore_sampling_config(
            &mut config,
            &codex_history::InitialHistory::New,
        )
        .expect("Guardian session initialization");
        turn.config = Arc::new(config);
        turn.session_source =
            SessionSource::Internal(codex_protocol::protocol::InternalSessionSource::Guardian);
    })
    .await;
    guardian.assert_visible_lacks(&[spine_core::host::SPINE_NAMESPACE]);
    assert!(
        guardian
            .registered_names
            .iter()
            .all(|name| !name.starts_with("spine."))
    );
}

#[tokio::test]
async fn oversized_spine_namespace_is_not_rejected_by_a_runtime_byte_gate() {
    let description = "x".repeat(4 * 1024);
    let source = format!(
        r#"schema_version = 1
[prompt]
jit = "jit"
node = "node"
spawn_explicit_request_only = "explicit"
spawn_proactive = "proactive"
[tools.open]
description = "{description}"
[tools.close]
description = "{description}"
[tools.next]
description = "{description}"
[tools.spawn]
description = "{description}"
"#
    );
    let plan = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
        let spine_config = spine_core::host::SpineConfig::parse_toml(&source)
            .unwrap()
            .with_features([
                spine_core::host::Feature::Jit,
                spine_core::host::Feature::Spawn,
            ])
            .unwrap();
        let mut config = (*turn.config).clone();
        config.spine = crate::config::SpineConfiguration::from_sdk(spine_config).unwrap();
        turn.config = Arc::new(config);
    })
    .await;

    let Some(ToolSpec::Namespace(namespace)) = plan.spine_owned_spec else {
        panic!("expected an oversized Spine namespace");
    };
    let wire_bytes = serde_json::to_vec(&ToolSpec::Namespace(namespace))
        .unwrap()
        .len();
    assert!(wire_bytes > spine_core::host::MAX_MODEL_VISIBLE_ITEM_TOKENS);
}

#[tokio::test]
async fn spine_spawn_schema_uses_effective_child_capacity() {
    fn spawn_description(plan: &ToolPlanProbe) -> &str {
        let ToolSpec::Namespace(namespace) = plan.visible_spec(spine_core::host::SPINE_NAMESPACE)
        else {
            panic!("expected Spine namespace");
        };
        let Some(ResponsesApiNamespaceTool::Function(spawn)) =
            namespace.tools.iter().find(|tool| {
                matches!(
                    tool,
                    ResponsesApiNamespaceTool::Function(tool) if tool.name == "spawn"
                )
            })
        else {
            panic!("expected spine.spawn");
        };
        &spawn.description
    }

    let configured = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
        update_config(turn, |config| {
            config.spine_spawn.max_concurrent_threads_per_session = 6;
            config.multi_agent_v2.max_concurrent_threads_per_session = 17;
        });
    })
    .await;
    assert!(
        spawn_description(&configured)
            .ends_with("The tasks array must contain at least 2 and at most 5 task assignments.")
    );

    let insufficient = probe(|turn| {
        set_spine_features(turn, &[Feature::SpineJit, Feature::SpineSpawn]);
        update_config(turn, |config| {
            config.spine_spawn.max_concurrent_threads_per_session = 2;
        });
    })
    .await;
    assert!(
        !insufficient
            .namespace_function_names(spine_core::host::SPINE_NAMESPACE)
            .contains(&"spawn".to_string())
    );
}
