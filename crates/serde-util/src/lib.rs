//! Utilities for parsing `serde` attributes from type definitions.
//!
//! Read more: <https://salvo.rs>
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used))]

use proc_macro2::{Ident, Span, TokenTree};
use syn::buffer::Cursor;
use syn::parse::Parser;
use syn::{Attribute, Error};

pub(crate) mod case;
pub mod proc_macro_util;
pub use case::RenameRule;

#[inline]
fn parse_next_lit_str(next: Cursor) -> Option<(String, Span)> {
    match next.token_tree() {
        Some((tt, next)) => match tt {
            TokenTree::Punct(punct) if punct.as_char() == '=' => parse_next_lit_str(next),
            TokenTree::Literal(literal) => {
                // Parse as a string literal so escapes are decoded correctly
                // (e.g. `"a\"b"` -> `a"b`) instead of naively stripping every `"`.
                let span = literal.span();
                syn::parse_str::<syn::LitStr>(&literal.to_string())
                    .ok()
                    .map(|lit| (lit.value(), span))
            }
            _ => None,
        },
        _ => None,
    }
}

fn parse_rename(next: Cursor, deserializing: bool) -> syn::Result<Option<(String, Span)>> {
    if let Some(name) = parse_next_lit_str(next) {
        return Ok(Some(name));
    }
    let Some((TokenTree::Group(group), _)) = next.token_tree() else {
        return Ok(None);
    };
    if group.delimiter() != proc_macro2::Delimiter::Parenthesis {
        return Ok(None);
    }
    let parser = |input: syn::parse::ParseStream| {
        let mut name = None;
        while !input.is_empty() {
            let direction: Ident = input.parse()?;
            input.parse::<syn::Token![=]>()?;
            let literal: syn::LitStr = input.parse()?;
            if direction
                == if deserializing {
                    "deserialize"
                } else {
                    "serialize"
                }
            {
                name = Some((literal.value(), literal.span()));
            }
            if !input.is_empty() {
                input.parse::<syn::Token![,]>()?;
            }
        }
        Ok(name)
    };
    parser.parse2(group.stream())
}

/// Parsed values from a `#[serde(...)]` attribute.
#[derive(Default, Debug)]
pub struct SerdeValue {
    /// Whether the field has `#[serde(skip)]` (or its serialize/deserialize variants).
    pub skip: bool,
    /// Value of `#[serde(rename = "...")]`, if any.
    pub rename: Option<String>,
    /// Values from `#[serde(alias = "...")]` declarations.
    pub aliases: Vec<String>,
    /// Whether the field has `#[serde(default)]` or `#[serde(default = "...")]`.
    pub is_default: bool,
    /// Whether the field has `#[serde(flatten)]`.
    pub flatten: bool,
    /// Whether the field has `#[serde(skip_serializing_if = "...")]`.
    pub skip_serializing_if: bool,
    /// Whether the field has `#[serde(with = "double_option")]`.
    pub double_option: bool,
}

impl SerdeValue {
    fn parse(input: syn::parse::ParseStream, deserializing: bool) -> syn::Result<Self> {
        let mut value = Self::default();

        input.step(|cursor| {
            let mut rest = *cursor;
            while let Some((tt, next)) = rest.token_tree() {
                match tt {
                    TokenTree::Ident(ident)
                        if ident == "skip"
                            || (!deserializing && ident == "skip_serializing")
                            || (deserializing && ident == "skip_deserializing") =>
                    {
                        value.skip = true
                    }
                    TokenTree::Ident(ident) if !deserializing && ident == "skip_serializing_if" => {
                        value.skip_serializing_if = true
                    }
                    TokenTree::Ident(ident) if ident == "flatten" => value.flatten = true,
                    TokenTree::Ident(ident) if ident == "rename" => {
                        if let Some((literal, _)) = parse_rename(next, deserializing)? {
                            value.rename = Some(literal)
                        };
                    }
                    TokenTree::Ident(ident) if ident == "alias" => {
                        if let Some((literal, _)) = parse_next_lit_str(next) {
                            value.aliases.push(literal)
                        };
                    }
                    TokenTree::Ident(ident) if ident == "default" => value.is_default = true,
                    TokenTree::Ident(ident) if ident == "with" => {
                        if let Some((literal, _)) = parse_next_lit_str(next)
                            && literal.contains("double_option")
                        {
                            value.double_option = true;
                        }
                    }
                    _ => (),
                }

                rest = next;
            }
            Ok(((), rest))
        })?;

        Ok(value)
    }
}

