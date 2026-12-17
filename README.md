# Insightfy

Insightfy is a self-hosted web and product analytics backend: one Rust binary that collects events, stores them in ClickHouse and answers queries about them. It has no dashboard. Each site draws its own charts from the query API.

## What it does

| Area | Behavior |
|---|---|
| Collection | `POST /api/send` (one event per request, `{type, payload}` envelope), `POST /api/batch` (an array of those, up to 500) and `POST /v1/events` (native, batched). Events are queued in memory and written to ClickHouse in batches. |
| Visitors | No cookies and no local storage. A visitor is a keyed SHA-256 of site, address, user agent and month. The address is not stored. A visit ends after 30 minutes without events. A client that keeps its own id (an app installation) sends it as `anonymous_id`, and that id identifies the visitor instead. Live visits are saved to disk every 30 seconds and restored on start, and every response carries a signed visit token that any instance accepts to continue the visit. |
| Captured by the tracker | Pageviews (including single-page navigation), every click with its element, active time and scroll depth per page, rage clicks, dead clicks, JavaScript errors, web vitals, custom events, identify. |
| Session recording | An optional recorder (`/r.js`) sends what happened on the page as rrweb events, gzipped; they are stored per visit and handed back in order for a player. What a person types is never recorded. |
| Place | Country, region and city from a local GeoIP database file (`ingest.geo_db`), or from the proxy's headers when they say the country. The address is looked up in a local file and not stored. |
| Bots and AI agents | Classified by user agent as `human`, `bot`, `ai_agent` or `automation`, stored with the rule that matched. They are kept and labelled by default; `drop_bots` discards them. |
| Rejected events | Written to `failed_events` with the stage and the reason. One malformed event in a batch does not reject the others. |
| ClickHouse outages | A batch that fails three retries is written to the spool directory and replayed every 15 seconds. Each batch carries a deduplication token that the events, the hourly rollup and the recordings all honour, so a retry or a replay stores nothing twice, also when ClickHouse did store the batch and only its reply was lost. A spooled batch that ClickHouse refuses for what is in it stays on disk, is retried less and less often, is counted in `/health`, and does not hold back the others. Insightfy also starts while ClickHouse is down: it collects, spools, and creates its schema when ClickHouse answers. |
| Rate limit | Each address may send `ingest.rate_limit_per_minute` events a minute (3,000 by default); beyond it the answer is `429`. Requests with an API key are not limited. |
| Backpressure | The queue between the handlers and the writer is bounded (`queue_capacity`). When it is full the endpoints answer `503` with `Retry-After`. A batch is admitted whole or not at all, so a `503` can be retried without storing events twice. |
| Queries | `POST /v1/query` (metrics by dimensions, filters, time granularity) and twelve reports: overview, funnel, retention, journeys, entry and exit pages, errors, raw rows, frustration, intent, heatmap, the list of recordings and one recording. Values from the caller travel to ClickHouse as bound parameters. A query the hourly rollup can answer is read from it instead of scanning the events. |
| Administration | Websites and API keys can be added and removed through the admin API while the server runs; every instance picks the change up within 10 seconds. |
| Operations | `GET /health`, `GET /metrics` (Prometheus text format), graceful shutdown that flushes the queue, `insightfy healthcheck` for a container. |

## Quick start

Requirements: Docker (for ClickHouse) and a Rust toolchain.

```bash
cp insightfy.example.toml insightfy.toml     # set secret, api_keys, websites
cp compose.env.example .env                  # set CLICKHOUSE_BIND and CLICKHOUSE_PASSWORD
docker compose up -d                         # ClickHouse, HTTP port 8123
cargo build --release
./target/release/insightfy                   # reads ./insightfy.toml, listens on port 7225
```

Insightfy creates its database and tables on startup. Put the same ClickHouse password in `insightfy.toml`. The compose file mounts [clickhouse/lean.xml](clickhouse/lean.xml), which switches off most of ClickHouse's self-diagnostic tables; on a small server they cost more CPU than the events. For a server with little memory, [clickhouse/small.xml](clickhouse/small.xml) and [clickhouse/small-users.xml](clickhouse/small-users.xml) keep ClickHouse under about 1 GB; mount the first in `config.d` and the second in `users.d`. With them ClickHouse idles at about 110 MB. For a 2 GB server shared with other services, see [Running on a small server](#running-on-a-small-server).

