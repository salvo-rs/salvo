use std::mem;

use proc_macro2::{Ident, TokenStream};
use quote::{ToTokens, quote};
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::token::Comma;
use syn::{LitStr, Token, Type, TypePath, WherePredicate, parenthesized, token};

use super::{Feature, Parse, impl_get_name};
use crate::parameter::{self, ParameterStyle};
use crate::schema_type::SchemaFormat;
use crate::serde_util::RenameRule;
use crate::type_tree::{GenericType, TypeTree};
use crate::{AnyValue, Array, DiagLevel, DiagResult, Diagnostic, TryToTokens, parse_utils, schema};

#[derive(Clone, Debug)]
pub(crate) struct Example(AnyValue);

impl Parse for Example {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || AnyValue::parse_any(input)).map(Self)
    }
}

impl ToTokens for Example {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}

impl From<Example> for Feature {
    fn from(value: Example) -> Self {
        Self::Example(value)
    }
}
impl_get_name!(Example = "example");

#[derive(Clone, Debug)]
pub(crate) struct Examples(Vec<AnyValue>);

impl Parse for Examples {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        let examples;
        parenthesized!(examples in input);

        Ok(Self(
            Punctuated::<AnyValue, Token![,]>::parse_terminated_with(
                &examples,
                AnyValue::parse_any,
            )?
            .into_iter()
            .collect(),
        ))
    }
}

impl ToTokens for Examples {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        if self.0.is_empty() {
            let oapi = crate::oapi_crate();
            tokens.extend(quote! {
                ::std::iter::empty::<#oapi::oapi::__private::serde_json::Value>()
            });
        } else {
            let examples = Array::Borrowed(&self.0).to_token_stream();
            examples.to_tokens(tokens);
        }
    }
}

impl From<Examples> for Feature {
    fn from(value: Examples) -> Self {
        Self::Examples(value)
    }
}
impl_get_name!(Examples = "examples");

#[derive(Clone, Debug)]
pub(crate) struct Default(pub(crate) Option<AnyValue>);
impl Default {
    pub(crate) fn new_default_trait(field_ident: syn::Member) -> Self {
        Self(Some(AnyValue::new_default_trait(field_ident)))
    }
}
impl Parse for Default {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        if input.peek(syn::Token![=]) {
            parse_utils::parse_next(input, || AnyValue::parse_any(input)).map(|any| Self(Some(any)))
        } else {
            Ok(Self(None))
        }
    }
}
impl ToTokens for Default {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        match &self.0 {
            Some(inner) => tokens.extend(quote! {Some(#inner)}),
            None => tokens.extend(quote! {None}),
        }
    }
}
impl From<self::Default> for Feature {
    fn from(value: self::Default) -> Self {
        Self::Default(value)
    }
}
impl_get_name!(Default = "default");

#[derive(Clone, Debug)]
pub(crate) struct Inline(pub(crate) bool);
impl Parse for Inline {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl From<bool> for Inline {
    fn from(value: bool) -> Self {
        Self(value)
    }
}
impl From<Inline> for Feature {
    fn from(value: Inline) -> Self {
        Self::Inline(value)
    }
}
impl_get_name!(Inline = "inline");

#[derive(Clone, Debug)]
pub(crate) struct Flatten(pub(crate) bool);
impl Parse for Flatten {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl From<bool> for Flatten {
    fn from(value: bool) -> Self {
        Self(value)
    }
}
impl From<Flatten> for Feature {
    fn from(value: Flatten) -> Self {
        Self::Flatten(value)
    }
}
impl_get_name!(Flatten = "flatten");

#[derive(Default, Clone, Debug)]
pub(crate) struct XmlAttr(pub(crate) schema::XmlAttr);
impl XmlAttr {
    /// Split [`XmlAttr`] for [`GenericType::Vec`] returning tuple of [`XmlAttr`]s where first
    /// one is for a vec and second one is for object field.
    pub(crate) fn split_for_vec(
        &mut self,
        type_tree: &TypeTree,
    ) -> DiagResult<(Option<Self>, Option<Self>)> {
        if matches!(type_tree.generic_type, Some(GenericType::Vec)) {
            let mut value_xml = mem::take(self);
            let vec_xml = schema::XmlAttr::with_wrapped(
                mem::take(&mut value_xml.0.is_wrapped),
                mem::take(&mut value_xml.0.wrap_name),
            );

            Ok((Some(Self(vec_xml)), Some(value_xml)))
        } else {
            Self::validate_xml(&self.0)?;

            Ok((None, Some(mem::take(self))))
        }
    }

