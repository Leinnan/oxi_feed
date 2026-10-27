//! Login, logout, first-user bootstrap and optional self-registration.

use axum::{
    extract::State,
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use serde_json::json;
use tera::Context;
use tower_cookies::{Cookie, Cookies, cookie::SameSite};

use super::render;
use crate::{
    AppError, AppResult, AppState, auth,
    extractors::{CsrfForm, UiForm},
    flash,
};

#[derive(Deserialize)]
pub struct Credentials {
    #[serde(default)]
    csrf_token: String,
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
pub struct Empty {}

/// Which anonymous form is being rendered.
#[derive(Clone, Copy)]
enum AuthPage {
    Login,
    Bootstrap,
    Register,
}

impl AuthPage {
    fn action(self) -> &'static str {
        match self {
            Self::Login => "/login",
            Self::Bootstrap => "/bootstrap",
            Self::Register => "/register",
        }
    }
}

async fn user_count(state: &AppState) -> AppResult<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&state.db)
        .await?)
}

/// Renders an anonymous form with a fresh double-submit CSRF token: the
/// cookie value must round-trip through the form, so a cross-site post
/// cannot guess it.
fn auth_page(
    state: &AppState,
    cookies: &Cookies,
    page: AuthPage,
    username: &str,
    error: Option<&str>,
) -> AppResult<Html<String>> {
    let token = auth::random_token(24);
    cookies.add(
        Cookie::build((auth::LOGIN_CSRF_COOKIE, token.clone()))
            .path("/")
            .http_only(true)
            .same_site(SameSite::Strict)
            .secure(state.config.cookie_secure)
            .build(),
    );
    let mut context = Context::new();
    context.insert("csrf_token", &token);
    context.insert("action", page.action());
    context.insert("username", username);
    if let Some(error) = error {
        context.insert("error", error);
    }
    match page {
        AuthPage::Login => {
            context.insert("title", "Sign in");
            context.insert("heading", "Welcome back");
            context.insert("subheading", "Sign in to read your feeds.");
            context.insert("submit", "Sign in");
            if state.config.registration_enabled {
                context.insert("footer_link", "/register");
                context.insert("footer_text", "Create an account");
            }
        }
        AuthPage::Bootstrap => {
            context.insert("title", "Set up");
            context.insert("heading", "Create the administrator");
            context.insert(
                "subheading",
                "This first account manages users and the instance.",
            );
            context.insert("submit", "Create account");
            context.insert("with_display_name", &true);
        }
        AuthPage::Register => {
            context.insert("title", "Register");
            context.insert("heading", "Create an account");
            context.insert("subheading", "Pick a username and a password.");
            context.insert("submit", "Create account");
            context.insert("with_display_name", &true);
            context.insert("footer_link", "/login");
            context.insert("footer_text", "Already have an account? Sign in");
        }
    }
    flash::take_into(cookies, &mut context);
    render(state, "auth.html", &context)
}

fn check_anonymous_csrf(cookies: &Cookies, supplied: &str) -> AppResult<()> {
    let expected = cookies
        .get(auth::LOGIN_CSRF_COOKIE)
        .map(|cookie| cookie.value().to_owned())
        .unwrap_or_default();
    if expected.is_empty() || !auth::secure_eq(&expected, supplied) {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

pub async fn login_page(State(state): State<AppState>, cookies: Cookies) -> AppResult<Response> {
    if user_count(&state).await? == 0 {
        return Ok(Redirect::to("/bootstrap").into_response());
    }
    if auth::session(&state, &cookies).await?.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    Ok(auth_page(&state, &cookies, AuthPage::Login, "", None)?.into_response())
}

pub async fn login(
    State(state): State<AppState>,
    cookies: Cookies,
    UiForm(form): UiForm<Credentials>,
) -> AppResult<Response> {
    check_anonymous_csrf(&cookies, &form.csrf_token)?;
    match auth::authenticate(&state, &form.username, &form.password).await {
        Ok(user_id) => {
            auth::create_session(&state, &cookies, user_id).await?;
            auth::audit(&state, Some(user_id), "user.login", None, json!({})).await?;
            Ok(Redirect::to("/").into_response())
        }
        Err(AppError::Unauthorized) => {
            auth::audit(
                &state,
                None,
                "user.login_failed",
                Some(&auth::token_hash(
                    &form.username.trim().to_ascii_lowercase(),
                )),
                json!({}),
            )
            .await?;
            let page = auth_page(
                &state,
                &cookies,
                AuthPage::Login,
                &form.username,
                Some("Invalid username or password."),
            )?;
            Ok((axum::http::StatusCode::UNAUTHORIZED, page).into_response())
        }
        Err(other) => Err(other),
    }
}

pub async fn logout(
    State(state): State<AppState>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    auth::destroy_session(&state, &ui.cookies).await?;
    Ok(Redirect::to("/login"))
}

pub async fn bootstrap_page(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Html<String>> {
    if user_count(&state).await? != 0 {
        return Err(AppError::NotFound);
    }
    auth_page(&state, &cookies, AuthPage::Bootstrap, "", None)
}

pub async fn bootstrap(
    State(state): State<AppState>,
    cookies: Cookies,
    UiForm(form): UiForm<Credentials>,
) -> AppResult<Response> {
    check_anonymous_csrf(&cookies, &form.csrf_token)?;
    let (username, display_name) = validate_identity(&form.username, &form.display_name)?;
    let password_hash = auth::hash_password(&form.password)?;
    let mut tx = crate::db::write_tx(&state.db).await?;
    sqlx::query(
        "INSERT INTO bootstrap_lock (id, touched_at) VALUES (1, unixepoch())
         ON CONFLICT(id) DO UPDATE SET touched_at = unixepoch()",
    )
    .execute(&mut *tx)
    .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&mut *tx)
        .await?;
    if count != 0 {
        return Err(AppError::NotFound);
    }
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, display_name, password_hash, is_admin)
         VALUES (?, ?, ?, 1) RETURNING id",
    )
    .bind(&username)
    .bind(&display_name)
    .bind(password_hash)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    auth::audit(&state, Some(user_id), "user.bootstrap", None, json!({})).await?;
    auth::create_session(&state, &cookies, user_id).await?;
    flash::set(
        &cookies,
        state.config.cookie_secure,
        &flash::Flash::success("Welcome! Add your first feed to get started."),
    );
    Ok(Redirect::to("/subscriptions").into_response())
}

