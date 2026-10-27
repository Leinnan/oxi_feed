//! Google Reader compatible API, mounted at `/api/greader` and at
//! `/api/greader.php` (the path FreshRSS uses, so clients configured for
//! FreshRSS work unchanged).
//!
//! Clients authenticate with `ClientLogin` (username + API password) and
//! then send `Authorization: GoogleLogin auth=<token>`. Responses follow the
//! shapes FreshRSS and the original service produce; see `docs/GREADER.md`.

mod auth;
mod edit;
pub mod ids;
mod streams;
mod subscriptions;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request},
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};

use crate::{AppError, AppState};

/// Largest accepted request body (bulk `edit-tag` calls list many ids).
const BODY_LIMIT: usize = 1024 * 1024;

/// Builds the API router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/accounts/ClientLogin",
            get(auth::client_login).post(auth::client_login),
        )
        .route("/reader/api/0/token", get(auth::token).post(auth::token))
        .route("/reader/api/0/user-info", get(auth::user_info))
        .route("/reader/api/0/subscription/list", get(subscriptions::list))
        .route("/reader/api/0/subscription/edit", post(subscriptions::edit))
        .route(
            "/reader/api/0/subscription/quickadd",
            post(subscriptions::quickadd),
        )
        .route(
            "/reader/api/0/subscription/export",
            get(subscriptions::export),
        )
        .route("/reader/api/0/tag/list", get(subscriptions::tag_list))
        .route("/reader/api/0/unread-count", get(streams::unread_count))
        .route("/reader/api/0/stream/contents", get(streams::contents))
        .route(
            "/reader/api/0/stream/contents/{*stream}",
            get(streams::contents_path),
        )
        .route(
            "/reader/api/0/stream/items/ids",
            get(streams::item_ids).post(streams::item_ids),
        )
        .route(
            "/reader/api/0/stream/items/contents",
            get(streams::items_contents).post(streams::items_contents),
        )
        .route("/reader/api/0/edit-tag", post(edit::edit_tag))
        .route(
            "/reader/api/0/mark-all-as-read",
            post(edit::mark_all_as_read),
        )
        .route("/reader/api/0/rename-tag", post(edit::rename_tag))
        .route("/reader/api/0/disable-tag", post(edit::disable_tag))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

async fn not_found() -> GError {
    GError::NotFound
}

/// API errors, rendered as the plain-text bodies clients expect.
#[derive(Debug)]
pub enum GError {
    /// Missing or invalid token.
    Unauthorized,
    /// Unknown endpoint or object.
    NotFound,
    /// Invalid parameters.
    BadRequest(String),
    /// Internal failure.
    Internal(AppError),
}

impl From<AppError> for GError {
    fn from(error: AppError) -> Self {
        match error {
            AppError::Unauthorized | AppError::Forbidden => Self::Unauthorized,
            AppError::NotFound => Self::NotFound,
            AppError::BadRequest(message) | AppError::Conflict(message) => {
                Self::BadRequest(message)
            }
            other => Self::Internal(other),
        }
    }
}

impl From<sqlx::Error> for GError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.into())
    }
}

impl IntoResponse for GError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized".to_owned()),
            Self::NotFound => (StatusCode::NOT_FOUND, "Not Found".to_owned()),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            Self::Internal(error) => {
                tracing::error!(%error, "greader request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error".to_owned(),
                )
            }
        };
        (
            status,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            body,
        )
            .into_response()
    }
}

/// Result alias for API handlers.
pub type GResult<T> = Result<T, GError>;

/// Plain `OK` answer of write endpoints.
fn ok() -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], "OK").into_response()
}

/// The user behind a `GoogleLogin auth=` token.
#[derive(Debug, Clone)]
pub struct ApiUser {
    /// User id.
    pub id: i64,
    /// Username.
    pub username: String,
}

impl FromRequestParts<AppState> for ApiUser {
    type Rejection = GError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                let (scheme, rest) = value.trim().split_once(' ')?;
                scheme.eq_ignore_ascii_case("GoogleLogin").then_some(rest)
            })
            .and_then(|rest| rest.trim().strip_prefix("auth="))
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or(GError::Unauthorized)?;
        auth::token_user(state, token).await
    }
}

/// Request parameters from the query string and an urlencoded body, keeping
/// repeated keys (`i=1&i=2`).
#[derive(Debug, Default)]
pub struct Params(Vec<(String, String)>);

impl Params {
    fn parse(raw: &[u8]) -> Vec<(String, String)> {
        form_urlencoded::parse(raw).into_owned().collect()
    }

    /// First value of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// Every value of `key`.
    pub fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }
}

impl FromRequest<AppState> for Params {
    type Rejection = GError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let mut pairs = req
            .uri()
            .query()
            .map(|query| Self::parse(query.as_bytes()))
            .unwrap_or_default();
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|_| GError::BadRequest("could not read request body".into()))?;
        pairs.extend(Self::parse(&bytes));
        Ok(Self(pairs))
    }
}