    #[inline]
    fn validate_xml(xml: &schema::XmlAttr) -> DiagResult<()> {
        if let Some(wrapped_ident) = xml.is_wrapped.as_ref() {
            Err(Diagnostic::spanned(
                wrapped_ident.span(),
                DiagLevel::Error,
                "cannot use `wrapped` attribute in non slice field type",
            )
            .help("Try removing `wrapped` attribute or make your field `Vec`"))
        } else {
            Ok(())
        }
    }
}
impl Parse for XmlAttr {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        let xml;
        parenthesized!(xml in input);
        xml.parse::<schema::XmlAttr>().map(Self)
    }
}
impl ToTokens for XmlAttr {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<XmlAttr> for Feature {
    fn from(value: XmlAttr) -> Self {
        Self::XmlAttr(value)
    }
}
impl_get_name!(XmlAttr = "xml");

#[derive(Clone, Debug)]
pub(crate) struct Format(pub(crate) SchemaFormat<'static>);
impl Parse for Format {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<SchemaFormat>()).map(Self)
    }
}
impl TryToTokens for Format {
    fn try_to_tokens(&self, stream: &mut TokenStream) -> DiagResult<()> {
        stream.extend(self.0.try_to_token_stream()?);
        Ok(())
    }
}
impl From<Format> for Feature {
    fn from(value: Format) -> Self {
        Self::Format(value)
    }
}
impl_get_name!(Format = "format");

#[derive(Clone, Debug)]
pub(crate) struct ValueType(pub(crate) syn::Type);
impl ValueType {
    /// Create [`TypeTree`] from current [`syn::Type`].
    pub(crate) fn as_type_tree(&self) -> DiagResult<TypeTree<'_>> {
        TypeTree::from_type(&self.0)
    }
}
impl Parse for ValueType {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<syn::Type>()).map(Self)
    }
}
impl From<ValueType> for Feature {
    fn from(value: ValueType) -> Self {
        Self::ValueType(value)
    }
}
impl_get_name!(ValueType = "value_type");

#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteOnly(pub(crate) bool);
impl Parse for WriteOnly {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for WriteOnly {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<WriteOnly> for Feature {
    fn from(value: WriteOnly) -> Self {
        Self::WriteOnly(value)
    }
}
impl_get_name!(WriteOnly = "write_only");

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadOnly(pub(crate) bool);
impl Parse for ReadOnly {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for ReadOnly {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<ReadOnly> for Feature {
    fn from(value: ReadOnly) -> Self {
        Self::ReadOnly(value)
    }
}
impl_get_name!(ReadOnly = "read_only");

#[derive(Clone, Debug)]
pub(crate) struct Name(pub(crate) String);
impl Parse for Name {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next_path_or_lit_str(input).map(Self)
    }
}
impl ToTokens for Name {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<Name> for Feature {
    fn from(value: Name) -> Self {
        Self::Name(value)
    }
}
impl_get_name!(Name = "name");

#[derive(Clone, Debug)]
pub(crate) struct Title(pub(crate) String);
impl Parse for Title {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next_lit_str(input).map(Self)
    }
}
impl ToTokens for Title {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<Title> for Feature {
    fn from(value: Title) -> Self {
        Self::Title(value)
    }
}
impl_get_name!(Title = "title");

#[derive(Clone, Copy, Debug)]
pub(crate) struct Nullable(pub(crate) bool);
impl Nullable {
    pub(crate) fn new() -> Self {
        Self(true)
    }

    pub(crate) fn value(self) -> bool {
        self.0
    }

