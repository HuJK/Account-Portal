//! Value objects: validated on construction, so an illegal value cannot exist (DESIGN §9.2).

use crate::error::{DomainError, Result};

/// Names that would collide with local system groups on compute nodes (DESIGN §2.8).
pub const RESERVED_NAMES: &[&str] = &["docker", "sudo", "wheel"];

/// What an identity is called on the nodes: `id-<key>` (DESIGN §2.11). Usernames and group
/// names may not start with it.
pub const IDENTITY_PREFIX: &str = "id-";

/// The key of an identity: `^[a-z][a-z0-9_-]{0,28}$`, so `id-<key>` is a POSIX group name.
pub fn check_identity_key(s: &str) -> Result<()> {
    let mut chars = s.chars();
    let first_ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !first_ok || !rest_ok || s.len() > 29 {
        return Err(DomainError::Invalid(format!(
            "identity key {s:?} must match ^[a-z][a-z0-9_-]{{0,28}}$"
        )));
    }
    Ok(())
}

/// `^[a-z_][a-z0-9_-]{0,31}$`. The only home of this rule (DESIGN §2.6).
fn check_posix_name(s: &str, what: &str) -> Result<()> {
    let mut chars = s.chars();
    let first_ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !first_ok || !rest_ok || s.len() > 32 {
        return Err(DomainError::Invalid(format!(
            "{what} {s:?} must match ^[a-z_][a-z0-9_-]{{0,31}}$"
        )));
    }
    if RESERVED_NAMES.contains(&s) {
        return Err(DomainError::Invalid(format!("{what} {s:?} is reserved")));
    }
    if s.starts_with(IDENTITY_PREFIX) {
        return Err(DomainError::Invalid(format!(
            "{what} {s:?}: names starting with {IDENTITY_PREFIX} are kept for identities"
        )));
    }
    Ok(())
}

macro_rules! posix_name {
    ($name:ident, $what:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Result<Self> {
                let s = s.into();
                check_posix_name(&s, $what)?;
                Ok(Self(s))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    };
}
posix_name!(Username, "username");
posix_name!(GroupName, "group name");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uid(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Gid(pub u32);

/// Lowest id a team range may contain; protects system accounts (DESIGN §2.3).
pub const MIN_MANAGED_ID: u32 = 1000;

/// Inclusive id range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdRange {
    lo: u32,
    hi: u32,
}

impl IdRange {
    pub fn new(lo: u32, hi: u32) -> Result<Self> {
        if lo < MIN_MANAGED_ID {
            return Err(DomainError::Invalid(format!(
                "range lower bound {lo} is below {MIN_MANAGED_ID}"
            )));
        }
        if lo > hi {
            return Err(DomainError::Invalid(format!("range {lo}..={hi} is empty")));
        }
        Ok(Self { lo, hi })
    }
    pub fn lo(&self) -> u32 {
        self.lo
    }
    pub fn hi(&self) -> u32 {
        self.hi
    }
    pub fn contains(&self, id: u32) -> bool {
        (self.lo..=self.hi).contains(&id)
    }
    pub fn overlaps(&self, other: &IdRange) -> bool {
        !(self.hi < other.lo || self.lo > other.hi)
    }
}

/// All ranges of one team. uid and gid ranges share one number space because a user
/// group's gid equals the uid, so no two ranges may overlap regardless of kind (DESIGN §2.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeSet {
    uid: Vec<IdRange>,
    gid: Vec<IdRange>,
}

