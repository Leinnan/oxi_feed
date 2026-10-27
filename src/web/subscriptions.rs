//! Subscription management: add (with autodiscovery), edit, unsubscribe,
//! categories, and OPML import/export.

use std::fmt::Write as _;

use axum::{
    extract::{Multipart, Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use super::{page_context, render};
use crate::{
    AppError, AppResult, AppState, auth,
    extractors::{CsrfForm, UiSession},
    feed,
    flash::{self, Flash},
    opml, reader,
};

/// Largest accepted OPML upload.
pub const OPML_BODY_LIMIT: usize = 2 * 1024 * 1024;

pub async fn page(ui: UiSession, State(state): State<AppState>) -> AppResult<Html<String>> {
    render_page(&state, &ui, None).await
}

/// What the add form showed when subscribing failed, so it can be shown
/// again with the error instead of losing the typed address.
struct AddError<'a> {
    form: &'a AddForm,
    message: String,
}

async fn render_page(
    state: &AppState,
    ui: &UiSession,
    add_error: Option<AddError<'_>>,
) -> AppResult<Html<String>> {
    let mut context = page_context(ui, "subscriptions");
    context.insert("title", "Feeds");
    let mut subscriptions = reader::subscriptions(&state.db, ui.user_id()).await?;
    // Failing feeds first: they are the ones needing attention.
    subscriptions.sort_by_key(|feed| feed.last_error.is_none());
    context.insert("subscriptions", &subscriptions);
    context.insert(
        "categories",
        &reader::categories(&state.db, ui.user_id()).await?,
    );
    context.insert(
        "filters",
        &crate::filters::list(&state.db, ui.user_id()).await?,
    );
    if let Some(job) = crate::freshrss::latest_job(state, ui.user_id()).await? {
        context.insert("import_job", &job);
    }
    if let Some(error) = add_error {
        context.insert("add_error", &error.message);
        context.insert("add_url", &error.form.url);
        context.insert("add_category_id", &error.form.category_id);
        context.insert("add_new_category", &error.form.new_category);
    }
    render(state, "subscriptions.html", &context)
}

/// Re-renders the page with the add form's values and `message`.
async fn add_failed(
    state: &AppState,
    ui: &UiSession,
    form: &AddForm,
    message: String,
) -> AppResult<Response> {
    let page = render_page(state, ui, Some(AddError { form, message })).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

fn back(state: &AppState, ui: &UiSession, message: &Flash) -> Redirect {
    flash::set(&ui.cookies, state.config.cookie_secure, message);
    Redirect::to("/subscriptions")
}

/// Parses an optional category select value (`""` means none).
fn category_field(raw: &str) -> AppResult<Option<i64>> {
    match raw.trim() {
        "" => Ok(None),
        value => value
            .parse()
            .map(Some)
            .map_err(|_| AppError::BadRequest("invalid category".into())),
    }
}

#[derive(Deserialize)]
pub struct AddForm {
    url: String,
    #[serde(default)]
    category_id: String,
    #[serde(default)]
    new_category: String,
}

pub async fn add(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<AddForm>,
) -> AppResult<Response> {
    let category_id = if form.new_category.trim().is_empty() {
        category_field(&form.category_id)?
    } else {
        match reader::ensure_category(&state.db, ui.user_id(), &form.new_category).await {
            Ok(id) => Some(id),
            Err(AppError::BadRequest(message)) => {
                return add_failed(&state, &ui, &form, message).await;
            }
            Err(other) => return Err(other),
        }
    };
    let message = match feed::subscribe(&state, ui.user_id(), &form.url, category_id).await {
        Ok(subscribed) if subscribed.already_subscribed => {
            Flash::success(format!("You already follow {}.", subscribed.title))
        }
        Ok(subscribed) => {
            flash::set(
                &ui.cookies,
                state.config.cookie_secure,
                &Flash::success(format!("Subscribed to {}.", subscribed.title)),
            );
            return Ok(Redirect::to(&format!("/feeds/{}", subscribed.feed_id)).into_response());
        }
        Err(AppError::BadRequest(message)) => {
            return add_failed(&state, &ui, &form, message).await;
        }
        Err(other) => return Err(other),
    };
    Ok(back(&state, &ui, &message).into_response())
}

#[derive(Deserialize)]
pub struct EditForm {
    #[serde(default)]
    title: String,
    #[serde(default)]
    category_id: String,
    #[serde(default)]
    full_content: Option<String>,
}

pub async fn edit(
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<EditForm>,
) -> AppResult<Redirect> {
    let category_id = category_field(&form.category_id)?;
    reader::update_subscription(
        &state.db,
        ui.user_id(),
        feed_id,
        Some(&form.title),
        Some(category_id),
        Some(form.full_content.is_some()),
    )
    .await?;
    if form.full_content.is_some() {
        // Fetch full articles for recent entries right away.
        state.extract_signal.notify_one();
    }
    Ok(back(&state, &ui, &Flash::success("Subscription updated.")))
}

#[derive(Deserialize)]
pub struct Empty {}

pub async fn unsubscribe(
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    reader::unsubscribe(&state.db, ui.user_id(), feed_id).await?;
    Ok(back(&state, &ui, &Flash::success("Unsubscribed.")))
}

#[derive(Deserialize)]
pub struct CategoryForm {
    name: String,
}

pub async fn create_category(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<CategoryForm>,
) -> AppResult<Redirect> {
    Ok(
        match reader::ensure_category(&state.db, ui.user_id(), &form.name).await {
            Ok(_) => back(&state, &ui, &Flash::success("Category created.")),
            Err(AppError::BadRequest(message)) => back(&state, &ui, &Flash::danger(message)),
            Err(other) => return Err(other),
        },
    )
}

pub async fn rename_category(
    State(state): State<AppState>,
    Path(category_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<CategoryForm>,
) -> AppResult<Redirect> {
    Ok(
        match reader::rename_category(&state.db, ui.user_id(), category_id, &form.name).await {
            Ok(()) => back(&state, &ui, &Flash::success("Category renamed.")),
            Err(AppError::BadRequest(message)) => back(&state, &ui, &Flash::danger(message)),
            Err(other) => return Err(other),
        },
    )
}

pub async fn delete_category(
    State(state): State<AppState>,
    Path(category_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    reader::delete_category(&state.db, ui.user_id(), category_id).await?;
    Ok(back(
        &state,
        &ui,
        &Flash::success("Category deleted; its feeds are now uncategorized."),
    ))
}

pub async fn export(ui: UiSession, State(state): State<AppState>) -> AppResult<Response> {
    let subscriptions = reader::subscriptions(&state.db, ui.user_id()).await?;
    let categories = reader::categories(&state.db, ui.user_id()).await?;
    let feeds: Vec<opml::ExportFeed<'_>> = subscriptions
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
    let document = opml::export(&ui.session.user.username, &feeds)?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/x-opml; charset=utf-8".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"oxi_feed-subscriptions.opml\"".to_owned(),
            ),
        ],
        document,
    )
        .into_response())
}

