//! A ceiling on how many events one address may send per minute, so a
//! single script cannot fill the queue or the disk. It is a token bucket per
//! address, kept in memory: the bucket holds one minute's allowance and
//! refills continuously.

use dashmap::DashMap;
use std::hash::{BuildHasher, RandomState};

struct Bucket {
    tokens: f64,
    updated_ms: i64,
}

pub struct RateLimiter {
    /// Keyed by a hash of the address: no string is copied per request,
    /// and the address itself is not kept.
    buckets: DashMap<u64, Bucket>,
    hasher: RandomState,
    per_minute: f64,
}

impl RateLimiter {
    /// `per_minute` of 0 disables the limit.
    pub fn new(per_minute: u32) -> Self {
        Self { buckets: DashMap::new(), hasher: RandomState::new(), per_minute: f64::from(per_minute) }
    }

    /// Takes `events` from the address's allowance. False when there is not
    /// enough left; nothing is taken then, so a batch is never half counted.
    pub fn allow(&self, address: &str, events: usize, now_ms: i64) -> bool {
        if self.per_minute == 0.0 {
            return true;
        }
        let mut bucket = self.buckets.entry(self.hasher.hash_one(address)).or_insert(Bucket { tokens: self.per_minute, updated_ms: now_ms });
        let elapsed = (now_ms - bucket.updated_ms).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed * self.per_minute / 60_000.0).min(self.per_minute);
        bucket.updated_ms = now_ms;
        let cost = events as f64;
        if bucket.tokens < cost {
            return false;
        }
        bucket.tokens -= cost;
        true
    }

    /// Forgets addresses whose bucket has been full again for a while.
    pub fn evict(&self, now_ms: i64) {
        self.buckets.retain(|_, b| now_ms - b.updated_ms < 120_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_gets_its_allowance_and_then_is_refused() {
        let l = RateLimiter::new(60);
        assert!(l.allow("203.0.113.7", 60, 0));
        assert!(!l.allow("203.0.113.7", 1, 0));
        // Another address has its own allowance.
        assert!(l.allow("203.0.113.8", 1, 0));
    }

    #[test]
    fn the_allowance_refills_with_time() {
        let l = RateLimiter::new(60);
        assert!(l.allow("a", 60, 0));
        assert!(!l.allow("a", 1, 500));
        // One per second at 60 a minute.
        assert!(l.allow("a", 1, 1_000));
        assert!(l.allow("a", 30, 31_000));
        assert!(!l.allow("a", 2, 31_000));
    }

    #[test]
    fn a_refused_batch_takes_nothing() {
        let l = RateLimiter::new(10);
        assert!(!l.allow("a", 11, 0));
        assert!(l.allow("a", 10, 0));
    }

    #[test]
    fn zero_means_no_limit() {
        let l = RateLimiter::new(0);
        assert!(l.allow("a", 1_000_000, 0));
    }
}
