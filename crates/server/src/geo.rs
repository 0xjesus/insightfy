//! Country, region and city of an address, from a local database file.
//! Nothing is sent anywhere.
//!
//! The source is a GeoIP database in MaxMind's `.mmdb` format (GeoLite2 City,
//! DB-IP City Lite and the like). Insightfy does not read it at run time: it
//! converts it once into its own compact file, `.igeo`, which keeps only the
//! three fields Insightfy stores and is laid out for lookups straight from
//! disk:
//!
//! - the file is mapped, not read: the operating system keeps in memory only
//!   the pages that lookups touch, and can drop them under pressure;
//! - a lookup is two binary searches over sorted arrays, narrowed first by the
//!   address's top 16 bits, so it reads a few pages and decodes nothing;
//! - the answer borrows its text from the file: no allocation, and no cache of
//!   past answers is needed.
//!
//! `open` accepts either file. Given an `.mmdb`, it uses `<file>.igeo` next to
//! it, building it first when it is missing or was made from another version
//! of the source. `insightfy geo-build` builds it ahead of time, on another
//! machine if the server has little memory.
//!
//! Answers are the same as reading the `.mmdb` with the `maxminddb` crate,
//! including its IPv4 aliases in IPv6 space (`::ffff:0:0/96`, 6to4 and
//! Teredo); `tests::same_answers_as_the_mmdb` checks that on every network of
//! a real file.
//!
//! File layout, all integers little-endian:
//!
//! | Part | Content |
//! |---|---|
//! | header | `MAGIC`, then `u64` source length, `u64` source mtime (seconds), then `u32`s: strings, places, v4 ranges, v6 ranges, split blocks, sub-ranges, text bytes, flags |
//! | strings | `u32` offset of each string in the text, plus one for the end |
//! | text | UTF-8 bytes of every distinct string |
//! | places | three `u32` string ids per place: country, region, city |
//! | v4 index | 65,537 `u32`: ranges that start before each top-16-bit bucket |
//! | v4 | `u32` start of each range, then `u32` place of each (`NONE` for a gap) |
//! | v6 index | 65,537 `u32`, over the top 16 bits of the address |
//! | v6 | `u64` top half of the start of each range, then its `u32` place, or `SPLIT` plus a block number for a /64 that holds more than one range |
//! | split blocks | `u32` first sub-range of each block, plus one for the end |
//! | sub-ranges | `u64` bottom half of each start, then its `u32` place |
//!
//! Both range lists cover their whole address space, gaps included, so the
//! range of an address is the last one that starts at or before it.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufWriter, Write},
    net::{IpAddr, Ipv6Addr},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const MAGIC: &[u8; 8] = b"IGEO\x00\x00\x00\x01";
const HEADER: usize = 8 + 8 + 8 + 8 * 4;
const BUCKETS: usize = 65_537;
/// Place of an address the source has nothing for.
const NONE: u32 = u32::MAX;
/// Marks a v6 range that is a /64 split into sub-ranges.
const SPLIT: u32 = 1 << 31;

/// Flags: where IPv4 answers are found in IPv6 space.
const V4_SUBTREE: u32 = 1; // ::/96 (any IPv6 source)
const ALIAS_MAPPED: u32 = 2; // ::ffff:0:0/96
const ALIAS_6TO4: u32 = 4; // 2002::/16
const ALIAS_TEREDO: u32 = 8; // 2001::/32

/// Where an address is. The text borrows from the open file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Place<'a> {
    /// ISO 3166-1 alpha-2, e.g. `MX`.
    pub country: &'a str,
    /// ISO 3166-2 subdivision code without the country (`PUE`) when the
    /// database has it, otherwise the subdivision's English name.
    pub region: &'a str,
    pub city: &'a str,
}

pub struct Geo {
    map: memmap2::Mmap,
    t: Tables,
}

/// Byte offsets of each part of the file, checked against its length on open.
struct Tables {
    n_strings: usize,
    n_places: usize,
    n_v4: usize,
    n_v6: usize,
    n_split: usize,
    n_sub: usize,
    flags: u32,
    strings: usize,
    text: usize,
    places: usize,
    v4_index: usize,
    v4_starts: usize,
    v4_places: usize,
    v6_index: usize,
    v6_starts: usize,
    v6_places: usize,
    split: usize,
    sub_starts: usize,
    sub_places: usize,
}

