use std::borrow::Cow;
use std::str::FromStr;
use std::vec;

use crate::extract::RenameRule;

/// Source for a field.
#[derive(Eq, PartialEq, Copy, Clone, Debug)]
#[non_exhaustive]
pub enum SourceFrom {
    /// The field will be extracted from url param.
    Param,
    /// The field will be extracted from url query.
    Query,
    /// The field will be extracted from http header.
    Header,
    /// The field will be extracted from http cookie.
    #[cfg(feature = "cookie")]
    Cookie,
    /// The field will be extracted from http payload.
    Body,
    /// The field will be extracted from depot.
    Depot,
}

impl FromStr for SourceFrom {
    type Err = crate::Error;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "param" => Ok(Self::Param),
            "query" => Ok(Self::Query),
            "header" => Ok(Self::Header),
            #[cfg(feature = "cookie")]
            "cookie" => Ok(Self::Cookie),
            "body" => Ok(Self::Body),
            "depot" => Ok(Self::Depot),
            _ => Err(crate::Error::Other(
                format!("invalid source from `{input}`").into(),
            )),
        }
    }
}

/// Parser for a source.
///
/// This parser is used to parse field data, not the request mime type.
/// For example, if request is posted as form, but the field is string as json format, it can be
/// parsed as json.
#[derive(Eq, PartialEq, Copy, Clone, Debug)]
#[non_exhaustive]
pub enum SourceParser {
    /// MultiMap parser.
    MultiMap,
    /// Json parser.
    Json,
    /// Url or Header parser.
    Flat,
    /// Smart parser.
    Smart,
}

impl FromStr for SourceParser {
    type Err = crate::Error;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "multimap" => Ok(Self::MultiMap),
            "json" => Ok(Self::Json),
            "smart" => Ok(Self::Smart),
            _ => Err(crate::Error::Other("invalid source format".into())),
        }
    }
}

/// Struct's metadata information.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Metadata {
    /// The name of this type.
    pub name: &'static str,
    /// Default sources of all fields.
    pub default_sources: Vec<Source>,
    /// Whether this struct permits inheriting an outer container's `default_sources` when
    /// flattened via `#[salvo(extract(flatten(inherit)))]` and `self.default_sources` is empty.
    ///
    /// Defaults to `true` so an explicit `flatten(inherit)` on an enclosing field can propagate
    /// defaults unless this struct opts out via `#[salvo(extract(no_inherit))]` (or
    /// `#[salvo(extract(inherit_default_sources = false))]`). Plain `#[salvo(extract(flatten))]`
    /// fields do not propagate parent `default_sources` by default.
    pub inherit_default_sources: bool,
    /// Fields of this type.
    pub fields: Vec<Field>,
    /// Rename rule for all fields of this type.
    pub rename_all: Option<RenameRule>,
    /// Rename rule for all fields of this type defined by serde.
    pub serde_rename_all: Option<RenameRule>,
    /// Whether serde supplies defaults for omitted fields (`#[serde(default)]` on the struct).
    pub serde_default: bool,
    /// Reject unconsumed keys in map-like request sources (`#[serde(deny_unknown_fields)]`).
    pub deny_unknown_fields: bool,
}

impl Default for Metadata {
    fn default() -> Self {
        Self::new("")
    }
}

