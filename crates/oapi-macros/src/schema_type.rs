use proc_macro2::TokenStream;
use quote::{ToTokens, quote};
use syn::parse::Parse;
use syn::spanned::Spanned;
use syn::{Error, Ident, LitStr, Path};

use crate::{DiagLevel, DiagResult, Diagnostic, TryToTokens};

/// A qualified user path must not be classified by its last identifier alone.
/// Unknown aliases still work through their actual ToSchema implementation.
pub(crate) fn is_known_type_path(path: &Path) -> bool {
    if path.segments.len() == 1 && path.leading_colon.is_none() {
        return true;
    }
    let names: Vec<_> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    match names.as_slice() {
        ["std" | "core", "primitive", name] => is_primitive(name),
        ["std" | "alloc", "string", "String"]
        | ["std" | "alloc", "vec", "Vec"]
        | ["std" | "alloc", "boxed", "Box"]
        | ["std" | "alloc", "borrow", "Cow"]
        | ["std" | "alloc", "rc", "Rc"]
        | ["std" | "alloc", "sync", "Arc"]
        | ["std" | "core", "cell", "RefCell"]
        | ["std" | "core", "option", "Option"]
        | ["std" | "core", "result", "Result"]
        | ["std", "ffi", "OsStr" | "OsString"]
        | ["std", "path", "Path" | "PathBuf"]
        | ["std", "net", "Ipv4Addr" | "Ipv6Addr"] => true,
        [
            "std" | "alloc",
            "collections",
            "HashMap" | "BTreeMap" | "HashSet" | "BTreeSet" | "LinkedList",
        ]
        | [
            "std" | "alloc",
            "collections",
            "hash_map" | "btree_map" | "hash_set" | "btree_set" | "linked_list",
            _,
        ] => true,
        ["serde_json", "Value" | "Map"] | ["serde_json", "value", "Value" | "Map"] => true,
        [
            "chrono",
            "DateTime" | "NaiveDate" | "Duration" | "NaiveDateTime",
        ]
        | [
            "time",
            "Date" | "PrimitiveDateTime" | "OffsetDateTime" | "Duration",
        ]
        | [
            "jiff",
            "Timestamp" | "ZonedDateTime" | "Span" | "SignedDuration",
        ]
        | ["jiff", "civil", "Date" | "Time" | "DateTime"]
        | ["rust_decimal", "Decimal"]
        | ["url", "Url"]
        | ["uuid", "Uuid"]
        | ["ulid", "Ulid"]
        | ["compact_str", "CompactString"]
        | ["smallvec", "SmallVec"]
        | ["indexmap", "IndexMap"] => true,
        _ => false,
    }
}

/// Represents data type of [`Schema`].
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
#[allow(dead_code)]
pub(crate) enum SchemaTypeInner {
    /// Generic schema type allows "properties" with custom types
    Object,
    /// Indicates string type of content.
    String,
    /// Indicates integer type of content.
    Integer,
    /// Indicates floating point number type of content.
    Number,
    /// Indicates boolean type of content.
    Boolean,
    /// Indicates array type of content.
    Array,
    /// Null type. Used together with other type to indicate nullable values.
    Null,
}

