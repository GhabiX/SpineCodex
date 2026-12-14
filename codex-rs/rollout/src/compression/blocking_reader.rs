//! Runs a rollout scan on one blocking worker, with cancellation and one reader observation.
//! Consumers may stop early; canceled reads do not contribute an EOF, failure, or duration.

use std::io;
use std::io::BufRead;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use super::BlockingRolloutReader;
use super::ReadFailureSource;
use super::ReadMetrics;
use super::RolloutLineReaderInner;
use super::open_rollout_line_reader;

/// Opens a fresh reader and processes its lines on the shared blocking worker.
pub(crate) async fn read_rollout_lines<T, F>(path: &Path, read: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut dyn Iterator<Item = io::Result<String>>) -> io::Result<T> + Send + 'static,
{
    let reader = open_rollout_line_reader(path).await?;
    let mut stream: BlockingRolloutReader = match reader.inner {
        RolloutLineReaderInner::Plain(lines) => {
            // The fresh reader has no buffered data to preserve when converting the file.
            let file = lines.into_inner().into_inner().into_std().await;
            io::BufReader::new(Box::new(file))
        }
        RolloutLineReaderInner::Blocking(Some(stream)) => stream,
        RolloutLineReaderInner::Blocking(None) => {
            return Err(io::Error::other("compressed rollout reader is busy"));
        }
    };
    let lines = std::iter::from_fn(move || read_jsonl_line(&mut stream));
    scan_lines(lines, reader.metrics, read).await
}

fn read_jsonl_line(stream: &mut impl BufRead) -> Option<io::Result<String>> {
    let mut bytes = Vec::new();
    match stream.read_until(b'\n', &mut bytes) {
        Ok(0) => return None,
        Ok(_) => {}
        Err(err) => return Some(Err(err)),
    }

    let terminated = bytes.last() == Some(&b'\n');
    if terminated {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }

    let line = String::from_utf8(bytes).or_else(|err| {
        let mut bytes = err.into_bytes();
        if !terminated && let Some(prefix_len) = split_utf8_json_prefix_len(&bytes) {
            bytes.truncate(prefix_len);
            return String::from_utf8(bytes).map_err(|_| invalid_utf8());
        }
        Err(invalid_utf8())
    });
    Some(line)
}

fn invalid_utf8() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}

/// Returns the valid prefix length of an unterminated JSON object whose final UTF-8 code point is split inside a string.
pub fn split_utf8_json_prefix_len(bytes: &[u8]) -> Option<usize> {
    let error = std::str::from_utf8(bytes).err()?;
    if error.error_len().is_some() || bytes.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }

    let prefix_len = error.valid_up_to();
    // Probe for an open JSON string. Four non-ASCII bytes also force serde to check a short \u escape.
    let string_end = "\u{10000}\"".as_bytes();
    let mut probe = Vec::with_capacity(prefix_len + string_end.len());
    probe.extend_from_slice(&bytes[..prefix_len]);
    probe.extend_from_slice(string_end);
    serde_json::from_slice::<serde_json::Value>(&probe)
        .is_err_and(|err| err.is_eof())
        .then_some(prefix_len)
}

/// Runs a consumer over measured lines, retaining metrics if the caller drops the future.
pub(super) async fn scan_lines<T, F>(
    lines: impl Iterator<Item = io::Result<String>> + Send + 'static,
    metrics: ReadMetrics,
    scan: F,
) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut dyn Iterator<Item = io::Result<String>>) -> io::Result<T> + Send + 'static,
{
    // Include the initial queue wait, as the per-line reader does, but exclude consumer work.
    let queued_at = Instant::now();
    let metrics = Arc::new(Mutex::new(metrics));
    let worker_metrics = Arc::clone(&metrics);
    let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
    let span = tracing::Span::current();
    let task = tokio::task::spawn_blocking(move || {
        let queue_duration = queued_at.elapsed();
        span.in_scope(|| {
            let mut metrics = worker_metrics
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            scan(&mut MeasuredLines {
                lines,
                metrics: &mut metrics,
                stop,
                queue_duration,
            })
        })
    });
    let result = task.await.map_err(|err| {
        let err = io::Error::other(err);
        metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failed("read", ReadFailureSource::TaskJoin, &err);
        err
    });
    drop(keep_running);
    result?
}

struct MeasuredLines<'a, I> {
    lines: I,
    metrics: &'a mut ReadMetrics,
    stop: tokio::sync::oneshot::Sender<()>,
    queue_duration: Duration,
}

impl<I: Iterator<Item = io::Result<String>>> Iterator for MeasuredLines<'_, I> {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.stop.is_closed() {
            return None;
        }
        let started_at = Instant::now();
        let line = self.lines.next();
        if self.stop.is_closed() {
            return None;
        }
        let metrics = &mut self.metrics;
        metrics.duration = metrics
            .duration
            .saturating_add(std::mem::take(&mut self.queue_duration))
            .saturating_add(started_at.elapsed());
        metrics.reached_eof = line.is_none();
        match &line {
            Some(Ok(_)) => metrics.read_any_line = true,
            Some(Err(err)) => metrics.failed("read", ReadFailureSource::Stream, err),
            None => {}
        }
        line
    }
}

#[cfg(test)]
#[path = "blocking_reader_tests.rs"]
mod tests;
