use proc_macro2::{Ident, Span, TokenStream};
use quote::{ToTokens, quote};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::token::Comma;
use syn::{
    Attribute, Data, DeriveInput, Expr, ExprLit, ExprPath, Field, GenericArgument, Lit, LitBool,
    Meta, MetaNameValue, PathArguments, Token, Type,
};

use crate::component::{ComponentDescription, ComponentSchema, ComponentSchemaProps};
use crate::doc_comment::CommentAttributes;
use crate::feature::attributes::{
    AdditionalProperties, ContentEncoding, ContentMediaType, Default as DefaultAttr,
    Deprecated as DeprecatedAttr, Description as DescriptionAttr, Example, Examples, Format,
    Ignore, Inline, NoRecursion, Nullable, ReadOnly, Rename, Required as RequiredAttr, SchemaWith,
    Skip, Title, ValueType, WriteOnly, XmlAttr,
};
use crate::feature::validation::{
    ExclusiveMaximum, ExclusiveMinimum, MaxItems, MaxLength, MaxProperties, Maximum, MinItems,
    MinLength, MinProperties, Minimum, MultipleOf, Pattern,
};
use crate::feature::{
    Feature, FeaturesExt, IsSkipped, Merge, impl_into_inner, impl_merge, parse_features,
    pop_feature,
};
use crate::schema::feature::{FromAttributes, NamedFieldStructFeatures};
use crate::serde_util::{self, RenameRule};
use crate::type_tree::TypeTree;
use crate::{Deprecated, DiagLevel, DiagResult, Diagnostic, IntoInner, TryToTokens, attribute};

