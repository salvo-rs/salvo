// port from https://github.com/fergus-hou/oidc_jwt_validator/blob/master/src/cache.rs

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsonwebtoken::Validation;
use jsonwebtoken::jwk::JwkSet;
use salvo_core::http::header::HeaderValue;

use super::{DecodingInfo, JwkSetFetch, current_time, decode_jwk};

/// Determines settings about updating the cached JWKS data.
/// The JWKS will be lazily revalidated every time validator validates a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePolicy {
    /// Time in Seconds to refresh the JWKS from the OIDC Provider
    /// Default: 1 second. An explicit zero has no fresh lifetime.
    pub max_age: Duration,
    /// The amount of time the stale JWKS data can be used while it is being revalidated.
    pub stale_while_revalidate: Option<Duration>,
    /// The amount of time the stale JWKS data should be valid for if we are unable to re-validate
    /// it from the URL. Defaults to 60 seconds. An explicit zero disables stale-on-error use.
    pub stale_if_error: Option<Duration>,
}

impl CachePolicy {
    /// Create a new cache policy from the header value of the Cache-Control header
    #[must_use]
    pub fn from_header_val(value: Option<&HeaderValue>) -> Self {
        Self::from_header_values(value)
    }

    /// Creates a policy from all Cache-Control field values in their received order.
    ///
    /// Repeated field lines are combined with commas before parsing, preserving
    /// quoted extension arguments and opaque bytes. No values yields the default policy.
    #[must_use]
    pub fn from_header_values<'a>(values: impl IntoIterator<Item = &'a HeaderValue>) -> Self {
        Self::from_response_values(values).0
    }

    pub(super) fn from_response_values<'a>(
        values: impl IntoIterator<Item = &'a HeaderValue>,
    ) -> (Self, CacheRestrictions) {
        let mut config = Self::default();
        let mut restrictions = CacheRestrictions::default();
        let mut values = values.into_iter();
        if let Some(first) = values.next() {
            if let Some(second) = values.next() {
                let mut combined = first.as_bytes().to_vec();
                for value in std::iter::once(second).chain(values) {
                    combined.push(b',');
                    combined.extend_from_slice(value.as_bytes());
                }
                restrictions = config.parse_bytes(&combined);
            } else {
                restrictions = config.parse_bytes(first.as_bytes());
            }
        }
        (config, restrictions)
    }

    fn parse_bytes(&mut self, value: &[u8]) -> CacheRestrictions {
        let mut restrictions = CacheRestrictions::default();
        // Upper bound for any cache directive (30 days). Without it, a malicious or
        // misconfigured IdP returning a huge `max-age` could overflow the downstream
        // `fetched + max_age` arithmetic (debug panic / release wrap) and pin a stale
        // JWKS indefinitely.
        const MAX_CACHE_AGE_SECS: u64 = 30 * 24 * 60 * 60;
        // RFC 9111 section 5.2: commas in quoted extension arguments are not
        // directive boundaries, and directive names are case insensitive. Work
        // on bytes so a legal opaque extension does not discard the whole field.
        let mut quoted = false;
        let mut escaped = false;
        let mut max_age_seen = false;
        for token in value.split(|byte| {
            if escaped {
                escaped = false;
                return false;
            }
            if quoted && *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                quoted = !quoted;
            }
            *byte == b',' && !quoted
        }) {
            let equal = token.iter().position(|byte| *byte == b'=');
            let key = token[..equal.unwrap_or(token.len())].trim_ascii();
            if key.eq_ignore_ascii_case(b"no-cache") {
                restrictions.revalidate = true;
            }
            if key.eq_ignore_ascii_case(b"no-store") {
                restrictions.no_store = true;
            }
            if key.eq_ignore_ascii_case(b"must-revalidate") {
                restrictions.must_revalidate = true;
            }
            let Some(equal) = equal else {
                continue;
            };
            let Some(secs) = delta_seconds(token[equal + 1..].trim_ascii()) else {
                continue;
            };
            // Modify the default config based on the values that matter.
            // Any values here would be more permissive than the default behavior.
            if key.eq_ignore_ascii_case(b"max-age") {
                if max_age_seen {
                    continue;
                }
                max_age_seen = true;
                // Freshness and refresh rate limiting are separate policies.
                self.max_age = Duration::from_secs(secs.min(MAX_CACHE_AGE_SECS));
            } else if key.eq_ignore_ascii_case(b"stale-while-revalidate") {
                self.stale_while_revalidate =
                    Some(Duration::from_secs(secs.min(MAX_CACHE_AGE_SECS)));
            } else if key.eq_ignore_ascii_case(b"stale-if-error") {
                self.stale_if_error = Some(Duration::from_secs(secs.min(MAX_CACHE_AGE_SECS)));
            }
        }
        if restrictions.revalidate || restrictions.no_store {
            self.max_age = Duration::ZERO;
        }
        if restrictions.revalidate || restrictions.no_store || restrictions.must_revalidate {
            self.stale_while_revalidate = None;
            self.stale_if_error = None;
        }
        restrictions
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct CacheRestrictions {
    pub(super) revalidate: bool,
    pub(super) no_store: bool,
    pub(super) must_revalidate: bool,
}

