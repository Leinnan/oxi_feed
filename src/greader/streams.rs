//! Stream reading endpoints: contents, item ids, item contents and unread
//! counts.

use std::borrow::Cow;

use axum::{
    Json,
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    ApiUser, GError, GResult, Params,
    ids::{self, StreamId},
};
use crate::{
    AppError, AppState,
    db::now,
    reader::{self, Cursor, EntryDetail, EntryFilter, EntryRef, ReadFilter, Stream},
};

/// Default and maximum page sizes.
const DEFAULT_COUNT: i64 = 20;
const MAX_COUNT: i64 = 1000;

/// Maps a stream id to a reader stream; `None` for streams that exist in the
/// protocol but hold nothing here (unknown labels, unsupported states).
async fn resolve(
    state: &AppState,
    user: &ApiUser,
    stream: &StreamId,
) -> GResult<Option<(Stream, ReadFilter)>> {
    Ok(match stream {
        StreamId::ReadingList => Some((Stream::All, ReadFilter::Any)),
        StreamId::Starred => Some((Stream::Starred, ReadFilter::Any)),
        StreamId::Read => Some((Stream::All, ReadFilter::Read)),
        StreamId::FeedId(feed_id) => Some((Stream::Feed(*feed_id), ReadFilter::Any)),
        StreamId::FeedUrl(url) => {
            let feed_id: Option<i64> = sqlx::query_scalar(
                "SELECT f.id FROM feeds f JOIN subscriptions s ON s.feed_id = f.id
                 WHERE f.url = ? AND s.user_id = ?",
            )
            .bind(url)
            .bind(user.id)
            .fetch_optional(&state.db)
            .await?;
            feed_id.map(|id| (Stream::Feed(id), ReadFilter::Any))
        }
        // Folder (category) and user label share the namespace.
        StreamId::Label(name) => Some((Stream::Label(name.clone()), ReadFilter::Any)),
        StreamId::Other(_) => None,
    })
}

/// Parses an integer parameter, ignoring garbage.
fn int(params: &Params, key: &str) -> Option<i64> {
    params.get(key).and_then(|value| value.trim().parse().ok())
}

/// Builds the entry filter for `stream` from the standard parameters:
/// `n` count, `c` continuation, `r=o` oldest first, `ot`/`nt` time bounds,
/// `xt`/`it` exclude/include state tags.
fn filter(stream: Stream, mut read: ReadFilter, params: &Params) -> EntryFilter {
    let mut filter = EntryFilter::new(
        stream,
        int(params, "n")
            .unwrap_or(DEFAULT_COUNT)
            .clamp(1, MAX_COUNT),
    );
    for excluded in params.all("xt") {
        if StreamId::parse(excluded) == StreamId::Read {
            read = ReadFilter::Unread;
        }
    }
    for included in params.all("it") {
        match StreamId::parse(included) {
            StreamId::Read => read = ReadFilter::Read,
            StreamId::Starred => filter.starred_only = true,
            _ => {}
        }
    }
    filter.read = read;
    filter.oldest_first = params.get("r") == Some("o");
    filter.newer_than = int(params, "ot");
    filter.older_than = int(params, "nt");
    filter.cursor = params.get("c").and_then(Cursor::decode);
    filter
}

/// Fetches one page of entry references plus a continuation token.
async fn page(
    state: &AppState,
    user: &ApiUser,
    stream: &StreamId,
    params: &Params,
) -> GResult<(Vec<EntryRef>, Option<String>)> {
    let Some((stream, read)) = resolve(state, user, stream).await? else {
        return Ok((Vec::new(), None));
    };
    let mut filter = filter(stream, read, params);
    let limit = filter.limit;
    filter.limit = limit + 1;
    let mut rows = reader::list_entry_refs(&state.db, user.id, &filter).await?;
    let continuation = if rows.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        rows.pop();
        rows.last().map(|row| row.cursor().encode())
    } else {
        None
    };
    Ok((rows, continuation))
}

fn usec(seconds: i64) -> String {
    (i128::from(seconds) * 1_000_000).to_string()
}

/// Serializes `value` as a JSON response without an intermediate
/// `serde_json::Value` tree.
fn json_response<T: Serialize>(value: &T) -> GResult<Response> {
    let body =
        serde_json::to_vec(value).map_err(|error| GError::Internal(AppError::Io(error.into())))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[derive(Serialize)]
struct Link<'a> {
    href: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Origin<'a> {
    stream_id: String,
    title: &'a str,
    html_url: &'a str,
}

#[derive(Serialize)]
struct Summary<'a> {
    direction: &'static str,
    content: &'a str,
}

/// A Google Reader item, borrowing its text from the entry.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item<'a> {
    id: String,
    crawl_time_msec: String,
    timestamp_usec: String,
    published: i64,
    updated: i64,
    title: &'a str,
    author: &'a str,
    canonical: Vec<Link<'a>>,
    alternate: Vec<Link<'a>>,
    categories: Vec<Cow<'a, str>>,
    origin: Origin<'a>,
    summary: Summary<'a>,
}

