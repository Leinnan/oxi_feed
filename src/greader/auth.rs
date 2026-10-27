//! `ClientLogin`, write tokens and user info.

use axum::{
    Json,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;

use super::{ApiUser, GError, GResult, Params};
use crate::{AppState, auth};

/// Exchanges `Email` (username) and `Passwd` (API password) for a token.
pub async fn client_login(State(state): State<AppState>, params: Params) -> GResult<Response> {
    let username = params.get("Email").unwrap_or_default().trim().to_owned();
    let password = params.get("Passwd").unwrap_or_default();
    let identity = format!("greader:{username}");
    let failure = || {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Error=BadAuthentication\n",
        )
            .into_response()
    };
    if username.is_empty() || auth::login_locked(&state, &identity).await? {
        return Ok(failure());
    }
    let row = sqlx::query_as::<_, (i64, String)>(
        "SELECT u.id, p.password_hash FROM users u
         JOIN api_passwords p ON p.user_id = u.id
         WHERE u.username = ? AND u.is_active = 1",
    )
    .bind(&username)
    .fetch_optional(&state.db)
    .await?;
    let Some((user_id, _)) = row.filter(|(_, hash)| auth::verify_password(password, hash)) else {
        auth::login_failure(&state, &identity).await?;
        return Ok(failure());
    };
    auth::login_success(&state, &identity).await?;
    let token = format!("{user_id}/{}", auth::random_token(32));
    sqlx::query("INSERT INTO api_tokens (token_hash, user_id) VALUES (?, ?)")
        .bind(auth::token_hash(&token))
        .bind(user_id)
        .execute(&state.db)
        .await?;
    auth::audit(&state, Some(user_id), "greader.login", None, json!({})).await?;
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("SID={token}\nLSID=null\nAuth={token}\n"),
    )
        .into_response())
}

/// Resolves a client token to its user.
pub async fn token_user(state: &AppState, token: &str) -> GResult<ApiUser> {
    let hash = auth::token_hash(token);
    let user = sqlx::query_as::<_, (i64, String)>(
        "SELECT u.id, u.username FROM api_tokens t JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = ? AND u.is_active = 1",
    )
    .bind(&hash)
    .fetch_optional(&state.db)
    .await?
    .ok_or(GError::Unauthorized)?;
    // At most one write per minute per token.
    sqlx::query(
        "UPDATE api_tokens SET last_used_at = unixepoch()
         WHERE token_hash = ? AND (last_used_at IS NULL OR last_used_at < unixepoch() - 60)",
    )
    .bind(&hash)
    .execute(&state.db)
    .await?;
    Ok(ApiUser {
        id: user.0,
        username: user.1,
    })
}

/// The write token (`T`) of a user: stable, derived from the instance key.
#[must_use]
pub fn write_token(state: &AppState, user_id: i64) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(state.instance_key.as_slice()) else {
        return String::new();
    };
    mac.update(format!("greader-write:{user_id}").as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Checks the `T` parameter of a write call. The `GoogleLogin` header is
/// never sent ambiently by browsers, so a missing `T` is accepted (several
/// clients omit it); a wrong one is rejected.
pub fn check_write_token(state: &AppState, user: &ApiUser, params: &Params) -> GResult<()> {
    match params.get("T") {
        None | Some("") => Ok(()),
        Some(supplied) if auth::secure_eq(supplied, &write_token(state, user.id)) => Ok(()),
        Some(_) => Err(GError::Unauthorized),
    }
}

pub async fn token(State(state): State<AppState>, user: ApiUser) -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{}\n", write_token(&state, user.id)),
    )
        .into_response()
}

pub async fn user_info(user: ApiUser) -> Json<serde_json::Value> {
    Json(json!({
        "userId": user.id.to_string(),
        "userName": user.username,
        "userProfileId": user.id.to_string(),
        "userEmail": "",
    }))
}
