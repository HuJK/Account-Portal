//! Password hashing ports (DESIGN §8, §9.2). Account and User share one scheme: everything
//! the system generates is yescrypt; verification also accepts older crypt(3) formats.
//!
//! The implementation (libxcrypt `crypt_rn` via FFI) lives in portal-server.

use crate::error::Result;
use crate::vo::{CryptHash, HashScheme};

pub trait PasswordHasher {
    fn hash(&self, plain: &str) -> Result<CryptHash>;
}

pub trait PasswordVerifier {
    fn verify(&self, hash: &CryptHash, plain: &str) -> VerifyResult;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyResult {
    Ok,
    /// Correct password, but stored in an older scheme: rehash on login.
    OkNeedsRehash,
    Wrong,
    /// Locked hash or a scheme this policy refuses.
    Refused,
}

#[derive(Debug, Clone)]
pub struct PasswordPolicy {
    pub login_accepts: Vec<HashScheme>,
    pub import_accepts: Vec<HashScheme>,
    pub rehash_on_login: bool,
}

impl Default for PasswordPolicy {
    fn default() -> Self {
        use HashScheme::*;
        Self {
            login_accepts: vec![Yescrypt, Sha512, Sha256],
            // $1$ is imported with a warning, never accepted for login.
            import_accepts: vec![Yescrypt, Sha512, Sha256, Md5Legacy],
            rehash_on_login: true,
        }
    }
}

impl PasswordPolicy {
    /// The decision around the raw comparison: `matches` is asked only for hashes that may
    /// be used to log in at all.
    pub fn verify(&self, hash: &CryptHash, matches: impl FnOnce() -> bool) -> VerifyResult {
        let Some(scheme) = hash.scheme() else {
            return VerifyResult::Refused;
        };
        if hash.is_locked() || !self.login_accepts.contains(&scheme) {
            return VerifyResult::Refused;
        }
        if !matches() {
            return VerifyResult::Wrong;
        }
        if self.rehash_on_login && scheme != HashScheme::Yescrypt {
            VerifyResult::OkNeedsRehash
        } else {
            VerifyResult::Ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy() {
        let p = PasswordPolicy::default();
        let h = |s: &str| CryptHash::parse(s).unwrap();
        assert_eq!(p.verify(&h("$y$j9T$salt$hash"), || true), VerifyResult::Ok);
        assert_eq!(p.verify(&h("$y$j9T$salt$hash"), || false), VerifyResult::Wrong);
        assert_eq!(p.verify(&h("$6$salt$hash"), || true), VerifyResult::OkNeedsRehash);
        assert_eq!(p.verify(&h("$5$salt$hash"), || true), VerifyResult::OkNeedsRehash);
        // md5, locked and unknown formats are refused without even comparing
        for refused in ["$1$salt$hash", "!$y$j9T$salt$hash", "!", "*", "", "plaintext"] {
            assert_eq!(
                p.verify(&h(refused), || panic!("compared {refused}")),
                VerifyResult::Refused
            );
        }
    }
}