pub async fn register_page(
    State(state): State<AppState>,
    cookies: Cookies,
) -> AppResult<Html<String>> {
    if !state.config.registration_enabled {
        return Err(AppError::NotFound);
    }
    auth_page(&state, &cookies, AuthPage::Register, "", None)
}

pub async fn register(
    State(state): State<AppState>,
    cookies: Cookies,
    UiForm(form): UiForm<Credentials>,
) -> AppResult<Response> {
    if !state.config.registration_enabled {
        return Err(AppError::NotFound);
    }
    check_anonymous_csrf(&cookies, &form.csrf_token)?;
    let user_id = match create_user(
        &state,
        &form.username,
        &form.display_name,
        &form.password,
        false,
    )
    .await
    {
        Ok(user_id) => user_id,
        Err(AppError::BadRequest(message) | AppError::Conflict(message)) => {
            let page = auth_page(
                &state,
                &cookies,
                AuthPage::Register,
                &form.username,
                Some(&message),
            )?;
            return Ok((axum::http::StatusCode::BAD_REQUEST, page).into_response());
        }
        Err(other) => return Err(other),
    };
    auth::audit(&state, Some(user_id), "user.register", None, json!({})).await?;
    auth::create_session(&state, &cookies, user_id).await?;
    Ok(Redirect::to("/subscriptions").into_response())
}

/// Validates and normalizes a username and display name.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for empty, oversized or malformed values.
pub fn validate_identity(username: &str, display_name: &str) -> AppResult<(String, String)> {
    let username = username.trim();
    if username.is_empty()
        || username.len() > 64
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
    {
        return Err(AppError::BadRequest(
            "username must be 1-64 characters of letters, digits, '-', '_', '.' or '@'".into(),
        ));
    }
    let display_name = display_name.trim();
    if display_name.chars().count() > 100 {
        return Err(AppError::BadRequest(
            "display name must be at most 100 characters".into(),
        ));
    }
    let display_name = if display_name.is_empty() {
        username
    } else {
        display_name
    };
    Ok((username.to_owned(), display_name.to_owned()))
}

/// Creates an account, rejecting duplicate usernames.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for invalid input and
/// [`AppError::Conflict`] when the username is taken.
pub async fn create_user(
    state: &AppState,
    username: &str,
    display_name: &str,
    password: &str,
    is_admin: bool,
) -> AppResult<i64> {
    let (username, display_name) = validate_identity(username, display_name)?;
    let password_hash = auth::hash_password(password)?;
    let result = sqlx::query_scalar(
        "INSERT INTO users (username, display_name, password_hash, is_admin)
         VALUES (?, ?, ?, ?) RETURNING id",
    )
    .bind(&username)
    .bind(&display_name)
    .bind(password_hash)
    .bind(is_admin)
    .fetch_one(&state.db)
    .await;
    match result {
        Ok(id) => Ok(id),
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => Err(
            AppError::Conflict(format!("username {username} is already taken")),
        ),
        Err(error) => Err(error.into()),
    }
}
