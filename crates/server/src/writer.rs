//! The path from an accepted event to ClickHouse.
//!
//! Handlers serialise each row and hand it over a bounded queue. One task
//! groups rows into batches and flushes on size or time. A batch that
//! ClickHouse will not take is retried, then written to the spool directory
//! and replayed later, so an outage of the database loses nothing.

use crate::{clickhouse::Ch, config, metrics::Metrics};
use bytes::Bytes;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch, Semaphore},
    task::JoinSet,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    Events,
    Failed,
    Identity,
    Replay,
}

impl Table {
    const ALL: [Table; 4] = [Table::Events, Table::Failed, Table::Identity, Table::Replay];

    pub fn name(self) -> &'static str {
        match self {
            Table::Events => "events",
            Table::Failed => "failed_events",
            Table::Identity => "identity_links",
            Table::Replay => "replay_chunks",
        }
    }

    fn from_name(name: &str) -> Option<Table> {
        Table::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// One serialised row (a JSON object, no trailing newline).
pub struct Line {
    pub table: Table,
    pub json: Vec<u8>,
}

#[derive(Clone)]
pub struct Writer {
    tx: mpsc::Sender<Line>,
    capacity: usize,
    /// Bytes of the rows waiting in the queue. The queue is bounded by rows
    /// and by this: half a million rows of a few hundred bytes are little,
    /// the same number of rows full of properties are gigabytes.
    queued_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
}

/// Room taken in the queue for a whole request, before its first row.
pub struct Reserved<'a> {
    permits: mpsc::PermitIterator<'a, Line>,
    queued_bytes: &'a AtomicUsize,
}

impl Reserved<'_> {
    /// Queues one row in the reserved room. Fails only past the rows reserved.
    pub fn push(&mut self, line: Line) -> Result<(), ()> {
        let permit = self.permits.next().ok_or(())?;
        self.queued_bytes.fetch_add(line.json.len(), Relaxed);
        permit.send(line);
        Ok(())
    }
}

impl Writer {
    /// Queues a row. Fails when the queue is full, in rows or in bytes; the
    /// caller answers 503.
    pub fn push(&self, line: Line) -> Result<(), ()> {
        let size = line.json.len();
        if self.queued_bytes.fetch_add(size, Relaxed) >= self.max_bytes {
            self.queued_bytes.fetch_sub(size, Relaxed);
            return Err(());
        }
        self.tx.try_send(line).map_err(|_| {
            self.queued_bytes.fetch_sub(size, Relaxed);
        })
    }

    /// Reserves room for `n` rows at once, or none at all. A batch that is
    /// admitted this way cannot be left half stored by a full queue. The
    /// byte bound is checked here, once: a request that gets in is stored
    /// whole, so the queue can pass its byte bound by one request at most
    /// per request in flight.
    pub fn reserve(&self, n: usize) -> Option<Reserved<'_>> {
        if self.queued_bytes.load(Relaxed) >= self.max_bytes {
            return None;
        }
        let permits = self.tx.try_reserve_many(n).ok()?;
        Some(Reserved { permits, queued_bytes: &self.queued_bytes })
    }

    pub fn depth(&self) -> usize {
        self.capacity - self.tx.capacity()
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Relaxed)
    }
}

#[derive(Default)]
struct Buf {
    bytes: Vec<u8>,
    rows: usize,
}

struct Shared {
    ch: Ch,
    metrics: Arc<Metrics>,
    spool: PathBuf,
    permits: Arc<Semaphore>,
    /// Held by the one replay round that is running. A round that outlasts
    /// the interval must not be joined by a second one sending the same files.
    replaying: tokio::sync::Mutex<()>,
    /// Spooled batches ClickHouse answered it would not take, and when each
    /// is due another try.
    refused: std::sync::Mutex<HashMap<PathBuf, Refused>>,
}

struct Refused {
    attempts: u32,
    retry_at: Instant,
}

/// The wait before a refused batch is tried again: half a minute, doubling
/// up to ten minutes. Sending tens of megabytes every round to be told no
/// again would cost ClickHouse more than the batch is worth.
fn refused_wait(attempts: u32) -> Duration {
    Duration::from_secs((30u64 << attempts.saturating_sub(1).min(5)).min(600))
}

const RETRY_DELAYS_MS: [u64; 3] = [100, 500, 2000];
const REPLAY_EVERY: Duration = Duration::from_secs(15);

