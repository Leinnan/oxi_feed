//! Request benchmarks: the real router, in process, on the seeded dataset
//! (3 users, 300 feeds, 90 000 entries), with a signed-in session. Measures
//! handler, SQL and rendering cost without network noise.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines
)]

use criterion::{Criterion, criterion_group, criterion_main};
use oxi_feed_bench::{BenchApp, bench_app, rss_document, unchanged_feed};
use oxi_feed_seed::SeedOptions;

fn assert_ok((status, _): (u16, usize)) {
    assert!(status < 400, "unexpected status {status}");
}

fn bench_requests(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app: BenchApp = runtime
        .block_on(bench_app(&SeedOptions::default()))
        .unwrap();
    let app = &app;

    let mut group = c.benchmark_group("web");
    let pages = [
        ("all_unread", "/".to_owned()),
        ("all_any", "/?unread=0".to_owned()),
        (
            "all_deep_cursor",
            format!("/?unread=0&cursor={}&fragment=items", app.deep_cursor),
        ),
        ("feed_any", format!("/feeds/{}?unread=0", app.feed_id)),
        (
            "category_any",
            format!("/categories/{}?unread=0", app.category_id),
        ),
        ("sidebar", "/sidebar?stream=all".to_owned()),
        ("search_common", "/search?q=kernel".to_owned()),
        ("search_rare", "/search?q=topic42".to_owned()),
    ];
    for (name, uri) in &pages {
        group.bench_function(*name, |b| {
            b.to_async(&runtime)
                .iter(|| async { assert_ok(app.send(app.get(uri, false)).await) });
        });
    }
    let pane = format!("/entries/{}", app.entry_id);
    group.bench_function("entry_pane", |b| {
        b.to_async(&runtime)
            .iter(|| async { assert_ok(app.send(app.get(&pane, true)).await) });
    });
    let prefetch = format!("/entries/{}?prefetch=1", app.entry_id);
    group.bench_function("entry_prefetch", |b| {
        b.to_async(&runtime)
            .iter(|| async { assert_ok(app.send(app.get(&prefetch, true)).await) });
    });
    let toggle = format!("/entries/{}/read", app.entry_id);
    let toggle = toggle.as_str();
    group.bench_function("toggle_read", |b| {
        let mut flag = false;
        b.to_async(&runtime).iter(|| {
            flag = !flag;
            let form = if flag { "value=1" } else { "value=0" };
            async move { assert_ok(app.send(app.post(toggle, form)).await) }
        });
    });
    group.bench_function("static_css_br", |b| {
        b.to_async(&runtime).iter(|| async {
            let request = axum::http::Request::get("/static/app.css")
                .header("accept-encoding", "br, gzip")
                .body(axum::body::Body::empty())
                .unwrap();
            assert_ok(app.send(request).await);
        });
    });
    group.finish();

    let mut group = c.benchmark_group("greader");
    let reading_list = "user%2F-%2Fstate%2Fcom.google%2Freading-list";
    let calls = [
        (
            "unread_count",
            "/reader/api/0/unread-count?output=json".to_owned(),
        ),
        (
            "contents_50",
            format!("/reader/api/0/stream/contents/{reading_list}?n=50"),
        ),
        (
            "contents_1000",
            format!("/reader/api/0/stream/contents/{reading_list}?n=1000"),
        ),
        (
            "item_ids_10000",
            format!("/reader/api/0/stream/items/ids?s={reading_list}&n=10000"),
        ),
    ];
    for (name, uri) in &calls {
        group.bench_function(*name, |b| {
            b.to_async(&runtime)
                .iter(|| async { assert_ok(app.send(app.api(uri)).await) });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("background");
    group.sample_size(20);
    // A feed server without validators answering the same 500 entries:
    // every poll downloads, and today parses and compares, everything.
    let (_server, feed_id) = runtime
        .block_on(unchanged_feed(app, rss_document(500, 9)))
        .unwrap();
    group.bench_function("refresh_unchanged_500", |b| {
        b.to_async(&runtime).iter(|| async {
            let report = oxi_feed::feed::refresh_feed(&app.state, feed_id)
                .await
                .unwrap();
            assert!(report.error.is_none() && report.new_entries == 0);
        });
    });
    group.bench_function("retention_purge_noop", |b| {
        // Nothing qualifies (the dataset is recent and freshly seen): the
        // cost of the candidate scan every six hours.
        b.to_async(&runtime)
            .iter(|| async { oxi_feed::retention::purge(&app.state).await.unwrap() });
    });
    group.finish();
}

criterion_group!(benches, bench_requests);
criterion_main!(benches);
