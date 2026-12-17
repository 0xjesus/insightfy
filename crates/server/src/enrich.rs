//! Everything derived from the raw request: who is asking (traffic type,
//! browser, OS, device) and where they came from (URL parts, campaign tags).
//! All of it is pure string work with no I/O, so it runs on the request path.

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use percent_encoding::percent_decode_str;
use std::sync::LazyLock;

// ───────────────────────── traffic classification ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Traffic {
    /// human | ai_agent | automation | bot | suspicious
    pub kind: &'static str,
    /// The rule that matched, empty for humans. Stored with the event so a
    /// dropped or labelled request can always be explained.
    pub reason: &'static str,
}

impl Traffic {
    pub const HUMAN: Traffic = Traffic { kind: "human", reason: "" };
    pub fn is_human(&self) -> bool { self.kind == "human" }
}

/// Ordered by priority: the first table that matches wins, so `GPTBot` is an
/// AI agent and not a generic bot. Patterns are matched case-insensitively.
const AI_AGENTS: &[&str] = &[
    "gptbot", "chatgpt-user", "oai-searchbot", "claudebot", "claude-user", "claude-searchbot",
    "claude-web", "anthropic-ai", "perplexitybot", "perplexity-user", "google-extended",
    "googleother", "google-cloudvertexbot", "gemini-deep-research", "bytespider", "ccbot",
    "cohere-ai", "cohere-training-data-crawler", "meta-externalagent", "meta-externalfetcher",
    "amazonbot", "applebot-extended", "duckassistbot", "mistralai-user", "youbot", "diffbot",
    "ai2bot", "timpibot", "omgili", "imagesiftbot", "kangaroo bot", "pangubot", "novaact",
    "operator", "manus-user", "devin", "firecrawl", "tavilybot", "exabot", "phindbot",
];

const AUTOMATION: &[&str] = &[
    "headlesschrome", "phantomjs", "selenium", "puppeteer", "playwright", "webdriver",
    "cypress", "curl/", "wget/", "python-requests", "python-urllib", "python-httpx",
    "aiohttp", "httpx/", "go-http-client", "java/", "okhttp", "axios/", "node-fetch", "undici",
    "got (", "libwww-perl", "scrapy", "postmanruntime", "insomnia", "httpie", "guzzlehttp",
    "apache-httpclient", "restsharp", "dart/", "ruby", "rest-client", "faraday", "reqwest",
    "hyper/", "k6/", "oha/", "wrk", "apachebench", "vegeta", "jmeter", "locust",
];

const BOTS: &[&str] = &[
    "googlebot", "google-inspectiontool", "adsbot-google", "mediapartners-google",
    "storebot-google", "feedfetcher-google", "google-read-aloud", "google-site-verification",
    "bingbot", "bingpreview", "adidxbot", "yandexbot", "yandex.com/bots", "baiduspider", "duckduckbot", "slurp",
    "applebot", "facebookexternalhit", "facebookcatalog", "facebot", "twitterbot", "linkedinbot",
    "slackbot", "slack-imgproxy", "discordbot", "telegrambot", "whatsapp/", "pinterestbot",
    "redditbot", "skypeuripreview", "vkshare", "embedly", "quora link preview", "ahrefsbot",
    "ahrefssiteaudit", "semrushbot", "mj12bot", "dotbot", "petalbot", "seznambot",
    "ia_archiver", "archive.org_bot", "uptimerobot", "pingdom", "statuscake", "site24x7",
    "datadog", "newrelicpinger", "gtmetrix", "lighthouse", "pagespeed", "chrome-lighthouse",
    "ptst/", "screaming frog", "siteimprove", "dataforseobot", "serpstatbot", "blexbot",
    "rogerbot", "exabot", "megaindex", "zoominfobot", "censys", "shodan", "nmap", "masscan",
    "zgrab", "nuclei", "nikto", "sqlmap", "bot/", "bot;", "bot)", " bot", "-bot",
    "_bot", "crawler", "spider", "crawl", "scraper", "monitoring", "healthcheck",
];

struct Rules {
    ac: AhoCorasick,
    /// (kind, reason) for each pattern id, in priority order.
    meta: Vec<(&'static str, &'static str)>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut patterns = Vec::new();
    let mut meta = Vec::new();
    for (kind, list) in [("ai_agent", AI_AGENTS), ("automation", AUTOMATION), ("bot", BOTS)] {
        for p in list {
            patterns.push(*p);
            meta.push((kind, *p));
        }
    }
    let ac = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::Standard)
        .build(&patterns)
        .expect("static bot patterns compile");
    Rules { ac, meta }
});

