//! Read the Spine lineage needed for replay and for a fork at a sampling boundary.
//! A bounded model-context scan alone cannot recover all Spine transitions.

use super::rollout_lineage::RolloutLineage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use codex_history::RolloutItem;
use codex_history::RolloutLine;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::SessionMetaLine;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Seek;
use std::io::SeekFrom;
use std::sync::Arc;

pub(super) async fn load_complete_history_from_lineage(
    lineage: RolloutLineage,
    session_meta: SessionMetaLine,
) -> ThreadStoreResult<Vec<RolloutItem>> {
    let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        load_complete_history_from_lineage_blocking(&lineage, session_meta, || stop.is_closed())
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to join complete lineage scan: {err}"),
    })?;
    drop(keep_running);
    result
}

fn load_complete_history_from_lineage_blocking(
    lineage: &RolloutLineage,
    session_meta: SessionMetaLine,
    is_cancelled: impl Fn() -> bool,
) -> ThreadStoreResult<Vec<RolloutItem>> {
    let mut items = vec![RolloutItem::SessionMeta(Box::new(session_meta))];
    for segment in lineage.segments() {
        let mut file = lineage
            .reads
            .open(&segment.rollout_path, &is_cancelled)
            .map_err(|err| ThreadStoreError::Internal {
                message: format!(
                    "failed to open complete lineage {}: {err}",
                    segment.rollout_path.display()
                ),
            })?;
        let end_byte_offset = match segment.end {
            Some(end) => end.end_byte_offset,
            None => file
                .seek(SeekFrom::End(0))
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!(
                        "failed to read complete lineage metadata {}: {err}",
                        segment.rollout_path.display()
                    ),
                })?,
        };
        file.rewind().map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to rewind complete lineage {}: {err}",
                segment.rollout_path.display()
            ),
        })?;
        let mut reader = BufReader::new(file);
        let mut byte_offset = 0_u64;
        let mut line = String::new();
        while byte_offset < end_byte_offset {
            let line_start_byte_offset = byte_offset;
            line.clear();
            let bytes_read =
                reader
                    .read_line(&mut line)
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!(
                            "failed to read complete lineage {}: {err}",
                            segment.rollout_path.display()
                        ),
                    })?;
            if bytes_read == 0 {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "complete lineage cutoff exceeds rollout {}",
                        segment.rollout_path.display()
                    ),
                });
            }
            byte_offset = byte_offset
                .checked_add(
                    u64::try_from(bytes_read).map_err(|_| ThreadStoreError::Internal {
                        message: "complete lineage record length overflow".to_string(),
                    })?,
                )
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: "complete lineage byte offset overflow".to_string(),
                })?;
            if byte_offset > end_byte_offset {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "complete lineage cutoff is not a record boundary in {}",
                        segment.rollout_path.display()
                    ),
                });
            }
            if line.trim().is_empty() {
                continue;
            }
            let record = match codex_rollout::parse_rollout_line(line.trim_end()) {
                Ok(record) => record,
                Err(err) => {
                    tracing::warn!(
                        rollout_path = %segment.rollout_path.display(),
                        line_start_byte_offset,
                        line_end_byte_offset = byte_offset,
                        error = %err,
                        "skipping rejected complete lineage record"
                    );
                    continue;
                }
            };
            if matches!(&record.item, RolloutItem::SessionMeta(_)) {
                continue;
            }
            match record.ordinal {
                Some(ordinal) => {
                    if ordinal < segment.start_ordinal() {
                        continue;
                    }
                    if segment
                        .end
                        .is_some_and(|end| ordinal >= end.end_ordinal_exclusive)
                    {
                        return Err(ThreadStoreError::InvalidRequest {
                            message: format!(
                                "complete lineage ordinal exceeds inherited history in {}",
                                segment.rollout_path.display()
                            ),
                        });
                    }
                }
                None if segment.end.is_some() || segment.start_ordinal() > 1 => {
                    return Err(ThreadStoreError::InvalidRequest {
                        message: format!(
                            "paginated complete lineage record in {} is missing an ordinal",
                            segment.rollout_path.display()
                        ),
                    });
                }
                None => {}
            }
            items.push(record.item);
        }
    }
    Ok(items)
}

#[derive(Debug)]
pub(super) struct SpineSamplingBoundary {
    pub(super) position: HistoryPosition,
    pub(super) complete_history: Arc<Vec<RolloutItem>>,
}