impl Geo {
    /// Opens an `.igeo` file, or the `.igeo` made from an `.mmdb` (building
    /// it when needed).
    pub fn open(path: &Path) -> Result<Self, String> {
        let at = |e: io::Error| format!("cannot open geo database {}: {e}", path.display());
        if is_igeo(path).map_err(at)? {
            return Self::open_igeo(path, None);
        }
        let compact = compact_path(path);
        let stamp = source_stamp(path).map_err(at)?;
        if compact.exists() {
            match Self::open_igeo(&compact, Some(stamp)) {
                Ok(geo) => return Ok(geo),
                Err(e) => tracing::info!(file = %compact.display(), "rebuilding the compact geo database: {e}"),
            }
        }
        tracing::info!(source = %path.display(), file = %compact.display(), "building the compact geo database, once");
        let summary = match build_file(path, &compact) {
            Ok(s) => s,
            Err(e) => {
                // A source on a read-only volume: build in the temporary
                // directory instead (rebuilt after a reboot clears it).
                let fallback = std::env::temp_dir().join(compact.file_name().unwrap_or_default());
                tracing::warn!(file = %fallback.display(), "{e}; building in the temporary directory");
                if let Ok(geo) = Self::open_igeo(&fallback, Some(stamp)) {
                    return Ok(geo);
                }
                let s = build_file(path, &fallback)?;
                tracing::info!(summary = %s, "compact geo database ready");
                return Self::open_igeo(&fallback, Some(stamp));
            }
        };
        tracing::info!(%summary, "compact geo database ready");
        Self::open_igeo(&compact, Some(stamp))
    }

    fn open_igeo(path: &Path, expected: Option<(u64, u64)>) -> Result<Self, String> {
        let at = |e: String| format!("cannot open geo database {}: {e}", path.display());
        let file = File::open(path).map_err(|e| at(e.to_string()))?;
        // SAFETY: the mapping is read-only and Insightfy never writes to this
        // file. Builds write a new file and rename it over the old one, which
        // leaves this mapping on the old contents.
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|e| at(e.to_string()))?;
        let t = Tables::read(&map).map_err(at)?;
        if let Some(stamp) = expected {
            if (le64(&map, 8), le64(&map, 16)) != stamp {
                return Err(at("made from another version of the source".into()));
            }
        }
        Ok(Self { map, t })
    }

    /// None when the address is not valid, is private, or is not in the file.
    pub fn locate(&self, address: &str) -> Option<Place<'_>> {
        let place = match address.trim().parse::<IpAddr>().ok()? {
            IpAddr::V4(v4) => self.v4(u32::from(v4)),
            IpAddr::V6(v6) => self.v6(v6),
        }?;
        self.place(place)
    }

    fn v4(&self, ip: u32) -> Option<u32> {
        let (b, m) = (self.t.v4_index, &self.map[..]);
        let bucket = (ip >> 16) as usize;
        let (lo, hi) = (le32(m, b + bucket * 4) as usize, le32(m, b + (bucket + 1) * 4) as usize);
        let i = last_at_or_before(lo.saturating_sub(1), hi.min(self.t.n_v4), |i| le32(m, self.t.v4_starts + i * 4) <= ip)?;
        Some(le32(m, self.t.v4_places + i * 4))
    }

    fn v6(&self, ip: Ipv6Addr) -> Option<u32> {
        let bits = u128::from(ip);
        let f = self.t.flags;
        // IPv4 answers reachable from IPv6 space, as the mmdb's search tree
        // has them: the IPv4 address is the bits that follow the prefix.
        if f & V4_SUBTREE != 0 && bits >> 32 == 0 {
            return self.v4(bits as u32);
        }
        if f & ALIAS_MAPPED != 0 && bits >> 32 == 0xffff {
            return self.v4(bits as u32);
        }
        if f & ALIAS_6TO4 != 0 && bits >> 112 == 0x2002 {
            return self.v4((bits >> 80) as u32);
        }
        if f & ALIAS_TEREDO != 0 && bits >> 96 == 0x2001_0000 {
            return self.v4((bits >> 64) as u32);
        }
        let (top, bottom) = ((bits >> 64) as u64, bits as u64);
        let (b, m) = (self.t.v6_index, &self.map[..]);
        let bucket = (top >> 48) as usize;
        let (lo, hi) = (le32(m, b + bucket * 4) as usize, le32(m, b + (bucket + 1) * 4) as usize);
        let i = last_at_or_before(lo.saturating_sub(1), hi.min(self.t.n_v6), |i| le64(m, self.t.v6_starts + i * 8) <= top)?;
        let place = le32(m, self.t.v6_places + i * 4);
        if place == NONE || place & SPLIT == 0 {
            return Some(place);
        }
        let block = (place & !SPLIT) as usize;
        if block >= self.t.n_split {
            return None;
        }
        let (lo, hi) = (le32(m, self.t.split + block * 4) as usize, le32(m, self.t.split + (block + 1) * 4) as usize);
        let j = last_at_or_before(lo, hi.min(self.t.n_sub), |j| le64(m, self.t.sub_starts + j * 8) <= bottom)?;
        Some(le32(m, self.t.sub_places + j * 4))
    }

    fn place(&self, id: u32) -> Option<Place<'_>> {
        let id = id as usize;
        if id >= self.t.n_places {
            return None;
        }
        let at = self.t.places + id * 12;
        Some(Place { country: self.string(le32(&self.map, at)), region: self.string(le32(&self.map, at + 4)), city: self.string(le32(&self.map, at + 8)) })
    }

    fn string(&self, id: u32) -> &str {
        let id = id as usize;
        if id >= self.t.n_strings {
            return "";
        }
        let m = &self.map[..];
        let (a, b) = (le32(m, self.t.strings + id * 4) as usize, le32(m, self.t.strings + (id + 1) * 4) as usize);
        m.get(self.t.text + a..self.t.text + b).and_then(|s| std::str::from_utf8(s).ok()).unwrap_or("")
    }
}

