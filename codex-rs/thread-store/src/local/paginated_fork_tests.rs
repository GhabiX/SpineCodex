use std::fs;
use std::path::Path;
use std::path::PathBuf;

use codex_history::RolloutItem;
use codex_history::RolloutLine;
use codex_history::SpineSamplingStartedItem;
use codex_history::SpineTransitionItem;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::ThreadHistoryMode;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

use super::find_spine_sampling_boundary;
use crate::LoadThreadHistoryParams;
use crate::ThreadStore;
use crate::local::LocalThreadStore;
use crate::local::rollout_lineage::RolloutLineage;
use crate::local::test_support::test_config;

#[tokio::test]
async fn sampling_boundary_reads_compressed_offsets_and_honors_cancellation() {
    let home = TempDir::new().expect("temp dir");
    let thread_id = ThreadId::new();
    let path = write_rollout(
        home.path(),
        thread_id,
        None,
        0,
        vec![event_item(), sampling_started("compressed")],
    );
    let session_meta = codex_rollout::read_session_meta_line(&path)
        .await
        .expect("session metadata");
    let decoded = fs::read(&path).expect("rollout bytes");
    let compressed = zstd::stream::encode_all(decoded.as_slice(), 1).expect("compress");
    fs::write(path.with_extension("jsonl.zst"), compressed).expect("compressed rollout");
    fs::rename(&path, path.with_extension("original")).expect("retain plain fixture");
    let lineage = resolve_lineage(home.path(), thread_id, path).await;
    let selected = find_spine_sampling_boundary(&lineage)
        .await
        .expect("read compressed sampling boundary");
    assert_eq!(selected.position.end_byte_offset, decoded.len() as u64);
    assert_eq!(selected.position.end_ordinal_exclusive, 3);
    assert_eq!(selected.complete_history.len(), 3);

    let err = super::find_spine_sampling_boundary_blocking(&lineage, session_meta, || true)
        .expect_err("cancelled scan must fail rather than return partial history");
    assert!(err.to_string().contains("rollout read cancelled"));
}

#[tokio::test]
async fn sampling_boundary_preserves_decimal_rate_limits() {
    let home = TempDir::new().expect("temp dir");
    let thread_id = ThreadId::new();
    let rate_limits: RolloutItem = serde_json::from_value(json!({
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": null,
            "rate_limits": {
                "primary": {
                    "used_percent": 28.0,
                    "window_minutes": 10080,
                    "resets_at": 1789200718
                }
            }
        }
    }))
    .expect("rate limit event");
    let started = sampling_started("open");
    let path = write_rollout(
        home.path(),
        thread_id,
        /*history_base*/ None,
        /*session_meta_ordinal*/ 0,
        vec![rate_limits.clone(), started.clone()],
    );
    let expected_position = HistoryPosition {
        thread_id,
        end_ordinal_exclusive: 3,
        end_byte_offset: fs::metadata(&path).expect("rollout metadata").len(),
    };
    let session_meta = codex_rollout::read_session_meta_line(&path)
        .await
        .expect("session metadata");
    let lineage = resolve_lineage(home.path(), thread_id, path).await;

    let selected = find_spine_sampling_boundary(&lineage)
        .await
        .expect("select sampling boundary after rate limit event");

    assert_eq!(selected.position, expected_position);
    assert_eq!(
        serde_json::to_value(selected.complete_history.as_ref()).expect("selected history"),
        serde_json::to_value(vec![
            RolloutItem::SessionMeta(Box::new(session_meta)),
            rate_limits,
            started
        ])
        .expect("expected history")
    );
}

