//! Passkeys (WebAuthn): what the portal checks as the relying party (DESIGN §8). Only what a
//! passkey needs: an ES256, EdDSA or RS256 key, with the user verified (fingerprint, face,
//! screen lock or PIN). No attestation is asked for, so its statement is not looked at; the
//! key is trusted because whoever adds it is signed in and gave their password again.
//!
//! The signature itself is checked behind [`SignatureVerifier`], where the crypto is
//! (portal-server, with ring), as passwords are behind `PasswordVerifier`.

use sha2::{Digest, Sha256};

use crate::error::{invalid, DomainError, Result};

/// COSE algorithm numbers.
pub const ES256: i64 = -7;
pub const EDDSA: i64 = -8;
pub const RS256: i64 = -257;
/// What the portal accepts, in the order it prefers them.
pub const ALGORITHMS: [i64; 3] = [ES256, EDDSA, RS256];

/// Authenticator data flags.
const UP: u8 = 0x01;
const UV: u8 = 0x04;
const BE: u8 = 0x08;
const BS: u8 = 0x10;
const AT: u8 = 0x40;

/// A passkey's public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoseKey {
    /// P-256, the coordinates of the point, 32 octets each.
    Es256 {
        x: Vec<u8>,
        y: Vec<u8>,
    },
    Ed25519 {
        x: Vec<u8>,
    },
    /// Modulus and exponent, big-endian.
    Rs256 {
        n: Vec<u8>,
        e: Vec<u8>,
    },
}

/// Whether `signature` over `message` is the key's.
pub trait SignatureVerifier {
    fn verify(&self, key: &CoseKey, message: &[u8], signature: &[u8]) -> bool;
}

// ---- base64url (no padding), as WebAuthn and the API carry binary ----------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn b64url(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Padding and the standard alphabet are taken too: browsers differ.
pub fn unb64url(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut n, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        n = n << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    (bits < 6).then_some(out)
}

// ---- CBOR, the subset WebAuthn uses (RFC 8949, definite lengths) ------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Cbor {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    /// false, true, null, undefined, and floats, none of which WebAuthn needs.
    Other,
}

impl Cbor {
    fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn int(&self, key: i128) -> Option<&Cbor> {
        self.get(&Cbor::Int(key))
    }