/// Index of the last item in `lo..hi` for which `at_or_before` holds, given
/// that it holds for a prefix of that span.
fn last_at_or_before(lo: usize, hi: usize, at_or_before: impl Fn(usize) -> bool) -> Option<usize> {
    let (mut lo, mut hi) = (lo, hi);
    if lo >= hi || !at_or_before(lo) {
        return None;
    }
    // Invariant: holds at lo, does not hold at hi (or hi is the end).
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if at_or_before(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

fn le32(m: &[u8], at: usize) -> u32 {
    m.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn le64(m: &[u8], at: usize) -> u64 {
    m.get(at..at + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()))
}

impl Tables {
    fn read(m: &[u8]) -> Result<Self, String> {
        if m.len() < HEADER || &m[..8] != MAGIC {
            return Err("not an Insightfy geo file (.igeo) of this version".into());
        }
        let n = |i: usize| le32(m, 24 + i * 4) as usize;
        let (n_strings, n_places, n_v4, n_v6, n_split, n_sub, text_len) = (n(0), n(1), n(2), n(3), n(4), n(5), n(6));
        let flags = n(7) as u32;
        let mut at = HEADER;
        let mut part = |bytes: usize| {
            let start = at;
            at += bytes;
            start
        };
        let strings = part((n_strings + 1) * 4);
        let text = part(text_len);
        let places = part(n_places * 12);
        let v4_index = part(BUCKETS * 4);
        let v4_starts = part(n_v4 * 4);
        let v4_places = part(n_v4 * 4);
        let v6_index = part(BUCKETS * 4);
        let v6_starts = part(n_v6 * 8);
        let v6_places = part(n_v6 * 4);
        let split = part((n_split + 1) * 4);
        let sub_starts = part(n_sub * 8);
        let sub_places = part(n_sub * 4);
        if at != m.len() {
            return Err(format!("damaged: {} bytes, the header says {at}", m.len()));
        }
        Ok(Self { n_strings, n_places, n_v4, n_v6, n_split, n_sub, flags, strings, text, places, v4_index, v4_starts, v4_places, v6_index, v6_starts, v6_places, split, sub_starts, sub_places })
    }
}

fn is_igeo(path: &Path) -> io::Result<bool> {
    let mut head = [0u8; 8];
    let mut f = File::open(path)?;
    Ok(io::Read::read_exact(&mut f, &mut head).is_ok() && &head == MAGIC)
}

/// `<source>.igeo`, next to the source.
pub fn compact_path(source: &Path) -> PathBuf {
    let mut name = source.as_os_str().to_owned();
    name.push(".igeo");
    PathBuf::from(name)
}

/// Length and modification time of the source, stored in the header to tell
/// whether a compact file still matches it.
fn source_stamp(path: &Path) -> io::Result<(u64, u64)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta.modified()?.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Ok((meta.len(), mtime))
}

// ---------------------------------------------------------------- building

/// Country, region and city as the source gives them.
type Fields<'a> = (&'a str, &'a str, &'a str);

