use std::fmt::{self, Debug, Formatter};

use aead::array::Array;
use aead::consts::U12;
use aead::{Aead, Key, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::ChaCha20Poly1305;
use subtle::ConstantTimeEq;

use super::CsrfCipher;

/// CcpCipher is a CSRF protection implementation that uses [`ChaCha20Poly1305`](https://datatracker.ietf.org/doc/html/rfc8439).
#[derive(Clone)]
pub struct CcpCipher {
    aead_key: [u8; 32],
    token_size: usize,
}

impl Debug for CcpCipher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CcpCipher")
            .field("token_size", &self.token_size)
            .finish_non_exhaustive()
    }
}

impl CcpCipher {
    /// Given an AEAD key, returns a `CcpCipher` instance.
    #[inline]
    #[must_use]
    pub fn new(aead_key: [u8; 32]) -> Self {
        Self {
            aead_key,
            token_size: 32,
        }
    }

    /// Sets the length of the token.
    #[inline]
    #[must_use]
    pub fn token_size(mut self, token_size: usize) -> Self {
        assert!(token_size >= 8, "length must be larger than 8");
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
    fn aead(&self) -> ChaCha20Poly1305 {
        let key = Key::<ChaCha20Poly1305>::try_from(&self.aead_key[..]).expect("invalid key length");
        ChaCha20Poly1305::new(&key)
    }
}

impl CsrfCipher for CcpCipher {
    fn verify(&self, token: &str, proof: &str) -> bool {
        if let (Ok(token), Ok(proof)) = (
            URL_SAFE_NO_PAD.decode(token.as_bytes()),
            URL_SAFE_NO_PAD.decode(proof.as_bytes()),
        ) {
            if token.len() < 8 || proof.len() < 20 {
                false
            } else {
                let nonce = Array::<u8, U12>::try_from(&proof[0..12]).expect("invalid nonce");
                let aead = self.aead();
                aead.decrypt(&nonce, &proof[12..])
                    .map(|p| {
                        // Compare lengths first, then use constant-time compare
                        // on the recovered plaintext vs. the client-supplied
                        // token. Avoids leaking the prefix length of a valid
                        // token through timing.
                        p.len() == token.len() && bool::from(p.ct_eq(&token))
                    })
                    .unwrap_or(false)
            }
        } else {
            false
        }
    }
    fn generate(&self) -> (String, String) {
        let token = self.random_bytes(self.token_size);
        let aead = self.aead();
        let mut proof = self.random_bytes(12);
        let nonce = Array::<u8, U12>::try_from(&proof[..]).expect("invalid nonce");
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
    use super::{CcpCipher, CsrfCipher};

    #[test]
    fn debug_omits_key_material() {
        let cipher = CcpCipher::new([123; 32]);
        let debug = format!("{cipher:?}");
        assert!(debug.contains("token_size"));
        assert!(!debug.contains("aead_key"));
        assert!(!debug.contains("123"));
    }

    #[test]
    fn try_token_size_rejects_too_small_and_accepts_valid() {
        assert!(CcpCipher::new([0u8; 32]).try_token_size(0).is_err());
        assert!(CcpCipher::new([0u8; 32]).try_token_size(7).is_err());
        let cipher = CcpCipher::new([0u8; 32]).try_token_size(8).unwrap();
        let (token, proof) = cipher.generate();
        assert!(cipher.verify(&token, &proof));
    }
}
