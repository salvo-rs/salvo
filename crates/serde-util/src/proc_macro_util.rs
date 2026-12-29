//! Shared procedural-macro helpers used across `salvo_macros`,
//! `salvo-oapi-macros`, and `salvo-craft-macros`.

use std::collections::HashSet;

use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Group, Ident, Span, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::visit_mut::VisitMut;
use syn::{
    Attribute, Block, FnArg, GenericParam, Generics, Item, Lifetime, Pat, PatType, Receiver,
    Signature, Token, Type, TypePath, Visibility, WhereClause, WherePredicate,
};

/// Generate the runtime Handler implementation. The callback receives each
/// extractor's argument name and lifetime-erased type in call order, allowing
/// endpoint metadata to be emitted without an OpenAPI dependency here.
pub fn generate_handle_fn(
    salvo: &syn::Path,
    sig: &Signature,
    reserved: &HashSet<String>,
    mut on_extract: impl FnMut(&str, &TypePath),
) -> syn::Result<TokenStream> {
    let mut reserved = reserved.clone();
    let name = &sig.ident;
    let __macro_gen_conn = fresh_binding("__macro_gen_conn", &mut reserved);
    let __macro_gen_ctrl = fresh_binding("__macro_gen_ctrl", &mut reserved);
    let __macro_gen_data = fresh_binding("__macro_gen_data", &mut reserved);
    let __macro_gen_depot = fresh_binding("__macro_gen_depot", &mut reserved);
    let __macro_gen_err = fresh_binding("__macro_gen_err", &mut reserved);
    let __macro_gen_req = fresh_binding("__macro_gen_req", &mut reserved);
    let __macro_gen_res = fresh_binding("__macro_gen_res", &mut reserved);
    let __macro_gen_status_code = fresh_binding("__macro_gen_status_code", &mut reserved);

    let mut extract_ts = Vec::with_capacity(sig.inputs.len());
    let mut call_args: Vec<Ident> = Vec::with_capacity(sig.inputs.len());
    let mut needs_conn = false;
    for input in &sig.inputs {
        match parse_input_type(input) {
            InputType::Request(_pat) => {
                call_args.push(__macro_gen_req.clone());
            }
            InputType::Depot(_pat) => {
                call_args.push(__macro_gen_depot.clone());
            }
            InputType::Response(_pat) => {
                call_args.push(__macro_gen_res.clone());
            }
            InputType::FlowCtrl(_pat) => {
                call_args.push(__macro_gen_ctrl.clone());
            }
            InputType::ConnCtrl(_pat) => {
                needs_conn = true;
                call_args.push(__macro_gen_conn.clone());
            }
            InputType::Unknown => {
                return Err(syn::Error::new_spanned(
                    &sig.inputs,
                    "the inputs parameters must be Request, Depot, Response, FlowCtrl or ConnCtrl",
                ));
            }
            InputType::NoReference(pat) => {
                if let (Some(idv), Type::Path(ty)) =
                    (extract_arg_name(&pat.pat), unwrapped_type(&pat.ty))
                {
                    let id = match &*pat.pat {
                        Pat::Ident(pat_ident)
                            if pat_ident.by_ref.is_none() && pat_ident.subpat.is_none() =>
                        {
                            pat_ident.ident.clone()
                        }
                        _ => fresh_binding("__macro_gen_arg", &mut reserved),
                    };
                    call_args.push(id.clone());
                    let ty = omit_type_path_lifetimes(ty);
                    on_extract(&idv, &ty);

                    extract_ts.push(quote!{
                        let #id: #ty = match <#ty as #salvo::Extractible>::extract_with_arg(#__macro_gen_req, #__macro_gen_depot, #idv).await {
                            Ok(#__macro_gen_data) => #__macro_gen_data,
                            Err(#__macro_gen_err) => {
                                #salvo::Writer::write(#__macro_gen_err, #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
                                // If status code is not set or is not error, set it to 400.
                                let #__macro_gen_status_code = #__macro_gen_res.status_code.unwrap_or_default();
                                if !#__macro_gen_status_code.is_client_error() && !#__macro_gen_status_code.is_server_error() {
                                    #__macro_gen_res.status_code(#salvo::http::StatusCode::BAD_REQUEST);
                                }
                                return;
                            }
                        };
                    });
                } else {
                    return Err(syn::Error::new_spanned(pat, "invalid param definition"));
                }
            }
            InputType::Receiver(_) => {
                call_args.push(Ident::new("self", Span::call_site()));
            }
        }
    }
    let conn_init = needs_conn.then(|| {
        quote! {
            let #__macro_gen_conn = &mut #__macro_gen_ctrl.conn().clone();
        }
    });

    let await_call = sig.asyncness.map(|_| quote!(.await));
    let call = quote!(Self::#name(#(#call_args),*)#await_call);
    let body = match sig.output {
        syn::ReturnType::Default => call,
        syn::ReturnType::Type(..) => quote! {
            #salvo::Writer::write(#call, #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
        },
    };
    Ok(quote! {
        async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
            #conn_init
            #(#extract_ts)*
            #body
        }
    })
}