impl ToTokens for SchemaTypeInner {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        let ty = match self {
            Self::Object => quote! { #oapi::oapi::schema::BasicType::Object },
            Self::String => quote! { #oapi::oapi::schema::BasicType::String },
            Self::Integer => quote! { #oapi::oapi::schema::BasicType::Integer },
            Self::Number => quote! { #oapi::oapi::schema::BasicType::Number },
            Self::Boolean => quote! { #oapi::oapi::schema::BasicType::Boolean },
            Self::Array => quote! { #oapi::oapi::schema::BasicType::Array },
            Self::Null => quote! { #oapi::oapi::schema::BasicType::Null },
        };
        tokens.extend(ty)
    }
}

/// Tokenizes OpenAPI data type correctly according to the Rust type
pub(crate) struct SchemaType<'a> {
    pub(crate) path: &'a syn::Path,
    pub(crate) nullable: bool,
}

impl SchemaType<'_> {
    fn last_segment_to_string(&self) -> String {
        self.path
            .segments
            .last()
            .expect("Expected at least one segment is_integer")
            .ident
            .to_string()
    }

    pub(crate) fn is_value(&self) -> bool {
        is_known_type_path(self.path) && matches!(&*self.last_segment_to_string(), "Value")
    }

    /// Check whether type is known to be primitive in which case returns true.
    pub(crate) fn is_primitive(&self) -> bool {
        let SchemaType { path, .. } = self;
        if !is_known_type_path(path) {
            return false;
        }
        let Some(last_segment) = path.segments.last() else {
            return false;
        };
        let name = &*last_segment.ident.to_string();
        // Bare Jiff names also occur in domain models. Resolve them through
        // ToSchema, including Date and DateTime when other time features are on.
        // chrono::DateTime<T> has a type argument and keeps its existing mapping.
        #[cfg(feature = "jiff")]
        if path.segments.len() == 1
            && last_segment.arguments.is_empty()
            && matches!(
                name,
                "Timestamp"
                    | "ZonedDateTime"
                    | "Span"
                    | "SignedDuration"
                    | "Date"
                    | "Time"
                    | "DateTime"
            )
        {
            return false;
        }
        // Bare Duration can denote chrono's tuple representation. Dispatch through
        // the real type's trait implementation instead of guessing its origin.
        if name == "Duration" {
            return path.segments.len() > 1
                && path
                    .segments
                    .first()
                    .is_some_and(|segment| segment.ident == "time");
        }

        #[cfg(not(any(
            feature = "chrono",
            feature = "decimal",
            feature = "decimal-float",
            feature = "url",
            feature = "ulid",
            feature = "uuid",
            feature = "time",
            feature = "jiff",
            feature = "compact_str"
        )))]
        {
            is_primitive(name) || is_std_string_type(path)
        }

        #[cfg(any(
            feature = "chrono",
            feature = "decimal",
            feature = "decimal-float",
            feature = "url",
            feature = "ulid",
            feature = "uuid",
            feature = "time",
            feature = "jiff",
            feature = "compact_str"
        ))]
        {
            let mut primitive = is_primitive(name) || is_std_string_type(path);

            #[cfg(feature = "chrono")]
            if !primitive {
                primitive = matches!(
                    name,
                    "DateTime" | "NaiveDate" | "Duration" | "NaiveDateTime"
                );
            }
            #[cfg(any(feature = "decimal", feature = "decimal-float"))]
            if !primitive {
                primitive = matches!(name, "Decimal")
            }
            #[cfg(feature = "url")]
            if !primitive {
                primitive = matches!(name, "Url");
            }
            #[cfg(feature = "uuid")]
            if !primitive {
                primitive = matches!(name, "Uuid");
            }
            #[cfg(feature = "ulid")]
            if !primitive {
                primitive = matches!(name, "Ulid");
            }
            #[cfg(feature = "time")]
            if !primitive {
                primitive = matches!(
                    name,
                    "Date" | "PrimitiveDateTime" | "OffsetDateTime" | "Duration"
                );
            }
            #[cfg(feature = "jiff")]
            if !primitive {
                primitive = matches!(
                    name,
                    "Timestamp"
                        | "ZonedDateTime"
                        | "Span"
                        | "SignedDuration"
                        | "Date"
                        | "Time"
                        | "DateTime"
                );
            }
            #[cfg(feature = "compact_str")]
            if !primitive {
                primitive = matches!(name, "CompactString");
            }

            primitive
        }
    }

    pub(crate) fn is_integer(&self) -> bool {
        matches!(
            &*self.last_segment_to_string(),
            "i8" | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
        )
    }

    pub(crate) fn is_unsigned_integer(&self) -> bool {
        matches!(
            &*self.last_segment_to_string(),
            "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
        )
    }

    pub(crate) fn is_number(&self) -> bool {
        match &*self.last_segment_to_string() {
            "f32" | "f64" => true,
            _ if self.is_integer() => true,
            _ => false,
        }
    }

    pub(crate) fn is_string(&self) -> bool {
        matches!(&*self.last_segment_to_string(), "str" | "String") || is_std_string_type(self.path)
    }

    pub(crate) fn is_byte(&self) -> bool {
        matches!(&*self.last_segment_to_string(), "u8")
    }
}

#[inline]
fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "String"
            | "str"
            | "char"
            | "bool"
            | "usize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "isize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "f32"
            | "f64"
            | "Ipv4Addr"
            | "Ipv6Addr"
    )
}

#[inline]
fn is_std_string_type(path: &Path) -> bool {
    // Match the full path so user-defined types with these common names remain object schemas.
    let mut segments = path.segments.iter();
    let (Some(root), Some(module), Some(name), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };

    root.ident == "std"
        && ((module.ident == "ffi" && (name.ident == "OsStr" || name.ident == "OsString"))
            || (module.ident == "path" && (name.ident == "Path" || name.ident == "PathBuf")))
}

