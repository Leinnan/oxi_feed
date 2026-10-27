//! The reader: sidebar, entry lists with infinite scroll, the entry pane,
//! and read/star actions (htmx fragments with out-of-band list updates).

use std::fmt::Write as _;

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use tera::Context;

use super::{hx_trigger, page_context, render};
use crate::{
    AppError, AppResult, AppState,
    db::now,
    extractors::{CsrfForm, UiSession},
    flash::{self, Flash},
    reader::{self, Cursor, EntryFilter, ReadFilter, Stream},
};

/// Entries per page.
const PAGE_SIZE: i64 = 40;

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    unread: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    fragment: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

/// Template view of the current stream.
#[derive(Serialize)]
struct StreamView {
    /// `all`, `starred`, `feed`, `category` or `search`.
    kind: &'static str,
    /// Feed or category id.
    id: Option<i64>,
    /// Heading.
    title: String,
    /// Path of the listing (without query).
    path: String,
    /// Serialized stream for the mark-read form.
    key: String,
    /// Search text.
    query: String,
    /// Site link of a feed stream.
    site_url: Option<String>,
}

/// Parses the `stream` key used by forms (`all`, `starred`, `feed:1`,
/// `category:2`, `search:<text>`).
fn parse_stream_key(key: &str) -> AppResult<Stream> {
    let invalid = || AppError::BadRequest("unknown stream".into());
    Ok(match key.split_once(':') {
        None if key == "all" => Stream::All,
        None if key == "starred" => Stream::Starred,
        Some(("feed", id)) => Stream::Feed(id.parse().map_err(|_| invalid())?),
        Some(("category", id)) => Stream::Category(id.parse().map_err(|_| invalid())?),
        Some(("search", text)) => Stream::Search(text.to_owned()),
        Some(("tag", id)) => Stream::Tag(id.parse().map_err(|_| invalid())?),
        _ => return Err(invalid()),
    })
}

async fn stream_view(state: &AppState, user_id: i64, stream: &Stream) -> AppResult<StreamView> {
    Ok(match stream {
        Stream::All => StreamView {
            kind: "all",
            id: None,
            title: "All articles".into(),
            path: "/".into(),
            key: "all".into(),
            query: String::new(),
            site_url: None,
        },
        Stream::Starred => StreamView {
            kind: "starred",
            id: None,
            title: "Starred".into(),
            path: "/starred".into(),
            key: "starred".into(),
            query: String::new(),
            site_url: None,
        },
        Stream::Feed(feed_id) => {
            let (title, site_url) = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT COALESCE(NULLIF(s.custom_title, ''), NULLIF(f.title, ''), f.url), f.site_url
                 FROM subscriptions s JOIN feeds f ON f.id = s.feed_id
                 WHERE s.user_id = ? AND s.feed_id = ?",
            )
            .bind(user_id)
            .bind(feed_id)
            .fetch_optional(&state.db)
            .await?
            .ok_or(AppError::NotFound)?;
            StreamView {
                kind: "feed",
                id: Some(*feed_id),
                title,
                path: format!("/feeds/{feed_id}"),
                key: format!("feed:{feed_id}"),
                query: String::new(),
                site_url,
            }
        }
        Stream::Category(category_id) => {
            let name: String =
                sqlx::query_scalar("SELECT name FROM categories WHERE id = ? AND user_id = ?")
                    .bind(category_id)
                    .bind(user_id)
                    .fetch_optional(&state.db)
                    .await?
                    .ok_or(AppError::NotFound)?;
            StreamView {
                kind: "category",
                id: Some(*category_id),
                title: name,
                path: format!("/categories/{category_id}"),
                key: format!("category:{category_id}"),
                query: String::new(),
                site_url: None,
            }
        }
        Stream::Tag(tag_id) => {
            let name: String =
                sqlx::query_scalar("SELECT name FROM tags WHERE id = ? AND user_id = ?")
                    .bind(tag_id)
                    .bind(user_id)
                    .fetch_optional(&state.db)
                    .await?
                    .ok_or(AppError::NotFound)?;
            StreamView {
                kind: "tag",
                id: Some(*tag_id),
                title: name,
                path: format!("/tags/{tag_id}"),
                key: format!("tag:{tag_id}"),
                query: String::new(),
                site_url: None,
            }
        }
        // Google Reader label streams have no page of their own.
        Stream::Label(_) => return Err(AppError::NotFound),
        Stream::Search(text) => StreamView {
            kind: "search",
            id: None,
            title: format!("Search: {text}"),
            path: "/search".into(),
            key: format!("search:{text}"),
            query: text.clone(),
            site_url: None,
        },
    })
}