pub(super) async fn find_spine_sampling_boundary(
    lineage: &RolloutLineage,
) -> ThreadStoreResult<SpineSamplingBoundary> {
    let source_path = lineage
        .segments()
        .last()
        .map(|segment| segment.rollout_path.as_path())
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "fork lineage has no source segment".to_string(),
        })?;
    let session_meta = codex_rollout::read_session_meta_line(source_path)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to read sampling-boundary metadata {}: {err}",
                source_path.display()
            ),
        })?;
    let lineage = lineage.clone();
    let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        find_spine_sampling_boundary_blocking(&lineage, session_meta, || stop.is_closed())
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to join sampling-boundary scan: {err}"),
    })?;
    drop(keep_running);
    result
}

fn find_spine_sampling_boundary_blocking(
    lineage: &RolloutLineage,
    session_meta: SessionMetaLine,
    is_cancelled: impl Fn() -> bool,
) -> ThreadStoreResult<SpineSamplingBoundary> {
    let mut complete_history = vec![RolloutItem::SessionMeta(Box::new(session_meta))];
    let mut open_sampling = None;
    for segment in lineage.segments() {
        let mut file = lineage
            .reads
            .open(&segment.rollout_path, &is_cancelled)
            .map_err(|err| ThreadStoreError::Internal {
                message: format!(
                    "failed to open sampling-boundary rollout {}: {err}",
                    segment.rollout_path.display()
                ),
            })?;
        let end_byte_offset = match segment.end {
            Some(end) => end.end_byte_offset,
            None => file
                .seek(SeekFrom::End(0))
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!(
                        "failed to read sampling-boundary rollout metadata {}: {err}",
                        segment.rollout_path.display()
                    ),
                })?,
        };
        file.rewind().map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to rewind sampling-boundary rollout {}: {err}",
                segment.rollout_path.display()
            ),
        })?;
        let mut reader = BufReader::new(file);
        let mut byte_offset = 0_u64;
        let mut line = String::new();
        while byte_offset < end_byte_offset {
            line.clear();
            let bytes_read =
                reader
                    .read_line(&mut line)
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!(
                            "failed to read sampling-boundary rollout {}: {err}",
                            segment.rollout_path.display()
                        ),
                    })?;
            if bytes_read == 0 {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "sampling-boundary cutoff exceeds rollout {}",
                        segment.rollout_path.display()
                    ),
                });
            }
            byte_offset = byte_offset
                .checked_add(
                    u64::try_from(bytes_read).map_err(|_| ThreadStoreError::Internal {
                        message: "sampling-boundary line length overflow".to_string(),
                    })?,
                )
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: "sampling-boundary byte offset overflow".to_string(),
                })?;
            if byte_offset > end_byte_offset {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "sampling-boundary cutoff is not a record boundary in {}",
                        segment.rollout_path.display()
                    ),
                });
            }
            if line.trim().is_empty() {
                continue;
            }
            let record: RolloutLine = serde_json::from_str(line.trim_end())
                .and_then(codex_rollout::decode_rollout_line)
                .map_err(|err| ThreadStoreError::InvalidRequest {
                    message: format!(
                        "invalid sampling-boundary record in {}: {err}",
                        segment.rollout_path.display()
                    ),
                })?;
            let ordinal = record
                .ordinal
                .ok_or_else(|| ThreadStoreError::InvalidRequest {
                    message: format!(
                        "paginated sampling-boundary record in {} is missing an ordinal",
                        segment.rollout_path.display()
                    ),
                })?;
            if ordinal < segment.start_ordinal() {
                continue;
            }
            if segment
                .end
                .is_some_and(|end| ordinal >= end.end_ordinal_exclusive)
            {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!(
                        "sampling-boundary ordinal exceeds inherited source history in {}",
                        segment.rollout_path.display()
                    ),
                });
            }
            let spine_record = match &record.item {
                RolloutItem::SpineSamplingStarted(_) => Some(true),
                RolloutItem::SpineTransition(_) => Some(false),
                _ => None,
            };
            complete_history.push(record.item);
            match spine_record {
                Some(true) => {
                    open_sampling = Some((
                        HistoryPosition {
                            thread_id: segment.rollout_id(),
                            end_ordinal_exclusive: ordinal.checked_add(1).ok_or_else(|| {
                                ThreadStoreError::Internal {
                                    message: "sampling-boundary ordinal overflow".to_string(),
                                }
                            })?,
                            end_byte_offset: byte_offset,
                        },
                        complete_history.len(),
                    ));
                }
                Some(false) => open_sampling = None,
                None => {}
            }
        }
    }

    let Some((position, item_count)) = open_sampling else {
        return Err(ThreadStoreError::InvalidRequest {
            message: "source history has no uncommitted Spine sampling boundary".to_string(),
        });
    };
    complete_history.truncate(item_count);
    Ok(SpineSamplingBoundary {
        position,
        complete_history: Arc::new(complete_history),
    })
}

#[cfg(test)]
#[path = "paginated_fork_tests.rs"]
mod tests;
