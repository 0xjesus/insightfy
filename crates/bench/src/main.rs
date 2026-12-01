//! Load generator for Insightfy.
//!
//! It replays the visit a small product site produces (a pageview, the
//! sections scrolled past and the buttons clicked) from many simulated
//! visitors, each with its own address and browser, and reports how many
//! events per second the collector took and how long each request waited.
//!
//! `--format single` posts one event per request to `/api/send`.
//! `--format batch` posts the whole visit in one request to `/v1/events`,
//! which is how the tracker sends.

use clap::Parser;
use hdrhistogram::Histogram;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Parser, Clone)]
struct Args {
    /// Base URL of the collector, e.g. http://127.0.0.1:7225
    #[arg(long)]
    url: String,
    #[arg(long)]
    website: String,
    /// single = one event per request to /api/send; batch = one visit per request to /v1/events
    #[arg(long, default_value = "single")]
    format: String,
    /// Simultaneous connections.
    #[arg(long, default_value_t = 64)]
    concurrency: usize,
    /// Stop after this many seconds…
    #[arg(long)]
    duration: Option<u64>,
    /// …or after this many events.
    #[arg(long)]
    total: Option<u64>,
    /// Hold the load at this many events per second instead of going flat out.
    #[arg(long)]
    rate: Option<f64>,
    /// How many distinct visitors take turns.
    #[arg(long, default_value_t = 20_000)]
    visitors: usize,
    #[arg(long, default_value = "example.com")]
    hostname: String,
    #[arg(long, default_value = "")]
    label: String,
}

const USER_AGENTS: &[&str] = &[
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1",
    "Mozilla/5.0 (Linux; Android 14; SM-A546B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
    "Mozilla/5.0 (Linux; Android 13; moto g54 5G) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36",
    "Mozilla/5.0 (iPhone; CPU iPhone OS 17_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 Instagram 360.0.0.30.76",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:132.0) Gecko/20100101 Firefox/132.0",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0",
];
const SCREENS: &[&str] = &["390x844", "412x915", "393x873", "390x844", "1920x1080", "1440x900", "1366x768", "1536x864"];
const ENTRIES: &[(&str, &str)] = &[
    ("/", ""),
    ("/?utm_source=meta&utm_medium=paid_social&utm_campaign=launch&fbclid=IwAR0xBenchClickId", "https://l.instagram.com/"),
    ("/", "https://www.google.com/"),
    ("/?utm_source=tiktok&utm_medium=paid_social&utm_campaign=autumn&ttclid=E.C.P.bench", "https://www.tiktok.com/"),
];

/// The events of one visit to the home page, in order: (event name, data).
/// An empty name is a pageview.
fn visit_script() -> Vec<(&'static str, Value)> {
    vec![
        ("", Value::Null),
        ("section_view", json!({"section": "hero", "page": "/"})),
        ("click", json!({"id": "menu-features", "page": "/", "type": "link", "section": "header", "target": "#features", "text": "Features"})),
        ("section_view", json!({"section": "features", "page": "/"})),
        ("section_view", json!({"section": "gallery", "page": "/"})),
        ("click", json!({"id": "gallery-next", "page": "/", "type": "button", "section": "gallery", "text": "Next"})),
        ("section_view", json!({"section": "pricing", "page": "/"})),
        ("click", json!({"id": "hero-download", "page": "/", "type": "link", "section": "hero", "target": "play.google.com", "text": "Get the app"})),
    ]
}

struct Visitor {
    ip: String,
    ua: &'static str,
    screen: &'static str,
    entry: (&'static str, &'static str),
}

fn visitor(n: usize) -> Visitor {
    Visitor {
        ip: format!("189.{}.{}.{}", 128 + (n >> 16) % 64, (n >> 8) % 256, n % 250 + 2),
        ua: USER_AGENTS[n % USER_AGENTS.len()],
        screen: SCREENS[n % SCREENS.len()],
        entry: ENTRIES[n % ENTRIES.len()],
    }
}

fn single_body(args: &Args, v: &Visitor, name: &str, data: &Value) -> String {
    let mut payload = json!({
        "website": args.website,
        "hostname": args.hostname,
        "screen": v.screen,
        "language": "en-US",
        "title": "Example · Home",
        "url": v.entry.0,
        "referrer": v.entry.1,
    });
    if !name.is_empty() {
        payload["name"] = json!(name);
        payload["data"] = data.clone();
    }
    json!({"type": "event", "payload": payload}).to_string()
}