/// Classified function parameter in a Salvo `#[handler]` or `#[endpoint]` signature.
#[derive(Debug)]
pub enum InputType<'a> {
    /// `&Request` or `&mut Request`.
    Request(&'a PatType),
    /// `&Depot` or `&mut Depot`.
    Depot(&'a PatType),
    /// `&Response` or `&mut Response`.
    Response(&'a PatType),
    /// `&FlowCtrl` or `&mut FlowCtrl`.
    FlowCtrl(&'a PatType),
    /// `&ConnCtrl` or `&mut ConnCtrl`.
    ConnCtrl(&'a PatType),
    /// Unrecognized reference parameter.
    Unknown,
    /// Method receiver (`&self`, `self`, etc.).
    Receiver(&'a Receiver),
    /// Value extractor parameter (not a reference).
    NoReference(&'a PatType),
}

// Workspace crates declare an `extern crate self as ...` alias too, so the same
// absolute path works both inside the defining crate and in downstream tests.
fn dependency_path(name: &str) -> syn::Path {
    let ident = Ident::new(name, Span::call_site());
    syn::parse_quote!(::#ident)
}

fn resolved_name(package: &str) -> Option<String> {
    match crate_name(package).ok()? {
        FoundCrate::Itself => Some(package.replace('-', "_")),
        FoundCrate::Name(name) => Some(name),
    }
}

// proc-macro-crate also finds dev-dependencies. Only consult the manifest
// when both paths resolve, using the resolved aliases (including workspace renames).
fn prefer_core_from_manifest(source: &str, facade: &str, core: &str) -> Option<bool> {
    let manifest = toml_edit::Document::parse(source).ok()?;
    let dependency = |section: &str, name: &str| {
        manifest
            .get(section)?
            .as_table_like()?
            .iter()
            .find_map(|(key, value)| (key.replace('-', "_") == name).then_some(value))
    };
    dependency("dev-dependencies", facade)?;
    let core = dependency("dependencies", core)?;
    Some(
        dependency("dependencies", facade).is_none()
            && !core
                .get("optional")
                .and_then(toml_edit::Item::as_bool)
                .unwrap_or(false),
    )
}

fn prefer_core(facade: &str, core: &str) -> Option<bool> {
    type CacheKey = (std::ffi::OsString, String, String);
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<CacheKey, Option<bool>>>,
    > = std::sync::LazyLock::new(Default::default);

    let dir = std::env::var_os("CARGO_MANIFEST_DIR")?;
    let key = (dir.clone(), facade.to_owned(), core.to_owned());
    if let Some(&cached) = CACHE
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(&key)
    {
        return cached;
    }
    let result = std::fs::read_to_string(std::path::Path::new(&dir).join("Cargo.toml"))
        .ok()
        .and_then(|source| prefer_core_from_manifest(&source, facade, core));
    CACHE
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(key, result);
    result
}

/// Resolve the path to `salvo` or `salvo_core` in the caller's `Cargo.toml`.
#[must_use]
pub fn salvo_crate() -> syn::Path {
    match (resolved_name("salvo"), resolved_name("salvo_core")) {
        (Some(facade), Some(core)) if prefer_core(&facade, &core) == Some(true) => {
            dependency_path(&core)
        }
        (Some(facade), _) => dependency_path(&facade),
        (None, Some(core)) => dependency_path(&core),
        (None, None) => dependency_path("salvo"),
    }
}

/// Resolve the path to `salvo-oapi` (falling back to `salvo` / `salvo_core`).
#[must_use]
pub fn oapi_crate() -> syn::Path {
    // The facade can provide OpenAPI to tests even if handlers use salvo_core.
    let name = resolved_name("salvo-oapi")
        .or_else(|| resolved_name("salvo"))
        .or_else(|| resolved_name("salvo_core"));
    dependency_path(name.as_deref().unwrap_or("salvo"))
}

/// Remove syntactic groups introduced by parentheses or `macro_rules!` type fragments.
#[must_use]
pub fn unwrapped_type(mut ty: &Type) -> &Type {
    loop {
        ty = match ty {
            Type::Group(group) => &group.elem,
            Type::Paren(paren) => &paren.elem,
            _ => return ty,
        };
    }
}

/// Classify a handler/endpoint parameter into [`InputType`].
#[must_use]
pub fn parse_input_type(input: &FnArg) -> InputType<'_> {
    if let FnArg::Typed(p) = input {
        if let Type::Reference(ty) = unwrapped_type(&p.ty) {
            if let Type::Path(nty) = unwrapped_type(&ty.elem) {
                let ident = &nty
                    .path
                    .segments
                    .last()
                    .expect("path segments should not be empty")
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
        InputType::Unknown
    }
}

/// Replace every named lifetime in a type path with the elided `'_`, leaving
/// `'static` intact, so the type can be used in an `Extractible` or `EndpointArgRegister`
/// bound without carrying caller lifetimes.
#[must_use]
pub fn omit_type_path_lifetimes(ty_path: &TypePath) -> TypePath {
    struct ElideLifetimes {
        elided: Lifetime,
    }
    impl VisitMut for ElideLifetimes {
        fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
            if lifetime.ident != "static" {
                *lifetime = self.elided.clone();
            }
        }
        fn visit_macro_mut(&mut self, mac: &mut syn::Macro) {
            let tokens = std::mem::take(&mut mac.tokens);
            mac.tokens = elide_lifetimes_in_tokens(tokens, &self.elided);
        }
    }
    let mut ty_path = ty_path.clone();
    VisitMut::visit_type_path_mut(
        &mut ElideLifetimes {
            elided: syn::parse_quote!('_),
        },
        &mut ty_path,
    );
    ty_path
}

fn elide_lifetimes_in_tokens(tokens: TokenStream, elided: &Lifetime) -> TokenStream {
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
                if let Some(TokenTree::Ident(ident)) = iter.peek()
                    && *ident != "static"
                {
                    elided.to_tokens(&mut out);
                    iter.next();
                    continue;
                }
                out.extend([TokenTree::Punct(punct)]);
            }
            other => out.extend([other]),
        }
    }
    out
}

/// Keep only configuration effects (`#[cfg(...)]` and `#[cfg_attr(..., cfg(...))]`)
/// when guarding generated sibling items.
pub fn cfg_attributes(attributes: &[Attribute]) -> syn::Result<Vec<Attribute>> {
    fn filter(meta: &syn::Meta) -> syn::Result<Option<syn::Meta>> {
        if meta.path().is_ident("cfg") {
            return Ok(Some(meta.clone()));
        }
        if let syn::Meta::List(list) = meta
            && list.path.is_ident("cfg_attr")
        {
            let (predicate, arguments) =
                list.parse_args_with(|input: syn::parse::ParseStream| {
                    let mut predicate = TokenStream::new();
                    while !input.is_empty() && !input.peek(Token![,]) {
                        predicate.extend([input.parse::<TokenTree>()?]);
                    }
                    if predicate.is_empty() {
                        return Err(input.error("cfg_attr requires a predicate"));
                    }
                    input.parse::<Token![,]>()?;
                    let arguments =
                        syn::punctuated::Punctuated::<syn::Meta, Token![,]>::parse_terminated(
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

/// Allocate local bindings outside every identifier supplied by the caller.
pub fn fresh_binding(base: &str, reserved: &mut HashSet<String>) -> Ident {
    let mut name = base.to_owned();
    let mut suffix = 0;
    while !reserved.insert(name.clone()) {
        suffix += 1;
        name = format!("{base}_{suffix}");
    }
    Ident::new(&name, Span::mixed_site())
}

/// Collect all raw-stripped identifier strings present in a token stream.
#[must_use]
pub fn reserved_identifiers(tokens: TokenStream) -> HashSet<String> {
    fn collect(tokens: TokenStream, names: &mut HashSet<String>) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => {
                    names.insert(ident.to_string().trim_start_matches("r#").to_owned());
                }
                TokenTree::Group(group) => collect(group.stream(), names),
                _ => {}
            }
        }
    }
    let mut names = HashSet::new();
    collect(tokens, &mut names);
    names
}

/// Extract the parameter argument name from a pattern (supporting single-field tuple
/// destructuring, parentheses, references, and wildcards/struct patterns).
#[must_use]
pub fn extract_arg_name(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(pat_ident) => Some(
            pat_ident
                .ident
                .unraw()
                .to_string()
                .trim_start_matches('_')
                .to_owned(),
        ),
        Pat::TupleStruct(ts) => {
            if ts.elems.len() == 1 {
                extract_arg_name(&ts.elems[0])
            } else {
                Some(String::new())
            }
        }
        Pat::Paren(paren) => extract_arg_name(&paren.pat),
        Pat::Reference(reference) => extract_arg_name(&reference.pat),
        Pat::Wild(_) | Pat::Struct(_) | Pat::Tuple(_) | Pat::Slice(_) => Some(String::new()),
        _ => None,
    }
}

/// Wrap generated handler `impl` blocks in an anonymous `const` scope when a
/// parameter or local binding reuses the handler function's identifier.
#[must_use]
pub fn binding_scope(sig: &Signature, body: &Block, implementations: TokenStream) -> TokenStream {
    struct Bindings<'a> {
        name: &'a Ident,
        found: bool,
    }
    impl Bindings<'_> {
        fn matches(&self, ident: &Ident) -> bool {
            ident.unraw() == self.name.unraw()
        }

        fn imported_name(&self, tree: &syn::UseTree, parent: Option<&Ident>) -> bool {
            match tree {
                syn::UseTree::Name(item) if item.ident == "self" => {
                    parent.is_some_and(|ident| self.matches(ident))
                }
                syn::UseTree::Name(item) => self.matches(&item.ident),
                syn::UseTree::Rename(item) => self.matches(&item.rename),
                syn::UseTree::Path(item) => self.imported_name(&item.tree, Some(&item.ident)),
                syn::UseTree::Group(item) => item
                    .items
                    .iter()
                    .any(|tree| self.imported_name(tree, parent)),
                syn::UseTree::Glob(_) => true,
            }
        }

        fn declares_local_name(&self, item: &Item) -> bool {
            match item {
                Item::Fn(item) => self.matches(&item.sig.ident),
                Item::Const(item) => self.matches(&item.ident),
                Item::Static(item) => self.matches(&item.ident),
                Item::Struct(item) if !matches!(item.fields, syn::Fields::Named(_)) => {
                    self.matches(&item.ident)
                }
                Item::Use(item) => self.imported_name(&item.tree, None),
                Item::ForeignMod(item) => item.items.iter().any(|item| match item {
                    syn::ForeignItem::Fn(item) => self.matches(&item.sig.ident),
                    syn::ForeignItem::Static(item) => self.matches(&item.ident),
                    _ => false,
                }),
                _ => false,
            }
        }
    }
    impl<'ast> Visit<'ast> for Bindings<'_> {
        fn visit_pat_ident(&mut self, pattern: &'ast syn::PatIdent) {
            self.found |= self.matches(&pattern.ident);
            syn::visit::visit_pat_ident(self, pattern);
        }

        fn visit_block(&mut self, block: &'ast Block) {
            if block
                .stmts
                .iter()
                .any(|stmt| matches!(stmt, syn::Stmt::Item(item) if self.declares_local_name(item)))
            {
                return;
            }
            syn::visit::visit_block(self, block);
        }

        fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}

        fn visit_item_foreign_mod(&mut self, _: &'ast syn::ItemForeignMod) {}

        fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
            if item.default.is_some() {
                syn::visit::visit_trait_item_fn(self, item);
            }
        }

        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            if item
                .sig
                .generics
                .const_params()
                .any(|param| self.matches(&param.ident))
            {
                return;
            }
            syn::visit::visit_item_fn(self, item);
        }
    }

    let name = &sig.ident;
    let mut bindings = Bindings { name, found: false };
    bindings.visit_signature(sig);
    bindings.visit_block(body);
    if !bindings.found {
        return implementations;
    }
    quote! { const _: () = {
        #[allow(dead_code, non_snake_case)]
        fn #name() {}
        #implementations
    }; }
}

/// Partitioned generics for turning a standalone (possibly generic) `fn` into a
/// zero-sized Salvo handler type + inherent method + `Handler` implementation.
#[derive(Debug)]
pub struct SplitFnGenerics {
    /// Struct definition (and `new`/`Default`/`Clone`/`Copy`/`Debug` impls when generic).
    pub struct_def: TokenStream,
    /// Generics for the inherent `impl` block (empty for non-generic functions).
    pub inherent_generics: Generics,
    /// Generics for `impl Handler` and OpenAPI metadata traits (adds `Self: 'static` when
    /// generic).
    pub handler_generics: Generics,
    /// Concrete/parameterized handler type token stream (`#name` or `#name #ty_generics`).
    pub type_path: TokenStream,
}

/// Partition `sig.generics` so type and const parameters lift onto the generated
/// handler struct while lifetime parameters remain on the inherent method.
///
/// For functions without type or const parameters, `sig` is left untouched and
/// unit struct `struct #name;` is emitted.
pub fn split_fn_generics_for_struct<'a>(
    vis: &Visibility,
    sig: &mut Signature,
    public_attrs: impl IntoIterator<Item = &'a Attribute>,
) -> SplitFnGenerics {
    let name = &sig.ident;
    let public_attrs: Vec<&Attribute> = public_attrs.into_iter().collect();
    let has_type_or_const = sig
        .generics
        .params
        .iter()
        .any(|param| matches!(param, GenericParam::Type(_) | GenericParam::Const(_)));

    if !has_type_or_const {
        let struct_def = quote! {
            #(#public_attrs)*
            #[allow(non_camel_case_types)]
            #[derive(Debug)]
            #vis struct #name;
        };
        return SplitFnGenerics {
            struct_def,
            inherent_generics: Generics::default(),
            handler_generics: Generics::default(),
            type_path: quote! { #name },
        };
    }

    let mut fn_lifetimes = Vec::new();
    let mut fn_lifetime_idents = HashSet::new();
    let mut struct_decl_generics = Generics::default();
    let mut unbounded_generics = Generics::default();
    let mut bounded_generics = Generics::default();
    let mut type_idents = Vec::new();

    for param in std::mem::take(&mut sig.generics.params) {
        match param {
            GenericParam::Lifetime(lt) => {
                fn_lifetime_idents.insert(lt.lifetime.ident.to_string());
                fn_lifetimes.push(GenericParam::Lifetime(lt));
            }
            GenericParam::Type(tp) => {
                type_idents.push(tp.ident.clone());
                let mut decl_tp = tp.clone();
                decl_tp.colon_token = None;
                decl_tp.bounds.clear();
                struct_decl_generics
                    .params
                    .push(GenericParam::Type(decl_tp));

                let mut unb_tp = tp.clone();
                unb_tp.colon_token = None;
                unb_tp.bounds.clear();
                unb_tp.default = None;
                unbounded_generics.params.push(GenericParam::Type(unb_tp));

                let mut bnd_tp = tp;
                bnd_tp.default = None;
                bounded_generics.params.push(GenericParam::Type(bnd_tp));
            }
            GenericParam::Const(cp) => {
                struct_decl_generics
                    .params
                    .push(GenericParam::Const(cp.clone()));
                let mut clean_cp = cp;
                clean_cp.default = None;
                unbounded_generics
                    .params
                    .push(GenericParam::Const(clean_cp.clone()));
                bounded_generics.params.push(GenericParam::Const(clean_cp));
            }
        }
    }

    let where_clause = sig.generics.where_clause.take();
    if fn_lifetimes.is_empty() {
        sig.generics = Generics::default();
    } else {
        sig.generics.lt_token = Some(Default::default());
        sig.generics.params.extend(fn_lifetimes);
        sig.generics.gt_token = Some(Default::default());
    }

    struct MentionsLifetime<'a> {
        lifetimes: &'a HashSet<String>,
        found: bool,
    }
    impl<'ast> Visit<'ast> for MentionsLifetime<'_> {
        fn visit_lifetime(&mut self, i: &'ast Lifetime) {
            if self.lifetimes.contains(&i.ident.to_string()) {
                self.found = true;
            }
        }
    }

    if let Some(where_clause) = where_clause {
        let mut struct_preds = Vec::new();
        let mut fn_preds = Vec::new();
        for pred in where_clause.predicates {
            let mut checker = MentionsLifetime {
                lifetimes: &fn_lifetime_idents,
                found: false,
            };
            checker.visit_where_predicate(&pred);
            if checker.found {
                fn_preds.push(pred);
            } else {
                struct_preds.push(pred);
            }
        }
        if !struct_preds.is_empty() {
            bounded_generics.where_clause = Some(WhereClause {
                where_token: Default::default(),
                predicates: struct_preds.into_iter().collect(),
            });
        }
        if !fn_preds.is_empty() {
            sig.generics.where_clause = Some(WhereClause {
                where_token: Default::default(),
                predicates: fn_preds.into_iter().collect(),
            });
        }
    }

    let mut handler_generics = bounded_generics.clone();
    let static_pred: WherePredicate = syn::parse_quote!(Self: 'static);
    handler_generics
        .make_where_clause()
        .predicates
        .push(static_pred);

    let (unb_impl, ty_generics, _) = unbounded_generics.split_for_impl();
    let type_path = quote! { #name #ty_generics };

    let struct_def = quote! {
        #(#public_attrs)*
        #[allow(non_camel_case_types)]
        #vis struct #name #struct_decl_generics(::std::marker::PhantomData<fn() -> (#(#type_idents,)*)>);
        impl #unb_impl #name #ty_generics {
            /// Creates a zero-sized handler instance for this generic specialization.
            #[inline]
            #[must_use]
            #vis const fn new() -> Self {
                Self(::std::marker::PhantomData)
            }
        }
        impl #unb_impl ::std::default::Default for #name #ty_generics {
            #[inline]
            fn default() -> Self {
                Self::new()
            }
        }
        impl #unb_impl ::std::clone::Clone for #name #ty_generics {
            #[inline]
            fn clone(&self) -> Self {
                *self
            }
        }
        impl #unb_impl ::std::marker::Copy for #name #ty_generics {}
        impl #unb_impl ::std::fmt::Debug for #name #ty_generics {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(::std::stringify!(#name)).finish()
            }
        }
    };

    SplitFnGenerics {
        struct_def,
        inherent_generics: bounded_generics,
        handler_generics,
        type_path,
    }
}

