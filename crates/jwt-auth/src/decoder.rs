use std::fmt::{self, Debug, Formatter};

use jsonwebtoken::errors::Error as JwtError;
use jsonwebtoken::{Algorithm, DecodingKey, TokenData, Validation, decode};
use salvo_core::Depot;
use serde::Deserialize;

/// Trait for JWT token decoding and validation.
///
/// Implementors of this trait are responsible for decoding JWT tokens into claims objects
/// and performing any necessary validation. The `JwtAuth` middleware uses the configured
/// decoder to validate tokens extracted from requests.
///
/// The crate provides built-in implementations:
/// - `ConstDecoder`: Uses a static key for token validation
/// - `OidcDecoder`: Uses OpenID Connect for validation (requires the `oidc` feature)
pub trait JwtAuthDecoder {
    /// The error type returned if decoding or validation fails.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Decodes and validates a JWT token.
    ///
    /// # Parameters
    ///
    /// * `token` - The JWT token string to decode
    /// * `depot` - The current request's depot, which can be used to store/retrieve additional data
    ///
    /// # Type Parameters
    ///
    /// * `C` - The claims type to deserialize from the token payload
    ///
    /// # Returns
    ///
    /// Returns a `Result` containing either the decoded token data or an error.
    fn decode<C>(
        &self,
        token: &str,
        depot: &mut Depot,
    ) -> impl Future<Output = Result<TokenData<C>, Self::Error>> + Send
    where
        C: for<'de> Deserialize<'de> + Clone;

    /// Returns `true` when `error` indicates a transient upstream validation failure
    /// (such as an OIDC discovery/JWKS timeout or 5xx response) rather than an
    /// invalid client credential, allowing [`JwtAuth`](crate::JwtAuth) to respond
    /// with `503 Service Unavailable` instead of `401 Unauthorized`.
    fn is_transient_error(_error: &Self::Error) -> bool {
        false
    }
}

/// A decoder that uses a constant key for JWT token validation.
///
/// This is the simplest decoder implementation, suitable for applications using
/// symmetric key signing (HMAC) or a single asymmetric key pair (RSA, ECDSA).
pub struct ConstDecoder {
    /// Key used for validating JWT signatures
    decoding_key: DecodingKey,

    /// JWT validation parameters
    validation: Validation,
}

impl Debug for ConstDecoder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConstDecoder")
            .field("validation", &self.validation)
            .finish()
    }
}

fn default_validation(algorithm: Algorithm) -> Validation {
    let mut validation = Validation::new(algorithm);
    validation.validate_nbf = true;
    validation
}

impl ConstDecoder {
    /// Creates a new decoder with the given decoding key and default validation.
    /// The default constructors check `nbf` when present, subject to validation leeway.
    #[must_use]
    pub fn new(decoding_key: DecodingKey) -> Self {
        Self::with_validation(decoding_key, default_validation(Algorithm::HS256))
    }

    /// Creates a new decoder with the given decoding key and custom validation parameters.
    #[must_use]
    pub fn with_validation(decoding_key: DecodingKey, validation: Validation) -> Self {
        Self {
            decoding_key,
            validation,
        }
    }

