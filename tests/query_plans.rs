//! Guards the listing indexes: entry lists must walk an `entry_states`
//! index in order instead of scanning a user's states and sorting them,
//! which is what keeps paging fast at hundreds of thousands of entries.

#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;

use oxi_feed::reader::{self, EntryFilter, ReadFilter, Stream};

async fn query_plan(app: &common::TestApp, filter: &EntryFilter) -> String {
    reader::explain_list_entries(&app.state.db, 1, filter)
        .await
        .unwrap()
        .join("\n")
}

fn filter(stream: Stream, read: ReadFilter) -> EntryFilter {
    let mut filter = EntryFilter::new(stream, 41);
    filter.read = read;
    filter
}

#[tokio::test]
async fn listings_walk_state_indexes_without_sorting() {
    let app = common::app().await;
    let _admin = app.admin().await;
    let (feed_id, _) =
        common::seed_feed(&app, "admin", "https://a.example/feed", &["A", "B"]).await;

    let cases = [
        (
            Stream::All,
            ReadFilter::Unread,
            "entry_states_user_read_time",
        ),
        (Stream::All, ReadFilter::Any, "entry_states_user_time"),
        (
            Stream::Starred,
            ReadFilter::Any,
            "entry_states_user_starred_time",
        ),
        (
            Stream::Feed(feed_id),
            ReadFilter::Unread,
            "entry_states_user_feed_read_time",
        ),
    ];
    for (stream, read, index) in cases {
        let plan = query_plan(&app, &filter(stream.clone(), read)).await;
        assert!(
            plan.contains(index),
            "{stream:?}/{read:?} should use {index}:\n{plan}"
        );
        assert!(
            !plan.contains("TEMP B-TREE"),
            "{stream:?}/{read:?} must not sort:\n{plan}"
        );
    }

    // Search walks the ordered index and checks FTS membership instead of
    // sorting every match.
    let plan = query_plan(
        &app,
        &filter(Stream::Search("alpha".into()), ReadFilter::Any),
    )
    .await;
    assert!(plan.contains("entry_states_user_time"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");

    // Paging keeps using the index.
    let mut paged = filter(Stream::All, ReadFilter::Unread);
    paged.cursor = Some(reader::Cursor {
        published_at: 1_700_000_000,
        id: 10,
    });
    let plan = query_plan(&app, &paged).await;
    assert!(plan.contains("entry_states_user_read_time"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");

    // Categories search the state rows through an index (which one depends
    // on table statistics), never a scan.
    let plan = query_plan(&app, &filter(Stream::Category(1), ReadFilter::Unread)).await;
    assert!(plan.contains("SEARCH st USING"), "{plan}");
}