    pub(crate) fn into_schema_type_token_stream(self) -> TokenStream {
        if self.0 {
            let oapi = crate::oapi_crate();
            quote! {#oapi::oapi::schema::BasicType::Null}
        } else {
            TokenStream::new()
        }
    }
}
impl Parse for Nullable {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for Nullable {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}
impl From<Nullable> for Feature {
    fn from(value: Nullable) -> Self {
        Self::Nullable(value)
    }
}
impl_get_name!(Nullable = "nullable");

#[derive(Clone, Debug)]
pub(crate) struct Rename(pub(crate) String);
impl Rename {
    pub(crate) fn into_value(self) -> String {
        self.0
    }
}
impl Parse for Rename {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next_path_or_lit_str(input).map(Self)
    }
}
impl ToTokens for Rename {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}

impl From<Rename> for Feature {
    fn from(value: Rename) -> Self {
        Self::Rename(value)
    }
}
impl_get_name!(Rename = "rename");

#[derive(PartialEq, Eq, Copy, Clone, Debug)]
pub(crate) struct RenameAll(pub(crate) RenameRule);
impl RenameAll {
    pub(crate) fn to_rename_rule(self) -> RenameRule {
        self.0
    }
}
impl Parse for RenameAll {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        let litstr = parse_utils::parse_next(input, || input.parse::<LitStr>())?;

        litstr
            .value()
            .parse::<RenameRule>()
            .map_err(|error| syn::Error::new(litstr.span(), error.to_string()))
            .map(Self)
    }
}
impl From<RenameAll> for Feature {
    fn from(value: RenameAll) -> Self {
        Self::RenameAll(value)
    }
}
impl_get_name!(RenameAll = "rename_all");

#[derive(Clone, Debug)]
pub(crate) struct DefaultStyle(pub(crate) ParameterStyle);
impl From<ParameterStyle> for DefaultStyle {
    fn from(style: ParameterStyle) -> Self {
        Self(style)
    }
}
impl Parse for DefaultStyle {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<ParameterStyle>().map(Self))
    }
}
impl ToTokens for DefaultStyle {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens)
    }
}
impl From<DefaultStyle> for Feature {
    fn from(value: DefaultStyle) -> Self {
        Self::DefaultStyle(value)
    }
}
impl_get_name!(DefaultStyle = "default_style");

#[derive(Clone, Debug)]
pub(crate) struct Style(pub(crate) ParameterStyle);
impl From<ParameterStyle> for Style {
    fn from(style: ParameterStyle) -> Self {
        Self(style)
    }
}
impl Parse for Style {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<ParameterStyle>().map(Self))
    }
}
impl ToTokens for Style {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens)
    }
}
impl From<Style> for Feature {
    fn from(value: Style) -> Self {
        Self::Style(value)
    }
}
impl_get_name!(Style = "style");

#[derive(Clone, Debug)]
pub(crate) struct AllowReserved(pub(crate) bool);
impl Parse for AllowReserved {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for AllowReserved {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens)
    }
}
impl From<AllowReserved> for Feature {
    fn from(value: AllowReserved) -> Self {
        Self::AllowReserved(value)
    }
}
impl_get_name!(AllowReserved = "allow_reserved");

#[derive(Clone, Debug)]
pub(crate) struct Explode(pub(crate) bool);
impl Parse for Explode {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for Explode {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens)
    }
}
impl From<Explode> for Feature {
    fn from(value: Explode) -> Self {
        Self::Explode(value)
    }
}
impl_get_name!(Explode = "explode");

#[derive(Clone, Debug)]
pub(crate) struct DefaultParameterIn(pub(crate) parameter::ParameterIn);
impl Parse for DefaultParameterIn {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<parameter::ParameterIn>().map(Self))
    }
}
impl ToTokens for DefaultParameterIn {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens);
    }
}
impl From<DefaultParameterIn> for Feature {
    fn from(value: DefaultParameterIn) -> Self {
        Self::DefaultParameterIn(value)
    }
}
impl_get_name!(DefaultParameterIn = "default_parameter_in");

#[derive(Clone, Debug)]
pub(crate) struct ParameterIn(pub(crate) parameter::ParameterIn);
impl Parse for ParameterIn {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<parameter::ParameterIn>().map(Self))
    }
}
impl ToTokens for ParameterIn {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens);
    }
}
impl From<ParameterIn> for Feature {
    fn from(value: ParameterIn) -> Self {
        Self::ParameterIn(value)
    }
}
impl_get_name!(ParameterIn = "parameter_in");