    /// Creates a decoder from a raw secret byte array for HMAC verification.
    ///
    /// This is the most common method for symmetric key validation.
    ///
    /// # Errors
    ///
    /// Returns an error if the secret is empty.
    pub fn from_secret(secret: &[u8]) -> Result<Self, JwtError> {
        DecodingKey::from_secret(secret)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::HS256)))
    }

    /// Creates a decoder from a base64-encoded secret string for HMAC verification.
    pub fn from_base64_secret(secret: &str) -> Result<Self, JwtError> {
        DecodingKey::from_base64_secret(secret)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::HS256)))
    }

    /// Creates a decoder from an RSA public key in PEM format.
    ///
    /// Only available when the `use_pem` feature is enabled.
    pub fn from_rsa_pem(key: &[u8]) -> Result<Self, JwtError> {
        DecodingKey::from_rsa_pem(key)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::RS256)))
    }

    /// If you have (n, e) RSA public key components as strings, use this.
    pub fn from_rsa_components(modulus: &str, exponent: &str) -> Result<Self, JwtError> {
        DecodingKey::from_rsa_components(modulus, exponent)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::RS256)))
    }

    /// If you have (n, e) RSA public key components already decoded, use this.
    #[must_use]
    pub fn from_rsa_raw_components(modulus: &[u8], exponent: &[u8]) -> Self {
        Self::with_validation(
            DecodingKey::from_rsa_raw_components(modulus, exponent),
            default_validation(Algorithm::RS256),
        )
    }

    /// If you have a ECDSA public key in PEM format, use this.
    /// Only exists if the feature `use_pem` is enabled.
    pub fn from_ec_pem(key: &[u8]) -> Result<Self, JwtError> {
        DecodingKey::from_ec_pem(key)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::ES256)))
    }

    /// If you have (x,y) ECDSA key components
    pub fn from_ec_components(x: &str, y: &str) -> Result<Self, JwtError> {
        DecodingKey::from_ec_components(x, y)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::ES256)))
    }

    /// If you have a EdDSA public key in PEM format, use this.
    /// Only exists if the feature `use_pem` is enabled.
    pub fn from_ed_pem(key: &[u8]) -> Result<Self, JwtError> {
        DecodingKey::from_ed_pem(key)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::EdDSA)))
    }

    /// If you know what you're doing and have a RSA DER encoded public key, use this.
    #[must_use]
    pub fn from_rsa_der(der: &[u8]) -> Self {
        Self::with_validation(
            DecodingKey::from_rsa_der(der),
            default_validation(Algorithm::RS256),
        )
    }

    /// If you know what you're doing and have an EC DER encoded public key, use this.
    #[must_use]
    pub fn from_ec_der(der: &[u8]) -> Self {
        Self::with_validation(
            DecodingKey::from_ec_der(der),
            default_validation(Algorithm::ES256),
        )
    }

    /// If you know what you're doing and have a Ed DER encoded public key, use this.
    #[must_use]
    pub fn from_ed_der(der: &[u8]) -> Self {
        Self::with_validation(
            DecodingKey::from_ed_der(der),
            default_validation(Algorithm::EdDSA),
        )
    }

    /// From x part (base64 encoded) of the JWK encoding
    pub fn from_ed_components(x: &str) -> Result<Self, JwtError> {
        DecodingKey::from_ed_components(x)
            .map(|key| Self::with_validation(key, default_validation(Algorithm::EdDSA)))
    }

    /// Require tokens decoded by this [`ConstDecoder`] to carry an `aud` claim matching
    /// `audience`.
    #[must_use]
    pub fn require_audience(mut self, audience: impl AsRef<str>) -> Self {
        self.validation.set_audience(&[audience.as_ref()]);
        self.validation.validate_aud = true;
        self.validation
            .required_spec_claims
            .insert("aud".to_owned());
        self
    }

    /// Require tokens decoded by this [`ConstDecoder`] to carry an `aud` claim matching
    /// at least one entry in `audiences`.
    #[must_use]
    pub fn require_audiences<I, S>(mut self, audiences: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let values: Vec<String> = audiences
            .into_iter()
            .map(|item| item.as_ref().to_owned())
            .collect();
        self.validation.set_audience(&values);
        self.validation.validate_aud = true;
        self.validation
            .required_spec_claims
            .insert("aud".to_owned());
        self
    }

    /// Require tokens decoded by this [`ConstDecoder`] to carry an `iss` claim matching
    /// `issuer`.
    #[must_use]
    pub fn require_issuer(mut self, issuer: impl AsRef<str>) -> Self {
        self.validation.set_issuer(&[issuer.as_ref()]);
        self.validation
            .required_spec_claims
            .insert("iss".to_owned());
        self
    }

    /// Require tokens decoded by this [`ConstDecoder`] to carry an `iss` claim matching
    /// at least one entry in `issuers`.
    #[must_use]
    pub fn require_issuers<I, S>(mut self, issuers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let values: Vec<String> = issuers
            .into_iter()
            .map(|item| item.as_ref().to_owned())
            .collect();
        self.validation.set_issuer(&values);
        self.validation
            .required_spec_claims
            .insert("iss".to_owned());
        self
    }
}

