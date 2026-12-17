//! Addresses that belong to hosting providers and clouds. A browser that
//! visits from one is almost never a person at home or on a phone: it is a
//! scraper, an uptime check or a headless browser in a data center, even
//! when its user agent claims to be an ordinary Chrome.
//!
//! The list is a text file, one range per line: `<cidr> <provider>`, `#`
//! starts a comment. `scripts/datacenters.sh` rebuilds it from the ranges the
//! providers publish. Content networks that also carry people (Cloudflare,
//! Akamai, Fastly: iCloud Private Relay, Brave VPN) are left out on purpose.

use std::net::IpAddr;

pub struct Hosting {
    v4: Vec<(u32, u32, u16)>,
    v6: Vec<(u128, u128, u16)>,
    /// `datacenter:<provider>`, the reason stored with the event.
    reasons: Vec<&'static str>,
}

/// Sorts and merges overlapping ranges, so that the last range starting at
/// or before an address is the only one that can hold it.
fn merge<T: Ord + Copy + num::One>(mut ranges: Vec<(T, T, u16)>) -> Vec<(T, T, u16)> {
    ranges.sort_unstable();
    let mut out: Vec<(T, T, u16)> = Vec::with_capacity(ranges.len());
    for r in ranges {
        match out.last_mut() {
            Some(last) if r.0 <= last.1 || r.0 == last.1.saturating_inc() => {
                if r.1 > last.1 {
                    last.1 = r.1;
                }
            }
            _ => out.push(r),
        }
    }
    out
}

/// The two integer widths the ranges use.
mod num {
    pub trait One {
        fn saturating_inc(self) -> Self;
    }
    impl One for u32 {
        fn saturating_inc(self) -> Self { self.saturating_add(1) }
    }
    impl One for u128 {
        fn saturating_inc(self) -> Self { self.saturating_add(1) }
    }
}

fn find<T: Ord + Copy>(ranges: &[(T, T, u16)], ip: T) -> Option<u16> {
    let i = ranges.partition_point(|r| r.0 <= ip);
    let r = ranges.get(i.checked_sub(1)?)?;
    (ip <= r.1).then_some(r.2)
}

impl Hosting {
    pub fn parse(text: &str) -> Result<Self, String> {
        let (mut v4, mut v6, mut names) = (Vec::new(), Vec::new(), Vec::<String>::new());
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let cidr = parts.next().unwrap_or("");
            let name = parts.next().unwrap_or("hosting").to_ascii_lowercase();
            let (addr, bits) = cidr.split_once('/').unwrap_or((cidr, ""));
            let addr: IpAddr = addr.parse().map_err(|_| format!("line {}: `{cidr}` is not an address range", n + 1))?;
            let id = match names.iter().position(|x| *x == name) {
                Some(i) => i,
                None => {
                    names.push(name);
                    names.len() - 1
                }
            } as u16;
            match addr {
                IpAddr::V4(a) => {
                    let bits: u32 = if bits.is_empty() { 32 } else { bits.parse().map_err(|_| format!("line {}: bad prefix", n + 1))? };
                    if bits > 32 {
                        return Err(format!("line {}: prefix over 32", n + 1));
                    }
                    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                    let start = u32::from(a) & mask;
                    v4.push((start, start | !mask, id));
                }
                IpAddr::V6(a) => {
                    let bits: u32 = if bits.is_empty() { 128 } else { bits.parse().map_err(|_| format!("line {}: bad prefix", n + 1))? };
                    if bits > 128 {
                        return Err(format!("line {}: prefix over 128", n + 1));
                    }
                    let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                    let start = u128::from(a) & mask;
                    v6.push((start, start | !mask, id));
                }
            }
        }
        let reasons = names.into_iter().map(|n| &*Box::leak(format!("datacenter:{n}").into_boxed_str())).collect();
        Ok(Self { v4: merge(v4), v6: merge(v6), reasons })
    }

    pub fn open(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn ranges(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    /// `datacenter:<provider>` when the address is in a listed range.
    pub fn reason(&self, ip: &str) -> Option<&'static str> {
        let id = match ip.trim().parse::<IpAddr>().ok()? {
            IpAddr::V4(a) => find(&self.v4, u32::from(a))?,
            IpAddr::V6(a) => match a.to_ipv4_mapped() {
                Some(v4) => find(&self.v4, u32::from(v4))?,
                None => find(&self.v6, u128::from(a))?,
            },
        };
        self.reasons.get(id as usize).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "# test\n3.0.0.0/9 aws\n3.5.0.0/16 aws\n34.64.0.0/10 gcp\n164.90.128.0/17 digitalocean # nyc\n2600:1f00::/24 aws\n";

    #[test]
    fn an_address_in_a_listed_range_names_its_provider() {
        let h = Hosting::parse(LIST).unwrap();
        assert_eq!(h.reason("3.120.1.1"), Some("datacenter:aws"));
        assert_eq!(h.reason("34.100.2.3"), Some("datacenter:gcp"));
        assert_eq!(h.reason("164.90.200.7"), Some("datacenter:digitalocean"));
        assert_eq!(h.reason("2600:1f18::1"), Some("datacenter:aws"));
        assert_eq!(h.reason("::ffff:3.1.2.3"), Some("datacenter:aws"));
    }

    #[test]
    fn a_home_or_phone_address_is_not_hosting() {
        let h = Hosting::parse(LIST).unwrap();
        assert_eq!(h.reason("187.190.10.20"), None);
        assert_eq!(h.reason("2806:2f0::1"), None);
        assert_eq!(h.reason("not an ip"), None);
        // Just past the end of a merged range.
        assert_eq!(h.reason("3.128.0.0"), None);
    }

    #[test]
    fn nested_ranges_do_not_hide_the_outer_one() {
        // 3.5.0.0/16 sits inside 3.0.0.0/9; an address after it is still aws.
        let h = Hosting::parse(LIST).unwrap();
        assert_eq!(h.reason("3.90.0.1"), Some("datacenter:aws"));
    }

    #[test]
    fn a_bad_line_is_reported() {
        assert!(Hosting::parse("300.1.1.1/8 x").is_err());
        assert!(Hosting::parse("1.1.1.1/40 x").is_err());
    }
}