impl TryToTokens for SchemaType<'_> {
    fn try_to_tokens(&self, tokens: &mut TokenStream) -> DiagResult<()> {
        let oapi = crate::oapi_crate();
        let last_segment = self.path.segments.last().ok_or_else(|| {
            Diagnostic::spanned(
                self.path.span(),
                DiagLevel::Error,
                "schema type should have at least one segment in the path",
            )
        })?;
        let name = &*last_segment.ident.to_string();

        fn schema_type_tokens(
            tokens: &mut TokenStream,
            oapi: &syn::Path,
            schema_type: SchemaTypeInner,
            nullable: bool,
        ) {
            if nullable {
                tokens.extend(quote! { #oapi::oapi::schema::SchemaType::from_iter([
                    #schema_type,
                    #oapi::oapi::schema::BasicType::Null
                ])})
            } else {
                tokens.extend(quote! { #oapi::oapi::schema::SchemaType::basic(#schema_type)});
            }
        }

        if is_std_string_type(self.path) {
            schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable);
            return Ok(());
        }

        match name {
            "String" | "str" | "char" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            "bool" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::Boolean, self.nullable),
            "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
            | "u128" | "usize" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::Integer, self.nullable)
            }
            "f32" | "f64" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::Number, self.nullable)
            }
            #[cfg(feature = "chrono")]
            "NaiveDateTime" | "NaiveDate" | "NaiveTime" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            #[cfg(any(feature = "chrono", feature = "jiff"))]
            "DateTime" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(any(feature = "chrono", feature = "time", feature = "jiff"))]
            "Date" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(any(feature = "chrono", feature = "time"))]
            "Duration" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(feature = "jiff")]
            "Timestamp" | "ZonedDateTime" | "Time" | "Span" | "SignedDuration" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            #[cfg(feature = "compact_str")]
            "CompactString" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            #[cfg(all(feature = "decimal", feature = "decimal-float"))]
            "Decimal" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(all(feature = "decimal", not(feature = "decimal-float")))]
            "Decimal" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(all(not(feature = "decimal"), feature = "decimal-float"))]
            "Decimal" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::Number, self.nullable),
            #[cfg(feature = "url")]
            "Url" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(feature = "ulid")]
            "Ulid" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(feature = "uuid")]
            "Uuid" => schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable),
            #[cfg(feature = "time")]
            "PrimitiveDateTime" | "OffsetDateTime" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            "Ipv4Addr" | "Ipv6Addr" | "IpAddr" => {
                schema_type_tokens(tokens, &oapi, SchemaTypeInner::String, self.nullable)
            }
            _ => schema_type_tokens(tokens, &oapi, SchemaTypeInner::Object, self.nullable),
        };
        Ok(())
    }
}

/// Either Rust type component variant or enum variant schema variant.
#[derive(Clone, Debug)]
pub(crate) enum SchemaFormat<'c> {
    /// [`salvo_oapi::schema::SchemaFormat`] enum variant schema format.
    Variant(Variant),
    /// Rust type schema format.
    Type(Type<'c>),
}

impl SchemaFormat<'_> {
    pub(crate) fn is_known_format(&self) -> bool {
        match self {
            Self::Type(ty) => ty.is_known_format(),
            Self::Variant(_) => true,
        }
    }
}

impl<'a> From<&'a Path> for SchemaFormat<'a> {
    fn from(path: &'a Path) -> Self {
        Self::Type(Type(path))
    }
}

impl Parse for SchemaFormat<'_> {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        Ok(Self::Variant(input.parse()?))
    }
}

impl TryToTokens for SchemaFormat<'_> {
    fn try_to_tokens(&self, tokens: &mut TokenStream) -> DiagResult<()> {
        match self {
            Self::Type(ty) => {
                ty.try_to_tokens(tokens)?;
            }
            Self::Variant(variant) => variant.to_tokens(tokens),
        }
        Ok(())
    }
}

/// Tokenizes OpenAPI data type format correctly by given Rust type.
#[derive(Clone, Debug)]
pub(crate) struct Type<'a>(&'a syn::Path);

