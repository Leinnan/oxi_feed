//! Request extractors for the web UI: session resolution with a login
//! redirect, and CSRF-checked form bodies.

use axum::{
    body::Bytes,
    extract::{FromRequest, FromRequestParts, Request},
    http::{HeaderMap, Method, StatusCode, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, de::DeserializeOwned};
use tower_cookies::Cookies;

use crate::{AppError, AppState, auth};

/// Largest urlencoded form body the UI accepts.
pub const FORM_BODY_LIMIT: usize = 64 * 1024;

/// Header htmx requests use to carry the session CSRF token.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Rejection for UI routes: anonymous page loads are redirected to the login
/// page (htmx requests receive an `HX-Redirect`), everything else renders
/// the error page.
pub enum UiRejection {
    /// No session: send the browser to `/login`.
    Login {
        /// The request came from htmx.
        htmx: bool,
    },
    /// Any other failure.
    Error(AppError),
}

impl From<AppError> for UiRejection {
    fn from(error: AppError) -> Self {
        Self::Error(error)
    }
}

impl IntoResponse for UiRejection {
    fn into_response(self) -> Response {
        match self {
            Self::Login { htmx: true } => {
                (StatusCode::UNAUTHORIZED, [("hx-redirect", "/login")]).into_response()
            }
            Self::Login { htmx: false } => Redirect::to("/login").into_response(),
            Self::Error(error) => error.into_response(),
        }
    }
}

fn is_htmx(headers: &HeaderMap) -> bool {
    headers.contains_key("hx-request")
}

/// Authenticated browser session resolved before the request body is read.
pub struct UiSession {
    /// The authenticated session.
    pub session: auth::Session,
    /// Cookie handle for handlers that set flash messages or rotate cookies.
    pub cookies: Cookies,
}

impl UiSession {
    /// The signed-in user's id.
    #[must_use]
    pub fn user_id(&self) -> i64 {
        self.session.user.id
    }
}

impl FromRequestParts<AppState> for UiSession {
    type Rejection = UiRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let cookies = Cookies::from_request_parts(parts, state)
            .await
            .map_err(|_| AppError::Unauthorized)?;
        match auth::session(state, &cookies).await? {
            Some(session) => Ok(Self { session, cookies }),
            None if parts.method == Method::GET => Err(UiRejection::Login {
                htmx: is_htmx(&parts.headers),
            }),
            None if is_htmx(&parts.headers) => Err(UiRejection::Login { htmx: true }),
            None => Err(AppError::Unauthorized.into()),
        }
    }
}

/// Session that must belong to an administrator.
pub struct AdminSession(pub UiSession);

impl FromRequestParts<AppState> for AdminSession {
    type Rejection = UiRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let session = UiSession::from_request_parts(parts, state).await?;
        if session.session.user.is_admin {
            Ok(Self(session))
        } else {
            Err(AppError::Forbidden.into())
        }
    }
}

#[derive(Deserialize)]
struct CsrfField {
    #[serde(default)]
    csrf_token: Option<String>,
}

/// A state-changing UI request: an authenticated session plus an urlencoded
/// body, accepted only when the CSRF token arrives either in the
/// `X-CSRF-Token` header (htmx) or a `csrf_token` form field.
pub struct CsrfForm<T> {
    /// The authenticated session.
    pub ui: UiSession,
    /// The decoded form body.
    pub form: T,
}

impl<T> FromRequest<AppState> for CsrfForm<T>
where
    T: DeserializeOwned,
{
    type Rejection = UiRejection;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let (mut parts, body) = req.into_parts();
        let ui = UiSession::from_request_parts(&mut parts, state).await?;
        let header_token = parts
            .headers
            .get(CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = read_body(Request::from_parts(parts, body), state).await?;
        let field: CsrfField = serde_urlencoded::from_bytes(&bytes)
            .map_err(|error| AppError::BadRequest(format!("invalid form: {error}")))?;
        let supplied = header_token.or(field.csrf_token).unwrap_or_default();
        auth::check_csrf(&ui.session, &supplied)?;
        let form = serde_urlencoded::from_bytes(&bytes)
            .map_err(|error| AppError::BadRequest(format!("invalid form: {error}")))?;
        Ok(Self { ui, form })
    }
}

/// Urlencoded form for anonymous routes (login, bootstrap) that rejects with
/// the HTML error surface.
pub struct UiForm<T>(pub T);

impl<T> FromRequest<AppState> for UiForm<T>
where
    T: DeserializeOwned,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let bytes = read_body(req, state).await?;
        serde_urlencoded::from_bytes(&bytes)
            .map(Self)
            .map_err(|error| AppError::BadRequest(format!("invalid form: {error}")))
    }
}

async fn read_body(req: Request, state: &AppState) -> Result<Bytes, AppError> {
    let mut req = req;
    axum::extract::DefaultBodyLimit::max(FORM_BODY_LIMIT).apply(&mut req);
    Bytes::from_request(req, state).await.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::PayloadTooLarge("form exceeds the allowed size".into())
        } else {
            AppError::BadRequest("could not read request body".into())
        }
    })
}
