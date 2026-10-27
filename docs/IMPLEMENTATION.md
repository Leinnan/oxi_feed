# Implementation Status And Next Steps

What the current source tree does, and what is left for later.

## Completed Components

### Service And Storage

- One Axum service hosts the web UI, the Google Reader API, static assets,
  `/health` (no dependencies) and `/ready` (`SELECT 1`), plus two background
  workers: feed refresh and retention.
- SQLx opens SQLite (bundled, so FTS5 is always available; built without
  its global-mutex memory management, see `.cargo/config.toml`) with WAL,
  full synchronous writes, foreign keys, a five-second busy timeout,
  in-memory temp storage, an 8 MiB page cache per connection and a 1 GiB
  read memory map; `PRAGMA optimize`
  refreshes planner statistics at startup and after each retention run. The
  migrations in `migrations/` run at startup.
- Every transaction that reads before it writes starts with `BEGIN
  IMMEDIATE` (`db::write_tx`): a deferred transaction cannot upgrade its WAL
  snapshot once another connection has committed and fails at once with
  `SQLITE_BUSY`, which concurrent refreshes hit reliably.
- Templates and static files are embedded with `include_dir`;
  `OXI_FEED_TEMPLATE_DIR` / `OXI_FEED_STATIC_DIR` override them for
  development. Static URLs carry a content digest (`?v=`) and are cached as
  immutable.
- Every response carries a CSP (scripts, styles and frames self-only except the
  video embeds; images open), `nosniff`, `same-origin` referrer policy and a
  restrictive permissions policy. Only static assets are compressed (BREACH).
- Access log with trusted-proxy client IPs; graceful shutdown on SIGTERM/Ctrl-C
  waits for in-flight refreshes.

### Accounts

- First run redirects to `/bootstrap`, which creates the administrator under a
  bootstrap lock. Administrators create, disable, promote, reset and delete
  users at `/admin/users`; `OXI_FEED_REGISTRATION_ENABLED` opens `/register`.
- Argon2id passwords (8–1024 characters). Sessions are random tokens stored as
  SHA-256 with a per-session CSRF token; forms send it as a field, htmx as the
  `X-CSRF-Token` header. Anonymous forms use a double-submit cookie.
- Five failed logins lock an identity for fifteen minutes (web and API share
  the throttle). Password changes sign out other sessions. Logins and
  privileged changes are written to `audit_log`.
- A separate API password per user authenticates Google Reader clients.

### Feed Engine

- `feed::subscribe` validates the URL, fetches it, parses it as a feed or —
  for HTML pages — tries advertised `<link rel="alternate">` feeds and a few
  conventional paths. Known feeds are shared; a new subscriber gets the newest
  50 entries as unread without a fetch.
- Fetching uses one shared, pooled `reqwest` client whose DNS resolver
  (`net_policy::PolicyResolver`) wraps the injectable resolver and hands the
  connector only globally routable addresses (unless
  `OXI_FEED_ALLOW_PRIVATE_FEEDS`), so every new connection is checked; IP
  literals are checked inline. Up to five redirects are followed manually,
  `If-None-Match`/`If-Modified-Since` are sent, size and time limits are
  enforced, and `Retry-After` is honoured in both its forms.
  All-permanent redirect chains rename the feed or merge it into an existing
  one.
- Parsing uses `feed-rs` (RSS, Atom, JSON Feed; legacy encodings via the XML
  prolog) on the blocking thread pool, since parsing and sanitizing hundreds of
  entries is CPU work. Entries without ids get a deterministic id (link, else title
  hash). Future dates are clamped to fetch time.
- Content is sanitized with an ammonia allow-list; summaries are plain-text
  excerpts of sanitized HTML.
- Storing upserts by `(feed_id, guid_hash)` in one write transaction per
  refresh (together with the feed metadata and schedule): existing entries are
  looked up in bulk, new entries fan out an unread `entry_states` row to every
  subscriber, edits update content without touching read state, and every
  entry still listed is stamped `last_seen_at` in one statement. New entries
  are added to the FTS index in one statement per refresh — a per-row trigger
  made FTS5 write and merge a segment for every entry, which made storing
  ten times slower at 90 000 entries.
- The scheduler claims due feeds atomically (`locked_at`, five-minute stale
  lock), refreshes them with bounded concurrency, and backs off failing feeds
  exponentially up to a day (or `Retry-After`). Manual refreshes and new
  subscriptions take the same lock, so a feed is never fetched twice at once.
