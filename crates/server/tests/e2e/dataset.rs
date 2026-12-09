//! A fixed week of traffic for one shop: the same events, with the same
//! timestamps, on every run. Reports over it must not change by a digit.

use crate::harness::{Stack, API_KEY, CHROME_ANDROID, CHROME_WIN, FIREFOX_LINUX, GOOGLEBOT, SAFARI_IOS, SITE};
use serde_json::{json, Value};
use std::time::Duration;

/// Monday 2026-11-02 00:00:00 UTC, in ms.
pub const WEEK_START_MS: i64 = 1_793_577_600_000;
pub const FROM: &str = "2026-11-02";
pub const TO: &str = "2026-11-09";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

const AGENTS: &[&str] = &[CHROME_WIN, SAFARI_IOS, CHROME_ANDROID, FIREFOX_LINUX];
const NON_HUMAN: &[&str] = &[GOOGLEBOT, "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; GPTBot/1.2; +https://openai.com/gptbot)", "python-requests/2.32.3"];
/// (country, region, city) as a proxy would announce them.
const PLACES: &[(&str, &str, &str)] = &[("MX", "PUE", "Puebla"), ("MX", "CMX", "Mexico City"), ("US", "TX", "Austin"), ("ES", "MD", "Madrid"), ("AR", "B", "La Plata")];
/// (screen, page width, page height): three sizes, so the heatmap's "three
/// most common sizes" has no tie to break.
const SCREENS: &[(&str, i32, i32)] = &[("1920x1080", 1920, 3200), ("390x844", 390, 4100), ("1366x768", 1366, 2900)];
const LANDINGS: &[(&str, &str)] = &[
    ("https://shop.example.com/", ""),
    ("https://shop.example.com/?utm_source=google&utm_medium=cpc&utm_campaign=fall&utm_term=boots&gclid=Cj0abc", "https://www.google.com/search?q=boots"),
    ("https://shop.example.com/blog/care-guide?utm_source=newsletter&utm_medium=email&utm_campaign=november&utm_content=hero", ""),
    ("https://shop.example.com/pricing?fbclid=IwAR0xyz#plans", "https://m.facebook.com/"),
    ("https://shop.example.com/blog/care-guide", "https://t.co/Ab12Cd"),
];
const NEXT_PAGES: &[&str] = &["/pricing", "/blog/care-guide", "/products/boots", "/products/sandals", "/signup", "/checkout", "/thanks"];
const BUTTONS: &[(&str, &str, &str, &str)] = &[
    ("a", "Pricing", "nav > a.pricing", "https://shop.example.com/pricing"),
    ("button", "Add to cart", "#add-to-cart", ""),
    ("a", "Sign up", "header a.signup", "https://shop.example.com/signup"),
    ("button", "Pay", "form#checkout button[type=submit]", ""),
    ("div", "Hero image", "section.hero > div.image", ""),
];

/// What the generator itself counted, to check the reports against
/// something other than a previous run of the same code.
#[derive(Default, Debug)]
pub struct Counted {
    pub events: u64,
    pub human_events: u64,
    pub human_pageviews: u64,
    pub human_visitors: u64,
    pub human_purchases: u64,
    pub revenue_mxn: f64,
    pub revenue_usd: f64,
    pub human_errors: u64,
    pub people: u64,
    pub requests: u64,
}