impl Metadata {
    /// Create a new metadata object.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            default_sources: vec![],
            inherit_default_sources: true,
            fields: vec![],
            rename_all: None,
            serde_rename_all: None,
            serde_default: false,
            deny_unknown_fields: false,
        }
    }

    /// Sets the default sources list to a new value.
    #[must_use]
    pub fn default_sources(mut self, default_sources: Vec<Source>) -> Self {
        self.default_sources = default_sources;
        self
    }

    /// set all fields list to a new value.
    #[must_use]
    pub fn fields(mut self, fields: Vec<Field>) -> Self {
        self.fields = fields;
        self
    }

    /// Add a default source to default sources list.
    #[must_use]
    pub fn add_default_source(mut self, source: Source) -> Self {
        self.default_sources.push(source);
        self
    }

    /// Add a field to the fields list.
    #[must_use]
    pub fn add_field(mut self, field: Field) -> Self {
        self.fields.push(field);
        self
    }

    /// Rule for rename all fields of type.
    #[must_use]
    pub fn rename_all(mut self, rename_all: impl Into<Option<RenameRule>>) -> Self {
        self.rename_all = rename_all.into();
        self
    }

    /// Rule for rename all fields of type defined by serde.
    #[must_use]
    pub fn serde_rename_all(mut self, serde_rename_all: impl Into<Option<RenameRule>>) -> Self {
        self.serde_rename_all = serde_rename_all.into();
        self
    }

    /// Configure whether container-level `#[serde(default)]` supplies omitted fields.
    #[must_use]
    pub const fn serde_default(mut self, serde_default: bool) -> Self {
        self.serde_default = serde_default;
        self
    }

    /// Configure whether unconsumed keys in map-like request sources should be rejected.
    #[must_use]
    pub const fn deny_unknown_fields(mut self, deny_unknown_fields: bool) -> Self {
        self.deny_unknown_fields = deny_unknown_fields;
        self
    }

    /// Configure whether this container inherits an enclosing struct's `default_sources` when
    /// flattened with `self.default_sources` empty.
    #[must_use]
    pub const fn inherit_default_sources(mut self, inherit_default_sources: bool) -> Self {
        self.inherit_default_sources = inherit_default_sources;
        self
    }

    /// Return the effective default sources for this container, falling back to
    /// `inherited_defaults` when `self.default_sources` is empty and
    /// `self.inherit_default_sources` is `true` (e.g. on flattened child extractors).
    #[must_use]
    pub fn effective_default_sources<'a>(
        &'a self,
        inherited_defaults: &'a [Source],
    ) -> &'a [Source] {
        if !self.default_sources.is_empty() {
            self.default_sources.as_slice()
        } else if self.inherit_default_sources {
            inherited_defaults
        } else {
            &[]
        }
    }

    /// Return the default sources propagated from this container into a flattened `field`
    /// (`&[]` when `field.inherit_default_sources` is `false`, otherwise
    /// [`Self::effective_default_sources`]).
    #[must_use]
    pub fn flattened_field_defaults<'a>(
        &'a self,
        field: &Field,
        inherited_defaults: &'a [Source],
    ) -> &'a [Source] {
        if field.inherit_default_sources {
            self.effective_default_sources(inherited_defaults)
        } else {
            &[]
        }
    }

    /// Return the effective extraction sources for `field`, using `field.sources` when explicitly
    /// specified and falling back to [`Self::effective_default_sources`].
    #[must_use]
    pub fn effective_sources<'a>(
        &'a self,
        field: &'a Field,
        inherited_defaults: &'a [Source],
    ) -> &'a [Source] {
        if !field.sources.is_empty() {
            field.sources.as_slice()
        } else {
            self.effective_default_sources(inherited_defaults)
        }
    }

    /// Return the effective extraction sources for `field` without outer container inheritance.
    #[must_use]
    pub fn field_sources<'a>(&'a self, field: &'a Field) -> &'a [Source] {
        self.effective_sources(field, &[])
    }

    /// Return the effective wire name for `field`, applying Salvo and Serde rename rules in
    /// runtime precedence order:
    /// `field.rename` > `field.serde_rename` > `self.rename_all` > `self.serde_rename_all` >
    /// `field.decl_name`.
    #[must_use]
    pub fn effective_field_name<'a>(&'a self, field: &'a Field) -> Cow<'a, str> {
        if let Some(rename) = field.rename {
            Cow::Borrowed(rename)
        } else if let Some(serde_rename) = field.serde_rename {
            Cow::Borrowed(serde_rename)
        } else if let Some(rename_all) = self.rename_all {
            rename_all.apply_to_field(field.decl_name)
        } else if let Some(serde_rename_all) = self.serde_rename_all {
            serde_rename_all.apply_to_field(field.decl_name)
        } else {
            Cow::Borrowed(field.decl_name)
        }
    }

    /// Return `true` when `field` is logically required at deserialization time (not `Option<T>`,
    /// not field-level `#[serde(default)]`, and not container-level `#[serde(default)]`).
    #[must_use]
    pub const fn is_field_required(&self, field: &Field) -> bool {
        !field.is_optional && !field.has_default && !field.defaulted && !self.serde_default
    }

    /// Check whether every field in this metadata comes solely from a JSON body without
    /// Salvo-specific renames, aliases, delimiters, or flattened sub-extractors.
    pub(crate) fn is_pure_json_body(&self) -> bool {
        if self.rename_all.is_some() || self.fields.is_empty() {
            return false;
        }
        self.fields.iter().all(|field| {
            if field.flatten
                || field.defaulted
                || field.value_delimiter.is_some()
                || field.rename.is_some()
                || !field.aliases.is_empty()
            {
                return false;
            }
            let sources = if !field.sources.is_empty() {
                &field.sources
            } else {
                &self.default_sources
            };
            !sources.is_empty()
                && sources.iter().all(|source| {
                    source.from == SourceFrom::Body
                        && matches!(source.parser, SourceParser::Json | SourceParser::Smart)
                })
        })
    }

    pub(crate) fn has_deny_unknown_fields(&self) -> bool {
        self.deny_unknown_fields
            || self.fields.iter().any(|field| {
                field.flatten && field.metadata.is_some_and(Self::has_deny_unknown_fields)
            })
    }

    /// Return `true` when this metadata (or any flattened child) defines at least one leaf field.
    #[must_use]
    pub fn has_leaf_fields(&self) -> bool {
        self.fields.iter().any(|field| {
            if field.flatten {
                field.metadata.is_some_and(Self::has_leaf_fields)
            } else {
                true
            }
        })
    }

    /// Check is this type has body required.
    pub(crate) fn has_body_required(&self) -> bool {
        self.has_body_required_with_deny(false, &[])
    }

    fn has_body_required_with_deny(
        &self,
        inherited_deny: bool,
        inherited_defaults: &[Source],
    ) -> bool {
        let active_deny = inherited_deny || self.deny_unknown_fields;
        let defaults = self.effective_default_sources(inherited_defaults);
        if active_deny
            && !self.has_leaf_fields()
            && defaults
                .iter()
                .any(|source| source.from == SourceFrom::Body)
        {
            return true;
        }
        self.fields.iter().any(|field| {
            if field.flatten {
                let child_defaults = self.flattened_field_defaults(field, inherited_defaults);
                field.metadata.is_some_and(|child| {
                    child.has_body_required_with_deny(active_deny, child_defaults)
                })
            } else {
                self.effective_sources(field, inherited_defaults)
                    .iter()
                    .any(|source| source.from == SourceFrom::Body)
            }
        })
    }
}

