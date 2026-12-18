//! The web interface (work items UI-01 … UI-06): one page and its script, compiled into the
//! binary. The page talks to the Management API like any other client, so every check stays
//! in the services; nothing here decides who may do what.
//!
//! The session cookie is `SameSite=Strict` and every write takes a JSON body, which a form
//! on another site cannot send, so there is no separate CSRF token.

use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use super::AppRef;

const INDEX: &str = include_str!("../../web/index.html");
const SCRIPT: &str = include_str!("../../web/app.js");
const STYLE: &str = include_str!("../../web/app.css");
/// What a notification says, for the page and the service worker (DESIGN §2.10).
const NOTICE: &str = include_str!("../../web/notice.js");
/// Shows browser notifications; at the root, so that it may serve the whole site.
const WORKER: &str = include_str!("../../web/sw.js");

/// Scripts and styles from this server only, no inline code, no framing.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
                   connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// `PORTAL_WEB_DIR` (development only): read the files from that directory on every
/// request instead of the copies compiled in, so editing them needs no rebuild.
fn body(compiled: &'static str, file: &str) -> String {
    match std::env::var_os("PORTAL_WEB_DIR") {
        Some(dir) => {
            std::fs::read_to_string(std::path::Path::new(&dir).join(file)).unwrap_or_else(|_| compiled.to_string())
        }
        None => compiled.to_string(),
    }
}

fn asset(body: String, content_type: &'static str, cache: &'static str) -> Response {
    let mut r = body.into_response();
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    r
}

pub fn routes() -> Router<AppRef> {
    // The page is small and changes with every release, so nothing is cached for long.
    Router::new()
        .route(
            "/",
            get(|| async { asset(body(INDEX, "index.html"), "text/html; charset=utf-8", "no-cache") }),
        )
        .route(
            "/assets/app.js",
            get(|| async { asset(body(SCRIPT, "app.js"), "text/javascript; charset=utf-8", "no-cache") }),
        )
        .route(
            "/assets/notice.js",
            get(|| async { asset(body(NOTICE, "notice.js"), "text/javascript; charset=utf-8", "no-cache") }),
        )
        .route(
            "/sw.js",
            get(|| async { asset(body(WORKER, "sw.js"), "text/javascript; charset=utf-8", "no-cache") }),
        )
        .route(
            "/assets/app.css",
            get(|| async { asset(body(STYLE, "app.css"), "text/css; charset=utf-8", "no-cache") }),
        )
}
