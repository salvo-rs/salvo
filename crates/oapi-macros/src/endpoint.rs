use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::spanned::Spanned;
use syn::{Expr, Generics, Ident, ImplItem, Item, Lit, Pat, ReturnType, Signature, Type};

use crate::doc_comment::CommentAttributes;
use crate::shared::{
    binding_scope, cfg_attributes, extract_arg_name, fresh_binding, reserved_identifiers,
    split_fn_generics_for_struct,
};
use crate::{
    Array, DiagLevel, DiagResult, Diagnostic, InputType, Operation, omit_type_path_lifetimes,
    parse_input_type, unwrapped_type,
};

mod attr;
pub(crate) use attr::EndpointAttr;

/// Encode the concrete type syntax injectively into an identifier suffix.
/// Hex-encoding every UTF-8 byte keeps punctuation, underscores and Unicode
/// distinct, rather than allowing different owners to share sanitized helpers.
fn type_name_suffix(ty: &Type) -> Ident {
    let raw = ty.to_token_stream().to_string();
    let mut encoded = String::from("type_");
    for byte in raw.bytes() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    Ident::new(&encoded, Span::call_site())
}

struct EndpointImplSpec<'a> {
    salvo: &'a syn::Path,
    oapi: &'a syn::Path,
    attr: &'a EndpointAttr<'a>,
    type_path: &'a TokenStream,
    generics: &'a Generics,
    hfn: TokenStream,
    modifiers: Vec<TokenStream>,
    cfg: &'a [syn::Attribute],
}

