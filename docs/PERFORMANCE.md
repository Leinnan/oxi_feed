# Performance

How oxi_feed is measured, what was changed because of the measurements,
and what was tried without success. Every number below comes from the
tools in `crates/oxi_feed-bench`; rerun them before trusting them on other
hardware.

## Tools

| Tool | Command | Measures |
| --- | --- | --- |
| Micro benchmarks | `just bench` (criterion, `benches/engine.rs`) | parsing, sanitizing, text and article extraction, storing, filter rules |
| Request benchmarks | `just bench` (criterion, `benches/requests.rs`) | the real router in process on the seeded dataset: pages, sidebar, search, entry pane, Google Reader API, unchanged refresh, retention, static files |
| Load test | `just bench-load [--concurrency 1,8,32] [--seconds 10]` | real HTTP on 127.0.0.1, mixed workload (80% reads, 15% API, 5% read/unread writes): requests/s, p50/p95/p99, peak and final resident memory (RSS, sampled every 10 ms) |
| Allocations | `just bench-alloc` (dhat) | allocations, bytes, heap peak and peak RSS per scenario, each scenario in its own process |
| CPU profile | `just profile` (samply) | where the load test spends time |

Baselines: `just bench-save <name>` and `just bench-compare <name>`.

The dataset is the seed generator's default (`crates/oxi_feed-seed`, now a
library shared with the benchmarks): 3 users, 300 feeds, 90 000 entries,
202 500 entry states, deterministic for a given seed (read and starred
states included). The seeded database is cached in the temp directory,
keyed by the options and the migrations, so runs after the first skip the
~10 s generation. Fixtures (feeds of 50/500 entries with ~4 KB HTML each,
a 150 KB article page) are generated, not copied from real sites.

### Comparing two revisions fairly

The machine these numbers come from (Apple M5 Max, 128 GiB, macOS 26.5,
rustc 1.98.1) also ran unrelated builds during the session; run-to-run
variance under that load reached ±30–100%. Comparisons were therefore made
**A/B, interleaved**: the previous revision (`74125e2`) was checked out in a
git worktree with the same benchmark crate, both built into one target
directory, and runs alternated base → new → base → new. Where rounds
disagree both are listed. Treat single-digit-percent differences as noise.

## Results (`74125e2` → this revision)

### Load test (3 interleaved rounds each)

| Concurrency | Before req/s | After req/s | Before p50 / p99 ms | After p50 / p99 ms |
| --- | --- | --- | --- | --- |
| 1 | 356–390 | 593–710 | 2.8–2.9 / 9.5–10.8 | 1.2–1.4 / 7.7–9.3 |
| 8 | 340–369 | 3 133–3 543 | 16.6–17.7 / 114–124 | 1.8–1.9 / 12.0–13.9 |
| 32 | 359–386 | 3 638–3 954 | 81–86 / 204–220 | 7.8–8.4 / 19–21 |

Before, throughput did not grow with concurrency at all; it now scales
about 6× from 1 to 32 clients and p99 latency at 32 clients fell tenfold.

### Request benchmarks (median, first interleaved round)

| Case | Before | After |
| --- | --- | --- |
| `/` unread list | 2.86 ms | 1.30 ms |
| `/` all entries | 2.88 ms | 1.31 ms |
| feed page | 3.29 ms | 1.72 ms |
| category page | 3.23 ms | 1.55 ms |
| sidebar (every page and entry open) | 2.51 ms | 1.03 ms |
| search, common word | 7.86 ms | 6.23 ms |
| search, rare word | 4.08 ms | 2.44 ms |
| Google Reader `unread-count` | 11.46 ms | 3.81 ms |
| Google Reader `stream/contents` n=50 | 1.06 ms | 0.48 ms |
| Google Reader `stream/contents` n=1000 | 19.5 ms | 8.1 ms |
| Google Reader `stream/items/ids` n=10000 | 12.5 ms | 3.0 ms |
| refresh of an unchanged 500-entry feed (no validators) | 53–273 ms | 4–6 ms |
| retention scan (nothing to purge) | 84 ms | 82 ms |
| `/static/app.css` with `Accept-Encoding: br` | 170 µs | 2 µs |
| entry pane | 86 µs | 92 µs (noise) |
| read/unread toggle | 185 µs | 285 µs (inconclusive, see below) |

The toggle and pane rounds disagreed widely between repeats (106–1 050 µs
for the same build). Isolated in the SQLite shell, a single-row read/unread
commit costs 97–115 µs with or without the memory map and the new partial
index, so no write regression could be confirmed.

### Allocations (dhat)