/// One network of the source and what it says, before merging.
struct Network<'a> {
    start: u128,
    end: u128,
    v4: bool,
    place: Option<Fields<'a>>,
}

/// Builds `out` from the `.mmdb` at `source`. Writes a temporary file next to
/// `out` and renames it, so a running reader keeps its old file intact.
/// Returns a one-line summary.
pub fn build_file(source: &Path, out: &Path) -> Result<String, String> {
    let fail = |e: String| format!("cannot build {} from {}: {e}", out.display(), source.display());
    let stamp = source_stamp(source).map_err(|e| fail(e.to_string()))?;
    // SAFETY: the source is only read. Replacing it while a build runs must
    // be done by renaming a new file over it, as for any `.mmdb` in use.
    let reader = unsafe { maxminddb::Reader::open_mmap(source) }.map_err(|e| fail(e.to_string()))?;
    let six = reader.metadata().ip_version == 6;
    let mut flags = if six { V4_SUBTREE } else { 0 };
    if six {
        for (prefix, flag) in [("::ffff:0:0/96", ALIAS_MAPPED), ("2002::/16", ALIAS_6TO4), ("2001::/32", ALIAS_TEREDO)] {
            // An alias shows up only when aliased networks are asked for.
            let aliased = maxminddb::WithinOptions::default().include_aliased_networks();
            if reader.within(prefix.parse().unwrap(), aliased).map_err(|e| fail(e.to_string()))?.next().is_some() {
                flags |= flag;
            }
        }
    }
    let mut builder = Builder::new(flags, stamp);
    for item in reader.networks(maxminddb::WithinOptions::default()).map_err(|e| fail(e.to_string()))? {
        let item = item.map_err(|e| fail(e.to_string()))?;
        let net = item.network().map_err(|e| fail(e.to_string()))?;
        // A record that does not decode as a City answers nothing, as before.
        let record: Option<maxminddb::geoip2::City> = item.decode().ok().flatten();
        let place = record.map(|r| {
            (
                r.country.iso_code.unwrap_or(""),
                // The code when the file has it (GeoLite2), else the name (DB-IP Lite).
                r.subdivisions.first().and_then(|s| s.iso_code.or(s.names.english)).unwrap_or(""),
                r.city.names.english.unwrap_or(""),
            )
        });
        let (start, end, v4) = span(net.network(), net.prefix());
        builder.add(Network { start, end, v4, place });
    }
    let summary = builder.summary();
    let tmp = {
        let mut name = out.as_os_str().to_owned();
        name.push(format!(".tmp-{}", std::process::id()));
        PathBuf::from(name)
    };
    let written = File::create(&tmp).and_then(|f| {
        let mut w = BufWriter::with_capacity(1 << 20, f);
        builder.write(&mut w)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    });
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, out)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(e.to_string()));
    }
    Ok(summary)
}

/// First and last address of a network, as numbers, and whether it is IPv4.
fn span(network: IpAddr, prefix: u8) -> (u128, u128, bool) {
    match network {
        IpAddr::V4(a) => {
            let s = u32::from(a) as u128;
            (s, s + (1u128 << (32 - u32::from(prefix).min(32))) - 1, true)
        }
        IpAddr::V6(a) => {
            let s = u128::from(a);
            let size_minus_one = if prefix == 0 { u128::MAX } else { (1u128 << (128 - u32::from(prefix).min(128))) - 1 };
            (s, s + size_minus_one, false)
        }
    }
}

/// Turns networks, given in address order, into the file's tables. Networks
/// next to each other with the same place become one range; space between
/// networks becomes a `NONE` range.
struct Builder {
    flags: u32,
    stamp: (u64, u64),
    strings: HashMap<String, u32>,
    text: Vec<u8>,
    offsets: Vec<u32>,
    places: HashMap<[u32; 3], u32>,
    place_list: Vec<[u32; 3]>,
    v4: Ranges,
    v6: Ranges,
    v4_starts: Vec<u32>,
    v4_places: Vec<u32>,
    v6_starts: Vec<u64>,
    v6_places: Vec<u32>,
    split: Vec<u32>,
    sub_starts: Vec<u64>,
    sub_places: Vec<u32>,
    /// The /64 whose sub-ranges are being written, if one is open.
    open_block: Option<u64>,
}

/// The range being extended, and where the next one must start.
#[derive(Default)]
struct Ranges {
    pending: Option<(u128, u128, u32)>,
    next: u128,
    done: bool,
}

