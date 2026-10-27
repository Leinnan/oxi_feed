//! `oxi_feed-bench`: load test and allocation profiles.
//!
//! - `oxi_feed-bench load [--concurrency 1,8,32] [--seconds 10]` serves the
//!   router on 127.0.0.1 over the seeded dataset and drives a mixed workload
//!   (80% reads, 15% Google Reader API, 5% read/unread writes) over real
//!   HTTP, reporting requests/s and latency percentiles per concurrency.
//!   It also samples the process's resident memory (RSS) during each run.
//! - `oxi_feed-bench alloc [scenario]` (build with `--features dhat`) counts
//!   heap allocations of fixed scenarios. Without a scenario it runs each one
//!   in a child process of its own, so every peak belongs to one scenario.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::time::{Duration, Instant};

use oxi_feed_bench::{BenchApp, bench_app};
use oxi_feed_seed::{AnyResult, Rng, SeedOptions};

#[cfg(feature = "dhat")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[tokio::main]
async fn main() -> AnyResult<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    if command == "alloc" {
        return alloc(args.next()).await;
    }
    let mut concurrency = vec![1_usize, 8, 32];
    let mut seconds = 10_u64;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--concurrency" => {
                concurrency = value.split(',').map(str::parse).collect::<Result<_, _>>()?;
            }
            "--seconds" => seconds = value.parse()?,
            other => return Err(format!("unknown flag {other}").into()),
        }
    }
    match command.as_str() {
        "load" => load(&concurrency, Duration::from_secs(seconds)).await,
        _ => Err(
            "usage: oxi_feed-bench load [--concurrency 1,8,32] [--seconds 10] | alloc [scenario]"
                .into(),
        ),
    }
}

/// One request of the mixed workload.
fn pick_request(
    client: &reqwest::Client,
    base: &str,
    app: &BenchApp,
    entries: &[i64],
    rng: &mut Rng,
) -> reqwest::RequestBuilder {
    let entry = entries[rng.below(entries.len() as u64) as usize];
    let reading_list = "user%2F-%2Fstate%2Fcom.google%2Freading-list";
    let roll = rng.below(100);
    let browser = |path: String| {
        client
            .get(format!("{base}{path}"))
            .header("cookie", &app.cookie)
    };
    match roll {
        0..20 => browser("/".into()),
        20..30 => browser("/?unread=0".into()),
        30..40 => browser(format!("/feeds/{}?unread=0", app.feed_id)),
        40..55 => browser("/sidebar?stream=all".into()).header("hx-request", "true"),
        55..70 => browser(format!("/entries/{entry}")).header("hx-request", "true"),
        70..80 => browser(format!("/entries/{entry}?prefetch=1")).header("hx-request", "true"),
        80..88 => client
            .get(format!(
                "{base}/api/greader/reader/api/0/unread-count?output=json"
            ))
            .header("authorization", &app.api_auth),
        88..95 => client
            .get(format!(
                "{base}/api/greader/reader/api/0/stream/contents/{reading_list}?n=50"
            ))
            .header("authorization", &app.api_auth),
        _ => client
            .post(format!("{base}/entries/{entry}/read"))
            .header("cookie", &app.cookie)
            .header("hx-request", "true")
            .header("x-csrf-token", &app.csrf)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(if roll.is_multiple_of(2) {
                "value=1"
            } else {
                "value=0"
            }),
    }
}

