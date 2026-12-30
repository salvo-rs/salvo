use std::fmt::{self, Debug, Formatter};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::CsrfCipher;

/// A CSRF protection implementation that uses HMAC.
#[derive(Clone)]
pub struct HmacCipher {
    hmac_key: [u8; 32],
    token_size: usize,
}

impl Debug for HmacCipher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HmacCipher")
            .field("token_size", &self.token_size)
            .finish_non_exhaustive()
    }
}

impl HmacCipher {
    /// Given an HMAC key, return an `HmacCipher` instance.
    #[inline]
    #[must_use]
    pub fn new(hmac_key: [u8; 32]) -> Self {
        Self {
            hmac_key,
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
    fn hmac(&self) -> Hmac<Sha256> {
        Hmac::<Sha256>::new_from_slice(&self.hmac_key).expect("HMAC can take key of any size")
    }
}

impl CsrfCipher for HmacCipher {
    fn verify(&self, token: &str, proof: &str) -> bool {
        if let (Ok(token), Ok(proof)) = (
            URL_SAFE_NO_PAD.decode(token.as_bytes()),
            URL_SAFE_NO_PAD.decode(proof.as_bytes()),
        ) {
            if token.len() != self.token_size {
                false
            } else {
                let mut hmac = self.hmac();
                hmac.update(&token);
                hmac.verify_slice(&proof).is_ok()
            }
        } else {
            false
        }
    }
    fn generate(&self) -> (String, String) {
        let token = self.random_bytes(self.token_size);
        let mut hmac = self.hmac();
        hmac.update(&token);
        let mac = hmac.finalize();
        let proof = mac.into_bytes();
        (URL_SAFE_NO_PAD.encode(token), URL_SAFE_NO_PAD.encode(proof))
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;

    #[test]
    fn debug_omits_key_material() {
        let cipher = super::HmacCipher::new([123; 32]);
        let debug = format!("{cipher:?}");
        assert!(debug.contains("token_size"));
        assert!(!debug.contains("hmac_key"));
        assert!(!debug.contains("123"));

        #[cfg(feature = "cookie-store")]
        {
            let csrf = crate::Csrf::new(
                cipher,
                crate::CookieStore::new(),
                crate::HeaderFinder::new("x-csrf-token"),
            );
            assert!(!format!("{csrf:?}").contains("123"));
        }
    }

    #[test]
    fn test_new() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key);
        assert_eq!(hmac_cipher.hmac_key, hmac_key);
        assert_eq!(hmac_cipher.token_size, 32);
    }

    #[test]
    fn test_with_token_size() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key).token_size(16);
        assert_eq!(hmac_cipher.token_size, 16);
    }

    #[test]
    fn test_verify() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key);
        let (token, proof) = hmac_cipher.generate();
        assert!(hmac_cipher.verify(&token, &proof));
    }

    #[test]
    fn test_verify_custom_token_size() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key).token_size(16);
        let (token, proof) = hmac_cipher.generate();
        assert_eq!(URL_SAFE_NO_PAD.decode(token.as_bytes()).unwrap().len(), 16);
        assert_eq!(URL_SAFE_NO_PAD.decode(proof.as_bytes()).unwrap().len(), 32);
        assert!(hmac_cipher.verify(&token, &proof));
    }

    #[test]
    fn test_verify_invalid() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key);
        let (token, _) = hmac_cipher.generate();
        let invalid_proof = URL_SAFE_NO_PAD.encode(vec![0u8; hmac_cipher.token_size]);
        assert!(!hmac_cipher.verify(&token, &invalid_proof));
    }

    #[test]
    fn test_generate() {
        let hmac_key = [0u8; 32];
        let hmac_cipher = HmacCipher::new(hmac_key);
        let (token, proof) = hmac_cipher.generate();
        assert!(hmac_cipher.verify(&token, &proof));
    }

    #[test]
    fn try_token_size_rejects_too_small_and_accepts_valid() {
        assert!(HmacCipher::new([0u8; 32]).try_token_size(0).is_err());
        assert!(HmacCipher::new([0u8; 32]).try_token_size(7).is_err());
        let cipher = HmacCipher::new([0u8; 32]).try_token_size(8).unwrap();
        let (token, proof) = cipher.generate();
        assert!(cipher.verify(&token, &proof));
    }
}