async fn listing(
    ui: UiSession,
    state: AppState,
    stream: Stream,
    query: ListQuery,
) -> AppResult<Html<String>> {
    let user = &ui.session.user;
    let view = stream_view(&state, user.id, &stream).await?;
    // Starred and search listings default to everything; feeds follow the
    // user's preference.
    let default_unread =
        user.unread_only && matches!(stream, Stream::All | Stream::Feed(_) | Stream::Category(_));
    let unread_only = match query.unread.as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => default_unread,
    };
    let mut filter = EntryFilter::new(stream, PAGE_SIZE + 1);
    filter.read = if unread_only {
        ReadFilter::Unread
    } else {
        ReadFilter::Any
    };
    filter.cursor = query.cursor.as_deref().and_then(Cursor::decode);
    let mut entries = reader::list_entries(&state.db, user.id, &filter).await?;
    let next_cursor = if entries.len() > usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX) {
        entries.pop();
        entries.last().map(|last| {
            Cursor {
                published_at: last.published_at,
                id: last.id,
            }
            .encode()
        })
    } else {
        None
    };
    let mut context = page_context(&ui, "reader");
    context.insert("title", &view.title);
    context.insert("stream", &view);
    context.insert("entries", &entries);
    context.insert("next_cursor", &next_cursor);
    context.insert("unread_only", &unread_only);
    context.insert("rendered_at", &now());
    context.insert("query", &view.query);
    let query_suffix = if view.kind == "search" {
        format!(
            "q={}&",
            form_urlencoded::byte_serialize(view.query.as_bytes()).collect::<String>()
        )
    } else {
        String::new()
    };
    context.insert("query_prefix", &query_suffix);
    if query.fragment.as_deref() == Some("items") {
        let Html(mut body) = render(&state, "fragments/entry_items.html", &context)?;
        // A fresh first page (pull-to-refresh, mark-all) replaces the whole
        // list: the next mark-all must cover what it shows, so `rendered_at`
        // moves forward out of band.
        // Starred lists have no mark-all form to update.
        if query.cursor.is_none() && view.kind != "starred" {
            let _ = write!(
                body,
                r#"<input type="hidden" name="rendered_at" id="rendered-at" value="{}" hx-swap-oob="true">"#,
                now()
            );
        }
        return Ok(Html(body));
    }
    context.insert("sidebar", &reader::sidebar(&state.db, user.id).await?);
    render(&state, "reader.html", &context)
}

