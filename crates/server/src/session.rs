//! Who is this, without a cookie.
//!
//! A visitor is a keyed hash of site + address + user agent + the current
//! month: stable for a month, impossible to reverse, and it rotates on its
//! own. The address itself is never stored. A visit groups that visitor's
//! events until 30 minutes pass without one.
//!
//! Live visits are kept in memory. Two things carry them past the life of
//! one process: a signed token handed to the client, which any instance can
//! verify and continue from, and a snapshot written to disk and read back
//! on start.

use crate::clock;
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use uuid::Uuid;

struct Visit {
    id: Uuid,
    last_seen_ms: i64,
    /// The last person this visitor was linked to, so the link row is
    /// written once and not on every event.
    linked: Option<Box<str>>,
}

pub struct Resolved {
    pub visit: Uuid,
    /// True when the caller should write an identity link for `distinct_id`.
    pub new_link: bool,
}

pub struct Sessions {
    visits: DashMap<Uuid, Visit>,
    timeout_ms: i64,
    secret: Vec<u8>,
}

/// Events dated this far from the clock are backfill; their visit is derived
/// from the timestamp instead of from live state.
const LIVE_WINDOW_MS: i64 = 5 * 60 * 1000;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// HMAC-SHA256 (RFC 2104).
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn uuid_from(hash: &[u8]) -> Uuid {
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash[..16]);
    // Mark as a custom (version 8) UUID so it is a valid one.
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b)
}

impl Sessions {
    pub fn new(secret: &str, timeout_secs: i64) -> Self {
        Self { visits: DashMap::with_capacity(4096), timeout_ms: timeout_secs * 1000, secret: secret.as_bytes().to_vec() }
    }

    pub fn visitor(&self, website: &Uuid, ip: &str, user_agent: &str, ts_ms: i64) -> Uuid {
        let mut h = Sha256::new();
        h.update(&self.secret);
        h.update(website.as_bytes());
        h.update(clock::month_index(ts_ms).to_le_bytes());
        h.update((ip.len() as u32).to_le_bytes());
        h.update(ip.as_bytes());
        h.update(user_agent.as_bytes());
        uuid_from(&h.finalize())
    }

    /// A visitor known by an id the client generated and keeps (an app
    /// installation). An address would be the wrong key there: a phone
    /// changes network all day and shares its carrier's address with others.
    pub fn visitor_from_id(&self, website: &Uuid, anonymous_id: &str) -> Uuid {
        let mut h = Sha256::new();
        h.update(&self.secret);
        h.update(website.as_bytes());
        h.update(b"anonymous-id");
        h.update(anonymous_id.as_bytes());
        uuid_from(&h.finalize())
    }

    fn derived_visit(&self, visitor: &Uuid, bucket: i64) -> Uuid {
        let mut h = Sha256::new();
        h.update(&self.secret);
        h.update(visitor.as_bytes());
        h.update(bucket.to_le_bytes());
        uuid_from(&h.finalize())
    }

    /// A token a client can hand back to continue its visit on any instance
    /// or after a restart: `v1.<visitor>.<visit>.<last seen ms>.<signature>`.
    pub fn token(&self, visitor: &Uuid, visit: &Uuid, last_seen_ms: i64) -> String {
        let body = format!("v1.{}.{}.{last_seen_ms}", visitor.simple(), visit.simple());
        let sig = hmac_sha256(&self.secret, body.as_bytes());
        format!("{body}.{}", hex(&sig[..16]))
    }

    /// The visit a token names, when its signature is ours and it belongs
    /// to this visitor. Returns `(visit, last seen ms)`.
    pub fn read_token(&self, token: &str, visitor: &Uuid) -> Option<(Uuid, i64)> {
        let (body, sig) = token.trim().rsplit_once('.')?;
        let expected = hmac_sha256(&self.secret, body.as_bytes());
        if !constant_time_eq(sig.as_bytes(), hex(&expected[..16]).as_bytes()) {
            return None;
        }
        let mut parts = body.split('.');
        if parts.next()? != "v1" || parts.next()?.parse::<Uuid>().ok()? != *visitor {
            return None;
        }
        let visit = parts.next()?.parse::<Uuid>().ok()?;
        let last_seen = parts.next()?.parse::<i64>().ok()?;
        Some((visit, last_seen))
    }