| Scenario | Before allocations / bytes / peak | After |
| --- | --- | --- |
| parse 500-entry RSS | 240 820 / 51.3 MB / 8.7 MB | 223 820 / 47.9 MB / 8.7 MB |
| `/` unread list | 8 167 / 2.1 MB | 8 292 / 2.1 MB |
| entry pane | 211 / 61 KB | 215 / 61 KB |
| Google Reader `stream/contents` n=1000 | 131 861 / 24.6 MB / 17.6 MB | 23 541 / 10.0 MB / 8.7 MB |

### Engine micro benchmarks

Parsing, sanitizing and storing are dominated by html5ever/ammonia and
SQLite; between interleaved rounds they moved within noise (±10–30%),
except the text extraction (`html_to_text`, 4 KB): 26 µs → 21 µs.

## What changed, and why

1. **SQLite global mutexes (biggest win).** A CPU sample of the load test
   (`sample`/samply) showed request threads waiting in
   `pthread_mutex_lock` under `pcache1Fetch`/`pcache1Unpin` and
   `sqlite3Malloc`. libsqlite3-sys builds with
   `SQLITE_ENABLE_MEMORY_MANAGEMENT`, which puts every connection's page
   cache behind one process-wide mutex, and SQLite keeps memory statistics
   behind another. `.cargo/config.toml` now sets
   `LIBSQLITE3_FLAGS="-USQLITE_ENABLE_MEMORY_MANAGEMENT -DSQLITE_DEFAULT_MEMSTATUS=0"`
   (neither feature is used). Load test at 32 clients: ~350 → ~1 250 req/s.
2. **Memory-mapped reads.** The next sample was dominated by `pread`: each
   connection's 8 MiB cache is small next to the database, so page misses
   were syscalls. `PRAGMA mmap_size = 1 GiB` reads through a shared map:
   ~1 250 → ~2 900 req/s (and less CPU per request). SQLite only maps the
   file for reads; writes, WAL and `synchronous=FULL` durability are
   unchanged.
3. **Unread counts from a partial index** (`entry_states(user_id, feed_id)
   WHERE is_read = 0`, migration 0004). The sidebar runs on every page and
   after every entry open; counting now walks unread rows only.
4. **Unchanged documents are not processed again.** Many servers send no
   `ETag`/`Last-Modified`, so every poll downloaded, parsed and sanitized
   up to 500 entries to find nothing new. The body's blake3 digest is
   stored (`feeds.body_hash`); an identical body only re-stamps the listed
   entries. While doing this, a latent bug surfaced and was fixed: `304`
   responses never stamped `last_seen_at`, so entries a feed still listed
   could be purged after two days of 304s and come back as new. Both paths
   now stamp the entries of the last stored document
   (`feeds.listed_at`).
5. **Google Reader serialization without copies.** Items were built as
   `serde_json::Value` trees (cloning every string, including content)
   and listings fetched full rows with summaries just to page ids. Typed
   `Serialize` structs now borrow from the entries, and listings use a
   light `list_entry_refs` query (id, feed, timestamps).
6. **Constant SQL for id lists.** `IN (?, ?, …)` made a new SQL text (and
   prepared statement) for every list length, defeating sqlx's statement
   cache. Id lists are now one JSON bind: `IN (SELECT value FROM
   json_each(?))`; plans still use primary-key lookups.
7. **Precompressed static assets.** CSS, JS and SVG are brotli/gzip
   encoded once (`assets::compressed`) instead of on every request;
   `Accept-Encoding` (with `q=0`) selects the encoding, with `Vary`.
8. **Streaming text extraction.** `html_to_text` streams through the
   html5ever tokenizer instead of building a DOM, and drops script, style
   and template contents itself, which also removed a sanitizer pass per
   entry summary.
9. **Filter rules** lower-case their patterns once per batch instead of
   once per entry and rule.
10. **Guard rails:** `clippy::redundant_clone`, `needless_collect` and
    `or_fun_call` are enabled workspace-wide; `tests/query_plans.rs` keeps
    listings on their indexes.

## Memory

`just bench-alloc` runs every scenario in a child process of its own:
dhat's peak is a process-wide high-water mark, so the earlier shared
process reported the parse peak for every later scenario (the 8.7 MB
"peak" of `stream/contents` above is that carry-over). dhat only sees the
Rust heap; SQLite allocates with the C allocator and reads through its
memory map, which only the RSS column shows. The `OXI_FEED_DB_*` variables
apply to the benchmarks too, for comparisons.

### Where the memory goes

- **SQLite's memory map dominates RSS, but is not heap.** Each pooled
  connection maps the database file separately, and RSS counts a mapped
  page once per mapping, so under load RSS reads several times the
  database size (load test on the 248 MB dataset: 340–1 000 MiB peak). The
  pages are clean file cache the OS can drop. Turning the map off
  (`OXI_FEED_DB_MMAP_BYTES=0`) brings the same load to 30–80 MiB RSS but
  halves throughput (32 clients: ~3 600 → ~1 500 req/s, p99 4× worse), so
  the map stays on.
