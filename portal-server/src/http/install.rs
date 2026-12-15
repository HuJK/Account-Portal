//! Installing a compute node (DESIGN §6.1, §10.7): the install script, the systemd units,
//! and the files the script downloads. Everything here is public: none of it is secret, and
//! a node being installed has no session. The machine token is the secret; the script asks
//! for it on the node's own terminal.
//!
//! The script and the units are compiled in. The agent binary, the kernel module's source
//! and the CA certificate are files in `PORTAL_DOWNLOADS` (default
//! `/usr/local/share/account-portal`), so the server can be upgraded without rebuilding the
//! agent; a missing one is simply not offered.

use std::path::PathBuf;

use axum::extract::Path;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::AppRef;

const SCRIPT: &str = include_str!("../../../deploy/install-node.sh");
const SERVICE: &str = include_str!("../../../deploy/account-agent.service");
const TIMER: &str = include_str!("../../../deploy/account-agent.timer");
const FOLLOW_SERVICE: &str = include_str!("../../../deploy/account-agent-follow.service");
const JOBS_SERVICE: &str = include_str!("../../../deploy/account-agent-jobs.service");
/// code-server-hub's GPU policy for a node whose GPUs the portal hands out (DESIGN §11.3).
const HUB_CONF_GPU: &str = include_str!("../../../deploy/code-server-hub-conf_gpu.py");

/// What may be downloaded, and as what.
const FILES: [(&str, &str); 3] = [
    ("portal-agent", "application/octet-stream"),
    ("portal_nfs.tar.gz", "application/gzip"),
    ("ca.pem", "application/x-pem-file"),
];

fn dir() -> PathBuf {
    std::env::var_os("PORTAL_DOWNLOADS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/share/account-portal"))
}

fn text(body: &'static str, content_type: &'static str) -> Response {
    let mut r = body.into_response();
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

async fn file(Path(name): Path<String>) -> Response {
    let Some((name, content_type)) = FILES.iter().find(|(n, _)| *n == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = dir().join(name);
    let read = tokio::task::spawn_blocking(move || std::fs::read(path)).await;
    match read.unwrap_or_else(|e| Err(std::io::Error::other(e))) {
        Ok(bytes) => {
            let mut r = bytes.into_response();
            let h = r.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
                h.insert(CONTENT_DISPOSITION, v);
            }
            r
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// (name, sha256, size) of every download that is there.
async fn present() -> Vec<(&'static str, String, u64)> {
    tokio::task::spawn_blocking(|| {
        let mut out = Vec::new();
        for (name, _) in FILES {
            if let Ok(bytes) = std::fs::read(dir().join(name)) {
                let sum = Sha256::digest(&bytes);
                let hex: String = sum.iter().map(|b| format!("{b:02x}")).collect();
                out.push((name, hex, bytes.len() as u64));
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

/// `sha256sum -c` format; the script checks every download against it.
async fn sums() -> Response {
    let body: String = present()
        .await
        .into_iter()
        .map(|(name, sum, _)| format!("{sum}  {name}\n"))
        .collect();
    let mut r = body.into_response();
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

/// For the web page: which files are there and their checksums. The CA's checksum is what
/// the install command checks before trusting the CA it downloaded.
pub async fn info() -> Json<Value> {
    let mut files = Map::new();
    for (name, sum, size) in present().await {
        files.insert(name.into(), json!({ "sha256": sum, "size": size }));
    }
    Json(json!({ "files": files }))
}

pub fn routes() -> Router<AppRef> {
    Router::new()
        .route(
            "/install/node.sh",
            get(|| async { text(SCRIPT, "text/x-shellscript; charset=utf-8") }),
        )
        .route(
            "/install/account-agent.service",
            get(|| async { text(SERVICE, "text/plain; charset=utf-8") }),
        )
        .route(
            "/install/account-agent.timer",
            get(|| async { text(TIMER, "text/plain; charset=utf-8") }),
        )
        .route(
            "/install/account-agent-follow.service",
            get(|| async { text(FOLLOW_SERVICE, "text/plain; charset=utf-8") }),
        )
        .route(
            "/install/account-agent-jobs.service",
            get(|| async { text(JOBS_SERVICE, "text/plain; charset=utf-8") }),
        )
        .route(
            "/install/code-server-hub/conf_gpu.py",
            get(|| async { text(HUB_CONF_GPU, "text/x-python; charset=utf-8") }),
        )
        .route("/install/SHA256SUMS", get(sums))
        .route("/install/files/{name}", get(file))
}
