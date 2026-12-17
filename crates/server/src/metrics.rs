//! Counters the process keeps about itself, exposed at /metrics in the
//! Prometheus text format.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub events_accepted: AtomicU64,
    pub events_rejected: AtomicU64,
    pub events_bot: AtomicU64,
    pub events_dropped_bot: AtomicU64,
    /// Recording chunks refused because the browser is a bot or automated.
    pub replay_bot_skipped: AtomicU64,
    pub queue_full: AtomicU64,
    pub rate_limited: AtomicU64,
    pub rows_written: AtomicU64,
    pub batches_written: AtomicU64,
    pub flush_errors: AtomicU64,
    pub flush_micros: AtomicU64,
    pub batches_spooled: AtomicU64,
    pub batches_replayed: AtomicU64,
    /// Spooled batches ClickHouse will not take: a gauge, set by each replay round.
    pub batches_refused: AtomicU64,
}

impl Metrics {
    pub fn inc(c: &AtomicU64) {
        c.fetch_add(1, Relaxed);
    }

    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }

    pub fn render(&self, queue_depth: usize, queue_bytes: usize, live_visits: usize) -> String {
        let rows: [(&str, &str, u64); 18] = [
            ("insightfy_requests_total", "counter", self.requests.load(Relaxed)),
            ("insightfy_events_accepted_total", "counter", self.events_accepted.load(Relaxed)),
            ("insightfy_events_rejected_total", "counter", self.events_rejected.load(Relaxed)),
            ("insightfy_events_bot_total", "counter", self.events_bot.load(Relaxed)),
            ("insightfy_events_dropped_bot_total", "counter", self.events_dropped_bot.load(Relaxed)),
            ("insightfy_replay_bot_skipped_total", "counter", self.replay_bot_skipped.load(Relaxed)),
            ("insightfy_queue_full_total", "counter", self.queue_full.load(Relaxed)),
            ("insightfy_rate_limited_total", "counter", self.rate_limited.load(Relaxed)),
            ("insightfy_rows_written_total", "counter", self.rows_written.load(Relaxed)),
            ("insightfy_batches_written_total", "counter", self.batches_written.load(Relaxed)),
            ("insightfy_flush_errors_total", "counter", self.flush_errors.load(Relaxed)),
            ("insightfy_flush_microseconds_total", "counter", self.flush_micros.load(Relaxed)),
            ("insightfy_batches_spooled_total", "counter", self.batches_spooled.load(Relaxed)),
            ("insightfy_batches_replayed_total", "counter", self.batches_replayed.load(Relaxed)),
            ("insightfy_batches_refused", "gauge", self.batches_refused.load(Relaxed)),
            ("insightfy_queue_depth", "gauge", queue_depth as u64),
            ("insightfy_queue_bytes", "gauge", queue_bytes as u64),
            ("insightfy_live_visits", "gauge", live_visits as u64),
        ];
        let mut out = String::with_capacity(1024);
        for (name, kind, value) in rows {
            out.push_str(&format!("# TYPE {name} {kind}\n{name} {value}\n"));
        }
        out
    }
}