impl RangeSet {
    pub fn new(uid: Vec<IdRange>, gid: Vec<IdRange>) -> Result<Self> {
        let all: Vec<&IdRange> = uid.iter().chain(gid.iter()).collect();
        for (i, a) in all.iter().enumerate() {
            if all[i + 1..].iter().any(|b| a.overlaps(b)) {
                return Err(DomainError::Invalid("team ranges overlap".into()));
            }
        }
        Ok(Self { uid, gid })
    }
    pub fn contains_uid(&self, uid: Uid) -> bool {
        self.uid.iter().any(|r| r.contains(uid.0))
    }
    pub fn contains_gid(&self, gid: Gid) -> bool {
        self.gid.iter().any(|r| r.contains(gid.0))
    }
    pub fn uid_ranges(&self) -> &[IdRange] {
        &self.uid
    }
    pub fn gid_ranges(&self) -> &[IdRange] {
        &self.gid
    }
    /// Lowest uid in range that `taken` does not report as used (UidAllocator, DESIGN §4.1).
    pub fn lowest_free_uid(&self, taken: impl Fn(u32) -> bool) -> Option<Uid> {
        lowest_free(&self.uid, taken).map(Uid)
    }
    /// Same for the gid of a normal group.
    pub fn lowest_free_gid(&self, taken: impl Fn(u32) -> bool) -> Option<Gid> {
        lowest_free(&self.gid, taken).map(Gid)
    }
}