    /// `known` is what a valid token says: the visit this visitor was in and
    /// when it was last seen. It is used only when this process has no
    /// memory of the visitor.
    pub fn resolve(&self, visitor: Uuid, ts_ms: i64, now_ms: i64, distinct_id: &str, known: Option<(Uuid, i64)>) -> Resolved {
        if (ts_ms - now_ms).abs() > LIVE_WINDOW_MS {
            return Resolved {
                visit: self.derived_visit(&visitor, ts_ms.div_euclid(self.timeout_ms)),
                new_link: !distinct_id.is_empty(),
            };
        }
        let mut entry = self.visits.entry(visitor).or_insert_with(|| match known {
            // A minute of tolerance for clocks that differ between instances.
            Some((visit, seen)) if seen <= now_ms + 60_000 => Visit { id: visit, last_seen_ms: seen, linked: None },
            _ => Visit { id: self.derived_visit(&visitor, now_ms), last_seen_ms: now_ms, linked: None },
        });
        if now_ms - entry.last_seen_ms > self.timeout_ms {
            entry.id = self.derived_visit(&visitor, now_ms);
        }
        entry.last_seen_ms = now_ms;
        let new_link = !distinct_id.is_empty() && entry.linked.as_deref() != Some(distinct_id);
        if new_link {
            entry.linked = Some(distinct_id.into());
        }
        Resolved { visit: entry.id, new_link }
    }

    /// Forgets visits that have timed out. Called on a timer.
    pub fn evict(&self, now_ms: i64) {
        self.visits.retain(|_, v| now_ms - v.last_seen_ms <= self.timeout_ms);
    }

    /// The live visits as text, one per line, to survive a restart.
    pub fn snapshot(&self) -> String {
        let mut out = String::with_capacity(self.visits.len() * 96);
        for v in self.visits.iter() {
            out.push_str(&format!("{}\t{}\t{}\t{}\n", v.key().simple(), v.id.simple(), v.last_seen_ms, v.linked.as_deref().unwrap_or("")));
        }
        out
    }

    /// Loads a snapshot, skipping visits that have already timed out.
    /// Returns how many were restored.
    pub fn restore(&self, snapshot: &str, now_ms: i64) -> usize {
        let mut restored = 0;
        for line in snapshot.lines() {
            let mut f = line.split('\t');
            let (Some(visitor), Some(visit), Some(seen)) = (f.next(), f.next(), f.next()) else { continue };
            let (Ok(visitor), Ok(visit), Ok(seen)) = (visitor.parse::<Uuid>(), visit.parse::<Uuid>(), seen.parse::<i64>()) else { continue };
            if now_ms - seen > self.timeout_ms {
                continue;
            }
            let linked = f.next().filter(|l| !l.is_empty()).map(Into::into);
            self.visits.insert(visitor, Visit { id: visit, last_seen_ms: seen, linked });
            restored += 1;
        }
        restored
    }