/// The [Serde Enum representation](https://serde.rs/enum-representations.html) being used
/// The default case (when no serde attributes are present) is `ExternallyTagged`.
#[derive(Default, Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum SerdeEnumRepr {
    /// ExternallyTagged.
    #[default]
    ExternallyTagged,
    /// InternallyTagged.
    InternallyTagged {
        /// tag.
        tag: String,
    },
    /// AdjacentlyTagged
    AdjacentlyTagged {
        /// tag.
        tag: String,
        /// content.
        content: String,
    },
    /// Untagged
    Untagged,
    /// This is a variant that can never happen because `serde` will not accept it.
    /// With the current implementation it is necessary to have it as an intermediate state when
    /// parsing the attributes
    UnfinishedAdjacentlyTagged {
        /// content.
        content: String,
    },
}

/// Attributes defined within a `#[serde(...)]` container attribute.
#[derive(Default, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct SerdeContainer {
    /// Serialize the container as its one non-skipped field.
    pub transparent: bool,
    /// Rename all fields.
    pub rename_all: Option<RenameRule>,
    /// Rename fields of every named enum variant.
    pub rename_all_fields: Option<RenameRule>,
    /// Enum repr.
    pub enum_repr: SerdeEnumRepr,
    /// Is default.
    pub is_default: bool,
    /// Function supplied by `#[serde(default = "path")]`.
    pub default_path: Option<syn::Path>,
    /// Deny unknown fields.
    pub deny_unknown_fields: bool,
}

