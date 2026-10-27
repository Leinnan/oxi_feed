//! `oxi_feed-bench`: load test and allocation profiles.
//!
//! - `oxi_feed-bench load [--concurrency 1,8,32] [--seconds 10]` serves the
//!   router on 127.0.0.1 over the seeded dataset and drives a mixed workload
//!   (80% reads, 15% Google Reader API, 5% read/unread writes) over real
//!   HTTP, reporting requests/s and latency percentiles per concurrency.
//! - `oxi_feed-bench alloc` (build with `--features dhat`) counts heap
//!   allocations of fixed scenarios.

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
        "alloc" => alloc().await,
        _ => Err("usage: oxi_feed-bench load|alloc [--concurrency 1,8,32] [--seconds 10]".into()),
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
    println!(
        "{:>11} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7}",
        "concurrency", "requests", "req/s", "p50 ms", "p95 ms", "p99 ms", "errors"
    );
    for &workers in concurrency {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(workers)
            .build()?;
        // Warm up connections and caches.
        let warm_until = Instant::now() + Duration::from_secs(1);
        let started = Instant::now() + Duration::from_secs(1);
        let deadline = started + duration;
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
            "{workers:>11} {:>9} {:>9.0} {:>9.2} {:>9.2} {:>9.2} {errors:>7}",
            latencies.len(),
            latencies.len() as f64 / duration.as_secs_f64(),
            percentile(&latencies, 0.50),
            percentile(&latencies, 0.95),
            percentile(&latencies, 0.99),
        );
    }
    Ok(())
}

#[cfg(not(feature = "dhat"))]
#[allow(clippy::unused_async)] // same signature as the dhat variant
async fn alloc() -> AnyResult<()> {
    Err("build with `--features dhat` to count allocations".into())
}

#[cfg(feature = "dhat")]
async fn alloc() -> AnyResult<()> {
    use oxi_feed_bench::{base_url, rss_document};
    let app = bench_app(&SeedOptions::default()).await?;
    let document = rss_document(500, 1);
    let base = base_url();
    let reading_list = "user%2F-%2Fstate%2Fcom.google%2Freading-list";
    let list_page = app.get("/", false);
    let contents = app.api(&format!(
        "/reader/api/0/stream/contents/{reading_list}?n=1000"
    ));
    let pane = app.get(&format!("/entries/{}", app.entry_id), true);
    // Warm caches (templates, prepared statements) outside the counts.
    app.send(app.get("/", false)).await;
    app.send(app.api(&format!(
        "/reader/api/0/stream/contents/{reading_list}?n=1000"
    )))
    .await;
    app.send(app.get(&format!("/entries/{}", app.entry_id), true))
        .await;

    let _profiler = dhat::Profiler::builder()
        .file_name(std::env::temp_dir().join("oxi_feed-dhat.json"))
        .build();
    println!(
        "{:<24} {:>12} {:>14} {:>14}",
        "scenario", "allocations", "bytes", "peak bytes"
    );
    let measure = |name: &str, before: dhat::HeapStats| {
        let after = dhat::HeapStats::get();
        println!(
            "{name:<24} {:>12} {:>14} {:>14}",
            after.total_blocks - before.total_blocks,
            after.total_bytes - before.total_bytes,
            after.max_bytes
        );
    };
    let before = dhat::HeapStats::get();
    let parsed = oxi_feed::feed::parse::parse(document.as_bytes(), &base, 1_760_000_000)?;
    std::hint::black_box(&parsed);
    measure("parse_rss_500", before);
    drop(parsed);
    let before = dhat::HeapStats::get();
    app.send(list_page).await;
    measure("page_all_unread", before);
    let before = dhat::HeapStats::get();
    app.send(pane).await;
    measure("entry_pane", before);
    let before = dhat::HeapStats::get();
    app.send(contents).await;
    measure("greader_contents_1000", before);
    Ok(())
}
