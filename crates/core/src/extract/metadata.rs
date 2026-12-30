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
#[derive(Default, Clone, Debug)]
#[non_exhaustive]
pub struct Metadata {
    /// The name of this type.
    pub name: &'static str,
    /// Default sources of all fields.
    pub default_sources: Vec<Source>,
    /// Fields of this type.
    pub fields: Vec<Field>,
    /// Rename rule for all fields of this type.
    pub rename_all: Option<RenameRule>,
    /// Rename rule for all fields of this type defined by serde.
    pub serde_rename_all: Option<RenameRule>,
    /// Reject unconsumed keys in map-like request sources (`#[serde(deny_unknown_fields)]`).
    pub deny_unknown_fields: bool,
}

impl Metadata {
    /// Create a new metadata object.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            default_sources: vec![],
            fields: vec![],
            rename_all: None,
            serde_rename_all: None,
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

    /// Configure whether unconsumed keys in map-like request sources should be rejected.
    #[must_use]
    pub const fn deny_unknown_fields(mut self, deny_unknown_fields: bool) -> Self {
        self.deny_unknown_fields = deny_unknown_fields;
        self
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

    pub(crate) fn has_leaf_fields(&self) -> bool {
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
        self.has_body_required_with_deny(false)
    }

    fn has_body_required_with_deny(&self, inherited_deny: bool) -> bool {
        let active_deny = inherited_deny || self.deny_unknown_fields;
        if active_deny
            && !self.has_leaf_fields()
            && self
                .default_sources
                .iter()
                .any(|source| source.from == SourceFrom::Body)
        {
            return true;
        }
        self.fields.iter().any(|field| {
            field.has_body_required_with_deny(active_deny)
                || (field.sources.is_empty()
                    && !field.flatten
                    && self
                        .default_sources
                        .iter()
                        .any(|source| source.from == SourceFrom::Body))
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
    /// Whether serde supplies a default when this tuple field is absent.
    pub defaulted: bool,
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
            defaulted: false,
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

    /// Set whether an absent tuple field should use its serde default.
    #[must_use]
    pub fn defaulted(mut self, defaulted: bool) -> Self {
        self.defaulted = defaulted;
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

    /// Check is this field has body required.
    pub(crate) fn has_body_required_with_deny(&self, inherited_deny: bool) -> bool {
        self.sources.iter().any(|s| s.from == SourceFrom::Body)
            // Flattened fields deserialize from the same request payload, so their
            // descendants must participate in deciding whether to read the body.
            || (self.flatten
                && self
                    .metadata
                    .is_some_and(|metadata| metadata.has_body_required_with_deny(inherited_deny)))
    }
}

/// Request source for extract data.
#[derive(Copy, Clone, Debug)]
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