pub fn spawn(
    cfg: &config::Ingest,
    ch: Ch,
    metrics: Arc<Metrics>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<(Writer, tokio::task::JoinHandle<()>)> {
    std::fs::create_dir_all(&cfg.spool_dir)?;
    let (tx, mut rx) = mpsc::channel::<Line>(cfg.queue_capacity);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let dequeued = queued_bytes.clone();
    let shared = Arc::new(Shared {
        ch,
        metrics,
        spool: cfg.spool_dir.clone(),
        permits: Arc::new(Semaphore::new(cfg.max_concurrent_flushes.clamp(1, 64))),
        replaying: tokio::sync::Mutex::new(()),
        refused: std::sync::Mutex::new(HashMap::new()),
    });
    let (max_rows, max_bytes) = (cfg.batch_max_rows, cfg.batch_max_bytes);
    let flush_every = Duration::from_millis(cfg.flush_interval_ms.max(10));

    let handle = tokio::spawn(async move {
        let mut bufs: [Buf; 4] = Default::default();
        let mut flushes: JoinSet<()> = JoinSet::new();
        let mut inbox: Vec<Line> = Vec::with_capacity(4096);
        let mut tick = tokio::time::interval(flush_every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut replay = tokio::time::interval(REPLAY_EVERY);

        loop {
            tokio::select! {
                n = rx.recv_many(&mut inbox, 4096) => {
                    if n == 0 { break; } // every sender is gone
                    for line in inbox.drain(..) {
                        dequeued.fetch_sub(line.json.len(), Relaxed);
                        let i = line.table as usize;
                        let buf = &mut bufs[i];
                        buf.bytes.extend_from_slice(&line.json);
                        buf.bytes.push(b'\n');
                        buf.rows += 1;
                        if buf.rows >= max_rows || buf.bytes.len() >= max_bytes {
                            flush(&shared, &mut flushes, Table::ALL[i], std::mem::take(buf)).await;
                        }
                    }
                }
                _ = tick.tick() => {
                    for (i, buf) in bufs.iter_mut().enumerate() {
                        if buf.rows > 0 {
                            flush(&shared, &mut flushes, Table::ALL[i], std::mem::take(buf)).await;
                        }
                    }
                    while flushes.try_join_next().is_some() {}
                }
                _ = replay.tick() => {
                    let shared = shared.clone();
                    flushes.spawn(async move { replay_spool(&shared).await; });
                }
                _ = shutdown.changed() => break,
            }
        }

        // Shutting down: take whatever is still queued, flush, and wait.
        rx.close();
        while let Ok(line) = rx.try_recv() {
            dequeued.fetch_sub(line.json.len(), Relaxed);
            let buf = &mut bufs[line.table as usize];
            buf.bytes.extend_from_slice(&line.json);
            buf.bytes.push(b'\n');
            buf.rows += 1;
        }
        for (i, buf) in bufs.iter_mut().enumerate() {
            if buf.rows > 0 {
                flush(&shared, &mut flushes, Table::ALL[i], std::mem::take(buf)).await;
            }
        }
        while flushes.join_next().await.is_some() {}
    });

    Ok((Writer { tx, capacity: cfg.queue_capacity, queued_bytes, max_bytes: cfg.queue_max_bytes.max(1) }, handle))
}

/// Hands a batch to ClickHouse in the background. It first waits for a free
/// slot, and while it waits the writer takes nothing more from the queue:
/// that is what makes the queue's bound the bound on memory, instead of
/// letting finished batches pile up behind a slow database.
async fn flush(shared: &Arc<Shared>, flushes: &mut JoinSet<()>, table: Table, buf: Buf) {
    let Ok(permit) = shared.permits.clone().acquire_owned().await else { return };
    let shared = shared.clone();
    flushes.spawn(async move {
        let _permit = permit;
        let token = Uuid::now_v7().simple().to_string();
        let body = Bytes::from(buf.bytes);
        let started = Instant::now();
        match insert_with_retry(&shared.ch, table, &token, &body).await {
            Ok(()) => {
                Metrics::add(&shared.metrics.rows_written, buf.rows as u64);
                Metrics::inc(&shared.metrics.batches_written);
                Metrics::add(&shared.metrics.flush_micros, started.elapsed().as_micros() as u64);
            }
            Err(e) => {
                Metrics::inc(&shared.metrics.flush_errors);
                tracing::error!(table = table.name(), rows = buf.rows, error = %e, "batch not written, spooling");
                match spool(&shared.spool, table, &token, &body).await {
                    Ok(()) => Metrics::inc(&shared.metrics.batches_spooled),
                    Err(e) => tracing::error!(error = %e, rows = buf.rows, "could not spool batch: rows lost"),
                }
            }
        }
    });
}

async fn insert_with_retry(ch: &Ch, table: Table, token: &str, body: &Bytes) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..=RETRY_DELAYS_MS.len() {
        match ch.insert(table.name(), token, body.clone()).await {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
        if let Some(ms) = RETRY_DELAYS_MS.get(attempt) {
            tokio::time::sleep(Duration::from_millis(*ms)).await;
        }
    }
    Err(last)
}

/// Spool files are named `<table>-<token>.jsonl`. The token is reused on
/// replay, so a batch that did reach ClickHouse is not inserted twice.
async fn spool(dir: &Path, table: Table, token: &str, body: &Bytes) -> std::io::Result<()> {
    let tmp = dir.join(format!("{}-{}.tmp", table.name(), token));
    let dst = dir.join(format!("{}-{}.jsonl", table.name(), token));
    tokio::fs::write(&tmp, body).await?;
    tokio::fs::rename(&tmp, &dst).await
}

async fn replay_spool(shared: &Shared) {
    let Ok(_round) = shared.replaying.try_lock() else { return };
    let Ok(mut dir) = tokio::fs::read_dir(&shared.spool).await else { return };
    while let Ok(Some(entry)) = dir.next_entry().await {
        let path = entry.path();
        let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        let Some((table, token)) = stem.rsplit_once('-') else { continue };
        let Some(table) = Table::from_name(table) else { continue };
        let waiting = shared.refused.lock().map(|r| r.get(&path).is_some_and(|r| r.retry_at > Instant::now())).unwrap_or(false);
        if waiting {
            continue;
        }
        let Ok(body) = tokio::fs::read(&path).await else { continue };
        let _permit = shared.permits.acquire().await;
        match shared.ch.insert(table.name(), token, Bytes::from(body)).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(&path).await;
                if let Ok(mut refused) = shared.refused.lock() {
                    refused.remove(&path);
                }
                Metrics::inc(&shared.metrics.batches_replayed);
                tracing::info!(file = %path.display(), "spooled batch replayed");
            }
            Err(e) => {
                // Still down: leave the rest for the next round.
                if !shared.ch.ping().await {
                    break;
                }
                // ClickHouse answers and will not take this one. It stays on
                // disk and is tried again later, less and less often, and the
                // others are not held back by it.
                let mut attempts = 1;
                if let Ok(mut refused) = shared.refused.lock() {
                    let entry = refused.entry(path.clone()).or_insert(Refused { attempts: 0, retry_at: Instant::now() });
                    entry.attempts += 1;
                    entry.retry_at = Instant::now() + refused_wait(entry.attempts);
                    attempts = entry.attempts;
                }
                tracing::error!(file = %path.display(), attempts, next_try_in = ?refused_wait(attempts), error = %e, "spooled batch refused, kept on disk");
            }
        }
    }
    // What is on disk and refused, for /health and /metrics. A file removed
    // by hand stops counting.
    if let Ok(mut refused) = shared.refused.lock() {
        refused.retain(|path, _| path.exists());
        shared.metrics.batches_refused.store(refused.len() as u64, Relaxed);
    }
}

