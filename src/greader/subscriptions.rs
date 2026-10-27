//! Subscription and tag listing and editing.

use axum::{
    Json,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{
    ApiUser, GError, GResult, Params,
    auth::check_write_token,
    ids::{self, StreamId},
    ok,
};
use crate::{AppError, AppState, feed, opml, reader};

/// `subscription/list`.
pub async fn list(State(state): State<AppState>, user: ApiUser) -> GResult<Json<Value>> {
    let feeds = reader::subscriptions(&state.db, user.id).await?;
    let categories = reader::categories(&state.db, user.id).await?;
    let subscriptions: Vec<Value> = feeds
        .iter()
        .map(|feed| {
            let labels: Vec<Value> = feed
                .category_id
                .and_then(|id| categories.iter().find(|category| category.id == id))
                .map(|category| {
                    vec![json!({
                        "id": ids::label_stream(&category.name),
                        "label": category.name,
                    })]
                })
                .unwrap_or_default();
            json!({
                "id": ids::feed_stream(feed.feed_id),
                "title": feed.title,
                "categories": labels,
                "url": feed.url,
                "htmlUrl": feed.site_url.clone().unwrap_or_default(),
                "iconUrl": feed.icon_url.clone().unwrap_or_default(),
                "firstitemmsec": (i128::from(feed.subscribed_at) * 1000).to_string(),
            })
        })
        .collect();
    Ok(Json(json!({ "subscriptions": subscriptions })))
}

/// `tag/list`: the starred state plus one folder per category.
pub async fn tag_list(State(state): State<AppState>, user: ApiUser) -> GResult<Json<Value>> {
    let mut tags = vec![json!({ "id": ids::STARRED })];
    let categories = reader::categories(&state.db, user.id).await?;
    for category in &categories {
        tags.push(json!({ "id": ids::label_stream(&category.name), "type": "folder" }));
    }
    for tag in reader::tags(&state.db, user.id).await? {
        if !categories.iter().any(|category| category.name == tag.name) {
            tags.push(json!({ "id": ids::label_stream(&tag.name), "type": "tag" }));
        }
    }
    Ok(Json(json!({ "tags": tags })))
}

/// Resolves a `feed/…` stream to a subscribed feed id.
async fn subscribed_feed(state: &AppState, user: &ApiUser, raw: &str) -> GResult<i64> {
    let feed_id = match StreamId::parse(raw) {
        StreamId::FeedId(id) => Some(id),
        StreamId::FeedUrl(url) => {
            sqlx::query_scalar("SELECT id FROM feeds WHERE url = ?")
                .bind(url)
                .fetch_optional(&state.db)
                .await?
        }
        _ => None,
    }
    .ok_or_else(|| GError::BadRequest(format!("not a feed stream: {raw}")))?;
    if reader::is_subscribed(&state.db, user.id, feed_id).await? {
        Ok(feed_id)
    } else {
        Err(GError::NotFound)
    }
}

/// Category id for a `user/-/label/<name>` stream, created on demand.
async fn label_category(state: &AppState, user: &ApiUser, raw: &str) -> GResult<Option<i64>> {
    match StreamId::parse(raw) {
        StreamId::Label(name) => Ok(Some(
            reader::ensure_category(&state.db, user.id, &name).await?,
        )),
        _ => Ok(None),
    }
}

/// `subscription/edit`: `ac=subscribe|unsubscribe|edit`, `s` (repeatable),
/// optional `t` title, `a` label to add, `r` label to remove.
pub async fn edit(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    check_write_token(&state, &user, &params)?;
    let action = params.get("ac").unwrap_or("edit");
    let add = match params.get("a") {
        Some(label) => label_category(&state, &user, label).await?,
        None => None,
    };
    let remove = params
        .get("r")
        .is_some_and(|label| matches!(StreamId::parse(label), StreamId::Label(_)));
    let title = params.get("t");
    for stream in params.all("s") {
        match action {
            "subscribe" => {
                let url = match StreamId::parse(stream) {
                    StreamId::FeedUrl(url) => url,
                    StreamId::FeedId(_) => continue,
                    _ => return Err(GError::BadRequest(format!("not a feed stream: {stream}"))),
                };
                let subscribed = feed::subscribe(&state, user.id, &url, add).await?;
                if let Some(title) = title {
                    reader::update_subscription(
                        &state.db,
                        user.id,
                        subscribed.feed_id,
                        Some(title),
                        None,
                        None,
                    )
                    .await?;
                }
            }
            "unsubscribe" => {
                let feed_id = subscribed_feed(&state, &user, stream).await?;
                reader::unsubscribe(&state.db, user.id, feed_id).await?;
            }
            "edit" => {
                let feed_id = subscribed_feed(&state, &user, stream).await?;
                let category = if add.is_some() {
                    Some(add)
                } else if remove {
                    Some(None)
                } else {
                    None
                };
                reader::update_subscription(&state.db, user.id, feed_id, title, category, None)
                    .await?;
            }
            other => return Err(GError::BadRequest(format!("unknown action {other}"))),
        }
    }
    Ok(ok())
}

/// `subscription/quickadd?quickadd=<url>`.
pub async fn quickadd(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Json<Value>> {
    check_write_token(&state, &user, &params)?;
    let raw = params
        .get("quickadd")
        .ok_or_else(|| GError::BadRequest("missing quickadd".into()))?;
    let url = raw.strip_prefix("feed/").unwrap_or(raw);
    match feed::subscribe(&state, user.id, url, None).await {
        Ok(subscribed) => Ok(Json(json!({
            "numResults": 1,
            "query": url,
            "streamId": ids::feed_stream(subscribed.feed_id),
            "streamName": subscribed.title,
        }))),
        Err(AppError::BadRequest(message)) => Ok(Json(json!({
            "numResults": 0,
            "query": url,
            "error": message,
        }))),
        Err(other) => Err(other.into()),
    }
}

/// `subscription/export`: OPML of the user's subscriptions.
pub async fn export(State(state): State<AppState>, user: ApiUser) -> GResult<Response> {
    let feeds = reader::subscriptions(&state.db, user.id).await?;
    let categories = reader::categories(&state.db, user.id).await?;
    let export: Vec<opml::ExportFeed<'_>> = feeds
        .iter()
        .map(|feed| opml::ExportFeed {
            url: &feed.url,
            title: &feed.title,
            site_url: feed.site_url.as_deref(),
            category: feed.category_id.and_then(|id| {
                categories
                    .iter()
                    .find(|category| category.id == id)
                    .map(|category| category.name.as_str())
            }),
        })
        .collect();
    let document = opml::export(&user.username, &export)?;
    Ok((
        [(header::CONTENT_TYPE, "text/x-opml; charset=utf-8")],
        document,
    )
        .into_response())
}