impl Type<'_> {
    /// Returns true if the format is known. Known formats can be used within `quote!{...}`
    /// statements.
    pub(crate) fn is_known_format(&self) -> bool {
        let Some(last_segment) = self.0.segments.last() else {
            return false;
        };
        let name = &*last_segment.ident.to_string();

        // RFC 3339 time and date-time both require an offset. Jiff's civil
        // values serialize without one, even when chrono is enabled as well.
        #[cfg(feature = "jiff")]
        if matches!(name, "Time" | "DateTime")
            && last_segment.arguments.is_empty()
            && (self.0.segments.len() == 1
                || self
                    .0
                    .segments
                    .first()
                    .is_some_and(|part| part.ident == "jiff"))
        {
            return false;
        }

        #[cfg(not(any(
            feature = "chrono",
            feature = "decimal",
            feature = "decimal-float",
            feature = "url",
            feature = "ulid",
            feature = "uuid",
            feature = "time",
            feature = "jiff",
            feature = "compact_str"
        )))]
        {
            is_known_format(name)
        }

        #[cfg(any(
            feature = "chrono",
            feature = "decimal",
            feature = "decimal-float",
            feature = "url",
            feature = "ulid",
            feature = "uuid",
            feature = "time",
            feature = "jiff",
            feature = "compact_str"
        ))]
        {
            let mut known_format = is_known_format(name);

            #[cfg(feature = "chrono")]
            if !known_format {
                known_format = matches!(name, "DateTime" | "NaiveDate" | "NaiveDateTime");
            }
            #[cfg(feature = "decimal")]
            if !known_format {
                known_format = matches!(name, "Decimal");
            }
            #[cfg(feature = "decimal-float")]
            if !known_format {
                known_format = matches!(name, "Decimal");
            }
            #[cfg(feature = "url")]
            if !known_format {
                known_format = matches!(name, "Url");
            }
            #[cfg(feature = "ulid")]
            if !known_format {
                known_format = matches!(name, "Ulid");
            }
            #[cfg(feature = "uuid")]
            if !known_format {
                known_format = matches!(name, "Uuid");
            }

            #[cfg(feature = "time")]
            if !known_format {
                known_format = matches!(name, "Date" | "PrimitiveDateTime" | "OffsetDateTime");
            }

            #[cfg(feature = "jiff")]
            if !known_format {
                known_format = matches!(
                    name,
                    "Timestamp"
                        | "ZonedDateTime"
                        | "Span"
                        | "SignedDuration"
                        | "Date"
                        | "Time"
                        | "DateTime"
                );
            }

            #[cfg(feature = "compact_str")]
            if !known_format {
                known_format = matches!(name, "CompactString");
            }

            known_format
        }
    }
}

#[inline]
fn is_known_format(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16"
            | "i32"
            | "u8"
            | "u16"
            | "u32"
            | "i64"
            | "u64"
            | "f32"
            | "f64"
            | "Ipv4Addr"
            | "Ipv6Addr"
    )
}

impl TryToTokens for Type<'_> {
    fn try_to_tokens(&self, tokens: &mut TokenStream) -> DiagResult<()> {
        let oapi = crate::oapi_crate();
        let last_segment = self.0.segments.last().ok_or_else(|| {
            Diagnostic::spanned(
                self.0.span(),
                DiagLevel::Error,
                "type should have at least one segment in the path",
            )
        })?;
        let name = &*last_segment.ident.to_string();

        match name {
            #[cfg(feature="non-strict-integers")]
            "i8" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int8) }),
            #[cfg(feature="non-strict-integers")]
            "u8" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt8) }),
            #[cfg(feature="non-strict-integers")]
            "i16" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int16) }),
            #[cfg(feature="non-strict-integers")]
            "u16" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt16) }),
            #[cfg(feature="non-strict-integers")]
            "u32" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt32) }),
            #[cfg(feature="non-strict-integers")]
            "u64" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt64) }),

            #[cfg(not(feature="non-strict-integers"))]
            "i8" | "i16" | "u8" | "u16" | "u32" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int32) })
            }

            #[cfg(not(feature="non-strict-integers"))]
            "u64" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int64) }),

            "i32" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int32) }),
            "i64" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int64) }),
            "f32" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Float) }),
            "f64" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Double) }),

            #[cfg(any(feature = "decimal", feature = "decimal-float"))]
            "Decimal" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Decimal) })
            }
            #[cfg(feature = "chrono")]
            "NaiveDate" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Date) })
            }
            #[cfg(any(feature = "chrono", feature = "jiff"))]
            "DateTime" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::DateTime) })
            }
            #[cfg(feature = "chrono")]
            "NaiveDateTime" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::DateTime) })
            }
            #[cfg(feature = "compact_str")]
            "CompactString" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::String) })
            }
            #[cfg(any(feature = "time", feature = "jiff"))]
            "Date" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Date) }),
            #[cfg(feature = "jiff")]
            "Time" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Time) }),
            #[cfg(feature = "jiff")]
            "Timestamp" | "ZonedDateTime" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::DateTime) })
            }
            #[cfg(feature = "jiff")]
            "Span" | "SignedDuration" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Duration) })
            }
            #[cfg(feature = "url")]
            "Url" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Url) }),
            #[cfg(feature = "ulid")]
            "Ulid" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Ulid) }),
            #[cfg(feature = "uuid")]
            "Uuid" => tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Uuid) }),
            #[cfg(feature = "time")]
            "PrimitiveDateTime" | "OffsetDateTime" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::DateTime) })
            },
            "Ipv4Addr" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Ipv4) })
            },
            "Ipv6Addr" => {
                tokens.extend(quote! { #oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Ipv6) })
            }
            _ => (),
        };

        Ok(())
    }
}