impl JwtAuthDecoder for ConstDecoder {
    type Error = JwtError;

    async fn decode<C>(&self, token: &str, _depot: &mut Depot) -> Result<TokenData<C>, Self::Error>
    where
        C: for<'de> Deserialize<'de> + Clone,
    {
        decode::<C>(token, &self.decoding_key, &self.validation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsa_raw_components_default_to_rs256() {
        let decoder = ConstDecoder::from_rsa_raw_components(&[1, 2, 3], &[1, 0, 1]);

        assert_eq!(decoder.validation.algorithms, [Algorithm::RS256]);
    }

    #[test]
    fn empty_secret_is_rejected() {
        assert!(ConstDecoder::from_secret(b"").is_err());
        assert!(ConstDecoder::from_base64_secret("").is_err());
    }

    #[test]
    fn not_before_is_checked_by_default_and_respects_custom_validation() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        assert!(decoder.validation.validate_nbf);
        let mut custom = Validation::default();
        custom.validate_nbf = false;
        let decoder =
            ConstDecoder::with_validation(DecodingKey::from_secret(b"secret").unwrap(), custom);
        assert!(!decoder.validation.validate_nbf);
    }

    #[test]
    fn secret_constructors_pin_hs256() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        assert_eq!(decoder.validation.algorithms, [Algorithm::HS256]);

        let decoder = ConstDecoder::from_base64_secret("c2VjcmV0").unwrap();
        assert_eq!(decoder.validation.algorithms, [Algorithm::HS256]);
    }

    #[tokio::test]
    async fn require_audience_and_issuer_enforce_expected_claims() {
        let _ = crate::install_crypto_provider();
        #[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
        struct Claims {
            sub: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            aud: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            iss: Option<String>,
            exp: u64,
        }

        let key = jsonwebtoken::EncodingKey::from_secret(b"top-secret-key").unwrap();
        let mut custom_validation = default_validation(Algorithm::HS256);
        custom_validation.set_required_spec_claims(&["exp", "sub"]);
        let decoder = ConstDecoder::with_validation(
            DecodingKey::from_secret(b"top-secret-key").unwrap(),
            custom_validation,
        )
        .require_audience("api.example.com")
        .require_issuer("https://auth.example.com");
        assert!(decoder.validation.required_spec_claims.contains("sub"));
        assert!(decoder.validation.required_spec_claims.contains("aud"));
        assert!(decoder.validation.required_spec_claims.contains("iss"));
        let mut depot = Depot::new();

        let valid = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &Claims {
                sub: "u1".into(),
                aud: Some("api.example.com".into()),
                iss: Some("https://auth.example.com".into()),
                exp: 4_102_444_800,
            },
            &key,
        )
        .unwrap();
        assert!(decoder.decode::<Claims>(&valid, &mut depot).await.is_ok());

        for bad in [
            // Omitted `aud` claim must be rejected when `require_audience` is configured,
            // even after chaining `require_issuer`.
            Claims {
                sub: "u1".into(),
                aud: None,
                iss: Some("https://auth.example.com".into()),
                exp: 4_102_444_800,
            },
            Claims {
                sub: "u1".into(),
                aud: Some("other.example.com".into()),
                iss: Some("https://auth.example.com".into()),
                exp: 4_102_444_800,
            },
            Claims {
                sub: "u1".into(),
                aud: Some("api.example.com".into()),
                iss: Some("https://evil.example.com".into()),
                exp: 4_102_444_800,
            },
            Claims {
                sub: "u1".into(),
                aud: Some("api.example.com".into()),
                iss: None,
                exp: 4_102_444_800,
            },
        ] {
            let token = jsonwebtoken::encode(&jsonwebtoken::Header::default(), &bad, &key).unwrap();
            assert!(decoder.decode::<Claims>(&token, &mut depot).await.is_err());
        }
    }
}