#[cfg(test)]
mod tests {
    use quote::{ToTokens, quote};
    use syn::{Signature, TypePath, Visibility, parse_quote};

    use super::{
        cfg_attributes, omit_type_path_lifetimes, prefer_core_from_manifest,
        split_fn_generics_for_struct,
    };

    fn elide(src: &str) -> String {
        let ty: TypePath = syn::parse_str(src).unwrap();
        omit_type_path_lifetimes(&ty)
            .into_token_stream()
            .to_string()
    }

    #[test]
    fn omit_replaces_named_lifetimes_but_keeps_static_and_macros() {
        assert_eq!(elide("QueryParam<'a, T>"), "QueryParam < '_ , T >");
        assert_eq!(elide("Cow<'static, str>"), "Cow < 'static , str >");
        assert_eq!(elide("Foo<'a, 'static, T>"), "Foo < '_ , 'static , T >");
        assert_eq!(elide("Vec<String>"), "Vec < String >");
        let out = elide("JsonBody<borrowed!('a, 'static)>");
        assert!(out.contains("'_"), "{out}");
        assert!(out.contains("'static"), "{out}");
        assert!(!out.contains("'a"), "{out}");
    }

    #[test]
    fn nested_cfg_attr_keeps_conditions_without_unrelated_attributes() {
        let input = parse_quote!(#[cfg_attr(feature = "outer", inline, cfg_attr(feature = "inner", cfg(any()), allow(dead_code)))]);
        let actual = cfg_attributes(&[input]).unwrap();
        let expected: syn::Attribute =
            parse_quote!(#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", cfg(any())))]);
        assert_eq!(
            quote!(#(#actual)*).to_string(),
            quote!(#expected).to_string()
        );
        let unrelated = parse_quote!(#[cfg_attr(feature = "outer", inline)]);
        assert!(cfg_attributes(&[unrelated]).unwrap().is_empty());
    }

    #[test]
    fn split_fn_generics_lifts_type_and_const_while_keeping_lifetimes_on_method() {
        let mut sig: Signature = parse_quote!(async fn echo<'a, T: Clone = String, const N: usize = 4>(x: &'a str) where T: Send, 'a: 'a);
        let vis: Visibility = parse_quote!(pub);
        let split = split_fn_generics_for_struct(&vis, &mut sig, []);
        assert_eq!(split.type_path.to_string(), "echo < T , N >");
        assert_eq!(sig.generics.params.len(), 1);
        let mut sig_no_lt: Signature = parse_quote!(async fn plain_generic<T>(x: T) where T: Send);
        let split_no_lt = split_fn_generics_for_struct(&vis, &mut sig_no_lt, []);
        assert!(split_no_lt.handler_generics.where_clause.is_some());
        assert!(
            split_no_lt
                .handler_generics
                .where_clause
                .unwrap()
                .to_token_stream()
                .to_string()
                .contains("T : Send")
        );
    }

    #[test]
    fn prefer_core_manifest_parsing_distinguishes_dev_facade_and_optional_core() {
        let dev_facade_required_core = r#"
            [dependencies]
            salvo_core = { workspace = true }
            [dev-dependencies]
            salvo = { path = "../salvo" }
        "#;
        assert_eq!(
            prefer_core_from_manifest(dev_facade_required_core, "salvo", "salvo_core"),
            Some(true)
        );

        let optional_core = r#"
            [dependencies]
            salvo_core = { workspace = true, optional = true }
            [dev-dependencies]
            salvo = { path = "../salvo" }
        "#;
        assert_eq!(
            prefer_core_from_manifest(optional_core, "salvo", "salvo_core"),
            Some(false)
        );

        let direct_facade = r#"
            [dependencies]
            salvo = { workspace = true }
            salvo_core = { workspace = true }
            [dev-dependencies]
            salvo = { path = "../salvo" }
        "#;
        assert_eq!(
            prefer_core_from_manifest(direct_facade, "salvo", "salvo_core"),
            Some(false)
        );
    }
}