/// Specify names of unnamed fields with `names(...) attribute for `ToParameters` derive.
#[derive(Clone, Debug)]
pub(crate) struct ToParametersNames(pub(crate) Vec<String>);
impl ToParametersNames {
    pub(crate) fn into_values(self) -> Vec<String> {
        self.0
    }
}
impl Parse for ToParametersNames {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        Ok(Self(
            parse_utils::parse_punctuated_within_parenthesis::<LitStr>(input)?
                .iter()
                .map(LitStr::value)
                .collect(),
        ))
    }
}
impl From<ToParametersNames> for Feature {
    fn from(value: ToParametersNames) -> Self {
        Self::ToParametersNames(value)
    }
}
impl_get_name!(ToParametersNames = "names");

#[derive(Clone, Debug)]
pub(crate) struct SchemaWith(pub(crate) TypePath);
impl Parse for SchemaWith {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || input.parse::<TypePath>().map(Self))
    }
}
impl ToTokens for SchemaWith {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let path = &self.0;
        tokens.extend(quote! {
            #path()
        })
    }
}
impl From<SchemaWith> for Feature {
    fn from(value: SchemaWith) -> Self {
        Self::SchemaWith(value)
    }
}
impl_get_name!(SchemaWith = "schema_with");

#[derive(Clone, Debug)]
pub(crate) struct Bound(pub(crate) Vec<WherePredicate>);
impl Parse for Bound {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_next(input, || {
            let input: LitStr = input.parse()?;
            input
                .parse_with(Punctuated::<WherePredicate, token::Comma>::parse_terminated)
                .map(|p| Self(p.into_iter().collect()))
        })
    }
}
impl TryToTokens for Bound {
    fn try_to_tokens(&self, _tokens: &mut TokenStream) -> DiagResult<()> {
        Ok(())
    }
}
impl From<Bound> for Feature {
    fn from(value: Bound) -> Self {
        Self::Bound(value)
    }
}
impl_get_name!(Bound = "bound");

#[derive(Eq, PartialEq, Clone, Debug)]
pub(crate) struct SkipBound(pub(crate) bool);
impl Parse for SkipBound {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for SkipBound {
    fn to_tokens(&self, _tokens: &mut TokenStream) {}
}
impl From<SkipBound> for Feature {
    fn from(value: SkipBound) -> Self {
        Self::SkipBound(value)
    }
}
impl_get_name!(SkipBound = "skip_bound");

#[derive(Clone, Debug)]
pub(crate) struct Description(pub(crate) parse_utils::LitStrOrExpr);
impl Parse for Description {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_next_lit_str_or_expr(input).map(Self)
    }
}
impl ToTokens for Description {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens);
    }
}
impl From<String> for Description {
    fn from(value: String) -> Self {
        Self(value.into())
    }
}
impl From<Description> for Feature {
    fn from(value: Description) -> Self {
        Self::Description(value)
    }
}
impl_get_name!(Description = "description");

/// Deprecated feature parsed from macro attributes.
///
/// This feature supports only syntax parsed from salvo_oapi specific macro attributes, it does not
/// support Rust `#[deprecated]` attribute.
#[derive(Clone, Debug)]
pub(crate) struct Deprecated(pub(crate) bool);
impl Parse for Deprecated {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for Deprecated {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let deprecated: crate::Deprecated = self.0.into();
        deprecated.to_tokens(tokens);
    }
}
impl From<Deprecated> for Feature {
    fn from(value: Deprecated) -> Self {
        Self::Deprecated(value)
    }
}

impl_get_name!(Deprecated = "deprecated");

/// Skip feature parsed from macro attributes.
#[derive(Clone, Debug)]
pub(crate) struct Skip(pub(crate) bool);
impl Parse for Skip {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl From<bool> for Skip {
    fn from(value: bool) -> Self {
        Self(value)
    }
}
impl From<Skip> for Feature {
    fn from(value: Skip) -> Self {
        Self::Skip(value)
    }
}

impl_get_name!(Skip = "skip");

#[derive(Clone, Debug)]
pub(crate) struct AdditionalProperties(pub(crate) bool);
impl Parse for AdditionalProperties {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for AdditionalProperties {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        let additional_properties = &self.0;
        tokens.extend(quote!(
            #oapi::oapi::schema::AdditionalProperties::FreeForm(
                #additional_properties
            )
        ))
    }
}
impl_get_name!(AdditionalProperties = "additional_properties");