    fn text(&self, key: &str) -> Option<&Cbor> {
        self.get(&Cbor::Text(key.to_string()))
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

fn bad<T>(what: &str) -> Result<T> {
    invalid(format!("passkey: {what}"))
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader { b, at: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() - self.at < n {
            return bad("the data ends too soon");
        }
        let s = &self.b[self.at..self.at + n];
        self.at += n;
        Ok(s)
    }

    fn arg(&mut self, info: u8) -> Result<u64> {
        Ok(match info {
            0..=23 => u64::from(info),
            24 => u64::from(self.take(1)?[0]),
            25 => u64::from(u16::from_be_bytes(self.take(2)?.try_into().unwrap_or_default())),
            26 => u64::from(u32::from_be_bytes(self.take(4)?.try_into().unwrap_or_default())),
            27 => u64::from_be_bytes(self.take(8)?.try_into().unwrap_or_default()),
            _ => return bad("indefinite or reserved CBOR lengths are not taken"),
        })
    }

    /// A count of items still to come, no more than there are bytes left.
    fn count(&mut self, info: u8) -> Result<usize> {
        let n = self.arg(info)?;
        if n > (self.b.len() - self.at) as u64 {
            return bad("the data ends too soon");
        }
        Ok(n as usize)
    }

    fn item(&mut self, depth: usize) -> Result<Cbor> {
        if depth > 16 {
            return bad("CBOR nested too deeply");
        }
        let head = self.take(1)?[0];
        let (major, info) = (head >> 5, head & 31);
        Ok(match major {
            0 => Cbor::Int(i128::from(self.arg(info)?)),
            1 => Cbor::Int(-1 - i128::from(self.arg(info)?)),
            2 => {
                let n = self.count(info)?;
                Cbor::Bytes(self.take(n)?.to_vec())
            }
            3 => {
                let n = self.count(info)?;
                match std::str::from_utf8(self.take(n)?) {
                    Ok(s) => Cbor::Text(s.to_string()),
                    Err(_) => return bad("CBOR text that is not UTF-8"),
                }
            }
            4 => {
                let n = self.count(info)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(self.item(depth + 1)?);
                }
                Cbor::Array(v)
            }
            5 => {
                let n = self.count(info)?;
                let mut m = Vec::with_capacity(n);
                for _ in 0..n {
                    let k = self.item(depth + 1)?;
                    let v = self.item(depth + 1)?;
                    m.push((k, v));
                }
                Cbor::Map(m)
            }
            // A tag says how to read what follows; nothing WebAuthn sends needs it.
            6 => {
                self.arg(info)?;
                self.item(depth + 1)?
            }
            _ => {
                if info >= 24 {
                    self.arg(info)?;
                }
                Cbor::Other
            }
        })
    }
}

// ---- keys, authenticator data, client data ----------------------------------------------------

impl CoseKey {
    /// A COSE_Key (RFC 9053) and the algorithm it is for; only the kinds in [`ALGORITHMS`].
    pub fn parse(bytes: &[u8]) -> Result<(CoseKey, i64)> {
        let mut r = Reader::new(bytes);
        let m = r.item(0)?;
        if r.at != bytes.len() {
            return bad("something follows the key");
        }
        let int = |k: i128| match m.int(k) {
            Some(Cbor::Int(v)) => Some(*v),
            _ => None,
        };
        let bytes_of = |k: i128| match m.int(k) {
            Some(Cbor::Bytes(b)) => Some(b.clone()),
            _ => None,
        };
        let (kty, alg) = (int(1), int(3));
        let key = match (kty, alg, int(-1)) {
            // EC2, ES256, P-256
            (Some(2), Some(a), Some(1)) if a == i128::from(ES256) => match (bytes_of(-2), bytes_of(-3)) {
                (Some(x), Some(y)) if x.len() == 32 && y.len() == 32 => (CoseKey::Es256 { x, y }, ES256),
                _ => return bad("a P-256 key needs its two coordinates"),
            },
            // OKP, EdDSA, Ed25519
            (Some(1), Some(a), Some(6)) if a == i128::from(EDDSA) => match bytes_of(-2) {
                Some(x) if x.len() == 32 => (CoseKey::Ed25519 { x }, EDDSA),
                _ => return bad("an Ed25519 key needs its 32 octets"),
            },
            // RSA, RS256, at least 2048 bits
            (Some(3), Some(a), _) if a == i128::from(RS256) => match (bytes_of(-1), bytes_of(-2)) {
                (Some(n), Some(e)) if n.len() >= 256 && n.len() <= 1024 && !e.is_empty() && e.len() <= 8 => {
                    (CoseKey::Rs256 { n, e }, RS256)
                }
                _ => return bad("an RSA key needs a modulus of 2048 bits or more and an exponent"),
            },
            _ => return bad("only ES256, EdDSA (Ed25519) and RS256 keys are taken"),
        };
        Ok(key)
    }
}

/// What an authenticator says about itself, signed with the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthData {
    pub rp_id_hash: [u8; 32],
    pub flags: u8,
    pub sign_count: u32,
    /// When a passkey is made: its id and its public key (the COSE_Key as sent).
    pub credential: Option<(Vec<u8>, Vec<u8>)>,
}

impl AuthData {
    pub fn parse(b: &[u8]) -> Result<AuthData> {
        if b.len() < 37 {
            return bad("the authenticator data is too short");
        }
        let mut rp_id_hash = [0u8; 32];
        rp_id_hash.copy_from_slice(&b[..32]);
        let flags = b[32];
        let sign_count = u32::from_be_bytes([b[33], b[34], b[35], b[36]]);
        let credential = if flags & AT != 0 {
            let mut r = Reader::new(b);
            r.at = 37;
            r.take(16)?; // the authenticator's model (AAGUID): not looked at
            let len = r.take(2)?;
            let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
            if len == 0 || len > 1023 {
                return bad("a credential id is 1 to 1023 octets");
            }
            let id = r.take(len)?.to_vec();
            let start = r.at;
            r.item(0)?;
            Some((id, b[start..r.at].to_vec()))
        } else {
            None
        };
        Ok(AuthData {
            rp_id_hash,
            flags,
            sign_count,
            credential,
        })
    }