impl Builder {
    fn new(flags: u32, stamp: (u64, u64)) -> Self {
        Self {
            flags,
            stamp,
            strings: HashMap::new(),
            text: Vec::new(),
            offsets: vec![0],
            places: HashMap::new(),
            place_list: Vec::new(),
            v4: Ranges::default(),
            v6: Ranges::default(),
            v4_starts: Vec::new(),
            v4_places: Vec::new(),
            v6_starts: Vec::new(),
            v6_places: Vec::new(),
            split: vec![0],
            sub_starts: Vec::new(),
            sub_places: Vec::new(),
            open_block: None,
        }
    }

    fn string(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.strings.get(s) {
            return id;
        }
        let id = self.offsets.len() as u32 - 1;
        self.text.extend_from_slice(s.as_bytes());
        self.offsets.push(self.text.len() as u32);
        self.strings.insert(s.to_string(), id);
        id
    }

    fn place_id(&mut self, place: Option<Fields<'_>>) -> u32 {
        let Some((country, region, city)) = place else { return NONE };
        // All three empty answers nothing, as before.
        if country.is_empty() && region.is_empty() && city.is_empty() {
            return NONE;
        }
        let key = [self.string(country), self.string(region), self.string(city)];
        if let Some(&id) = self.places.get(&key) {
            return id;
        }
        let id = self.place_list.len() as u32;
        self.place_list.push(key);
        self.places.insert(key, id);
        id
    }

    fn add(&mut self, n: Network<'_>) {
        let id = self.place_id(n.place);
        if n.v4 {
            for (s, _, p) in self.v4.push(n.start, n.end, id) {
                self.emit_v4(s, p);
            }
        } else {
            for (s, e, p) in self.v6.push(n.start, n.end, id) {
                self.emit_v6(s, e, p);
            }
        }
    }

    fn emit_v4(&mut self, start: u128, place: u32) {
        self.v4_starts.push(start as u32);
        self.v4_places.push(place);
    }

    /// Writes one merged IPv6 range: whole /64 blocks go to the main list,
    /// and a /64 that the range shares with another becomes a split block.
    fn emit_v6(&mut self, start: u128, end: u128, place: u32) {
        let (s_top, s_bottom) = ((start >> 64) as u64, start as u64);
        let (e_top, e_bottom) = ((end >> 64) as u64, end as u64);
        let mut first_whole = s_top;
        if s_bottom != 0 {
            // Starts inside the block the previous range left open.
            self.sub_starts.push(s_bottom);
            self.sub_places.push(place);
            if e_top == s_top {
                if e_bottom == u64::MAX {
                    self.close_block();
                }
                return;
            }
            self.close_block();
            first_whole = s_top + 1;
        }
        let last_whole = if e_bottom == u64::MAX { Some(e_top) } else { e_top.checked_sub(1) };
        if let Some(last) = last_whole {
            if first_whole <= last {
                self.v6_main(first_whole, place);
            }
        }
        if e_bottom != u64::MAX {
            // Ends inside a block: it opens a split block for the next range.
            let block = self.split.len() as u32 - 1;
            self.v6_main(e_top, SPLIT | block);
            self.open_block = Some(e_top);
            self.sub_starts.push(0);
            self.sub_places.push(place);
        }
    }

    fn v6_main(&mut self, top: u64, place: u32) {
        let whole = place == NONE || place & SPLIT == 0;
        if whole && self.v6_places.last() == Some(&place) {
            return;
        }
        self.v6_starts.push(top);
        self.v6_places.push(place);
    }

    fn close_block(&mut self) {
        if self.open_block.take().is_some() {
            self.split.push(self.sub_starts.len() as u32);
        }
    }

    fn finish(&mut self) {
        for (s, _, p) in self.v4.finish(u32::MAX as u128) {
            self.emit_v4(s, p);
        }
        for (s, e, p) in self.v6.finish(u128::MAX) {
            self.emit_v6(s, e, p);
        }
        self.close_block();
    }

    fn summary(&mut self) -> String {
        self.finish();
        format!(
            "{} places, {} IPv4 ranges, {} IPv6 ranges ({} /64 blocks split into {} parts)",
            self.place_list.len(),
            self.v4_starts.len(),
            self.v6_starts.len(),
            self.split.len() - 1,
            self.sub_starts.len()
        )
    }

