use std::borrow::Cow;
use std::ops::Deref;

use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Delimiter, Group, Punct, Span, TokenStream};
use quote::{ToTokens, TokenStreamExt, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, ExprPath, FnArg, Ident, Lit, LitStr, Member, PatType, Receiver, Token, Type,
    TypePath,
};

use crate::feature::attributes;
use crate::{Diagnostic, RenameRule, SerdeContainer, SerdeValue, parse_utils};

#[allow(dead_code)]
pub(crate) enum InputType<'a> {
    Request(&'a PatType),
    Depot(&'a PatType),
    Response(&'a PatType),
    FlowCtrl(&'a PatType),
    ConnCtrl(&'a PatType),
    Unknown,
    Receiver(&'a Receiver),
    NoReference(&'a PatType),
}

// https://github.com/bkchr/proc-macro-crate/issues/14
// These crates declare an `extern crate self as ...` alias too, so the same
// absolute path works both inside the defining crate and in downstream tests.
fn dependency_path(name: &str) -> syn::Path {
    let ident = Ident::new(name, Span::call_site());
    syn::parse_quote!(::#ident)
}

pub(crate) fn oapi_crate() -> syn::Path {
    match crate_name("salvo-oapi") {
        Ok(oapi) => match oapi {
            FoundCrate::Itself => dependency_path("salvo_oapi"),
            FoundCrate::Name(name) => dependency_path(&name),
        },
        Err(_) => salvo_crate(),
    }
}
// https://github.com/bkchr/proc-macro-crate/issues/14
pub(crate) fn salvo_crate() -> syn::Path {
    match crate_name("salvo") {
        Ok(salvo) => match salvo {
            FoundCrate::Itself => dependency_path("salvo"),
            FoundCrate::Name(name) => dependency_path(&name),
        },
        Err(_) => match crate_name("salvo_core") {
            Ok(salvo) => match salvo {
                FoundCrate::Itself => dependency_path("salvo_core"),
                FoundCrate::Name(name) => dependency_path(&name),
            },
            Err(_) => dependency_path("salvo"),
        },
    }
}

/// Remove syntactic groups introduced by parentheses or macro_rules type fragments.
pub(crate) fn unwrapped_type(mut ty: &Type) -> &Type {
    loop {
        ty = match ty {
            Type::Group(group) => &group.elem,
            Type::Paren(paren) => &paren.elem,
            _ => return ty,
        };
    }
}

pub(crate) fn parse_input_type(input: &FnArg) -> InputType<'_> {
    if let FnArg::Typed(p) = input {
        if let Type::Reference(ty) = unwrapped_type(&p.ty) {
            if let syn::Type::Path(nty) = unwrapped_type(&ty.elem) {
                // the last ident for path type is the real type
                // such as:
                // `::std::vec::Vec` is `Vec`
                // `Vec` is `Vec`
                let ident = &nty
                    .path
                    .segments
                    .last()
                    .expect("path segments is empty")
                    .ident;
                if ident == "Request" {
                    InputType::Request(p)
                } else if ident == "Response" {
                    InputType::Response(p)
                } else if ident == "Depot" {
                    InputType::Depot(p)
                } else if ident == "FlowCtrl" {
                    InputType::FlowCtrl(p)
                } else if ident == "ConnCtrl" {
                    InputType::ConnCtrl(p)
                } else {
                    InputType::Unknown
                }
            } else {
                InputType::Unknown
            }
        } else {
            InputType::NoReference(p)
        }
    } else if let FnArg::Receiver(r) = input {
        InputType::Receiver(r)
    } else {
        // like self on fn
        InputType::Unknown
    }
}

/// Replace every named lifetime in a type path with the elided `'_`, leaving
/// `'static` intact, so the type can be used in an `Extractible` bound without
/// carrying caller lifetimes. Operates on the AST via [`VisitMut`] rather than
/// re-parsing a stringified type, which avoids a per-call regex compile, the
/// previous incorrect rewriting of `'static`, and the parse `expect` panic.
pub(crate) fn omit_type_path_lifetimes(ty_path: &TypePath) -> TypePath {
    struct ElideLifetimes {
        elided: syn::Lifetime,
    }
    impl syn::visit_mut::VisitMut for ElideLifetimes {
        fn visit_lifetime_mut(&mut self, lifetime: &mut syn::Lifetime) {
            if lifetime.ident != "static" {
                *lifetime = self.elided.clone();
            }
        }
        fn visit_macro_mut(&mut self, mac: &mut syn::Macro) {
            // `VisitMut` does not parse macro bodies, so a lifetime carried inside a
            // type macro (e.g. `JsonBody<borrowed!('a)>`) would otherwise survive.
            // Rewrite the raw tokens so it is elided like any other.
            let tokens = std::mem::take(&mut mac.tokens);
            mac.tokens = elide_lifetimes_in_tokens(tokens, &self.elided);
        }
    }
    let mut ty_path = ty_path.clone();
    syn::visit_mut::VisitMut::visit_type_path_mut(
        &mut ElideLifetimes {
            elided: syn::parse_quote!('_),
        },
        &mut ty_path,
    );
    ty_path
}

/// Rewrite lifetime tokens (`'name`, except `'static`) to the elided `'_` inside a
/// raw token stream, recursing through groups. Used for macro bodies that
/// [`VisitMut`] does not descend into.
fn elide_lifetimes_in_tokens(tokens: TokenStream, elided: &syn::Lifetime) -> TokenStream {
    use proc_macro2::TokenTree;

    let mut out = TokenStream::new();
    let mut iter = tokens.into_iter().peekable();
    while let Some(tt) = iter.next() {
        match tt {
            TokenTree::Group(group) => {
                let inner = elide_lifetimes_in_tokens(group.stream(), elided);
                let mut new_group = Group::new(group.delimiter(), inner);
                new_group.set_span(group.span());
                out.extend([TokenTree::Group(new_group)]);
            }
            TokenTree::Punct(punct) if punct.as_char() == '\'' => {
                // A lifetime is an apostrophe immediately followed by an identifier.
                if let Some(TokenTree::Ident(ident)) = iter.peek()
                    && *ident != "static"
                {
                    elided.to_tokens(&mut out);
                    iter.next(); // consume the lifetime name
                    continue;
                }
                out.extend([TokenTree::Punct(punct)]);
            }
            other => out.extend([other]),
        }
    }
    out
}

pub(crate) trait TryToTokens {
    fn try_to_tokens(&self, tokens: &mut TokenStream) -> DiagResult<()>;
    fn try_to_token_stream(&self) -> DiagResult<TokenStream> {
        let mut tokens = TokenStream::new();
        match self.try_to_tokens(&mut tokens) {
            Ok(()) => Ok(tokens),
            Err(diag) => Err(diag),
        }
    }
}

pub(crate) type DiagResult<T> = Result<T, Diagnostic>;

/// Check whether either serde `container_rule` or `field_rule` has _`default`_ attribute set.
#[inline]
pub(crate) fn is_default(
    container_rules: Option<&SerdeContainer>,
    field_rule: Option<&SerdeValue>,
) -> bool {
    container_rules.map(|rule| rule.is_default).unwrap_or(false)
        || field_rule.map(|rule| rule.is_default).unwrap_or(false)
}

/// Find `#[deprecated]` attribute from given attributes. Typically derive type attributes
/// or field attributes of struct.
pub(crate) fn get_deprecated(attributes: &[Attribute]) -> Option<crate::Deprecated> {
    if attributes
        .iter()
        .any(|attr| attr.path().is_ident("deprecated"))
    {
        Some(Deprecated::True)
    } else {
        None
    }
}

/// Check whether field is required based on following rules.
///
/// * If field has not serde's `skip_serializing_if`
/// * Field is not default
pub(crate) fn is_required(
    field_rule: Option<&SerdeValue>,
    container_rules: Option<&SerdeContainer>,
) -> bool {
    !field_rule
        .map(|rule| rule.skip_serializing_if)
        .unwrap_or(false)
        && !field_rule.map(|rule| rule.double_option).unwrap_or(false)
        && !is_default(container_rules, field_rule)
}

/// Tokenizes slice or Vec of tokenizable items as array either with reference (`&[...]`)
/// or without correctly to OpenAPI JSON.
#[derive(Debug)]
pub(crate) enum Array<'a, T>
where
    T: Sized + ToTokens,
{
    Owned(Vec<T>),
    #[allow(dead_code)]
    Borrowed(&'a [T]),
}

impl<T> Array<'_, T> where T: ToTokens + Sized {}

impl<V> FromIterator<V> for Array<'_, V>
where
    V: Sized + ToTokens,
{
    fn from_iter<T: IntoIterator<Item = V>>(iter: T) -> Self {
        Self::Owned(iter.into_iter().collect())
    }
}

impl<T> Deref for Array<'_, T>
where
    T: Sized + ToTokens,
{
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(vec) => vec.as_slice(),
            Self::Borrowed(slice) => slice,
        }
    }
}

impl<T> ToTokens for Array<'_, T>
where
    T: Sized + ToTokens,
{
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let values = match self {
            Self::Owned(values) => values.iter(),
            Self::Borrowed(values) => values.iter(),
        };

        tokens.append(Group::new(
            Delimiter::Bracket,
            values
                .fold(Punctuated::new(), |mut punctuated, item| {
                    punctuated.push_value(item);
                    punctuated.push_punct(Punct::new(',', proc_macro2::Spacing::Alone));

                    punctuated
                })
                .to_token_stream(),
        ));
    }
}

#[derive(Debug)]
pub(crate) enum Deprecated {
    True,
    False,
}

impl From<bool> for Deprecated {
    fn from(bool: bool) -> Self {
        if bool { Self::True } else { Self::False }
    }
}

impl ToTokens for Deprecated {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        tokens.extend(match self {
            Self::False => quote! { #oapi::oapi::Deprecated::False },
            Self::True => quote! { #oapi::oapi::Deprecated::True },
        })
    }
}

#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Required {
    True,
    False,
}

impl From<bool> for Required {
    fn from(bool: bool) -> Self {
        if bool { Self::True } else { Self::False }
    }
}

impl From<attributes::Required> for Required {
    fn from(value: attributes::Required) -> Self {
        let attributes::Required(required) = value;
        Self::from(required)
    }
}

impl ToTokens for Required {
    fn to_tokens(&self, stream: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        stream.extend(match self {
            Self::False => quote! { #oapi::oapi::Required::False },
            Self::True => quote! { #oapi::oapi::Required::True },
        })
    }
}

#[allow(dead_code)]
#[derive(Default, Debug)]
pub(crate) struct ExternalDocs {
    url: String,
    description: Option<String>,
}

impl Parse for ExternalDocs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        const EXPECTED_ATTRIBUTE: &str = "unexpected attribute, expected any of: url, description";

        let mut external_docs = Self::default();

        while !input.is_empty() {
            let ident = input.parse::<Ident>().map_err(|error| {
                syn::Error::new(error.span(), format!("{EXPECTED_ATTRIBUTE}, {error}"))
            })?;
            let attr_name = &*ident.to_string();

            match attr_name {
                "url" => {
                    external_docs.url = parse_utils::parse_next_lit_str(input)?;
                }
                "description" => {
                    external_docs.description = Some(parse_utils::parse_next_lit_str(input)?);
                }
                _ => return Err(syn::Error::new(ident.span(), EXPECTED_ATTRIBUTE)),
            }

            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(external_docs)
    }
}

impl ToTokens for ExternalDocs {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        let url = &self.url;
        tokens.extend(quote! {
            #oapi::oapi::external_docs::ExternalDocsBuilder::new()
                .url(#url)
        });

        if let Some(ref description) = self.description {
            tokens.extend(quote! {
                .description(#description)
            });
        }
    }
}

/// Represents OpenAPI Any value used in example and default fields.
#[derive(Clone, Debug)]
pub(crate) enum AnyValue {
    String(TokenStream),
    Json(TokenStream),
    DefaultTrait { field_ident: Member },
}

impl AnyValue {
    /// Parse `json!(...)` as [`AnyValue::Json`]
    pub(crate) fn parse_json(input: ParseStream) -> syn::Result<Self> {
        parse_utils::parse_json_token_stream(input).map(AnyValue::Json)
    }

    pub(crate) fn parse_any(input: ParseStream) -> syn::Result<Self> {
        if input.peek(Token![-]) || input.peek(Lit) {
            let punct = input.parse::<Option<Token![-]>>()?;
            let lit = input
                .parse::<Lit>()
                .map_err(|e| syn::Error::new(e.span(), "expected a literal value after `-`"))?;

            Ok(Self::Json(quote! { #punct #lit}))
        } else {
            let fork = input.fork();
            let is_json = if fork.peek(syn::Ident) && fork.peek2(Token![!]) {
                let ident = fork.parse::<Ident>().expect("parse `Ident` failed");
                ident == "json"
            } else {
                false
            };

            if is_json {
                let json = parse_utils::parse_json_token_stream(input)?;

                Ok(Self::Json(json))
            } else {
                let method = input.parse::<ExprPath>().map_err(|error| {
                    syn::Error::new(
                        error.span(),
                        "expected literal value, json!(...) or method reference",
                    )
                })?;

                Ok(Self::Json(quote! { #method() }))
            }
        }
    }

    pub(crate) fn parse_lit_str_or_json(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            Ok(Self::String(
                input
                    .parse::<LitStr>()
                    .expect("parse_lit_str_or_json: parse `LitStr` failed")
                    .to_token_stream(),
            ))
        } else {
            Ok(Self::Json(parse_utils::parse_json_token_stream(input)?))
        }
    }

    pub(crate) fn new_default_trait(field_ident: Member) -> Self {
        Self::DefaultTrait { field_ident }
    }
}

impl ToTokens for AnyValue {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let oapi = crate::oapi_crate();
        match self {
            Self::Json(json) => tokens.extend(quote! {
                #oapi::oapi::__private::serde_json::json!(#json)
            }),
            Self::String(string) => string.to_tokens(tokens),
            Self::DefaultTrait { field_ident } => tokens.extend(quote! {
                #oapi::oapi::__private::serde_json::to_value(Self::default().#field_ident).unwrap()
            }),
        }
    }
}

pub(crate) trait Rename {
    fn rename(rule: RenameRule, value: &str) -> String;
}

/// Performs a rename for given `value` based on given rules. If no rules were
/// provided returns [`None`]
///
/// Method accepts 3 arguments.
/// * `value` to rename.
/// * `to` Optional rename to value for fields with _`rename`_ property.
/// * `container_rule` which is used to rename containers with _`rename_all`_ property.
pub(crate) fn rename<'r, R: Rename>(
    value: &'r str,
    to: Option<Cow<'r, str>>,
    container_rule: Option<RenameRule>,
) -> Option<Cow<'r, str>> {
    let rename = to.and_then(|to| if !to.is_empty() { Some(to) } else { None });

    rename.or_else(|| {
        container_rule.map(|container_rule| Cow::Owned(R::rename(container_rule, value)))
    })
}

/// Can be used to perform rename on container level e.g `struct`, `enum` or `enum` `variant` level.
pub(crate) struct VariantRename;

impl Rename for VariantRename {
    fn rename(rule: RenameRule, value: &str) -> String {
        rule.apply_to_variant(value)
    }
}

/// Can be used to perform rename on field level of a container e.g `struct`.
pub(crate) struct FieldRename;

impl Rename for FieldRename {
    fn rename(rule: RenameRule, value: &str) -> String {
        rule.apply_to_field(value)
    }
}

#[cfg(test)]
mod tests {
    use quote::ToTokens;
    use syn::TypePath;

    use super::omit_type_path_lifetimes;

    fn elide(src: &str) -> String {
        let ty: TypePath = syn::parse_str(src).unwrap();
        omit_type_path_lifetimes(&ty)
            .into_token_stream()
            .to_string()
    }

    #[test]
    fn omit_replaces_named_lifetimes_with_elided() {
        assert_eq!(elide("QueryParam<'a, T>"), "QueryParam < '_ , T >");
        assert_eq!(elide("Foo<'a, 'b, T>"), "Foo < '_ , '_ , T >");
    }

    #[test]
    fn omit_keeps_static_lifetime() {
        assert_eq!(elide("Cow<'static, str>"), "Cow < 'static , str >");
        // Mixed: only the named lifetime is elided, `'static` is preserved.
        assert_eq!(elide("Foo<'a, 'static, T>"), "Foo < '_ , 'static , T >");
    }

    #[test]
    fn omit_leaves_lifetime_free_types_untouched() {
        assert_eq!(elide("Vec<String>"), "Vec < String >");
    }

    #[test]
    fn omit_rewrites_lifetimes_inside_type_macros() {
        // `VisitMut` does not descend into macro bodies, so the raw tokens are
        // rewritten directly; `'static` is still preserved.
        let out = elide("JsonBody<borrowed!('a, 'static)>");
        assert!(out.contains("'_"), "{out}");
        assert!(out.contains("'static"), "{out}");
        assert!(!out.contains("'a"), "{out}");
    }
}

/// Keep only configuration effects when guarding generated sibling items.
/// Rust, rather than the proc-macro host, evaluates every predicate.
pub(crate) fn cfg_attributes(attributes: &[syn::Attribute]) -> syn::Result<Vec<syn::Attribute>> {
    fn filter(meta: &syn::Meta) -> syn::Result<Option<syn::Meta>> {
        if meta.path().is_ident("cfg") {
            return Ok(Some(meta.clone()));
        }
        if let syn::Meta::List(list) = meta
            && list.path.is_ident("cfg_attr")
        {
            let (predicate, arguments) =
                list.parse_args_with(|input: syn::parse::ParseStream| {
                    let mut predicate = proc_macro2::TokenStream::new();
                    while !input.is_empty() && !input.peek(syn::Token![,]) {
                        predicate.extend([input.parse::<proc_macro2::TokenTree>()?]);
                    }
                    if predicate.is_empty() {
                        return Err(input.error("cfg_attr requires a predicate"));
                    }
                    input.parse::<syn::Token![,]>()?;
                    let arguments =
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated(
                            input,
                        )?;
                    Ok((predicate, arguments))
                })?;
            let conditional = arguments
                .into_iter()
                .map(|meta| filter(&meta))
                .collect::<syn::Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            return Ok((!conditional.is_empty())
                .then(|| syn::parse_quote!(cfg_attr(#predicate, #(#conditional),*))));
        }
        Ok(None)
    }
    attributes
        .iter()
        .filter_map(|attribute| match filter(&attribute.meta) {
            Ok(Some(meta)) => {
                let mut attribute = attribute.clone();
                attribute.meta = meta;
                Some(Ok(attribute))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

#[cfg(test)]
mod cfg_attribute_tests {
    use quote::quote;

    #[test]
    fn nested_cfg_attr_keeps_conditions_without_unrelated_attributes() {
        let input = syn::parse_quote!(#[cfg_attr(feature = "outer", inline, cfg_attr(feature = "inner", cfg(any()), allow(dead_code)))]);
        let actual = super::cfg_attributes(&[input]).unwrap();
        let expected: syn::Attribute = syn::parse_quote!(#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", cfg(any())))]);
        assert_eq!(
            quote!(#(#actual)*).to_string(),
            quote!(#expected).to_string()
        );
        let unrelated = syn::parse_quote!(#[cfg_attr(feature = "outer", inline)]);
        assert!(super::cfg_attributes(&[unrelated]).unwrap().is_empty());
        let boolean = syn::parse_quote!(#[cfg_attr(true, cfg(false))]);
        let actual = super::cfg_attributes(&[boolean]).unwrap();
        assert_eq!(
            quote!(#(#actual)*).to_string(),
            quote!(#[cfg_attr(true, cfg(false))]).to_string()
        );
    }
}

/// Allocate local bindings outside every identifier supplied by the caller.
/// Mixed-site spans protect lexical bindings; checking the input also avoids
/// constants and unit constructors, which cannot be shadowed by a pattern.
pub(crate) fn fresh_binding(
    base: &str,
    reserved: &mut ::std::collections::HashSet<String>,
) -> Ident {
    let mut name = base.to_owned();
    let mut suffix = 0;
    while !reserved.insert(name.clone()) {
        suffix += 1;
        name = format!("{base}_{suffix}");
    }
    Ident::new(&name, Span::mixed_site())
}

pub(crate) fn reserved_identifiers(
    tokens: proc_macro2::TokenStream,
) -> ::std::collections::HashSet<String> {
    fn collect(tokens: proc_macro2::TokenStream, names: &mut ::std::collections::HashSet<String>) {
        for token in tokens {
            match token {
                proc_macro2::TokenTree::Ident(ident) => {
                    names.insert(ident.to_string().trim_start_matches("r#").to_owned());
                }
                proc_macro2::TokenTree::Group(group) => collect(group.stream(), names),
                _ => {}
            }
        }
    }
    let mut names = ::std::collections::HashSet::new();
    collect(tokens, &mut names);
    names
}

pub(crate) fn extract_arg_name(pat: &syn::Pat) -> Option<String> {
    use syn::ext::IdentExt;
    match pat {
        syn::Pat::Ident(pat_ident) => Some(
            pat_ident
                .ident
                .unraw()
                .to_string()
                .trim_start_matches('_')
                .to_owned(),
        ),
        syn::Pat::TupleStruct(ts) => {
            if ts.elems.len() == 1 {
                extract_arg_name(&ts.elems[0])
            } else {
                Some(String::new())
            }
        }
        syn::Pat::Paren(paren) => extract_arg_name(&paren.pat),
        syn::Pat::Reference(reference) => extract_arg_name(&reference.pat),
        syn::Pat::Wild(_) | syn::Pat::Struct(_) | syn::Pat::Tuple(_) | syn::Pat::Slice(_) => {
            Some(String::new())
        }
        _ => None,
    }
}
