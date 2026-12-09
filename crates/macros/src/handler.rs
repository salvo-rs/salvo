use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::{Ident, ImplItem, Item, Pat, ReturnType, Signature, Type};

use crate::shared::*;

pub(crate) fn generate(input: Item) -> syn::Result<TokenStream> {
    let salvo = salvo_crate();
    let reserved = reserved_identifiers(input.to_token_stream());
    match input {
        Item::Fn(mut item_fn) => {
            let attrs = item_fn
                .attrs
                .iter()
                .filter(|attr| !attr.path().is_ident("handler"))
                .collect::<Vec<_>>();
            let vis = &item_fn.vis;
            let sig = &mut item_fn.sig;
            let body = &item_fn.block;
            // Only attributes applicable to the generated public type belong
            // here; function-only attributes stay on the associated method.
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
            let (hdl_impl_generics, _, hdl_where_clause) = split.handler_generics.split_for_impl();
            let inherent = quote! {
                #allow_deprecated
                impl #inherent_impl_generics #type_path #inherent_where_clause {
                    #(#attrs)*
                    #sig {
                        #body
                    }
                }
            };

            let hfn = handle_fn(&salvo, sig, &reserved)?;
            let implementations = binding_scope(
                sig,
                body,
                quote! {
                    #inherent
                    #allow_deprecated
                    #[#salvo::async_trait]
                    impl #hdl_impl_generics #salvo::Handler for #type_path #hdl_where_clause { #hfn }
                },
            );
            Ok(quote! { #sdef #implementations })
        }
        Item::Impl(item_impl) => {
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
            let (impl_generics, _, where_clause) = item_impl.generics.split_for_impl();
            let mut implementations = Vec::new();
            for method in methods {
                let cfg = cfg_attributes(&method.attrs)?;
                match handle_fn(&salvo, &method.sig, &reserved) {
                    Ok(hfn) => implementations.push(quote! {
                        #(#cfg)*
                        #[#salvo::async_trait]
                        impl #impl_generics #salvo::Handler for #ty #where_clause { #hfn }
                    }),
                    Err(error) if !cfg.is_empty() => {
                        let error = error.into_compile_error();
                        implementations.push(quote! { #(#cfg)* const _: () = { #error }; });
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(quote! { #item_impl #(#implementations)* })
        }
        _ => Err(syn::Error::new_spanned(
            input,
            "#[handler] must be applied to an `impl` block or `fn`",
        )),
    }
}

fn handle_fn(
    salvo: &syn::Path,
    sig: &Signature,
    reserved: &::std::collections::HashSet<String>,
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

    match sig.output {
        ReturnType::Default => {
            if sig.asyncness.is_none() {
                Ok(quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        Self::#name(#(#call_args),*)
                    }
                })
            } else {
                Ok(quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        Self::#name(#(#call_args),*).await
                    }
                })
            }
        }
        ReturnType::Type(..) => {
            if sig.asyncness.is_none() {
                Ok(quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        #salvo::Writer::write(Self::#name(#(#call_args),*), #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
                    }
                })
            } else {
                Ok(quote! {
                    async fn handle(&self, #__macro_gen_req: &mut #salvo::Request, #__macro_gen_depot: &mut #salvo::Depot, #__macro_gen_res: &mut #salvo::Response, #__macro_gen_ctrl: &mut #salvo::FlowCtrl) {
                        #conn_init
                        #(#extract_ts)*
                        #salvo::Writer::write(Self::#name(#(#call_args),*).await, #__macro_gen_req, #__macro_gen_depot, #__macro_gen_res).await;
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod conditional_diagnostic_tests {
    #[test]
    fn invalid_conditional_handle_emits_a_conditional_diagnostic() {
        let input = syn::parse_quote! {
            impl Service {
                #[cfg(all())]
                fn handle(&self, _invalid: &[u32]) {}
            }
        };
        let generated = super::generate(input).unwrap().to_string();
        assert!(generated.contains("compile_error"));
        assert!(generated.contains("the inputs parameters must be Request"));
        assert!(generated.contains("cfg (all ())"));
    }
}

pub(crate) struct CraftArgs {
    pub(crate) dispatch: Ident,
    pub(crate) request_lifetime: syn::Lifetime,
    reserved: TokenStream,
}

impl syn::parse::Parse for CraftArgs {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let dispatch = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let request_lifetime = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let reserved;
        syn::parenthesized!(reserved in input);
        Ok(Self {
            dispatch,
            request_lifetime,
            reserved: reserved.parse()?,
        })
    }
}

pub(crate) fn craft_helper(args: CraftArgs, mut helper: syn::ItemFn) -> syn::Result<TokenStream> {
    let salvo = salvo_crate();
    let reserved_tokens = &args.reserved;
    let reserved = reserved_identifiers(quote!(#helper #reserved_tokens));
    let hfn = handle_fn(&salvo, &helper.sig, &reserved)?;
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
    Ok(quote! { #helper #dispatch })
}