#[tokio::test]
async fn selects_latest_uncommitted_sampling_boundary_across_lineage() {
    let home = TempDir::new().expect("temp dir");
    let root_id = ThreadId::new();
    let child_id = ThreadId::new();
    let root_path = write_rollout(
        home.path(),
        root_id,
        /*history_base*/ None,
        0,
        vec![
            event_item(),
            sampling_started("committed"),
            event_item(),
            transition("committed"),
            event_item(),
        ],
    );
    let root_end = history_position(root_path.as_path(), root_id, 6);
    let child_path = write_rollout(
        home.path(),
        child_id,
        Some(root_end),
        6,
        vec![
            event_item(),
            sampling_started("open"),
            event_item(),
            event_item(),
        ],
    );
    let expected_position = history_position(child_path.as_path(), child_id, 9);
    let lineage = resolve_lineage(home.path(), child_id, child_path).await;

    let selected = find_spine_sampling_boundary(&lineage)
        .await
        .expect("select open sampling");

    assert_eq!(selected.position, expected_position);
    let serialized = serde_json::to_value(selected.complete_history.as_ref())
        .expect("serialize selected history");
    let selected_items = serialized.as_array().expect("history array");
    assert_eq!(selected_items.len(), 8);
    assert_eq!(
        selected_items.last().expect("sampling marker"),
        &serde_json::to_value(sampling_started("open")).expect("serialize marker")
    );
}

struct SamplingFork {
    root_path: PathBuf,
    child_id: ThreadId,
    sampling_position: HistoryPosition,
}

fn write_sampling_fork(home: &Path) -> SamplingFork {
    let root_id = ThreadId::new();
    let child_id = ThreadId::new();
    let root_path = write_rollout(
        home,
        root_id,
        /*history_base*/ None,
        0,
        vec![
            event_item(),
            sampling_started("ancestor-open"),
            event_item(),
            sampling_started("outside-frozen-prefix"),
        ],
    );
    let sampling_position = history_position(&root_path, root_id, 3);
    let root_end = history_position(&root_path, root_id, 4);
    write_rollout(
        home,
        child_id,
        Some(root_end),
        4,
        vec![event_item(), event_item()],
    );
    SamplingFork {
        root_path,
        child_id,
        sampling_position,
    }
}

fn archive_and_shorten_parent(home: &Path, path: &Path) {
    let archive = home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR);
    fs::create_dir_all(&archive).expect("create archive");
    fs::copy(
        path,
        archive.join(path.file_name().expect("rollout filename")),
    )
    .expect("archive complete parent");
    let full = fs::read_to_string(path).expect("read parent");
    let header = full.split_inclusive('\n').next().expect("session metadata");
    fs::write(path, header).expect("keep only the active session header");
}

#[tokio::test]
async fn selects_open_sampling_boundary_from_ancestor_segment() {
    let home = TempDir::new().expect("temp dir");
    let fork = write_sampling_fork(home.path());
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let lineage = store
        .resolve_rollout_lineage(fork.child_id, None)
        .await
        .expect("resolve active lineage");
    let selected = find_spine_sampling_boundary(&lineage)
        .await
        .expect("select inherited open sampling");

    assert_eq!(selected.position, fork.sampling_position);
    assert_eq!(selected.complete_history.len(), 3);
}

#[tokio::test]
async fn archived_parent_restores_sampling_after_lineage_resolution() {
    let home = TempDir::new().expect("temp dir");
    let fork = write_sampling_fork(home.path());
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let lineage = store
        .resolve_rollout_lineage(fork.child_id, None)
        .await
        .expect("resolve active lineage");
    archive_and_shorten_parent(home.path(), &fork.root_path);

    let sampling = lineage
        .read_with_fallback(&store, |lineage| async move {
            find_spine_sampling_boundary(&lineage).await
        })
        .await
        .expect("read archived sampling boundary");
    assert_eq!(sampling.position, fork.sampling_position);
    assert_eq!(sampling.complete_history.len(), 3);
}

#[tokio::test]
async fn archived_parent_restores_complete_history_up_to_the_frozen_prefix() {
    let home = TempDir::new().expect("temp dir");
    let fork = write_sampling_fork(home.path());
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let params = LoadThreadHistoryParams {
        thread_id: fork.child_id,
        include_archived: false,
    };
    let intact = store
        .load_complete_history(params.clone())
        .await
        .expect("read intact lineage");
    archive_and_shorten_parent(home.path(), &fork.root_path);

    let recovered = store
        .load_complete_history(params)
        .await
        .expect("read archived ancestor");
    assert_eq!(recovered.items.len(), 6);
    assert!(
        matches!(&recovered.items[2], RolloutItem::SpineSamplingStarted(item) if item.payload["label"] == "ancestor-open")
    );
    assert_eq!(
        serde_json::to_value(recovered.items).expect("serialize recovered history"),
        serde_json::to_value(intact.items).expect("serialize intact history")
    );
}