    fn write(&mut self, w: &mut impl Write) -> io::Result<()> {
        self.finish();
        let n = |v: usize| u32::try_from(v).map_err(|_| io::Error::other("too many entries for the format"));
        if self.place_list.len() >= SPLIT as usize || self.split.len() >= SPLIT as usize {
            return Err(io::Error::other("too many places for the format"));
        }
        w.write_all(MAGIC)?;
        w.write_all(&self.stamp.0.to_le_bytes())?;
        w.write_all(&self.stamp.1.to_le_bytes())?;
        for v in [self.offsets.len() - 1, self.place_list.len(), self.v4_starts.len(), self.v6_starts.len(), self.split.len() - 1, self.sub_starts.len(), self.text.len()] {
            w.write_all(&n(v)?.to_le_bytes())?;
        }
        w.write_all(&self.flags.to_le_bytes())?;
        put32(w, &self.offsets)?;
        w.write_all(&self.text)?;
        for p in &self.place_list {
            put32(w, p)?;
        }
        put32(w, &index(self.v4_starts.iter().map(|&s| (s >> 16) as usize), self.v4_starts.len()))?;
        put32(w, &self.v4_starts)?;
        put32(w, &self.v4_places)?;
        put32(w, &index(self.v6_starts.iter().map(|&s| (s >> 48) as usize), self.v6_starts.len()))?;
        for s in &self.v6_starts {
            w.write_all(&s.to_le_bytes())?;
        }
        put32(w, &self.v6_places)?;
        put32(w, &self.split)?;
        for s in &self.sub_starts {
            w.write_all(&s.to_le_bytes())?;
        }
        put32(w, &self.sub_places)
    }
}

impl Ranges {
    /// Adds a network; returns the ranges that are now final.
    fn push(&mut self, start: u128, end: u128, place: u32) -> Vec<(u128, u128, u32)> {
        let mut out = Vec::new();
        if start > self.next {
            self.extend(self.next, start - 1, NONE, &mut out);
        }
        self.extend(start, end, place, &mut out);
        match end.checked_add(1) {
            Some(n) => self.next = n,
            None => self.done = true,
        }
        out
    }

    /// Joins the range to the pending one when it continues it with the same
    /// place; otherwise the pending one is final.
    fn extend(&mut self, start: u128, end: u128, place: u32, out: &mut Vec<(u128, u128, u32)>) {
        match &mut self.pending {
            Some((_, e, p)) if *p == place && e.checked_add(1) == Some(start) => *e = end,
            pending => {
                if let Some(r) = pending.replace((start, end, place)) {
                    out.push(r);
                }
            }
        }
    }

    /// Flushes the last range, covering the rest of the space with `NONE`.
    fn finish(&mut self, max: u128) -> Vec<(u128, u128, u32)> {
        let mut out = Vec::new();
        if !self.done && self.next <= max {
            self.extend(self.next, max, NONE, &mut out);
            self.done = true;
        }
        if let Some(r) = self.pending.take() {
            out.push(r);
        }
        out
    }
}

/// For each top-16-bit bucket, how many ranges start before it.
fn index(buckets: impl Iterator<Item = usize>, len: usize) -> Vec<u32> {
    let mut counts = vec![0u32; BUCKETS];
    for b in buckets {
        counts[b + 1] += 1;
    }
    for i in 1..BUCKETS {
        counts[i] += counts[i - 1];
    }
    debug_assert_eq!(counts[BUCKETS - 1] as usize, len);
    counts
}

