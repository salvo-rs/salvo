use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::token::Comma;
use syn::{
    DeriveInput, Error, Expr, ExprLit, ExprPath, Field, GenericArgument, Generics, Lit, Meta,
    MetaNameValue, PathArguments, Token, Type,
};

use crate::serde_util::{self, RenameRule, SerdeValue};
use crate::{attribute, omit_type_path_lifetimes, salvo_crate};

fn unwrap_option_type(ty: &Type) -> Option<&Type> {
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

struct FieldInfo {
    ident: Option<Ident>,
    ty: Type,
    sources: Vec<SourceInfo>,
    aliases: Vec<String>,
    rename: Option<String>,
    serde_rename: Option<String>,
    serde_aliases: Vec<String>,
    flatten: bool,
    inherit_default_sources: Option<bool>,
    has_default: bool,
    is_optional: bool,
}
impl TryFrom<&Field> for FieldInfo {
    type Error = Error;

    fn try_from(field: &Field) -> Result<Self, Self::Error> {
        let ident = field.ident.clone();
        let attrs = field.attrs.clone();
        let mut sources: Vec<SourceInfo> = Vec::with_capacity(field.attrs.len());
        let mut aliases = Vec::with_capacity(field.attrs.len());
        let mut rename = None;
        let mut flatten = None;
        let mut inherit_default_sources = None;
        let mut oapi_required_false = false;
        let mut oapi_has_source = false;
        for attr in attrs {
            if attr.path().is_ident("salvo")
                && let Ok(Some(metas)) = attribute::find_nested_list(&attr, "extract")
            {
                let info: ExtractFieldInfo = metas.parse_args()?;
                sources.extend(info.sources);
                aliases.extend(info.aliases);
                if info.rename.is_some() {
                    rename = info.rename;
                }
                if info.flatten.is_some() {
                    flatten = info.flatten;
                }
                if info.inherit_default_sources.is_some() {
                    inherit_default_sources = info.inherit_default_sources;
                }
                if let Some((req_false, has_src)) = info.oapi_meta {
                    oapi_required_false = req_false;
                    oapi_has_source = has_src;
                }
            }
        }
        sources.dedup();
        aliases.dedup();
        if oapi_required_false
            && !oapi_has_source
            && !sources.is_empty()
            && sources.iter().all(|s| s.from == "param")
        {
            return Err(Error::new_spanned(
                field,
                "`oapi(required = false)` cannot be used on a `from = \"param\"` path parameter because OpenAPI `in: path` parameters must always be `required: true`",
            ));
        }

        let (serde_rename, serde_aliases, serde_flatten, has_default) = if let Some(SerdeValue {
            rename,
            aliases,
            flatten,
            is_default,
            ..
        }) =
            serde_util::parse_value_for_deserialize(&field.attrs)?
        {
            (rename, aliases, flatten, is_default)
        } else {
            (None, Vec::new(), false, false)
        };
        // `#[serde(flatten)]` drives serde's own content-buffering flatten, which
        // conflicts with Salvo's metadata-driven flattening (the two disagree on
        // what the request map contains, producing spurious "missing field"
        // errors). Reject it with a clear pointer to the supported attribute
        // instead of failing at deserialization time.
        if serde_flatten {
            return Err(Error::new_spanned(
                ident,
                "`#[serde(flatten)]` is not supported on `#[derive(Extractible)]` fields; \
                 use `#[salvo(extract(flatten))]` to flatten an extractible sub-struct",
            ));
        }
        let flatten = flatten.unwrap_or(false);
        if flatten {
            if !sources.is_empty() {
                return Err(Error::new_spanned(
                    ident,
                    "flatten field should not define sources.",
                ));
            }
            if !aliases.is_empty() {
                return Err(Error::new_spanned(
                    ident,
                    "flatten field should not define aliases.",
                ));
            }
        } else if inherit_default_sources.is_some() {
            return Err(Error::new_spanned(
                ident,
                "`inherit` / `no_inherit` / `inherit_default_sources` on a field is only valid with `flatten`",
            ));
        }

        let is_optional = unwrap_option_type(&field.ty).is_some();

        Ok(Self {
            ident,
            ty: field.ty.clone(),
            sources,
            aliases,
            rename,
            serde_rename,
            serde_aliases,
            flatten,
            inherit_default_sources,
            has_default,
            is_optional,
        })
    }
}

fn parse_bool_expr(expr: &Expr) -> syn::Result<bool> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Bool(b), ..
        }) => Ok(b.value()),
        _ => Err(Error::new_spanned(expr, "expected boolean literal")),
    }
}