fn build_creator_body(
    salvo: &syn::Path,
    oapi: &syn::Path,
    attr: &EndpointAttr<'_>,
    mut modifiers: Vec<TokenStream>,
    auto_operation_id: TokenStream,
) -> DiagResult<TokenStream> {
    let opt = Operation::new(attr);
    modifiers.append(opt.modifiers()?.as_mut());
    let mut status_code_tokens = Vec::with_capacity(attr.status_codes.len());
    for expr in &attr.status_codes {
        match expr {
            Expr::Lit(expr_lit) => match &expr_lit.lit {
                Lit::Int(lit_int) => {
                    let code: u16 = lit_int.base10_parse().map_err(|e| {
                        Diagnostic::spanned(lit_int.span(), DiagLevel::Error, e.to_string())
                    })?;
                    if !(100..=599).contains(&code) {
                        return Err(Diagnostic::spanned(
                            lit_int.span(),
                            DiagLevel::Error,
                            format!(
                                "invalid HTTP status code `{code}`: must be in the range 100..=599"
                            ),
                        ));
                    }
                    status_code_tokens.push(quote! {
                        #salvo::http::StatusCode::from_u16(#code)
                            .expect("status code validated at compile time")
                    });
                }
                _ => {
                    return Err(Diagnostic::spanned(
                        expr_lit.span(),
                        DiagLevel::Error,
                        "`status_codes` entries must be integer literals or `StatusCode` expressions",
                    ));
                }
            },
            _ => status_code_tokens.push(quote! { #expr }),
        }
    }
    let status_codes = Array::from_iter(status_code_tokens);
    let modifiers = (!modifiers.is_empty()).then(|| {
        quote! {{
            let operation = &mut operation;
            #(#modifiers)*
            operation.finalize_responses_with_components(components, status_codes);
        }}
    });
    Ok(quote! {
        let status_codes: &[#salvo::http::StatusCode] = &#status_codes;
        let mut operation = #oapi::oapi::Operation::new();
        #modifiers
        if operation.operation_id.is_none() {
            operation.assign_auto_operation_id(#auto_operation_id);
        }
        if !status_codes.is_empty() {
            operation.retain_status_codes(status_codes);
        }
        // Keep manual/untyped responses valid without inferring a body shape.
        if operation.responses.is_empty() {
            operation.responses.insert("default", #oapi::oapi::Response::new("Response"));
        }
        operation
    })
}

fn handler_and_metadata(spec: EndpointImplSpec<'_>) -> DiagResult<TokenStream> {
    let EndpointImplSpec {
        salvo,
        oapi,
        attr,
        type_path,
        generics,
        hfn,
        modifiers,
        cfg,
    } = spec;
    let owner: Type = syn::parse2(type_path.clone())?;
    let suffix = type_name_suffix(&owner);
    let metadata_trait = Ident::new(
        &format!("__SalvoEndpointMetadata_{suffix}"),
        Span::mixed_site(),
    );
    let metadata_method = Ident::new(
        &format!("__salvo_endpoint_create_{suffix}"),
        Span::mixed_site(),
    );
    let allow_deprecated = attr
        .deprecated
        .unwrap_or_default()
        .then(|| quote!(#[allow(deprecated)]));
    let auto_operation_id = quote! {
        components.assign_name::<#type_path>(#oapi::oapi::naming::NameRule::Auto)
    };
    let creator_body = build_creator_body(salvo, oapi, attr, modifiers, auto_operation_id)?;
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    Ok(quote! {
        #(#cfg)*
        const _: () = {
            #allow_deprecated
            trait #metadata_trait {
                const CREATOR: #oapi::oapi::EndpointCreator;
                fn #metadata_method(components: &mut #oapi::oapi::Components) -> #oapi::oapi::Operation;
            }
            #allow_deprecated
            impl #impl_generics #metadata_trait for #type_path #where_clause {
                const CREATOR: #oapi::oapi::EndpointCreator = <Self as #metadata_trait>::#metadata_method;
                fn #metadata_method(components: &mut #oapi::oapi::Components) -> #oapi::oapi::Operation {
                    #creator_body
                }
            }
            #allow_deprecated
            #[#salvo::async_trait]
            impl #impl_generics #salvo::Handler for #type_path #where_clause {
                fn type_data(&self) -> ::std::option::Option<&(dyn ::std::any::Any + ::std::marker::Send + ::std::marker::Sync)> {
                    ::std::option::Option::Some(&<Self as #metadata_trait>::CREATOR)
                }
                #hfn
            }
        };
    })
}

pub(crate) fn generate(mut attr: EndpointAttr, input: Item) -> syn::Result<TokenStream> {
    let salvo = crate::salvo_crate();
    let oapi = crate::oapi_crate();
    let reserved = reserved_identifiers(input.to_token_stream());
    match input {
        Item::Fn(mut item_fn) => {
            let attrs = item_fn
                .attrs
                .iter()
                .filter(|attr| !attr.path().is_ident("endpoint"))
                .collect::<Vec<_>>();
            let vis = &item_fn.vis;
            let sig = &mut item_fn.sig;
            let body = &item_fn.block;
            let docs = item_fn
                .attrs
                .iter()
                .filter(|attr| attr.path().is_ident("doc"))
                .cloned()
                .collect::<Vec<_>>();

            let public_attrs = item_fn.attrs.iter().filter(|attr| {
                ["doc", "deprecated", "allow", "warn", "deny", "forbid"]
                    .iter()
                    .any(|name| attr.path().is_ident(name))
            });
            let allow_deprecated = attrs
                .iter()
                .any(|attr| attr.path().is_ident("deprecated"))
                .then(|| quote!(#[allow(deprecated)]));

            let split = split_fn_generics_for_struct(vis, sig, public_attrs);
            let sdef = split.struct_def;
            let type_path = &split.type_path;
            let (inherent_impl_generics, _, inherent_where_clause) =
                split.inherent_generics.split_for_impl();
            let inherent = quote! {
                #allow_deprecated
                impl #inherent_impl_generics #type_path #inherent_where_clause {
                    #(#attrs)*
                    #sig {
                        #body
                    }
                }
            };

            attr.doc_comments = Some(CommentAttributes::from_attributes(&docs).0);
            attr.deprecated = if attrs.iter().any(|attr| attr.path().is_ident("deprecated")) {
                Some(true)
            } else {
                None
            };

            let (hfn, modifiers) = handle_fn(&salvo, &oapi, sig, &reserved)?;
            let impl_block = handler_and_metadata(EndpointImplSpec {
                salvo: &salvo,
                oapi: &oapi,
                attr: &attr,
                type_path,
                generics: &split.handler_generics,
                hfn,
                modifiers,
                cfg: &[],
            })?;
            let implementations = binding_scope(
                sig,
                body,
                quote! {
                    #inherent
                    #impl_block
                },
            );
            Ok(quote! { #sdef #implementations })
        }
        Item::Impl(item_impl) => {
            let attrs = &item_impl.attrs;
            attr.doc_comments = Some(CommentAttributes::from_attributes(attrs).0);
            attr.deprecated = if attrs.iter().any(|attr| attr.path().is_ident("deprecated")) {
                Some(true)
            } else {
                None
            };

            let methods = item_impl
                .items
                .iter()
                .filter_map(|item| match item {
                    ImplItem::Fn(method)
                        if method.sig.ident == Ident::new("handle", Span::call_site()) =>
                    {
                        Some(method)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            if methods.is_empty() {
                return Err(syn::Error::new_spanned(
                    item_impl.impl_token,
                    "missing handle function",
                ));
            }
            let ty = &item_impl.self_ty;
            let mut hdl_generics = item_impl.generics.clone();
            if !hdl_generics.params.is_empty() {
                hdl_generics
                    .make_where_clause()
                    .predicates
                    .push(syn::parse_quote!(Self: 'static));
            }
            let type_path = quote! { #ty };
            let mut implementations = Vec::new();
            for method in methods {
                let cfg = cfg_attributes(&method.attrs)?;
                let (hfn, modifiers) = match handle_fn(&salvo, &oapi, &method.sig, &reserved) {
                    Ok(result) => result,
                    Err(error) if !cfg.is_empty() => {
                        let error = error.into_compile_error();
                        implementations.push(quote! { #(#cfg)* const _: () = { #error }; });
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                implementations.push(handler_and_metadata(EndpointImplSpec {
                    salvo: &salvo,
                    oapi: &oapi,
                    attr: &attr,
                    type_path: &type_path,
                    generics: &hdl_generics,
                    hfn,
                    modifiers,
                    cfg: &cfg,
                })?);
            }
            Ok(quote! { #item_impl #(#implementations)* })
        }
        _ => Err(syn::Error::new_spanned(
            input,
            "#[endpoint] must be added to `impl` or `fn`",
        )),
    }
}

fn handle_fn(
    salvo: &syn::Path,
    oapi: &syn::Path,
    sig: &Signature,
    reserved: &::std::collections::HashSet<String>,
) -> syn::Result<(TokenStream, Vec<TokenStream>)> {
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
    let mut modifiers = Vec::new();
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
                        Pat::Ident(ident) if ident.by_ref.is_none() && ident.subpat.is_none() => {
                            ident.ident.clone()
                        }
                        _ => fresh_binding("__macro_gen_arg", &mut reserved),
                    };
                    call_args.push(id.clone());
                    let ty = omit_type_path_lifetimes(ty);
                    extract_ts.push(quote!{
                        let #id: #ty = match <#ty as #salvo::Extractible>::extract_with_arg(#__macro_gen_req, #__macro_gen_depot, #idv).await {
                            Ok(#__macro_gen_data) => {
                                #__macro_gen_data
                            },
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
                    modifiers.push(quote! {
                         <#ty as #oapi::oapi::EndpointArgRegister>::register(components, operation, #idv);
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
    let hfn = match &sig.output {
        ReturnType::Default => {
            if sig.asyncness.is_none() {
                quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        Self::#name(#(#call_args),*)
                    }
                }
            } else {
                quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        Self::#name(#(#call_args),*).await
                    }
                }
            }
        }
        ReturnType::Type(_, ty) => {
            fn is_unit(ty: &Type) -> bool {
                match ty {
                    Type::Group(group) => is_unit(&group.elem),
                    Type::Paren(paren) => is_unit(&paren.elem),
                    Type::Tuple(tuple) => tuple.elems.is_empty(),
                    _ => false,
                }
            }
            if !is_unit(ty) {
                modifiers.push(quote! {
                    <#ty as #oapi::oapi::EndpointOutRegister>::register(components, operation);
                });
            }
            if sig.asyncness.is_none() {
                quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        #salvo::Writer::write(Self::#name(#(#call_args),*), #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
                    }
                }
            } else {
                quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        #salvo::Writer::write(Self::#name(#(#call_args),*).await, #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
                    }
                }
            }
        }
    };
    Ok((hfn, modifiers))
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use syn::{Signature, parse_str};

    use super::{handle_fn, type_name_suffix};

    #[test]
    fn test_handle_fn() {
        let salvo: syn::Path = syn::parse_quote!(salvo);
        let oapi: syn::Path = syn::parse_quote!(salvo_oapi);
        let sig: Signature = parse_str("fn hello(name: String)").unwrap();
        let (hfn, modifiers) = handle_fn(&salvo, &oapi, &sig, &Default::default()).unwrap();
        let expected_hfn = quote! {
            async fn handle(&self, __macro_gen_req: &mut salvo::Request, __macro_gen_depot: &mut salvo::Depot, __macro_gen_res: &mut salvo::Response, __macro_gen_ctrl: &mut salvo::FlowCtrl) {
                let name: String = match <String as salvo::Extractible>::extract_with_arg(__macro_gen_req, __macro_gen_depot, "name").await {
                    Ok(__macro_gen_data) => {
                        __macro_gen_data
                    },
                    Err(__macro_gen_err) => {
                        salvo::Writer::write(__macro_gen_err, __macro_gen_req, __macro_gen_depot, __macro_gen_res).await;
                        // If status code is not set or is not error, set it to 400.
                        let __macro_gen_status_code = __macro_gen_res.status_code.unwrap_or_default();
                        if !__macro_gen_status_code.is_client_error() && !__macro_gen_status_code.is_server_error() {
                            __macro_gen_res.status_code(salvo::http::StatusCode::BAD_REQUEST);
                        }
                        return;
                    }
                };
                Self::hello(name)
            }
        };
        assert_eq!(hfn.to_string(), expected_hfn.to_string());
        assert_eq!(modifiers.len(), 1);
        let expected_modifier = quote! {
            <String as salvo_oapi::oapi::EndpointArgRegister>::register(components, operation, "name");
        };
        assert_eq!(modifiers[0].to_string(), expected_modifier.to_string());
    }

    #[test]
    fn type_name_suffix_sanitizes_qualified_and_generic_types() {
        // Each of these used to panic `Ident::new`; now they yield valid idents.
        for src in ["Foo", "path::to::Foo", "Foo<T>", "Foo<'a, T>"] {
            let ty: syn::Type = parse_str(src).unwrap();
            let id = type_name_suffix(&ty).to_string();
            assert!(!id.is_empty());
            assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
            assert!(!id.starts_with(|c: char| c.is_ascii_digit()));
        }
        // Every byte is encoded, including plain identifiers and underscores.
        assert_eq!(
            type_name_suffix(&parse_str("Foo").unwrap()).to_string(),
            "type_466f6f"
        );
        for (left, right) in [("用户", "订单"), ("nested::Owner", "nested____Owner")] {
            assert_ne!(
                type_name_suffix(&parse_str(left).unwrap()),
                type_name_suffix(&parse_str(right).unwrap())
            );
        }
    }

    #[test]
    fn endpoint_on_impl_accepts_qualified_and_generic_self_types() {
        let attr: super::EndpointAttr = syn::parse2(quote! {}).unwrap();
        let item: syn::Item = parse_str("impl a::b::Foo { fn handle(&self) {} }").unwrap();
        let text = super::generate(attr, item)
            .expect("qualified self type should not panic")
            .to_string();
        assert!(text.contains("assign_name :: < a :: b :: Foo >"));
        let suffix = type_name_suffix(&parse_str("a::b::Foo").unwrap());
        assert!(text.contains(&format!("__SalvoEndpointMetadata_{suffix}")));

        let attr: super::EndpointAttr = syn::parse2(quote! {}).unwrap();
        let generic_impl: syn::Item =
            parse_str("impl<T: Send + Sync + 'static> Foo<T> { fn handle(&self) {} }").unwrap();
        let generic_text = super::generate(attr, generic_impl)
            .expect("generic impl should be accepted")
            .to_string();
        assert!(generic_text.contains("assign_name :: < Foo < T > >"));
        assert!(generic_text.contains("type_data"));
    }

    #[test]
    fn endpoint_on_generic_fn_generates_zst_constructor_and_type_data() {
        let attr: super::EndpointAttr = syn::parse2(quote! {}).unwrap();
        let item: syn::Item =
            parse_str("pub async fn echo<T: Send + Sync + 'static>() -> &'static str { \"ok\" }")
                .unwrap();
        let text = super::generate(attr, item)
            .expect("generic fn should be accepted")
            .to_string();
        assert!(text.contains("pub const fn new"));
        assert!(text.contains("assign_name :: < echo < T > >"));
        assert!(text.contains("type_data"));
    }

    #[test]
    fn endpoint_on_concrete_generic_impl_is_accepted() {
        let attr: super::EndpointAttr = syn::parse2(quote! {}).unwrap();
        let item: syn::Item = parse_str("impl Foo<String> { fn handle(&self) {} }").unwrap();
        let text = super::generate(attr, item)
            .expect("concrete instantiation should be accepted")
            .to_string();
        assert!(text.contains("assign_name :: < Foo < String > >"));
    }
}

#[cfg(test)]
mod conditional_diagnostic_tests {
    #[test]
    fn invalid_conditional_endpoint_emits_a_conditional_diagnostic() {
        let input = syn::parse_quote! {
            impl Service {
                #[cfg(all())]
                fn handle(&self, _invalid: &[u32]) {}
            }
        };
        let generated = super::generate(Default::default(), input)
            .unwrap()
            .to_string();
        assert!(generated.contains("compile_error"));
        assert!(generated.contains("the inputs parameters must be Request"));
        assert!(generated.contains("cfg (all ())"));
    }
}

pub(crate) struct CraftArgs<'a> {
    dispatch: Ident,
    creator: Ident,
    request_lifetime: syn::Lifetime,
    method: Ident,
    reserved: TokenStream,
    attr: EndpointAttr<'a>,
}

impl syn::parse::Parse for CraftArgs<'_> {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let dispatch = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let creator = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let request_lifetime = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let method = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let reserved;
        syn::parenthesized!(reserved in input);
        let reserved = reserved.parse()?;
        input.parse::<syn::Token![;]>()?;
        Ok(Self {
            dispatch,
            creator,
            request_lifetime,
            method,
            reserved,
            attr: input.parse()?,
        })
    }
}

pub(crate) fn craft_helper(
    mut args: CraftArgs,
    mut helper: syn::ItemFn,
) -> syn::Result<TokenStream> {
    let salvo = crate::salvo_crate();
    let oapi = crate::oapi_crate();
    let reserved_tokens = &args.reserved;
    let mut reserved = reserved_identifiers(quote!(#helper #reserved_tokens));
    let endpoint_type_id = fresh_binding("__salvo_endpoint_type_id", &mut reserved);
    let (hfn, modifiers) = handle_fn(&salvo, &oapi, &helper.sig, &reserved)?;
    args.attr.doc_comments = Some(CommentAttributes::from_attributes(&helper.attrs).0);
    args.attr.deprecated = args.attr.deprecated.or_else(|| {
        helper
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("deprecated"))
            .then_some(true)
    });
    let allow_deprecated = args
        .attr
        .deprecated
        .unwrap_or_default()
        .then(|| quote!(#[allow(deprecated)]));
    let method = &args.method;
    let creator_ident = &args.creator;
    let auto_operation_id = quote! {
        components.assign_name_for_type_id(
            #endpoint_type_id,
            ::std::any::type_name_of_val(&Self::#method),
            #oapi::oapi::naming::NameRule::Auto,
        )
    };
    let creator_body = build_creator_body(&salvo, &oapi, &args.attr, modifiers, auto_operation_id)?;
    let creator = quote! {
        #allow_deprecated
        fn #creator_ident(
            #endpoint_type_id: ::std::any::TypeId,
            components: &mut #oapi::oapi::Components,
        ) -> #oapi::oapi::Operation {
            #creator_body
        }
    };
    let mut creator: syn::ImplItemFn = syn::parse2(creator)?;
    creator.sig.generics.where_clause = helper.sig.generics.where_clause.clone();
    creator
        .attrs
        .push(syn::parse_quote!(#[allow(non_snake_case)]));
    let mut dispatch: syn::ImplItemFn = syn::parse2(hfn)?;
    let lifetime = &args.request_lifetime;
    dispatch.sig.ident = args.dispatch;
    dispatch
        .attrs
        .push(syn::parse_quote!(#[allow(non_snake_case)]));
    dispatch.sig.asyncness = None;
    dispatch.sig.inputs = dispatch.sig.inputs.into_iter().skip(1).collect();
    for input in &mut dispatch.sig.inputs {
        if let syn::FnArg::Typed(input) = input
            && let Type::Reference(reference) = input.ty.as_mut()
        {
            reference.lifetime = Some(lifetime.clone());
        }
    }
    dispatch.sig.generics = syn::parse_quote!(<#lifetime>);
    dispatch.sig.generics.where_clause = helper.sig.generics.where_clause.clone();
    dispatch.sig.output = syn::parse_quote!(-> ::std::pin::Pin<::std::boxed::Box<
        dyn ::std::future::Future<Output = ()> + ::std::marker::Send + #lifetime
    >>);
    let body = dispatch.block;
    dispatch.block = syn::parse_quote!({ ::std::boxed::Box::pin(async move #body) });
    helper
        .attrs
        .retain(|attr| !attr.path().is_ident("deprecated"));
    Ok(quote! { #helper #dispatch #creator })
}