pub async fn all(
    ui: UiSession,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Html<String>> {
    listing(ui, state, Stream::All, query).await
}

pub async fn starred(
    ui: UiSession,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Html<String>> {
    listing(ui, state, Stream::Starred, query).await
}

pub async fn feed(
    ui: UiSession,
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
    Query(query): Query<ListQuery>,
) -> AppResult<Html<String>> {
    listing(ui, state, Stream::Feed(feed_id), query).await
}

pub async fn category(
    ui: UiSession,
    State(state): State<AppState>,
    Path(category_id): Path<i64>,
    Query(query): Query<ListQuery>,
) -> AppResult<Html<String>> {
    listing(ui, state, Stream::Category(category_id), query).await
}

pub async fn tag(
    ui: UiSession,
    State(state): State<AppState>,
    Path(tag_id): Path<i64>,
    Query(query): Query<ListQuery>,
) -> AppResult<Html<String>> {
    listing(ui, state, Stream::Tag(tag_id), query).await
}

pub async fn search(
    ui: UiSession,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Response> {
    let text = query.q.clone().unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(Redirect::to("/").into_response());
    }
    let text = text.trim().chars().take(200).collect();
    Ok(listing(ui, state, Stream::Search(text), query)
        .await?
        .into_response())
}

#[derive(Deserialize)]
pub struct SidebarQuery {
    #[serde(default)]
    stream: Option<String>,
}

pub async fn sidebar(
    ui: UiSession,
    State(state): State<AppState>,
    Query(query): Query<SidebarQuery>,
) -> AppResult<Html<String>> {
    let mut context = Context::new();
    // The current stream keeps its highlight across count refreshes.
    if let Some(stream) = query
        .stream
        .as_deref()
        .and_then(|key| parse_stream_key(key).ok())
        && let Ok(view) = stream_view(&state, ui.user_id(), &stream).await
    {
        context.insert("stream", &view);
    }
    context.insert("sidebar", &reader::sidebar(&state.db, ui.user_id()).await?);
    context.insert("csrf_token", &ui.session.csrf_token);
    render(&state, "fragments/sidebar.html", &context)
}

/// Renders the entry pane plus an out-of-band copy of its list item, so the
/// list reflects read/star changes without a reload.
fn entry_response(
    state: &AppState,
    ui: &UiSession,
    detail: &reader::EntryDetail,
    template: &str,
    counts_changed: bool,
) -> AppResult<Response> {
    let mut context = Context::new();
    insert_entry(&mut context, detail);
    context.insert("csrf_token", &ui.session.csrf_token);
    let mut body = state.templates.render(template, &context)?;
    context.insert("oob", &true);
    body.push_str(
        &state
            .templates
            .render("fragments/entry_item.html", &context)?,
    );
    let mut response = Html(body).into_response();
    hx_trigger(&mut response, None, counts_changed);
    Ok(response)
}

#[derive(Deserialize, Default)]
pub struct EntryQuery {
    /// `1`: render the pane without side effects (hover prefetch); the
    /// client marks the entry read separately when it is shown.
    #[serde(default)]
    prefetch: Option<String>,
    /// `feed` or `full`: which content to show, overriding the
    /// subscription's preference.
    #[serde(default)]
    view: Option<String>,
}

/// Applies an explicit `view` choice to the entry's content.
fn choose_view(detail: &mut reader::EntryDetail, view: Option<&str>) {
    match view {
        Some("feed") => detail.showing_full = false,
        Some("full") => detail.showing_full = detail.full_html.is_some(),
        _ => {}
    }
}

/// Puts an entry and its content flags into a template context.
fn insert_entry(context: &mut Context, detail: &reader::EntryDetail) {
    context.insert("entry", &detail.row);
    context.insert("entry_tags", &detail.tags);
    context.insert("content_html", detail.content_html());
    context.insert("showing_full", &detail.showing_full);
}

pub async fn entry(
    ui: UiSession,
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    Query(query): Query<EntryQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let user = &ui.session.user;
    let mut detail = reader::entry(&state.db, user.id, entry_id).await?;
    choose_view(&mut detail, query.view.as_deref());
    if query.prefetch.as_deref() == Some("1") {
        let mut context = Context::new();
        insert_entry(&mut context, &detail);
        context.insert("csrf_token", &ui.session.csrf_token);
        return Ok(render(&state, "fragments/entry.html", &context)?.into_response());
    }
    let mut changed = false;
    if user.mark_read_on_open && !detail.row.is_read {
        changed = reader::set_read(&state.db, user.id, &[entry_id], true).await? > 0;
        detail.row.is_read = true;
    }
    if headers.contains_key("hx-request") {
        return entry_response(&state, &ui, &detail, "fragments/entry.html", changed);
    }
    // Direct navigation (no JavaScript): a standalone page.
    let mut context = page_context(&ui, "reader");
    context.insert("title", &detail.row.title);
    // No list to step through or pane to close: the toolbar links back.
    context.insert("page", &true);
    insert_entry(&mut context, &detail);
    Ok(render(&state, "entry_page.html", &context)?.into_response())
}

#[derive(Deserialize)]
pub struct FlagForm {
    value: String,
}

pub async fn set_read(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<FlagForm>,
) -> AppResult<Response> {
    let read = form.value == "1";
    reader::set_read(&state.db, ui.user_id(), &[entry_id], read).await?;
    // The actions and the list item never show the body.
    let detail = reader::entry_without_content(&state.db, ui.user_id(), entry_id).await?;
    entry_response(&state, &ui, &detail, "fragments/entry_actions.html", true)
}

pub async fn set_starred(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<FlagForm>,
) -> AppResult<Response> {
    let starred = form.value == "1";
    reader::set_starred(&state.db, ui.user_id(), &[entry_id], starred).await?;
    let detail = reader::entry_without_content(&state.db, ui.user_id(), entry_id).await?;
    entry_response(&state, &ui, &detail, "fragments/entry_actions.html", true)
}

#[derive(Deserialize)]
pub struct MarkIdsForm {
    /// Comma-separated entry ids.
    ids: String,
}

/// Marks a batch of entries read (entries scrolled past in the list).
pub async fn mark_ids_read(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<MarkIdsForm>,
) -> AppResult<Response> {
    let ids: Vec<i64> = form
        .ids
        .split(',')
        .filter_map(|id| id.trim().parse().ok())
        .take(500)
        .collect();
    let changed = reader::set_read(&state.db, ui.user_id(), &ids, true).await?;
    let mut response = axum::http::StatusCode::NO_CONTENT.into_response();
    hx_trigger(&mut response, None, changed > 0);
    Ok(response)
}

#[derive(Deserialize)]
pub struct MarkReadForm {
    stream: String,
    #[serde(default)]
    rendered_at: Option<i64>,
    /// The list's unread filter, so htmx gets the same list back.
    #[serde(default)]
    unread: Option<String>,
}

pub async fn mark_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    CsrfForm { ui, form }: CsrfForm<MarkReadForm>,
) -> AppResult<Response> {
    let stream = parse_stream_key(&form.stream)?;
    let view = stream_view(&state, ui.user_id(), &stream).await?;
    let marked =
        reader::mark_stream_read(&state.db, ui.user_id(), &stream, form.rendered_at).await?;
    let message = Flash::success(format!(
        "Marked {marked} entr{} as read.",
        if marked == 1 { "y" } else { "ies" }
    ));
    if headers.contains_key("hx-request") {
        // htmx: the refreshed list (with a fresh `rendered_at` for the next
        // mark-all), a toast and a sidebar refresh.
        let query = ListQuery {
            unread: form.unread,
            fragment: Some("items".into()),
            ..ListQuery::default()
        };
        let mut response = listing(ui, state, stream, query).await?.into_response();
        hx_trigger(&mut response, Some(&message), true);
        return Ok(response);
    }
    flash::set(&ui.cookies, state.config.cookie_secure, &message);
    let target = if view.kind == "search" {
        format!(
            "/search?q={}",
            form_urlencoded::byte_serialize(view.query.as_bytes()).collect::<String>()
        )
    } else {
        view.path
    };
    Ok(Redirect::to(&target).into_response())
}

#[derive(Deserialize)]
pub struct Empty {}

pub async fn refresh_feed(
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Response> {
    if !reader::is_subscribed(&state.db, ui.user_id(), feed_id).await? {
        return Err(AppError::NotFound);
    }
    // Refresh inline so the user sees the result right away, unless the
    // worker is fetching the feed at this moment.
    if !crate::scheduler::claim(&state, feed_id).await? {
        flash::set(
            &ui.cookies,
            state.config.cookie_secure,
            &Flash::info("This feed is being refreshed right now."),
        );
        return Ok(Redirect::to(&format!("/feeds/{feed_id}")).into_response());
    }
    let report = crate::feed::refresh_feed(&state, feed_id).await?;
    let message = match &report.error {
        Some(error) => Flash::danger(format!("Refresh failed: {error}")),
        None if report.new_entries > 0 => {
            Flash::success(format!("{} new entries.", report.new_entries))
        }
        None => Flash::success("No new entries."),
    };
    flash::set(&ui.cookies, state.config.cookie_secure, &message);
    Ok(Redirect::to(&format!("/feeds/{feed_id}")).into_response())
}

/// Serves a feed's stored favicon to its subscribers. URLs carry the icon's
/// version (`?v=`), so responses are cacheable for a long time; SVG icons
/// are served under a script-free sandbox policy.
pub async fn feed_icon(
    ui: UiSession,
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
) -> AppResult<Response> {
    let icon = sqlx::query_as::<_, (String, Vec<u8>)>(
        "SELECT fi.content_type, fi.data FROM feed_icons fi
         JOIN subscriptions s ON s.feed_id = fi.feed_id AND s.user_id = ?
         WHERE fi.feed_id = ?",
    )
    .bind(ui.user_id())
    .bind(feed_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let (content_type, data) = icon;
    let mut response = data.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = content_type.parse() {
        headers.insert(axum::http::header::CONTENT_TYPE, value);
    }
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, max-age=604800"),
    );
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
        ),
    );
    Ok(response)
}