fn parse_flatten_options(input: ParseStream) -> syn::Result<Option<bool>> {
    if !input.peek(syn::token::Paren) {
        return Ok(None);
    }
    let content;
    syn::parenthesized!(content in input);
    let mut inherit = None;
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        match key.to_string().as_str() {
            "no_inherit" => {
                inherit = Some(false);
            }
            "inherit" => {
                if content.peek(Token![=]) {
                    content.parse::<Token![=]>()?;
                    let expr: Expr = content.parse()?;
                    inherit = Some(parse_bool_expr(&expr)?);
                } else {
                    inherit = Some(true);
                }
            }
            "inherit_default_sources" => {
                content.parse::<Token![=]>()?;
                let expr: Expr = content.parse()?;
                inherit = Some(parse_bool_expr(&expr)?);
            }
            _ => {
                return Err(Error::new_spanned(
                    key,
                    "unexpected `flatten(...)` option; expected `inherit`, `no_inherit`, `inherit = <bool>`, or `inherit_default_sources = <bool>`",
                ));
            }
        }
        let _ = content.parse::<Token![,]>();
    }
    Ok(inherit)
}

#[derive(Default, Debug)]
struct ExtractFieldInfo {
    sources: Vec<SourceInfo>,
    aliases: Vec<String>,
    rename: Option<String>,
    flatten: Option<bool>,
    inherit_default_sources: Option<bool>,
    oapi_meta: Option<(bool, bool)>,
}
impl Parse for ExtractFieldInfo {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut extract = Self::default();
        while !input.is_empty() {
            let id: String = input.parse::<syn::Ident>()?.to_string();
            match &*id {
                "source" => {
                    let item;
                    syn::parenthesized!(item in input);
                    extract.sources.push(item.parse::<SourceInfo>()?);
                }
                "rename" => {
                    input.parse::<Token![=]>()?;
                    let expr = input.parse::<Expr>()?;
                    extract.rename = Some(parse_path_or_lit_str(&expr)?);
                }
                "alias" => {
                    input.parse::<Token![=]>()?;
                    let expr = input.parse::<Expr>()?;
                    extract.aliases.push(parse_path_or_lit_str(&expr)?);
                }
                "flatten" => {
                    extract.flatten = Some(true);
                    if let Some(inherit) = parse_flatten_options(input)? {
                        extract.inherit_default_sources = Some(inherit);
                    }
                }
                "inherit" => {
                    if input.peek(Token![=]) {
                        input.parse::<Token![=]>()?;
                        let expr = input.parse::<Expr>()?;
                        extract.inherit_default_sources = Some(parse_bool_expr(&expr)?);
                    } else {
                        extract.inherit_default_sources = Some(true);
                    }
                }
                "no_inherit" => {
                    extract.inherit_default_sources = Some(false);
                }
                "inherit_default_sources" => {
                    input.parse::<Token![=]>()?;
                    let expr = input.parse::<Expr>()?;
                    extract.inherit_default_sources = Some(parse_bool_expr(&expr)?);
                }
                "oapi" => {
                    extract.oapi_meta = Some(parse_oapi_field_override(input)?);
                }
                _ => {
                    return Err(input.error("unexpected attribute"));
                }
            }
            let _ = input.parse::<Token![,]>();
        }
        Ok(extract)
    }
}

#[derive(Eq, PartialEq, Debug)]
struct SourceInfo {
    from: String,
    parser: String,
}

