//! Browser notifications by Web Push (DESIGN §2.10, v0.33). Every notification the portal keeps
//! for an account is also sent, once, to each browser the person allowed: encrypted for that
//! browser (RFC 8291, `aes128gcm`) and signed with the server's key (VAPID, RFC 8292), through
//! the push service of the browser's maker, which cannot read it. So it arrives wherever the
//! browser is, inside the network or out; a click opens the portal at its public address
//! (`PORTAL_PUBLIC_URL`), or where the page was when it was allowed.

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use ring::{aead, agreement, hkdf};
use serde_json::json;

use portal_core::entity::{AccountId, Notification, PushSubscription};

use crate::http::AppRef;

/// How long a push service keeps a message for a browser that is not online.
const TTL: u64 = 24 * 3600;
/// Notifications older than this when the round comes are not sent any more.
const STALE: i64 = 3600;
/// A browser whose push service failed this many times in a row is dropped.
const GIVE_UP: u32 = 20;
const RECORD_SIZE: u32 = 4096;

pub fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// base64url, with or without padding (also accepts standard base64's `+` and `/`).
pub fn unb64url(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'-' | b'+' => Some(62),
        b'_' | b'/' => Some(63),
        _ => None,
    };
    let s = s.trim_end_matches('=').as_bytes();
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.chunks(4) {
        let mut n = 0u32;
        for (i, b) in c.iter().enumerate() {
            n |= u32::from(val(*b)?) << (18 - 6 * i);
        }
        for i in 0..c.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

/// The server's key pair: it signs each request to a push service, and browsers allow only
/// messages signed with the public key they were given.
pub struct Vapid {
    pair: EcdsaKeyPair,
    rng: SystemRandom,
}

impl Vapid {
    /// A new key, as PKCS#8.
    pub fn generate() -> Result<Vec<u8>> {
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map_err(|_| anyhow!("make a VAPID key"))?;
        Ok(doc.as_ref().to_vec())
    }

    pub fn load(pkcs8: &[u8]) -> Result<Self> {
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8, &rng)
            .map_err(|e| anyhow!("read the VAPID key: {e}"))?;
        Ok(Self { pair, rng })
    }

    /// What browsers are given (`applicationServerKey`): the uncompressed point, base64url.
    pub fn public_key(&self) -> String {
        b64url(self.pair.public_key().as_ref())
    }

    /// `Authorization: vapid t=…, k=…` for a request to `endpoint`; `subject` says who sends
    /// (an https URL of the portal).
    pub fn authorization(&self, endpoint: &str, subject: &str, now: i64) -> Result<String> {
        let rest = endpoint.split_once("://").map(|(_, r)| r).unwrap_or_default();
        let host = rest.split('/').next().unwrap_or_default();
        let scheme = endpoint.split("://").next().unwrap_or("https");
        let header = b64url(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = b64url(
            json!({ "aud": format!("{scheme}://{host}"), "exp": now + 12 * 3600, "sub": subject })
                .to_string()
                .as_bytes(),
        );
        let signed = format!("{header}.{claims}");
        let sig = self
            .pair
            .sign(&self.rng, signed.as_bytes())
            .map_err(|_| anyhow!("sign for the push service"))?;
        Ok(format!(
            "vapid t={signed}.{}, k={}",
            b64url(sig.as_ref()),
            self.public_key()
        ))
    }
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut out = vec![0; len];
    let infos = [info];
    // The lengths here are far below HKDF-SHA256's limit of 8160 octets.
    prk.expand(&infos, Len(len))
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF output length");
    out
}

/// The content encryption key and nonce (RFC 8291 §3.3, 3.4, RFC 8188 §2.2, 2.3).
fn derive(ecdh: &[u8], auth: &[u8], ua_public: &[u8], as_public: &[u8], salt: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf(auth, ecdh, &key_info, 32);
    (
        hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16),
        hkdf(salt, &ikm, b"Content-Encoding: nonce\0", 12),
    )
}

/// One record: the payload, the delimiter of the last record (0x02), encrypted with its tag.
fn seal(cek: &[u8], nonce: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, cek).map_err(|_| anyhow!("AES key"))?);
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| anyhow!("AES nonce"))?;
    let mut data = payload.to_vec();
    data.push(2);
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut data)
        .map_err(|_| anyhow!("encrypt the message"))?;
    Ok(data)
}

