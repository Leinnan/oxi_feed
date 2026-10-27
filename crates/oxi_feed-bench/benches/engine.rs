//! Micro benchmarks of the feed engine: parsing, sanitizing, text
//! extraction, article extraction, storing and filter rules.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines
)]

use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use oxi_feed::{
    bench_support::{fts_query, relative_age},
    feed::{
        extract::{decode_html, readable_article},
        parse::parse,
        sanitize::{Sanitizer, excerpt, html_to_text},
        store::store_entries,
    },
    greader::ids::parse_item_id,
    reader::Cursor,
};
use oxi_feed_bench::{
    article_page, atom_document, base_url, json_feed_document, rich_html, rss_document,
};
use oxi_feed_seed::Rng;

const NOW: i64 = 1_760_000_000;

fn bench_parse(c: &mut Criterion) {
    let base = base_url();
    let mut group = c.benchmark_group("parse");
    for (name, document) in [
        ("rss_50", rss_document(50, 1)),
        ("rss_500", rss_document(500, 1)),
        ("atom_500", atom_document(500, 2)),
        ("json_50", json_feed_document(50, 3)),
    ] {
        group.throughput(Throughput::Bytes(document.len() as u64));
        group.bench_function(name, |b| {
            b.iter(|| parse(black_box(document.as_bytes()), &base, NOW).unwrap());
        });
    }
    group.finish();
}

fn bench_sanitize(c: &mut Criterion) {
    let base = base_url();
    let small = rich_html(&mut Rng(10), 6);
    let large = rich_html(&mut Rng(11), 100);
    let sanitizer = Sanitizer::new(Some(&base));
    let clean_small = sanitizer.clean(&small);
    let mut group = c.benchmark_group("sanitize");
    group.bench_function("new", |b| b.iter(|| Sanitizer::new(Some(black_box(&base)))));
    group.throughput(Throughput::Bytes(small.len() as u64));
    group.bench_function("clean_4k", |b| {
        b.iter(|| sanitizer.clean(black_box(&small)));
    });
    group.throughput(Throughput::Bytes(large.len() as u64));
    group.bench_function("clean_64k", |b| {
        b.iter(|| sanitizer.clean(black_box(&large)));
    });
    group.throughput(Throughput::Bytes(clean_small.len() as u64));
    group.bench_function("html_to_text_4k", |b| {
        b.iter(|| html_to_text(black_box(&clean_small)));
    });
    let text = html_to_text(&clean_small);
    group.bench_function("excerpt_300", |b| b.iter(|| excerpt(black_box(&text), 300)));
    group.finish();
}

