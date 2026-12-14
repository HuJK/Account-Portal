//! The two pulls from the portal (DESIGN §4.2, §6.2 step 1).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use ureq::tls::{parse_pem, PemItem, RootCerts, TlsConfig};

use crate::config::Config;

/// Responses larger than this are not a snapshot.
const MAX_BODY: u64 = 64 << 20;

pub struct Client {
    agent: ureq::Agent,
    base: String,
    token: String,
}

pub enum Pulled<T> {
    /// What the portal has is what we already applied.
    NotModified,
    Fresh {
        value: T,
        raw: String,
        /// The ETag: a hash of the content, sent back as `If-None-Match` next time.
        tag: Option<String>,
    },
}

pub enum Posted<T> {
    Ok(T),
    /// 204: done, or nothing to hand out.
    Empty,
    /// 409: the portal sees things differently, e.g. the job is no longer this machine's.
    Conflict(String),
}

impl Client {
    pub fn new(config: &Config) -> Result<Self> {
        let base = config.server.trim_end_matches('/').to_string();
        if !base.starts_with("https://") && !base.starts_with("http://") {
            bail!("server must start with https:// (or http://): {base}");
        }
        let token = std::fs::read_to_string(&config.token_file)
            .with_context(|| format!("read {}", config.token_file))?
            .trim()
            .to_string();
        if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            bail!("{} does not contain a token", config.token_file);
        }
        // ureq is built without a crypto provider of its own; ring is the process default.
        // rustls marks ring as deprecated because it has no post-quantum key exchange; it
        // is kept because it builds for musl with any C compiler, which is what makes the
        // agent one static binary for every node. A second call finds it installed already.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut tls = TlsConfig::builder();
        if let Some(ca) = &config.ca_file {
            let pem = std::fs::read(ca).with_context(|| format!("read {ca}"))?;
            let mut certs = Vec::new();
            for item in parse_pem(&pem) {
                if let PemItem::Certificate(c) = item.with_context(|| format!("parse {ca}"))? {
                    certs.push(c);
                }
            }
            if certs.is_empty() {
                bail!("{ca} contains no certificate");
            }
            tls = tls.root_certs(RootCerts::Specific(Arc::new(certs)));
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            // Statuses are handled here, and a redirect must not carry the token elsewhere.
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(tls.build())
            .build()
            .into();
        Ok(Self { agent, base, token })
    }

    /// `GET {server}{path}`; `known` is the tag of what was applied last.
    pub fn get<T: DeserializeOwned>(&self, path: &str, known: Option<&str>) -> Result<Pulled<T>> {
        let url = format!("{}{path}", self.base);
        let mut req = self
            .agent
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(tag) = known {
            req = req.header("If-None-Match", format!("\"{tag}\""));
        }
        let mut res = req.call().with_context(|| format!("GET {url}"))?;
        let status = res.status().as_u16();
        if status == 304 {
            return Ok(Pulled::NotModified);
        }
        let tag = res
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().trim_start_matches("W/").trim_matches('"').to_string());
        let raw = res
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .with_context(|| format!("read the response of GET {url}"))?;
        match status {
            200 => {
                let value = serde_json::from_str(&raw).with_context(|| format!("parse the response of GET {url}"))?;
                Ok(Pulled::Fresh { value, raw, tag })
            }
            401 => bail!("GET {url}: the portal does not accept this machine's token (revoked or mistyped)"),
            _ => {
                let reason = serde_json::from_str::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_string))
                    .unwrap_or_default();
                bail!("GET {url}: HTTP {status} {reason}")
            }
        }
    }

    /// `POST {server}{path}` with a JSON body.
    pub fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<Posted<T>> {
        let url = format!("{}{path}", self.base);
        let body = serde_json::to_string(body)?;
        let mut res = self
            .agent
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(&body)
            .with_context(|| format!("POST {url}"))?;
        let status = res.status().as_u16();
        let raw = res
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .with_context(|| format!("read the response of POST {url}"))?;
        let reason = || {
            serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or_default()
        };
        match status {
            200 | 201 => Ok(Posted::Ok(
                serde_json::from_str(&raw).with_context(|| format!("parse the response of POST {url}"))?,
            )),
            204 => Ok(Posted::Empty),
            409 => Ok(Posted::Conflict(reason())),
            401 => bail!("POST {url}: the portal does not accept this machine's token (revoked or mistyped)"),
            _ => bail!("POST {url}: HTTP {status} {}", reason()),
        }
    }
}