impl From<AdditionalProperties> for Feature {
    fn from(value: AdditionalProperties) -> Self {
        Self::AdditionalProperties(value)
    }
}
#[derive(Clone, Debug)]
pub(crate) struct Required(pub(crate) bool);
impl Required {
    pub(crate) fn is_true(&self) -> bool {
        self.0
    }
}
impl Parse for Required {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_bool_or_true(input).map(Self)
    }
}
impl ToTokens for Required {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens)
    }
}
impl From<crate::Required> for Required {
    fn from(value: crate::Required) -> Self {
        if value == crate::Required::True {
            Self(true)
        } else {
            Self(false)
        }
    }
}
impl From<bool> for Required {
    fn from(value: bool) -> Self {
        Self(value)
    }
}
impl From<Required> for Feature {
    fn from(value: Required) -> Self {
        Self::Required(value)
    }
}
impl_get_name!(Required = "required");

#[derive(Clone, Debug)]
pub(crate) struct Alias {
    pub(crate) name: String,
    pub(crate) ty: Type,
}

// impl Alias {
//     pub(crate) fn get_lifetimes(&self) -> Result<impl Iterator<Item = &GenericArgument>,
// Diagnostic> {         fn lifetimes_from_type(ty: &Type) -> Result<impl Iterator<Item =
// &GenericArgument>, Diagnostic> {             match ty {
//                 Type::Path(type_path) => Ok(type_path
//                     .path
//                     .segments
//                     .iter()
//                     .flat_map(|segment| match &segment.arguments {
//                         PathArguments::AngleBracketed(angle_bracketed_args) => {
//                             Some(angle_bracketed_args.args.iter())
//                         }
//                         _ => None,
//                     })
//                     .flatten()
//                     .flat_map(|arg| match arg {
//                         GenericArgument::Type(type_argument) => {
//                             lifetimes_from_type(type_argument).map(|iter|
// iter.collect::<Vec<_>>())                         }
//                         _ => Ok(vec![arg]),
//                     })
//                     .flat_map(|args| args.into_iter().filter(|generic_arg| matches!(generic_arg,
// syn::GenericArgument::Lifetime(lifetime) if lifetime.ident != "'static"))),
// ),                 _ => Err(Diagnostic::spanned(ty.span(),DiagLevel::Error, "AliasSchema
// `get_lifetimes` only supports syn::TypePath types"))             }
//         }

//         lifetimes_from_type(&self.ty)
//     }
// }

impl syn::parse::Parse for Alias {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let name = input.parse::<Ident>()?;
        input.parse::<Token![=]>()?;

        Ok(Self {
            name: name.to_string(),
            ty: input.parse::<Type>()?,
        })
    }
}

// pub(super) fn parse_aliases(attributes: &[Attribute]) -> DiagResult<Option<Punctuated<Alias,
// Comma>>> {     attributes
//         .iter()
//         .find(|attribute| attribute.path().is_ident("aliases"))
//         .map(|aliases| aliases.parse_args_with(Punctuated::<Alias, Comma>::parse_terminated))
//         .transpose()
//         .map_err(Into::into)
// }

#[derive(Default, Clone, Debug)]
pub(crate) struct Aliases(pub(crate) Punctuated<Alias, Comma>);

impl Parse for Aliases {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self> {
        parse_utils::parse_punctuated_within_parenthesis(input).map(Self)
    }
}

// impl ToTokens for Aliases {
//     fn to_tokens(&self, stream: &mut TokenStream) {
//         stream.extend(self.0.to_token_stream())
//     }
// }

impl From<Aliases> for Feature {
    fn from(value: Aliases) -> Self {
        Self::Aliases(value)
    }
}
impl_get_name!(Aliases = "aliases");

#[derive(Clone, Debug)]
pub(crate) struct ContentEncoding(String);

impl Parse for ContentEncoding {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_next_lit_str(input).map(Self)
    }
}

impl ToTokens for ContentEncoding {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens);
    }
}

impl_get_name!(ContentEncoding = "content_encoding");