/// Information about struct field.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Field {
    /// Separator between serialized sequence elements, before query decoding.
    pub value_delimiter: Option<char>,
    /// The field's declared name in the struct definition.
    pub decl_name: &'static str,
    /// Whether the field is flattened; this field will be extracted from the request.
    pub flatten: bool,
    /// Whether this flattened field propagates the parent container's `default_sources` into
    /// the child struct when the child defines no `default_sources` of its own.
    ///
    /// Defaults to `false` (`no_inherit`) so unannotated fields on flattened sub-structs are not
    /// exposed to parent `from = "body"` mass assignment unless explicitly opted into via
    /// `#[salvo(extract(flatten(inherit)))]`.
    pub inherit_default_sources: bool,
    /// Whether serde supplies a default when this tuple field is absent.
    pub defaulted: bool,
    /// Whether `#[serde(default)]` supplies a default when this field is omitted.
    pub has_default: bool,
    /// Whether the field's Rust type is `Option<T>`.
    pub is_optional: bool,
    /// Field sources.
    pub sources: Vec<Source>,
    /// Field aliases.
    pub aliases: Vec<&'static str>,
    /// Field rename defined by `#[derive(salvo(extract(rename="")))]`.
    pub rename: Option<&'static str>,
    /// Field rename defined by `#[derive(serde(rename=""))]`.
    pub serde_rename: Option<&'static str>,
    /// Field metadata, this is used for nested extractible types.
    pub metadata: Option<&'static Metadata>,
}
impl Field {
    /// Create a new field with the given name.
    #[must_use]
    pub fn new(decl_name: &'static str) -> Self {
        Self::with_sources(decl_name, vec![])
    }

