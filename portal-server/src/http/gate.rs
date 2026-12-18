//! Trusted networks (DESIGN §8, v0.30). With `PORTAL_TRUSTED_NETWORKS` set, an address outside
//! those networks gets the page itself and a team's registration form, nothing else: signing
//! in, the API and the machines' Sync API answer 403. Without it every address is trusted.
//!
//! The client address is the one rate limiting uses ([`Peer`]); behind a proxy that is the
//! right-most `X-Forwarded-For` entry, so the proxy has to pass the real client address on.

use std::fmt;
use std::net::IpAddr;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::{AppRef, Peer};

/// One network: an address and how many of its leading bits count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    addr: IpAddr,
    bits: u32,
}

fn number(ip: IpAddr) -> (u128, u32) {
    match ip {
        IpAddr::V4(a) => (u32::from(a) as u128, 32),
        IpAddr::V6(a) => (u128::from(a), 128),
    }
}

impl Net {
    /// `172.22.0.0/16`, `2001:db8::/32`, or a single address.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (addr, bits) = match s.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| format!("{s}: not an address"))?;
        let width = number(addr).1;
        let bits = match bits {
            None => width,
            Some(b) => b
                .parse::<u32>()
                .ok()
                .filter(|b| *b <= width)
                .ok_or_else(|| format!("{s}: the prefix length is 0 to {width}"))?,
        };
        Ok(Self { addr, bits })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let (net, width) = number(self.addr);
        // An IPv4 client on an IPv6 socket shows up as ::ffff:a.b.c.d.
        let (ip, ip_width) = number(ip.to_canonical());
        if width != ip_width {
            return false;
        }
        let shift = width - self.bits;
        shift == width || net >> shift == ip >> shift
    }
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.bits)
    }
}

/// The trusted networks. The server's own loopback is always among them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Networks(Vec<Net>);

impl Networks {
    /// Separated by commas or spaces. Nothing at all → `None`: every address is trusted.
    pub fn parse(s: &str) -> Result<Option<Self>, String> {
        let nets = s
            .split([',', ' ', '\n', '\t'])
            .filter(|p| !p.is_empty())
            .map(Net::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((!nets.is_empty()).then_some(Self(nets)))
    }

    /// An unknown address is not trusted.
    pub fn admit(&self, ip: Option<IpAddr>) -> bool {
        ip.is_some_and(|ip| ip.to_canonical().is_loopback() || self.0.iter().any(|n| n.contains(ip)))
    }
}

impl fmt::Display for Networks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all: Vec<String> = self.0.iter().map(Net::to_string).collect();
        f.write_str(&all.join(", "))
    }
}

/// What an untrusted address may ask for: the page and its two files, and one team's
/// registration form (read it, send it). Matched on the path as sent, before routing.
fn open_outside(method: &Method, path: &str) -> bool {
    let read = method == Method::GET || method == Method::HEAD;
    match path {
        "/" | "/assets/app.js" | "/assets/notice.js" | "/assets/app.css" | "/sw.js" => read,
        _ => {
            let team = path.strip_prefix("/api/v1/register/");
            team.is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                && (read || method == Method::POST)
        }
    }
}

/// The page tells this answer apart by `outside` and says where to sign in instead.
fn outside() -> Response {
    let body = json!({
        "error": "from this network only the registration form is open; sign in from the internal network",
        "outside": true,
    });
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

pub async fn gate(State(app): State<AppRef>, peer: Peer, req: Request, next: Next) -> Response {
    if app.settings.inside(peer.0) || open_outside(req.method(), req.uri().path()) {
        next.run(req).await
    } else {
        outside()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn networks() {
        let n = Networks::parse("10.0.0.0/8, 192.168.1.7 2001:db8::/32")
            .unwrap()
            .unwrap();
        assert!(n.admit(ip("10.200.3.4")));
        assert!(n.admit(ip("192.168.1.7")));
        assert!(!n.admit(ip("192.168.1.8")));
        assert!(n.admit(ip("2001:db8:1::5")));
        assert!(!n.admit(ip("2001:db9::5")));
        assert!(!n.admit(ip("198.51.100.7")));
        // IPv4 on an IPv6 socket, and the server itself.
        assert!(n.admit(ip("::ffff:10.1.2.3")));
        assert!(n.admit(ip("127.0.0.1")));
        assert!(n.admit(ip("::1")));
        assert!(!n.admit(None));
        assert_eq!(n.to_string(), "10.0.0.0/8, 192.168.1.7/32, 2001:db8::/32");

        let all = Networks::parse("0.0.0.0/0,::/0").unwrap().unwrap();
        assert!(all.admit(ip("198.51.100.7")) && all.admit(ip("2001:db9::5")));
        assert_eq!(Networks::parse(" , ").unwrap(), None);
        for bad in ["10.0.0.0/33", "lab", "10.0.0.0/", "::/129"] {
            assert!(Networks::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_is_open_outside() {
        let (get, post) = (Method::GET, Method::POST);
        assert!(open_outside(&get, "/"));
        assert!(open_outside(&get, "/assets/app.js"));
        assert!(open_outside(&get, "/api/v1/register/3"));
        assert!(open_outside(&post, "/api/v1/register/3"));
        assert!(!open_outside(&post, "/"));
        assert!(!open_outside(&Method::DELETE, "/api/v1/register/3"));
        for path in [
            "/api/v1/register/",
            "/api/v1/register/3/",
            "/api/v1/register/3/../../me",
            "/api/v1/register/%33",
            "/api/v1/auth/login",
            "/api/v1/me",
            "/sync/v1/snapshot",
            "/install",
            "/healthz",
        ] {
            assert!(!open_outside(&get, path) && !open_outside(&post, path), "{path}");
        }
    }
}