pub async fn import(
    ui: UiSession,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Redirect> {
    let mut csrf = String::new();
    let mut document = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::BadRequest(error.body_text()))?
    {
        match field.name() {
            Some("csrf_token") => {
                csrf = field
                    .text()
                    .await
                    .map_err(|error| AppError::BadRequest(error.body_text()))?;
            }
            Some("opml") => {
                document = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|error| AppError::BadRequest(error.body_text()))?,
                );
            }
            _ => {}
        }
    }
    auth::check_csrf(&ui.session, &csrf)?;
    let Some(document) = document.filter(|bytes| !bytes.is_empty()) else {
        return Ok(back(
            &state,
            &ui,
            &Flash::danger("Choose an OPML file to import."),
        ));
    };
    let outlines = match opml::parse(&document) {
        Ok(outlines) => outlines,
        Err(AppError::BadRequest(message)) => {
            return Ok(back(&state, &ui, &Flash::danger(message)));
        }
        Err(other) => return Err(other),
    };
    let (mut added, mut skipped, mut invalid) = (0, 0, 0);
    for outline in &outlines {
        let category_id = match outline.category.as_deref() {
            Some(name) => reader::ensure_category(&state.db, ui.user_id(), name)
                .await
                .ok(),
            None => None,
        };
        match feed::subscribe_deferred(
            &state,
            ui.user_id(),
            &outline.url,
            category_id,
            outline.title.as_deref(),
        )
        .await
        {
            Ok(true) => added += 1,
            Ok(false) => skipped += 1,
            Err(AppError::BadRequest(_)) => invalid += 1,
            Err(other) => return Err(other),
        }
    }
    state.refresh_signal.notify_one();
    let mut message = format!("Imported {added} feeds");
    if skipped > 0 {
        let _ = write!(message, ", {skipped} already followed");
    }
    if invalid > 0 {
        let _ = write!(message, ", {invalid} invalid");
    }
    message.push_str(". New feeds are fetched in the background.");
    Ok(back(&state, &ui, &Flash::success(message)))
}

#[derive(Deserialize)]
pub struct FilterForm {
    #[serde(default)]
    scope: String,
    #[serde(default)]
    field: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    action: String,
    /// Also apply the rule to the current unread entries.
    #[serde(default)]
    apply_now: Option<String>,
}