impl Parse for SourceInfo {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut source = Self {
            from: "body".to_owned(),
            parser: "smart".to_owned(),
        };
        let fields: Punctuated<MetaNameValue, Token![,]> = Punctuated::parse_terminated(input)?;
        for field in fields {
            if field.path.is_ident("from") {
                source.from = parse_path_or_lit_str(&field.value)?.to_lowercase();
            } else if field.path.is_ident("parse") {
                source.parser = parse_path_or_lit_str(&field.value)?.to_lowercase();
            } else {
                return Err(input.error("unexpected attribute"));
            }
        }
        if source.parser.is_empty() {
            source.parser = "smart".to_owned();
        }
        if !["param", "query", "header", "cookie", "body", "depot"].contains(&source.from.as_str())
        {
            return Err(Error::new(
                input.span(),
                format!("source from is invalid: {}", source.from),
            ));
        }
        if !["multimap", "json", "smart"].contains(&source.parser.as_str()) {
            return Err(Error::new(
                input.span(),
                format!("source parser is invalid: {}", source.parser),
            ));
        }
        Ok(source)
    }
}

struct ExtractibleArgs {
    ident: Ident,
    generics: Generics,
    fields: Vec<FieldInfo>,

    default_sources: Vec<SourceInfo>,
    inherit_default_sources: bool,
    rename_all: Option<RenameRule>,
    serde_rename_all: Option<RenameRule>,
    serde_default: bool,
    deny_unknown_fields: bool,
}

impl ExtractibleArgs {
    fn from_derive_input(input: &DeriveInput) -> syn::Result<Self> {
        let ident = input.ident.clone();
        let generics = input.generics.clone();
        let attrs = input.attrs.clone();
        let syn::Data::Struct(data) = &input.data else {
            return Err(Error::new_spanned(
                ident,
                "extractible can only be applied to an struct.",
            ));
        };
        let mut fields = Vec::with_capacity(data.fields.len());
        for field in data.fields.iter() {
            if serde_util::parse_value_for_deserialize(&field.attrs)?
                .is_some_and(|value| value.skip)
            {
                continue;
            }
            fields.push(field.try_into()?);
        }
        let mut default_sources = Vec::new();
        let mut inherit_default_sources = true;
        let mut rename_all = None;
        for attr in &attrs {
            if attr.path().is_ident("salvo")
                && let Ok(Some(metas)) = attribute::find_nested_list(attr, "extract")
            {
                let nested = metas.parse_args_with(Punctuated::<Meta, Comma>::parse_terminated)?;
                for meta in nested {
                    match meta {
                        Meta::List(meta) if meta.path.is_ident("default_source") => {
                            default_sources.push(meta.parse_args()?);
                        }
                        Meta::Path(path) if path.is_ident("no_inherit") => {
                            inherit_default_sources = false;
                        }
                        Meta::NameValue(meta) if meta.path.is_ident("inherit_default_sources") => {
                            inherit_default_sources = parse_bool_expr(&meta.value)?;
                        }
                        Meta::NameValue(meta) if meta.path.is_ident("rename_all") => {
                            rename_all =
                                Some(parse_path_or_lit_str(&meta.value)?.parse::<RenameRule>()?);
                        }
                        Meta::NameValue(meta) if meta.path.is_ident("oapi") => {
                            let mode = parse_path_or_lit_str(&meta.value)?;
                            if mode != "explicit" {
                                return Err(Error::new_spanned(
                                    &meta.value,
                                    "container `oapi` attribute only supports `oapi = \"explicit\"` or `oapi(explicit)`",
                                ));
                            }
                        }
                        Meta::List(meta) if meta.path.is_ident("oapi") => {
                            meta.parse_args_with(|input: ParseStream| {
                                let ident: Ident = input.parse()?;
                                if ident != "explicit" || !input.is_empty() {
                                    return Err(Error::new_spanned(
                                        ident,
                                        "container `oapi(...)` attribute only supports `oapi(explicit)`",
                                    ));
                                }
                                Ok(())
                            })?;
                        }
                        _ => {}
                    }
                }
            }
        }
        let serde_container = serde_util::parse_container_for_deserialize(&attrs)?;
        let deny_unknown_fields = serde_container
            .as_ref()
            .is_some_and(|c| c.deny_unknown_fields);
        let serde_default = serde_container.as_ref().is_some_and(|c| c.is_default);
        let serde_rename_all = serde_container.and_then(|c| c.rename_all);
        Ok(Self {
            ident,
            generics,
            fields,
            default_sources,
            inherit_default_sources,
            rename_all,
            serde_rename_all,
            serde_default,
            deny_unknown_fields,
        })
    }
}

