# Insightfy

Insightfy is a self-hosted web and product analytics backend: one Rust binary that collects events, stores them in ClickHouse and answers queries about them. It has no dashboard. Each site draws its own charts from the query API.

## What it does

| Area | Behavior |
|---|---|
| Collection | `POST /api/send` (one event per request, `{type, payload}` envelope), `POST /api/batch` (an array of those, up to 500) and `POST /v1/events` (native, batched). Events are queued in memory and written to ClickHouse in batches. |
| Visitors | No cookies and no local storage. A visitor is a keyed SHA-256 of site, address, user agent and month. The address is not stored. A visit ends after 30 minutes without events. A client that keeps its own id (an app installation) sends it as `anonymous_id`, and that id identifies the visitor instead. |
| Captured by the tracker | Pageviews (including single-page navigation), every click with its element, active time and scroll depth per page, rage clicks, dead clicks, JavaScript errors, web vitals, custom events, identify. |
| Bots and AI agents | Classified by user agent as `human`, `bot`, `ai_agent` or `automation`, stored with the rule that matched. They are kept and labelled by default; `drop_bots` discards them. |
| Rejected events | Written to `failed_events` with the stage and the reason. One malformed event in a batch does not reject the others. |
| ClickHouse outages | A batch that fails three retries is written to the spool directory and replayed every 15 seconds. Each batch carries a deduplication token, so a replay does not store rows twice. |
| Backpressure | The queue between the handlers and the writer is bounded (`queue_capacity`). When it is full the endpoints answer `503` with `Retry-After`. A batch is admitted whole or not at all, so a `503` can be retried without storing events twice. |
| Queries | `POST /v1/query` (metrics by dimensions, filters, time granularity) and five reports: overview, funnel, frustration, intent, heatmap. Values from the caller travel to ClickHouse as bound parameters. |
| Operations | `GET /health`, `GET /metrics` (Prometheus text format), graceful shutdown that flushes the queue. |

## Quick start

Requirements: Docker (for ClickHouse) and a Rust toolchain.

```bash
cp insightfy.example.toml insightfy.toml     # set secret, api_keys, websites
cp compose.env.example .env                  # set CLICKHOUSE_BIND and CLICKHOUSE_PASSWORD
docker compose up -d                         # ClickHouse, HTTP port 8123
cargo build --release
./target/release/insightfy                   # reads ./insightfy.toml, listens on port 7225
```

Insightfy creates its database and tables on startup. Put the same ClickHouse password in `insightfy.toml`. The compose file mounts [clickhouse/lean.xml](clickhouse/lean.xml), which switches off most of ClickHouse's self-diagnostic tables; on a small server they cost more CPU than the events.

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
| `data-expose-as` | none | A global name. The tracker also publishes `track` and `identify` as `window[name]`, for a site whose code already calls another analytics global. |

JavaScript API: `insightfy.track(name, props)`, `insightfy.identify(id, traits)`, `insightfy.pageview()`, `insightfy.flush()`, `insightfy.disable()`, `insightfy.enable()`.

An element with `data-insightfy-event="name"` sends a custom event when clicked, with every `data-insightfy-event-*` attribute as a property. Clicks inside an element with `data-insightfy-ignore` are not recorded. The tracker never reads the value of an input, a textarea or a select.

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

The reply has `rows`, `dimensions` and `stats`. Dimension columns come back as `d0`, `d1`, … in the order requested; with a granularity the time column is `t`.

Metrics: `events`, `visitors`, `visits`, `people`, `pageviews`, `custom_events`, `clicks`, `rage_clicks`, `dead_clicks`, `errors`, `active_seconds`, `avg_active_seconds`, `avg_scroll_pct`, `revenue`, `lcp_p75`, `inp_p75`, `cls_p75`, `fcp_p75`, `ttfb_p75`.

Dimensions and filter fields: `kind`, `name`, `tag`, `source`, `hostname`, `path`, `query`, `title`, `referrer_domain`, `referrer_path`, `utm_source`, `utm_medium`, `utm_campaign`, `utm_content`, `utm_term`, `click_id_type`, `browser`, `os`, `device`, `screen`, `language`, `country`, `region`, `city`, `traffic_type`, `bot_reason`, `el_tag`, `el_text`, `el_selector`, `el_href`, `currency`, `distinct_id`. A custom property is written `prop:<key>` (text) or `num:<key>` (number).

Operators: `eq`, `neq`, `in`, `not_in` on any field; `contains`, `starts_with` on text; `gt`, `gte`, `lt`, `lte` on numbers (`active_ms`, `scroll_pct`, `revenue`, `click_x`, `click_y`, the web vitals, and `num:<key>`).

Granularity: `hour`, `day`, `week` (starting Monday), `month`. `limit` defaults to 1000 and is capped at 10000.

### Reports

| Endpoint | Body beyond the scope | Returns |
|---|---|---|
| `POST /v1/reports/overview` | none | Visitors, visits, pageviews, bounce rate, average visit length, average active time, average deepest scroll. |
| `POST /v1/reports/funnel` | `steps`: 2 to 12 of `{kind, name, path}`; `window_seconds` (default 86400) | Visitors that reached each step, share of the first step, drop from the previous one. |
| `POST /v1/reports/frustration` | none | The 50 elements with most rage and dead clicks, and how many visits were frustrated. A visit is frustrated when rage clicks × 2 + errors × 2 + dead clicks reaches 3. |
| `POST /v1/reports/intent` | none | Visits by intent. Low: under 5 seconds or no interaction. High: 2 or more interactions and either a custom event or 3 pageviews. Medium: the rest. |
| `POST /v1/reports/heatmap` | `path`: the page or screen; `grid` (default 100, cells per side) | Up to 5,000 points `{x, y, n}` where `x` and `y` are fractions of the page or screen (0 to 1) and `n` the clicks there, plus total clicks, visits and the three most common sizes. Use `filters` to keep one kind of event, for example `{"field": "name", "value": "tap"}`. |