/// The `aes128gcm` header: salt, record size, the key id (the server's ephemeral public key).
fn header(salt: &[u8], as_public: &[u8]) -> Vec<u8> {
    let mut out = salt.to_vec();
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(as_public);
    out
}

/// The body of a push message for the browser with these keys.
pub fn encrypt(ua_public: &[u8], auth: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(
        payload.len() + 1 + 16 + 86 <= RECORD_SIZE as usize,
        "the message is too long"
    );
    let rng = SystemRandom::new();
    let mine =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| anyhow!("ECDH key"))?;
    let as_public = mine.compute_public_key().map_err(|_| anyhow!("ECDH public key"))?;
    let as_public = as_public.as_ref().to_vec();
    let ecdh = agreement::agree_ephemeral(
        mine,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public),
        |secret| secret.to_vec(),
    )
    .map_err(|_| anyhow!("the browser's key is not a P-256 point"))?;
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| anyhow!("random salt"))?;
    let (cek, nonce) = derive(&ecdh, auth, ua_public, &as_public, &salt);
    let mut body = header(&salt, &as_public);
    body.extend(seal(&cek, &nonce, payload)?);
    Ok(body)
}

/// What became of one message.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// The push service does not know the browser any more (404, 410).
    Gone,
    Failed(String),
}

/// Sends to push services: HTTPS with the usual public roots, nothing else.
pub struct Sender {
    agent: ureq::Agent,
}

impl Sender {
    pub fn new() -> Self {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        Self { agent }
    }

