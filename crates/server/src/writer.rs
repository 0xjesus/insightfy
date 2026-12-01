//! The path from an accepted event to ClickHouse.
//!
//! Handlers serialise each row and hand it over a bounded queue. One task
//! groups rows into batches and flushes on size or time. A batch that
//! ClickHouse will not take is retried, then written to the spool directory
//! and replayed later, so an outage of the database loses nothing.

use crate::{clickhouse::Ch, config, metrics::Metrics};
use bytes::Bytes;
use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering::Relaxed, Arc},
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
}

impl Writer {
    /// Queues a row. Fails when the queue is full; the caller answers 503.
    pub fn push(&self, line: Line) -> Result<(), ()> {
        self.tx.try_send(line).map_err(|_| ())
    }

    /// Reserves room for `n` rows at once, or none at all. A batch that is
    /// admitted this way cannot be left half stored by a full queue.
    pub fn reserve(&self, n: usize) -> Option<mpsc::PermitIterator<'_, Line>> {
        self.tx.try_reserve_many(n).ok()
    }

    pub fn depth(&self) -> usize {
        self.capacity - self.tx.capacity()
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
    let shared = Arc::new(Shared {
        ch,
        metrics,
        spool: cfg.spool_dir.clone(),
        permits: Arc::new(Semaphore::new(cfg.max_concurrent_flushes.clamp(1, 64))),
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

    Ok((Writer { tx, capacity: cfg.queue_capacity }, handle))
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
    let Ok(mut dir) = tokio::fs::read_dir(&shared.spool).await else { return };
    while let Ok(Some(entry)) = dir.next_entry().await {
        let path = entry.path();
        let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        let Some((table, token)) = stem.rsplit_once('-') else { continue };
        let Some(table) = Table::from_name(table) else { continue };
        let Ok(body) = tokio::fs::read(&path).await else { continue };
        let _permit = shared.permits.acquire().await;
        match shared.ch.insert(table.name(), token, Bytes::from(body)).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(&path).await;
                Metrics::inc(&shared.metrics.batches_replayed);
                tracing::info!(file = %path.display(), "spooled batch replayed");
            }
            // Still down: leave the rest for the next round.
            Err(_) => return,
        }
    }
}

pub fn spooled_batches(metrics: &Metrics) -> u64 {
    metrics.batches_spooled.load(Relaxed).saturating_sub(metrics.batches_replayed.load(Relaxed))
}
