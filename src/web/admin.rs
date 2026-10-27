//! Administrator user management.

use axum::{
    extract::{Path, State},
    response::{Html, Redirect},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;

use super::{auth::create_user, page_context, render};
use crate::{
    AppError, AppResult, AppState, auth,
    extractors::{AdminSession, CsrfForm, UiSession},
    flash::{self, Flash},
};

#[derive(Serialize, FromRow)]
struct UserRow {
    id: i64,
    username: String,
    display_name: String,
    is_admin: bool,
    is_active: bool,
    created_at: i64,
    subscriptions: i64,
}

pub async fn list(
    AdminSession(ui): AdminSession,
    State(state): State<AppState>,
) -> AppResult<Html<String>> {
    let users = sqlx::query_as::<_, UserRow>(
        "SELECT u.id, u.username, u.display_name, u.is_admin, u.is_active, u.created_at,
                (SELECT count(*) FROM subscriptions s WHERE s.user_id = u.id) AS subscriptions
         FROM users u ORDER BY u.username COLLATE NOCASE",
    )
    .fetch_all(&state.db)
    .await?;
    let mut context = page_context(&ui, "admin");
    context.insert("title", "Users");
    context.insert("users", &users);
    render(&state, "admin_users.html", &context)
}

fn require_admin(ui: &UiSession) -> AppResult<()> {
    if ui.session.user.is_admin {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

fn done(state: &AppState, ui: &UiSession, flash: &Flash) -> Redirect {
    flash::set(&ui.cookies, state.config.cookie_secure, flash);
    Redirect::to("/admin/users")
}

#[derive(Deserialize)]
pub struct CreateForm {
    username: String,
    #[serde(default)]
    display_name: String,
    password: String,
    #[serde(default)]
    is_admin: Option<String>,
}

pub async fn create(
    State(state): State<AppState>,
    CsrfForm { ui, form }: CsrfForm<CreateForm>,
) -> AppResult<Redirect> {
    require_admin(&ui)?;
    match create_user(
        &state,
        &form.username,
        &form.display_name,
        &form.password,
        form.is_admin.is_some(),
    )
    .await
    {
        Ok(user_id) => {
            auth::audit(
                &state,
                Some(ui.user_id()),
                "admin.user_created",
                Some(&user_id.to_string()),
                json!({ "is_admin": form.is_admin.is_some() }),
            )
            .await?;
            Ok(done(
                &state,
                &ui,
                &Flash::success(format!("Created {}.", form.username.trim())),
            ))
        }
        Err(AppError::BadRequest(message) | AppError::Conflict(message)) => {
            Ok(done(&state, &ui, &Flash::danger(message)))
        }
        Err(other) => Err(other),
    }
}

#[derive(Deserialize)]
pub struct Empty {}

async fn username(state: &AppState, user_id: i64) -> AppResult<String> {
    sqlx::query_scalar("SELECT username FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

fn not_self(ui: &UiSession, user_id: i64) -> AppResult<()> {
    if ui.user_id() == user_id {
        Err(AppError::BadRequest(
            "you cannot change your own account here".into(),
        ))
    } else {
        Ok(())
    }
}

pub async fn toggle_active(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    require_admin(&ui)?;
    not_self(&ui, user_id)?;
    let name = username(&state, user_id).await?;
    sqlx::query("UPDATE users SET is_active = 1 - is_active WHERE id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;
    sqlx::query("DELETE FROM api_tokens WHERE user_id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;
    auth::audit(
        &state,
        Some(ui.user_id()),
        "admin.user_toggled_active",
        Some(&user_id.to_string()),
        json!({}),
    )
    .await?;
    Ok(done(
        &state,
        &ui,
        &Flash::success(format!("Updated {name}.")),
    ))
}

pub async fn toggle_admin(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    require_admin(&ui)?;
    not_self(&ui, user_id)?;
    let name = username(&state, user_id).await?;
    sqlx::query("UPDATE users SET is_admin = 1 - is_admin WHERE id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;
    auth::audit(
        &state,
        Some(ui.user_id()),
        "admin.user_toggled_admin",
        Some(&user_id.to_string()),
        json!({}),
    )
    .await?;
    Ok(done(
        &state,
        &ui,
        &Flash::success(format!("Updated {name}.")),
    ))
}

#[derive(Deserialize)]
pub struct ResetForm {
    password: String,
}

pub async fn reset_password(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
    CsrfForm { ui, form }: CsrfForm<ResetForm>,
) -> AppResult<Redirect> {
    require_admin(&ui)?;
    let name = username(&state, user_id).await?;
    let hash = match auth::hash_password(&form.password) {
        Ok(hash) => hash,
        Err(AppError::BadRequest(message)) => {
            return Ok(done(&state, &ui, &Flash::danger(message)));
        }
        Err(other) => return Err(other),
    };
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(user_id)
        .execute(&state.db)
        .await?;
    if user_id != ui.user_id() {
        sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(&state.db)
            .await?;
    }
    auth::audit(
        &state,
        Some(ui.user_id()),
        "admin.password_reset",
        Some(&user_id.to_string()),
        json!({}),
    )
    .await?;
    Ok(done(
        &state,
        &ui,
        &Flash::success(format!("Password of {name} reset.")),
    ))
}

pub async fn delete(
    State(state): State<AppState>,
    Path(user_id): Path<i64>,
    CsrfForm { ui, .. }: CsrfForm<Empty>,
) -> AppResult<Redirect> {
    require_admin(&ui)?;
    not_self(&ui, user_id)?;
    let name = username(&state, user_id).await?;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;
    auth::audit(
        &state,
        Some(ui.user_id()),
        "admin.user_deleted",
        Some(&user_id.to_string()),
        json!({ "username": name }),
    )
    .await?;
    Ok(done(
        &state,
        &ui,
        &Flash::success(format!("Deleted {name}.")),
    ))
}