pub fn classify(user_agent: &str) -> Traffic {
    let ua = user_agent.trim();
    if ua.is_empty() {
        return Traffic { kind: "bot", reason: "empty_user_agent" };
    }
    if ua.len() < 20 && !ua.contains('/') {
        return Traffic { kind: "bot", reason: "malformed_user_agent" };
    }
    // One pass over the string finds every rule that matches; the lowest
    // pattern id is the highest-priority one.
    let best = RULES.ac.find_overlapping_iter(ua).map(|m| m.pattern().as_usize()).min();
    match best {
        Some(id) => {
            let (kind, reason) = RULES.meta[id];
            Traffic { kind, reason }
        }
        None => Traffic::HUMAN,
    }
}

/// Screens no person has: what headless browsers and screenshot services
/// report. 800x600 is headless Chrome's default; 2000x2000 is a scanner
/// that also claims to be an iPhone.
const HEADLESS_SCREENS: &[&str] = &["0x0", "800x600", "2000x2000"];

/// What a browser shows beyond its user agent.
pub struct Signals<'a> {
    /// `datacenter:<provider>` when the address belongs to a hosting provider.
    pub hosting: Option<&'static str>,
    /// `navigator.webdriver` was set.
    pub webdriver: bool,
    pub screen: &'a str,
}

/// A user agent that looks like a person can still be a machine: an
/// automated browser, one running in a data center, or one with a screen
/// no device has. Those are `suspicious`, with the signal that gave them
/// away, and are left out of every report like bots.
pub fn refine(t: Traffic, s: &Signals) -> Traffic {
    if !t.is_human() {
        return t;
    }
    if s.webdriver {
        return Traffic { kind: "suspicious", reason: "webdriver" };
    }
    if let Some(reason) = s.hosting {
        return Traffic { kind: "suspicious", reason };
    }
    if HEADLESS_SCREENS.contains(&s.screen.trim()) {
        return Traffic { kind: "suspicious", reason: "headless_screen" };
    }
    t
}

// ───────────────────────────── user agent ─────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Client {
    pub browser: &'static str,
    pub os: &'static str,
    pub device: &'static str,
}

/// A deliberately small parser: it answers "which browser family, which OS,
/// what kind of device" and nothing else, which is all the reports group by.
pub fn parse_ua(ua: &str, screen: &str) -> Client {
    let has = |s: &str| ua.contains(s);

    let os = if has("Windows") {
        "Windows"
    } else if has("iPhone") || has("iPad") || has("iPod") {
        "iOS"
    } else if has("Android") {
        "Android"
    } else if has("CrOS") {
        "ChromeOS"
    } else if has("Mac OS X") || has("Macintosh") {
        "macOS"
    } else if has("Linux") || has("X11") {
        "Linux"
    } else {
        ""
    };

    // In-app webviews first: they also carry Chrome/Safari tokens.
    let browser = if has("Instagram") {
        "instagram"
    } else if has("FBAN") || has("FBAV") || has("FB_IAB") {
        "facebook"
    } else if has("musical_ly") || has("BytedanceWebview") || has("TikTok") {
        "tiktok"
    } else if has("Edg/") || has("EdgA/") || has("EdgiOS/") || has("Edge/") {
        "edge"
    } else if has("OPR/") || has("Opera") || has("OPT/") {
        "opera"
    } else if has("SamsungBrowser/") {
        "samsung"
    } else if has("YaBrowser/") {
        "yandex"
    } else if has("Firefox/") || has("FxiOS/") {
        "firefox"
    } else if has("CriOS/") {
        "chrome"
    } else if has("Chrome/") || has("Chromium/") {
        if has("; wv)") { "webview" } else { "chrome" }
    } else if has("Safari/") && has("Version/") {
        "safari"
    } else if has("AppleWebKit") && (has("iPhone") || has("iPad")) {
        "webview"
    } else if has("MSIE") || has("Trident/") {
        "ie"
    } else {
        ""
    };

    let width = screen.split(['x', 'X']).next().and_then(|w| w.trim().parse::<u32>().ok());
    // Android without "Mobile" is how a tablet's browser announces itself.
    // An app often sends a plain Android user agent from a phone, so a
    // screen narrower than a tablet's (600 points) settles it.
    let narrow = width.is_some_and(|w| w < 600);
    let device = if has("iPad") || (has("Android") && !has("Mobile") && !narrow) || has("Tablet") {
        "tablet"
    } else if has("Mobi") || has("iPhone") || has("iPod") || has("Android") {
        "mobile"
    } else {
        match (os, width) {
            ("", _) => "",
            (_, Some(w)) if w >= 1920 => "desktop",
            (_, Some(w)) if w >= 1024 => "laptop",
            (_, Some(w)) if w >= 768 => "tablet",
            (_, Some(_)) => "mobile",
            (_, None) => "desktop",
        }
    };

    Client { browser, os, device }
}