Add the tracker to the site:

```html
<script defer src="https://your-insightfy-host/t.js"
        data-website-id="00000000-0000-0000-0000-000000000000"></script>
```

## Tracker options

The tracker is served at `/t.js`. It reads these attributes from its own `<script>` tag.

| Attribute | Default | Usage |
|---|---|---|
| `data-website-id` | required | Id of a `[[websites]]` entry in `insightfy.toml`. |
| `data-host` | origin of the script | Base URL of the collector when it differs from where the script is served. |
| `data-domains` | any | Comma-separated hostnames on which the tracker runs. On any other hostname it sends nothing. |
| `data-autocapture` | `true` | `false` stops recording every click and dead click. Named events and rage clicks are still sent. |
| `data-before-send` | none | Name of a global function `(kind, event)` that returns the event to send, or a falsy value to drop it. |
| `data-do-not-track` | `false` | `true` makes the tracker send nothing when the browser has Do Not Track on. |
| `data-anonymous` | `false` | `true` counts the visitor without consent: no person id is sent and `identify` waits, the server cuts the address to its network (IPv4 /24, IPv6 /48) before the place lookup and the visitor hash, and that hash changes every day. Those events have `source = anonymous`. `insightfy.consent(true)` switches to a full visit (it sends the pending identify and counts the page again); `consent(false)` goes back. |
| `data-expose-as` | none | A global name. The tracker also publishes `track` and `identify` as `window[name]`, for a site whose code already calls another analytics global. |

JavaScript API: `insightfy.track(name, props)`, `insightfy.identify(id, traits)`, `insightfy.consent(granted)`, `insightfy.pageview()`, `insightfy.flush()`, `insightfy.disable()`, `insightfy.enable()`.

An element with `data-insightfy-event="name"` sends a custom event when clicked, with every `data-insightfy-event-*` attribute as a property. Clicks inside an element with `data-insightfy-ignore` are not recorded. The tracker never reads the value of an input, a textarea or a select.

## Session recorder