    pub fn backup_eligible(&self) -> bool {
        self.flags & BE != 0
    }

    /// Synced to the maker's cloud (iCloud Keychain, Google Password Manager and the like).
    pub fn backed_up(&self) -> bool {
        self.flags & BS != 0
    }
}

/// What the browser says it was asked: the JSON it signs over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientData {
    pub kind: String,
    pub challenge: Vec<u8>,
    pub origin: String,
    pub cross_origin: bool,
}

impl ClientData {
    pub fn parse(json: &[u8]) -> Result<ClientData> {
        let v: serde_json::Value = match serde_json::from_slice(json) {
            Ok(v) => v,
            Err(_) => return bad("the client data is not JSON"),
        };
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        let (Some(kind), Some(challenge), Some(origin)) = (text("type"), text("challenge"), text("origin")) else {
            return bad("the client data lacks type, challenge or origin");
        };
        let Some(challenge) = unb64url(&challenge) else {
            return bad("the challenge is not base64url");
        };
        Ok(ClientData {
            kind,
            challenge,
            origin,
            cross_origin: v.get("crossOrigin").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }
}

// ---- the relying party ------------------------------------------------------------------------

/// Where passkeys are used: the relying party id, which passkeys are bound to, and the
/// addresses the portal is opened at, each under it. Pages anywhere else under the id may not
/// use them for the portal, so a sibling site under the same domain cannot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub rp_id: String,
    pub origins: Vec<String>,
}

impl Site {
    /// `origins` like `https://portal.example.edu` (`http://` only for localhost); the id, when
    /// not given, the longest domain all of them are under.
    pub fn new(origins: &[String], rp_id: Option<&str>) -> std::result::Result<Site, String> {
        let mut hosts = Vec::new();
        let mut list = Vec::new();
        for o in origins
            .iter()
            .map(|o| o.trim().trim_end_matches('/'))
            .filter(|o| !o.is_empty())
        {
            let (scheme, rest) = o.split_once("://").ok_or_else(|| format!("{o}: not an origin"))?;
            if rest.contains('/') || rest.is_empty() {
                return Err(format!("{o}: an origin has no path"));
            }
            let host = rest.rsplit_once(':').map_or(
                rest,
                |(h, p)| {
                    if p.bytes().all(|b| b.is_ascii_digit()) {
                        h
                    } else {
                        rest
                    }
                },
            );
            let local = host == "localhost";
            if !(scheme == "https" || scheme == "http" && local) {
                return Err(format!("{o}: passkeys need https (http only for localhost)"));
            }
            if host.is_empty() || host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
                return Err(format!("{o}: passkeys need a name, not an address"));
            }
            hosts.push(host.to_ascii_lowercase());
            list.push(format!("{scheme}://{}", rest.to_ascii_lowercase()));
        }
        if list.is_empty() {
            return Err("no origins".into());
        }
        let rp_id = match rp_id.map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) => r.trim_end_matches('.').to_ascii_lowercase(),
            None => {
                let labels: Vec<Vec<&str>> = hosts.iter().map(|h| h.rsplit('.').collect()).collect();
                let mut common = Vec::new();
                for (i, l) in labels[0].iter().enumerate() {
                    if labels.iter().all(|x| x.get(i) == Some(l)) {
                        common.push(*l);
                    } else {
                        break;
                    }
                }
                common.reverse();
                common.join(".")
            }
        };
        if rp_id.is_empty() || !(rp_id == "localhost" || rp_id.contains('.')) {
            return Err(format!(
                "{rp_id:?} cannot be the relying party id: give PORTAL_PASSKEY_RP_ID"
            ));
        }
        for h in &hosts {
            if !(h == &rp_id || h.ends_with(&format!(".{rp_id}"))) {
                return Err(format!("{h} is not under {rp_id}"));
            }
        }
        Ok(Site { rp_id, origins: list })
    }

    fn check_client(&self, c: &ClientData, kind: &str) -> Result<()> {
        if c.kind != kind {
            return bad(&format!("expected {kind}"));
        }
        if c.cross_origin || !self.origins.contains(&c.origin) {
            return bad(&format!("not for use at {}", c.origin));
        }
        Ok(())
    }

    /// For this relying party, with the user present and verified.
    fn check_auth(&self, a: &AuthData) -> Result<()> {
        if a.rp_id_hash[..] != Sha256::digest(self.rp_id.as_bytes())[..] {
            return bad("made for another site");
        }
        if a.flags & UP == 0 || a.flags & UV == 0 {
            return bad("the user was not verified (fingerprint, face, screen lock or PIN)");
        }
        Ok(())
    }
}

