//! Password hashing through libxcrypt (DESIGN §8, work item PWD-01), and the operating
//! system's random generator.
//!
//! The system's own `crypt` is used on purpose: what it produces is by construction what
//! the compute nodes' PAM will accept, and every scheme found in an imported shadow file
//! verifies without a second implementation.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::io::Read;

use portal_core::password::{PasswordHasher, PasswordPolicy, PasswordVerifier, VerifyResult};
use portal_core::service::RandomSource;
use portal_core::vo::CryptHash;
use portal_core::DomainError;

#[link(name = "crypt")]
extern "C" {
    fn crypt_rn(phrase: *const c_char, setting: *const c_char, data: *mut c_void, size: c_int) -> *mut c_char;
    fn crypt_gensalt_rn(
        prefix: *const c_char,
        count: c_ulong,
        rbytes: *const c_char,
        nrbytes: c_int,
        output: *mut c_char,
        output_size: c_int,
    ) -> *mut c_char;
}

/// `sizeof(struct crypt_data)` in libxcrypt. It holds only `char` arrays, so a byte buffer
/// is correctly aligned for it.
const CRYPT_DATA_SIZE: usize = 32768;
/// `CRYPT_GENSALT_OUTPUT_SIZE`.
const GENSALT_SIZE: usize = 192;

/// `crypt(plain, setting)`, or `None` when libxcrypt refuses the setting.
fn crypt(plain: &str, setting: &str) -> Option<String> {
    let plain = CString::new(plain).ok()?;
    let setting = CString::new(setting).ok()?;
    let mut data = vec![0u8; CRYPT_DATA_SIZE];
    // SAFETY: both strings are NUL terminated and outlive the call; `data` is zeroed and as
    // large as `struct crypt_data`; the returned pointer points into `data`.
    let out = unsafe {
        let p = crypt_rn(
            plain.as_ptr(),
            setting.as_ptr(),
            data.as_mut_ptr().cast(),
            CRYPT_DATA_SIZE as c_int,
        );
        if p.is_null() {
            None
        } else {
            Some(CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    };
    // The buffer held the password and key material.
    data.fill(0);
    // A failure token starts with '*'; a real hash never does.
    out.filter(|s| !s.is_empty() && !s.starts_with('*'))
}

/// A fresh yescrypt setting with libxcrypt's default cost; the salt comes from the OS.
fn gensalt() -> Option<String> {
    let mut out = [0u8; GENSALT_SIZE];
    // SAFETY: `out` is writable for GENSALT_SIZE bytes; a null `rbytes` asks libxcrypt to
    // draw the salt itself.
    let p = unsafe {
        crypt_gensalt_rn(
            c"$y$".as_ptr(),
            0,
            std::ptr::null(),
            0,
            out.as_mut_ptr().cast(),
            GENSALT_SIZE as c_int,
        )
    };
    if p.is_null() {
        return None;
    }
    CStr::from_bytes_until_nul(&out).ok()?.to_str().ok().map(str::to_string)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Default)]
pub struct Libxcrypt {
    policy: PasswordPolicy,
}

impl PasswordHasher for Libxcrypt {
    /// Everything the system generates is yescrypt.
    fn hash(&self, plain: &str) -> Result<CryptHash, DomainError> {
        let hash = gensalt()
            .and_then(|setting| crypt(plain, &setting))
            .filter(|h| h.starts_with("$y$"))
            .ok_or_else(|| DomainError::Internal("libxcrypt cannot produce yescrypt hashes on this host".into()))?;
        CryptHash::parse(hash)
    }
}

impl PasswordVerifier for Libxcrypt {
    fn verify(&self, hash: &CryptHash, plain: &str) -> VerifyResult {
        self.policy.verify(hash, || {
            crypt(plain, hash.as_str()).is_some_and(|out| constant_time_eq(out.as_bytes(), hash.as_str().as_bytes()))
        })
    }
}

pub struct OsRandom;

impl RandomSource for OsRandom {
    fn fill(&self, buf: &mut [u8]) -> Result<(), DomainError> {
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .map_err(|e| DomainError::Internal(format!("/dev/urandom: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> CryptHash {
        CryptHash::parse(s).unwrap()
    }

    #[test]
    fn generates_yescrypt_and_verifies_it() {
        let c = Libxcrypt::default();
        let a = c.hash("correct horse").unwrap();
        let b = c.hash("correct horse").unwrap();
        assert!(a.as_str().starts_with("$y$"));
        assert_ne!(a.as_str(), b.as_str(), "salts differ");
        assert_eq!(c.verify(&a, "correct horse"), VerifyResult::Ok);
        assert_eq!(c.verify(&a, "correct horsf"), VerifyResult::Wrong);
        assert_eq!(c.verify(&a, ""), VerifyResult::Wrong);
    }

    /// Hashes made by other tools: `openssl passwd -6`, `-5`, `-1` and perl's `crypt`.
    #[test]
    fn older_schemes() {
        let c = Libxcrypt::default();
        let sha512 =
            h("$6$saltsalt$qFmFH.bQmmtXzyBY0s9v7Oicd2z4XSIecDzlB5KiA2/jctKu9YterLp8wwnSq.qc.eoxqOmSuNp2xS0ktL3nh/");
        assert_eq!(c.verify(&sha512, "password"), VerifyResult::OkNeedsRehash);
        assert_eq!(c.verify(&sha512, "passwore"), VerifyResult::Wrong);
        let sha256 = h("$5$saltsalt$gOjOtoMpVhru2uyjeJSEc/JaLQWOXMNmlOnj6T4AtC.");
        assert_eq!(c.verify(&sha256, "password"), VerifyResult::OkNeedsRehash);
        // yescrypt from perl's crypt(), i.e. made outside this program
        let yes = h("$y$j9T$saltsaltsaltsalt$Uxvkjnhdr/2B6SINV1mXACdXVbd5kc899ms5aqhxMQD");
        assert_eq!(c.verify(&yes, "password"), VerifyResult::Ok);
        assert_eq!(c.verify(&yes, "Password"), VerifyResult::Wrong);
        // md5 would verify, but the policy refuses it for login before comparing
        let md5 = h("$1$saltsalt$qjXMvbEw8oaL.CzflDtaK/");
        assert_eq!(c.verify(&md5, "password"), VerifyResult::Refused);
        assert_eq!(c.verify(&h("!"), ""), VerifyResult::Refused);
        assert_eq!(
            c.verify(&h(&format!("!{}", sha512.as_str())), "password"),
            VerifyResult::Refused
        );
    }

    #[test]
    fn random() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        OsRandom.fill(&mut a).unwrap();
        OsRandom.fill(&mut b).unwrap();
        assert_ne!(a, b);
    }
}