Add it next to the tracker. It is separate because it is heavier (81 KB, of which 78 KB are rrweb's record build) and optional:

```html
<script defer src="https://your-insightfy-host/r.js"
        data-website-id="00000000-0000-0000-0000-000000000000"></script>
```

| Attribute | Default | Usage |
|---|---|---|
| `data-website-id` | required | Same id as the tracker's. |
| `data-host` | origin of the script | Base URL of the collector. |
| `data-domains` | any | Comma-separated hostnames on which it records. |
| `data-sample` | `100` | Percentage of page loads recorded. `20` records one in five. |
| `data-mask-text` | `false` | `true` replaces all text with asterisks. |
| `data-block` | `[data-insightfy-block]` | CSS selector of elements that are not recorded at all. |
| `data-max-minutes` | `30` | Recording stops after this long on one page. |
| `data-do-not-track` | `false` | `true` records nothing when the browser has Do Not Track on. |

Inputs are always masked. The snapshot of the page is sent one second after loading, then changes every five seconds or 200 events, gzipped when the browser supports `CompressionStream`. In one recorded session of 18 seconds on a page with constant animation, 1,688 events were 1.81 MB of JSON, 207 KB gzipped.

Recordings have no `TTL`: they are kept at least two years. `deploy/grabaciones-r2/` copies each finished visit, compressed with zstd, to a private R2 bucket every day, checks it byte for byte, and only then trims ClickHouse to the last 90 days; `insightfy-grabaciones recuperar <website> <visit>` puts an older one back so it can be played. To play one, give the `events` of `/v1/reports/replay` to rrweb's `Replayer` (`@rrweb/replay`) or to `rrweb-player`. Insightfy does not include a player.

## Drawing a heatmap

`/heatmap.js` is a helper for the points of `/v1/reports/heatmap`. Put a `<canvas>` over a picture of the page or screen, with the picture's size, and call:

```js
insightfyHeatmap.draw(canvas, points, { radius: 30, opacity: 0.75 });
```

It needs nothing else. The picture is yours to provide: a screenshot, or the page itself in an iframe.

## Sending events from a backend

A request with an API key may speak for a visitor by passing the visitor's address and user agent, and may set real timestamps. These events are stored with `source = 'server'`.

```bash
curl -X POST https://your-insightfy-host/v1/events \
  -H "Authorization: Bearer $INSIGHTFY_API_KEY" \
  -d '{
    "website": "00000000-0000-0000-0000-000000000000",
    "events": [{
      "kind": "custom", "name": "subscription_renewed", "id": "user-42",
      "ip": "203.0.113.7", "user_agent": "Mozilla/5.0 ...",
      "props": {"revenue": 499, "currency": "MXN"}
    }]
  }'
```

`kind` is one of `pageview`, `custom`, `click`, `engagement`, `rage_click`, `dead_click`, `error`, `vitals`, `identify`, `http_log`. `http_log` requires an API key. A batch holds at most 200 events.

When `props` has a numeric `revenue` and a `currency`, the event is also stored in the `revenue` and `currency` columns.

## Sending events from an app

An app posts to `/api/batch` or `/v1/events` like any other client. Two things differ from a browser:

- **Identity.** A phone changes network during the day and shares its carrier's address with other phones, so address and user agent do not identify it. Generate a random id on first launch, keep it on the device and send it with every event: `anonymous_id` at the top of a `/v1/events` batch, or `anonymousId` in the payload of `/api/send` and `/api/batch`. It must be 8 to 64 letters, digits, `-` or `_`.
- **Where a tap landed.** Send the tap's position and the size of the screen. In `/v1/events` they are `el.x`, `el.y`, `el.w`, `el.h`. In the `{type, payload}` envelope, an event whose `data` has numeric `x`, `y`, `w` and `h` is stored with them as its position. The heatmap report reads these.

Screens are sent as pageviews with the screen name as path (`/closet`), which makes funnels and heatmaps work per screen.

## Query API

Every read endpoint needs `Authorization: Bearer <api key>`. All of them take the same scope:

| Field | Usage |
|---|---|
| `website` | Site id. |
| `from`, `to` | `YYYY-MM-DD` or `YYYY-MM-DD hh:mm:ss`, read in `timezone`. `to` is exclusive. |
| `timezone` | IANA name. Default `UTC`. |
| `filters` | List of `{field, op, value}`. `op` defaults to `eq`. |
| `include_bots` | Default `false`: only `traffic_type = 'human'`. |

### `POST /v1/query`

```json
{
  "website": "…", "from": "2026-11-01", "to": "2026-12-01", "timezone": "America/Mexico_City",
  "metrics": ["events", "visitors"],
  "dimensions": ["prop:seccion"],
  "granularity": "day",
  "filters": [{"field": "name", "value": "clic"}]
}
```

The reply has `rows`, `dimensions`, `stats` and `source`: `events_hourly` when the hourly rollup answered, `events` otherwise. The rollup answers a query that asks only for `events`, `visitors`, `visits`, `pageviews`, `custom_events`, `clicks`, `rage_clicks`, `dead_clicks`, `errors` or `active_seconds`, grouped and filtered only by `kind`, `traffic_type`, `hostname` or `path`, whose `from` and `to` fall on whole hours, in a time zone with a whole-hour offset. Dimension columns come back as `d0`, `d1`, … in the order requested; with a granularity the time column is `t`.

Metrics: `events`, `visitors`, `visits`, `people`, `pageviews`, `custom_events`, `clicks`, `rage_clicks`, `dead_clicks`, `errors`, `active_seconds`, `avg_active_seconds`, `avg_scroll_pct`, `revenue`, `lcp_p75`, `inp_p75`, `cls_p75`, `fcp_p75`, `ttfb_p75`, `vitals` (how many web vitals measurements). A percentile with no data is `null`.

Dimensions and filter fields: `kind`, `name`, `tag`, `source`, `hostname`, `path`, `query`, `fragment`, `title`, `referrer_domain`, `referrer_path`, `utm_source`, `utm_medium`, `utm_campaign`, `utm_content`, `utm_term`, `click_id_type`, `browser`, `os`, `device`, `screen`, `language`, `country`, `region`, `city`, `traffic_type`, `bot_reason`, `el_tag`, `el_text`, `el_selector`, `el_href`, `currency`, `distinct_id`. A custom property is written `prop:<key>` (text) or `num:<key>` (number).

Operators: `eq`, `neq`, `in`, `not_in` on any field; `contains`, `starts_with` on text; `gt`, `gte`, `lt`, `lte` on numbers (`active_ms`, `scroll_pct`, `revenue`, `click_x`, `click_y`, the web vitals, and `num:<key>`).

Two more dimensions come from the clock in the request's `timezone`: `weekday` (1 = Monday to 7 = Sunday) and `hour` (0 to 23). They group, they do not filter.

Granularity: `hour`, `day`, `week` (starting Monday), `month`. `limit` defaults to 1000 and is capped at 10000.

Order: `order_by` takes a metric, a dimension or `t`, and `"ascending": true` turns it around. Without it the rows come in time order when there is a granularity, and by the first metric, largest first, when there is none. Rows that tie follow in time and dimension order, so the same request returns the same rows in the same order, also when `limit` cuts them.

### Reports

| Endpoint | Body beyond the scope | Returns |
|---|---|---|
| `POST /v1/reports/overview` | none | Visitors, visits, pageviews, bounce rate, average visit length, average active time, average deepest scroll. |
| `POST /v1/reports/funnel` | `steps`: 2 to 12 of `{kind, name, path}`; `window_seconds` (default 86400) | Visitors that reached each step, share of the first step, drop from the previous one. |
| `POST /v1/reports/frustration` | none | The 50 elements with most rage and dead clicks, and how many visits were frustrated. A visit is frustrated when rage clicks × 2 + errors × 2 + dead clicks reaches 3. |
| `POST /v1/reports/intent` | none | Visits by intent. Low: under 5 seconds or no interaction. High: 2 or more interactions and either a custom event or 3 pageviews. Medium: the rest. |
| `POST /v1/reports/replays` | only `website`, `from`, `to`, `timezone`, `limit` (default 100) | The recorded visits of the period, newest first: `visit`, start, seconds, events, bytes, `pages` (in the order they were seen, up to 20), whether it is `playable` (it has a full snapshot) and the visitor's browser, OS, device, country and city. |
| `POST /v1/reports/replay` | `website`, `visit` | Every rrweb event of that visit, in order, as `events`. |
| `POST /v1/reports/heatmap` | `path`: the page or screen; `grid` (default 100, cells per side) | Up to 5,000 points `{x, y, n}` where `x` and `y` are fractions of the page or screen (0 to 1) and `n` the clicks there, plus total clicks, visits and the three most common sizes. Use `filters` to keep one kind of event, for example `{"field": "name", "value": "tap"}`. |
| `POST /v1/reports/retention` | none | One row per first day and day offset: `date` (the day the group was first seen, in `timezone`), `day`, `visitors` (size of the group), `returned` (how many were active that day) and `percentage`. Day 0 is the whole group. |
| `POST /v1/reports/journeys` | `steps` (2 to 6, default 4); `limit` (default 50) | The most common first pages of a visit, in order and without immediate repeats: `items` (always `steps` long, `null` where the visit ended) and `count`. Visits with one page are left out. |
| `POST /v1/reports/entry_exit` | `limit` (default 25) | `entry` and `exit`: the pages visits started and ended on, each as `{path, visits}`. |
| `POST /v1/reports/errors` | `limit` (default 20) | `occurrences`, `visits` and `issues` for the period, and `rows`: one issue per error name and message, with `id`, `occurrences`, `visits`, `first_seen` and `last_seen`. |
| `POST /v1/reports/rows` | `columns`; `props` (default false); `order`: `desc` (default) or `asc`; `limit` (default 1000, at most 50000) | The events themselves, for what a client wants to count on its side. `capped` is true when there were more rows than the limit. |

`/v1/reports/rows` returns these columns: `ts`, `kind`, `name`, `path`, `title`, `hostname`, `visitor_id`, `visit_id`, `distinct_id`, `country`, `region`, `city`, `browser`, `os`, `device`, `screen`, `language`, `referrer_domain`, `utm_source`, `utm_medium`, `utm_campaign`, `el_tag`, `el_text`, `el_selector`, `el_href`, `click_x`, `click_y`, `view_w`, `view_h`, `active_ms`, `scroll_pct`. Without `columns` it returns `ts`, `kind`, `name`, `path`, `visitor_id` and `visit_id`. `ts` is ISO 8601 in UTC. With `props: true` each row carries `props`, one object with the custom properties of the event: text as strings, numbers as numbers.

## Admin API

Needs a key listed under `admin_keys` in the config, or one created here with `"admin": true`. A key from `api_keys` gets `403`.

| Request | Body | Does |
|---|---|---|
| `GET /v1/admin/websites` | none | Lists every website and whether it comes from the config file or from this API. |
| `POST /v1/admin/websites` | `name`, `domains`, optional `id` | Creates a website, or replaces the one with that `id`. Returns the `id`. |
| `DELETE /v1/admin/websites/{id}` | none | Stops collection and queries for it. Its events stay in ClickHouse. |
| `GET /v1/admin/keys` | none | Lists the keys created here: `id`, `name`, `admin`. |
| `POST /v1/admin/keys` | `name`, optional `admin` | Creates a key and returns it. It is shown this once; only its SHA-256 is stored. |
| `DELETE /v1/admin/keys/{id}` | none | Revokes it. `id` is the 12 characters returned when it was created. |

Websites and keys defined in the config file cannot be changed through the API.

## Configuration

`insightfy.toml` in the working directory, or the path in `INSIGHTFY_CONFIG`. [insightfy.example.toml](insightfy.example.toml) lists every key with its default. The file may be missing when the secret, the keys and the ClickHouse address come from the environment, as in a container; a path given in `INSIGHTFY_CONFIG` must exist.

| Key | Default | Usage |
|---|---|---|
| `listen` | loopback address, port `7225` | Address and port. Env: `INSIGHTFY_LISTEN`. |
| `secret` | required, 16+ characters | Keys the visitor hash. Changing it makes returning visitors look new. Env: `INSIGHTFY_SECRET`. |
| `api_keys` | none | Bearer keys for the query API and for server-side events. Env: `INSIGHTFY_API_KEYS`, comma-separated. |
| `admin_keys` | none | Bearer keys that may also use the admin API. Env: `INSIGHTFY_ADMIN_KEYS`, comma-separated. |
| `clickhouse.url` | port `8123` on the loopback address | ClickHouse HTTP interface. Env: `INSIGHTFY_CLICKHOUSE_URL`. |
| `clickhouse.database` | `insightfy` | Created on startup. Env: `INSIGHTFY_CLICKHOUSE_DATABASE`. |
| `clickhouse.user`, `clickhouse.password` | `default`, empty | Env: `INSIGHTFY_CLICKHOUSE_USER`, `INSIGHTFY_CLICKHOUSE_PASSWORD`. |
| `clickhouse.max_concurrent_queries` | `8` | Read queries sent to ClickHouse at once. The rest wait their turn, so a page that asks for many numbers at the same time gets all of them. Keep it under ClickHouse's own `max_concurrent_queries`. |
| `ingest.batch_max_rows` | `50000` | Flush a batch at this many rows. |
| `ingest.batch_max_bytes` | `33554432` | Flush a batch at this many bytes. |
| `ingest.flush_interval_ms` | `500` | Flush whatever is buffered this often. |
| `ingest.max_concurrent_flushes` | `4` | Batches in flight to ClickHouse at once. |
| `ingest.queue_capacity` | `500000` | Rows waiting for the writer. Beyond it the endpoints answer `503`. |
| `ingest.queue_max_bytes` | `536870912` | Bytes those rows may add up to. The queue is full at whichever bound comes first, so its memory has a ceiling whatever the size of the events. |
| `ingest.spool_dir` | `./spool` | Where failed batches wait to be replayed, and where two small files are kept for the next start: the live visits (`visits.snapshot`) and the websites and key hashes created through the admin API (`registry.snapshot`), so that a start before ClickHouse is up knows them. Env: `INSIGHTFY_SPOOL_DIR`. |
| `ingest.visit_timeout_secs` | `1800` | Idle time that ends a visit. |
| `ingest.trust_proxy_headers` | `true` | Read the client address from `CF-Connecting-IP`, `X-Real-IP`, `X-Forwarded-For`. Set to `false` when not behind a reverse proxy. |
| `ingest.rate_limit_per_minute` | `3000` | Events one address may send per minute. `0` disables the limit. |
| `ingest.geo_db` | none | Path of a GeoIP database: an `.mmdb` file, or the `.igeo` file made from one (see [GeoIP database](#geoip-database)). Env: `INSIGHTFY_GEO_DB`. |
| `ingest.drop_bots` | `false` | Discard non-human traffic instead of storing it labelled. |
| `ingest.respect_dnt` | `false` | Skip requests that carry `DNT: 1`. |
| `[[websites]]` `id`, `name`, `domains` | none | One entry per site defined in the file; more can be added through the admin API. `domains` empty accepts any hostname; otherwise the hostname must be one of them or a subdomain. |

## Health and metrics

`GET /health` answers `200` when ClickHouse answers and the schema exists, `503` otherwise. Collection continues in both cases. The body:

| Field | Meaning |
|---|---|
| `ok`, `clickhouse` | ClickHouse answered within 3 seconds and the tables exist. |
| `queue_depth`, `queue_capacity` | Rows waiting for the writer, and the bound. |
| `queue_bytes`, `queue_max_bytes` | Their size, and the bound. |
| `spooled_batches` | Batches this process wrote to the spool and has not replayed yet. |
| `refused_batches` | Spooled batches ClickHouse answered it will not take. They stay in the spool directory; the log names each file and the reason. |

`GET /metrics` has the same figures and the counters (requests, events accepted, rejected, bots, rate limited, queue full, rows and batches written, flush errors, batches spooled and replayed) in the Prometheus text format.

`insightfy healthcheck` exits `0` when the server on this machine answers `/health`, also with `503`: a server that collects while ClickHouse is away is alive, and restarting it would help nobody. `insightfy healthcheck --strict` exits `0` only on `200`. The image uses the first as its `HEALTHCHECK`.

The scripts (`/t.js`, `/r.js`, `/heatmap.js`) are served gzipped to browsers that accept it (the tracker travels in 6 KB instead of 18 KB) and with an `ETag`, so a browser that has the script gets `304` and no body.

## Running on a small server

[deploy/small](deploy/small) runs Insightfy and ClickHouse with Docker Compose on a server shared with other services:

```bash
cd deploy/small
cp .env.example .env        # the secret, an admin key, the ClickHouse password
docker compose up -d        # builds the Insightfy image the first time
```

The Insightfy image is one static binary on `scratch`: 9 MB. It runs as an unprivileged user on a read-only filesystem and writes only under `/data`. Its port is published on the loopback address; ClickHouse is not published at all. Websites are created through the [admin API](#admin-api).

ClickHouse runs with [clickhouse/lean.xml](clickhouse/lean.xml), [clickhouse/tiny.xml](clickhouse/tiny.xml) and [clickhouse/tiny-users.xml](clickhouse/tiny-users.xml). What the last two do:

- ClickHouse's own memory is capped at 450 MB and a query at 300 MB. A large `GROUP BY` or `ORDER BY` continues on disk instead of failing.
- The 700 MB binary is neither locked in memory nor read whole at start.
- An insert is read 4,096 rows at a time and written in blocks of at most 16,384 rows or 4 MB, and a merge writes one column at a time. The memory of both then follows these numbers and not the size of the batch or of the parts.
- The server log holds warnings and errors, in at most 30 MB. `query_log` and `part_log` are kept 14 days.
- The MySQL, PostgreSQL and inter-server ports are closed, and the server's own metrics are recomputed every minute instead of every second.

[deploy/small/insightfy.toml](deploy/small/insightfy.toml) sizes Insightfy to match: batches of 10,000 rows or 8 MB, one at a time, and a queue of 32 MB.

Measured on 2026-12-09 on a laptop (Intel Core i7-14700HX), ClickHouse 25.8 limited to 768 MB and 2 cores, one run each unless a range is given:

| | Insightfy | ClickHouse |
|---|---|---|
| Memory at idle, not counting file cache | 3.5 MB | 77 MB |
| CPU at idle, share of one core | 0.2% | 3.1% |
| Memory at the peak of a flood (600,000 events as fast as 64 connections send them) | 133 MB | 198 MB |
| Memory at 2,000 events per second for 30 seconds | 11.5 MB | 142 MB |

In the flood the queue filled and two thirds of the requests were answered `503` with `Retry-After`; every event that was answered `200` was stored, 2.6 seconds after the last one. At 2,000 events per second nothing was refused and the 99th percentile of the response time was 6.5 ms.

Change the profile's insert settings only while the spool directory is empty. A spooled batch that ClickHouse had stored in part is completed, not repeated, because it is cut into the same blocks as the first time; other settings cut it differently.

## Tests

```bash
cargo test --release            # unit tests
scripts/e2e.sh                  # end to end: starts a throwaway ClickHouse in Docker
```

The end-to-end suite ([crates/server/tests/e2e](crates/server/tests/e2e)) starts the built binary against a real ClickHouse, a database per test, and speaks HTTP to it. It covers every collection endpoint and what each stores, every refusal and its reason, bots, Do Not Track, anonymous counting, visits, the rate limit, recordings, every metric, dimension, operator and report of the read API, the admin API, and what happens when ClickHouse is away, loses a reply, or the process is stopped or killed.

The reports are checked against [golden answers](crates/server/tests/e2e/golden/week.json) over a fixed week of traffic. They were written by the release before this suite existed and must not change by a digit: `INSIGHTFY_E2E_BLESS=1 scripts/e2e.sh the_fixed_week` rewrites them, which is only right when a report is meant to change. `PROFILE=small` or `PROFILE=lean` runs the suite on another ClickHouse profile; the answers are the same on all three. `CLICKHOUSE_IMAGE=clickhouse/clickhouse-server:26.11` runs it on another ClickHouse; it passes on 25.8 and on 26.11.

## Data model

[db/schema.ddl](db/schema.ddl) is the owner of the schema. It defines these tables:

- `events`: one row per event, with typed columns for what the reports group by and two maps (`props_s`, `props_n`) for custom properties.
- `failed_events`: rejected input, kept 90 days.
- `identity_links`: which visitor ids belong to which identified person.
- `events_hourly`: an hourly rollup fed by a materialized view. It has its own deduplication window, so a batch that is sent again is counted once here too.
- `websites` and `api_keys`: what the admin API created.
- `replay_chunks`: session recordings, one row per chunk the recorder sent.

## GeoIP database

Insightfy does not ship a database. Download one in `.mmdb` format and point `ingest.geo_db` at it:

- [DB-IP City Lite](https://db-ip.com/db/download/ip-to-city-lite), free under CC BY 4.0 (attribution required), no account. It has no region codes, so `region` holds the region's name.
- [GeoLite2 City](https://dev.maxmind.com/geoip/geolite2-free-geolocation-data), free with a MaxMind account under its own licence. `region` holds the ISO code.

Insightfy does not read the `.mmdb` at run time. On the first start it converts it into its own file, `<file>.igeo` next to it (or in the temporary directory if that folder is read-only), which keeps only country, region and city. Later starts open that file directly, and convert again when the `.mmdb` changes; replace it and restart to update. `ingest.geo_db` can also point at an `.igeo` file.

The `.igeo` file is mapped, not loaded: Insightfy itself holds none of it in memory, the operating system keeps the pages that lookups touch and can drop them when memory is short, and a lookup decodes nothing. Answers are identical to reading the `.mmdb`, IPv4 addresses written in IPv6 form included; a test compares the two on every network of a real file (`INSIGHTFY_GEO_TEST_DB=geo/city.mmdb cargo test --release -p insightfy geo -- --ignored`, 80.8 million addresses on DB-IP City Lite of December 2026).

The conversion takes about 13 seconds and 250 MB of memory. On a small server, convert ahead of time on another machine and copy the result:

```bash
./target/release/insightfy geo-build geo/city.mmdb geo/city.mmdb.igeo
```

Measured on DB-IP City Lite (125 MB), same machine, same addresses:

| | `.mmdb` read into memory (before) | `.igeo` mapped |
|---|---|---|
| File | 125 MB | 77 MB |
| Opening | 94 ms | under 0.1 ms |
| Memory of the process after opening | 123 MB | 0 |
| Memory after 1,000,000 lookups of 200,000 addresses | 155 MB (with the cache of answers) | 0, plus 34 MB of file pages the system can reclaim |
| One lookup, 2,000 new addresses | 3.6 µs | 1.6 µs |
| One lookup, 1,000,000 of 200,000 addresses | 577 ns | 222 ns |

## Limits of this version

- **More than one instance.** Visit state is in each process's memory. A client that sends the visit token back (the tracker does within a page, an app can always) continues its visit on any instance. A multi-page website starts each page without the token, so behind a load balancer route each address to the same instance, or the same visitor gets one visit per instance.
- **The rate limit is per instance**, in memory, and counts per address: many people behind one address (an office, a mobile carrier) share one allowance. Raise or disable it if that is your traffic.
- **Recordings are of web pages only.** There is no recorder for apps. Canvas contents and web fonts are not captured. The last chunk of a page is lost when it is over 60 KB at the moment the person leaves, because a browser will not finish a larger request while unloading; that is at most the last five seconds.
- **A heatmap needs a picture you provide.** The report returns points and `/heatmap.js` draws them; the screenshot or page under them is not stored. Positions are relative to whatever surface the client reports: a web page reports the whole document, so they follow the content; an app that reports the screen gets positions on the screen, not in scrolled content.
- **Dead clicks need a few seconds.** The tracker starts learning what changes by itself on a page after the person's first touch or key press, so that a visitor who only looks costs no work. Until it has seen an animation three times, that animation counts as a response and the click is not reported. A click whose only effect is on an element that also animates by itself, away from what was clicked, is reported as dead.
- **Reports always scan the events.** Only `/v1/query` uses the hourly rollup.

## Performance

One run on 2026-11-30, 30 seconds per row, on a laptop with an Intel Core i7-14700HX (28 hardware threads) where the load generator, Insightfy and ClickHouse 26.11 shared the machine. Each row counts events found in ClickHouse afterwards. There is one run per row, so no measure of variance.

| Setup | Events stored per second | Median response | p99 response | Peak memory of Insightfy |
|---|---|---|---|---|
| 1 core, one event per request (`/api/send`) | 67,586 | 0.83 ms | 2.57 ms | 106 MB |
| 8 threads, one event per request | 193,387 | 1.07 ms | 4.81 ms | 451 MB |
| 8 threads, one visit of 8 events per request (`/v1/events`) | 301,320 | 1.95 ms | 14.05 ms | 1,311 MB |

In the last row the collector accepted events faster than ClickHouse wrote them: the queue filled and 4.9% of the requests were answered `503`.

On disk, 30,000 of these events took 34.7 bytes each after `OPTIMIZE … FINAL`. The traffic is synthetic and repetitive, so real events will take more.

The 1-core row was measured again on 2026-12-01 with everything added since (GeoIP lookup, rate limit, visit tokens), two runs of 20 seconds: 62,996 and 68,435 events stored per second.

On 2026-12-09 the version with the small-server changes was compared with the one before it, three alternating runs of 600,000 events in batches of 8 over 64 connections, Insightfy on 2 cores, ClickHouse 25.8 with the `tiny` profile on 2 others. The machine was doing other work, so the runs vary:

| | Before | After |
|---|---|---|
| Events accepted per second | 124,000 to 195,000 | 147,000 to 224,000 |
| CPU seconds of Insightfy for the 600,000 events | 6.2 to 7.4 | 5.5 to 6.0 |
| Memory at idle, not counting file cache | 10.6 to 12.5 MB | 1.5 MB |
| Memory 30 seconds after the burst | 22 to 52 MB | 18 to 29 MB |

To measure your own setup:

```bash
./target/release/insightfy-bench --url http://<host>:7225 --website <id> --duration 30 --concurrency 64
./target/release/insightfy-bench --url http://<host>:7225 --website <id> --duration 30 --format batch
```

The generator sends `example.com` as hostname, so the site must allow it (or have an empty `domains`).

## License

MIT. See [LICENSE](LICENSE).

The recorder bundles rrweb's record build (`tracker/vendor/rrweb-record.min.js`, version 2.2.2), also MIT; its licence is in [tracker/vendor/rrweb-LICENSE.txt](tracker/vendor/rrweb-LICENSE.txt).