/// Traffic type and browser of a request, remembered per user agent and
/// screen. A site sees the same few hundred user agents over and over, and
/// working one out costs more than everything else done per event.
pub struct ClientCache {
    seen: dashmap::DashMap<u64, (Traffic, Client)>,
    hasher: std::hash::RandomState,
}

/// Past this many distinct user agents the cache starts again.
const CACHE_LIMIT: usize = 50_000;

impl ClientCache {
    pub fn new() -> Self {
        Self { seen: dashmap::DashMap::new(), hasher: std::hash::RandomState::new() }
    }

    pub fn get(&self, user_agent: &str, screen: &str) -> (Traffic, Client) {
        use std::hash::BuildHasher;
        let key = self.hasher.hash_one((user_agent, screen));
        if let Some(hit) = self.seen.get(&key) {
            return *hit;
        }
        let fresh = (classify(user_agent), parse_ua(user_agent, screen));
        if self.seen.len() >= CACHE_LIMIT {
            self.seen.clear();
        }
        self.seen.insert(key, fresh);
        fresh
    }
}

// ───────────────────────────── URL parts ─────────────────────────────

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UrlParts {
    pub host: String,
    pub path: String,
    pub query: String,
    /// What follows `#`, without it. Single-page apps route with it.
    pub fragment: String,
}

/// Accepts a full URL or a bare path. Never fails: analytics input is messy
/// and a strange URL is still worth recording.
pub fn split_url(raw: &str) -> UrlParts {
    let raw = raw.trim();
    let (host, rest) = match raw.find("://") {
        Some(i) => {
            let after = &raw[i + 3..];
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            let authority = &after[..end];
            let host = authority.rsplit('@').next().unwrap_or(authority);
            let host = host.split(':').next().unwrap_or(host);
            (host.to_ascii_lowercase(), &after[end..])
        }
        None => (String::new(), raw),
    };
    let (rest, fragment) = match rest.find('#') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let (path, query) = match rest.find('?') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let path = if path.is_empty() { "/" } else { path };
    UrlParts { host, path: path.to_string(), query: query.to_string(), fragment: fragment.to_string() }
}

pub fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Campaign {
    pub utm_source: String,
    pub utm_medium: String,
    pub utm_campaign: String,
    pub utm_content: String,
    pub utm_term: String,
    pub click_id_type: &'static str,
    pub click_id: String,
}

const CLICK_IDS: &[&str] = &[
    "gclid", "gbraid", "wbraid", "dclid", "fbclid", "msclkid", "ttclid", "twclid", "li_fat_id",
    "epik", "sccid", "rdt_cid",
];

fn decode(v: &str) -> String {
    let plus = v.replace('+', " ");
    percent_decode_str(&plus).decode_utf8_lossy().into_owned()
}

pub fn campaign(query: &str) -> Campaign {
    let mut c = Campaign::default();
    if query.is_empty() {
        return c;
    }
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if v.is_empty() {
            continue;
        }
        match k {
            "utm_source" => c.utm_source = decode(v),
            "utm_medium" => c.utm_medium = decode(v),
            "utm_campaign" => c.utm_campaign = decode(v),
            "utm_content" => c.utm_content = decode(v),
            "utm_term" => c.utm_term = decode(v),
            _ => {
                if c.click_id.is_empty() {
                    if let Some(name) = CLICK_IDS.iter().find(|n| **n == k) {
                        c.click_id_type = name;
                        c.click_id = decode(v);
                    }
                }
            }
        }
    }
    c
}