fn lowest_free(ranges: &[IdRange], taken: impl Fn(u32) -> bool) -> Option<u32> {
    let mut ranges = ranges.to_vec();
    ranges.sort_by_key(|r| r.lo);
    ranges.iter().flat_map(|r| r.lo..=r.hi).find(|id| !taken(*id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashScheme {
    Yescrypt,
    Sha512,
    Sha256,
    Md5Legacy,
}

/// A crypt(3) string as it appears in shadow, possibly in a locked form (DESIGN §8).
#[derive(Clone, PartialEq, Eq)]
pub struct CryptHash(String);

impl CryptHash {
    pub fn parse(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        // It ends up in a colon-separated file: no separators, no control characters.
        if s.chars().any(|c| c == ':' || c.is_control() || c.is_whitespace()) {
            return Err(DomainError::Invalid("crypt hash contains an illegal character".into()));
        }
        Ok(Self(s))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// Empty, `!…` and `*…` cannot be used to log in.
    pub fn is_locked(&self) -> bool {
        self.0.is_empty() || self.0.starts_with('!') || self.0.starts_with('*')
    }
    pub fn scheme(&self) -> Option<HashScheme> {
        let body = self.0.trim_start_matches('!');
        [
            ("$y$", HashScheme::Yescrypt),
            ("$6$", HashScheme::Sha512),
            ("$5$", HashScheme::Sha256),
            ("$1$", HashScheme::Md5Legacy),
        ]
        .into_iter()
        .find(|(prefix, _)| body.starts_with(prefix))
        .map(|(_, scheme)| scheme)
    }
}

impl CryptHash {
    /// "No password": the account exists but nothing matches (shadow `!`).
    pub fn none() -> Self {
        Self("!".into())
    }
}

/// Never print a hash, not even in debug output.
impl std::fmt::Debug for CryptHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CryptHash({:?}, locked={})", self.scheme(), self.is_locked())
    }
}

/// The GECOS field made from a full name. `:` and line breaks would forge passwd lines
/// downstream, `,` separates GECOS sub-fields (DESIGN §2.6).
pub fn gecos(full_name: &str) -> String {
    full_name
        .chars()
        .filter(|c| !matches!(c, ':' | ',') && !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Free text kept in the database and shown in the portal: no control characters.
pub fn check_text(what: &str, s: &str, max: usize) -> Result<()> {
    if s.len() > max || s.chars().any(char::is_control) {
        return Err(DomainError::Invalid(format!(
            "{what} must be at most {max} bytes without control characters"
        )));
    }
    Ok(())
}

/// Name of an org, a team, a storage or a token: shown in URLs and logs.
pub fn check_label(what: &str, s: &str) -> Result<()> {
    let mut chars = s.chars();
    let first_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !first_ok || !rest_ok || s.len() > 64 {
        return Err(DomainError::Invalid(format!(
            "{what} {s:?} must match ^[A-Za-z0-9][A-Za-z0-9._-]{{0,63}}$"
        )));
    }
    Ok(())
}

/// Portal login of an Account, lower-cased: letters, digits and `._@+-`, so an e-mail
/// address works.
pub fn normalize_login(s: &str) -> Result<String> {
    let s = s.trim().to_ascii_lowercase();
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '@' | '+' | '-'));
    if !ok {
        return Err(DomainError::Invalid(
            "login must be 1 to 64 characters of a-z, 0-9 and . _ @ + -".into(),
        ));
    }
    Ok(s)
}

/// A new password as typed. crypt(3) takes a C string, so no NUL.
pub fn check_password(plain: &str) -> Result<()> {
    if plain.len() < 8 || plain.len() > 256 || plain.contains('\0') {
        return Err(DomainError::Invalid("password must be 8 to 256 bytes".into()));
    }
    Ok(())
}

/// Home directory or login shell: an absolute path that survives a colon-separated file.
pub fn check_passwd_path(what: &str, s: &str) -> Result<()> {
    let ok =
        s.starts_with('/') && s.len() <= 255 && !s.chars().any(|c| c == ':' || c.is_control() || c.is_whitespace());
    if !ok {
        return Err(DomainError::Invalid(format!(
            "{what} must be an absolute path without ':' or whitespace"
        )));
    }
    Ok(())
}

/// `teams.home_pattern`: a path in which `{username}` is replaced.
pub fn check_home_pattern(s: &str) -> Result<()> {
    check_passwd_path("home pattern", &s.replace("{username}", "u"))
}

/// One line of authorized_keys: key type, base64 blob, optional comment. Options in front
/// of the key (`command=…`, `environment=…`) are refused, and so is anything that could
/// start a second line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshPublicKey {
    key: String,
    comment: String,
}

const SSH_KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

impl SshPublicKey {
    pub fn parse(line: &str) -> Result<Self> {
        let bad = |why: &str| Err(DomainError::Invalid(format!("ssh key: {why}")));
        let line = line.trim();
        if line.len() > 8192 || line.chars().any(char::is_control) {
            return bad("too long or contains control characters");
        }
        let mut parts = line.splitn(3, ' ');
        let (kind, blob) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let comment = parts.next().unwrap_or("").trim();
        if !SSH_KEY_TYPES.contains(&kind) {
            return bad("expected `<type> <base64> [comment]` with a supported key type");
        }
        let blob_ok = blob.len() >= 16
            && blob
                .trim_end_matches('=')
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
            && blob.len() - blob.trim_end_matches('=').len() <= 2;
        if !blob_ok {
            return bad("the key is not base64");
        }
        Ok(Self {
            key: format!("{kind} {blob}"),
            comment: comment.to_string(),
        })
    }
    /// `<type> <base64>`, what makes two keys the same key.
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn comment(&self) -> &str {
        &self.comment
    }
    /// The authorized_keys line.
    pub fn line(&self) -> String {
        if self.comment.is_empty() {
            self.key.clone()
        } else {
            format!("{} {}", self.key, self.comment)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_fields() {
        assert_eq!(gecos("Alice: Wang,\nroot::0:0"), "Alice Wangroot00");
        assert_eq!(gecos("  王小明 "), "王小明");
        assert!(check_text("name", "ok", 10).is_ok());
        assert!(check_text("name", "a\nb", 10).is_err());
        assert!(check_text("name", "toolongvalue", 5).is_err());
        assert!(check_label("team", "nlp-lab_2.0").is_ok());
        for bad in ["", "-x", "a b", "a/b", "名稱", &"a".repeat(65)] {
            assert!(check_label("team", bad).is_err(), "{bad}");
        }
        assert_eq!(normalize_login(" Alice@Example.edu ").unwrap(), "alice@example.edu");
        for bad in ["", "a b", "a:b", "a\nb", &"a".repeat(65)] {
            assert!(normalize_login(bad).is_err(), "{bad}");
        }
        assert!(check_password("12345678").is_ok());
        assert!(check_password("short").is_err());
        assert!(check_password("with\0nul-inside").is_err());
        assert!(check_passwd_path("shell", "/bin/bash").is_ok());
        for bad in ["bin/bash", "/bin/ba sh", "/a:b", "/a\nb"] {
            assert!(check_passwd_path("shell", bad).is_err(), "{bad}");
        }
        assert!(check_home_pattern("/home/{username}").is_ok());
        assert!(check_home_pattern("home/{username}").is_err());
    }

    #[test]
    fn ssh_keys() {
        let k = SshPublicKey::parse(" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ alice@laptop  ").unwrap();
        assert_eq!(k.key(), "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ");
        assert_eq!(k.comment(), "alice@laptop");
        assert_eq!(k.line(), "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ alice@laptop");
        assert_eq!(
            SshPublicKey::parse("ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB==")
                .unwrap()
                .comment(),
            ""
        );
        for bad in [
            "",
            "ssh-ed25519",
            "ssh-dss AAAAB3NzaC1kc3MAAACBAJ",
            "command=\"/bin/sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ x\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ",
            "ssh-ed25519 not*base64*at*all*",
        ] {
            assert!(SshPublicKey::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn username_charset() {
        for ok in ["alice", "_svc", "a-b_c9", &"a".repeat(32)] {
            assert!(Username::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "Alice",
            "9lives",
            "a:b",
            "a\nb",
            "a b",
            &"a".repeat(33),
            "docker",
            "sudo",
            "wheel",
            "id-phd",
        ] {
            assert!(Username::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ranges() {
        assert!(IdRange::new(999, 2000).is_err());
        assert!(IdRange::new(3000, 2000).is_err());
        let uid = IdRange::new(5000, 5999).unwrap();
        let gid = IdRange::new(6500, 6599).unwrap();
        assert!(RangeSet::new(vec![uid], vec![IdRange::new(5999, 6100).unwrap()]).is_err());
        let set = RangeSet::new(vec![uid], vec![gid]).unwrap();
        assert!(set.contains_uid(Uid(5000)) && !set.contains_uid(Uid(6500)));
        assert!(set.contains_gid(Gid(6599)) && !set.contains_gid(Gid(5000)));
        assert_eq!(set.lowest_free_uid(|id| id < 5003), Some(Uid(5003)));
        assert_eq!(set.lowest_free_uid(|_| true), None);
        // Several ranges are walked in ascending order whatever order they were given in.
        let two = RangeSet::new(
            vec![uid],
            vec![IdRange::new(7000, 7001).unwrap(), IdRange::new(6500, 6501).unwrap()],
        )
        .unwrap();
        assert_eq!(two.lowest_free_gid(|_| false), Some(Gid(6500)));
        assert_eq!(two.lowest_free_gid(|id| id < 7000), Some(Gid(7000)));
        assert_eq!(two.lowest_free_gid(|id| id != 7001), Some(Gid(7001)));
        assert_eq!(two.lowest_free_gid(|_| true), None);
    }

    #[test]
    fn crypt_hash() {
        let h = CryptHash::parse("$y$j9T$salt$hash").unwrap();
        assert_eq!(h.scheme(), Some(HashScheme::Yescrypt));
        assert!(!h.is_locked());
        let locked = CryptHash::parse("!$6$salt$hash").unwrap();
        assert_eq!(locked.scheme(), Some(HashScheme::Sha512));
        assert!(locked.is_locked());
        assert!(CryptHash::parse("*").unwrap().is_locked());
        assert!(CryptHash::parse("$6$a:b").is_err());
        assert!(CryptHash::parse("$6$a\nroot::0:0").is_err());
        assert!(!format!("{h:?}").contains("salt"));
    }
}
