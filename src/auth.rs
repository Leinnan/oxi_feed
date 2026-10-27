//! Passwords, browser sessions, CSRF tokens, login throttling and the
//! Google Reader API tokens.

use std::fmt::Write as _;

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::Rng;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use subtle::ConstantTimeEq;
use tower_cookies::{Cookie, Cookies, cookie::SameSite};

use crate::{AppError, AppResult, AppState, db::now};

/// Name of the browser session cookie.
pub const SESSION_COOKIE: &str = "oxi_feed_session";
/// Name of the anonymous double-submit cookie guarding the login form.
pub const LOGIN_CSRF_COOKIE: &str = "oxi_feed_login_csrf";
const LOGIN_FAILURE_LIMIT: i64 = 5;
const LOGIN_LOCK_SECONDS: i64 = 900;

/// Shortest accepted password, in characters.
pub const MIN_PASSWORD: usize = 8;

/// An authenticated account as exposed to handlers and templates.
#[derive(Debug, Clone, Serialize, FromRow)]
#[allow(clippy::struct_excessive_bools)] // independent display preferences
pub struct User {
    /// Database id.
    pub id: i64,
    /// Unique login name.
    pub username: String,
    /// Name shown in the UI.
    pub display_name: String,
    /// Whether the account manages other users.
    pub is_admin: bool,
    /// Open entries are marked read automatically.
    pub mark_read_on_open: bool,
    /// Lists default to unread entries only.
    pub unread_only: bool,
    /// Entries scrolled past in the list are marked read.
    pub mark_read_on_scroll: bool,
}

/// A browser session: the user plus the per-session CSRF token.
#[derive(Debug, Clone)]
pub struct Session {
    /// The signed-in user.
    pub user: User,
    /// Token every state-changing form or htmx request must echo.
    pub csrf_token: String,
}

/// Login throttling is keyed by the SHA-256 of the lowercased username so the
/// raw name never rests in the throttle table.
fn login_identity(username: &str) -> String {
    token_hash(&username.trim().to_ascii_lowercase())
}

/// Returns true when login attempts for this username are locked out.
///
/// # Errors
///
/// Returns a database error when the throttle table cannot be read.
pub async fn login_locked(state: &AppState, username: &str) -> AppResult<bool> {
    let locked_until: Option<Option<i64>> =
        sqlx::query_scalar("SELECT locked_until FROM login_throttle WHERE identity_hash = ?")
            .bind(login_identity(username))
            .fetch_optional(&state.db)
            .await?;
    Ok(locked_until.flatten().is_some_and(|until| until > now()))
}

/// Records a failed login attempt. After five consecutive failures the
/// identity is locked out for fifteen minutes.
///
/// # Errors
///
/// Returns a database error when the throttle table cannot be written.
pub async fn login_failure(state: &AppState, username: &str) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO login_throttle (identity_hash, failures, locked_until, updated_at)
         VALUES (?, 1, NULL, unixepoch())
         ON CONFLICT(identity_hash) DO UPDATE SET
           failures = CASE
             WHEN login_throttle.locked_until IS NOT NULL AND login_throttle.locked_until > unixepoch()
               THEN login_throttle.failures
             WHEN login_throttle.locked_until IS NOT NULL
               THEN 1
             ELSE login_throttle.failures + 1 END,
           locked_until = CASE
             WHEN login_throttle.locked_until IS NOT NULL AND login_throttle.locked_until > unixepoch()
               THEN login_throttle.locked_until
             WHEN login_throttle.locked_until IS NOT NULL
               THEN NULL
             WHEN login_throttle.failures + 1 >= ?
               THEN unixepoch() + ?
             ELSE NULL END,
           updated_at = unixepoch()",
    )
    .bind(login_identity(username))
    .bind(LOGIN_FAILURE_LIMIT)
    .bind(LOGIN_LOCK_SECONDS)
    .execute(&state.db)
    .await?;
    Ok(())
}

/// Clears throttling state after a successful login.
///
/// # Errors
///
/// Returns a database error when the throttle table cannot be written.
pub async fn login_success(state: &AppState, username: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM login_throttle WHERE identity_hash = ?")
        .bind(login_identity(username))
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Checks a username/password pair against the users table, applying the
/// login throttle. Returns the user id on success.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] on bad credentials, locked or inactive
/// accounts, and a database error when the lookup fails.
pub async fn authenticate(state: &AppState, username: &str, password: &str) -> AppResult<i64> {
    if login_locked(state, username).await? {
        return Err(AppError::Unauthorized);
    }
    let row = sqlx::query_as::<_, (i64, String, bool)>(
        "SELECT id, password_hash, is_active FROM users WHERE username = ?",
    )
    .bind(username.trim())
    .fetch_optional(&state.db)
    .await?;
    match row {
        Some((id, hash, true)) if verify_password(password, &hash) => {
            login_success(state, username).await?;
            Ok(id)
        }
        _ => {
            login_failure(state, username).await?;
            Err(AppError::Unauthorized)
        }
    }
}

/// Hashes a password with Argon2id for storage.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] when the password is outside the
/// 8-1024 character limit, and an internal error when hashing fails.
pub fn hash_password(password: &str) -> AppResult<String> {
    let length = password.chars().count();
    if !(MIN_PASSWORD..=1024).contains(&length) {
        return Err(AppError::BadRequest(format!(
            "password must contain between {MIN_PASSWORD} and 1024 characters"
        )));
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| AppError::Config(format!("password hashing failed: {error}")))
}

/// Verifies a password against a stored Argon2 hash. Malformed stored
/// hashes verify as `false` rather than panicking.
#[must_use]
pub fn verify_password(password: &str, encoded: &str) -> bool {
    let Ok(hash) = PasswordHash::new(encoded) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &hash)
        .is_ok()
}