impl From<ContentEncoding> for Feature {
    fn from(value: ContentEncoding) -> Self {
        Self::ContentEncoding(value)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ContentMediaType(String);

impl Parse for ContentMediaType {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_next_lit_str(input).map(Self)
    }
}

impl ToTokens for ContentMediaType {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.0.to_tokens(tokens);
    }
}

impl From<ContentMediaType> for Feature {
    fn from(value: ContentMediaType) -> Self {
        Self::ContentMediaType(value)
    }
}

impl_get_name!(ContentMediaType = "content_media_type");

/// Discriminator feature for enum schemas.
///
/// Parses: `discriminator(property_name = "type", mapping(("variant1" =
/// "#/components/schemas/Variant1"), ...))`
#[derive(Clone, Debug)]
pub(crate) struct Discriminator {
    pub(crate) property_name: String,
    pub(crate) mapping: Vec<(String, String)>,
}

impl Parse for Discriminator {
    fn parse(input: ParseStream, _: Ident) -> syn::Result<Self> {
        let content;
        parenthesized!(content in input);

        let mut property_name = String::new();
        let mut mapping = Vec::new();

        while !content.is_empty() {
            let ident = content.parse::<Ident>()?;
            let name = ident.to_string();

            match name.as_str() {
                "property_name" => {
                    content.parse::<Token![=]>()?;
                    property_name = content.parse::<LitStr>()?.value();
                }
                "mapping" => {
                    let mapping_content;
                    parenthesized!(mapping_content in content);
                    let pairs: Punctuated<(String, String), Token![,]> =
                        Punctuated::parse_terminated_with(&mapping_content, |inner| {
                            let key = inner.parse::<LitStr>()?.value();
                            inner.parse::<Token![=]>()?;
                            let value = inner.parse::<LitStr>()?.value();
                            Ok((key, value))
                        })?;
                    mapping = pairs.into_iter().collect();
                }
                unexpected => {
                    return Err(syn::Error::new(
                        ident.span(),
                        format!(
                            "unexpected identifier `{unexpected}`, expected one of: property_name, mapping"
                        ),
                    ));
                }
            }

            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            property_name,
            mapping,
        })
    }
}

impl ToTokens for Discriminator {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        let property_name = &self.property_name;

        if self.mapping.is_empty() {
            tokens.extend(quote! {
                #oapi::oapi::schema::Discriminator::new(#property_name)
            });
        } else {
            let mapping_inserts = self.mapping.iter().map(|(key, value)| {
                quote! {
                    __discriminator.mapping.insert(#key.to_owned(), #value.to_owned());
                }
            });

            tokens.extend(quote! {
                {
                    let mut __discriminator = #oapi::oapi::schema::Discriminator::new(#property_name);
                    #(#mapping_inserts)*
                    __discriminator
                }
            });
        }
    }
}

impl From<Discriminator> for Feature {
    fn from(value: Discriminator) -> Self {
        Self::Discriminator(value)
    }
}
impl_get_name!(Discriminator = "discriminator");

/// Ignore feature parsed from macro attributes.
#[derive(Clone, Debug)]
pub(crate) struct Ignore(pub(crate) parse_utils::LitBoolOrExprPath);

impl Parse for Ignore {
    fn parse(input: syn::parse::ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        parse_utils::parse_next_literal_bool_or_call(input).map(Self)
    }
}

impl ToTokens for Ignore {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(self.0.to_token_stream())
    }
}

impl From<Ignore> for Feature {
    fn from(value: Ignore) -> Self {
        Self::Ignore(value)
    }
}

impl From<bool> for Ignore {
    fn from(value: bool) -> Self {
        Self(value.into())
    }
}

impl_get_name!(Ignore = "ignore");

// Nothing to parse, it is considered to be set when attribute itself is parsed via
// `parse_features!`.
#[derive(Clone, Debug)]
pub(crate) struct NoRecursion;

impl Parse for NoRecursion {
    fn parse(_: syn::parse::ParseStream, _: Ident) -> syn::Result<Self>
    where
        Self: std::marker::Sized,
    {
        Ok(Self)
    }
}

impl ToTokens for NoRecursion {
    fn to_tokens(&self, _tokens: &mut TokenStream) {}
}

impl From<NoRecursion> for Feature {
    fn from(value: NoRecursion) -> Self {
        Self::NoRecursion(value)
    }
}
impl_get_name!(NoRecursion = "no_recursion");