pub fn spooled_batches(metrics: &Metrics) -> u64 {
    metrics.batches_spooled.load(Relaxed).saturating_sub(metrics.batches_replayed.load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_batch_is_retried_less_and_less_often_up_to_ten_minutes() {
        let waits: Vec<u64> = (1..=8).map(|n| refused_wait(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 600, 600, 600]);
        assert_eq!(refused_wait(0).as_secs(), 30);
        assert_eq!(refused_wait(u32::MAX).as_secs(), 600);
    }

    fn writer(capacity: usize, max_bytes: usize) -> (Writer, mpsc::Receiver<Line>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Writer { tx, capacity, queued_bytes: Arc::new(AtomicUsize::new(0)), max_bytes }, rx)
    }

    fn line(bytes: usize) -> Line {
        Line { table: Table::Events, json: vec![b'x'; bytes] }
    }

    #[test]
    fn the_queue_is_full_at_its_row_bound_or_its_byte_bound() {
        // Rows: three fit, whatever their size.
        let (w, _rx) = writer(3, 1_000_000);
        assert!(w.push(line(10)).is_ok() && w.push(line(10)).is_ok() && w.push(line(10)).is_ok());
        assert!(w.push(line(10)).is_err());
        assert_eq!((w.depth(), w.queued_bytes()), (3, 30), "a refused row is not counted");

        // Bytes: rows are taken until the bound is reached, then none.
        let (w, mut rx) = writer(100, 250);
        assert!(w.push(line(100)).is_ok() && w.push(line(100)).is_ok());
        assert!(w.push(line(100)).is_ok(), "the row that crosses the bound is the last one in");
        assert!(w.push(line(1)).is_err());
        assert!(w.reserve(1).is_none(), "and no batch is admitted");
        assert_eq!((w.depth(), w.queued_bytes()), (3, 300));
        // Room comes back as rows leave. (The writer task does this bookkeeping.)
        let taken = rx.try_recv().expect("a row");
        w.queued_bytes.fetch_sub(taken.json.len(), Relaxed);
        assert!(w.push(line(40)).is_ok());
    }

    #[test]
    fn a_reservation_is_for_the_whole_batch_or_nothing() {
        let (w, _rx) = writer(4, 1_000);
        assert!(w.reserve(5).is_none(), "more than the queue holds");
        let mut room = w.reserve(3).expect("room for three");
        assert!(w.reserve(2).is_none(), "one slot is left, not two");
        assert!(room.push(line(600)).is_ok() && room.push(line(600)).is_ok() && room.push(line(600)).is_ok());
        assert!(room.push(line(1)).is_err(), "not past what was reserved");
        assert_eq!(w.queued_bytes(), 1800, "an admitted batch is taken whole, past the byte bound if need be");
        drop(room);
        assert_eq!(w.depth(), 3);
    }
}