/// Current resident memory of this process, in bytes (0 when unknown).
fn rss_bytes() -> usize {
    memory_stats::memory_stats().map_or(0, |stats| stats.physical_mem)
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Samples the resident memory every 10 ms until dropped; `peak` returns
/// the highest sample.
struct RssSampler {
    peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl RssSampler {
    fn start() -> Self {
        use std::sync::atomic::Ordering;
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(rss_bytes()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (thread_peak, thread_stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                thread_peak.fetch_max(rss_bytes(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Self { peak, stop }
    }

    fn peak(&self) -> usize {
        self.peak
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(rss_bytes())
    }
}

impl Drop for RssSampler {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn percentile(sorted: &[u32], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    f64::from(sorted[index]) / 1000.0
}

async fn load(concurrency: &[usize], duration: Duration) -> AnyResult<()> {
    let app = std::sync::Arc::new(bench_app(&SeedOptions::default()).await?);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = app.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let entries: std::sync::Arc<Vec<i64>> = std::sync::Arc::new(
        sqlx::query_scalar(
            "SELECT entry_id FROM entry_states WHERE user_id = ?
             ORDER BY published_at DESC LIMIT 2000",
        )
        .bind(app.user_id)
        .fetch_all(&app.state.db)
        .await?,
    );
    println!("RSS after seeding: {:.1} MiB", mib(rss_bytes()));
    println!(
        "{:>11} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7} {:>13} {:>12}",
        "concurrency",
        "requests",
        "req/s",
        "p50 ms",
        "p95 ms",
        "p99 ms",
        "errors",
        "peak RSS MiB",
        "end RSS MiB"
    );
    for &workers in concurrency {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(workers)
            .build()?;
        // Warm up connections and caches.
        let warm_until = Instant::now() + Duration::from_secs(1);
        let started = Instant::now() + Duration::from_secs(1);
        let deadline = started + duration;
        let sampler = RssSampler::start();
        let mut tasks = Vec::new();
        for worker in 0..workers {
            let (client, base, app, entries) =
                (client.clone(), base.clone(), app.clone(), entries.clone());
            tasks.push(tokio::spawn(async move {
                let mut rng = Rng(0x5eed + worker as u64);
                let mut latencies: Vec<u32> = Vec::new();
                let mut errors = 0_usize;
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let request = pick_request(&client, &base, &app, &entries, &mut rng);
                    let sent = Instant::now();
                    let ok = match request.send().await {
                        Ok(response) => {
                            let ok = response.status().as_u16() < 400;
                            ok && response.bytes().await.is_ok()
                        }
                        Err(_) => false,
                    };
                    if sent < warm_until {
                        continue;
                    }
                    if ok {
                        latencies.push(sent.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
                    } else {
                        errors += 1;
                    }
                }
                (latencies, errors)
            }));
        }
        let mut latencies = Vec::new();
        let mut errors = 0;
        for task in tasks {
            let (worker_latencies, worker_errors) = task.await?;
            latencies.extend(worker_latencies);
            errors += worker_errors;
        }
        latencies.sort_unstable();
        println!(
            "{workers:>11} {:>9} {:>9.0} {:>9.2} {:>9.2} {:>9.2} {errors:>7} {:>13.1} {:>12.1}",
            latencies.len(),
            latencies.len() as f64 / duration.as_secs_f64(),
            percentile(&latencies, 0.50),
            percentile(&latencies, 0.95),
            percentile(&latencies, 0.99),
            mib(sampler.peak()),
            mib(rss_bytes()),
        );
    }
    Ok(())
}

/// Allocation scenarios, in the order `alloc` runs them.
#[cfg(feature = "dhat")]
const SCENARIOS: &[&str] = &[
    "parse_rss_500",
    "page_all_unread",
    "page_items_deep",
    "entry_pane",
    "greader_contents_1000",
    "refresh_8_feeds",
    "retention_purge",
    "filter_apply_now",
    "mark_all_read",
    "freshrss_import",
];

#[cfg(not(feature = "dhat"))]
#[allow(clippy::unused_async)] // same signature as the dhat variant
async fn alloc(_scenario: Option<String>) -> AnyResult<()> {
    Err("build with `--features dhat` to count allocations".into())
}

/// Runs every scenario in a child process of its own: dhat's peak is a
/// process-wide high-water mark, so sharing a process would report the
/// largest earlier peak for every later scenario.
#[cfg(feature = "dhat")]
async fn alloc(scenario: Option<String>) -> AnyResult<()> {
    let Some(scenario) = scenario else {
        println!(
            "{:<24} {:>12} {:>14} {:>14} {:>14}",
            "scenario", "allocations", "bytes", "peak bytes", "peak RSS MiB"
        );
        let exe = std::env::current_exe()?;
        for name in SCENARIOS {
            let status = std::process::Command::new(&exe)
                .args(["alloc", name])
                .status()?;
            if !status.success() {
                return Err(format!("scenario {name} failed").into());
            }
        }
        return Ok(());
    };
    if !SCENARIOS.contains(&scenario.as_str()) {
        return Err(format!("unknown scenario {scenario}; one of {SCENARIOS:?}").into());
    }
    let app = bench_app(&SeedOptions::default()).await?;
    let prepared = prepare(&app, &scenario).await?;
    // Warm caches (templates, prepared statements) outside the counts.
    for uri in ["/", "/?unread=0"] {
        app.send(app.get(uri, false)).await;
    }
    app.send(app.get(&format!("/entries/{}", app.entry_id), true))
        .await;

    let sampler = RssSampler::start();
    let profiler = dhat::Profiler::builder()
        .file_name(std::env::temp_dir().join(format!("oxi_feed-dhat-{scenario}.json")))
        .build();
    let before = dhat::HeapStats::get();
    run_scenario(&app, &scenario, prepared).await?;
    let after = dhat::HeapStats::get();
    println!(
        "{scenario:<24} {:>12} {:>14} {:>14} {:>14.1}",
        after.total_blocks - before.total_blocks,
        after.total_bytes - before.total_bytes,
        after.max_bytes,
        mib(sampler.peak()),
    );
    drop(profiler);
    Ok(())
}

/// Inputs a scenario needs, built before counting starts.
#[cfg(feature = "dhat")]
enum Prepared {
    None,
    Document(String),
    Feeds(Vec<i64>, Vec<wiremock::MockServer>),
    Rule(oxi_feed::filters::Rule),
    Export(std::path::PathBuf, i64),
}

#[cfg(feature = "dhat")]
async fn prepare(app: &BenchApp, scenario: &str) -> AnyResult<Prepared> {
    use oxi_feed_bench::rss_document;
    Ok(match scenario {
        "parse_rss_500" => Prepared::Document(rss_document(500, 1)),
        "refresh_8_feeds" => {
            // Eight different 1 000-entry documents (~5 MB each), first
            // fetch: everything is downloaded, parsed, sanitized and stored.
            let mut feeds = Vec::new();
            let mut servers = Vec::new();
            for seed in 0..8 {
                let server = wiremock::MockServer::start().await;
                wiremock::Mock::given(wiremock::matchers::path("/feed.xml"))
                    .respond_with(
                        wiremock::ResponseTemplate::new(200)
                            .set_body_raw(rss_document(1000, 100 + seed), "application/rss+xml"),
                    )
                    .mount(&server)
                    .await;
                let feed_id: i64 = sqlx::query_scalar(
                    "INSERT INTO feeds (url, next_fetch_at) VALUES (?, unixepoch() + 31536000)
                     RETURNING id",
                )
                .bind(format!("{}/feed.xml", server.uri()))
                .fetch_one(&app.state.db)
                .await?;
                sqlx::query("INSERT INTO subscriptions (user_id, feed_id) VALUES (?, ?)")
                    .bind(app.user_id)
                    .bind(feed_id)
                    .execute(&app.state.db)
                    .await?;
                feeds.push(feed_id);
                servers.push(server);
            }
            Prepared::Feeds(feeds, servers)
        }
        "retention_purge" => {
            // Age the dataset so the purge has real candidates.
            sqlx::query(
                "UPDATE entries SET published_at = published_at - 400 * 86400,
                                    last_seen_at = last_seen_at - 400 * 86400",
            )
            .execute(&app.state.db)
            .await?;
            sqlx::query(
                "UPDATE entry_states SET is_read = 1, published_at = published_at - 400 * 86400
                 WHERE is_starred = 0",
            )
            .execute(&app.state.db)
            .await?;
            Prepared::None
        }
        "filter_apply_now" => Prepared::Rule(
            oxi_feed::filters::create(
                &app.state.db,
                app.user_id,
                &oxi_feed::filters::NewRule {
                    scope: "all",
                    field: "content",
                    pattern: "zzz-no-match",
                    action: "star",
                },
            )
            .await?,
        ),
        "freshrss_import" => {
            let path = std::env::temp_dir().join(format!(
                "oxi_feed-bench-freshrss-{}.json",
                std::process::id()
            ));
            std::fs::write(&path, oxi_feed_bench::freshrss_export(20_000, 50, 7))?;
            let job = oxi_feed::freshrss::create_job(&app.state, app.user_id).await?;
            Prepared::Export(path, job)
        }
        _ => Prepared::None,
    })
}

#[cfg(feature = "dhat")]
async fn run_scenario(app: &BenchApp, scenario: &str, prepared: Prepared) -> AnyResult<()> {
    let reading_list = "user%2F-%2Fstate%2Fcom.google%2Freading-list";
    match (scenario, prepared) {
        ("parse_rss_500", Prepared::Document(document)) => {
            let parsed = oxi_feed::feed::parse::parse(
                document.as_bytes(),
                &oxi_feed_bench::base_url(),
                1_760_000_000,
            )?;
            std::hint::black_box(&parsed);
        }
        ("page_all_unread", _) => {
            app.send(app.get("/", false)).await;
        }
        ("page_items_deep", _) => {
            app.send(app.get(
                &format!("/?unread=0&cursor={}&fragment=items", app.deep_cursor),
                true,
            ))
            .await;
        }
        ("entry_pane", _) => {
            app.send(app.get(&format!("/entries/{}", app.entry_id), true))
                .await;
        }
        ("greader_contents_1000", _) => {
            app.send(app.api(&format!(
                "/reader/api/0/stream/contents/{reading_list}?n=1000"
            )))
            .await;
        }
        ("refresh_8_feeds", Prepared::Feeds(feeds, _servers)) => {
            let mut tasks = tokio::task::JoinSet::new();
            for feed_id in feeds {
                let state = app.state.clone();
                tasks.spawn(async move { oxi_feed::feed::refresh_feed(&state, feed_id).await });
            }
            while let Some(result) = tasks.join_next().await {
                result??;
            }
        }
        ("retention_purge", _) => {
            let purged = oxi_feed::retention::purge(&app.state).await?;
            eprintln!("retention_purge: {purged:?}");
        }
        ("filter_apply_now", Prepared::Rule(rule)) => {
            oxi_feed::filters::apply_to_unread(&app.state.db, &rule, 1_760_000_000).await?;
        }
        ("mark_all_read", _) => {
            let (status, _) = app
                .send(app.post("/mark-read", "stream=all&unread=0"))
                .await;
            if status >= 400 {
                return Err(format!("mark-read answered {status}").into());
            }
        }
        ("freshrss_import", Prepared::Export(path, job)) => {
            oxi_feed::freshrss::run(
                app.state.clone(),
                job,
                app.user_id,
                path,
                oxi_feed::freshrss::ImportOptions {
                    read_state: true,
                    starred_labels: true,
                    settings: false,
                },
            )
            .await;
            let (status, error): (String, Option<String>) =
                sqlx::query_as("SELECT status, error FROM import_jobs WHERE id = ?")
                    .bind(job)
                    .fetch_one(&app.state.db)
                    .await?;
            if status != "done" {
                return Err(format!("import {status}: {error:?}").into());
            }
        }
        (other, _) => return Err(format!("scenario {other} has no inputs").into()),
    }
    Ok(())
}
