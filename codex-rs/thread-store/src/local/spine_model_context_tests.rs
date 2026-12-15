use super::*;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::TokenCountEvent;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn complete_history_revision_tracks_the_loaded_snapshot() {
    for history_mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
        let home = TempDir::new().expect("temp dir");
        let uuid = Uuid::from_u128(/*v*/ 1010);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
        let path = write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T13-00-09",
            uuid,
            history_mode,
        )
        .expect("write session file");
        let expected_revision = crate::local::history_revision::read(&path)
            .await
            .expect("stored revision");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let complete = store
            .load_complete_history(LoadThreadHistoryParams {
                thread_id,
                include_archived: false,
            })
            .await
            .expect("load complete history");
        let context = store
            .load_latest_model_context(LoadThreadHistoryParams {
                thread_id,
                include_archived: false,
            })
            .await
            .expect("load model context");
        assert_eq!(complete.revision, Some(expected_revision));
        assert_eq!(complete.revision, context.revision);
        assert_eq!(
            serde_json::to_value(complete.items).expect("serialize complete history"),
            serde_json::to_value(context.items).expect("serialize model context")
        );
    }
}

#[tokio::test]
async fn complete_history_preserves_decimal_rate_limits_and_security_scores() {
    for history_mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
        let home = TempDir::new().expect("temp dir");
        let uuid = Uuid::from_u128(/*v*/ 1009);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
        let path = write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T13-00-08",
            uuid,
            history_mode,
        )
        .expect("write session file");
        let mut expected = std::fs::read_to_string(&path)
            .expect("read fixture")
            .lines()
            .skip(1)
            .map(|line| {
                codex_rollout::parse_rollout_line(line)
                    .expect("parse initial fixture")
                    .item
            })
            .collect::<Vec<_>>();
        let appended = vec![
            turn_started("decimal-turn"),
            RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
                info: None,
                rate_limits: Some(RateLimitSnapshot {
                    limit_id: None,
                    limit_name: None,
                    normal_model_slug: None,
                    primary: Some(RateLimitWindow {
                        used_percent: 12.5,
                        window_minutes: Some(60),
                        resets_at: None,
                    }),
                    secondary: None,
                    credits: None,
                    individual_limit: None,
                    spend_control_reached: None,
                    plan_type: None,
                    rate_limit_reached_type: None,
                }),
            })),
            RolloutItem::SecurityRiskScore(codex_protocol::security_risk::SecurityRiskScore {
                scores: [("low".to_string(), 0.125), ("high".to_string(), 0.875)].into(),
                call_id: Some("tool-call".to_string()),
                action: Some(serde_json::from_str(
                    r#"{"duration":0.25,"wide_positive":18446744073709551616,"wide_negative":-9223372036854775809}"#,
                ).expect("parse opaque action")),
                sampled_at: None,
            }),
            RolloutItem::EventMsg(EventMsg::ExitedReviewMode(
                codex_protocol::protocol::ExitedReviewModeEvent {
                    turn_id: Some("decimal-turn".into()),
                    item_id: Some("review-item".into()),
                    review_output: Some(serde_json::from_value(serde_json::json!({
                        "findings": [{
                            "title": "A finding", "body": "Body", "confidence_score": 0.125,
                            "priority": 1,
                            "code_location": {"absolute_file_path": "/tmp/example.rs", "line_range": {"start": 1, "end": 2}}
                        }],
                        "overall_correctness": "incorrect", "overall_explanation": "A review",
                        "overall_confidence_score": 0.875
                    })).expect("decode review fixture")),
                }
            )),
            RolloutItem::SpineTransition(codex_history::SpineTransitionItem {
                version: 1,
                payload: serde_json::from_str(
                    r#"{"positive":18446744073709551616,"negative":-9223372036854775809}"#,
                ).expect("parse opaque transition"),
            }),
            RolloutItem::SpineSamplingStarted(codex_history::SpineSamplingStartedItem {
                version: 1,
                payload: serde_json::from_str(
                    r#"{"positive":18446744073709551616,"negative":-9223372036854775809}"#,
                ).expect("parse opaque sampling"),
                sdk_config: None,
                replay_seed: None,
            }),
            turn_complete("decimal-turn"),
        ];
        append_items(path.as_path(), appended.clone());
        expected.extend(appended);
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let history = store
            .load_complete_history(LoadThreadHistoryParams {
                thread_id,
                include_archived: false,
            })
            .await
            .expect("load complete history");
        let actual = history.items.into_iter().skip(1).collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_value(actual).expect("serialize loaded history"),
            serde_json::to_value(expected).expect("serialize expected history"),
            "history mode: {history_mode:?}"
        );
    }
}

#[tokio::test]
async fn complete_history_skips_rejected_rollout_records() {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::from_u128(/*v*/ 1008);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
    let path = write_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-07",
        uuid,
        [turn_started("before-rejected-record")],
    );
    append_rejected_token_count(path.as_path());
    append_items(path.as_path(), [turn_complete("after-rejected-record")]);

    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let history = store
        .load_complete_history(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await
        .expect("load complete history");

    let event_items = history
        .items
        .into_iter()
        .filter(|item| {
            matches!(
                item.event_msg(),
                Some(EventMsg::TurnStarted(_) | EventMsg::TurnComplete(_))
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_value(event_items).expect("serialize loaded event items"),
        serde_json::to_value(vec![
            turn_started("before-rejected-record"),
            turn_complete("after-rejected-record")
        ])
        .expect("serialize expected event items")
    );
}

fn append_rejected_token_count(path: &Path) {
    let line = RolloutLine {
        timestamp: "2025-01-03T13:00:01Z".to_string(),
        ordinal: None,
        item: RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
            info: None,
            rate_limits: Some(RateLimitSnapshot {
                limit_id: None,
                limit_name: None,
                normal_model_slug: None,
                primary: Some(RateLimitWindow {
                    used_percent: 42.0,
                    window_minutes: Some(60),
                    resets_at: Some(1_735_918_801),
                }),
                secondary: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                plan_type: None,
                rate_limit_reached_type: None,
            }),
        })),
    };
    let mut value = serde_json::to_value(line).expect("serialize rejected rollout line");
    value["payload"]["rate_limits"]["primary"]["used_percent"] = serde_json::json!({"value": 42.0});
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open session file");
    writeln!(file, "{value}").expect("append rejected rollout line");
}