pub(crate) fn unwrap_option_type(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = serde_util::proc_macro_util::unwrapped_type(ty) else {
        return None;
    };
    if type_path.qself.is_some() {
        return None;
    }
    let segment = type_path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    if args.args.len() != 1 {
        return None;
    }
    match args.args.first()? {
        GenericArgument::Type(inner) => Some(serde_util::proc_macro_util::unwrapped_type(inner)),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ParsedFieldOapiOverride {
    #[default]
    None,
    Explicit,
    Required {
        required: bool,
        explicit: bool,
    },
    Skip,
    Pin {
        source: String,
        required: Option<bool>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedExtractContainer {
    pub(crate) default_sources: Vec<(String, String)>,
    pub(crate) inherit_default_sources: bool,
    pub(crate) rename_all: Option<RenameRule>,
    pub(crate) explicit_oapi: bool,
}

impl Default for ParsedExtractContainer {
    fn default() -> Self {
        Self {
            default_sources: Vec::new(),
            inherit_default_sources: true,
            rename_all: None,
            explicit_oapi: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedExtractField {
    pub(crate) sources: Vec<(String, String)>,
    pub(crate) aliases: Vec<String>,
    pub(crate) rename: Option<String>,
    pub(crate) flatten: bool,
    pub(crate) inherit_default_sources: Option<bool>,
    pub(crate) oapi_override: ParsedFieldOapiOverride,
}

fn parse_expr_str(expr: &Expr) -> syn::Result<String> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Ok(s.value()),
        Expr::Path(ExprPath { path, .. }) => Ok(path.require_ident()?.to_string()),
        _ => Err(syn::Error::new_spanned(
            expr,
            "expected identifier or string literal",
        )),
    }
}

fn parse_source_args(input: ParseStream) -> syn::Result<(String, String)> {
    let mut from = "body".to_owned();
    let mut parser = "smart".to_owned();
    let fields: Punctuated<MetaNameValue, Token![,]> = Punctuated::parse_terminated(input)?;
    for field in fields {
        if field.path.is_ident("from") {
            from = parse_expr_str(&field.value)?.to_lowercase();
        } else if field.path.is_ident("parse") {
            parser = parse_expr_str(&field.value)?.to_lowercase();
        } else {
            return Err(input.error("unexpected `source(...)` attribute"));
        }
    }
    if parser.is_empty() {
        parser = "smart".to_owned();
    }
    if !["param", "query", "header", "cookie", "body", "depot"].contains(&from.as_str()) {
        return Err(syn::Error::new(
            input.span(),
            format!("source from is invalid: {from}"),
        ));
    }
    if !["multimap", "json", "smart"].contains(&parser.as_str()) {
        return Err(syn::Error::new(
            input.span(),
            format!("source parser is invalid: {parser}"),
        ));
    }
    Ok((from, parser))
}

fn parse_oapi_override(input: ParseStream) -> syn::Result<ParsedFieldOapiOverride> {
    if input.peek(Token![=]) {
        input.parse::<Token![=]>()?;
        let expr: Expr = input.parse()?;
        let mode = parse_expr_str(&expr)?;
        return match mode.as_str() {
            "explicit" => Ok(ParsedFieldOapiOverride::Explicit),
            "skip" => Ok(ParsedFieldOapiOverride::Skip),
            _ => Err(syn::Error::new_spanned(
                expr,
                "field `oapi = ...` expects `\"explicit\"` or `\"skip\"`",
            )),
        };
    }
    let content;
    syn::parenthesized!(content in input);
    if content.is_empty() {
        return Err(syn::Error::new(
            content.span(),
            "empty `oapi()` attribute; specify `explicit`, `skip`, `source = \"...\"`, or `required = true|false`",
        ));
    }
    let mut explicit = false;
    let mut skip = false;
    let mut source: Option<String> = None;
    let mut required: Option<bool> = None;
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        match key.to_string().as_str() {
            "explicit" => {
                if explicit {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `explicit` in `oapi(...)`",
                    ));
                }
                explicit = true;
            }
            "skip" => {
                if skip {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `skip` in `oapi(...)`",
                    ));
                }
                skip = true;
            }
            "source" => {
                if source.is_some() {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `source` in `oapi(...)`",
                    ));
                }
                content.parse::<Token![=]>()?;
                let expr: Expr = content.parse()?;
                let from = parse_expr_str(&expr)?.to_lowercase();
                if !["param", "query", "header", "cookie", "body"].contains(&from.as_str()) {
                    return Err(syn::Error::new_spanned(
                        expr,
                        format!("invalid `oapi(source = ...)` location `{from}`"),
                    ));
                }
                source = Some(from);
            }
            "required" => {
                if required.is_some() {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `required` in `oapi(...)`",
                    ));
                }
                content.parse::<Token![=]>()?;
                let lit: LitBool = content.parse()?;
                required = Some(lit.value);
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    key,
                    "unexpected `oapi(...)` option; expected `explicit`, `skip`, `source = \"...\"`, or `required = true|false`",
                ));
            }
        }
        if !content.is_empty() {
            content.parse::<Token![,]>()?;
        }
    }
    if skip && (explicit || source.is_some() || required.is_some()) {
        return Err(syn::Error::new(
            content.span(),
            "`oapi(skip)` cannot be combined with `explicit`, `source`, or `required`",
        ));
    }
    if source.as_deref() == Some("param") && required == Some(false) {
        return Err(syn::Error::new(
            content.span(),
            "`oapi(source = \"param\", required = false)` is invalid because OpenAPI `in: path` parameters must always be `required: true`",
        ));
    }
    if skip {
        Ok(ParsedFieldOapiOverride::Skip)
    } else if let Some(source) = source {
        Ok(ParsedFieldOapiOverride::Pin { source, required })
    } else if let Some(required) = required {
        Ok(ParsedFieldOapiOverride::Required { required, explicit })
    } else if explicit {
        Ok(ParsedFieldOapiOverride::Explicit)
    } else {
        Ok(ParsedFieldOapiOverride::None)
    }
}