/// [`Parse`] and [`ToTokens`] implementation for [`salvo_oapi::schema::SchemaFormat`].
#[derive(Clone, Debug)]
pub(crate) enum Variant {
    #[cfg(feature = "non-strict-integers")]
    Int8,
    #[cfg(feature = "non-strict-integers")]
    Int16,
    Int32,
    Int64,
    #[cfg(feature = "non-strict-integers")]
    UInt8,
    #[cfg(feature = "non-strict-integers")]
    UInt16,
    #[cfg(feature = "non-strict-integers")]
    UInt32,
    #[cfg(feature = "non-strict-integers")]
    UInt64,
    Float,
    Double,
    Byte,
    Binary,
    Date,
    DateTime,
    Password,
    #[cfg(feature = "url")]
    Url,
    #[cfg(feature = "ulid")]
    Ulid,
    #[cfg(feature = "uuid")]
    Uuid,
    Duration,
    Email,
    IdnEmail,
    Hostname,
    IdnHostname,
    UriTemplate,
    JsonPointer,
    RelativeJsonPointer,
    Regex,
    Custom(String),
}

impl Parse for Variant {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let default_formats = [
            "Int32",
            "Int64",
            "Float",
            "Double",
            "Byte",
            "Binary",
            "Date",
            "DateTime",
            "Password",
            "Duration",
            "Email",
            "IdnEmail",
            "Hostname",
            "IdnHostname",
            "UriTemplate",
            "JsonPointer",
            "RelativeJsonPointer",
            "Regex",
            #[cfg(feature = "uuid")]
            "Uuid",
            #[cfg(feature = "ulid")]
            "Ulid",
            #[cfg(feature = "url")]
            "Uri",
        ];
        #[cfg(feature = "non-strict-integers")]
        let non_strict_integer_formats = [
            "Int8", "Int16", "Int32", "Int64", "UInt8", "UInt16", "UInt32", "UInt64",
        ];

        #[cfg(feature = "non-strict-integers")]
        let formats = {
            let mut formats = default_formats
                .into_iter()
                .chain(non_strict_integer_formats)
                .collect::<Vec<_>>();
            formats.sort_unstable();
            formats.join(", ")
        };
        #[cfg(not(feature = "non-strict-integers"))]
        let formats = {
            let formats = default_formats.into_iter().collect::<Vec<_>>();
            formats.join(", ")
        };

        let lookahead = input.lookahead1();
        if lookahead.peek(Ident) {
            let format = input.parse::<Ident>()?;
            let name = &*format.to_string();

            match name {
                #[cfg(feature = "non-strict-integers")]
                "Int8" => Ok(Self::Int8),
                #[cfg(feature = "non-strict-integers")]
                "Int16" => Ok(Self::Int16),
                "Int32" => Ok(Self::Int32),
                "Int64" => Ok(Self::Int64),
                #[cfg(feature = "non-strict-integers")]
                "UInt8" => Ok(Self::UInt8),
                #[cfg(feature = "non-strict-integers")]
                "UInt16" => Ok(Self::UInt16),
                #[cfg(feature = "non-strict-integers")]
                "UInt32" => Ok(Self::UInt32),
                #[cfg(feature = "non-strict-integers")]
                "UInt64" => Ok(Self::UInt64),
                "Float" => Ok(Self::Float),
                "Double" => Ok(Self::Double),
                "Byte" => Ok(Self::Byte),
                "Binary" => Ok(Self::Binary),
                "Date" => Ok(Self::Date),
                "DateTime" => Ok(Self::DateTime),
                "Password" => Ok(Self::Password),
                #[cfg(feature = "url")]
                "Url" => Ok(Self::Url),
                #[cfg(feature = "uuid")]
                "Uuid" => Ok(Self::Uuid),
                #[cfg(feature = "ulid")]
                "Ulid" => Ok(Self::Ulid),
                "Duration" => Ok(Self::Duration),
                "Email" => Ok(Self::Email),
                "IdnEmail" => Ok(Self::IdnEmail),
                "Hostname" => Ok(Self::Hostname),
                "IdnHostname" => Ok(Self::IdnHostname),
                "UriTemplate" => Ok(Self::UriTemplate),
                "JsonPointer" => Ok(Self::JsonPointer),
                "RelativeJsonPointer" => Ok(Self::RelativeJsonPointer),
                "Regex" => Ok(Self::Regex),
                _ => Err(Error::new(
                    format.span(),
                    format!("unexpected format: {name}, expected one of: {formats}"),
                )),
            }
        } else if lookahead.peek(LitStr) {
            let value = input.parse::<LitStr>()?.value();
            Ok(Self::Custom(value))
        } else {
            Err(lookahead.error())
        }
    }
}

