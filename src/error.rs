use std::borrow::Cow;

use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};

/// Result alias for application fallibility; every handler returns this.
pub type AppResult<T> = Result<T, AppError>;

/// The single application error type shared by the web UI and the APIs.
///
/// Response adapters classify through [`AppError::status`] and
/// [`AppError::public_message`], so internal failures never leak their
/// source text to clients.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// Server-side misconfiguration; the operator, not the caller, must fix it.
    #[error("{0}")]
    Config(String),
    /// No or invalid credentials.
    #[error("authentication required")]
    Unauthorized,
    /// Authenticated, but not allowed to perform the action.
    #[error("forbidden")]
    Forbidden,
    /// The requested resource does not exist (or existence is withheld).
    #[error("not found")]
    NotFound,
    /// Client input failed validation; the message is safe to display.
    #[error("{0}")]
    BadRequest(String),
    /// A client-facing conflict (e.g. duplicate username).
    #[error("{0}")]
    Conflict(String),
    /// The request body exceeds the route's size limit.
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    /// A database error occurred.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// A database migration failed (startup only).
    #[error(transparent)]
    Migration(#[from] sqlx::migrate::MigrateError),
    /// Template rendering failed.
    #[error(transparent)]
    Template(#[from] tera::Error),
    /// An outbound HTTP request failed.
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    /// A filesystem operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl AppError {
    /// HTTP status this error maps to.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Config(_)
            | Self::Database(_)
            | Self::Migration(_)
            | Self::Template(_)
            | Self::Http(_)
            | Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Message that is safe to send to clients. Every internal source (SQL,
    /// templates, HTTP client, filesystem, environment) is redacted.
    #[must_use]
    pub fn public_message(&self) -> Cow<'_, str> {
        if self.is_internal() {
            Cow::Borrowed("internal server error")
        } else {
            Cow::Owned(self.to_string())
        }
    }

    /// True when the error represents an unexpected server-side failure and
    /// should be logged at error level with its full internals.
    #[must_use]
    pub fn is_internal(&self) -> bool {
        matches!(
            self,
            Self::Config(_)
                | Self::Database(_)
                | Self::Migration(_)
                | Self::Template(_)
                | Self::Http(_)
                | Self::Io(_)
        )
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        let message = self.public_message();
        if self.is_internal() {
            tracing::error!(error = %self, "request failed");
        }
        let code = status.as_u16();
        let heading = status.canonical_reason().unwrap_or("Request failed");
        let action = if matches!(self, Self::Unauthorized) {
            r#"<a class="btn-primary" href="/login">Sign in</a>"#
        } else {
            r#"<a class="btn-primary" href="/">Return home</a>"#
        };
        (
            status,
            Html(format!(
                r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="color-scheme" content="light dark">
  <title>{code} · oxi_feed</title>
  <script src="/static/theme-init.js"></script>
  <link rel="icon" href="/static/favicon.svg" type="image/svg+xml">
  <link rel="stylesheet" href="/static/app.css">
</head>
<body class="min-h-screen bg-surface text-ink">
  <main class="mx-auto flex min-h-screen max-w-md flex-col justify-center gap-3 px-4">
    <p class="text-6xl font-bold text-muted">{code}</p>
    <h1 class="text-2xl font-semibold">{heading}</h1>
    <p class="text-muted">{message}</p>
    <div class="mt-4">{action}</div>
  </main>
</body>
</html>"#,
                message = escape(&message)
            )),
        )
            .into_response()
    }
}

/// Minimal HTML escaping for text interpolated outside Tera.
#[must_use]
pub fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use axum::http::StatusCode;

    use super::AppError;

    #[test]
    fn client_facing_variants_keep_their_messages() {
        let error = AppError::BadRequest("name must not be empty".into());
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.public_message(), "name must not be empty");
    }

    #[test]
    fn internal_variants_are_redacted_to_500() {
        let error = AppError::Database(sqlx::Error::RowNotFound);
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.public_message(), "internal server error");
        assert!(error.is_internal());
    }
}