fn put32(w: &mut impl Write, values: &[u32]) -> io::Result<()> {
    for v in values {
        w.write_all(&v.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn v4(a: &str) -> u128 {
        u32::from(a.parse::<Ipv4Addr>().unwrap()) as u128
    }

    fn v6(a: &str) -> u128 {
        u128::from(a.parse::<Ipv6Addr>().unwrap())
    }

    /// Builds a file from networks given as (start, end, v4, place) and opens it.
    fn geo(flags: u32, nets: &[(u128, u128, bool, Option<Fields<'_>>)]) -> (tempdir::Dir, Geo) {
        let mut b = Builder::new(flags, (1, 2));
        for &(start, end, v4, place) in nets {
            b.add(Network { start, end, v4, place });
        }
        let dir = tempdir::Dir::new();
        let path = dir.path().join("t.igeo");
        let mut f = BufWriter::new(File::create(&path).unwrap());
        b.write(&mut f).unwrap();
        f.flush().unwrap();
        drop(f);
        let g = Geo::open(&path).unwrap();
        (dir, g)
    }

    const MX: Option<Fields> = Some(("MX", "PUE", "Puebla"));
    const US: Option<Fields> = Some(("US", "CA", "Mountain View"));

    #[test]
    fn ipv4_ranges_gaps_and_edges() {
        let (_d, g) = geo(0, &[(v4("1.0.0.0"), v4("1.0.0.255"), true, MX), (v4("1.0.1.0"), v4("1.0.1.255"), true, MX), (v4("8.8.8.0"), v4("8.8.8.255"), true, US), (v4("255.255.255.0"), v4("255.255.255.255"), true, US)]);
        assert_eq!(g.locate("1.0.0.0").unwrap().city, "Puebla");
        assert_eq!(g.locate("1.0.1.255").unwrap().region, "PUE");
        assert_eq!(g.locate("0.255.255.255"), None);
        assert_eq!(g.locate("1.0.2.0"), None);
        assert_eq!(g.locate("8.8.8.7").unwrap().country, "US");
        assert_eq!(g.locate("8.8.9.0"), None);
        assert_eq!(g.locate("255.255.255.255").unwrap().country, "US");
        assert_eq!(g.locate(" 8.8.8.8 ").unwrap().country, "US");
        assert_eq!(g.locate("not an address"), None);
        // Adjacent networks with the same place are one range: gap, MX, gap,
        // US, gap, US.
        assert_eq!(g.v4_starts_len(), 6);
    }

    #[test]
    fn empty_or_missing_places_answer_nothing() {
        let (_d, g) = geo(0, &[(v4("2.0.0.0"), v4("2.0.0.255"), true, Some(("", "", ""))), (v4("3.0.0.0"), v4("3.0.0.255"), true, None), (v4("4.0.0.0"), v4("4.0.0.255"), true, Some(("DE", "", "")))]);
        assert_eq!(g.locate("2.0.0.1"), None);
        assert_eq!(g.locate("3.0.0.1"), None);
        assert_eq!(g.locate("4.0.0.1"), Some(Place { country: "DE", region: "", city: "" }));
    }

    #[test]
    fn ipv6_whole_and_split_blocks() {
        let (_d, g) = geo(
            V4_SUBTREE,
            &[
                (v6("2001:db8::"), v6("2001:db8:0:ffff:ffff:ffff:ffff:ffff"), false, MX),
                // A /64 split in three: US, gap, MX, then whole blocks of MX.
                (v6("2a00::"), v6("2a00::ffff"), false, US),
                (v6("2a00::1:0"), v6("2a00:0:0:1:ffff:ffff:ffff:ffff"), false, MX),
                // Ends inside a block, and the next network starts in it.
                (v6("2a01::"), v6("2a01::7fff:ffff:ffff:ffff"), false, US),
                (v6("2a01::8000:0:0:0"), v6("2a01:0:0:1::ff"), false, MX),
            ],
        );
        assert_eq!(g.locate("2001:db8::1").unwrap().country, "MX");
        assert_eq!(g.locate("2001:db8:0:ffff::1").unwrap().country, "MX");
        assert_eq!(g.locate("2001:db8:1::"), None);
        assert_eq!(g.locate("2a00::fff0").unwrap().country, "US");
        assert_eq!(g.locate("2a00::1:0").unwrap().country, "MX");
        assert_eq!(g.locate("2a00::ffff:ffff:ffff").unwrap().country, "MX");
        assert_eq!(g.locate("2a00:0:0:1::").unwrap().country, "MX");
        assert_eq!(g.locate("2a00:0:0:2::"), None);
        assert_eq!(g.locate("2a01::7fff:ffff:ffff:ffff").unwrap().country, "US");
        assert_eq!(g.locate("2a01::8000:0:0:0").unwrap().country, "MX");
        assert_eq!(g.locate("2a01:0:0:1::ff").unwrap().country, "MX");
        assert_eq!(g.locate("2a01:0:0:1::100"), None);
        assert_eq!(g.locate("ffff::"), None);
    }

    #[test]
    fn ipv4_answers_from_ipv6_space_follow_the_flags() {
        let nets = [(v4("8.8.8.0"), v4("8.8.8.255"), true, US)];
        let (_d, all) = geo(V4_SUBTREE | ALIAS_MAPPED | ALIAS_6TO4 | ALIAS_TEREDO, &nets);
        assert_eq!(all.locate("::8.8.8.8").unwrap().country, "US");
        assert_eq!(all.locate("::ffff:8.8.8.8").unwrap().country, "US");
        assert_eq!(all.locate("2002:808:808::1").unwrap().country, "US");
        assert_eq!(all.locate("2001:0:808:808::1").unwrap().country, "US");
        let (_d, none) = geo(0, &nets);
        assert_eq!(none.locate("::ffff:8.8.8.8"), None);
        assert_eq!(none.locate("2002:808:808::1"), None);
        assert_eq!(none.locate("8.8.8.8").unwrap().country, "US");
    }

    #[test]
    fn damaged_or_foreign_files_are_refused() {
        let dir = tempdir::Dir::new();
        let p = dir.path().join("x.igeo");
        std::fs::write(&p, b"IGEO\x00\x00\x00\x01short").unwrap();
        assert!(Geo::open(&p).is_err());
        let (_d, g) = geo(0, &[(v4("1.0.0.0"), v4("1.0.0.255"), true, MX)]);
        let mut bytes = g.map.to_vec();
        bytes.pop();
        std::fs::write(&p, &bytes).unwrap();
        assert!(Geo::open(&p).err().unwrap().contains("damaged"));
    }

    impl Geo {
        fn v4_starts_len(&self) -> usize {
            self.t.n_v4
        }
    }

    /// Compares every network of a real `.mmdb` with the `maxminddb` crate:
    /// both ends of each network, the address before it, and IPv4 addresses
    /// reached through each IPv6 alias. Slow: run it in release.
    ///
    /// `INSIGHTFY_GEO_TEST_DB=geo/city.mmdb cargo test --release -p insightfy geo -- --ignored`
    #[test]
    #[ignore]
    fn same_answers_as_the_mmdb() {
        let source = PathBuf::from(std::env::var("INSIGHTFY_GEO_TEST_DB").expect("set INSIGHTFY_GEO_TEST_DB to an .mmdb file"));
        let dir = tempdir::Dir::new();
        let out = dir.path().join("t.igeo");
        let summary = build_file(&source, &out).unwrap();
        eprintln!("{summary}; {} bytes from {} bytes", std::fs::metadata(&out).unwrap().len(), std::fs::metadata(&source).unwrap().len());
        let ours = Geo::open(&out).unwrap();
        let theirs = unsafe { maxminddb::Reader::open_mmap(&source) }.unwrap();
        let expected = |ip: IpAddr| -> Option<(String, String, String)> {
            let found = theirs.lookup(ip).ok()?;
            let r: maxminddb::geoip2::City = found.decode().ok()??;
            let p = (
                r.country.iso_code.unwrap_or("").to_string(),
                r.subdivisions.first().and_then(|s| s.iso_code.or(s.names.english)).unwrap_or("").to_string(),
                r.city.names.english.unwrap_or("").to_string(),
            );
            (p != Default::default()).then_some(p)
        };
        let mut checked = 0u64;
        let mut check = |ip: IpAddr| {
            let got = ours.locate(&ip.to_string()).map(|p| (p.country.to_string(), p.region.to_string(), p.city.to_string()));
            assert_eq!(got, expected(ip), "{ip}");
            checked += 1;
        };
        for item in theirs.networks(maxminddb::WithinOptions::default().include_networks_without_data()).unwrap() {
            let net = item.unwrap().network().unwrap();
            match span(net.network(), net.prefix()) {
                (s, e, true) => {
                    let (s, e) = (s as u32, e as u32);
                    for a in [s, e, s.wrapping_sub(1), s + (e - s) / 2] {
                        check(IpAddr::V4(Ipv4Addr::from(a)));
                    }
                    // The start again through IPv4-in-IPv6 space and each alias.
                    let b = s as u128;
                    for alias in [b, 0xffff_0000_0000 | b, (0x2002u128 << 112) | (b << 80), (0x2001_0000u128 << 96) | (b << 64)] {
                        check(IpAddr::V6(Ipv6Addr::from(alias)));
                    }
                }
                (s, e, false) => {
                    for a in [s, e, s.wrapping_sub(1), s + (e - s) / 2] {
                        check(IpAddr::V6(Ipv6Addr::from(a)));
                    }
                }
            }
        }
        eprintln!("{checked} addresses compared");
    }
}

/// A directory removed when dropped, for tests.
#[cfg(test)]
mod tempdir {
    pub struct Dir(std::path::PathBuf);
    impl Dir {
        pub fn new() -> Self {
            let p = std::env::temp_dir().join(format!("insightfy-geo-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