impl SerdeContainer {
    /// Parse a single serde attribute, currently supported attributes are:
    ///     * `rename_all = ...`
    ///     * `tag = ...`
    ///     * `content = ...`
    ///     * `untagged = ...`
    ///     * `default = ...`
    fn parse_attribute(
        &mut self,
        ident: &Ident,
        next: Cursor,
        deserializing: bool,
    ) -> syn::Result<()> {
        match ident.to_string().as_str() {
            "transparent" => self.transparent = true,
            "rename_all_fields" => {
                if let Some((literal, span)) = parse_rename(next, deserializing)? {
                    self.rename_all_fields = Some(
                        literal
                            .parse::<RenameRule>()
                            .map_err(|error| Error::new(span, error))?,
                    );
                }
            }
            "rename_all" => {
                if let Some((literal, span)) = parse_rename(next, deserializing)? {
                    self.rename_all = Some(
                        literal
                            .parse::<RenameRule>()
                            .map_err(|error| Error::new(span, error.to_string()))?,
                    );
                }
            }
            "tag" => {
                if let Some((literal, span)) = parse_next_lit_str(next) {
                    self.enum_repr = match &self.enum_repr {
                        SerdeEnumRepr::ExternallyTagged => {
                            SerdeEnumRepr::InternallyTagged { tag: literal }
                        }
                        SerdeEnumRepr::UnfinishedAdjacentlyTagged { content } => {
                            SerdeEnumRepr::AdjacentlyTagged {
                                tag: literal,
                                content: content.clone(),
                            }
                        }
                        SerdeEnumRepr::InternallyTagged { .. }
                        | SerdeEnumRepr::AdjacentlyTagged { .. } => {
                            return Err(Error::new(span, "Duplicate serde tag argument"));
                        }
                        SerdeEnumRepr::Untagged => {
                            return Err(Error::new(span, "Untagged enum cannot have tag"));
                        }
                    };
                }
            }
            "content" => {
                if let Some((literal, span)) = parse_next_lit_str(next) {
                    self.enum_repr = match &self.enum_repr {
                        SerdeEnumRepr::InternallyTagged { tag } => {
                            SerdeEnumRepr::AdjacentlyTagged {
                                tag: tag.clone(),
                                content: literal,
                            }
                        }
                        SerdeEnumRepr::ExternallyTagged => {
                            SerdeEnumRepr::UnfinishedAdjacentlyTagged { content: literal }
                        }
                        SerdeEnumRepr::AdjacentlyTagged { .. }
                        | SerdeEnumRepr::UnfinishedAdjacentlyTagged { .. } => {
                            return Err(Error::new(span, "Duplicate serde content argument"));
                        }
                        SerdeEnumRepr::Untagged => {
                            return Err(Error::new(span, "Untagged enum cannot have content"));
                        }
                    };
                }
            }
            "untagged" => {
                self.enum_repr = SerdeEnumRepr::Untagged;
            }
            "default" => {
                self.is_default = true;
                if let Some((literal, span)) = parse_next_lit_str(next) {
                    self.default_path =
                        Some(syn::parse_str(&literal).map_err(|error| Error::new(span, error))?);
                }
            }
            "deny_unknown_fields" => {
                self.deny_unknown_fields = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// Parse the attributes inside a `#[serde(...)]` container attribute.
    fn parse(&mut self, input: syn::parse::ParseStream, deserializing: bool) -> syn::Result<()> {
        input.step(|cursor| {
            let mut rest = *cursor;
            while let Some((tt, next)) = rest.token_tree() {
                if let TokenTree::Ident(ident) = tt {
                    self.parse_attribute(&ident, next, deserializing)?
                }

                rest = next;
            }
            Ok(((), rest))
        })?;

        Ok(())
    }
}

/// Parse field attributes using serialization names.
///
/// Returns `Ok(Some(SerdeValue))` if attributes are successfully parsed (even if no serde
/// attributes are present, in which case a default `SerdeValue` is returned),
/// or `Err` if parsing any serde attribute fails.
pub fn parse_value(attributes: &[Attribute]) -> Result<Option<SerdeValue>, Error> {
    parse_value_with_direction(attributes, false)
}

/// Parse field attributes for request deserialization.
///
/// `skip_serializing` does not omit an input field; `skip` and `skip_deserializing` do.
pub fn parse_value_for_deserialize(attributes: &[Attribute]) -> Result<Option<SerdeValue>, Error> {
    parse_value_with_direction(attributes, true)
}

fn parse_value_with_direction(
    attributes: &[Attribute],
    deserializing: bool,
) -> Result<Option<SerdeValue>, Error> {
    attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("serde"))
        .map(|serde_attribute| {
            serde_attribute.parse_args_with(|input: syn::parse::ParseStream| {
                SerdeValue::parse(input, deserializing)
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|parsed| {
            Some(
                parsed
                    .into_iter()
                    .fold(SerdeValue::default(), |mut acc, value| {
                        if value.skip {
                            acc.skip = value.skip;
                        }
                        if value.skip_serializing_if {
                            acc.skip_serializing_if = value.skip_serializing_if;
                        }
                        if value.rename.is_some() {
                            acc.rename = value.rename;
                        }
                        acc.aliases.extend(value.aliases);
                        if value.flatten {
                            acc.flatten = value.flatten;
                        }
                        if value.is_default {
                            acc.is_default = value.is_default;
                        }
                        if value.double_option {
                            acc.double_option = value.double_option;
                        }

                        acc
                    }),
            )
        })
}

/// Parse container attributes using the serialization `rename_all` rule.
///
/// Returns `Ok(Some(SerdeContainer))` if attributes are successfully parsed (even if no serde
/// attributes are present, in which case a default `SerdeContainer` is returned),
/// or `Err` if parsing any serde attribute fails.
pub fn parse_container(attributes: &[Attribute]) -> Result<Option<SerdeContainer>, Error> {
    parse_container_with_direction(attributes, false)
}

/// Parse container attributes using the deserialization `rename_all` rule.
pub fn parse_container_for_deserialize(
    attributes: &[Attribute],
) -> Result<Option<SerdeContainer>, Error> {
    parse_container_with_direction(attributes, true)
}

fn parse_container_with_direction(
    attributes: &[Attribute],
    deserializing: bool,
) -> Result<Option<SerdeContainer>, Error> {
    // Serde attributes form one container configuration, even when split across
    // several attributes. Keep the representation state while parsing each one.
    let mut container = SerdeContainer::default();
    for attribute in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
    {
        attribute.parse_args_with(|input: syn::parse::ParseStream| {
            container.parse(input, deserializing)
        })?;
    }
    if matches!(
        container.enum_repr,
        SerdeEnumRepr::UnfinishedAdjacentlyTagged { .. }
    ) {
        return Err(Error::new(
            proc_macro2::Span::call_site(),
            "serde content requires a tag",
        ));
    }
    Ok(Some(container))
}

#[cfg(test)]
mod tests {
    use syn::{Attribute, parse_quote};

    use super::case::RENAME_RULES;
    use super::{RenameRule, SerdeContainer, parse_container, parse_value};

    #[test]
    fn split_representation_rejects_duplicate_tags_and_missing_tags() {
        let duplicate: Vec<Attribute> = vec![
            parse_quote!(#[serde(tag = "one")]),
            parse_quote!(#[serde(tag = "two")]),
        ];
        assert!(
            parse_container(&duplicate)
                .unwrap_err()
                .to_string()
                .contains("Duplicate serde tag")
        );
        let missing: Vec<Attribute> = vec![parse_quote!(#[serde(content = "data")])];
        assert!(
            parse_container(&missing)
                .unwrap_err()
                .to_string()
                .contains("content requires a tag")
        );
    }

    #[test]
    fn test_serde_parse_value() {
        let skip_attribute: syn::Attribute = parse_quote! {
            #[serde(skip)]
        };
        let rename_attribute: syn::Attribute = parse_quote! {
            #[serde(rename = "new_name")]
        };
        let default_attribute: syn::Attribute = parse_quote! {
            #[serde(default)]
        };
        let flatten_attribute: syn::Attribute = parse_quote! {
            #[serde(flatten)]
        };
        let skip_serializing_if_attribute: syn::Attribute = parse_quote! {
            #[serde(skip_serializing_if = "Option::is_none")]
        };
        let attributes: &[Attribute] = &[
            skip_attribute,
            rename_attribute,
            default_attribute,
            flatten_attribute,
            skip_serializing_if_attribute,
        ];

        let result = parse_value(attributes).unwrap().unwrap();
        assert!(result.skip);
        assert_eq!(result.rename.unwrap(), "new_name");
        assert!(result.is_default);
        assert!(result.flatten);
        assert!(result.skip_serializing_if);
    }

    #[test]
    fn test_serde_parse_container() {
        let default_attribute_1: syn::Attribute = parse_quote! {
            #[serde(default)]
        };
        let default_attribute_2: syn::Attribute = parse_quote! {
            #[serde(default)]
        };
        let deny_unknown_fields_attribute: syn::Attribute = parse_quote! {
            #[serde(deny_unknown_fields)]
        };
        let unsupported_attribute: syn::Attribute = parse_quote! {
            #[serde(expecting = "...")]
        };
        let attributes: &[Attribute] = &[
            default_attribute_1,
            default_attribute_2,
            deny_unknown_fields_attribute,
            unsupported_attribute,
        ];

        let expected = SerdeContainer {
            is_default: true,
            deny_unknown_fields: true,
            ..Default::default()
        };

        let result = parse_container(attributes).unwrap().unwrap();
        assert_eq!(expected.is_default, result.is_default);
        assert_eq!(expected.deny_unknown_fields, result.deny_unknown_fields);
    }

    #[test]
    fn test_serde_rename_rule_from_str() {
        for (s, _) in RENAME_RULES {
            s.parse::<RenameRule>().unwrap();
        }
    }

    #[test]
    fn test_serde_parse_container_rename_all() {
        let rename_all_attribute: syn::Attribute = parse_quote! {
            #[serde(rename_all = "camelCase")]
        };
        let attributes: &[Attribute] = &[rename_all_attribute];

        let result = parse_container(attributes).unwrap().unwrap();
        assert_eq!(result.rename_all, Some(RenameRule::CamelCase));
    }

    #[test]
    fn test_serde_parse_container_untagged() {
        let untagged_attribute: syn::Attribute = parse_quote! {
            #[serde(untagged)]
        };
        let attributes: &[Attribute] = &[untagged_attribute];

        let result = parse_container(attributes).unwrap().unwrap();
        assert_eq!(result.enum_repr, super::SerdeEnumRepr::Untagged);
    }

    #[test]
    fn test_serde_parse_container_internally_tagged() {
        let tag_attribute: syn::Attribute = parse_quote! {
            #[serde(tag = "t")]
        };
        let attributes: &[Attribute] = &[tag_attribute];

        let result = parse_container(attributes).unwrap().unwrap();
        assert_eq!(
            result.enum_repr,
            super::SerdeEnumRepr::InternallyTagged {
                tag: "t".to_owned()
            }
        );
    }

    #[test]
    fn test_serde_parse_container_adjacently_tagged() {
        let tag_attribute: syn::Attribute = parse_quote! {
            #[serde(tag = "t", content = "c")]
        };
        let attributes: &[Attribute] = &[tag_attribute];

        let result = parse_container(attributes).unwrap().unwrap();
        assert_eq!(
            result.enum_repr,
            super::SerdeEnumRepr::AdjacentlyTagged {
                tag: "t".to_owned(),
                content: "c".to_owned()
            }
        );
    }
}

#[cfg(test)]
mod input_direction_tests {
    #[test]
    fn serialization_conditions_do_not_make_input_fields_optional() {
        let attrs = [syn::parse_quote!(#[serde(skip_serializing_if = "String::is_empty")])];
        assert!(
            super::parse_value(&attrs)
                .unwrap()
                .unwrap()
                .skip_serializing_if
        );
        assert!(
            !super::parse_value_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .skip_serializing_if
        );
    }

    #[test]
    fn only_input_skips_hide_request_fields() {
        for (attr, expected) in [
            (syn::parse_quote!(#[serde(skip_serializing)]), false),
            (syn::parse_quote!(#[serde(skip_deserializing)]), true),
            (syn::parse_quote!(#[serde(skip)]), true),
        ] {
            assert_eq!(
                super::parse_value_for_deserialize(&[attr])
                    .unwrap()
                    .unwrap()
                    .skip,
                expected
            );
        }
    }
}

#[cfg(test)]
mod directional_rename_tests {
    use super::*;

    #[test]
    fn field_names_select_the_requested_direction() {
        let attrs =
            [syn::parse_quote!(#[serde(rename(serialize = "output", deserialize = "input"))])];
        assert_eq!(
            parse_value(&attrs).unwrap().unwrap().rename.as_deref(),
            Some("output")
        );
        assert_eq!(
            parse_value_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .rename
                .as_deref(),
            Some("input")
        );
        let attrs = [syn::parse_quote!(#[serde(rename(serialize = "output"))])];
        assert_eq!(
            parse_value_for_deserialize(&attrs).unwrap().unwrap().rename,
            None
        );
        let attrs = [syn::parse_quote!(#[serde(rename(deserialize = "input"))])];
        assert_eq!(parse_value(&attrs).unwrap().unwrap().rename, None);
        let attrs = [syn::parse_quote!(#[serde(rename = "shared")])];
        assert_eq!(
            parse_value(&attrs).unwrap().unwrap().rename.as_deref(),
            Some("shared")
        );
        assert_eq!(
            parse_value_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .rename
                .as_deref(),
            Some("shared")
        );
    }

    #[test]
    fn container_names_select_the_requested_direction() {
        let attrs = [
            syn::parse_quote!(#[serde(rename_all(serialize = "snake_case", deserialize = "camelCase"))]),
        ];
        assert_eq!(
            parse_container(&attrs).unwrap().unwrap().rename_all,
            Some(RenameRule::SnakeCase)
        );
        assert_eq!(
            parse_container_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .rename_all,
            Some(RenameRule::CamelCase)
        );
        let attrs = [syn::parse_quote!(#[serde(rename_all(serialize = "snake_case"))])];
        assert_eq!(
            parse_container_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .rename_all,
            None
        );
        let attrs = [syn::parse_quote!(#[serde(rename_all = "camelCase")])];
        assert_eq!(
            parse_container(&attrs).unwrap().unwrap().rename_all,
            Some(RenameRule::CamelCase)
        );
        assert_eq!(
            parse_container_for_deserialize(&attrs)
                .unwrap()
                .unwrap()
                .rename_all,
            Some(RenameRule::CamelCase)
        );
    }
}
