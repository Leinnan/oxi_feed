//! One-shot confirmation messages carried across a POST → redirect → GET.
//!
//! The message travels in a short-lived cookie and is removed when the next
//! page renders it. It is display text only and Tera escapes it.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use tera::Context;
use tower_cookies::{Cookie, Cookies, cookie::SameSite, cookie::time::Duration};

const COOKIE: &str = "oxi_feed_flash";
/// Longest message accepted back from the cookie.
const MAX_MESSAGE: usize = 300;

/// A message shown once on the next rendered page.
#[derive(Debug, Serialize, Deserialize)]
pub struct Flash {
    /// Style: `success`, `info`, `warning` or `danger`.
    pub kind: String,
    /// Display text.
    pub message: String,
}

impl Flash {
    /// A success message.
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            kind: "success".into(),
            message: message.into(),
        }
    }

    /// A neutral notice.
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            kind: "info".into(),
            message: message.into(),
        }
    }

    /// An error message.
    pub fn danger(message: impl Into<String>) -> Self {
        Self {
            kind: "danger".into(),
            message: message.into(),
        }
    }
}

/// Stores `flash` for the next page this browser renders.
pub fn set(cookies: &Cookies, secure: bool, flash: &Flash) {
    let Ok(json) = serde_json::to_vec(flash) else {
        return;
    };
    let cookie = Cookie::build((COOKIE, URL_SAFE_NO_PAD.encode(json)))
        .path("/")
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Lax)
        .max_age(Duration::seconds(60))
        .build();
    cookies.add(cookie);
}

/// Removes the pending flash and inserts it into `context` as
/// `flash_message` and `flash_type`.
pub fn take_into(cookies: &Cookies, context: &mut Context) {
    let Some(cookie) = cookies.get(COOKIE) else {
        return;
    };
    let raw = cookie.value().to_owned();
    cookies.remove(Cookie::build(COOKIE).path("/").build());
    let Some(flash) = URL_SAFE_NO_PAD
        .decode(raw)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Flash>(&bytes).ok())
    else {
        return;
    };
    let kind = match flash.kind.as_str() {
        "success" | "info" | "warning" | "danger" => flash.kind.as_str(),
        _ => "info",
    };
    context.insert("flash_type", kind);
    context.insert(
        "flash_message",
        &flash.message.chars().take(MAX_MESSAGE).collect::<String>(),
    );
}
