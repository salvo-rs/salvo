use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, LazyLock};

use regex::Regex;

static SHORT_MODE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([^<>, ]*::)+").expect("valid short-mode regex"));

/// `NameRule` specifies how a component or operation name is derived.
#[derive(Default, Debug, Clone, Copy)]
pub enum NameRule {
    /// Auto generate name via the configured [`Namer`].
    #[default]
    Auto,
    /// Force the given base name (while still resolving generic parameters).
    Force(&'static str),
}

/// Per-document registry that maps OpenAPI component names to Rust types and
/// owns the configured [`Namer`].
///
/// Unlike a process-global singleton, each [`crate::Components`] / [`crate::OpenApi`]
/// document carries its own `NameRegistry`, allowing concurrent or differently
/// configured OpenAPI documents to coexist without lock contention or cross-talk.
#[derive(Clone)]
pub struct NameRegistry {
    namer: Arc<dyn Namer>,
    entries: BTreeMap<String, (TypeId, &'static str)>,
}

impl Default for NameRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for NameRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("NameRegistry")
            .field("entries", &self.entries)
            .finish()
    }
}

impl PartialEq for NameRegistry {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl NameRegistry {
    /// Create a new `NameRegistry` backed by the default [`FlexNamer`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            namer: Arc::new(FlexNamer::new()),
            entries: BTreeMap::new(),
        }
    }

    /// Create a new `NameRegistry` backed by the given [`Namer`].
    #[must_use]
    pub fn with_namer(namer: impl Namer) -> Self {
        Self {
            namer: Arc::new(namer),
            entries: BTreeMap::new(),
        }
    }

    /// Replace the active [`Namer`] and clear previously cached names.
    pub fn set_namer(&mut self, namer: impl Namer) {
        self.namer = Arc::new(namer);
        self.entries.clear();
    }

    /// Borrow the active [`Namer`].
    #[must_use]
    pub fn namer(&self) -> &dyn Namer {
        &*self.namer
    }

    /// Number of registered component/operation names in this registry.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no names have been registered yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up `(TypeId, type_name)` registered under `name`.
    #[must_use]
    pub fn type_info_by_name(&self, name: &str) -> Option<(TypeId, &'static str)> {
        self.entries.get(name).copied()
    }

    /// Look up a previously registered component name by Rust `type_name`.
    #[must_use]
    pub fn name_by_type_name(&self, type_name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(_, (_, registered_type_name))| *registered_type_name == type_name)
            .map(|(name, _)| name.as_str())
    }

    /// Explicitly register `(type_id, type_name)` under `name`.
    pub fn set_name_type_info(
        &mut self,
        name: String,
        type_id: TypeId,
        type_name: &'static str,
    ) -> Option<(TypeId, &'static str)> {
        self.entries.insert(name, (type_id, type_name))
    }

    /// Reconcile entries from `other` into `self`, returning `old_name -> new_name`
    /// for any `other` entries whose name had to be remapped due to a type-owner
    /// or schema-name collision.
    pub(crate) fn merge_with_renames(
        &mut self,
        other: &Self,
        existing_schema_names: &BTreeSet<String>,
        incoming_schema_names: &BTreeSet<String>,
    ) -> BTreeMap<String, String> {
        let mut renames = BTreeMap::new();
        for (name, owner) in &other.entries {
            if let Some((existing_name, _)) = self
                .entries
                .iter()
                .find(|(_, existing_owner)| *existing_owner == owner)
            {
                if existing_name != name && existing_schema_names.contains(existing_name) {
                    renames.insert(name.clone(), existing_name.clone());
                }
                continue;
            }
            if !self.entries.contains_key(name) && !existing_schema_names.contains(name) {
                self.entries.insert(name.clone(), *owner);
                continue;
            }
            let mut count = 2;
            let mut candidate = format!("{name}{count}");
            while self.entries.contains_key(&candidate)
                || existing_schema_names.contains(&candidate)
                || other.entries.contains_key(&candidate)
                || incoming_schema_names.contains(&candidate)
            {
                count += 1;
                candidate = format!("{name}{count}");
            }
            self.entries.insert(candidate.clone(), *owner);
            renames.insert(name.clone(), candidate);
        }
        renames
    }

    /// Assign (or return the already-assigned) name for `T`.
    pub fn assign_name<T: 'static>(&mut self, rule: NameRule) -> String {
        self.assign_name_for_type_id(TypeId::of::<T>(), std::any::type_name::<T>(), rule)
    }

    /// Assign (or return the already-assigned) name for `(type_id, type_name)`.
    pub fn assign_name_for_type_id(
        &mut self,
        type_id: TypeId,
        type_name: &'static str,
        rule: NameRule,
    ) -> String {
        if let Some((existing_name, _)) =
            self.entries
                .iter()
                .find(|(_, (exist_id, exist_type_name))| {
                    *exist_id == type_id && *exist_type_name == type_name
                })
        {
            return existing_name.clone();
        }
        let namer = self.namer.clone();
        let base = namer.assign_name(self, type_id, type_name, rule);
        // Re-check in case a custom namer inspected or populated nested types.
        if let Some((existing_name, _)) =
            self.entries
                .iter()
                .find(|(_, (exist_id, exist_type_name))| {
                    *exist_id == type_id && *exist_type_name == type_name
                })
        {
            return existing_name.clone();
        }
        let mut name = base.clone();
        let mut count = 1;
        while self.entries.contains_key(&name) {
            count += 1;
            name = format!("{base}{count}");
        }
        self.entries.insert(name.clone(), (type_id, type_name));
        name
    }

    /// Return the previously assigned name of `T`, if present.
    #[must_use]
    pub fn get_name<T: 'static>(&self) -> Option<&str> {
        let type_id = TypeId::of::<T>();
        let type_name = std::any::type_name::<T>();
        self.entries
            .iter()
            .find(|(_, (exist_id, exist_type_name))| {
                *exist_id == type_id && *exist_type_name == type_name
            })
            .map(|(name, _)| name.as_str())
    }

    /// Resolve generic type parameters in `type_name` to their registered names.
    ///
    /// For example, if `CityDTO` is registered as `City`, then:
    /// - `Response<CityDTO>` becomes `Response<City>`
    /// - `Vec<HashMap<String, CityDTO>>` becomes `Vec<HashMap<String, City>>`
    #[must_use]
    pub fn resolve_generic_names(&self, type_name: &str) -> String {
        if let Some(registered_name) = self.name_by_type_name(type_name) {
            return registered_name.to_owned();
        }

        let Some(generic_start) = type_name.find('<') else {
            return type_name.to_owned();
        };
        let Some(base_type) = type_name.get(..generic_start) else {
            return type_name.to_owned();
        };
        let Some(generic_part) = type_name.get(generic_start..) else {
            return type_name.to_owned();
        };

        let resolved_generic = self.resolve_generic_part(generic_part);
        format!("{base_type}{resolved_generic}")
    }

    fn resolve_generic_part(&self, generic_part: &str) -> String {
        if !generic_part.starts_with('<') || !generic_part.ends_with('>') {
            return generic_part.to_owned();
        }
        let Some(inner) = generic_part
            .strip_prefix('<')
            .and_then(|part| part.strip_suffix('>'))
        else {
            return generic_part.to_owned();
        };

        let params = split_generic_params(inner);
        let resolved_params: Vec<String> = params
            .into_iter()
            .map(|param| {
                let param = param.trim();
                if let Some(registered_name) = self.name_by_type_name(param) {
                    registered_name.to_owned()
                } else if param.contains('<') {
                    self.resolve_generic_names(param)
                } else {
                    short_type_name(param).to_owned()
                }
            })
            .collect();

        format!("<{}>", resolved_params.join(", "))
    }

    fn resolve_and_format_generic_part(&self, type_name: &str, short_mode: bool) -> String {
        let generic_part = type_generic_part(type_name);
        if generic_part.is_empty() {
            return generic_part;
        }

        let resolved = self.resolve_generic_part(&generic_part);
        if short_mode {
            SHORT_MODE_REGEX.replace_all(&resolved, "").into_owned()
        } else {
            resolved.replace("::", ".")
        }
    }
}