#[derive(Debug)]
struct ResidentAge {
    initial: Duration,
    received: Instant,
}
impl ResidentAge {
    fn at(&self, now: Instant) -> Duration {
        self.initial
            .saturating_add(now.saturating_duration_since(self.received))
    }
}

fn delta_seconds(value: &[u8]) -> Option<u64> {
    let quoted = value.first() == Some(&b'"');
    let value = if quoted {
        value.strip_prefix(b"\"")?.strip_suffix(b"\"")?
    } else {
        value
    };
    let mut bytes = value.iter().copied();
    let mut result = 0u64;
    let mut digits = 0;
    while let Some(byte) = bytes.next() {
        let byte = if quoted && byte == b'\\' {
            bytes.next()?
        } else {
            byte
        };
        if !byte.is_ascii_digit() {
            return None;
        }
        result = result
            .checked_mul(10)?
            .checked_add(u64::from(byte - b'0'))?;
        digits += 1;
    }
    (digits != 0).then_some(result)
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            max_age: Duration::from_secs(1),
            stale_while_revalidate: Some(Duration::from_secs(1)),
            stale_if_error: Some(Duration::from_secs(60)),
        }
    }
}

/// The update action of cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// We checked the JWKS uri and it was the same as the last time we refreshed it so no action
    /// was taken
    NoUpdate,
    /// We checked the JWKS uri and it was different so we updated our local cache
    JwksUpdate,
    /// The JWKS Uri responded with a different cache-control header
    CacheUpdate(CachePolicy),
    /// The JWKS Uri responded with a different cache-control header and the JWKS was updated
    JwksAndCacheUpdate(CachePolicy),
}

const NEGATIVE_KID_CAPACITY: usize = 256;
const NEGATIVE_KID_MAX_LEN: usize = 256;
pub(super) const MAX_OIDC_JWKS_KEYS: usize = 256;

#[derive(Debug, Default)]
struct NegativeKidCache {
    entries: VecDeque<(String, Instant)>,
}

impl NegativeKidCache {
    fn contains_and_touch(&mut self, kid: &str, now: Instant) -> bool {
        if kid.len() > NEGATIVE_KID_MAX_LEN {
            return false;
        }
        let Some(pos) = self.entries.iter().position(|(cached, _)| cached == kid) else {
            return false;
        };
        let Some(entry) = self.entries.remove(pos) else {
            return false;
        };
        if now >= entry.1 {
            return false;
        }
        self.entries.push_back(entry);
        true
    }