fn bench_extract(c: &mut Criterion) {
    let page = article_page(20);
    let url = url::Url::parse("https://bench.example/article").unwrap();
    let latin2: Vec<u8> = page.replace("utf-8", "iso-8859-2").bytes().collect();
    let mut group = c.benchmark_group("extract");
    group.throughput(Throughput::Bytes(page.len() as u64));
    group.sample_size(30);
    group.bench_function("readable_article_150k", |b| {
        b.iter(|| readable_article(black_box(&page), &url).unwrap());
    });
    group.bench_function("decode_utf8", |b| {
        b.iter_batched(
            || page.as_bytes().to_vec(),
            |body| decode_html(black_box(body), Some("text/html; charset=utf-8")),
            BatchSize::SmallInput,
        );
    });
    group.bench_function("decode_latin2_meta", |b| {
        b.iter_batched(
            || latin2.clone(),
            |body| decode_html(black_box(body), None),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn bench_store(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = base_url();
    let parsed = parse(rss_document(500, 4).as_bytes(), &base, NOW).unwrap();
    let mut edited = parse(rss_document(500, 4).as_bytes(), &base, NOW).unwrap();
    for entry in edited.entries.iter_mut().step_by(10) {
        entry.content_html.push_str("<p>Edited.</p>");
    }
    let dir = std::env::temp_dir().join(format!("oxi_feed-bench-store-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // A fresh database with one feed and three subscribers per iteration
    // batch; returns the pool and the feed id.
    let counter = std::sync::atomic::AtomicUsize::new(0);
    let fresh = || {
        let index = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let url = format!("sqlite://{}/store-{index}.db?mode=rwc", dir.display());
        runtime.block_on(async {
            let db = oxi_feed::connect(&url).await.unwrap();
            sqlx::query(
                "INSERT INTO users (username, display_name, password_hash)
                 VALUES ('a', 'a', 'x'), ('b', 'b', 'x'), ('c', 'c', 'x')",
            )
            .execute(&db)
            .await
            .unwrap();
            let feed_id: i64 = sqlx::query_scalar(
                "INSERT INTO feeds (url) VALUES ('https://bench.example/feed.xml') RETURNING id",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            sqlx::query("INSERT INTO subscriptions (user_id, feed_id) SELECT id, ? FROM users")
                .bind(feed_id)
                .execute(&db)
                .await
                .unwrap();
            (db, feed_id)
        })
    };

    // Each benchmark reuses one database; the untimed setup deletes the
    // feed's entries (and with them states and index rows) and checkpoints
    // the WAL, so every iteration stores into the same, already sized file.
    let reset = |db: &sqlx::SqlitePool, feed_id: i64| {
        runtime.block_on(async {
            sqlx::query("DELETE FROM entries WHERE feed_id = ?")
                .bind(feed_id)
                .execute(db)
                .await
                .unwrap();
            sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
                .execute(db)
                .await
                .unwrap();
        });
    };

    let mut group = c.benchmark_group("store");
    group.sample_size(30);
    let (db, feed_id) = fresh();
    group.bench_function("new_500", |b| {
        b.iter_batched(
            || reset(&db, feed_id),
            |()| {
                runtime
                    .block_on(store_entries(&db, feed_id, &parsed.entries, NOW))
                    .unwrap()
            },
            BatchSize::PerIteration,
        );
    });
    reset(&db, feed_id);
    runtime
        .block_on(store_entries(&db, feed_id, &parsed.entries, NOW))
        .unwrap();
    group.bench_function("unchanged_500", |b| {
        b.iter(|| {
            runtime
                .block_on(store_entries(&db, feed_id, &parsed.entries, NOW))
                .unwrap()
        });
    });
    group.bench_function("edited_10pct_500", |b| {
        b.iter_batched(
            || {
                reset(&db, feed_id);
                runtime
                    .block_on(store_entries(&db, feed_id, &parsed.entries, NOW))
                    .unwrap();
            },
            |()| {
                runtime
                    .block_on(store_entries(&db, feed_id, &edited.entries, NOW))
                    .unwrap()
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();

    // Filter rules run inside storing: 500 new entries with 0, 5 and 50
    // rules for one of the three subscribers.
    let mut group = c.benchmark_group("filters");
    group.sample_size(30);
    for rules in [0_usize, 5, 50] {
        let (db, feed_id) = fresh();
        runtime.block_on(async {
            for index in 0..rules {
                sqlx::query(
                    "INSERT INTO filter_rules (user_id, field, pattern, action)
                     SELECT id, ?, ?, 'mark_read' FROM users WHERE username = 'a'",
                )
                .bind(if index % 2 == 0 { "content" } else { "title" })
                .bind(format!("phrase{index}"))
                .execute(&db)
                .await
                .unwrap();
            }
        });
        group.bench_function(format!("store_new_500_rules_{rules}"), |b| {
            b.iter_batched(
                || reset(&db, feed_id),
                |()| {
                    runtime
                        .block_on(store_entries(&db, feed_id, &parsed.entries, NOW))
                        .unwrap()
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
    let _ = std::fs::remove_dir_all(&dir);
}

fn bench_misc(c: &mut Criterion) {
    let mut group = c.benchmark_group("misc");
    group.bench_function("fts_query", |b| {
        b.iter(|| fts_query(black_box("rust \"async\" runtime perf")));
    });
    group.bench_function("cursor_roundtrip", |b| {
        b.iter(|| {
            Cursor::decode(
                &Cursor {
                    published_at: black_box(1_760_000_000),
                    id: 123_456,
                }
                .encode(),
            )
        });
    });
    group.bench_function("parse_item_id_long", |b| {
        b.iter(|| {
            parse_item_id(black_box(
                "tag:google.com,2005:reader/item/000000000001e240",
            ))
        });
    });
    group.bench_function("relative_age", |b| {
        b.iter(|| relative_age(black_box(7_200)));
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_parse,
    bench_sanitize,
    bench_extract,
    bench_store,
    bench_misc
);
criterion_main!(benches);