/// Split generic parameters at top-level commas, respecting nested angle brackets.
fn split_generic_params(s: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut depth = 0;
    let mut start = 0;

    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => {
                if let Some(param) = s.get(start..i) {
                    result.push(param);
                }
                start = i + 1;
            }
            _ => {}
        }
    }

    if start < s.len()
        && let Some(param) = s.get(start..)
    {
        result.push(param);
    }

    result
}

/// Extract the short name from a fully qualified type path.
fn short_type_name(type_name: &str) -> &str {
    type_name
        .rfind("::")
        .and_then(|pos| type_name.get(pos + 2..))
        .unwrap_or(type_name)
}

fn type_generic_part(type_name: &str) -> String {
    if let Some(pos) = type_name.find('<') {
        type_name.get(pos..).unwrap_or_default().to_owned()
    } else {
        String::new()
    }
}

/// Encode a concrete response type as an OpenAPI component key.
#[doc(hidden)]
#[must_use]
pub fn response_component_name<T: ?Sized>() -> String {
    let type_name = std::any::type_name::<T>();
    let mut name = String::with_capacity(type_name.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in type_name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-') {
            name.push(char::from(byte));
        } else {
            // Escape underscores too, so a literal `_3C` cannot alias an encoded `<`.
            name.push('_');
            name.push(char::from(HEX[usize::from(byte >> 4)]));
            name.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    name
}

/// Strategy trait for deriving OpenAPI component and operation names from Rust types.
pub trait Namer: Sync + Send + 'static {
    /// Compute the base name for `(type_id, type_name)` within `registry`.
    ///
    /// [`NameRegistry`] caches the returned name by `(type_id, type_name)` and
    /// appends numeric suffixes if two distinct types produce the same base name.
    fn assign_name(
        &self,
        registry: &NameRegistry,
        type_id: TypeId,
        type_name: &'static str,
        rule: NameRule,
    ) -> String;
}