struct Visitor {
    ip: String,
    agent: &'static str,
    place: (&'static str, &'static str, &'static str),
    screen: (&'static str, i32, i32),
    language: &'static str,
    person: Option<String>,
    human: bool,
}

/// Sends the week through `/v1/events` with the API key, one request per
/// visit, and waits until ClickHouse holds every event.
pub async fn load(stack: &Stack) -> Counted {
    let mut rng = Rng(20_261_102);
    let mut counted = Counted::default();
    let mut visitors: Vec<Visitor> = Vec::new();
    for i in 0..40u64 {
        visitors.push(Visitor {
            ip: if i % 7 == 6 { format!("2001:db8:{:x}::{:x}", 16 + i, 1 + i) } else { format!("203.0.113.{}", 1 + i) },
            agent: AGENTS[(i % 4) as usize],
            place: PLACES[(i % 5) as usize],
            screen: SCREENS[(i % 3) as usize],
            language: if i % 5 < 2 { "es-MX" } else { "en-US" },
            person: if i % 4 == 0 { Some(format!("user-{i}")) } else { None },
            human: true,
        });
    }
    for (i, agent) in NON_HUMAN.iter().enumerate() {
        visitors.push(Visitor { ip: format!("198.51.100.{}", 10 + i), agent, place: ("US", "CA", "Mountain View"), screen: SCREENS[0], language: "en-US", person: None, human: false });
    }
    counted.human_visitors = 40;
    counted.people = visitors.iter().filter(|v| v.person.is_some()).count() as u64;

    for (index, v) in visitors.iter().enumerate() {
        let visits = if v.human { 1 + rng.below(3) } else { 2 };
        let mut days: Vec<u64> = (0..7).collect();
        for visit_no in 0..visits {
            // Each visit on its own day, inside the first ten minutes of a
            // half hour: a backfilled visit is the half hour its events fall in.
            let day = days.remove(rng.below(days.len() as u64) as usize);
            let mut ts = WEEK_START_MS + day as i64 * 86_400_000 + rng.below(48) as i64 * 1_800_000 + rng.below(600) as i64 * 1000;
            let mut events: Vec<Value> = Vec::new();
            let step = |rng: &mut Rng, ts: &mut i64| {
                *ts += 1_000 + rng.below(8_000) as i64;
                *ts
            };
            let (landing, referrer) = *rng.pick(LANDINGS);
            let mut url = landing.to_string();
            let mut previous = referrer.to_string();
            let pages = if v.human { 1 + rng.below(5) } else { 3 };
            for page in 0..pages {
                if page > 0 {
                    previous = url.clone();
                    url = format!("https://shop.example.com{}", NEXT_PAGES[((index as u64 + visit_no + page * 3) % NEXT_PAGES.len() as u64) as usize]);
                }
                let title = format!("Shop: {}", url.trim_start_matches("https://shop.example.com").split(['?', '#']).next().unwrap_or("/"));
                events.push(json!({"kind": "pageview", "url": url, "referrer": previous, "title": title, "ts": step(&mut rng, &mut ts)}));
                if !v.human {
                    continue;
                }
                if rng.chance(70) {
                    events.push(json!({"kind": "vitals", "url": url, "ts": step(&mut rng, &mut ts),
                        "lcp": 900 + rng.below(3000), "inp": 40 + rng.below(400), "cls": rng.below(300) as f64 / 1000.0,
                        "fcp": 500 + rng.below(1500), "ttfb": 80 + rng.below(700)}));
                }
                for _ in 0..rng.below(4) {
                    let (tag, text, selector, href) = *rng.pick(BUTTONS);
                    let (x, y) = (rng.below(v.screen.1 as u64), rng.below(v.screen.2 as u64));
                    let el = json!({"tag": tag, "text": text, "selector": selector, "href": href, "x": x, "y": y, "w": v.screen.1, "h": v.screen.2});
                    let kind = match rng.below(20) {
                        0 => "rage_click",
                        1 | 2 => "dead_click",
                        _ => "click",
                    };
                    events.push(json!({"kind": kind, "url": url, "el": el, "ts": step(&mut rng, &mut ts)}));
                    if kind == "rage_click" && rng.chance(60) {
                        events.push(json!({"kind": "rage_click", "url": url, "el": el, "ts": step(&mut rng, &mut ts)}));
                    }
                }
                if rng.chance(8) {
                    counted.human_errors += 1;
                    let (name, message) = *rng.pick(&[("TypeError", "cart is undefined"), ("RangeError", "Invalid count value"), ("TypeError", "Failed to fetch")]);
                    events.push(json!({"kind": "error", "name": name, "url": url, "ts": step(&mut rng, &mut ts),
                        "props": {"message": message, "stack": "at checkout.js:42:7", "handled": rng.chance(50)}}));
                }
                if url.ends_with("/signup") && rng.chance(60) {
                    events.push(json!({"kind": "custom", "name": "signup", "url": url, "ts": step(&mut rng, &mut ts),
                        "props": {"plan": *rng.pick(&["free", "pro", "team"]), "newsletter": rng.chance(50), "form": {"fields": 4 + rng.below(3), "variant": "b"}}}));
                }
                if url.ends_with("/thanks") {
                    let (amount, currency) = if rng.chance(70) { (199 + rng.below(1800), "MXN") } else { (19 + rng.below(90), "usd") };
                    counted.human_purchases += 1;
                    if currency == "MXN" { counted.revenue_mxn += amount as f64 } else { counted.revenue_usd += amount as f64 }
                    events.push(json!({"kind": "custom", "name": "purchase", "tag": "checkout", "url": url, "ts": step(&mut rng, &mut ts),
                        "props": {"revenue": amount, "currency": currency, "items": 1 + rng.below(4), "coupon": if rng.chance(30) { json!("FALL10") } else { Value::Null }}}));
                }
                events.push(json!({"kind": "engagement", "url": url, "ts": step(&mut rng, &mut ts),
                    "active_ms": 1500 + rng.below(90_000), "scroll_pct": 10 + rng.below(91)}));
            }
            if v.person.is_some() && visit_no == 0 {
                events.push(json!({"kind": "identify", "url": url, "ts": step(&mut rng, &mut ts), "props": {"plan": "pro"}}));
            }
            for e in &events {
                counted.events += 1;
                if v.human {
                    counted.human_events += 1;
                    if e["kind"] == "pageview" {
                        counted.human_pageviews += 1;
                    }
                }
            }
            let events: Vec<Value> = events
                .into_iter()
                .map(|mut e| {
                    e["ip"] = json!(v.ip);
                    e["user_agent"] = json!(v.agent);
                    e
                })
                .collect();
            let mut body = json!({"website": SITE, "screen": v.screen.0, "language": v.language, "events": events});
            if let Some(person) = &v.person {
                body["id"] = json!(person);
            }
            let request = stack
                .http
                .post(stack.url("/v1/events"))
                .bearer_auth(API_KEY)
                .header("cf-ipcountry", v.place.0)
                .header("cf-region-code", v.place.1)
                .header("cf-ipcity", v.place.2)
                .json(&body);
            let (status, reply) = stack.send(request).await;
            assert_eq!(status, 200, "loading the week: {reply}");
            assert_eq!(reply["accepted"].as_u64(), Some(body["events"].as_array().map(Vec::len).unwrap_or(0) as u64), "{reply}");
            assert_eq!(reply["rejected"], json!([]), "{reply}");
            counted.requests += 1;
        }
    }
    stack.wait_count("events", "1", counted.events, Duration::from_secs(60)).await;
    counted
}