- Retention deletes entries older than `OXI_FEED_RETENTION_DAYS` that nobody
  has unread or starred, that the feed no longer lists, and that are not among
  the feed's newest 50 (one window-function query), deleting them in batches
  of 1000 per transaction; then feeds without subscribers, expired sessions
  and stale throttle rows.

### Reader

- `reader.rs` is the shared model for the UI and the API: streams (all,
  starred, feed, category, search), read filters, crawl-time bounds, keyset
  pagination, read/star updates, mark-stream-read bounded by fetch time, the
  subscription tree with unread counts, and category management.
- Listings order and page by a copy of `published_at` on `entry_states`
  (migration 0002), so every list walks an index — `(user, is_read, time)`,
  `(user, time)`, `(user, feed, is_read, time)` or the partial starred index —
  instead of sorting all of a user's states. Search walks the same index and
  checks FTS membership. `tests/query_plans.rs` guards the plans.
- The UI is a three-pane reader (sidebar, list, entry) that collapses to one
  pane on phones. htmx loads entries into the pane, updates list items out of
  band, refreshes sidebar counts via an `HX-Trigger` event, and pages the list
  on scroll. Keyboard shortcuts follow FreshRSS (`?` lists them).
- Messages are toasts (fixed, auto-dismissed): server flashes and htmx
  responses (`HX-Trigger: {"toast": …}`) share them. Mark-all-as-read works
  in place over htmx, with the form post as a fallback.
- Phones: the open entry is a history entry (Back closes it), the entry
  toolbar steps through the list, the header collapses to icons with a search
  toggle, and heights use `dvh` and safe-area insets.
- The sidebar remembers collapsed categories and its scroll position across
  refreshes; the page title carries the unread count; the theme toggle cycles
  system, light and dark.
- A thin progress bar shows htmx activity; slow forms (subscribe with
  autodiscovery, OPML import) disable their button while waiting; a failed
  subscribe re-renders the form with the address and the error.
- Search uses an FTS5 index over title, author and summary (new entries are
  indexed by `store_entries`, edits and deletes by triggers); user input is
  quoted word by word (last word as prefix).
- Entries hovered in the list, and the one after the open entry, are
  prefetched (`GET /entries/{id}?prefetch=1`, no side effects) and shown
  without a round trip; the read mark is then a separate request.
- Optional mark-read-on-scroll (user preference): an `IntersectionObserver`
  batches entries leaving the top of the list to `POST /entries/mark-read`.
- Entry labels: chips and an add field in the entry pane, a *Labels* section
  in the sidebar, a stream per label (`/tags/{id}`). Labelled entries survive
  unsubscribing and retention, like starred ones.
- Subscriptions page: add with autodiscovery, custom title, category,
  full-article preference, manual refresh, unsubscribe, categories, filter
  rules, OPML import (deferred fetching) and export.

### Extras

- **Favicons** (`feed/icons.rs`): after a successful refresh, feeds without
  a recent icon attempt (a week) get one: `<link rel="icon">` candidates of
  the site page (ranked by format and size), `/favicon.ico`, then the feed's
  own image. Bytes are fetched under the destination policy (256 KiB limit),
  accepted only when they sniff as PNG/GIF/JPEG/ICO/WebP/SVG, stored in
  `feed_icons`, and served to subscribers at `/feeds/{id}/icon?v=…` with a
  sandboxing CSP (for SVG).
- **Full articles** (`feed/extract.rs`): subscriptions can prefer full
  articles. A worker (woken after refreshes) fetches the pages of recent
  entries of such feeds, decodes them (header or `<meta>` charset), runs
  `dom_smoothie` (a Readability port), sanitizes the result like feed content
  and stores it once in `entry_extracts` (failures too, so they are not
  retried automatically). `POST /entries/{id}/full` extracts on demand;
  `?view=feed|full` switches the pane. The API serves the full article to
  subscribers who prefer it.
- **Filter rules** (`filters.rs`): per-user phrase rules (any field, title,
  author or content; all feeds, a category or a feed) that mark read or star.
  They run inside the storing transaction for new entries and, on request,
  over the user's current unread entries.
- **Labels**: `tags` and `entry_tags`; Google Reader `user/-/label/<name>`
  maps to the category of that name plus the entries labelled with it (see
  [`GREADER.md`](GREADER.md)).