## Configuration

`insightfy.toml`, or the path in `INSIGHTFY_CONFIG`. [insightfy.example.toml](insightfy.example.toml) lists every key with its default.

| Key | Default | Usage |
|---|---|---|
| `listen` | loopback address, port `7225` | Address and port. Env: `INSIGHTFY_LISTEN`. |
| `secret` | required, 16+ characters | Keys the visitor hash. Changing it makes returning visitors look new. Env: `INSIGHTFY_SECRET`. |
| `api_keys` | none | Bearer keys for the query API and for server-side events. Env: `INSIGHTFY_API_KEYS`, comma-separated. |
| `clickhouse.url` | port `8123` on the loopback address | ClickHouse HTTP interface. Env: `INSIGHTFY_CLICKHOUSE_URL`. |
| `clickhouse.database` | `insightfy` | Created on startup. Env: `INSIGHTFY_CLICKHOUSE_DATABASE`. |
| `clickhouse.user`, `clickhouse.password` | `default`, empty | Env: `INSIGHTFY_CLICKHOUSE_USER`, `INSIGHTFY_CLICKHOUSE_PASSWORD`. |
| `ingest.batch_max_rows` | `50000` | Flush a batch at this many rows. |
| `ingest.batch_max_bytes` | `33554432` | Flush a batch at this many bytes. |
| `ingest.flush_interval_ms` | `500` | Flush whatever is buffered this often. |
| `ingest.max_concurrent_flushes` | `4` | Batches in flight to ClickHouse at once. |
| `ingest.queue_capacity` | `500000` | Rows waiting for the writer. Beyond it the endpoints answer `503`. |
| `ingest.spool_dir` | `./spool` | Where failed batches wait to be replayed. |
| `ingest.visit_timeout_secs` | `1800` | Idle time that ends a visit. |
| `ingest.trust_proxy_headers` | `true` | Read the client address from `CF-Connecting-IP`, `X-Real-IP`, `X-Forwarded-For`. Set to `false` when not behind a reverse proxy. |
| `ingest.drop_bots` | `false` | Discard non-human traffic instead of storing it labelled. |
| `ingest.respect_dnt` | `false` | Skip requests that carry `DNT: 1`. |
| `[[websites]]` `id`, `name`, `domains` | none | One entry per site. `domains` empty accepts any hostname; otherwise the hostname must be one of them or a subdomain. |

## Data model

[db/schema.ddl](db/schema.ddl) is the owner of the schema. It defines four tables:

- `events`: one row per event, with typed columns for what the reports group by and two maps (`props_s`, `props_n`) for custom properties.
- `failed_events`: rejected input, kept 90 days.
- `identity_links`: which visitor ids belong to which identified person.
- `events_hourly`: an hourly rollup fed by a materialized view.

## Limits of this version

- Country, region and city come only from proxy headers (`CF-IPCountry`, `X-Vercel-IP-Country` and similar). There is no built-in GeoIP database lookup.
- Visit state lives in the memory of the process. Two instances behind a load balancer would each keep their own, and a restart starts new visits.
- There is no session recording. The heatmap report returns points; drawing them over a picture of the page or screen is the client's job. In an app the points are relative to the screen, not to scrolled content.
- The query API does not read `events_hourly` yet; every query scans `events`.
- Websites and API keys are defined in the config file; changing them needs a restart.
- No rate limiting per address.
- The fragment of a URL (`#section`) is not stored.
- A dead click is a click on something clickable after which nothing changes inside the element's own section, no node is added under `<body>`, nothing loads and the page does not scroll, for one second. A click whose only effect is somewhere else on the page is reported as dead.

## Performance

One run on 2026-11-30, 30 seconds per row, on a laptop with an Intel Core i7-14700HX (28 hardware threads) where the load generator, Insightfy and ClickHouse 26.11 shared the machine. Each row counts events found in ClickHouse afterwards. There is one run per row, so no measure of variance.

| Setup | Events stored per second | Median response | p99 response | Peak memory of Insightfy |
|---|---|---|---|---|
| 1 core, one event per request (`/api/send`) | 67,586 | 0.83 ms | 2.57 ms | 106 MB |
| 8 threads, one event per request | 193,387 | 1.07 ms | 4.81 ms | 451 MB |
| 8 threads, one visit of 8 events per request (`/v1/events`) | 301,320 | 1.95 ms | 14.05 ms | 1,311 MB |

In the last row the collector accepted events faster than ClickHouse wrote them: the queue filled and 4.9% of the requests were answered `503`.

On disk, 30,000 of these events took 34.7 bytes each after `OPTIMIZE … FINAL`. The traffic is synthetic and repetitive, so real events will take more.

To measure your own setup:

```bash
./target/release/insightfy-bench --url http://<host>:7225 --website <id> --duration 30 --concurrency 64
./target/release/insightfy-bench --url http://<host>:7225 --website <id> --duration 30 --format batch
```

The generator sends `example.com` as hostname, so the site must allow it (or have an empty `domains`).

## License

MIT. See [LICENSE](LICENSE).