    pub fn live(&self) -> usize {
        self.visits.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: Uuid = Uuid::from_u128(0x11111111_2222_4333_8444_555555555555);
    /// 2026-11-14, mid-month so that a day later is still the same month.
    const T0: i64 = 1_794_700_000_000;

    fn sessions() -> Sessions {
        Sessions::new("0123456789abcdef0123456789abcdef", 1800)
    }

    #[test]
    fn same_person_same_month_is_one_visitor() {
        let s = sessions();
        let a = s.visitor(&SITE, "203.0.113.7", "UA", T0);
        assert_eq!(a, s.visitor(&SITE, "203.0.113.7", "UA", T0 + 86_400_000));
        assert_ne!(a, s.visitor(&SITE, "203.0.113.8", "UA", T0));
        assert_ne!(a, s.visitor(&SITE, "203.0.113.7", "UA2", T0));
        assert_ne!(a, s.visitor(&Uuid::from_u128(1), "203.0.113.7", "UA", T0));
        // A different month gives a different, unlinkable id.
        assert_ne!(a, s.visitor(&SITE, "203.0.113.7", "UA", T0 + 40 * 86_400_000));
    }

    #[test]
    fn an_installation_id_identifies_the_visitor_whatever_the_network() {
        let s = sessions();
        let a = s.visitor_from_id(&SITE, "f3a9c2d4e5b60718");
        assert_eq!(a, s.visitor_from_id(&SITE, "f3a9c2d4e5b60718"));
        assert_ne!(a, s.visitor_from_id(&SITE, "f3a9c2d4e5b60719"));
        assert_ne!(a, s.visitor_from_id(&Uuid::from_u128(1), "f3a9c2d4e5b60718"));
        // It does not collide with the address-based id of anyone.
        assert_ne!(a, s.visitor(&SITE, "f3a9c2d4e5b60718", "", T0));
    }

    #[test]
    fn a_different_secret_gives_different_visitors() {
        let other = Sessions::new("ffffffffffffffffffffffffffffffff", 1800);
        assert_ne!(sessions().visitor(&SITE, "1.2.3.4", "UA", T0), other.visitor(&SITE, "1.2.3.4", "UA", T0));
    }

    #[test]
    fn a_visit_ends_after_thirty_idle_minutes() {
        let s = sessions();
        let v = s.visitor(&SITE, "1.2.3.4", "UA", T0);
        let first = s.resolve(v, T0, T0, "", None).visit;
        // 29 minutes later, then another 29: still the same visit.
        assert_eq!(first, s.resolve(v, T0 + 29 * 60_000, T0 + 29 * 60_000, "", None).visit);
        assert_eq!(first, s.resolve(v, T0 + 58 * 60_000, T0 + 58 * 60_000, "", None).visit);
        // 31 idle minutes: a new one.
        let later = T0 + 89 * 60_000 + 1;
        assert_ne!(first, s.resolve(v, later, later, "", None).visit);
    }

    #[test]
    fn the_identity_link_is_requested_once_per_person() {
        let s = sessions();
        let v = s.visitor(&SITE, "1.2.3.4", "UA", T0);
        assert!(!s.resolve(v, T0, T0, "", None).new_link);
        assert!(s.resolve(v, T0, T0, "user-1", None).new_link);
        assert!(!s.resolve(v, T0, T0, "user-1", None).new_link);
        assert!(s.resolve(v, T0, T0, "user-2", None).new_link);
    }

    #[test]
    fn backfilled_events_get_a_stable_visit_from_their_timestamp() {
        let s = sessions();
        let v = s.visitor(&SITE, "1.2.3.4", "UA", T0);
        let old = T0 - 30 * 86_400_000;
        let a = s.resolve(v, old, T0, "", None).visit;
        assert_eq!(a, s.resolve(v, old + 60_000, T0, "", None).visit);
        assert_ne!(a, s.resolve(v, old + 2 * 3_600_000, T0, "", None).visit);
        assert_eq!(s.live(), 0, "backfill must not touch live state");
    }

    #[test]
    fn evict_forgets_only_expired_visits() {
        let s = sessions();
        let a = s.visitor(&SITE, "1.1.1.1", "UA", T0);
        let b = s.visitor(&SITE, "2.2.2.2", "UA", T0);
        s.resolve(a, T0, T0, "", None);
        s.resolve(b, T0 + 20 * 60_000, T0 + 20 * 60_000, "", None);
        s.evict(T0 + 31 * 60_000);
        assert_eq!(s.live(), 1);
    }

    #[test]
    fn hmac_matches_the_rfc_4231_test_vector() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex(&mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn a_token_continues_the_visit_on_a_process_that_never_saw_it() {
        let first = sessions();
        let v = first.visitor(&SITE, "1.2.3.4", "UA", T0);
        let visit = first.resolve(v, T0, T0, "", None).visit;
        let token = first.token(&v, &visit, T0);

        // Another instance with the same secret, ten minutes later.
        let second = sessions();
        let later = T0 + 10 * 60_000;
        let known = second.read_token(&token, &v);
        assert_eq!(known, Some((visit, T0)));
        assert_eq!(second.resolve(v, later, later, "", known).visit, visit);

        // After the timeout the token no longer continues anything.
        let third = sessions();
        let much_later = T0 + 31 * 60_000;
        assert_ne!(third.resolve(v, much_later, much_later, "", third.read_token(&token, &v)).visit, visit);
    }

    #[test]
    fn a_token_is_refused_when_forged_or_meant_for_someone_else() {
        let s = sessions();
        let v = s.visitor(&SITE, "1.2.3.4", "UA", T0);
        let other = s.visitor(&SITE, "5.6.7.8", "UA", T0);
        let visit = s.resolve(v, T0, T0, "", None).visit;
        let token = s.token(&v, &visit, T0);
        assert!(s.read_token(&token, &other).is_none(), "another visitor's token");
        let forged = token.replace(&T0.to_string(), &(T0 + 1).to_string());
        assert!(s.read_token(&forged, &v).is_none(), "edited token");
        let foreign = Sessions::new("ffffffffffffffffffffffffffffffff", 1800).token(&v, &visit, T0);
        assert!(s.read_token(&foreign, &v).is_none(), "signed with another secret");
        assert!(s.read_token("garbage", &v).is_none());
    }

    #[test]
    fn a_snapshot_restores_live_visits_and_drops_expired_ones() {
        let before = sessions();
        let a = before.visitor(&SITE, "1.1.1.1", "UA", T0);
        let b = before.visitor(&SITE, "2.2.2.2", "UA", T0);
        let visit_a = before.resolve(a, T0, T0, "user-1", None).visit;
        before.resolve(b, T0 - 40 * 60_000 + 240_000, T0 - 40 * 60_000 + 240_000, "", None);
        let snapshot = before.snapshot();

        let after = sessions();
        assert_eq!(after.restore(&snapshot, T0 + 60_000), 1);
        let resumed = after.resolve(a, T0 + 60_000, T0 + 60_000, "user-1", None);
        assert_eq!(resumed.visit, visit_a);
        assert!(!resumed.new_link, "the identity link is remembered too");
        assert_eq!(after.restore("not\ta\tsnapshot\n\n", T0), 0);
    }
}