- **Page cache per connection.** With the map on, the 8 MiB cache brought
  no measurable throughput over 2 MiB (interleaved rounds, all
  concurrencies within noise), but costs heap: with the map off, the
  difference shows directly, 242 vs 82 MiB RSS at 32 clients. The default
  is now 2 MiB (`OXI_FEED_DB_CACHE_KIB=2048`), and connections idle for a
  minute close (one stays open).
- **Paths that grew with user data**, now bounded (below).

### Scenarios (heap peak per process; RSS includes mapped pages)

| Scenario | Before: heap peak / peak RSS | After |
| --- | --- | --- |
| FreshRSS import, 20 000 items (~90 MB JSON) | 271.5 MB / 427 MiB | 4.1 MB / 147 MiB |
| filter "apply now" over 90 000 entries | 12.3 MB / 141 MiB | 0.7 MB / 130 MiB |
| retention purge (73 317 entries) | 1.07 MB / 315 MiB | 0.03 MB / 265 MiB |
| 8 concurrent first fetches of 5 MB feeds | 200.0 MB / 353 MiB | 179.6 MB / 302 MiB |
| Google Reader `stream/contents` n=1000 | 6.2 MB / 76 MiB | 4.9 MB / 75 MiB |
| `/`, entry pane, next list page | unchanged (0.7 MB, 25 KB, 0.2 MB) | |

The retention purge removed the same 73 317 entries before and after.

### What changed

1. **FreshRSS import streams.** Each JSON file is deserialized straight
   from the archive entry through a byte budget (the same per-file and
   total limits, counted on bytes actually read). Items are converted one
   at a time and stored in batches of 500 through a channel of one batch.
   Previously the whole file, its parsed items, and the converted entries
   were all in memory at once. The archive is opened once per job
   instead of once per file, and the set that counts each entry once
   keeps 16-byte digests instead of `(feed URL, guid)` strings. A
   malformed file now fails the job after the entries before the error
   were stored; imports match stored entries, so rerunning is safe.
2. **Filter "apply now"** reads unread entries 500 at a time (keyset on
   the entry id) instead of every unread body at once.
3. **Retention** ranks entries per feed instead of a window over the whole
   table, so SQLite's sort and the candidate list are one feed's size.
4. **One limit for work that holds documents.** `max_concurrent_fetches`
   used to bound only the refresh worker. Manual refreshes, subscribing,
   WebSub deliveries and icon refreshes (spawned without a limit after
   every refresh) now share the same permits (`AppState::heavy_work`).
5. **WebSub** reads the body only after the path secret matched, so unknown
   callers cannot make the server buffer up to `max_feed_bytes` each, and
   hands the buffer on without copying it.
6. **Fewer copies of entry bodies.** `EntryDetail` no longer carries a
   cloned `content_html` next to the feed and full versions, which were
   up to 1 000 copies for Google Reader. Read, star and label responses
   load the entry without its body, and the article extractor and the
   refresh worker free or reuse the fetched buffer instead of keeping it
   through the store.
7. **Process:** the Tokio blocking pool is capped at 64 threads (from
   512), and the Docker image sets `MALLOC_ARENA_MAX=2` for glibc. The
   arena setting is not measured here (macOS).

### Not done

- Batching mark-all-read: its Rust heap peak is 0.2 MB, and SQLite's
  temporary list is about 10 bytes per entry; its RSS is mapped pages.
- Streaming the Google Reader JSON response: 4.9 MB peak for 1 000 items
  does not justify it.
- An allocator change (mimalloc/jemalloc) is still open; measure RSS, not
  only throughput, when trying it.
- A refresh of a 5 MB document still peaks at ~22 MB of heap (feed-rs
  model, sanitized entries); this is the largest remaining term.

## Tried or considered, not done

- **Sanitizing only new or edited entries** (a cheap first parse pass and a
  raw-content hash): the common case, an unchanged document, is already
  skipped by the body digest; for a changed document the extra complexity
  saves at most the sanitizing of entries already stored. Left out.
- **Build profile and allocator experiments** (`codegen-units = 1`,
  `lto = "fat"`, mimalloc): the machine's variance during the session was
  larger than the gains these usually bring, so no decision could be made
  from the data. Worth repeating on a quiet machine with `just bench-load`.
- **Template rendering:** Tera's interpreter was a small share of the load
  test profile; not changed.
- **Retention scan** (~80 ms every six hours): acceptable for a background
  job; not changed.