/// Random URL-safe token of `bytes` bytes of entropy.
#[must_use]
pub fn random_token(bytes: usize) -> String {
    let mut value = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut value);
    URL_SAFE_NO_PAD.encode(value)
}

/// Lowercase hexadecimal SHA-256 digest of a token, the form stored in the
/// database; raw tokens are never persisted.
#[must_use]
pub fn token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut hex = String::with_capacity(2 * digest.len());
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Constant-time string comparison for secrets.
#[must_use]
pub fn secure_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.as_bytes().ct_eq(right.as_bytes()).into()
}

/// Loads an active user by id.
///
/// # Errors
///
/// Returns a database error when the lookup fails.
pub async fn load_user(state: &AppState, user_id: i64) -> AppResult<Option<User>> {
    let user = sqlx::query_as::<_, User>(
        "SELECT id, username, display_name, is_admin, mark_read_on_open, unread_only,
                mark_read_on_scroll
         FROM users WHERE id = ? AND is_active = 1",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(user)
}

/// Resolves the session cookie to a live session, if any.
///
/// # Errors
///
/// Returns a database error when the lookup fails.
pub async fn session(state: &AppState, cookies: &Cookies) -> AppResult<Option<Session>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        user: User,
        csrf_token: String,
    }

    let Some(cookie) = cookies.get(SESSION_COOKIE) else {
        return Ok(None);
    };
    // One query per request: the session and its user together.
    let row = sqlx::query_as::<_, Row>(
        "SELECT u.id, u.username, u.display_name, u.is_admin, u.mark_read_on_open,
                u.unread_only, u.mark_read_on_scroll, s.csrf_token
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = ? AND s.expires_at > unixepoch() AND u.is_active = 1",
    )
    .bind(token_hash(cookie.value()))
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|row| Session {
        user: row.user,
        csrf_token: row.csrf_token,
    }))
}

/// Rejects a request whose CSRF token does not match the session.
///
/// # Errors
///
/// Returns [`AppError::Forbidden`] on mismatch.
pub fn check_csrf(session: &Session, supplied: &str) -> AppResult<()> {
    if secure_eq(&session.csrf_token, supplied) {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// Creates a session row and sets the session cookie.
///
/// # Errors
///
/// Returns a database error when the session cannot be stored.
pub async fn create_session(state: &AppState, cookies: &Cookies, user_id: i64) -> AppResult<()> {
    let token = random_token(32);
    let csrf = random_token(24);
    let expires_at = now() + state.config.session_days * 86_400;
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, csrf_token, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(token_hash(&token))
    .bind(user_id)
    .bind(csrf)
    .bind(expires_at)
    .execute(&state.db)
    .await?;
    let cookie = Cookie::build((SESSION_COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.cookie_secure)
        .max_age(tower_cookies::cookie::time::Duration::days(
            state.config.session_days,
        ))
        .build();
    cookies.add(cookie);
    Ok(())
}

/// Deletes the current session and clears its cookie.
///
/// # Errors
///
/// Returns a database error when the session cannot be deleted.
pub async fn destroy_session(state: &AppState, cookies: &Cookies) -> AppResult<()> {
    if let Some(cookie) = cookies.get(SESSION_COOKIE) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash(cookie.value()))
            .execute(&state.db)
            .await?;
    }
    cookies.remove(Cookie::build(SESSION_COOKIE).path("/").build());
    Ok(())
}

/// Records a security-relevant action in the audit log.
///
/// # Errors
///
/// Returns a database error when the row cannot be written.
pub async fn audit(
    state: &AppState,
    actor: Option<i64>,
    action: &str,
    target: Option<&str>,
    details: serde_json::Value,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO audit_log (actor_user_id, action, target, details_json) VALUES (?, ?, ?, ?)",
    )
    .bind(actor)
    .bind(action)
    .bind(target)
    .bind(details.to_string())
    .execute(&state.db)
    .await?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{hash_password, secure_eq, token_hash, verify_password};

    #[test]
    fn passwords_round_trip_and_reject_short_ones() {
        let hash = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &hash));
        assert!(!verify_password("wrong horse", &hash));
        assert!(!verify_password("x", "not a hash"));
        assert!(hash_password("short").is_err());
    }

    #[test]
    fn token_hash_is_hex_sha256() {
        assert_eq!(token_hash("abc").len(), 64);
        assert!(secure_eq("abc", "abc"));
        assert!(!secure_eq("abc", "abd"));
    }
}