    /// Create a new field with the given name and sources.
    #[must_use]
    pub fn with_sources(decl_name: &'static str, sources: Vec<Source>) -> Self {
        Self {
            value_delimiter: None,
            decl_name,
            flatten: false,
            inherit_default_sources: false,
            defaulted: false,
            has_default: false,
            is_optional: false,
            sources,
            aliases: vec![],
            rename: None,
            serde_rename: None,
            metadata: None,
        }
    }

    /// Set the separator used for a serialized sequence of field values.
    #[must_use]
    pub fn value_delimiter(mut self, delimiter: Option<char>) -> Self {
        self.value_delimiter = delimiter;
        self
    }

    /// Sets the flatten to the given value.
    #[must_use]
    pub fn flatten(mut self, flatten: bool) -> Self {
        self.flatten = flatten;
        self
    }

    /// Sets whether a flattened field propagates this container's `default_sources` into the
    /// child struct.
    #[must_use]
    pub const fn inherit_default_sources(mut self, inherit_default_sources: bool) -> Self {
        self.inherit_default_sources = inherit_default_sources;
        self
    }

    /// Set whether an absent tuple field should use its serde default.
    #[must_use]
    pub fn defaulted(mut self, defaulted: bool) -> Self {
        self.defaulted = defaulted;
        self
    }

    /// Set whether `#[serde(default)]` supplies a value when this field is omitted.
    #[must_use]
    pub const fn has_default(mut self, has_default: bool) -> Self {
        self.has_default = has_default;
        self
    }

    /// Set whether this field's Rust type is `Option<T>`.
    #[must_use]
    pub const fn is_optional(mut self, is_optional: bool) -> Self {
        self.is_optional = is_optional;
        self
    }

    /// Sets the metadata to the field type.
    #[must_use]
    pub fn metadata(mut self, metadata: &'static Metadata) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Add a source to sources list.
    #[must_use]
    pub fn add_source(mut self, source: Source) -> Self {
        self.sources.push(source);
        self
    }

    /// Sets the aliases list to a new value.
    #[must_use]
    pub fn aliases(mut self, aliases: Vec<&'static str>) -> Self {
        self.aliases = aliases;
        self
    }

    /// Add an alias to the aliases list.
    #[must_use]
    pub fn add_alias(mut self, alias: &'static str) -> Self {
        self.aliases.push(alias);
        self
    }

    /// Sets the rename to the given value.
    #[must_use]
    pub fn rename(mut self, rename: &'static str) -> Self {
        self.rename = Some(rename);
        self
    }

    /// Sets the rename to the given value.
    #[must_use]
    pub fn serde_rename(mut self, serde_rename: &'static str) -> Self {
        self.serde_rename = Some(serde_rename);
        self
    }
}

/// Request source for extract data.
#[derive(Eq, PartialEq, Copy, Clone, Debug)]
#[non_exhaustive]
pub struct Source {
    /// The source from.
    pub from: SourceFrom,
    /// The parser used to parse data.
    pub parser: SourceParser,
}
impl Source {
    /// Create a new source from a string.
    #[must_use]
    pub fn new(from: SourceFrom, parser: SourceParser) -> Self {
        Self { from, parser }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_source_from() {
        for (key, value) in [
            ("param", SourceFrom::Param),
            ("query", SourceFrom::Query),
            ("header", SourceFrom::Header),
            #[cfg(feature = "cookie")]
            ("cookie", SourceFrom::Cookie),
            ("body", SourceFrom::Body),
            ("depot", SourceFrom::Depot),
        ] {
            assert_eq!(key.parse::<SourceFrom>().unwrap(), value);
        }
        assert!("abcd".parse::<SourceFrom>().is_err());
    }

    #[test]
    fn test_parse_source_format() {
        for (key, value) in [
            ("multimap", SourceParser::MultiMap),
            ("json", SourceParser::Json),
        ] {
            assert_eq!(key.parse::<SourceParser>().unwrap(), value);
        }
        assert!("abcd".parse::<SourceParser>().is_err());
    }
}