/// Cuts a string to at most `max` bytes without splitting a character.
pub fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME_WIN: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    const SAFARI_IOS: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
    const INSTAGRAM: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 Instagram 360.0.0.30.76";

    #[test]
    fn real_browsers_are_human() {
        for ua in [CHROME_WIN, SAFARI_IOS, INSTAGRAM] {
            assert_eq!(classify(ua), Traffic::HUMAN, "{ua}");
        }
    }

    #[test]
    fn a_person_like_browser_is_suspicious_when_its_signals_say_otherwise() {
        let base = |hosting, webdriver, screen| refine(Traffic::HUMAN, &Signals { hosting, webdriver, screen });
        assert_eq!(base(None, false, "393x873"), Traffic::HUMAN);
        assert_eq!(base(None, true, "1920x1080"), Traffic { kind: "suspicious", reason: "webdriver" });
        assert_eq!(base(Some("datacenter:aws"), false, "1920x1080"), Traffic { kind: "suspicious", reason: "datacenter:aws" });
        assert_eq!(base(None, false, "800x600"), Traffic { kind: "suspicious", reason: "headless_screen" });
        assert_eq!(base(None, false, "2000x2000"), Traffic { kind: "suspicious", reason: "headless_screen" });
        // A known bot keeps its own label.
        let bot = Traffic { kind: "bot", reason: "googlebot" };
        assert_eq!(refine(bot, &Signals { hosting: Some("datacenter:gcp"), webdriver: false, screen: "" }), bot);
    }

    #[test]
    fn a_phone_brand_ending_in_bot_is_not_a_bot() {
        let ua = "Mozilla/5.0 (Linux; Android 13; CUBOT KingKong 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36";
        assert_eq!(classify(ua), Traffic::HUMAN);
    }

    #[test]
    fn ai_agents_outrank_generic_bots() {
        let t = classify("Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; GPTBot/1.2; +https://openai.com/gptbot)");
        assert_eq!((t.kind, t.reason), ("ai_agent", "gptbot"));
        let t = classify("Mozilla/5.0 (compatible; ClaudeBot/1.0; +claudebot@anthropic.com)");
        assert_eq!(t.kind, "ai_agent");
    }

    #[test]
    fn crawlers_and_scripts_are_labelled_with_the_rule() {
        let t = classify("Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)");
        assert_eq!((t.kind, t.reason), ("bot", "googlebot"));
        assert_eq!(classify("curl/8.5.0").kind, "automation");
        assert_eq!(classify("python-requests/2.32.3").kind, "automation");
        let headless = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36";
        assert_eq!(classify(headless).reason, "headlesschrome");
        assert_eq!(classify("").reason, "empty_user_agent");
    }

    #[test]
    fn browser_os_and_device() {
        assert_eq!(parse_ua(CHROME_WIN, "1920x1080"), Client { browser: "chrome", os: "Windows", device: "desktop" });
        // A phone app with a plain Android user agent is a phone, a tablet is a tablet.
        let app = "Mozilla/5.0 (Linux; Android 14; SM-A515F) ExampleApp/1.0.10";
        assert_eq!(parse_ua(app, "412x915").device, "mobile");
        assert_eq!(parse_ua(app, "800x1280").device, "tablet");
        assert_eq!(parse_ua(app, "").device, "tablet");
        assert_eq!(parse_ua(CHROME_WIN, "1366x768"), Client { browser: "chrome", os: "Windows", device: "laptop" });
        assert_eq!(parse_ua(SAFARI_IOS, "390x844"), Client { browser: "safari", os: "iOS", device: "mobile" });
        assert_eq!(parse_ua(INSTAGRAM, "390x844").browser, "instagram");
        let ipad = "Mozilla/5.0 (iPad; CPU OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";
        assert_eq!(parse_ua(ipad, "820x1180").device, "tablet");
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";
        assert_eq!(parse_ua(edge, "").browser, "edge");
    }

    #[test]
    fn the_cache_answers_what_a_fresh_look_would() {
        let cache = ClientCache::new();
        for (ua, screen) in [(CHROME_WIN, "1920x1080"), (CHROME_WIN, "1366x768"), (SAFARI_IOS, "390x844"), ("curl/8.5.0", ""), ("", "")] {
            let expected = (classify(ua), parse_ua(ua, screen));
            assert_eq!(cache.get(ua, screen), expected, "first look: {ua}");
            assert_eq!(cache.get(ua, screen), expected, "from the cache: {ua}");
        }
    }

    #[test]
    fn urls_and_paths() {
        let u = split_url("https://www.Example.com:443/get?utm_source=meta&x=1#top");
        assert_eq!(u, UrlParts { host: "www.example.com".into(), path: "/get".into(), query: "utm_source=meta&x=1".into(), fragment: "top".into() });
        assert_eq!(split_url("/app#/settings/billing").fragment, "/settings/billing");
        assert_eq!(split_url("/plain").fragment, "");
        assert_eq!(split_url("/admin?tab=2").path, "/admin");
        assert_eq!(split_url("").path, "/");
        assert_eq!(split_url("https://example.com").path, "/");
        assert_eq!(strip_www("www.google.com"), "google.com");
    }

    #[test]
    fn campaign_tags_and_click_ids() {
        let c = campaign("utm_source=meta&utm_medium=paid+social&utm_campaign=black%20friday&fbclid=AbC123&gclid=zzz");
        assert_eq!(c.utm_source, "meta");
        assert_eq!(c.utm_medium, "paid social");
        assert_eq!(c.utm_campaign, "black friday");
        assert_eq!((c.click_id_type, c.click_id.as_str()), ("fbclid", "AbC123"));
        assert_eq!(campaign(""), Campaign::default());
    }

    #[test]
    fn clip_respects_char_boundaries() {
        assert_eq!(clip("señal", 3), "se");
        assert_eq!(clip("abc", 10), "abc");
    }
}