/// A passkey just made, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCredential {
    pub id: Vec<u8>,
    /// The COSE_Key as the authenticator sent it.
    pub public_key: Vec<u8>,
    pub alg: i64,
    pub sign_count: u32,
    pub backed_up: bool,
}

/// A passkey made for `client` (already parsed, its challenge already found): for this site,
/// by a verified user, with a key the portal takes.
pub fn registration(site: &Site, client: &ClientData, attestation_object: &[u8]) -> Result<NewCredential> {
    site.check_client(client, "webauthn.create")?;
    let mut r = Reader::new(attestation_object);
    let att = r.item(0)?;
    let Some(Cbor::Bytes(raw)) = att.text("authData") else {
        return bad("the attestation has no authenticator data");
    };
    if !matches!(att.text("fmt"), Some(Cbor::Text(_))) {
        return bad("the attestation has no format");
    }
    let auth = AuthData::parse(raw)?;
    site.check_auth(&auth)?;
    let Some((id, key)) = auth.credential.clone() else {
        return bad("no passkey in it");
    };
    let (_, alg) = CoseKey::parse(&key)?;
    Ok(NewCredential {
        id,
        public_key: key,
        alg,
        sign_count: auth.sign_count,
        backed_up: auth.backed_up(),
    })
}

/// A sign-in with a passkey whose public key is `stored`: for this site, by a verified user,
/// signed by that key. Anything wrong is the same answer, as for a password.
pub fn assertion(
    site: &Site,
    verifier: &dyn SignatureVerifier,
    client: &ClientData,
    client_data_json: &[u8],
    authenticator_data: &[u8],
    signature: &[u8],
    stored: &[u8],
) -> Result<AuthData> {
    let unauth = |_| DomainError::Unauthenticated;
    site.check_client(client, "webauthn.get").map_err(unauth)?;
    let auth = AuthData::parse(authenticator_data).map_err(unauth)?;
    site.check_auth(&auth).map_err(unauth)?;
    let (key, _) = CoseKey::parse(stored).map_err(unauth)?;
    let mut message = authenticator_data.to_vec();
    message.extend_from_slice(&Sha256::digest(client_data_json));
    if !verifier.verify(&key, &message, signature) {
        return Err(DomainError::Unauthenticated);
    }
    Ok(auth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_both_ways() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"\xff\xfe\x00"] {
            assert_eq!(unb64url(&b64url(data)).unwrap(), data);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert_eq!(unb64url("+/8=").unwrap(), b"\xfb\xff");
        assert!(unb64url("a").is_none());
        assert!(unb64url("ab!c").is_none());
    }

    #[test]
    fn cbor_subset() {
        // {"a": 1, -1: h'0102', "b": [true, null], 1: -24}
        let b = [
            0xa4, 0x61, b'a', 0x01, 0x20, 0x42, 1, 2, 0x61, b'b', 0x82, 0xf5, 0xf6, 0x01, 0x37,
        ];
        let m = Reader::new(&b).item(0).unwrap();
        assert_eq!(m.text("a"), Some(&Cbor::Int(1)));
        assert_eq!(m.int(-1), Some(&Cbor::Bytes(vec![1, 2])));
        assert_eq!(m.int(1), Some(&Cbor::Int(-24)));
        // indefinite lengths, lengths past the end, nesting without end
        assert!(Reader::new(&[0x5f, 0x41, 0, 0xff]).item(0).is_err());
        assert!(Reader::new(&[0x5a, 0xff, 0xff, 0xff, 0xff]).item(0).is_err());
        assert!(Reader::new(&[0x81; 40]).item(0).is_err());
        assert!(Reader::new(&[]).item(0).is_err());
    }

    fn es256_key(x: u8) -> Vec<u8> {
        // {1: 2, 3: -7, -1: 1, -2: x, -3: y}
        let mut k = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 32];
        k.extend([x; 32]);
        k.extend([0x22, 0x58, 32]);
        k.extend([7u8; 32]);
        k
    }

    #[test]
    fn keys_the_portal_takes() {
        let (k, alg) = CoseKey::parse(&es256_key(5)).unwrap();
        assert_eq!(
            (k, alg),
            (
                CoseKey::Es256 {
                    x: vec![5; 32],
                    y: vec![7; 32]
                },
                ES256
            )
        );
        // {1: 1, 3: -8, -1: 6, -2: x}
        let mut ed = vec![0xa4, 0x01, 0x01, 0x03, 0x27, 0x20, 0x06, 0x21, 0x58, 32];
        ed.extend([9u8; 32]);
        assert_eq!(CoseKey::parse(&ed).unwrap().1, EDDSA);
        // P-384 (crv 2), a short coordinate, a key followed by more
        let mut p384 = es256_key(5);
        p384[6] = 0x02;
        assert!(CoseKey::parse(&p384).is_err());
        assert!(CoseKey::parse(&es256_key(5)[..40]).is_err());
        let mut more = es256_key(5);
        more.push(0);
        assert!(CoseKey::parse(&more).is_err());
    }

    #[test]
    fn authenticator_data_with_a_credential() {
        let mut b = Sha256::digest(b"portal.example.edu").to_vec();
        b.push(UP | UV | AT | BE | BS);
        b.extend(7u32.to_be_bytes());
        b.extend([0u8; 16]);
        b.extend(3u16.to_be_bytes());
        b.extend([1, 2, 3]);
        b.extend(es256_key(1));
        b.extend([0xa0]); // extensions, not looked at
        let a = AuthData::parse(&b).unwrap();
        assert_eq!(a.sign_count, 7);
        assert!(a.backed_up() && a.backup_eligible());
        assert_eq!(a.credential, Some((vec![1, 2, 3], es256_key(1))));
        assert!(AuthData::parse(&b[..36]).is_err());
        assert!(AuthData::parse(&b[..60]).is_err());
    }

    #[test]
    fn the_site_and_its_origins() {
        let o = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let s = Site::new(
            &o(&["https://sso.lab.example.edu/", "https://sso-in.lab.example.edu"]),
            None,
        )
        .unwrap();
        assert_eq!(s.rp_id, "lab.example.edu");
        assert_eq!(
            s.origins,
            ["https://sso.lab.example.edu", "https://sso-in.lab.example.edu"]
        );
        assert_eq!(
            Site::new(&o(&["https://portal.example.edu"]), None).unwrap().rp_id,
            "portal.example.edu"
        );
        assert_eq!(
            Site::new(&o(&["http://localhost:8080"]), None).unwrap().rp_id,
            "localhost"
        );
        assert!(Site::new(&o(&["http://portal.example.edu"]), None).is_err());
        assert!(Site::new(&o(&["https://10.0.0.10"]), None).is_err());
        assert!(Site::new(&o(&["https://a.example.edu", "https://b.example.org"]), None).is_err());
        assert!(Site::new(&o(&["https://portal.example.edu"]), Some("other.edu")).is_err());
        assert!(Site::new(&o(&["https://portal.example.edu/x"]), None).is_err());
        assert!(Site::new(&[], None).is_err());

        let c = |kind: &str, origin: &str| ClientData {
            kind: kind.into(),
            challenge: vec![1],
            origin: origin.into(),
            cross_origin: false,
        };
        assert!(s
            .check_client(&c("webauthn.get", "https://sso-in.lab.example.edu"), "webauthn.get")
            .is_ok());
        // a sibling under the same domain may not sign in to the portal
        assert!(s
            .check_client(&c("webauthn.get", "https://evil.lab.example.edu"), "webauthn.get")
            .is_err());
        assert!(s
            .check_client(&c("webauthn.create", "https://sso.lab.example.edu"), "webauthn.get")
            .is_err());
        let cd =
            br#"{"type":"webauthn.get","challenge":"AQID","origin":"https://sso.lab.example.edu","crossOrigin":false}"#;
        assert_eq!(ClientData::parse(cd).unwrap().challenge, [1, 2, 3]);
        assert!(ClientData::parse(br#"{"type":"webauthn.get"}"#).is_err());
    }
}
