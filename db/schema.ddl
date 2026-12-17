-- Insightfy schema. The server applies it on startup, one statement at a time
-- (statements are separated by a line holding only `;;`). `{db}` is replaced by
-- the configured database name. Every statement is idempotent.

CREATE DATABASE IF NOT EXISTS {db}
;;

-- One row per thing that happened. Columns that only apply to some kinds
-- (clicks, engagement, vitals) stay at their default for the rest; with
-- LowCardinality and sparse columns that costs almost nothing on disk.
CREATE TABLE IF NOT EXISTS {db}.events
(
    website_id      UUID,
    event_id        UUID,
    -- Who: a cookieless hash that rotates monthly, the 30-minute visit, and
    -- the id the site gave us once the person logged in (empty until then).
    visitor_id      UUID,
    visit_id        UUID,
    distinct_id     String,
    ts              DateTime64(3, 'UTC'),
    received_at     DateTime64(3, 'UTC'),
    -- What: pageview | custom | click | engagement | rage_click | dead_click
    --       | error | vitals | identify | http_log
    kind            LowCardinality(String),
    name            String,
    tag             LowCardinality(String),
    -- browser = sent by the tracker, server = sent by the site's backend
    source          LowCardinality(String),
    -- Where
    hostname        LowCardinality(String),
    path            String,
    query           String,
    fragment        String,
    title           String,
    referrer_domain String,
    referrer_path   String,
    utm_source      String,
    utm_medium      String,
    utm_campaign    String,
    utm_content     String,
    utm_term        String,
    click_id_type   LowCardinality(String),
    click_id        String,
    -- With what
    browser         LowCardinality(String),
    os              LowCardinality(String),
    device          LowCardinality(String),
    screen          LowCardinality(String),
    language        LowCardinality(String),
    country         LowCardinality(String),
    region          LowCardinality(String),
    city            String,
    -- human | bot | ai_agent | automation | suspicious. Bots are kept and
    -- labelled, with the rule that matched, instead of being dropped without
    -- a trace. `suspicious`: a person's user agent with a machine's signals
    -- (webdriver, a hosting provider's address, a headless screen, no gesture).
    traffic_type    LowCardinality(String),
    bot_reason      LowCardinality(String),
    -- Click detail (click, rage_click, dead_click)
    el_tag          LowCardinality(String),
    el_text         String,
    el_selector     String,
    el_href         String,
    click_x         Int32,
    click_y         Int32,
    -- Size of the surface the click coordinates refer to: the page on the
    -- web, the screen in an app. With it, clicks from devices of different
    -- sizes can be laid over one picture.
    view_w          Int32,
    view_h          Int32,
    -- Engagement: time with the tab visible and focused, deepest scroll
    active_ms       UInt32,
    scroll_pct      UInt8,
    -- Web vitals
    lcp             Nullable(Float32),
    inp             Nullable(Float32),
    cls             Nullable(Float32),
    fcp             Nullable(Float32),
    ttfb            Nullable(Float32),
    -- Money
    revenue         Nullable(Decimal(18, 4)),
    currency        LowCardinality(String),
    -- Custom properties, flattened with dots: strings and numbers apart so
    -- numbers can be summed without casting.
    props_s         Map(LowCardinality(String), String),
    props_n         Map(LowCardinality(String), Float64)
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(ts)
ORDER BY (website_id, toDate(ts), kind, visitor_id, ts)
-- Remembers the last batches so a retried insert is not stored twice.
SETTINGS index_granularity = 8192, non_replicated_deduplication_window = 1000
;;

-- Columns added after the first release. Each statement is a no-op when the
-- column is already there.
ALTER TABLE {db}.events ADD COLUMN IF NOT EXISTS view_w Int32 AFTER click_y
;;

ALTER TABLE {db}.events ADD COLUMN IF NOT EXISTS view_h Int32 AFTER view_w
;;

ALTER TABLE {db}.events ADD COLUMN IF NOT EXISTS fragment String AFTER query
;;

-- 1 once the page saw a trusted pointer, touch, wheel or key event before the
-- event left: someone was there. A desktop visit that never moves the mouse
-- is labelled `suspicious` afterwards (see deploy/grabaciones-r2).
ALTER TABLE {db}.events ADD COLUMN IF NOT EXISTS gesture UInt8 AFTER bot_reason
;;

-- Everything that was rejected, with the stage and the reason. Nothing is
-- lost silently: a bad payload can be inspected, fixed and replayed.
CREATE TABLE IF NOT EXISTS {db}.failed_events
(
    received_at DateTime64(3, 'UTC'),
    website_id  String,
    endpoint    LowCardinality(String),
    stage       LowCardinality(String),
    reason      String,
    payload     String
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(received_at)
ORDER BY (received_at)
TTL toDateTime(received_at) + INTERVAL 90 DAY
;;

-- Anonymous visitor <-> known person. Written on identify; queries join it
-- to attach the anonymous history to the person.
CREATE TABLE IF NOT EXISTS {db}.identity_links
(
    website_id  UUID,
    visitor_id  UUID,
    distinct_id String,
    linked_at   DateTime64(3, 'UTC')
)
ENGINE = ReplacingMergeTree(linked_at)
ORDER BY (website_id, visitor_id, distinct_id)
;;

-- Session recordings: each row is one chunk of rrweb events as the browser
-- sent it. `data` is the JSON array of those events.
CREATE TABLE IF NOT EXISTS {db}.replay_chunks
(
    website_id   UUID,
    visit_id     UUID,
    visitor_id   UUID,
    received_at  DateTime64(3, 'UTC'),
    ts_start     DateTime64(3, 'UTC'),
    ts_end       DateTime64(3, 'UTC'),
    events       UInt32,
    -- 1 when the chunk holds a full snapshot of the page; a recording
    -- without one cannot be played.
    has_snapshot UInt8,
    size         UInt32,
    path         String,
    data         String CODEC(ZSTD(6))
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(received_at)
ORDER BY (website_id, visit_id, ts_start)
-- No TTL: recordings are kept at least two years. A daily job copies each
-- visit, compressed, to R2 and only removes from here what R2 already holds
-- and was checked (deploy/grabaciones-r2).
;;

-- Websites and API keys created through the admin API. The ones in the
-- config file are not stored here. A row with deleted = 1 removes it.
CREATE TABLE IF NOT EXISTS {db}.websites
(
    id         UUID,
    name       String,
    domains    Array(String),
    deleted    UInt8,
    updated_at DateTime64(3, 'UTC')
)
ENGINE = ReplacingMergeTree(updated_at)
ORDER BY id
;;

-- Only the SHA-256 of a key is kept.
CREATE TABLE IF NOT EXISTS {db}.api_keys
(
    key_hash   String,
    name       String,
    admin      UInt8,
    deleted    UInt8,
    updated_at DateTime64(3, 'UTC')
)
ENGINE = ReplacingMergeTree(updated_at)
ORDER BY key_hash
;;

-- Hourly rollup so the common dashboard numbers never scan raw events.
CREATE TABLE IF NOT EXISTS {db}.events_hourly
(
    website_id   UUID,
    hour         DateTime('UTC'),
    kind         LowCardinality(String),
    traffic_type LowCardinality(String),
    hostname     LowCardinality(String),
    path         String,
    events       SimpleAggregateFunction(sum, UInt64),
    visitors     AggregateFunction(uniq, UUID),
    visits       AggregateFunction(uniq, UUID),
    active_ms    SimpleAggregateFunction(sum, UInt64)
)
ENGINE = AggregatingMergeTree
PARTITION BY toYYYYMM(hour)
ORDER BY (website_id, hour, kind, traffic_type, hostname, path)
;;

-- A batch is sent again when its reply was lost, with the token it had the
-- first time. `events` drops the repeat; without a window of their own the
-- rollup would count it once more per attempt, and a recording would hold
-- the chunk twice. As ALTERs, so that installations made before this get it.
ALTER TABLE {db}.events_hourly MODIFY SETTING non_replicated_deduplication_window = 1000
;;
ALTER TABLE {db}.replay_chunks MODIFY SETTING non_replicated_deduplication_window = 1000
;;
ALTER TABLE {db}.failed_events MODIFY SETTING non_replicated_deduplication_window = 1000
;;

CREATE MATERIALIZED VIEW IF NOT EXISTS {db}.events_hourly_mv TO {db}.events_hourly AS
SELECT
    website_id,
    toStartOfHour(ts)        AS hour,
    kind,
    traffic_type,
    hostname,
    path,
    count()                  AS events,
    uniqState(visitor_id)    AS visitors,
    uniqState(visit_id)      AS visits,
    sum(toUInt64(active_ms)) AS active_ms
FROM {db}.events
GROUP BY website_id, hour, kind, traffic_type, hostname, path