/// Configurable default [`Namer`] supporting qualified or short type names and
/// custom generic delimiters.
#[derive(Default, Clone, Debug)]
pub struct FlexNamer {
    short_mode: bool,
    generic_delimiter: Option<(String, String)>,
}

impl FlexNamer {
    /// Create a new `FlexNamer`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable short mode (stripping module prefixes).
    #[must_use]
    pub fn short_mode(mut self, short_mode: bool) -> Self {
        self.short_mode = short_mode;
        self
    }

    /// Configure custom open/close delimiters for generic type arguments.
    #[must_use]
    pub fn generic_delimiter(mut self, open: impl Into<String>, close: impl Into<String>) -> Self {
        self.generic_delimiter = Some((open.into(), close.into()));
        self
    }
}

// Preserve legal names and let the registry disambiguate escaped collisions.
fn component_key(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('_');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    if encoded.is_empty() {
        encoded.push('_');
    }
    encoded
}

impl Namer for FlexNamer {
    fn assign_name(
        &self,
        registry: &NameRegistry,
        _type_id: TypeId,
        type_name: &'static str,
        rule: NameRule,
    ) -> String {
        let mut base = match rule {
            NameRule::Auto => {
                let resolved = registry.resolve_generic_names(type_name);
                if self.short_mode {
                    SHORT_MODE_REGEX.replace_all(&resolved, "").into_owned()
                } else {
                    resolved.replace("::", ".")
                }
            }
            NameRule::Force(force_name) => {
                let generic = registry.resolve_and_format_generic_part(type_name, self.short_mode);
                format!("{force_name}{generic}")
            }
        };
        if let Some((open, close)) = &self.generic_delimiter {
            base = base.replace('<', open).replace('>', close);
        }
        component_key(&base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erased_type_ids_keep_distinct_concrete_name_owners() {
        let mut registry = NameRegistry::new();
        let erased_id = TypeId::of::<()>();
        let left = registry.assign_name_for_type_id(
            erased_id,
            "endpoint::Number",
            NameRule::Force("Shared"),
        );
        let right = registry.assign_name_for_type_id(
            erased_id,
            "endpoint::Text",
            NameRule::Force("Shared"),
        );
        assert_ne!(left, right);
        assert_eq!(
            registry.type_info_by_name(&left),
            Some((erased_id, "endpoint::Number"))
        );
        assert_eq!(
            registry.type_info_by_name(&right),
            Some((erased_id, "endpoint::Text"))
        );
        assert_eq!(
            registry.assign_name_for_type_id(
                erased_id,
                "endpoint::Number",
                NameRule::Force("Changed")
            ),
            left
        );
        assert_eq!(
            registry.assign_name_for_type_id(erased_id, "endpoint::Text", NameRule::Auto),
            right
        );
        let unit = registry.assign_name::<()>(NameRule::Auto);
        assert_ne!(unit, left);
        assert_ne!(unit, right);
        assert_eq!(registry.get_name::<()>(), Some(unit.as_str()));
        assert_eq!(registry.len(), 3);
    }

    #[test]
    fn independent_registries_do_not_interfere_across_threads() {
        struct Left;
        struct Right;

        std::thread::scope(|scope| {
            let t1 = scope.spawn(|| {
                let mut reg = NameRegistry::with_namer(FlexNamer::new().short_mode(true));
                let l = reg.assign_name::<Left>(NameRule::Force("Shared"));
                let r = reg.assign_name::<Right>(NameRule::Force("Shared"));
                assert_eq!(l, "Shared");
                assert_eq!(r, "Shared2");
            });
            let t2 = scope.spawn(|| {
                let mut reg = NameRegistry::with_namer(FlexNamer::new().short_mode(false));
                let r = reg.assign_name::<Right>(NameRule::Force("Shared"));
                let l = reg.assign_name::<Left>(NameRule::Force("Shared"));
                assert_eq!(r, "Shared");
                assert_eq!(l, "Shared2");
            });
            t1.join().unwrap();
            t2.join().unwrap();
        });
    }

    #[test]
    fn test_name_and_generic_resolution() {
        let mut registry = NameRegistry::new();

        struct MyString;
        mod nest {
            pub(crate) struct MyString;
        }

        assert_eq!(
            registry.assign_name::<String>(NameRule::Auto),
            "alloc.string.String"
        );
        assert_eq!(
            registry.assign_name::<Vec<String>>(NameRule::Auto),
            "alloc.vec.Vec_3Calloc.string.String_3E"
        );

        let name = registry.assign_name::<MyString>(NameRule::Auto);
        assert!(name.contains("MyString") && !name.contains("nest"));
        let nested_name = registry.assign_name::<nest::MyString>(NameRule::Auto);
        assert!(nested_name.contains("nest") && nested_name.contains("MyString"));

        registry.set_name_type_info(
            "City".to_owned(),
            TypeId::of::<()>(),
            "test_module::CityDTO",
        );
        assert_eq!(
            registry.resolve_generic_names("Response<test_module::CityDTO>"),
            "Response<City>"
        );
        assert_eq!(
            registry.resolve_generic_names("Vec<HashMap<String, test_module::CityDTO>>"),
            "Vec<HashMap<String, City>>"
        );
        assert_eq!(
            NameRegistry::new().resolve_generic_names("Response<alloc::string::String>"),
            "Response<String>"
        );
    }

    #[test]
    fn test_short_type_name_and_split_generic_params() {
        assert_eq!(short_type_name("alloc::string::String"), "String");
        assert_eq!(short_type_name("std::collections::HashMap"), "HashMap");
        assert_eq!(short_type_name("MyType"), "MyType");

        assert_eq!(split_generic_params("A, B, C"), vec!["A", " B", " C"]);
        assert_eq!(
            split_generic_params("A<X, Y>, B, C<Z>"),
            vec!["A<X, Y>", " B", " C<Z>"]
        );
    }
}