    fn insert(&mut self, kid: &str, ttl: Duration, now: Instant) {
        if ttl.is_zero() || kid.len() > NEGATIVE_KID_MAX_LEN {
            return;
        }
        self.entries.retain(|(cached, exp)| *exp > now && cached != kid);
        if self.entries.len() >= NEGATIVE_KID_CAPACITY {
            self.entries.pop_front();
        }
        if let Some(expires_at) = now.checked_add(ttl) {
            self.entries.push_back((kid.to_owned(), expires_at));
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Helper struct for determining when our cache needs to be re-validated
/// Utilizes atomics to prevent write-locking as much as possible
#[derive(Debug)]
pub struct CacheState {
    last_update: AtomicU64,
    resident_age: Mutex<ResidentAge>,
    is_revalidating: AtomicBool,
    is_error: AtomicBool,
    last_revalidation: Mutex<Option<Instant>>,
    last_miss_revalidation: Mutex<Option<Instant>>,
    negative_kids: Mutex<NegativeKidCache>,
}

impl CacheState {
    /// Create a new `CacheState`
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_update: AtomicU64::new(current_time()),
            resident_age: Mutex::new(ResidentAge {
                initial: Duration::ZERO,
                received: Instant::now(),
            }),
            is_revalidating: AtomicBool::new(false),
            is_error: AtomicBool::new(false),
            last_revalidation: Mutex::new(None),
            last_miss_revalidation: Mutex::new(None),
            negative_kids: Mutex::new(NegativeKidCache::default()),
        }
    }
    /// Check is the cache is error
    pub fn is_error(&self) -> bool {
        self.is_error.load(Ordering::SeqCst)
    }
    /// Set the cache is error
    pub fn set_is_error(&self, value: bool) {
        self.is_error.store(value, Ordering::SeqCst);
    }

    /// Get the cache last updated timestamp
    pub fn last_update(&self) -> u64 {
        self.last_update.load(Ordering::SeqCst)
    }
    /// Set the cache last updated timestamp
    pub fn set_last_update(&self, timestamp: u64) {
        self.last_update.store(timestamp, Ordering::SeqCst);
        *self.resident_age.lock().unwrap_or_else(|p| p.into_inner()) = ResidentAge {
            initial: Duration::from_secs(current_time().saturating_sub(timestamp)),
            received: Instant::now(),
        };
    }

    pub(super) fn set_response_age(&self, initial: Duration) {
        self.last_update.store(
            current_time().saturating_sub(initial.as_secs()),
            Ordering::SeqCst,
        );
        *self.resident_age.lock().unwrap_or_else(|p| p.into_inner()) = ResidentAge {
            initial,
            received: Instant::now(),
        };
    }

    pub(super) fn age(&self) -> Duration {
        self.resident_age
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .at(Instant::now())
    }

    /// Check if the cache is revalidating
    pub fn is_revalidating(&self) -> bool {
        self.is_revalidating.load(Ordering::Acquire)
    }
    /// Try to mark the cache as revalidating.
    pub fn begin_revalidation(&self) -> bool {
        self.is_revalidating
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn begin_revalidation_after(&self, interval: Duration) -> bool {
        let mut last = self
            .last_revalidation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|last| last.elapsed() < interval) || !self.begin_revalidation() {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    pub(super) fn begin_miss_revalidation_after(&self, interval: Duration) -> bool {
        let mut last = self
            .last_miss_revalidation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|last| last.elapsed() < interval) || !self.begin_revalidation() {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    /// Mark the cache as no longer revalidating.
    pub fn finish_revalidation(&self) {
        let mut last = self
            .last_revalidation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some() {
            // Start the cooldown after the attempt, including failed attempts,
            // so a slow or failing provider cannot be polled without a break.
            *last = Some(Instant::now());
        }
        self.is_revalidating.store(false, Ordering::Release);
    }

    pub(super) fn finish_miss_revalidation(&self) {
        let mut last = self
            .last_miss_revalidation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some() {
            *last = Some(Instant::now());
        }
        self.is_revalidating.store(false, Ordering::Release);
    }

    pub(super) fn is_negative_kid(&self, kid: &str, now: Instant) -> bool {
        self.negative_kids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_and_touch(kid, now)
    }

    pub(super) fn record_negative_kid(&self, kid: &str, ttl: Duration, now: Instant) {
        self.negative_kids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(kid, ttl, now);
    }

    pub(super) fn clear_negative_kids(&self) {
        self.negative_kids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl Default for CacheState {
    fn default() -> Self {
        Self::new()
    }
}

/// Helper Struct for storing
#[derive(Debug)]
pub struct JwkSetStore {
    // Mutating this independently of decoding_map could retain revoked keys.
    pub(super) jwks: JwkSet,
    decoding_map: HashMap<String, Arc<DecodingInfo>>,
    /// The cache policy for this store
    pub cache_policy: CachePolicy,
    pub(super) restrictions: CacheRestrictions,
    validation: Validation,
    allow_symmetric_jwks: bool,
}

impl JwkSetStore {
    /// Create a new `JwkSetStore`
    #[must_use]
    pub fn new(jwks: JwkSet, cache_policy: CachePolicy, validation: Validation) -> Self {
        let mut store = Self {
            jwks: JwkSet { keys: Vec::new() },
            decoding_map: HashMap::new(),
            cache_policy,
            restrictions: CacheRestrictions::default(),
            validation,
            allow_symmetric_jwks: false,
        };
        store.update_jwks(jwks);
        store
    }

    /// Allow symmetric (`kty: "oct"` / HS*) JWKs from this JWKS endpoint.
    ///
    /// **Disabled by default.** OIDC JWKS endpoints normally publish only
    /// asymmetric public keys (RSA / EC / OKP); accepting symmetric keys
    /// widens the trust surface because a leaked or substituted secret
    /// would let an attacker mint tokens the decoder accepts. Enable this
    /// only when the issuer is known to publish HS* keys and is trusted to
    /// keep them secret.
    #[must_use]
    pub fn with_allow_symmetric_jwks(mut self, allow: bool) -> Self {
        self.allow_symmetric_jwks = allow;
        self.update_jwks(self.jwks.clone());
        self
    }

    /// Returns the currently indexed JWKS. Use [`Self::update_jwks`] to replace it.
    #[must_use]
    pub fn jwks(&self) -> &JwkSet {
        &self.jwks
    }

    pub(super) fn validation_policy(&self) -> (Validation, bool) {
        (self.validation.clone(), self.allow_symmetric_jwks)
    }

    pub(super) fn build_decoding_map(
        jwks: &JwkSet,
        validation: &Validation,
        allow_symmetric: bool,
    ) -> HashMap<String, Arc<DecodingInfo>> {
        if jwks.keys.len() > MAX_OIDC_JWKS_KEYS {
            tracing::warn!(
                total_keys = jwks.keys.len(),
                max_keys = MAX_OIDC_JWKS_KEYS,
                "OIDC JWKS exceeds maximum key count; indexing only the first {MAX_OIDC_JWKS_KEYS} keys"
            );
        }
        let mut map = HashMap::with_capacity(jwks.keys.len().min(MAX_OIDC_JWKS_KEYS));
        for key in jwks
            .keys
            .iter()
            .take(MAX_OIDC_JWKS_KEYS)
            .filter_map(|i| decode_jwk(i, validation, allow_symmetric).ok())
        {
            map.insert(key.0, Arc::new(key.1));
        }
        map
    }

    pub(super) fn decode_transient_key(
        jwks: &JwkSet,
        kid: &str,
        validation: &Validation,
        allow_symmetric: bool,
    ) -> Option<Arc<DecodingInfo>> {
        jwks.keys
            .iter()
            .take(MAX_OIDC_JWKS_KEYS)
            .filter_map(|jwk| decode_jwk(jwk, validation, allow_symmetric).ok())
            .rfind(|(id, _)| id == kid)
            .map(|(_, info)| Arc::new(info))
    }

    /// Replaces the JWKS and rebuilds its decoding index using this store's policy.
    pub fn update_jwks(&mut self, new_jwks: JwkSet) {
        self.decoding_map =
            Self::build_decoding_map(&new_jwks, &self.validation, self.allow_symmetric_jwks);
        self.jwks = new_jwks;
    }

    /// Get the DecodingInfo for a given kid
    #[must_use]
    pub fn get_key(&self, kid: &str) -> Option<Arc<DecodingInfo>> {
        self.decoding_map.get(kid).cloned()
    }

    pub(crate) fn apply_prepared_fetch(
        &mut self,
        fetch: JwkSetFetch,
        predecoded: Option<HashMap<String, Arc<DecodingInfo>>>,
    ) -> UpdateAction {
        tracing::debug!("Applying decoded JWKS");
        let time = Instant::now();
        self.restrictions = fetch.restrictions;
        let new_jwks = if fetch.restrictions.no_store {
            JwkSet { keys: Vec::new() }
        } else {
            fetch.jwks
        };
        let cache_policy = fetch.cache_policy.unwrap_or(self.cache_policy);
        let apply_jwks = |store: &mut Self, new_jwks: JwkSet, predecoded| {
            if let Some(map) = predecoded {
                store.decoding_map = map;
                store.jwks = new_jwks;
            } else {
                store.update_jwks(new_jwks);
            }
        };
        let result = match (self.jwks == new_jwks, self.cache_policy == cache_policy) {
            (true, true) => {
                tracing::debug!("JWKS Content has not changed since last update");
                UpdateAction::NoUpdate
            }
            (false, true) => {
                tracing::info!("JWKS Content has changed since last update");
                apply_jwks(self, new_jwks, predecoded);
                UpdateAction::JwksUpdate
            }
            (true, false) => {
                self.cache_policy = cache_policy;
                UpdateAction::CacheUpdate(cache_policy)
            }
            (false, false) => {
                tracing::info!(
                    "cache-control header and JWKS content has changed since last update"
                );
                apply_jwks(self, new_jwks, predecoded);
                self.cache_policy = cache_policy;
                UpdateAction::JwksAndCacheUpdate(cache_policy)
            }
        };
        let elapsed = time.elapsed();
        tracing::debug!("Applied JWKS cache update in {:#?}", elapsed);
        result
    }

    #[cfg(test)]
    pub(crate) fn update_fetch(&mut self, fetch: JwkSetFetch) -> UpdateAction {
        self.apply_prepared_fetch(fetch, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_residence_adds_to_the_corrected_initial_age() {
        let start = Instant::now();
        let age = ResidentAge {
            initial: Duration::from_secs(7),
            received: start,
        };
        assert_eq!(
            age.at(start + Duration::from_secs(20)),
            Duration::from_secs(27)
        );
        // A wall-clock adjustment is not an input to residency accounting.
        assert_eq!(age.at(start), Duration::from_secs(7));
    }

    #[test]
    fn restrictive_directives_win_regardless_of_order_and_field_splitting() {
        for directive in ["no-cache", "no-store", "must-revalidate"] {
            for fields in [
                vec![
                    HeaderValue::from_static(
                        "max-age=10, stale-while-revalidate=40, stale-if-error=50",
                    ),
                    HeaderValue::from_str(directive).unwrap(),
                ],
                vec![
                    HeaderValue::from_str(directive).unwrap(),
                    HeaderValue::from_static(
                        "max-age=10, stale-while-revalidate=40, stale-if-error=50",
                    ),
                ],
            ] {
                let (policy, restrictions) = CachePolicy::from_response_values(&fields);
                assert_eq!(policy.stale_while_revalidate, None, "{directive}");
                assert_eq!(policy.stale_if_error, None, "{directive}");
                assert_eq!(
                    policy.max_age,
                    if directive == "must-revalidate" {
                        Duration::from_secs(10)
                    } else {
                        Duration::ZERO
                    }
                );
                assert_eq!(restrictions.no_store, directive == "no-store");
            }
        }
    }

    #[test]
    fn test_cache_policy_default() {
        let policy = CachePolicy::default();
        assert_eq!(policy.max_age, Duration::from_secs(1));
        assert_eq!(policy.stale_while_revalidate, Some(Duration::from_secs(1)));
        assert_eq!(policy.stale_if_error, Some(Duration::from_secs(60)));
    }

    #[test]
    fn test_cache_policy_from_header_val_max_age() {
        let header_value = HeaderValue::from_static("max-age=3600");
        let policy = CachePolicy::from_header_val(Some(&header_value));
        assert_eq!(policy.max_age, Duration::from_secs(3600));
        assert_eq!(policy.stale_while_revalidate, Some(Duration::from_secs(1)));
        assert_eq!(policy.stale_if_error, Some(Duration::from_secs(60)));
    }

    #[test]
    fn test_cache_policy_from_header_val_stale_while_revalidate() {
        let header_value = HeaderValue::from_static("max-age=3600, stale-while-revalidate=60");
        let policy = CachePolicy::from_header_val(Some(&header_value));
        assert_eq!(policy.max_age, Duration::from_secs(3600));
        assert_eq!(policy.stale_while_revalidate, Some(Duration::from_secs(60)));
        assert_eq!(policy.stale_if_error, Some(Duration::from_secs(60)));
    }

    #[test]
    fn test_cache_policy_from_header_val_stale_if_error() {
        let header_value = HeaderValue::from_static("max-age=3600, stale-if-error=120");
        let policy = CachePolicy::from_header_val(Some(&header_value));
        assert_eq!(policy.max_age, Duration::from_secs(3600));
        assert_eq!(policy.stale_while_revalidate, Some(Duration::from_secs(1)));
        assert_eq!(policy.stale_if_error, Some(Duration::from_secs(120)));
    }

    #[test]
    fn test_cache_policy_from_header_val_all() {
        let header_value =
            HeaderValue::from_static("max-age=3600, stale-while-revalidate=60, stale-if-error=120");
        let policy = CachePolicy::from_header_val(Some(&header_value));
        assert_eq!(policy.max_age, Duration::from_secs(3600));
        assert_eq!(policy.stale_while_revalidate, Some(Duration::from_secs(60)));
        assert_eq!(policy.stale_if_error, Some(Duration::from_secs(120)));
    }

    #[test]
    fn test_cache_policy_from_header_val_none() {
        let policy = CachePolicy::from_header_val(None);
        assert_eq!(policy, CachePolicy::default());
    }

    #[test]
    fn test_cache_policy_from_header_val_invalid() {
        let header_value = HeaderValue::from_static("invalid-directive");
        let policy = CachePolicy::from_header_val(Some(&header_value));
        assert_eq!(policy, CachePolicy::default());
    }

    #[test]
    fn test_cache_state_revalidation_claim_is_atomic() {
        let state = CacheState::new();

        assert!(state.begin_revalidation());
        assert!(state.is_revalidating());
        assert!(!state.begin_revalidation());

        state.finish_revalidation();
        assert!(!state.is_revalidating());
        assert!(state.begin_revalidation());
    }

    #[test]
    fn revalidation_cooldown_is_shared_and_expires() {
        let state = Arc::new(CacheState::new());
        let clone = Arc::clone(&state);
        let interval = Duration::from_secs(1);
        assert!(state.begin_revalidation_after(interval));
        assert!(!clone.begin_revalidation_after(interval));
        state.finish_revalidation();
        assert!(!clone.begin_revalidation_after(interval));

        *state.last_revalidation.lock().unwrap() = Some(Instant::now() - interval);
        assert!(clone.begin_revalidation_after(interval));
    }

    #[test]
    fn build_decoding_map_caps_indexed_jwks_at_max_keys() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use jsonwebtoken::jwk::{AlgorithmParameters, CommonParameters, Jwk, OctetKeyParameters};

        let make_oct = |idx: usize| Jwk {
            common: CommonParameters {
                key_id: Some(format!("kid-{idx}")),
                ..CommonParameters::default()
            },
            algorithm: AlgorithmParameters::OctetKey(OctetKeyParameters {
                key_type: jsonwebtoken::jwk::OctetKeyType::Octet,
                value: URL_SAFE_NO_PAD.encode(format!("secret-material-for-key-{idx:04}")),
            }),
        };

        let keys = (0..(MAX_OIDC_JWKS_KEYS + 40)).map(make_oct).collect();
        let jwks = JwkSet { keys };
        let store = JwkSetStore::new(jwks, CachePolicy::default(), Validation::default())
            .with_allow_symmetric_jwks(true);

        assert!(store.get_key("kid-0").is_some());
        assert!(
            store
                .get_key(&format!("kid-{}", MAX_OIDC_JWKS_KEYS - 1))
                .is_some()
        );
        assert!(
            store
                .get_key(&format!("kid-{MAX_OIDC_JWKS_KEYS}"))
                .is_none()
        );
    }
}