- **WebSub** (`websub.rs`): with a public URL, feeds advertising a hub are
  subscribed with a per-feed random secret (in the callback path and as the
  HMAC key), leases are renewed a day early, pending requests retried after
  an hour, refusals after a day, and feeds nobody follows are unsubscribed.
  Verification echoes the challenge only for the expected topic and state;
  deliveries need a valid `X-Hub-Signature` (SHA-1/256/384/512) and are
  stored like a fetch. Pushed feeds are polled six times less often. The
  secret is redacted from the access log.
- **FreshRSS import** (`freshrss.rs`): the ZIP from FreshRSS's export (or
  one of its files) is streamed to `<database dir>/imports/` (CSRF checked
  before anything is written; `OXI_FEED_IMPORT_MAX_BYTES`) and imported by a
  background job (`import_jobs`, one per user at a time, polled by htmx;
  jobs interrupted by a restart are marked failed). Reading is capped (file
  count, 256 MiB per file, 1 GiB in total, 1 000 000 entries) while
  decompressing, not from the archive headers. The OPML becomes
  subscriptions and categories (`frss:cssFullContent` → full articles,
  equivalent `frss:filtersActionRead` searches → filter rules, muted feeds
  reported); the JSON items (`toGReader('freshrss')`: `guid`,
  `origin.feedUrl`, read/unread/starred states, `user/-/label/…`) are
  sanitized like fetched content and stored by `store::import_entries` with
  state rows for the importing user only. Imported entries are flagged; a
  fetch that does not find an entry by id adopts an imported entry with the
  same link, so history survives FreshRSS keying entries differently.
  Retention keeps feeds that have starred or labelled entries. Checked
  against a real export from the official FreshRSS Docker image (4 feeds,
  49 entries, read/unread/starred/labels, a full-content selector and
  filters): every entry, state and setting arrived, and oxi_feed's own
  fetches of the live feeds afterwards matched all 49 entries by id without
  duplicates or state changes.
- **Metrics** (`metrics.rs`): `/metrics` in the Prometheus text format,
  enabled by `OXI_FEED_METRICS_TOKEN` (bearer): fetch outcomes and duration
  histogram, new entries, extractions, WebSub deliveries, HTTP status
  classes, and database gauges.
- Styling: Tailwind CSS v4 (standalone CLI), trimmed to used classes.

### Google Reader API

See [`GREADER.md`](GREADER.md).

## Tests

- Unit tests: configuration, errors, passwords, sanitizer, parser fixtures
  (RSS, Atom, JSON Feed, ISO-8859-2, future dates), autodiscovery, URL
  validation, backoff, FTS query building, OPML round trip, item/stream ids,
  trusted proxies, embedded assets, `Retry-After` parsing.
- Integration suites (`tests/`) run the real router on a temporary database:
  `login_flow.rs` (bootstrap, CSRF, throttling, admin, sessions),
  `feed_engine.rs` (wiremock: conditional GET, edits, redirects,
  autodiscovery, size limits, SSRF blocking, backoff, retention, concurrent
  refreshes alongside reader writes),
  `reader.rs` (listing, pane, toggles, user isolation, mark-read, search,
  paging, UI subscribe and its error form, htmx mark-all, manual refresh
  lock, categories, OPML), `greader.rs` (a full client session against the
  API, user labels), `query_plans.rs` (listings use their indexes),
  `freshrss_import.rs` (export with read/unread/starred/labels, settings
  conversion, matching on later fetches, idempotence, per-user isolation,
  bad uploads, zip bomb, CSRF), `extras.rs` (filter rules, full articles,
  favicons, web labels, WebSub
  subscribe/verify/deliver/unsubscribe, metrics, prefetch and
  mark-read-on-scroll).
- `crates/oxi_feed-seed` generates a large dataset for performance checks
  (`just seed`, `just seed-serve`); `crates/oxi_feed-bench` holds the
  criterion benchmarks, the load test and the allocation profiles
  ([`PERFORMANCE.md`](PERFORMANCE.md)).

## Next Steps

- Fever API.
- Per-feed CSS selectors for full-article extraction where Readability
  guesses wrong.
- Filter rules for entries backfilled into a new subscription (they apply to
  stored and pushed entries only).
- Regular-expression filter patterns.
