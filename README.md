# oxi_feed

A self-hosted, multi-user RSS/Atom/JSON Feed reader in Rust, in the spirit of
[FreshRSS](https://freshrss.org/). One small binary with the templates and
assets built in, one SQLite file, a fast server-rendered web reader, and a
**Google Reader compatible API** for apps such as Reeder, NetNewsWire, ReadYou,
FeedMe and FocusReader.

## Features

- **Feeds** — RSS 0.9x/1.0/2.0, Atom and JSON Feed. Paste a feed or website
  address: feeds advertised by the page are discovered automatically.
- **Shared, deduplicated feeds** — each feed is fetched once, however many
  users follow it; read and starred state is per user.
- **Polite fetching** — conditional requests (`ETag`/`Last-Modified`),
  exponential backoff for failing feeds (honouring `Retry-After`), permanent
  redirects followed and remembered, size and time limits.
- **Safe content** — feed HTML is sanitized with an allow-list (ammonia);
  relative URLs are resolved; links open without a referrer; only YouTube
  (no-cookie) and Vimeo embeds survive. Feed requests to loopback, private and
  link-local addresses are refused (opt-in for LAN feeds).
- **Real-time where possible** — feeds that advertise a WebSub hub are
  pushed (signed deliveries) when a public URL is configured; polling slows
  down for them.
- **Full articles** — for excerpt-only feeds, subscribers can have the
  article fetched from its page and reduced to its readable content
  (Readability), automatically or per entry.
- **Reader** — three-pane layout (single pane on phones), infinite scroll,
  unread/all filter, starring, mark-all-read that spares entries arriving later,
  optional mark-read-on-scroll, full-text search (SQLite FTS5), feed icons,
  light/dark theme, FreshRSS-style keyboard shortcuts.
- **Installable** — a progressive web app: add it to the home screen or
  desktop, with swipe between entries, pull-to-refresh and a bottom action
  bar on phones, and an offline page when the server is unreachable.
- **Organisation** — categories, custom titles, entry labels, filter rules
  (mark read or star by phrase), OPML import/export, and import of a
  FreshRSS export with reading history.
- **Accounts** — first-run bootstrap of an administrator, admin-managed users
  (optional self-registration), Argon2 passwords, CSRF protection, login
  throttling, audit log, separate API password for apps.
- **Housekeeping** — retention of read entries (starred and labelled kept
  forever), cleanup of abandoned feeds and expired sessions.
- **Operations** — Prometheus metrics (`/metrics`, token-protected), health
  and readiness probes.

## Quick start

### Docker

```sh
cp .env.example .env        # adjust as needed
docker compose up -d --build
```

Open <http://127.0.0.1:8080>, create the administrator on the setup page, then
add feeds under **Feeds**. Data lives in the `oxi_feed-data` volume (`/data`).

### From source

Requires Rust 1.98.1 (pinned in `rust-toolchain.toml`) and
[`just`](https://github.com/casey/just).

```sh
just run      # http://127.0.0.1:8080, database in ./data
```

`just run` serves templates and static files from `src/` so edits show up on
reload; the release binary embeds them (`just build` → `target/dist/oxi_feed`).

## Configuration

All settings are environment variables (a `.env` file is read too); see
[`.env.example`](.env.example) for the documented list.

| Variable | Default | Meaning |
| --- | --- | --- |
| `OXI_FEED_LISTEN_ADDR` | `127.0.0.1:8080` | Listen address |
| `OXI_FEED_DATABASE_URL` | `sqlite://data/oxi_feed.db?mode=rwc` | SQLite database |
| `OXI_FEED_COOKIE_SECURE` | `false` | Set `true` behind HTTPS |
| `OXI_FEED_SESSION_DAYS` | `30` | Browser session lifetime (1–365) |
| `OXI_FEED_PUBLIC_URL` | — | Public base URL (shown as the API address; enables WebSub) |
| `OXI_FEED_TRUSTED_PROXIES` | — | Proxies whose `X-Forwarded-For` is logged |
| `OXI_FEED_REFRESH_INTERVAL_MINUTES` | `30` | Time between fetches of a feed (≥ 5) |
| `OXI_FEED_MAX_CONCURRENT_FETCHES` | `8` | Parallel feed fetches |
| `OXI_FEED_FETCH_TIMEOUT_SECS` | `20` | Per-request timeout |
| `OXI_FEED_MAX_FEED_BYTES` | `10485760` | Largest accepted feed document |
| `OXI_FEED_RETENTION_DAYS` | `90` | Purge read, unstarred entries after this |
| `OXI_FEED_ALLOW_PRIVATE_FEEDS` | `false` | Allow feeds on loopback/private networks |
| `OXI_FEED_REGISTRATION_ENABLED` | `false` | Public sign-up on `/register` |
| `OXI_FEED_USER_AGENT` | `oxi_feed/<version> …` | User-Agent for feed requests |
| `OXI_FEED_METRICS_TOKEN` | — | Bearer token enabling `/metrics` |
| `OXI_FEED_IMPORT_MAX_BYTES` | `268435456` | Largest FreshRSS export upload |
| `OXI_FEED_DB_MAX_CONNECTIONS` | `10` | SQLite connections in the pool |
| `OXI_FEED_DB_CACHE_KIB` | `2048` | SQLite page cache per connection (KiB) |
| `OXI_FEED_DB_MMAP_BYTES` | `1073741824` | Memory-mapped reads of the database file (0 disables; mapped pages count toward RSS once per connection, see `docs/PERFORMANCE.md`) |
| `RUST_LOG` | `oxi_feed=info` | Log filter |

### Behind a reverse proxy

Terminate TLS in the proxy, set `OXI_FEED_COOKIE_SECURE=true`,
`OXI_FEED_PUBLIC_URL=https://rss.example.com` and, for correct client
addresses in the access log, `OXI_FEED_TRUSTED_PROXIES`. Example (Caddy):

```
rss.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

## Moving from FreshRSS

1. In FreshRSS, open **Import / export → Export**, tick the OPML list of
   feeds, the starred and labelled articles and the articles of every feed,
   and export: FreshRSS downloads a ZIP.
2. In oxi_feed, open **Feeds → Import from FreshRSS**, choose the ZIP and
   import. A progress card shows the summary when the background job ends.

What comes along: subscriptions and categories, every exported entry with
its read or unread state, stars and labels (also for feeds you no longer
follow), *Load full articles* for feeds that used FreshRSS's full-content
selector, and auto-read filters that have an exact equivalent (one word or
a quoted phrase, optionally `intitle:` or `author:`; others are listed as
skipped). Entries are matched when oxi_feed fetches the feeds afterwards,
by id or by link, so nothing shows up twice or as unread again. Only the
importing user's state changes, and importing the same ZIP twice is
harmless. The upload limit is `OXI_FEED_IMPORT_MAX_BYTES` (256 MiB).

## Push, full articles, filters and metrics

- **WebSub**: with `OXI_FEED_PUBLIC_URL` set, feeds that advertise a hub
  (`<link rel="hub">`) are subscribed automatically; the hub must reach
  `/websub/…` on that URL. Leases are renewed, abandoned feeds are
  unsubscribed, and deliveries must carry a valid HMAC signature.
- **Full articles**: *Feeds → Edit → Load full articles* fetches the page of
  each new entry; `f` (or *Full article* in the entry) does it on demand.
  Extracts are shared by all subscribers; Google Reader clients receive the
  full article too.
- **Filter rules**: *Feeds → Filter rules* marks read or stars new entries
  whose title, author or text contains a phrase, optionally applied to the
  current unread entries.
- **Metrics**: set `OXI_FEED_METRICS_TOKEN` and scrape `/metrics` with
  `Authorization: Bearer <token>` (fetch outcomes and durations, new entries,
  extractions, WebSub deliveries, HTTP status classes, database gauges).

## Mobile and desktop apps

The web UI installs as an app by itself: **Add to Home Screen** in Safari on
iOS, **Install app** in Chrome or Edge. Installing needs HTTPS (or
`localhost`), because browsers only register service workers on secure
origins. Native readers connect through the Google Reader API:

1. In **Settings → Mobile & desktop apps**, set an API password.
2. In the app, choose **FreshRSS** or **Google Reader API** and enter
   - server: `https://rss.example.com/api/greader` (the FreshRSS path
     `/api/greader.php` works too),
   - your username and the API password.

Changing or disabling the API password signs out every app. Protocol notes:
[`docs/GREADER.md`](docs/GREADER.md).

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `j` / `k` (`n` / `p`) | Next / previous entry (loads the next page at the end) |
| `Shift`+`J` / `Shift`+`K` | Next / previous feed |
| `m` | Toggle read |
| `s` | Toggle star |
| `v` / `o` | Open the original article |
| `f` | Load the full article / back to the feed version |
| `Shift`+`A` | Mark all in the current list as read |
| `/` | Search |
| `r` | Reload |
| `Esc` | Close the entry (phones) or a dialog |
| `?` | Show the shortcuts |

On phones the entry opens over the list; the Back button or gesture closes
it, and the arrows in the entry toolbar step through the list.

## Development

```sh
just verify   # fmt-check, check, test, clippy -D warnings, rustdoc, css-check
just css      # regenerate src/static/app.css after template changes
```

Styles use Tailwind CSS v4 through its standalone CLI (no Node): put the
`tailwindcss` binary on your `PATH` or at `.tools/tailwindcss`. Only classes
used in `src/templates` and `src/static/app.js` end up in the committed,
minified `src/static/app.css`.

Layout:

| Path | Contents |
| --- | --- |
| `src/feed/` | Fetching (SSRF policy, conditional GET), parsing, sanitizing, autodiscovery, storing |
| `src/scheduler.rs`, `src/retention.rs` | Background refresh and cleanup workers |
| `src/reader.rs` | Per-user streams, read/star state, subscriptions, categories |
| `src/web/` | Server-rendered UI (Tera + htmx) |
| `src/greader/` | Google Reader API |
| `migrations/` | SQLite schema |
| `tests/` | Integration suites (wiremock-backed feed tests, UI flows, API contract, query plans) |
| `crates/oxi_feed-seed` | Dataset generator for performance work |

Performance work uses a generated dataset (`crates/oxi_feed-seed`; three
users, 300 feeds, 90 000 entries by default, stored through the real
`store_entries`): `just seed` writes `data/seed.db`, `just seed-serve` serves
it on port 3100 (sign in as `user1` / `seed-password`).
Benchmarks, a load test and allocation profiles live in
`crates/oxi_feed-bench` (`just bench`, `just bench-load`, `just bench-alloc`,
`just profile`); method and results are in
[`docs/PERFORMANCE.md`](docs/PERFORMANCE.md).
`tests/query_plans.rs` fails if an entry listing stops using its index.

Backups: `just backup` writes a cold archive of the data volume to
`backups/`; `just restore <archive>` restores it.

## License

MIT