fn item(detail: &EntryDetail) -> Item<'_> {
    let row = &detail.row;
    let mut categories = vec![
        Cow::Borrowed(ids::READING_LIST),
        Cow::Owned(ids::feed_stream(row.feed_id)),
    ];
    if let Some(category) = &row.category {
        categories.push(Cow::Owned(ids::label_stream(category)));
    }
    for tag in &detail.tags {
        if row.category.as_deref() != Some(tag.name.as_str()) {
            categories.push(Cow::Owned(ids::label_stream(&tag.name)));
        }
    }
    if row.is_read {
        categories.push(Cow::Borrowed(ids::READ));
    }
    if row.is_starred {
        categories.push(Cow::Borrowed(ids::STARRED));
    }
    let links = || {
        row.url
            .as_deref()
            .map(|href| {
                vec![Link {
                    href,
                    kind: "text/html",
                }]
            })
            .unwrap_or_default()
    };
    Item {
        id: ids::long_item_id(row.id),
        crawl_time_msec: (i128::from(row.fetched_at) * 1000).to_string(),
        timestamp_usec: usec(row.fetched_at),
        published: row.published_at,
        updated: row.updated_at.unwrap_or(row.published_at),
        title: &row.title,
        author: &row.author,
        canonical: links(),
        alternate: links(),
        categories,
        origin: Origin {
            stream_id: ids::feed_stream(row.feed_id),
            title: &row.feed_title,
            html_url: row.site_url.as_deref().unwrap_or_default(),
        },
        summary: Summary {
            direction: "ltr",
            content: detail.content_html(),
        },
    }
}

#[derive(Serialize)]
struct Contents<'a> {
    id: &'a str,
    updated: i64,
    items: Vec<Item<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation: Option<String>,
}

async fn contents_of(
    state: &AppState,
    user: &ApiUser,
    raw_stream: &str,
    params: &Params,
) -> GResult<Response> {
    let stream = StreamId::parse(raw_stream);
    let (rows, continuation) = page(state, user, &stream, params).await?;
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let details = reader::entries_by_ids(&state.db, user.id, &ids).await?;
    json_response(&Contents {
        id: raw_stream,
        updated: now(),
        items: details.iter().map(item).collect(),
        continuation,
    })
}

/// `stream/contents?s=<stream>`.
pub async fn contents(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    let stream = params.get("s").unwrap_or(ids::READING_LIST).to_owned();
    contents_of(&state, &user, &stream, &params).await
}

/// `stream/contents/<stream>`.
pub async fn contents_path(
    State(state): State<AppState>,
    user: ApiUser,
    Path(stream): Path<String>,
    params: Params,
) -> GResult<Response> {
    contents_of(&state, &user, &stream, &params).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemRef {
    id: String,
    direct_stream_ids: [String; 1],
    timestamp_usec: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemRefs {
    item_refs: Vec<ItemRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation: Option<String>,
}

/// `stream/items/ids?s=<stream>`.
pub async fn item_ids(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    let stream = StreamId::parse(params.get("s").unwrap_or(ids::READING_LIST));
    let (rows, continuation) = page(&state, &user, &stream, &params).await?;
    json_response(&ItemRefs {
        item_refs: rows
            .iter()
            .map(|row| ItemRef {
                id: row.id.to_string(),
                direct_stream_ids: [ids::feed_stream(row.feed_id)],
                timestamp_usec: usec(row.fetched_at),
            })
            .collect(),
        continuation,
    })
}

/// `stream/items/contents` with repeated `i=` ids.
pub async fn items_contents(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    let ids: Vec<i64> = params
        .all("i")
        .filter_map(ids::parse_item_id)
        .take(usize::try_from(MAX_COUNT).unwrap_or(1000))
        .collect();
    let details = reader::entries_by_ids(&state.db, user.id, &ids).await?;
    json_response(&Contents {
        id: ids::READING_LIST,
        updated: now(),
        items: details.iter().map(item).collect(),
        continuation: None,
    })
}

/// `unread-count`: per feed, per label, and the reading list total.
pub async fn unread_count(State(state): State<AppState>, user: ApiUser) -> GResult<Json<Value>> {
    let rows = sqlx::query_as::<_, (i64, Option<String>, i64, i64)>(
        "SELECT s.feed_id, c.name, count(st.entry_id), COALESCE(max(e.fetched_at), 0)
         FROM subscriptions s
         LEFT JOIN categories c ON c.id = s.category_id
         -- CROSS JOIN fixes the join order: one index range of unread
         -- states per subscription instead of a scan of all states.
         CROSS JOIN entry_states st
           ON st.user_id = s.user_id AND st.feed_id = s.feed_id AND st.is_read = 0
         JOIN entries e ON e.id = st.entry_id
         WHERE s.user_id = ?
         GROUP BY s.feed_id",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await?;
    let mut counts = Vec::new();
    let mut labels: Vec<(String, i64, i64)> = Vec::new();
    let (mut total, mut newest) = (0, 0);
    for (feed_id, category, count, latest) in rows {
        total += count;
        newest = newest.max(latest);
        counts.push(json!({
            "id": ids::feed_stream(feed_id),
            "count": count,
            "newestItemTimestampUsec": usec(latest),
        }));
        if let Some(category) = category {
            match labels.iter_mut().find(|(name, _, _)| *name == category) {
                Some(label) => {
                    label.1 += count;
                    label.2 = label.2.max(latest);
                }
                None => labels.push((category, count, latest)),
            }
        }
    }
    // User labels count their unread entries too (unless a folder of the
    // same name already reported).
    for tag in reader::tags(&state.db, user.id).await? {
        if tag.unread > 0 && !labels.iter().any(|(name, _, _)| *name == tag.name) {
            labels.push((tag.name, tag.unread, 0));
        }
    }
    for (name, count, latest) in labels {
        counts.push(json!({
            "id": ids::label_stream(&name),
            "count": count,
            "newestItemTimestampUsec": usec(latest),
        }));
    }
    counts.push(json!({
        "id": ids::READING_LIST,
        "count": total,
        "newestItemTimestampUsec": usec(newest),
    }));
    Ok(Json(json!({ "max": total, "unreadcounts": counts })))
}