fn metadata_source(salvo: &syn::Path, source: &SourceInfo) -> TokenStream {
    let from = Ident::new(
        &RenameRule::PascalCase.apply_to_field(&source.from),
        Span::call_site(),
    );
    let parser = if source.parser.to_lowercase() == "multimap" {
        Ident::new("MultiMap", Span::call_site())
    } else {
        Ident::new(
            &RenameRule::PascalCase.apply_to_field(&source.parser),
            Span::call_site(),
        )
    };
    let from = quote! {
        #salvo::extract::metadata::SourceFrom::#from
    };
    let parser = quote! {
        #salvo::extract::metadata::SourceParser::#parser
    };
    quote! {
        #salvo::extract::metadata::Source::new(#from, #parser)
    }
}

pub(crate) fn generate(args: DeriveInput) -> Result<TokenStream, Error> {
    let mut args: ExtractibleArgs = ExtractibleArgs::from_derive_input(&args)?;
    let salvo = salvo_crate();
    let (_, ty_generics, _) = args.generics.split_for_impl();
    let mut bounded_generics = args.generics.clone();
    if !args.generics.params.is_empty() {
        bounded_generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote! {
                Self: #salvo::serde::Deserialize<'__macro_gen_ex>
            });
        for field in args.fields.iter().filter(|field| field.flatten) {
            let ty = unwrap_option_type(&field.ty)
                .unwrap_or_else(|| serde_util::proc_macro_util::unwrapped_type(&field.ty));
            bounded_generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote! {
                    #ty: #salvo::extract::Extractible<'__macro_gen_ex>
                });
        }
    }
    let where_clause = &bounded_generics.where_clause;

    let name = &args.ident;
    let mut default_sources = Vec::new();
    let mut fields = Vec::new();
    let generic_metadata = args.generics.type_params().next().is_some()
        || args.generics.const_params().next().is_some();
    let mut nested_bindings = Vec::new();
    let mut nested_keys = Vec::new();

    for source in &args.default_sources {
        let source = metadata_source(&salvo, source);
        default_sources.push(quote! {
            metadata = metadata.add_default_source(#source);
        });
    }
    fn quote_rename_rule(salvo: &syn::Path, rename_all: RenameRule) -> TokenStream {
        let rename_all = match rename_all {
            RenameRule::LowerCase => "LowerCase",
            RenameRule::UpperCase => "UpperCase",
            RenameRule::PascalCase => "PascalCase",
            RenameRule::CamelCase => "CamelCase",
            RenameRule::SnakeCase => "SnakeCase",
            RenameRule::ScreamingSnakeCase => "ScreamingSnakeCase",
            RenameRule::KebabCase => "KebabCase",
            RenameRule::ScreamingKebabCase => "ScreamingKebabCase",
        };
        let rule = Ident::new(rename_all, Span::call_site());
        quote! {
            #salvo::extract::RenameRule::#rule
        }
    }
    let rename_all = if let Some(rename_all) = args.rename_all {
        let rule = quote_rename_rule(&salvo, rename_all);
        Some(quote! {
            metadata = metadata.rename_all(#rule);
        })
    } else {
        None
    };
    let serde_rename_all = if let Some(serde_rename_all) = args.serde_rename_all {
        let rule = quote_rename_rule(&salvo, serde_rename_all);
        Some(quote! {
            metadata = metadata.serde_rename_all(#rule);
        })
    } else {
        None
    };
    let serde_default = args.serde_default.then(|| {
        quote! {
            metadata = metadata.serde_default(true);
        }
    });
    let deny_unknown_fields = args.deny_unknown_fields.then(|| {
        quote! {
            metadata = metadata.deny_unknown_fields(true);
        }
    });
    let inherit_default_sources = (!args.inherit_default_sources).then(|| {
        quote! {
            metadata = metadata.inherit_default_sources(false);
        }
    });

    for field in &mut args.fields {
        let field_ident = field
            .ident
            .as_ref()
            .ok_or_else(|| Error::new_spanned(name, "All fields must be named."))?
            .to_string();
        let field_ident = field_ident.trim_start_matches("r#");
        let mut nested_metadata = None;
        let mut sources = Vec::with_capacity(field.sources.len());
        if field.flatten {
            let inner_ty = unwrap_option_type(&field.ty)
                .unwrap_or_else(|| serde_util::proc_macro_util::unwrapped_type(&field.ty));
            if let Type::Path(ty) = inner_ty {
                let ty = omit_type_path_lifetimes(ty);
                let nested = if generic_metadata {
                    let binding = Ident::new(
                        &format!("__salvo_nested_metadata_{}", nested_bindings.len()),
                        Span::call_site(),
                    );
                    nested_bindings.push(quote! {
                        let #binding = <#ty as #salvo::extract::Extractible>::metadata();
                    });
                    nested_keys.push(quote! { ::std::ptr::from_ref(#binding).addr() });
                    quote! { #binding }
                } else {
                    quote! { <#ty as #salvo::extract::Extractible>::metadata() }
                };
                nested_metadata = Some(quote! {
                    field = field.metadata(#nested);
                    field = field.flatten(true);
                });
            } else {
                return Err(Error::new_spanned(name, "Invalid type for request source."));
            }
        } else {
            for source in &field.sources {
                let source = metadata_source(&salvo, source);
                sources.push(quote! {
                    field = field.add_source(#source);
                });
            }
        }
        if nested_metadata.is_some() && field.sources.len() > 1 {
            return Err(Error::new_spanned(
                name,
                "Only one source can be from request.",
            ));
        }
        let aliases = field.aliases.iter().map(|alias| {
            quote! {
                field = field.add_alias(#alias);
            }
        });
        let rename = field.rename.as_ref().map(|rename| {
            quote! {
                field = field.rename(#rename);
            }
        });
        let serde_rename = field.serde_rename.as_ref().map(|serde_rename| {
            quote! {
                field = field.serde_rename(#serde_rename);
            }
        });
        let serde_aliases = field.serde_aliases.iter().map(|alias| {
            quote! {
                field = field.add_alias(#alias);
            }
        });
        let has_default = field.has_default.then(|| {
            quote! {
                field = field.has_default(true);
            }
        });
        let is_optional = field.is_optional.then(|| {
            quote! {
                field = field.is_optional(true);
            }
        });
        let field_inherit_defaults = field.inherit_default_sources.map(|inherit| {
            quote! {
                field = field.inherit_default_sources(#inherit);
            }
        });
        fields.push(quote! {
            let mut field = #salvo::extract::metadata::Field::new(#field_ident);
            #nested_metadata
            #field_inherit_defaults
            #(#sources)*
            #(#aliases)*
            #rename
            #serde_rename
            #(#serde_aliases)*
            #has_default
            #is_optional
            metadata = metadata.add_field(field);
        });
    }

    let mt = name.to_string();
    let initialize_metadata = quote! {
        let mut metadata = #salvo::extract::Metadata::new(#mt);
        #(#default_sources)*
        #inherit_default_sources
        #rename_all
        #serde_rename_all
        #serde_default
        #deny_unknown_fields
        #(#fields)*
        metadata
    };
    let metadata_body = if nested_bindings.is_empty() {
        quote! {
            static METADATA: ::std::sync::OnceLock<#salvo::extract::Metadata> = ::std::sync::OnceLock::new();
            METADATA.get_or_init(|| { #initialize_metadata })
        }
    } else {
        // A generic function's static is shared by all its instantiations. The only
        // type-dependent parts of this metadata are its flattened child references,
        // so key by those references instead of TypeId (which would require 'static
        // extractors). Equivalent compositions can safely share the parent metadata.
        // Resolve children before locking: Outer<Outer<T>> re-enters this same cache.
        let nested_count = nested_keys.len();
        quote! {
            #(#nested_bindings)*
            static METADATA: ::std::sync::OnceLock<::std::sync::Mutex<
                ::std::collections::HashMap<[usize; #nested_count], &'static #salvo::extract::Metadata>
            >> = ::std::sync::OnceLock::new();
            let mut cache = METADATA.get_or_init(::std::default::Default::default)
                .lock().unwrap_or_else(|error| error.into_inner());
            *cache.entry([#(#nested_keys),*]).or_insert_with(|| {
                ::std::boxed::Box::leak(::std::boxed::Box::new({ #initialize_metadata }))
            })
        }
    };
    let metadata = quote! {
        fn metadata() -> &'static #salvo::extract::Metadata {
            #metadata_body
        }
    };
    let ex_lifetime: syn::LifetimeParam = syn::parse_quote!('__macro_gen_ex);
    let mut generics = args.generics.clone();
    generics
        .params
        .insert(0, syn::GenericParam::Lifetime(ex_lifetime));
    let impl_generics_de = generics.split_for_impl().0;
    let code = quote! {
        impl #impl_generics_de #salvo::extract::Extractible<'__macro_gen_ex> for #name #ty_generics #where_clause {
            #metadata

            #[allow(refining_impl_trait)]
            async fn extract(req: &'__macro_gen_ex mut #salvo::http::Request, depot: &'__macro_gen_ex mut #salvo::Depot) -> ::std::result::Result<Self, #salvo::http::ParseError>
            where
                Self: Sized {
                #salvo::serde::from_request(req, depot, Self::metadata()).await
            }
        }
    };
    Ok(code)
}

fn parse_oapi_field_override(input: ParseStream) -> syn::Result<(bool, bool)> {
    if input.peek(Token![=]) {
        input.parse::<Token![=]>()?;
        let expr = input.parse::<Expr>()?;
        let mode = parse_path_or_lit_str(&expr)?;
        if !matches!(mode.as_str(), "explicit" | "skip") {
            return Err(Error::new_spanned(
                expr,
                "field `oapi = ...` expects `\"explicit\"` or `\"skip\"`",
            ));
        }
        return Ok((false, false));
    }
    let content;
    syn::parenthesized!(content in input);
    if content.is_empty() {
        return Err(Error::new(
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
                    return Err(Error::new_spanned(
                        key,
                        "duplicate `explicit` in `oapi(...)`",
                    ));
                }
                explicit = true;
            }
            "skip" => {
                if skip {
                    return Err(Error::new_spanned(key, "duplicate `skip` in `oapi(...)`"));
                }
                skip = true;
            }
            "source" => {
                if source.is_some() {
                    return Err(Error::new_spanned(key, "duplicate `source` in `oapi(...)`"));
                }
                content.parse::<Token![=]>()?;
                let expr = content.parse::<Expr>()?;
                let from = parse_path_or_lit_str(&expr)?.to_lowercase();
                if !["param", "query", "header", "cookie", "body"].contains(&from.as_str()) {
                    return Err(Error::new_spanned(
                        expr,
                        format!("invalid `oapi(source = ...)` location `{from}`"),
                    ));
                }
                source = Some(from);
            }
            "required" => {
                if required.is_some() {
                    return Err(Error::new_spanned(
                        key,
                        "duplicate `required` in `oapi(...)`",
                    ));
                }
                content.parse::<Token![=]>()?;
                let lit: syn::LitBool = content.parse()?;
                required = Some(lit.value);
            }
            _ => {
                return Err(Error::new_spanned(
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
        return Err(Error::new(
            content.span(),
            "`oapi(skip)` cannot be combined with `explicit`, `source`, or `required`",
        ));
    }
    if source.as_deref() == Some("param") && required == Some(false) {
        return Err(Error::new(
            content.span(),
            "`oapi(source = \"param\", required = false)` is invalid because OpenAPI `in: path` parameters must always be `required: true`",
        ));
    }
    Ok((required == Some(false), source.is_some()))
}

fn parse_path_or_lit_str(expr: &Expr) -> syn::Result<String> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Ok(s.value()),
        Expr::Path(ExprPath { path, .. }) => Ok(path.require_ident()?.to_string()),
        _ => Err(Error::new_spanned(expr, "invalid ident or lit str")),
    }
}

#[cfg(test)]
mod tests {
    use syn::parse_quote;

    use super::generate;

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
        ] {
            assert!(generate(bad).is_err());
        }

        let valid = parse_quote! {
            struct ValidStandaloneRequired {
                #[salvo(extract(source(from = "query"), alias = "q", oapi(required = false)))]
                query: String,
                #[salvo(extract(source(from = "query"), alias = "k", oapi(explicit, required = false)))]
                key: String,
            }
        };
        assert!(generate(valid).is_ok());
    }
}