pub(crate) fn parse_extract_container_attrs(
    attrs: &[Attribute],
) -> DiagResult<ParsedExtractContainer> {
    let mut out = ParsedExtractContainer::default();
    for attr in attrs {
        if attr.path().is_ident("salvo")
            && let Some(metas) =
                attribute::find_nested_list(attr, "extract").map_err(Diagnostic::from)?
        {
            let nested = metas
                .parse_args_with(Punctuated::<Meta, Comma>::parse_terminated)
                .map_err(Diagnostic::from)?;
            for meta in nested {
                match meta {
                    Meta::List(list) if list.path.is_ident("default_source") => {
                        let src = list
                            .parse_args_with(parse_source_args)
                            .map_err(Diagnostic::from)?;
                        out.default_sources.push(src);
                    }
                    Meta::Path(path) if path.is_ident("no_inherit") => {
                        out.inherit_default_sources = false;
                    }
                    Meta::NameValue(nv) if nv.path.is_ident("inherit_default_sources") => {
                        let val = match &nv.value {
                            Expr::Lit(ExprLit {
                                lit: Lit::Bool(b), ..
                            }) => b.value(),
                            other => {
                                return Err(Diagnostic::spanned(
                                    other.span(),
                                    DiagLevel::Error,
                                    "expected boolean literal for `inherit_default_sources`",
                                ));
                            }
                        };
                        out.inherit_default_sources = val;
                    }
                    Meta::NameValue(nv) if nv.path.is_ident("rename_all") => {
                        let rule = parse_expr_str(&nv.value)
                            .and_then(|s| {
                                s.parse::<RenameRule>()
                                    .map_err(|e| syn::Error::new_spanned(&nv.value, e))
                            })
                            .map_err(Diagnostic::from)?;
                        out.rename_all = Some(rule);
                    }
                    Meta::NameValue(nv) if nv.path.is_ident("oapi") => {
                        let mode = parse_expr_str(&nv.value).map_err(Diagnostic::from)?;
                        if mode != "explicit" {
                            return Err(Diagnostic::spanned(
                                nv.value.span(),
                                DiagLevel::Error,
                                "container `oapi` attribute only supports `oapi = \"explicit\"` or `oapi(explicit)`",
                            ));
                        }
                        out.explicit_oapi = true;
                    }
                    Meta::List(list) if list.path.is_ident("oapi") => {
                        list.parse_args_with(|input: ParseStream| {
                            let ident: Ident = input.parse()?;
                            if ident != "explicit" || !input.is_empty() {
                                return Err(syn::Error::new_spanned(
                                    ident,
                                    "container `oapi(...)` attribute only supports `oapi(explicit)`",
                                ));
                            }
                            Ok(())
                        })
                        .map_err(Diagnostic::from)?;
                        out.explicit_oapi = true;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn parse_extract_field_attrs(attrs: &[Attribute]) -> DiagResult<ParsedExtractField> {
    struct SingleExtractField(ParsedExtractField);
    impl Parse for SingleExtractField {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let mut parsed = ParsedExtractField::default();
            while !input.is_empty() {
                let id: Ident = input.parse()?;
                match id.to_string().as_str() {
                    "source" => {
                        let item;
                        syn::parenthesized!(item in input);
                        parsed.sources.push(parse_source_args(&item)?);
                    }
                    "rename" => {
                        input.parse::<Token![=]>()?;
                        let expr: Expr = input.parse()?;
                        parsed.rename = Some(parse_expr_str(&expr)?);
                    }
                    "alias" => {
                        input.parse::<Token![=]>()?;
                        let expr: Expr = input.parse()?;
                        parsed.aliases.push(parse_expr_str(&expr)?);
                    }
                    "flatten" => {
                        parsed.flatten = true;
                        if input.peek(syn::token::Paren) {
                            let content;
                            syn::parenthesized!(content in input);
                            while !content.is_empty() {
                                let key: Ident = content.parse()?;
                                match key.to_string().as_str() {
                                    "no_inherit" => {
                                        parsed.inherit_default_sources = Some(false);
                                    }
                                    "inherit" => {
                                        if content.peek(Token![=]) {
                                            content.parse::<Token![=]>()?;
                                            let expr: Expr = content.parse()?;
                                            let val = match expr {
                                                Expr::Lit(ExprLit {
                                                    lit: Lit::Bool(b), ..
                                                }) => b.value(),
                                                other => {
                                                    return Err(syn::Error::new_spanned(
                                                        other,
                                                        "expected boolean literal",
                                                    ));
                                                }
                                            };
                                            parsed.inherit_default_sources = Some(val);
                                        } else {
                                            parsed.inherit_default_sources = Some(true);
                                        }
                                    }
                                    "inherit_default_sources" => {
                                        content.parse::<Token![=]>()?;
                                        let expr: Expr = content.parse()?;
                                        let val = match expr {
                                            Expr::Lit(ExprLit {
                                                lit: Lit::Bool(b), ..
                                            }) => b.value(),
                                            other => {
                                                return Err(syn::Error::new_spanned(
                                                    other,
                                                    "expected boolean literal",
                                                ));
                                            }
                                        };
                                        parsed.inherit_default_sources = Some(val);
                                    }
                                    _ => {
                                        return Err(syn::Error::new_spanned(
                                            key,
                                            "unexpected `flatten(...)` option; expected `inherit`, `no_inherit`, `inherit = <bool>`, or `inherit_default_sources = <bool>`",
                                        ));
                                    }
                                }
                                let _ = content.parse::<Token![,]>();
                            }
                        }
                    }
                    "inherit" => {
                        if input.peek(Token![=]) {
                            input.parse::<Token![=]>()?;
                            let expr: Expr = input.parse()?;
                            let val = match expr {
                                Expr::Lit(ExprLit {
                                    lit: Lit::Bool(b), ..
                                }) => b.value(),
                                other => {
                                    return Err(syn::Error::new_spanned(
                                        other,
                                        "expected boolean literal",
                                    ));
                                }
                            };
                            parsed.inherit_default_sources = Some(val);
                        } else {
                            parsed.inherit_default_sources = Some(true);
                        }
                    }
                    "no_inherit" => {
                        parsed.inherit_default_sources = Some(false);
                    }
                    "inherit_default_sources" => {
                        input.parse::<Token![=]>()?;
                        let expr: Expr = input.parse()?;
                        let val = match expr {
                            Expr::Lit(ExprLit {
                                lit: Lit::Bool(b), ..
                            }) => b.value(),
                            other => {
                                return Err(syn::Error::new_spanned(
                                    other,
                                    "expected boolean literal",
                                ));
                            }
                        };
                        parsed.inherit_default_sources = Some(val);
                    }
                    "oapi" => {
                        parsed.oapi_override = parse_oapi_override(input)?;
                    }
                    _ => {
                        return Err(syn::Error::new_spanned(id, "unexpected attribute"));
                    }
                }
                let _ = input.parse::<Token![,]>();
            }
            Ok(Self(parsed))
        }
    }

    let mut out = ParsedExtractField::default();
    let mut oapi_span = Span::call_site();
    for attr in attrs {
        if attr.path().is_ident("salvo")
            && let Some(metas) =
                attribute::find_nested_list(attr, "extract").map_err(Diagnostic::from)?
        {
            oapi_span = metas.span();
            let SingleExtractField(step) = metas.parse_args().map_err(Diagnostic::from)?;
            out.sources.extend(step.sources);
            out.aliases.extend(step.aliases);
            if step.rename.is_some() {
                out.rename = step.rename;
            }
            if step.flatten {
                out.flatten = true;
            }
            if step.inherit_default_sources.is_some() {
                out.inherit_default_sources = step.inherit_default_sources;
            }
            if step.oapi_override != ParsedFieldOapiOverride::None {
                out.oapi_override = step.oapi_override;
            }
        }
    }
    if !out.flatten && out.inherit_default_sources.is_some() {
        return Err(Diagnostic::spanned(
            oapi_span,
            DiagLevel::Error,
            "`inherit` / `no_inherit` / `inherit_default_sources` on a field is only valid with `flatten`",
        ));
    }
    out.sources.dedup();
    out.aliases.dedup();
    if matches!(
        out.oapi_override,
        ParsedFieldOapiOverride::Required {
            required: false,
            ..
        }
    ) && !out.sources.is_empty()
        && out.sources.iter().all(|(from, _)| from == "param")
    {
        return Err(Diagnostic::spanned(
            oapi_span,
            DiagLevel::Error,
            "`oapi(required = false)` cannot be used on a `from = \"param\"` path parameter because OpenAPI `in: path` parameters must always be `required: true`",
        ));
    }
    Ok(out)
}

struct ExtractSchemaFeatures(Vec<Feature>);

impl_into_inner!(ExtractSchemaFeatures);
impl_merge!(ExtractSchemaFeatures);

impl Parse for ExtractSchemaFeatures {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Ok(Self(parse_features!(
            input as Example,
            Examples,
            ValueType,
            Format,
            DefaultAttr,
            WriteOnly,
            ReadOnly,
            XmlAttr,
            Inline,
            Nullable,
            Rename,
            Title,
            DescriptionAttr,
            MultipleOf,
            Maximum,
            Minimum,
            ExclusiveMaximum,
            ExclusiveMinimum,
            MaxLength,
            MinLength,
            MaxProperties,
            MinProperties,
            Pattern,
            MaxItems,
            MinItems,
            SchemaWith,
            AdditionalProperties,
            RequiredAttr,
            DeprecatedAttr,
            Skip,
            Ignore,
            ContentEncoding,
            ContentMediaType,
            NoRecursion
        )))
    }
}

fn parse_field_schema_features(field: &Field) -> DiagResult<Vec<Feature>> {
    Ok(field
        .attrs
        .iter()
        .filter_map(|attr| {
            if attr.path().is_ident("salvo") {
                attribute::find_nested_list(attr, "schema")
                    .ok()
                    .flatten()
                    .map(|metas| {
                        metas
                            .parse_args::<ExtractSchemaFeatures>()
                            .map_err(Diagnostic::from)
                            .map(ExtractSchemaFeatures::into_inner)
                    })
            } else {
                None
            }
        })
        .collect::<DiagResult<Vec<_>>>()?
        .into_iter()
        .reduce(|acc, item| acc.merge(item))
        .unwrap_or_default())
}

pub(crate) fn quote_source_from(salvo: &syn::Path, from: &str) -> TokenStream {
    let variant = Ident::new(
        &RenameRule::PascalCase.apply_to_field(from),
        Span::call_site(),
    );
    quote! { #salvo::extract::metadata::SourceFrom::#variant }
}

pub(crate) fn quote_source_parser(salvo: &syn::Path, parser: &str) -> TokenStream {
    let variant = match parser {
        "json" => "Json",
        "multimap" => "MultiMap",
        _ => "Smart",
    };
    let ident = Ident::new(variant, Span::call_site());
    quote! { #salvo::extract::metadata::SourceParser::#ident }
}

pub(crate) fn quote_oapi_override(
    salvo: &syn::Path,
    oapi: &syn::Path,
    oapi_override: &ParsedFieldOapiOverride,
) -> Option<TokenStream> {
    match oapi_override {
        ParsedFieldOapiOverride::None => None,
        ParsedFieldOapiOverride::Explicit => Some(quote! {
            .oapi_override(#oapi::oapi::extract::ExtractFieldOapiOverride::Explicit)
        }),
        ParsedFieldOapiOverride::Required { required, explicit } => Some(quote! {
            .oapi_override(#oapi::oapi::extract::ExtractFieldOapiOverride::Required {
                required: #required,
                explicit: #explicit,
            })
        }),
        ParsedFieldOapiOverride::Skip => Some(quote! {
            .oapi_override(#oapi::oapi::extract::ExtractFieldOapiOverride::Skip)
        }),
        ParsedFieldOapiOverride::Pin { source, required } => {
            let src_tokens = quote_source_from(salvo, source);
            let req_tokens = if let Some(b) = required {
                quote! { ::std::option::Option::Some(#b) }
            } else {
                quote! { ::std::option::Option::None }
            };
            Some(quote! {
                .oapi_override(#oapi::oapi::extract::ExtractFieldOapiOverride::Pin {
                    source: #src_tokens,
                    required: #req_tokens,
                })
            })
        }
    }
}

pub(crate) fn derive_endpoint_arg_register(input: DeriveInput) -> DiagResult<TokenStream> {
    let ident = &input.ident;
    let struct_name = ident.unraw().to_string();
    let salvo = crate::salvo_crate();
    let oapi = crate::oapi_crate();
    let Data::Struct(data_struct) = &input.data else {
        return Err(Diagnostic::spanned(
            ident.span(),
            DiagLevel::Error,
            "`EndpointArgRegister` can only be derived on structs that derive `Extractible`",
        ));
    };
    let syn::Fields::Named(named_fields) = &data_struct.fields else {
        return Err(Diagnostic::spanned(
            ident.span(),
            DiagLevel::Error,
            "`EndpointArgRegister` requires a struct with named fields",
        ));
    };

    let container_extract = parse_extract_container_attrs(&input.attrs)?;
    let explicit_oapi = container_extract.explicit_oapi;
    let container_schema_features = input
        .attrs
        .parse_features::<NamedFieldStructFeatures>()?
        .into_inner()
        .unwrap_or_default();
    let container_no_recursion = container_schema_features
        .iter()
        .any(|f| matches!(f, Feature::NoRecursion(_)));
    let container_schema_default = container_schema_features
        .iter()
        .any(|f| matches!(f, Feature::Default(_)));
    let container_deprecated = crate::get_deprecated(&input.attrs).or_else(|| {
        container_schema_features.iter().find_map(|f| match f {
            Feature::Deprecated(dep) => Some(Deprecated::from(dep.0)),
            _ => None,
        })
    });

    let (_, ty_generics, _) = input.generics.split_for_impl();
    let mut bounded_generics = crate::bound::without_defaults(&input.generics);
    if !input.generics.params.is_empty() {
        bounded_generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote! {
                Self: #salvo::extract::Extractible<'static>
            });
    }
    let mut schema_bound_fields: Punctuated<Field, Token![,]> = Punctuated::new();

    let mut field_builders = Vec::with_capacity(named_fields.named.len());
    for field in &named_fields.named {
        let serde_val =
            serde_util::parse_value_for_deserialize(&field.attrs).map_err(Diagnostic::from)?;
        if serde_val.as_ref().is_some_and(|v| v.skip) {
            continue;
        }
        let field_ident = field.ident.as_ref().expect("named field");
        let decl_name = field_ident.unraw().to_string();
        let extract_field = parse_extract_field_attrs(&field.attrs)?;
        if matches!(
            extract_field.oapi_override,
            ParsedFieldOapiOverride::Required {
                required: false,
                ..
            }
        ) && extract_field.sources.is_empty()
            && !container_extract.default_sources.is_empty()
            && container_extract
                .default_sources
                .iter()
                .all(|(from, _)| from == "param")
        {
            return Err(Diagnostic::spanned(
                field.span(),
                DiagLevel::Error,
                "`oapi(required = false)` cannot be used on a `from = \"param\"` path parameter because OpenAPI `in: path` parameters must always be `required: true`",
            ));
        }

        let mut schema_features = parse_field_schema_features(field)?;
        let schema_skipped = schema_features.is_skipped();
        let schema_ignore = match pop_feature!(schema_features => Feature::Ignore(_)) {
            Some(Feature::Ignore(Ignore(expr))) => Some(expr),
            _ => None,
        };
        let static_schema_ignored = matches!(
            &schema_ignore,
            Some(crate::parse_utils::LitBoolOrExprPath::LitBool(lit)) if lit.value()
        );

        let effective_override = if extract_field.oapi_override == ParsedFieldOapiOverride::None
            && (schema_skipped || static_schema_ignored)
        {
            ParsedFieldOapiOverride::Skip
        } else {
            extract_field.oapi_override.clone()
        };
        let override_tokens = quote_oapi_override(&salvo, &oapi, &effective_override);

        if extract_field.flatten {
            let inner_ty = unwrap_option_type(&field.ty)
                .unwrap_or_else(|| serde_util::proc_macro_util::unwrapped_type(&field.ty));
            let Type::Path(type_path) = inner_ty else {
                return Err(Diagnostic::spanned(
                    field.ty.span(),
                    DiagLevel::Error,
                    "flattened field must be a struct path type",
                ));
            };
            let elided = serde_util::proc_macro_util::omit_type_path_lifetimes(type_path);
            if !input.generics.params.is_empty()
                && !matches!(effective_override, ParsedFieldOapiOverride::Skip)
            {
                bounded_generics
                    .make_where_clause()
                    .predicates
                    .push(syn::parse_quote! {
                        #elided: #oapi::oapi::extract::ExtractibleOapi
                    });
            }
            if matches!(effective_override, ParsedFieldOapiOverride::Skip) {
                field_builders.push(quote! {
                    #oapi::oapi::extract::ExtractFieldOapi::new(#decl_name)
                        #override_tokens
                });
            } else {
                field_builders.push(quote! {
                    #oapi::oapi::extract::ExtractFieldOapi::new(#decl_name)
                        #override_tokens
                        .flattened(<#elided as #oapi::oapi::extract::ExtractibleOapi>::extract_container_oapi(components))
                });
            }
            continue;
        }

        let is_skipped = matches!(effective_override, ParsedFieldOapiOverride::Skip);
        let effective_static_sources = if !extract_field.sources.is_empty() {
            &extract_field.sources
        } else {
            &container_extract.default_sources
        };
        let is_depot_only = !effective_static_sources.is_empty()
            && effective_static_sources
                .iter()
                .all(|(from, _)| from == "depot")
            && !matches!(effective_override, ParsedFieldOapiOverride::Pin { .. });
        let is_uninheritable_sourceless = !container_extract.inherit_default_sources
            && effective_static_sources.is_empty()
            && !matches!(effective_override, ParsedFieldOapiOverride::Pin { .. });

        if container_no_recursion
            && !schema_features
                .iter()
                .any(|f| matches!(f, Feature::NoRecursion(_)))
        {
            schema_features.push(Feature::NoRecursion(NoRecursion));
        }

        if pop_feature!(schema_features => Feature::Default(DefaultAttr(None))).is_some()
            || (container_schema_default
                && !schema_features
                    .iter()
                    .any(|f| matches!(f, Feature::Default(_))))
        {
            schema_features.push(Feature::Default(DefaultAttr::new_default_trait(
                syn::Member::Named(field_ident.clone()),
            )));
        }

        // Consume `Rename`, `Required`, and `Skip` so `ComponentSchema` never emits invalid
        // method tokens on `Object`; runtime wire names and requiredness come from `Metadata`.
        let _ = pop_feature!(schema_features => Feature::Rename(_));
        let _ = pop_feature!(schema_features => Feature::Required(_));
        let _ = pop_feature!(schema_features => Feature::Skip(_));

        let schema_desc = match pop_feature!(schema_features => Feature::Description(_)) {
            Some(Feature::Description(desc)) => Some(desc),
            _ => None,
        };
        let comments = CommentAttributes::from_attributes(&field.attrs);
        let comment_str = comments.as_formatted_string();
        let desc_tokens = if let Some(ref desc) = schema_desc {
            let desc_val = &desc.0;
            Some(quote! { .description(#desc_val) })
        } else if !comment_str.is_empty() {
            Some(quote! { .description(#comment_str) })
        } else {
            None
        };

        let schema_deprecated = pop_feature!(schema_features => Feature::Deprecated(_)).and_then(
            |feature| match feature {
                Feature::Deprecated(dep) => Some(Deprecated::from(dep.0)),
                _ => None,
            },
        );
        let effective_deprecated = crate::get_deprecated(&field.attrs)
            .or(schema_deprecated)
            .or_else(|| {
                container_deprecated.as_ref().map(|dep| match dep {
                    Deprecated::True => Deprecated::True,
                    Deprecated::False => Deprecated::False,
                })
            });
        let deprecated_tokens = effective_deprecated
            .as_ref()
            .map(|dep| quote! { .deprecated(#dep) });

        if is_skipped || is_depot_only || is_uninheritable_sourceless {
            field_builders.push(quote! {
                #oapi::oapi::extract::ExtractFieldOapi::new(#decl_name)
                    #desc_tokens
                    #deprecated_tokens
                    #override_tokens
            });
            continue;
        }

        let schema_with = pop_feature!(schema_features => Feature::SchemaWith(_))
            .map(|f| f.try_to_token_stream())
            .transpose()?;
        let value_type = schema_features.pop_value_type_feature();
        let target_ty = value_type.as_ref().map(|vt| &vt.0).unwrap_or(&field.ty);
        let type_tree = TypeTree::from_type(target_ty)?;
        let comp_desc = match &schema_desc {
            Some(desc) => ComponentDescription::Description(desc),
            None => ComponentDescription::CommentAttributes(&comments),
        };

        let (param_schema_tokens, body_schema_tokens) = if let Some(custom) = schema_with {
            (custom.clone(), custom)
        } else {
            let mut synthetic = field.clone();
            synthetic.ty = target_ty.clone();
            schema_bound_fields.push(synthetic);
            let p_schema = ComponentSchema::for_params(
                ComponentSchemaProps {
                    type_tree: &type_tree,
                    features: Some(schema_features.clone()),
                    description: None,
                    deprecated: effective_deprecated.as_ref(),
                    object_name: &struct_name,
                    compose_context: None,
                },
                target_ty,
            )?
            .to_token_stream();
            let b_schema = ComponentSchema::for_type(
                ComponentSchemaProps {
                    type_tree: &type_tree,
                    features: Some(schema_features),
                    description: Some(&comp_desc),
                    deprecated: effective_deprecated.as_ref(),
                    object_name: &struct_name,
                    compose_context: None,
                },
                target_ty,
            )?
            .to_token_stream();
            (p_schema, b_schema)
        };

        let normal_builder = quote! {
            #oapi::oapi::extract::ExtractFieldOapi::new(#decl_name)
                .schemas(#param_schema_tokens, #body_schema_tokens)
                #desc_tokens
                #deprecated_tokens
                #override_tokens
        };
        if let Some(crate::parse_utils::LitBoolOrExprPath::ExprPath(ignore_fn)) = schema_ignore
            && extract_field.oapi_override == ParsedFieldOapiOverride::None
        {
            field_builders.push(quote! {
                if (#ignore_fn)() {
                    #oapi::oapi::extract::ExtractFieldOapi::new(#decl_name)
                        .oapi_override(#oapi::oapi::extract::ExtractFieldOapiOverride::Skip)
                } else {
                    #normal_builder
                }
            });
        } else {
            field_builders.push(normal_builder);
        }
    }

    if input.generics.type_params().next().is_some() && !schema_bound_fields.is_empty() {
        let synthetic_data = Data::Struct(syn::DataStruct {
            struct_token: data_struct.struct_token,
            fields: syn::Fields::Named(syn::FieldsNamed {
                brace_token: named_fields.brace_token,
                named: schema_bound_fields,
            }),
            semi_token: data_struct.semi_token,
        });
        let trait_bounds: Punctuated<syn::TypeParamBound, syn::token::Plus> =
            syn::parse_quote!(#oapi::oapi::ToSchema + #oapi::oapi::ComposeSchema);
        bounded_generics =
            crate::bound::with_bound(&synthetic_data, &bounded_generics, &trait_bounds);
    }

    let (impl_generics, _, where_clause) = bounded_generics.split_for_impl();
    let explicit_tokens = explicit_oapi.then(|| quote! { .explicit_oapi(true) });

    Ok(quote! {
        const _: () = {
            impl #impl_generics #oapi::oapi::extract::ExtractibleOapi for #ident #ty_generics #where_clause {
                fn extract_container_oapi(
                    components: &mut #oapi::oapi::Components,
                ) -> #oapi::oapi::extract::ExtractContainerOapi {
                    let metadata = <Self as #salvo::extract::Extractible>::metadata();
                    #oapi::oapi::extract::ExtractContainerOapi::new(metadata)
                        #explicit_tokens
                        .fields(::std::vec![
                            #(#field_builders),*
                        ])
                }
            }

            impl #impl_generics #oapi::oapi::EndpointArgRegister for #ident #ty_generics #where_clause {
                fn register(
                    components: &mut #oapi::oapi::Components,
                    operation: &mut #oapi::oapi::Operation,
                    _arg: &str,
                ) {
                    let container = <Self as #oapi::oapi::extract::ExtractibleOapi>::extract_container_oapi(components);
                    #oapi::oapi::extract::register_extractible_metadata(
                        components,
                        operation,
                        &container,
                        false,
                    );
                }

                fn register_optional(
                    components: &mut #oapi::oapi::Components,
                    operation: &mut #oapi::oapi::Operation,
                    _arg: &str,
                ) {
                    let container = <Self as #oapi::oapi::extract::ExtractibleOapi>::extract_container_oapi(components);
                    #oapi::oapi::extract::register_extractible_metadata(
                        components,
                        operation,
                        &container,
                        true,
                    );
                }
            }
        };
    })
}

#[cfg(test)]
mod tests {
    use syn::parse_quote;

    use super::derive_endpoint_arg_register;

    #[test]
    fn rejects_empty_conflicting_or_optional_path_oapi_overrides() {
        for bad in [
            parse_quote! {
                struct EmptyOapi {
                    #[salvo(extract(source(from = "query"), oapi()))]
                    q: String,
                }
            },
            parse_quote! {
                struct SkipWithSource {
                    #[salvo(extract(oapi(skip, source = "query")))]
                    q: String,
                }
            },
            parse_quote! {
                struct SkipWithExplicit {
                    #[salvo(extract(oapi(skip, explicit)))]
                    q: String,
                }
            },
            parse_quote! {
                struct SkipWithRequired {
                    #[salvo(extract(oapi(skip, required = false)))]
                    q: String,
                }
            },
            parse_quote! {
                struct ParamRequiredFalsePinned {
                    #[salvo(extract(oapi(source = "param", required = false)))]
                    id: u64,
                }
            },
            parse_quote! {
                struct ParamRequiredFalseStandalone {
                    #[salvo(extract(source(from = "param"), oapi(required = false)))]
                    id: u64,
                }
            },
            parse_quote! {
                #[salvo(extract(default_source(from = "param")))]
                struct ParamRequiredFalseFromContainerDefault {
                    #[salvo(extract(oapi(required = false)))]
                    id: u64,
                }
            },
        ] {
            assert!(derive_endpoint_arg_register(bad).is_err());
        }
    }
}