fn batch_body(args: &Args, v: &Visitor, script: &[(&'static str, Value)]) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let events: Vec<Value> = script
        .iter()
        .enumerate()
        .map(|(i, (name, data))| {
            let ts = now - (script.len() - i) as i64 * 400;
            if name.is_empty() {
                json!({"kind": "pageview", "url": v.entry.0, "referrer": v.entry.1, "title": "Example · Home", "ts": ts})
            } else {
                json!({"kind": "custom", "name": name, "url": v.entry.0, "props": data, "ts": ts})
            }
        })
        .collect();
    json!({"website": args.website, "hostname": args.hostname, "screen": v.screen, "language": "en-US", "sent_at": now, "events": events}).to_string()
}

#[derive(Default)]
struct Tally {
    requests: u64,
    events_ok: u64,
    statuses: BTreeMap<String, u64>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if args.duration.is_none() && args.total.is_none() {
        eprintln!("give --duration <seconds> or --total <events>");
        std::process::exit(2);
    }
    let batch = match args.format.as_str() {
        "single" => false,
        "batch" => true,
        other => {
            eprintln!("unknown --format {other}");
            std::process::exit(2);
        }
    };
    let endpoint = format!("{}{}", args.url.trim_end_matches('/'), if batch { "/v1/events" } else { "/api/send" });
    let client = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(args.concurrency)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http client");

    let script = Arc::new(visit_script());
    let per_request = if batch { script.len() as u64 } else { 1 };
    let claimed = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let deadline = args.duration.map(|s| started + Duration::from_secs(s));
    // With --rate, each connection sends on a fixed beat.
    let beat = args.rate.map(|eps| Duration::from_secs_f64(args.concurrency as f64 * per_request as f64 / eps));

    let mut workers = Vec::with_capacity(args.concurrency);
    for w in 0..args.concurrency {
        let (args, client, endpoint, script, claimed) = (args.clone(), client.clone(), endpoint.clone(), script.clone(), claimed.clone());
        workers.push(tokio::spawn(async move {
            let mut tally = Tally::default();
            let mut hist = Histogram::<u64>::new_with_bounds(1, 60_000_000, 3).expect("histogram");
            // Each connection owns its share of the visitors and cycles through them.
            let mut mine: Vec<Visitor> = (0..args.visitors).filter(|n| n % args.concurrency == w).map(visitor).collect();
            if mine.is_empty() {
                mine.push(visitor(w));
            }
            let mut tick = beat.map(|b| {
                let mut t = tokio::time::interval(b);
                t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
                t
            });
            let (mut who, mut step) = (0usize, 0usize);
            loop {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                if let Some(total) = args.total {
                    if claimed.fetch_add(per_request, Relaxed) >= total {
                        break;
                    }
                }
                if let Some(t) = tick.as_mut() {
                    t.tick().await;
                }
                let v = &mine[who];
                let body = if batch { batch_body(&args, v, &script) } else { single_body(&args, v, script[step].0, &script[step].1) };
                let req = client
                    .post(&endpoint)
                    .header("content-type", "application/json")
                    .header("user-agent", v.ua)
                    .header("x-forwarded-for", &v.ip)
                    .body(body);
                let sent = Instant::now();
                let outcome = match req.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        let _ = resp.bytes().await;
                        status.as_u16().to_string()
                    }
                    Err(e) if e.is_timeout() => "timeout".to_string(),
                    Err(_) => "connection_error".to_string(),
                };
                hist.record(sent.elapsed().as_micros().max(1) as u64).ok();
                tally.requests += 1;
                if outcome.starts_with('2') {
                    tally.events_ok += per_request;
                }
                *tally.statuses.entry(outcome).or_default() += 1;

                // Next event of this visit, or the next visitor.
                step += 1;
                if batch || step == script.len() {
                    step = 0;
                    who = (who + 1) % mine.len();
                }
            }
            (tally, hist)
        }));
    }

    let mut total = Tally::default();
    let mut hist = Histogram::<u64>::new_with_bounds(1, 60_000_000, 3).expect("histogram");
    for worker in workers {
        let (t, h) = worker.await.expect("worker");
        total.requests += t.requests;
        total.events_ok += t.events_ok;
        for (k, v) in t.statuses {
            *total.statuses.entry(k).or_default() += v;
        }
        hist.add(h).ok();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let ms = |q: f64| (hist.value_at_quantile(q) as f64 / 10.0).round() / 100.0;
    let report = json!({
        "label": args.label,
        "format": args.format,
        "concurrency": args.concurrency,
        "target_rate": args.rate,
        "elapsed_s": (elapsed * 100.0).round() / 100.0,
        "requests": total.requests,
        "events_ok": total.events_ok,
        "statuses": total.statuses,
        "requests_per_s": (total.requests as f64 / elapsed).round(),
        "events_per_s": (total.events_ok as f64 / elapsed).round(),
        "latency_ms": {
            "mean": (hist.mean() / 10.0).round() / 100.0,
            "p50": ms(0.50), "p90": ms(0.90), "p99": ms(0.99), "p999": ms(0.999),
            "max": (hist.max() as f64 / 10.0).round() / 100.0,
        },
    });
    println!("{report}");
}