impl ToTokens for Variant {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        match self {
            #[cfg(feature = "non-strict-integers")]
            Self::Int8 => tokens.extend(
                quote! {#oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int8)},
            ),
            #[cfg(feature = "non-strict-integers")]
            Self::Int16 => tokens.extend(
                quote! {#oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::Int16)},
            ),

            Self::Int32 => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Int32
            ))),
            Self::Int64 => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Int64
            ))),
            #[cfg(feature = "non-strict-integers")]
            Self::UInt8 => tokens.extend(
                quote! {#oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt8)},
            ),
            #[cfg(feature = "non-strict-integers")]
            Self::UInt16 => tokens.extend(
                quote! {#oapi::oapi::SchemaFormat::KnownFormat(#oapi::oapi::KnownFormat::UInt16)},
            ),
            #[cfg(feature = "non-strict-integers")]
            Self::UInt32 => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::UInt32
            ))),
            #[cfg(feature = "non-strict-integers")]
            Self::UInt64 => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::UInt64
            ))),
            Self::Float => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Float
            ))),
            Self::Double => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Double
            ))),
            Self::Byte => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Byte
            ))),
            Self::Binary => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Binary
            ))),
            Self::Date => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Date
            ))),
            Self::DateTime => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::DateTime
            ))),
            Self::Password => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Password
            ))),
            #[cfg(feature = "uuid")]
            Self::Uuid => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Uuid
            ))),
            #[cfg(feature = "ulid")]
            Self::Ulid => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Ulid
            ))),
            #[cfg(feature = "url")]
            Self::Url => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Url
            ))),
            Self::Duration => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Duration
            ))),
            Self::Email => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Email
            ))),
            Self::IdnEmail => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::IdnEmail
            ))),
            Self::Hostname => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Hostname
            ))),
            Self::IdnHostname => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::IdnHostname
            ))),
            Self::UriTemplate => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::UriTemplate
            ))),
            Self::JsonPointer => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::JsonPointer
            ))),
            Self::RelativeJsonPointer => {
                tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                    #oapi::oapi::KnownFormat::RelativeJsonPointer
                )))
            }
            Self::Regex => tokens.extend(quote!(#oapi::oapi::SchemaFormat::KnownFormat(
                #oapi::oapi::KnownFormat::Regex
            ))),
            Self::Custom(value) => tokens.extend(quote!(#oapi::oapi::SchemaFormat::Custom(
                String::from(#value)
            ))),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_path(s: &str) -> syn::Path {
        syn::parse_str(s).unwrap()
    }

    // ==================== SchemaTypeInner Tests ====================

    #[test]
    fn test_schema_type_inner_eq() {
        assert_eq!(SchemaTypeInner::Object, SchemaTypeInner::Object);
        assert_eq!(SchemaTypeInner::String, SchemaTypeInner::String);
        assert_eq!(SchemaTypeInner::Integer, SchemaTypeInner::Integer);
        assert_eq!(SchemaTypeInner::Number, SchemaTypeInner::Number);
        assert_eq!(SchemaTypeInner::Boolean, SchemaTypeInner::Boolean);
        assert_eq!(SchemaTypeInner::Array, SchemaTypeInner::Array);
        assert_eq!(SchemaTypeInner::Null, SchemaTypeInner::Null);
        assert_ne!(SchemaTypeInner::Object, SchemaTypeInner::String);
    }

    #[test]
    fn test_schema_type_inner_clone() {
        let original = SchemaTypeInner::String;
        let cloned = original;
        assert_eq!(original, cloned);
    }

    #[test]
    fn test_schema_type_inner_debug() {
        let debug = format!("{:?}", SchemaTypeInner::Integer);
        assert_eq!(debug, "Integer");
    }

    // ==================== SchemaType Tests ====================

    #[test]
    fn test_schema_type_is_integer_signed() {
        for ty in ["i8", "i16", "i32", "i64", "i128", "isize"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(schema_type.is_integer(), "Expected {ty} to be integer");
        }
    }

    #[test]
    fn test_schema_type_is_integer_unsigned() {
        for ty in ["u8", "u16", "u32", "u64", "u128", "usize"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(schema_type.is_integer(), "Expected {ty} to be integer");
        }
    }

    #[test]
    fn test_schema_type_is_integer_false() {
        for ty in ["String", "bool", "f32", "f64"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(!schema_type.is_integer(), "Expected {ty} to not be integer");
        }
    }

    #[test]
    fn test_schema_type_is_unsigned_integer() {
        for ty in ["u8", "u16", "u32", "u64", "u128", "usize"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(
                schema_type.is_unsigned_integer(),
                "Expected {ty} to be unsigned integer"
            );
        }
    }

    #[test]
    fn test_schema_type_is_unsigned_integer_false() {
        for ty in ["i8", "i16", "i32", "i64", "String"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(
                !schema_type.is_unsigned_integer(),
                "Expected {ty} to not be unsigned integer"
            );
        }
    }

    #[test]
    fn test_schema_type_is_number_floats() {
        for ty in ["f32", "f64"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(schema_type.is_number(), "Expected {ty} to be number");
        }
    }

    #[test]
    fn test_schema_type_is_number_integers() {
        // Integers are also numbers
        let path = make_path("i32");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(schema_type.is_number());
    }

    #[test]
    fn test_schema_type_is_number_false() {
        for ty in ["String", "bool"] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(!schema_type.is_number(), "Expected {ty} to not be number");
        }
    }

    #[test]
    fn test_schema_type_is_string() {
        for ty in [
            "str",
            "String",
            "std::ffi::OsStr",
            "std::ffi::OsString",
            "std::path::Path",
            "std::path::PathBuf",
        ] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(schema_type.is_string(), "Expected {ty} to be string");
        }
    }

    #[test]
    fn test_schema_type_is_string_false() {
        for ty in [
            "i32",
            "bool",
            "Vec",
            "OsStr",
            "OsString",
            "Path",
            "PathBuf",
            "custom::Path",
        ] {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(!schema_type.is_string(), "Expected {ty} to not be string");
        }
    }

    #[test]
    fn test_schema_type_is_byte() {
        let path = make_path("u8");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(schema_type.is_byte());
    }

    #[test]
    fn test_schema_type_is_byte_false() {
        let path = make_path("i8");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(!schema_type.is_byte());
    }

    #[test]
    fn test_schema_type_is_value() {
        let path = make_path("Value");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(schema_type.is_value());
    }

    #[test]
    fn test_schema_type_is_value_false() {
        let path = make_path("String");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(!schema_type.is_value());
    }

    #[test]
    fn test_schema_type_is_primitive() {
        let primitives = [
            "String",
            "str",
            "char",
            "bool",
            "usize",
            "u8",
            "u16",
            "u32",
            "u64",
            "u128",
            "isize",
            "i8",
            "i16",
            "i32",
            "i64",
            "i128",
            "f32",
            "f64",
            "Ipv4Addr",
            "Ipv6Addr",
            "std::ffi::OsStr",
            "std::ffi::OsString",
            "std::path::Path",
            "std::path::PathBuf",
        ];
        for ty in primitives {
            let path = make_path(ty);
            let schema_type = SchemaType {
                path: &path,
                nullable: false,
            };
            assert!(schema_type.is_primitive(), "Expected {ty} to be primitive");
        }
    }

    #[test]
    fn test_schema_type_is_primitive_false() {
        let path = make_path("MyCustomType");
        let schema_type = SchemaType {
            path: &path,
            nullable: false,
        };
        assert!(!schema_type.is_primitive());
    }

    // ==================== Variant Tests ====================

    #[test]
    fn test_variant_parse_int32() {
        let variant: Variant = syn::parse_str("Int32").unwrap();
        assert!(matches!(variant, Variant::Int32));
    }

    #[test]
    fn test_variant_parse_int64() {
        let variant: Variant = syn::parse_str("Int64").unwrap();
        assert!(matches!(variant, Variant::Int64));
    }

    #[test]
    fn test_variant_parse_float() {
        let variant: Variant = syn::parse_str("Float").unwrap();
        assert!(matches!(variant, Variant::Float));
    }

    #[test]
    fn test_variant_parse_double() {
        let variant: Variant = syn::parse_str("Double").unwrap();
        assert!(matches!(variant, Variant::Double));
    }

    #[test]
    fn test_variant_parse_byte() {
        let variant: Variant = syn::parse_str("Byte").unwrap();
        assert!(matches!(variant, Variant::Byte));
    }

    #[test]
    fn test_variant_parse_binary() {
        let variant: Variant = syn::parse_str("Binary").unwrap();
        assert!(matches!(variant, Variant::Binary));
    }

    #[test]
    fn test_variant_parse_date() {
        let variant: Variant = syn::parse_str("Date").unwrap();
        assert!(matches!(variant, Variant::Date));
    }

    #[test]
    fn test_variant_parse_datetime() {
        let variant: Variant = syn::parse_str("DateTime").unwrap();
        assert!(matches!(variant, Variant::DateTime));
    }

    #[test]
    fn test_variant_parse_password() {
        let variant: Variant = syn::parse_str("Password").unwrap();
        assert!(matches!(variant, Variant::Password));
    }

    #[test]
    fn test_variant_parse_custom() {
        let variant: Variant = syn::parse_str(r#""my-custom-format""#).unwrap();
        assert!(matches!(variant, Variant::Custom(s) if s == "my-custom-format"));
    }

    #[test]
    fn test_variant_parse_invalid() {
        let result: syn::Result<Variant> = syn::parse_str("InvalidFormat");
        assert!(result.is_err());
    }

    #[test]
    fn test_variant_clone() {
        let original = Variant::Int32;
        let cloned = original;
        assert!(matches!(cloned, Variant::Int32));
    }

    #[test]
    fn test_variant_debug() {
        let variant = Variant::Float;
        let debug = format!("{variant:?}");
        assert_eq!(debug, "Float");
    }

    // ==================== SchemaFormat Tests ====================

    #[test]
    fn test_schema_format_is_known_format_variant() {
        let format = SchemaFormat::Variant(Variant::Int32);
        assert!(format.is_known_format());
    }

    #[test]
    fn test_schema_format_from_path() {
        let path = make_path("i32");
        let format = SchemaFormat::from(&path);
        assert!(format.is_known_format());
    }

    #[test]
    fn test_schema_format_from_path_unknown() {
        let path = make_path("MyType");
        let format = SchemaFormat::from(&path);
        assert!(!format.is_known_format());
    }

    #[test]
    fn test_schema_format_clone() {
        let path = make_path("i32");
        let format = SchemaFormat::from(&path);
        let cloned = format.clone();
        assert!(cloned.is_known_format());
    }

    #[test]
    fn test_schema_format_debug() {
        let format = SchemaFormat::Variant(Variant::Double);
        let debug = format!("{format:?}");
        assert!(debug.contains("Variant"));
        assert!(debug.contains("Double"));
    }

    // ==================== is_primitive helper Tests ====================

    #[test]
    fn test_is_primitive_helper() {
        assert!(is_primitive("String"));
        assert!(is_primitive("i32"));
        assert!(is_primitive("bool"));
        assert!(is_primitive("Ipv4Addr"));
        assert!(!is_primitive("OsStr"));
        assert!(!is_primitive("OsString"));
        assert!(!is_primitive("Path"));
        assert!(!is_primitive("PathBuf"));
        assert!(!is_primitive("CustomType"));
    }

    #[test]
    fn test_is_std_string_type() {
        for ty in [
            "std::ffi::OsStr",
            "std::ffi::OsString",
            "std::path::Path",
            "std::path::PathBuf",
            "::std::path::PathBuf",
        ] {
            assert!(
                is_std_string_type(&make_path(ty)),
                "Expected {ty} to be a standard string type"
            );
        }

        for ty in ["OsStr", "OsString", "Path", "PathBuf", "custom::Path"] {
            assert!(
                !is_std_string_type(&make_path(ty)),
                "Expected {ty} to remain a custom type"
            );
        }
    }

    // ==================== is_known_format helper Tests ====================

    #[test]
    fn test_is_known_format_helper() {
        assert!(is_known_format("i32"));
        assert!(is_known_format("f64"));
        assert!(is_known_format("Ipv4Addr"));
        assert!(!is_known_format("String"));
        assert!(!is_known_format("bool"));
    }
}
