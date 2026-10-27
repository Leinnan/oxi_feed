//! State-changing endpoints: `edit-tag`, `mark-all-as-read`, `rename-tag`
//! and `disable-tag`.

use axum::{extract::State, response::Response};

use super::{
    ApiUser, GError, GResult, Params,
    auth::check_write_token,
    ids::{self, StreamId},
    ok,
};
use crate::{
    AppState,
    reader::{self, Stream},
};

/// `edit-tag`: repeated `i` item ids, `a` tags to add, `r` tags to remove:
/// the read and starred states, `kept-unread`, and user labels.
pub async fn edit_tag(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    check_write_token(&state, &user, &params)?;
    let ids: Vec<i64> = params.all("i").filter_map(ids::parse_item_id).collect();
    if ids.is_empty() {
        return Err(GError::BadRequest("missing item ids".into()));
    }
    for (tags, add) in [
        (params.all("a").collect::<Vec<_>>(), true),
        (params.all("r").collect(), false),
    ] {
        for tag in tags {
            match StreamId::parse(tag) {
                StreamId::Read => {
                    reader::set_read(&state.db, user.id, &ids, add).await?;
                }
                StreamId::Starred => {
                    reader::set_starred(&state.db, user.id, &ids, add).await?;
                }
                StreamId::Other(other) if other == ids::KEPT_UNREAD => {
                    reader::set_read(&state.db, user.id, &ids, !add).await?;
                }
                StreamId::Label(name) if add => {
                    reader::add_tag(&state.db, user.id, &ids, &name).await?;
                }
                StreamId::Label(name) => {
                    if let Some(tag_id) = reader::tag_by_name(&state.db, user.id, &name).await? {
                        reader::remove_tag(&state.db, user.id, &ids, tag_id).await?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(ok())
}

/// `mark-all-as-read`: `s` stream, optional `ts` (microseconds) so entries
/// stored after the client last synced stay unread.
pub async fn mark_all_as_read(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    check_write_token(&state, &user, &params)?;
    let raw = params
        .get("s")
        .ok_or_else(|| GError::BadRequest("missing stream".into()))?;
    let stream = match StreamId::parse(raw) {
        StreamId::ReadingList => Stream::All,
        StreamId::Starred => Stream::Starred,
        StreamId::FeedId(id) => Stream::Feed(id),
        StreamId::Label(name) => Stream::Label(name),
        _ => return Ok(ok()),
    };
    // Clients send microseconds; tolerate seconds and milliseconds too.
    let before = params
        .get("ts")
        .and_then(|ts| ts.trim().parse::<i64>().ok())
        .map(|ts| {
            if ts < 10_000_000_000 {
                ts
            } else if ts < 10_000_000_000_000 {
                ts / 1_000
            } else {
                ts / 1_000_000
            }
        });
    reader::mark_stream_read(&state.db, user.id, &stream, before).await?;
    Ok(ok())
}

fn label_name(raw: Option<&str>) -> GResult<String> {
    match raw.map(StreamId::parse) {
        Some(StreamId::Label(name)) => Ok(name),
        _ => Err(GError::BadRequest("expected a label stream".into())),
    }
}

/// `rename-tag`: `s` old label, `dest` new label.
pub async fn rename_tag(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    check_write_token(&state, &user, &params)?;
    let old = label_name(params.get("s").or_else(|| params.get("t")))?;
    let new = label_name(params.get("dest"))?;
    let category = reader::category_by_name(&state.db, user.id, &old).await?;
    let tag = reader::tag_by_name(&state.db, user.id, &old).await?;
    if category.is_none() && tag.is_none() {
        return Err(GError::NotFound);
    }
    if let Some(category_id) = category {
        reader::rename_category(&state.db, user.id, category_id, &new).await?;
    }
    if let Some(tag_id) = tag {
        reader::rename_tag(&state.db, user.id, tag_id, &new).await?;
    }
    Ok(ok())
}

/// `disable-tag`: deletes a label: a folder's feeds become uncategorized, a
/// user label is removed from its entries.
pub async fn disable_tag(
    State(state): State<AppState>,
    user: ApiUser,
    params: Params,
) -> GResult<Response> {
    check_write_token(&state, &user, &params)?;
    let name = label_name(params.get("s").or_else(|| params.get("t")))?;
    if let Some(category_id) = reader::category_by_name(&state.db, user.id, &name).await? {
        reader::delete_category(&state.db, user.id, category_id).await?;
    }
    if let Some(tag_id) = reader::tag_by_name(&state.db, user.id, &name).await? {
        reader::delete_tag(&state.db, user.id, tag_id).await?;
    }
    Ok(ok())
}
