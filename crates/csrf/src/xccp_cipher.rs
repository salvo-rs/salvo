use std::fmt::{self, Debug, Formatter};

use aead::array::Array;
use aead::consts::U24;
use aead::{Aead, Key, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::XChaCha20Poly1305;
use subtle::ConstantTimeEq;

use super::CsrfCipher;

/// `XCcpCipher` is a CSRF protection implementation that uses
/// [`XChaCha20Poly1305`](https://datatracker.ietf.org/doc/html/draft-irtf-cfrg-xchacha)
/// with 192-bit (24-byte) extended random nonces, eliminating the $2^{32}$
/// 96-bit random-nonce birthday bound of [`CcpCipher`](crate::CcpCipher) and
/// `AesGcmCipher` under long-lived static AEAD keys.
#[derive(Clone)]
pub struct XCcpCipher {
    aead_key: [u8; 32],
    token_size: usize,
}

impl Debug for XCcpCipher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("XCcpCipher")
            .field("token_size", &self.token_size)
            .finish_non_exhaustive()
    }
}

impl XCcpCipher {
    /// Given a 256-bit AEAD key, returns an `XCcpCipher` instance.
    #[inline]
    #[must_use]
    pub fn new(aead_key: [u8; 32]) -> Self {
        Self {
            aead_key,
            token_size: 32,
        }
    }

    /// Sets the length of the token (must be at least `8` bytes).
    #[inline]
    #[must_use]
    pub fn token_size(mut self, token_size: usize) -> Self {
        assert!(token_size >= 8, "length must be at least 8");
        self.token_size = token_size;
        self
    }

    /// Fallibly sets the length of the token (must be at least `8` bytes).
    ///
    /// Returns an error instead of panicking if `token_size < 8`.
    #[inline]
    pub fn try_token_size(mut self, token_size: usize) -> Result<Self, salvo_core::Error> {
        if token_size < 8 {
            return Err(salvo_core::Error::other(
                "csrf token_size must be at least 8 bytes",
            ));
        }
        self.token_size = token_size;
        Ok(self)
    }

    #[inline]
    fn aead(&self) -> XChaCha20Poly1305 {
        let key =
            Key::<XChaCha20Poly1305>::try_from(&self.aead_key[..]).expect("invalid key length");
        XChaCha20Poly1305::new(&key)
    }
}

impl CsrfCipher for XCcpCipher {
    fn verify(&self, token: &str, proof: &str) -> bool {
        let (Ok(token), Ok(proof)) = (
            URL_SAFE_NO_PAD.decode(token.as_bytes()),
            URL_SAFE_NO_PAD.decode(proof.as_bytes()),
        ) else {
            return false;
        };
        // 24-byte XNonce + >= 8-byte token + 16-byte Poly1305 tag = >= 48 bytes.
        if token.len() < 8 || proof.len() < 48 {
            return false;
        }
        let nonce = Array::<u8, U24>::try_from(&proof[0..24]).expect("invalid xnonce");
        let aead = self.aead();
        aead.decrypt(&nonce, &proof[24..])
            .map(|plaintext| plaintext.len() == token.len() && bool::from(plaintext.ct_eq(&token)))
            .unwrap_or(false)
    }

    fn generate(&self) -> (String, String) {
        let token = self.random_bytes(self.token_size);
        let aead = self.aead();
        let mut proof = self.random_bytes(24);
        let nonce = Array::<u8, U24>::try_from(&proof[..]).expect("invalid xnonce");
        proof.append(
            &mut aead
                .encrypt(&nonce, token.as_slice())
                .expect("encryption failed"),
        );
        (URL_SAFE_NO_PAD.encode(token), URL_SAFE_NO_PAD.encode(proof))
    }
}

#[cfg(test)]
mod tests {
    use super::{CsrfCipher, XCcpCipher};

    #[test]
    fn xccp_cipher_roundtrip_tamper_rejection_and_debug_redaction() {
        let cipher = XCcpCipher::new([99; 32]);
        let debug = format!("{cipher:?}");
        assert!(debug.contains("token_size"));
        assert!(!debug.contains("aead_key"));
        assert!(!debug.contains("99"));

        assert!(XCcpCipher::new([0u8; 32]).try_token_size(7).is_err());
        let cipher = cipher.try_token_size(16).unwrap();
        let (token, proof) = cipher.generate();
        assert!(cipher.verify(&token, &proof));

        let (other_token, _) = cipher.generate();
        assert!(!cipher.verify(&other_token, &proof));

        let other_key = XCcpCipher::new([100; 32]);
        assert!(!other_key.verify(&token, &proof));
    }
}
