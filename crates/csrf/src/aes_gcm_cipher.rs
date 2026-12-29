use std::fmt::{self, Debug, Formatter};

use aead::array::Array;
use aead::consts::U12;
use aead::{Aead, Key, KeyInit};
use aes_gcm::Aes256Gcm;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use subtle::ConstantTimeEq;

use super::CsrfCipher;

/// CSRF protection implementation that uses AES-GCM.
#[derive(Clone)]
pub struct AesGcmCipher {
    aead_key: [u8; 32],
    token_size: usize,
}

impl Debug for AesGcmCipher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AesGcmCipher")
            .field("token_size", &self.token_size)
            .finish_non_exhaustive()
    }
}

impl AesGcmCipher {
    /// Given an aead key, return an `AesGcmCipher` instance.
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
    fn aead(&self) -> Aes256Gcm {
        let key = Key::<Aes256Gcm>::try_from(&self.aead_key[..]).expect("invalid key length");
        Aes256Gcm::new(&key)
    }
}

impl CsrfCipher for AesGcmCipher {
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
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::AesGcmCipher;
    use super::CsrfCipher;

    #[test]
    fn debug_omits_key_material() {
        let cipher = super::AesGcmCipher::new([123; 32]);
        let debug = format!("{cipher:?}");
        assert!(debug.contains("token_size"));
        assert!(!debug.contains("aead_key"));
        assert!(!debug.contains("123"));
    }

    #[test]
    fn test_aes_gcm_cipher() {
        let aead_key = [0u8; 32];
        let cipher = AesGcmCipher::new(aead_key);

        let (token, proof) = cipher.generate();
        assert!(cipher.verify(&token, &proof));

        let invalid_proof = URL_SAFE_NO_PAD.encode(vec![0u8; proof.len()]);
        assert!(!cipher.verify(&token, &invalid_proof));

        let invalid_token = URL_SAFE_NO_PAD.encode(vec![0u8; token.len()]);
        assert!(!cipher.verify(&invalid_token, &proof));
    }

    #[test]
    fn try_token_size_rejects_too_small_and_accepts_valid() {
        assert!(AesGcmCipher::new([0u8; 32]).try_token_size(0).is_err());
        assert!(AesGcmCipher::new([0u8; 32]).try_token_size(7).is_err());
        let cipher = AesGcmCipher::new([0u8; 32]).try_token_size(8).unwrap();
        let (token, proof) = cipher.generate();
        assert!(cipher.verify(&token, &proof));
    }
}