    pub fn send(&self, endpoint: &str, authorization: &str, body: &[u8]) -> Outcome {
        let res = self
            .agent
            .post(endpoint)
            .header("TTL", TTL.to_string())
            .header("Urgency", "normal")
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("Authorization", authorization)
            .send(body);
        match res {
            Ok(r) => match r.status().as_u16() {
                200..=299 => Outcome::Sent,
                404 | 410 => Outcome::Gone,
                other => Outcome::Failed(format!("HTTP {other}")),
            },
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }
}

/// What the browser is handed: the notification as the page has it, and where a click goes.
fn payload(n: &Notification, s: &PushSubscription, public: Option<&str>) -> Vec<u8> {
    let base = public.unwrap_or(&s.origin);
    let url = if base.is_empty() {
        format!("/#{}", n.link)
    } else {
        format!("{base}/#{}", n.link)
    };
    let mut p = json!({ "id": n.id, "kind": n.kind, "data": n.data, "link": n.link, "lang": s.lang, "url": url });
    // A push message holds about 3.9 kB; a longer one goes without its details.
    if p.to_string().len() > 3000 {
        p["data"] = json!({});
    }
    p.to_string().into_bytes()
}

/// The server's VAPID key, made on its first start.
pub fn key(app: &AppRef) -> Result<Vapid> {
    let pkcs8 = app
        .db
        .write(|store| {
            use portal_core::ports::Store;
            match store.push_key()? {
                Some(k) => Ok(k),
                None => {
                    let k = Vapid::generate().map_err(|e| portal_core::DomainError::Internal(e.to_string()))?;
                    store.push_key_set(&k)?;
                    Ok(k)
                }
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    Vapid::load(&pkcs8)
}

/// Every few seconds: the notifications not sent yet, to every browser of their account.
pub async fn run(app: AppRef) {
    let vapid = match key(&app).context("Web Push") {
        Ok(v) => std::sync::Arc::new(v),
        Err(e) => {
            eprintln!("portal-server: {e:#}; browser notifications are off");
            return;
        }
    };
    let sender = std::sync::Arc::new(Sender::new());
    let public = app.settings.public_url.clone();
    let subject = public.clone().unwrap_or_else(|| "https://localhost".into());
    let mut every = tokio::time::interval(Duration::from_secs(3));
    loop {
        every.tick().await;
        let pending = app.write(|cx| cx.store.push_pending(cx.now, STALE, 50)).await;
        let pending: Vec<(AccountId, Notification)> = match pending {
            Ok(p) => p,
            Err(e) => {
                eprintln!("portal-server: browser notifications: {}", e.0);
                continue;
            }
        };
        for (account, n) in pending {
            let subs = app
                .read(move |cx| cx.store.push_subscriptions(account))
                .await
                .unwrap_or_default();
            for s in subs {
                let (vapid, sender, public, subject) = (vapid.clone(), sender.clone(), public.clone(), subject.clone());
                let n2 = n.clone();
                let endpoint = s.endpoint.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let body = encrypt(&s.p256dh, &s.auth, &payload(&n2, &s, public.as_deref()));
                    let auth = vapid.authorization(&s.endpoint, &subject, now);
                    match (body, auth) {
                        (Ok(b), Ok(a)) => sender.send(&s.endpoint, &a, &b),
                        (Err(e), _) | (_, Err(e)) => Outcome::Failed(format!("{e:#}")),
                    }
                })
                .await
                .unwrap_or_else(|e| Outcome::Failed(e.to_string()));
                if let Outcome::Failed(why) = &outcome {
                    eprintln!(
                        "portal-server: browser notification {} to {}: {why}",
                        n.id,
                        short(&endpoint)
                    );
                }
                let (ok, gone) = (outcome == Outcome::Sent, outcome == Outcome::Gone);
                let _ = app
                    .write(move |cx| cx.store.push_result(&endpoint, ok, gone, GIVE_UP))
                    .await;
            }
            let id = n.id;
            let _ = app.write(move |cx| cx.store.push_sent(id, cx.now)).await;
        }
    }
}

/// An endpoint for the log, without the part that addresses the browser.
fn short(endpoint: &str) -> String {
    endpoint.split('/').take(3).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        unb64url(&s.split_whitespace().collect::<String>()).unwrap()
    }

    /// RFC 8291, Appendix A.
    #[test]
    fn the_rfc_example() {
        let ua_public = b("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV- JvLexhqUzORcx aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4");
        let as_public = b("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8");
        let auth = b("BTBZMqHH6r4Tts7J_aSIgg");
        let salt = b("DGv6ra1nlYgDCS1FRnbzlw");
        let ecdh = b("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs");
        let (cek, nonce) = derive(&ecdh, &auth, &ua_public, &as_public, &salt);
        assert_eq!(b64url(&cek), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(b64url(&nonce), "4h_95klXJ5E_qnoN");
        assert_eq!(
            b64url(&header(&salt, &as_public)),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
        );
        let plaintext = b("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24");
        assert_eq!(plaintext, b"When I grow up, I want to be a watermelon");
        assert_eq!(
            b64url(&seal(&cek, &nonce, &plaintext).unwrap()),
            "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ"
        );
    }

    /// A browser with its own key reads what is encrypted for it.
    #[test]
    fn a_browser_reads_it() {
        let rng = SystemRandom::new();
        let ua = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_public = ua.compute_public_key().unwrap().as_ref().to_vec();
        let auth = [7u8; 16];
        let body = encrypt(&ua_public, &auth, b"hello").unwrap();
        let (salt, rest) = body.split_at(16);
        assert_eq!(&rest[..4], &4096u32.to_be_bytes());
        let as_public = &rest[5..5 + rest[4] as usize];
        let ciphertext = &rest[5 + rest[4] as usize..];
        let ecdh = agreement::agree_ephemeral(
            ua,
            &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public),
            |s| s.to_vec(),
        )
        .unwrap();
        let (cek, nonce) = derive(&ecdh, &auth, &ua_public, as_public, salt);
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let mut data = ciphertext.to_vec();
        let plain = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                aead::Aad::empty(),
                &mut data,
            )
            .unwrap();
        assert_eq!(plain, b"hello\x02");
    }

    #[test]
    fn vapid_signs_for_the_push_service() {
        let v = Vapid::load(&Vapid::generate().unwrap()).unwrap();
        let h = v
            .authorization(
                "https://fcm.googleapis.com/fcm/send/abc",
                "https://portal.example.edu",
                1000,
            )
            .unwrap();
        let (t, k) = h.strip_prefix("vapid t=").unwrap().split_once(", k=").unwrap();
        assert_eq!(k, v.public_key());
        assert_eq!(unb64url(k).unwrap().len(), 65);
        let parts: Vec<&str> = t.split('.').collect();
        let claims: serde_json::Value = serde_json::from_slice(&unb64url(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 1000 + 12 * 3600);
        let pk =
            ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, unb64url(k).unwrap());
        pk.verify(
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &unb64url(parts[2]).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn base64url_both_ways() {
        for len in 0..40 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(unb64url(&b64url(&bytes)).unwrap(), bytes);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert_eq!(unb64url("-_8=").unwrap(), b"\xfb\xff");
    }
}