/// Shows an entry's full article, extracting it from the web page first
/// when it has not been fetched yet (or the last attempt failed).
pub async fn full_article(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Response> {
    let mut detail = reader::entry(&state.db, ui.user_id(), entry_id).await?;
    let mut failure = None;
    if detail.full_html.is_none() {
        if let Err(error) = crate::feed::extract::extract_entry(&state, entry_id).await? {
            failure = Some(error);
        }
        detail = reader::entry(&state.db, ui.user_id(), entry_id).await?;
    }
    choose_view(&mut detail, Some("full"));
    let mut response = entry_response(&state, &ui, &detail, "fragments/entry.html", false)?;
    if let Some(error) = failure {
        hx_trigger(
            &mut response,
            Some(&Flash::danger(format!(
                "Could not load the full article: {error}"
            ))),
            false,
        );
    }
    Ok(response)
}

#[derive(Deserialize)]
pub struct TagForm {
    name: String,
}

/// Renders the label chips of an entry (the pane's `#entry-tags`).
async fn entry_tags_response(
    state: &AppState,
    ui: &UiSession,
    entry_id: i64,
) -> AppResult<Response> {
    let detail = reader::entry_without_content(&state.db, ui.user_id(), entry_id).await?;
    let mut context = Context::new();
    context.insert("entry", &detail.row);
    context.insert("entry_tags", &detail.tags);
    context.insert("csrf_token", &ui.session.csrf_token);
    let mut response = render(state, "fragments/entry_tags.html", &context)?.into_response();
    hx_trigger(&mut response, None, true);
    Ok(response)
}

pub async fn add_entry_tag(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<TagForm>,
) -> AppResult<Response> {
    reader::entry_without_content(&state.db, ui.user_id(), entry_id).await?;
    reader::add_tag(&state.db, ui.user_id(), &[entry_id], &form.name).await?;
    entry_tags_response(&state, &ui, entry_id).await
}

pub async fn remove_entry_tag(
    State(state): State<AppState>,
    Path((entry_id, tag_id)): Path<(i64, i64)>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Response> {
    reader::remove_tag(&state.db, ui.user_id(), &[entry_id], tag_id).await?;
    entry_tags_response(&state, &ui, entry_id).await
}

pub async fn delete_tag(
    State(state): State<AppState>,
    Path(tag_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Response> {
    reader::delete_tag(&state.db, ui.user_id(), tag_id).await?;
    flash::set(
        &ui.cookies,
        state.config.cookie_secure,
        &Flash::success("Label deleted."),
    );
    Ok(Redirect::to("/").into_response())
}
