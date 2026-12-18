//! The crypto of passkeys (DESIGN §8): checking a passkey's signature with ring. What is
//! checked around it is in portal-core (`webauthn`).

use portal_core::webauthn::{CoseKey, SignatureVerifier};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};

pub struct RingSignatures;

impl SignatureVerifier for RingSignatures {
    fn verify(&self, key: &CoseKey, message: &[u8], sig: &[u8]) -> bool {
        match key {
            // WebAuthn's ES256 signatures are ASN.1 DER, over SHA-256 of the message.
            CoseKey::Es256 { x, y } => {
                let mut point = Vec::with_capacity(65);
                point.push(4);
                point.extend_from_slice(x);
                point.extend_from_slice(y);
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, point)
                    .verify(message, sig)
                    .is_ok()
            }
            CoseKey::Ed25519 { x } => UnparsedPublicKey::new(&signature::ED25519, x)
                .verify(message, sig)
                .is_ok(),
            CoseKey::Rs256 { n, e } => RsaPublicKeyComponents { n, e }
                .verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, sig)
                .is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, Ed25519KeyPair, KeyPair};

    #[test]
    fn signatures_of_each_kind() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let p = pair.public_key().as_ref();
        let key = CoseKey::Es256 {
            x: p[1..33].to_vec(),
            y: p[33..].to_vec(),
        };
        let sig = pair.sign(&rng, b"signed").unwrap();
        assert!(RingSignatures.verify(&key, b"signed", sig.as_ref()));
        assert!(!RingSignatures.verify(&key, b"other", sig.as_ref()));

        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key = CoseKey::Ed25519 {
            x: pair.public_key().as_ref().to_vec(),
        };
        assert!(RingSignatures.verify(&key, b"signed", pair.sign(b"signed").as_ref()));
        assert!(!RingSignatures.verify(&key, b"signed", &[0; 64]));
        assert!(!RingSignatures.verify(
            &CoseKey::Rs256 {
                n: vec![1; 256],
                e: vec![1, 0, 1]
            },
            b"signed",
            &[0; 256]
        ));
    }
}
