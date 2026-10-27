//! Per-user settings: password, Google Reader API password, display
//! preferences, and other sessions.

use axum::{
    extract::State,
    http::HeaderMap,
    response::{Html, Redirect},
};
use serde::Deserialize;
use serde_json::json;

use super::{page_context, public_base, render};
use crate::{
    AppError, AppResult, AppState, auth,
    extractors::{CsrfForm, UiSession},
    flash::{self, Flash},
};

pub async fn page(
    ui: UiSession,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Html<String>> {
    let mut context = page_context(&ui, "settings");
    context.insert("title", "Settings");
    let has_api_password: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM api_passwords WHERE user_id = ?)")
            .bind(ui.user_id())
            .fetch_one(&state.db)
            .await?;
    let sessions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sessions WHERE user_id = ? AND expires_at > unixepoch()",
    )
    .bind(ui.user_id())
    .fetch_one(&state.db)
    .await?;
    context.insert("has_api_password", &has_api_password);
    context.insert("session_count", &sessions);
    context.insert(
        "greader_url",
        &format!("{}/api/greader", public_base(&state, &headers)),
    );
    render(&state, "settings.html", &context)
}

#[derive(Deserialize)]
pub struct PasswordForm {
    current_password: String,
    new_password: String,
}

pub async fn change_password(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<PasswordForm>,
) -> AppResult<Redirect> {
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
        .bind(ui.user_id())
        .fetch_one(&state.db)
        .await?;
    if !auth::verify_password(&form.current_password, &hash) {
        flash::set(
            &ui.cookies,
            state.config.cookie_secure,
            &Flash::danger("The current password is not correct."),
        );
        return Ok(Redirect::to("/settings"));
    }
    let new_hash = match auth::hash_password(&form.new_password) {
        Ok(hash) => hash,
        Err(AppError::BadRequest(message)) => {
            flash::set(
                &ui.cookies,
                state.config.cookie_secure,
                &Flash::danger(message),
            );
            return Ok(Redirect::to("/settings"));
        }
        Err(other) => return Err(other),
    };
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(new_hash)
        .bind(ui.user_id())
        .execute(&state.db)
        .await?;
    revoke_other_sessions(&state, &ui).await?;
    auth::audit(
        &state,
        Some(ui.user_id()),
        "user.password_changed",
        None,
        json!({}),
    )
    .await?;
    flash::set(
        &ui.cookies,
        state.config.cookie_secure,
        &Flash::success("Password changed. Other sessions were signed out."),
    );
    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct ApiPasswordForm {
    #[serde(default)]
    api_password: String,
    #[serde(default)]
    remove: Option<String>,
}

pub async fn api_password(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<ApiPasswordForm>,
) -> AppResult<Redirect> {
    let message = if form.remove.is_some() {
        sqlx::query("DELETE FROM api_passwords WHERE user_id = ?")
            .bind(ui.user_id())
            .execute(&state.db)
            .await?;
        "API access disabled."
    } else {
        let hash = match auth::hash_password(&form.api_password) {
            Ok(hash) => hash,
            Err(AppError::BadRequest(message)) => {
                flash::set(
                    &ui.cookies,
                    state.config.cookie_secure,
                    &Flash::danger(message),
                );
                return Ok(Redirect::to("/settings"));
            }
            Err(other) => return Err(other),
        };
        sqlx::query(
            "INSERT INTO api_passwords (user_id, password_hash) VALUES (?, ?)
             ON CONFLICT(user_id) DO UPDATE SET password_hash = excluded.password_hash,
               updated_at = unixepoch()",
        )
        .bind(ui.user_id())
        .bind(hash)
        .execute(&state.db)
        .await?;
        "API password saved. Existing app logins were signed out."
    };
    // Either way, previously issued client tokens stop working.
    sqlx::query("DELETE FROM api_tokens WHERE user_id = ?")
        .bind(ui.user_id())
        .execute(&state.db)
        .await?;
    auth::audit(
        &state,
        Some(ui.user_id()),
        "user.api_password_changed",
        None,
        json!({}),
    )
    .await?;
    flash::set(
        &ui.cookies,
        state.config.cookie_secure,
        &Flash::success(message),
    );
    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct PreferencesForm {
    #[serde(default)]
    mark_read_on_open: Option<String>,
    #[serde(default)]
    unread_only: Option<String>,
    #[serde(default)]
    mark_read_on_scroll: Option<String>,
    #[serde(default)]
    display_name: String,
}

pub async fn preferences(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<PreferencesForm>,
) -> AppResult<Redirect> {
    let display_name = form.display_name.trim();
    if display_name.is_empty() || display_name.chars().count() > 100 {
        flash::set(
            &ui.cookies,
            state.config.cookie_secure,
            &Flash::danger("Display name must be 1-100 characters."),
        );
        return Ok(Redirect::to("/settings"));
    }
    sqlx::query(
        "UPDATE users SET mark_read_on_open = ?, unread_only = ?, mark_read_on_scroll = ?,
           display_name = ?
         WHERE id = ?",
    )
    .bind(form.mark_read_on_open.is_some())
    .bind(form.unread_only.is_some())
    .bind(form.mark_read_on_scroll.is_some())
    .bind(display_name)
    .bind(ui.user_id())
    .execute(&state.db)
    .await?;
    flash::set(
        &ui.cookies,
        state.config.cookie_secure,
        &Flash::success("Preferences saved."),
    );
    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct Empty {}

pub async fn sign_out_others(
    State(state): State<AppState>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    revoke_other_sessions(&state, &ui).await?;
    flash::set(
        &ui.cookies,
        state.config.cookie_secure,
        &Flash::success("Signed out of every other browser."),
    );
    Ok(Redirect::to("/settings"))
}

async fn revoke_other_sessions(state: &AppState, ui: &UiSession) -> AppResult<()> {
    let current = ui
        .cookies
        .get(auth::SESSION_COOKIE)
        .map(|cookie| auth::token_hash(cookie.value()))
        .unwrap_or_default();
    sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash <> ?")
        .bind(ui.user_id())
        .bind(current)
        .execute(&state.db)
        .await?;
    Ok(())
}
