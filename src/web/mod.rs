//! Server-rendered web frontend (Tera + htmx).

mod admin;
mod auth;
mod reader;
mod settings;
mod subscriptions;

use std::{
    fmt::Write as _,
    path::{Component, Path},
};

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, Path as AxumPath, State},
    http::{HeaderMap, HeaderValue, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use tera::{Context, Kwargs, State as TeraState, Tera};

use crate::{
    AppError, AppResult, AppState, AssetSource, assets, extractors::UiSession, flash,
    middleware::security_header_values,
};

/// Builds the web UI router.
pub fn router(import_max_bytes: usize) -> Router<AppState> {
    Router::new()
        .route("/", get(reader::all))
        .route("/starred", get(reader::starred))
        .route("/feeds/{feed_id}", get(reader::feed))
        .route("/feeds/{feed_id}/refresh", post(reader::refresh_feed))
        .route("/feeds/{feed_id}/icon", get(reader::feed_icon))
        .route("/categories/{category_id}", get(reader::category))
        .route("/search", get(reader::search))
        .route("/sidebar", get(reader::sidebar))
        .route("/entries/mark-read", post(reader::mark_ids_read))
        .route("/entries/{entry_id}", get(reader::entry))
        .route("/entries/{entry_id}/read", post(reader::set_read))
        .route("/entries/{entry_id}/star", post(reader::set_starred))
        .route("/entries/{entry_id}/full", post(reader::full_article))
        .route("/entries/{entry_id}/tags", post(reader::add_entry_tag))
        .route(
            "/entries/{entry_id}/tags/{tag_id}/delete",
            post(reader::remove_entry_tag),
        )
        .route("/tags/{tag_id}", get(reader::tag))
        .route("/tags/{tag_id}/delete", post(reader::delete_tag))
        .route("/mark-read", post(reader::mark_read))
        .route(
            "/subscriptions",
            get(subscriptions::page).post(subscriptions::add),
        )
        .route("/subscriptions/{feed_id}", post(subscriptions::edit))
        .route(
            "/subscriptions/{feed_id}/unsubscribe",
            post(subscriptions::unsubscribe),
        )
        .route("/categories", post(subscriptions::create_category))
        .route(
            "/categories/{category_id}/rename",
            post(subscriptions::rename_category),
        )
        .route(
            "/categories/{category_id}/delete",
            post(subscriptions::delete_category),
        )
        .route("/filters", post(subscriptions::create_filter))
        .route(
            "/filters/{rule_id}/delete",
            post(subscriptions::delete_filter),
        )
        .route("/export.opml", get(subscriptions::export))
        .route(
            "/import",
            post(subscriptions::import)
                .layer(DefaultBodyLimit::max(subscriptions::OPML_BODY_LIMIT)),
        )
        .route(
            "/import/freshrss",
            post(subscriptions::import_freshrss).layer(DefaultBodyLimit::max(
                // Multipart framing on top of the file itself.
                import_max_bytes.saturating_add(64 * 1024),
            )),
        )
        .route("/import/jobs/{job_id}", get(subscriptions::import_job))
        .route("/offline", get(offline))
        .route("/login", get(auth::login_page).post(auth::login))
        .route("/logout", post(auth::logout))
        .route(
            "/bootstrap",
            get(auth::bootstrap_page).post(auth::bootstrap),
        )
        .route("/register", get(auth::register_page).post(auth::register))
        .route("/settings", get(settings::page))
        .route("/settings/password", post(settings::change_password))
        .route("/settings/api-password", post(settings::api_password))
        .route("/settings/preferences", post(settings::preferences))
        .route("/settings/sign-out-others", post(settings::sign_out_others))
        .route("/admin/users", get(admin::list).post(admin::create))
        .route("/admin/users/{user_id}/active", post(admin::toggle_active))
        .route("/admin/users/{user_id}/admin", post(admin::toggle_admin))
        .route(
            "/admin/users/{user_id}/password",
            post(admin::reset_password),
        )
        .route("/admin/users/{user_id}/delete", post(admin::delete))
}

/// Absolute base URL clients use to reach this server: the configured
/// public URL, or the request's `Host` header.
pub fn public_base(state: &AppState, headers: &HeaderMap) -> String {
    if let Some(url) = &state.config.public_url {
        return url.as_str().trim_end_matches('/').to_owned();
    }
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    let scheme = if state.config.cookie_secure {
        "https"
    } else {
        "http"
    };
    format!("{scheme}://{host}")
}

/// Template names that must be present for the UI to render.
const REQUIRED_TEMPLATES: &[&str] = &[
    "base.html",
    "auth.html",
    "settings.html",
    "admin_users.html",
    "reader.html",
    "entry_page.html",
    "subscriptions.html",
    "fragments/entry.html",
    "fragments/entry_actions.html",
    "fragments/entry_item.html",
    "fragments/entry_items.html",
    "fragments/sidebar.html",
    "fragments/entry_tags.html",
    "fragments/import_job.html",
    "offline.html",
];

/// Short age text: "just now", "5m", "3h", "4d", "6w".
#[must_use]
pub fn relative_age(seconds: i64) -> String {
    match seconds {
        ..60 => "just now".into(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..1_209_600 => format!("{}d", seconds / 86_400),
        _ => format!("{}w", seconds / 604_800),
    }
}

/// Loads the templates from the configured [`AssetSource`] and registers
/// the custom filters and functions.
///
/// # Errors
///
/// Returns [`AppError::Config`] when a filesystem override fails to parse or
/// a required template is missing.
pub fn load_templates(source: &AssetSource) -> AppResult<Tera> {
    fn urlencode(value: &str, _: Kwargs, _: &TeraState) -> String {
        form_urlencoded::byte_serialize(value.as_bytes()).collect()
    }

    fn utc(value: i64, _: Kwargs, _: &TeraState) -> String {
        time::OffsetDateTime::from_unix_timestamp(value)
            .ok()
            .and_then(|at| {
                at.format(time::macros::format_description!(
                    "[day] [month repr:short] [year], [hour]:[minute] UTC"
                ))
                .ok()
            })
            .unwrap_or_else(|| value.to_string())
    }

    fn iso(value: i64, _: Kwargs, _: &TeraState) -> String {
        time::OffsetDateTime::from_unix_timestamp(value)
            .ok()
            .and_then(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .unwrap_or_default()
    }

    fn ago(value: i64, _: Kwargs, _: &TeraState) -> String {
        relative_age(crate::db::now() - value)
    }

    /// `static_url(name="app.css")` → `/static/app.css?v=<digest>`.
    #[allow(clippy::needless_pass_by_value)] // signature required by Tera
    fn static_url(kwargs: Kwargs, _: &TeraState) -> tera::TeraResult<String> {
        let name: &str = kwargs.must_get("name")?;
        Ok(assets::static_url(name))
    }

    let mut tera = Tera::new();
    tera.register_filter("urlencode", urlencode);
    tera.register_filter("utc", utc);
    tera.register_filter("iso", iso);
    tera.register_filter("ago", ago);
    tera.register_function("static_url", static_url);
    match source {
        AssetSource::Directory(directory) => {
            tera.load_from_glob(&format!("{}/**/*.html", directory.display()))?;
        }
        AssetSource::Embedded => {
            // Bulk-insert everything before validation runs so templates can
            // reference each other regardless of order.
            tera.add_raw_templates(assets::html_templates())?;
        }
    }
    for name in REQUIRED_TEMPLATES {
        if !tera.contains_template(name) {
            return Err(AppError::Config(format!(
                "required template {name} is missing ({})",
                source.describe()
            )));
        }
    }
    Ok(tera)
}

/// Renders a template into an HTML response.
///
/// # Errors
///
/// Returns a template error when rendering fails.
pub fn render(state: &AppState, template: &str, context: &Context) -> AppResult<Html<String>> {
    Ok(Html(state.templates.render(template, context)?))
}

/// Context shared by every signed-in page: the user, the CSRF token, the
/// active navigation item and any pending flash message.
pub fn page_context(ui: &UiSession, active: &str) -> Context {
    let mut context = Context::new();
    context.insert("user", &ui.session.user);
    context.insert("csrf_token", &ui.session.csrf_token);
    context.insert("active", active);
    flash::take_into(&ui.cookies, &mut context);
    context
}

/// Sets `HX-Trigger` so htmx raises the `counts-changed` event (sidebar
/// refresh) and/or a `toast` event that app.js shows.
pub fn hx_trigger(response: &mut Response, toast: Option<&flash::Flash>, counts_changed: bool) {
    let Some(toast) = toast else {
        if counts_changed {
            response
                .headers_mut()
                .insert("hx-trigger", HeaderValue::from_static("counts-changed"));
        }
        return;
    };
    let mut events = serde_json::Map::new();
    events.insert(
        "toast".into(),
        serde_json::json!({ "kind": toast.kind, "message": toast.message }),
    );
    if counts_changed {
        events.insert("counts-changed".into(), serde_json::Value::Bool(true));
    }
    // `HeaderValue` only takes visible ASCII: escape everything else as
    // JSON `\u` sequences (valid JSON, decoded by htmx).
    let mut json = String::new();
    for character in serde_json::Value::Object(events).to_string().chars() {
        if character.is_ascii() && !character.is_ascii_control() {
            json.push(character);
        } else {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                let _ = write!(json, "\\u{unit:04x}");
            }
        }
    }
    if let Ok(value) = HeaderValue::from_str(&json) {
        response.headers_mut().insert("hx-trigger", value);
    }
}

/// Page the service worker shows when a navigation fails. It is cached,
/// so it carries no session data.
///
/// # Errors
///
/// Returns a template error when rendering fails.
pub async fn offline(State(state): State<AppState>) -> AppResult<Html<String>> {
    render(&state, "offline.html", &Context::new())
}

/// Serves the service worker from the site root, so its scope covers every
/// page. `no-cache` makes browsers check for a new version on each visit.
pub async fn service_worker(State(state): State<AppState>) -> Response {
    let precache = matches!(state.config.static_dir, AssetSource::Embedded);
    let mut response = Response::new(Body::from(assets::service_worker(precache)));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/javascript; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Liveness probe: answers without touching dependencies.
pub async fn health() -> &'static str {
    "ok"
}

/// Readiness probe: answers once SQLite responds.
///
/// # Errors
///
/// Returns a database error when SQLite is unreachable.
pub async fn ready(State(state): State<AppState>) -> AppResult<&'static str> {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.db)
        .await?;
    Ok("ready")
}

/// Unknown URLs get the HTML 404 page with the security headers.
pub async fn not_found() -> Response {
    let mut response = AppError::NotFound.into_response();
    let headers = response.headers_mut();
    for (name, value) in security_header_values() {
        headers.insert(name, value);
    }
    response
}

/// Serves `/static/*` from the embedded assets or the configured override.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for unknown or traversing paths.
pub async fn static_asset(
    State(state): State<AppState>,
    AxumPath(request_path): AxumPath<String>,
    uri: axum::http::Uri,
    request_headers: HeaderMap,
) -> AppResult<Response> {
    let path = Path::new(&request_path);
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(AppError::NotFound);
    }
    let mut content_encoding = None;
    let body = match &state.config.static_dir {
        AssetSource::Directory(directory) => Body::from(
            tokio::fs::read(directory.join(path))
                .await
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        AppError::NotFound
                    } else {
                        error.into()
                    }
                })?,
        ),
        // Embedded bytes are served in place, without a copy, or as one
        // of their precompressed encodings.
        AssetSource::Embedded => {
            let bytes = assets::static_file(&request_path).ok_or(AppError::NotFound)?;
            match assets::compressed(&request_path) {
                Some(compressed) => {
                    let (body, encoding) = match accepted_encoding(&request_headers) {
                        Some("br") => (compressed.br.as_slice(), Some("br")),
                        Some("gzip") => (compressed.gzip.as_slice(), Some("gzip")),
                        _ => (bytes, None),
                    };
                    content_encoding = encoding;
                    Body::from(body)
                }
                None => Body::from(bytes),
            }
        }
    };
    let content_type = match path.extension().and_then(|ext| ext.to_str()) {
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    };
    // Versioned URLs (`?v=` digests from `static_url`) never change content.
    let versioned = uri.query().is_some_and(|query| query.starts_with("v="));
    let cache_control = match &state.config.static_dir {
        AssetSource::Embedded if versioned => "public, max-age=31536000, immutable",
        AssetSource::Embedded => "public, max-age=3600",
        AssetSource::Directory(_) => "no-cache",
    };
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Some(encoding) = content_encoding {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    if assets::compressed(&request_path).is_some() {
        headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    Ok(response)
}

/// The preferred precompressed encoding the client accepts: `br`, else
/// `gzip` (an explicit `q=0` refuses an encoding).
fn accepted_encoding(headers: &HeaderMap) -> Option<&'static str> {
    let accepted = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let accepts = |wanted: &str| {
        accepted.split(',').any(|item| {
            let mut parts = item.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
                && !parts.any(|parameter| {
                    parameter
                        .strip_prefix("q=")
                        .and_then(|q| q.parse::<f32>().ok())
                        .is_some_and(|q| q <= 0.0)
                })
        })
    };
    if accepts("br") {
        Some("br")
    } else if accepts("gzip") {
        Some("gzip")
    } else {
        None
    }
}