#[tokio::test]
async fn rejects_missing_or_committed_sampling_boundary() {
    let home = TempDir::new().expect("temp dir");
    for (case, items) in [
        ("missing", vec![event_item()]),
        (
            "committed",
            vec![sampling_started("started"), transition("finished")],
        ),
    ] {
        let thread_id = ThreadId::new();
        let path = write_rollout(home.path(), thread_id, /*history_base*/ None, 0, items);
        let lineage = resolve_lineage(home.path(), thread_id, path).await;

        let err = find_spine_sampling_boundary(&lineage)
            .await
            .expect_err(case);

        assert!(
            err.to_string()
                .contains("no uncommitted Spine sampling boundary"),
            "{case}: {err}"
        );
    }
}

async fn resolve_lineage(home: &Path, thread_id: ThreadId, path: PathBuf) -> RolloutLineage {
    LocalThreadStore::new(test_config(home), /*state_db*/ None)
        .resolve_rollout_lineage(thread_id, Some(path))
        .await
        .expect("resolve fixture lineage")
}

fn write_rollout(
    home: &Path,
    thread_id: ThreadId,
    history_base: Option<HistoryPosition>,
    session_meta_ordinal: u64,
    items: Vec<RolloutItem>,
) -> PathBuf {
    let day_dir = home.join("sessions/2026/08/07");
    fs::create_dir_all(&day_dir).expect("create sessions directory");
    let path = day_dir.join(format!("rollout-2026-08-07T00-00-00-{thread_id}.jsonl"));
    let session_meta = RolloutItem::SessionMeta(Box::new(SessionMetaLine {
        meta: SessionMeta {
            session_id: thread_id.into(),
            id: thread_id,
            history_mode: ThreadHistoryMode::Paginated,
            history_base,
            ..SessionMeta::default()
        },
        git: None,
    }));
    let lines = std::iter::once(session_meta)
        .chain(items)
        .enumerate()
        .map(|(offset, item)| {
            serde_json::to_string(&RolloutLine {
                timestamp: "2026-08-07T00:00:00Z".to_string(),
                ordinal: Some(
                    session_meta_ordinal
                        .checked_add(u64::try_from(offset).expect("fixture ordinal"))
                        .expect("fixture ordinal overflow"),
                ),
                item,
            })
            .expect("serialize rollout line")
        })
        .collect::<Vec<_>>();
    fs::write(path.as_path(), format!("{}\n", lines.join("\n"))).expect("write rollout");
    path
}

fn history_position(
    path: &Path,
    thread_id: ThreadId,
    end_ordinal_exclusive: u64,
) -> HistoryPosition {
    let contents = fs::read(path).expect("read rollout");
    let mut byte_offset = 0_u64;
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let record = codex_rollout::parse_rollout_line_bytes(line).expect("parse rollout line");
        if record.ordinal == Some(end_ordinal_exclusive) {
            break;
        }
        byte_offset = byte_offset
            .checked_add(u64::try_from(line.len()).expect("fixture line length"))
            .expect("fixture offset overflow");
    }
    HistoryPosition {
        thread_id,
        end_ordinal_exclusive,
        end_byte_offset: byte_offset,
    }
}

fn event_item() -> RolloutItem {
    RolloutItem::EventMsg(codex_protocol::protocol::EventMsg::ShutdownComplete)
}

fn sampling_started(label: &str) -> RolloutItem {
    RolloutItem::SpineSamplingStarted(SpineSamplingStartedItem {
        sdk_config: None,
        replay_seed: None,
        version: 1,
        payload: json!({ "label": label }),
    })
}

fn transition(label: &str) -> RolloutItem {
    RolloutItem::SpineTransition(SpineTransitionItem {
        version: 1,
        payload: json!({ "label": label }),
    })
}