pub async fn create_filter(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<FilterForm>,
) -> AppResult<Redirect> {
    let new = crate::filters::NewRule {
        scope: &form.scope,
        field: &form.field,
        pattern: &form.pattern,
        action: &form.action,
    };
    let message = match crate::filters::create(&state.db, ui.user_id(), &new).await {
        Ok(rule) if form.apply_now.is_some() => {
            let changed =
                crate::filters::apply_to_unread(&state.db, &rule, crate::db::now()).await?;
            Flash::success(format!(
                "Filter added; it matched {changed} unread entr{}.",
                if changed == 1 { "y" } else { "ies" }
            ))
        }
        Ok(_) => Flash::success("Filter added."),
        Err(AppError::BadRequest(message)) => Flash::danger(message),
        Err(other) => return Err(other),
    };
    Ok(back(&state, &ui, &message))
}

pub async fn delete_filter(
    State(state): State<AppState>,
    Path(rule_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    crate::filters::delete(&state.db, ui.user_id(), rule_id).await?;
    Ok(back(&state, &ui, &Flash::success("Filter removed.")))
}

/// Maps a multipart error, keeping the body limit's 413.
#[allow(clippy::needless_pass_by_value)] // shape required by `map_err`
fn multipart_error(error: axum::extract::multipart::MultipartError) -> AppError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        AppError::PayloadTooLarge(error.body_text())
    } else {
        AppError::BadRequest(error.body_text())
    }
}

/// An upload on disk, removed unless handed over to an import job.
struct Upload {
    path: std::path::PathBuf,
    keep: bool,
}

impl Drop for Upload {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// `POST /import/freshrss`: stores the uploaded export next to the
/// database and starts a background import job.
pub async fn import_freshrss(
    ui: UiSession,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Redirect> {
    use tokio::io::AsyncWriteExt as _;

    let directory = crate::freshrss::imports_dir(&state);
    tokio::fs::create_dir_all(&directory).await?;
    let mut upload = Upload {
        path: directory.join(format!(
            "freshrss-{}-{}.upload",
            ui.user_id(),
            auth::random_token(12)
        )),
        keep: false,
    };
    let mut csrf_checked = false;
    let mut received = 0_usize;
    let mut options = crate::freshrss::ImportOptions {
        read_state: false,
        starred_labels: false,
        settings: false,
    };
    let limit = state.config.import_max_bytes;
    while let Some(mut field) = multipart.next_field().await.map_err(multipart_error)? {
        match field.name() {
            Some("csrf_token") => {
                let token = field.text().await.map_err(multipart_error)?;
                auth::check_csrf(&ui.session, &token)?;
                csrf_checked = true;
            }
            Some("read_state") => options.read_state = true,
            Some("starred_labels") => options.starred_labels = true,
            Some("settings") => options.settings = true,
            Some("export") => {
                // Nothing is written to disk before the CSRF token (sent
                // first by the form) checked out.
                if !csrf_checked {
                    return Err(AppError::Forbidden);
                }
                let mut file = tokio::fs::File::create(&upload.path).await?;
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    received += chunk.len();
                    if received > limit {
                        return Err(AppError::PayloadTooLarge(format!(
                            "exports larger than {} MiB are not accepted",
                            limit / 1024 / 1024
                        )));
                    }
                    file.write_all(&chunk).await?;
                }
                file.flush().await?;
            }
            _ => {}
        }
    }
    if !csrf_checked {
        return Err(AppError::Forbidden);
    }
    if received == 0 {
        return Ok(back(
            &state,
            &ui,
            &Flash::danger("Choose the ZIP file exported from FreshRSS."),
        ));
    }
    let job_id = match crate::freshrss::create_job(&state, ui.user_id()).await {
        Ok(id) => id,
        Err(AppError::Conflict(message)) => {
            return Ok(back(
                &state,
                &ui,
                &Flash::danger(format!("Not started: {message}.")),
            ));
        }
        Err(other) => return Err(other),
    };
    upload.keep = true;
    tokio::spawn(crate::freshrss::run(
        state.clone(),
        job_id,
        ui.user_id(),
        upload.path.clone(),
        options,
    ));
    Ok(back(
        &state,
        &ui,
        &Flash::success("FreshRSS import started; progress is shown below."),
    ))
}

/// `GET /import/jobs/{id}`: the job card (polled while the job runs).
pub async fn import_job(
    ui: UiSession,
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
) -> AppResult<Html<String>> {
    let job = crate::freshrss::job(&state, ui.user_id(), job_id).await?;
    let mut context = tera::Context::new();
    context.insert("import_job", &job);
    render(&state, "fragments/import_job.html", &context)
}
