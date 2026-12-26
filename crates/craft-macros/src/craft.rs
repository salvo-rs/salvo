use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use salvo_serde_util::proc_macro_util::{cfg_attributes, oapi_crate, salvo_crate};
use syn::{
    Attribute, FnArg, Generics, Ident, ImplItem, ImplItemFn, Item, Token, Type, parse_quote,
    parse_quote_spanned,
};

pub(crate) fn generate(input: Item) -> syn::Result<TokenStream> {
    match input {
        Item::Impl(mut item_impl) => {
            let mut helpers = Vec::new();
            for (index, item) in item_impl.items.iter_mut().enumerate() {
                if let ImplItem::Fn(method) = item {
                    let cfg = cfg_attributes(&method.attrs)?;
                    match rewrite_method(
                        item_impl.generics.clone(),
                        item_impl.self_ty.as_ref(),
                        method,
                    ) {
                        Ok(Some(helper)) => helpers.push(ImplItem::Fn(helper)),
                        Ok(None) => {}
                        Err(error) if !cfg.is_empty() => {
                            let name = Ident::new(
                                &format!("__SALVO_CRAFT_ERROR_{index}"),
                                Span::call_site(),
                            );
                            let error = error.into_compile_error();
                            *item = ImplItem::Verbatim(
                                quote! { #(#cfg)* const #name: () = { #error }; },
                            );
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            item_impl.items.extend(helpers);
            Ok(item_impl.into_token_stream())
        }
        _ => Err(syn::Error::new_spanned(
            input,
            "#[craft] must be applied to an `impl` block",
        )),
    }
}

struct CraftMethodAttr {
    is_endpoint: bool,
    sub_span: Span,
    attr: Attribute,
    args: Option<TokenStream>,
}

fn parse_craft_attr(attr: &Attribute) -> syn::Result<CraftMethodAttr> {
    let invalid = || {
        syn::Error::new_spanned(
            attr,
            format!(
                "The attribute macro `{}` on a method must be filled with sub-attributes, such as '#[craft(handler)]', '#[craft(endpoint)]', or '#[craft(endpoint(...))]'.",
                attr.to_token_stream()
            ),
        )
    };
    let syn::Meta::List(list) = &attr.meta else {
        return Err(invalid());
    };
    let (sub_ident, args) = list
        .parse_args_with(|input: syn::parse::ParseStream| {
            let sub_ident: Ident = input.parse()?;
            let args = if input.is_empty() {
                None
            } else if input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in input);
                if !input.is_empty() {
                    return Err(input.error("unexpected tokens after sub-attribute arguments"));
                }
                Some(content.parse::<TokenStream>()?)
            } else {
                return Err(input.error("expected `(` or end of `#[craft(...)]` attribute"));
            };
            Ok((sub_ident, args))
        })
        .map_err(|_| invalid())?;

    let sub_span = sub_ident.span();
    let is_endpoint = if sub_ident == "handler" {
        if let Some(tokens) = &args
            && !tokens.is_empty()
        {
            return Err(syn::Error::new_spanned(
                tokens,
                "`#[craft(handler)]` does not accept arguments",
            ));
        }
        false
    } else if sub_ident == "endpoint" {
        true
    } else {
        return Err(invalid());
    };

    let target_ident = Ident::new(if is_endpoint { "endpoint" } else { "handler" }, sub_span);
    let expanded_attr: Attribute = if is_endpoint {
        let oapi = oapi_crate();
        match &args {
            Some(tokens) => parse_quote_spanned!(sub_span=> #[#oapi::oapi::#target_ident(#tokens)]),
            None => parse_quote_spanned!(sub_span=> #[#oapi::oapi::#target_ident]),
        }
    } else {
        let salvo = salvo_crate();
        match &args {
            Some(tokens) => parse_quote_spanned!(sub_span=> #[#salvo::#target_ident(#tokens)]),
            None => parse_quote_spanned!(sub_span=> #[#salvo::#target_ident]),
        }
    };

    Ok(CraftMethodAttr {
        is_endpoint,
        sub_span,
        attr: expanded_attr,
        args,
    })
}

fn take_method_macro(item_fn: &mut ImplItemFn) -> syn::Result<Option<CraftMethodAttr>> {
    let mut index: Option<usize> = None;
    let mut parsed: Option<CraftMethodAttr> = None;
    for (idx, attr) in item_fn.attrs.iter().enumerate() {
        if attr
            .path()
            .segments
            .last()
            .is_none_or(|segment| segment.ident != "craft")
        {
            continue;
        }
        if index.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "duplicate `#[craft(...)]` attribute on method",
            ));
        }
        parsed = Some(parse_craft_attr(attr)?);
        index = Some(idx);
    }
    if let Some(index) = index {
        item_fn.attrs.remove(index);
        return Ok(parsed);
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
enum FnReceiver {
    None,
    Ref,
    Arc,
}

impl FnReceiver {
    fn from_method(method: &ImplItemFn) -> syn::Result<Self> {
        let Some(recv) = method.sig.receiver() else {
            return Ok(Self::None);
        };
        match &recv.kind {
            syn::ReceiverKind::Reference(_, _, None) if recv.mutability.is_none() => Ok(Self::Ref),
            syn::ReceiverKind::Typed(_, ty) => {
                let is_self = |ty: &Type| matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"));
                let is_arc = |ty: &Type| {
                    matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.segments.last().is_some_and(|segment| {
                        segment.ident == "Arc"
                            && matches!(&segment.arguments, syn::PathArguments::AngleBracketed(args)
                                if args.args.len() == 1 && matches!(args.args.first(), Some(syn::GenericArgument::Type(ty)) if is_self(ty)))
                    }))
                };
                if matches!(ty.as_ref(), Type::Reference(reference) if reference.mutability.is_none() && is_self(&reference.elem))
                {
                    Ok(Self::Ref)
                } else if is_arc(ty)
                    || matches!(ty.as_ref(), Type::Reference(reference) if reference.mutability.is_none() && is_arc(&reference.elem))
                {
                    Ok(Self::Arc)
                } else {
                    Err(syn::Error::new_spanned(
                        method,
                        "#[craft] method receiver must be '&self', 'Arc<Self>' or '&Arc<Self>'",
                    ))
                }
            }
            _ => Err(syn::Error::new_spanned(
                method,
                "#[craft] method receiver must be '&self', 'Arc<Self>' or '&Arc<Self>'",
            )),
        }
    }
}

fn rewrite_method(
    impl_generics: Generics,
    self_ty: &Type,
    method: &mut ImplItemFn,
) -> syn::Result<Option<ImplItemFn>> {
    let Some(craft_attr) = take_method_macro(method)? else {
        return Ok(None);
    };
    method.sig.asyncness = Some(Token![async](Span::call_site()));
    let salvo = salvo_crate();
    let handler = quote!(#salvo::Handler);
    let method_name = method.sig.ident.clone();
    let vis = method.vis.clone();
    let factory_where = method.sig.generics.where_clause.clone();
    let mut attrs = method.attrs.clone();
    let style = FnReceiver::from_method(method)?;
    let stateless_generic = style == FnReceiver::None && !impl_generics.params.is_empty();
    let borrowed_arc = method.sig.receiver().is_some_and(|recv| {
        matches!(&recv.kind, syn::ReceiverKind::Typed(_, ty) if matches!(ty.as_ref(), Type::Reference(_)))
    });
    let helper_name = Ident::new(
        &format!(
            "__salvo_craft_{}",
            method_name.to_string().trim_start_matches("r#")
        ),
        method_name.span(),
    );
    let mut helper = method.clone();
    helper.sig.ident = helper_name.clone();
    helper.vis = syn::Visibility::Inherited;
    helper
        .attrs
        .retain(|attr| !attr.path().is_ident("deprecated"));
    if stateless_generic {
        let dispatch = Ident::new(
            &format!(
                "__salvo_dispatch_{}",
                helper_name.to_string().trim_start_matches('_')
            ),
            method_name.span(),
        );
        let creator = Ident::new(
            &format!(
                "__salvo_metadata_{}",
                helper_name.to_string().trim_start_matches('_')
            ),
            method_name.span(),
        );
        let mut lifetime_name = "__salvo_craft_request".to_owned();
        while impl_generics
            .lifetimes()
            .chain(method.sig.generics.lifetimes())
            .any(|parameter| parameter.lifetime.ident == lifetime_name)
        {
            lifetime_name.push('_');
        }
        let lifetime = syn::Lifetime::new(&format!("'{lifetime_name}"), Span::mixed_site());
        let is_endpoint = craft_attr.is_endpoint;
        let sub_span = craft_attr.sub_span;
        let oapi = oapi_crate();
        let endpoint_args = craft_attr.args.unwrap_or_default();
        // Expand extraction and metadata helpers as associated functions, where
        // the original service's type, const and lifetime parameters remain in scope.
        helper.attrs = attrs.clone();
        helper.attrs.push(if is_endpoint {
            parse_quote_spanned!(sub_span=> #[#oapi::oapi::__private::__craft_endpoint(#dispatch, #creator, #lifetime, #method_name, (#impl_generics); #endpoint_args)])
        } else {
            parse_quote_spanned!(sub_span=> #[#salvo::macros::__craft_handler(#dispatch, #lifetime, (#impl_generics))])
        });
        let metadata_field = is_endpoint.then(|| quote!(creator: #oapi::oapi::EndpointCreator,));
        let metadata_init = is_endpoint.then(|| {
            quote! {
                creator: |components| Self::#creator(::std::any::TypeId::of::<handle>(), components),
            }
        });
        let metadata_hook = is_endpoint.then(|| {
            quote! {
                fn type_data(&self) -> Option<&(dyn ::std::any::Any + Send + Sync)> {
                    Some(&self.creator)
                }
            }
        });
        let mut factory: ImplItemFn = parse_quote! {
            #vis fn #method_name() -> impl #handler #factory_where {
                // Function pointers erase the service parameters: even borrowed
                // or non-Send service types can produce an independent handler.
                type Dispatch = for<#lifetime> fn(
                    &#lifetime mut #salvo::Request,
                    &#lifetime mut #salvo::Depot,
                    &#lifetime mut #salvo::Response,
                    &#lifetime mut #salvo::FlowCtrl,
                ) -> ::std::pin::Pin<::std::boxed::Box<
                    dyn ::std::future::Future<Output = ()> + ::std::marker::Send + #lifetime
                >>;
                #[allow(non_camel_case_types)]
                #[derive(Debug)]
                struct handle { dispatch: Dispatch, #metadata_field }
                #[#salvo::async_trait]
                impl #handler for handle {
                    #metadata_hook
                    async fn handle(&self, req: &mut #salvo::Request, depot: &mut #salvo::Depot,
                        res: &mut #salvo::Response, ctrl: &mut #salvo::FlowCtrl) {
                        (self.dispatch)(req, depot, res, ctrl).await;
                    }
                }
                handle { dispatch: Self::#dispatch, #metadata_init }
            }
        };
        factory.attrs.append(&mut attrs);
        *method = factory;
        return Ok(Some(helper));
    }
    let mut arguments = Vec::new();
    for (index, input) in method.sig.inputs.iter_mut().enumerate() {
        if let FnArg::Typed(input) = input {
            let ident = match input.pat.as_ref() {
                syn::Pat::Ident(pat) if pat.subpat.is_none() => pat.ident.clone(),
                _ => Ident::new(&format!("__salvo_craft_arg_{index}"), Span::call_site()),
            };
            *input.pat = parse_quote!(#ident);
            arguments.push(ident);
        }
    }
    // The body stays in the service impl. Only the forwarding signature belongs to
    // the generated handler, where `Self` must still denote the service type.
    struct ServiceSelf<'a>(&'a Type);
    impl syn::visit_mut::VisitMut for ServiceSelf<'_> {
        // Nested items introduce their own scope and cannot capture the service's
        // Self or impl parameters. Keep their types and expressions untouched.
        fn visit_item_mut(&mut self, _item: &mut syn::Item) {}

        fn visit_type_mut(&mut self, ty: &mut Type) {
            syn::visit_mut::visit_type_mut(self, ty);
            if let Type::Path(path) = ty
                && path.qself.is_none()
                && path
                    .path
                    .segments
                    .first()
                    .is_some_and(|segment| segment.ident == "Self")
            {
                let service = self.0;
                let rest: syn::punctuated::Punctuated<syn::PathSegment, Token![::]> =
                    path.path.segments.iter().skip(1).cloned().collect();
                *ty = if rest.is_empty() {
                    parse_quote!(#service)
                } else {
                    parse_quote!(<#service>::#rest)
                };
            }
        }

        fn visit_expr_path_mut(&mut self, expression: &mut syn::ExprPath) {
            syn::visit_mut::visit_expr_path_mut(self, expression);
            if expression.qself.is_none()
                && expression.path.segments.len() > 1
                && expression
                    .path
                    .segments
                    .first()
                    .is_some_and(|segment| segment.ident == "Self")
            {
                let service = self.0;
                let suffix: syn::punctuated::Punctuated<syn::PathSegment, Token![::]> =
                    expression.path.segments.iter().skip(1).cloned().collect();
                let mut replacement: syn::ExprPath = parse_quote!(<#service>::#suffix);
                replacement.attrs = ::std::mem::take(&mut expression.attrs);
                *expression = replacement;
            }
        }
    }
    use syn::visit_mut::VisitMut;
    ServiceSelf(self_ty).visit_signature_mut(&mut method.sig);
    let call = match style {
        FnReceiver::None => quote!(<#self_ty>::#helper_name(#(#arguments),*).await),
        FnReceiver::Ref => {
            quote!(self.__salvo_service.as_ref().#helper_name(#(#arguments),*).await)
        }
        FnReceiver::Arc if borrowed_arc => {
            quote!(self.__salvo_service.#helper_name(#(#arguments),*).await)
        }
        FnReceiver::Arc => quote!(self.__salvo_service.clone().#helper_name(#(#arguments),*).await),
    };
    method.block = parse_quote!({ #call });
    let macro_attr = craft_attr.attr;
    let mut new_method: ImplItemFn = match style {
        FnReceiver::None => {
            method.attrs.push(macro_attr);
            parse_quote! {
                #vis fn #method_name() -> impl #handler #factory_where {

                    #method

                    #method_name
                }
            }
        }
        style => {
            let (receiver, output) = match style {
                FnReceiver::Ref => (quote!(&self), quote!(::std::sync::Arc::new(self.clone()))),
                FnReceiver::Arc => (quote!(self: &::std::sync::Arc<Self>), quote!(self.clone())),
                _ => unreachable!(),
            };
            // `#[endpoint]` on an `impl` block reads doc/deprecated attributes from the
            // impl block itself (see oapi-macros `endpoint.rs`). Forward those attributes
            // from the original method onto the generated impl block so the OpenAPI
            // description and `deprecated` flag are picked up. Restrict to the
            // `#[doc = "..."]` NameValue form so list-form attributes like
            // `#[doc(alias = "...")]`, which are valid on methods but not on impl
            // blocks, do not break compilation.
            let forwarded_attrs: Vec<Attribute> = method
                .attrs
                .iter()
                .filter(|a| {
                    if a.path().is_ident("doc") {
                        matches!(a.meta, syn::Meta::NameValue(_))
                    } else {
                        a.path().is_ident("deprecated")
                    }
                })
                .cloned()
                .collect();
            method.sig.inputs[0] = FnArg::Receiver(parse_quote!(&self));
            method.sig.ident = Ident::new("handle", Span::call_site());
            // Use `split_for_impl` so the generated `handle` struct is referred to
            // with its *type* generics (`handle<T>`) in impl headers, while the
            // `impl` keeps the bounded `impl<T: Bound>` form and the where-clause.
            // The previous code derived the type arguments from `self_ty`, which is
            // wrong whenever they differ from the impl's parameters (e.g.
            // `impl<T> Foo<Wrapper<T>>` would emit `handle<Wrapper<T>>`).
            // In the local wrapper, `Self` names the wrapper rather than the service.
            // Keep predicates from the service impl attached to the service type.
            let mut handler_generics = impl_generics;
            if let Some(predicates) = &method.sig.generics.where_clause {
                handler_generics
                    .make_where_clause()
                    .predicates
                    .extend(predicates.predicates.clone());
            }
            ServiceSelf(self_ty).visit_generics_mut(&mut handler_generics);
            let (impl_g, ty_g, where_c) = handler_generics.split_for_impl();
            parse_quote! {
                #vis fn #method_name(#receiver) -> impl #handler #factory_where {
                    #[allow(non_camel_case_types)]
                    // Named fields avoid introducing a tuple constructor into
                    // the value namespace of the user's parameter bindings.
                    struct handle #impl_g #where_c {
                        __salvo_service: ::std::sync::Arc<#self_ty>,
                    }
                    #(#forwarded_attrs)*
                    #macro_attr
                    impl #impl_g handle #ty_g #where_c {
                        #method
                    }
                    handle { __salvo_service: #output }
                }
            }
        }
    };
    new_method.attrs.append(&mut attrs);
    *method = new_method;
    // println!("{}", method.to_token_stream());
    Ok(Some(helper))
}

#[cfg(test)]
mod tests {
    use syn::parse::Parser;
    use syn::parse_quote;

    use super::{FnReceiver, parse_craft_attr, take_method_macro};

    #[test]
    fn extract_attribute() {
        let valid_cases = [
            (
                r###"#[:: craft(endpoint(responses((status_code = 400, description = "[(Wrong)] request parameters."))))]"###,
                true,
                true,
            ),
            (r###"#[ xx ::craft(handler())]"###, false, true),
            (r###"#[::xx::craft(endpoint(simple_text))]"###, true, true),
            (r###"#[craft(handler)]"###, false, false),
            (r###"#[craft(endpoint)]"###, true, false),
        ];
        for (text, expected_endpoint, expected_has_args) in valid_cases {
            let attr = syn::Attribute::parse_outer
                .parse_str(text)
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            let parsed = parse_craft_attr(&attr).unwrap();
            assert_eq!(parsed.is_endpoint, expected_endpoint, "case: {text}");
            assert_eq!(parsed.args.is_some(), expected_has_args, "case: {text}");
        }

        for invalid in [
            "#[craft]",
            "#[craft = \"handler\"]",
            "#[craft(unknown)]",
            "#[craft(handler(unexpected))]",
            "#[craft(endpoint(a) trailing)]",
        ] {
            let attr = syn::Attribute::parse_outer
                .parse_str(invalid)
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            assert!(
                parse_craft_attr(&attr).is_err(),
                "must reject invalid attribute: {invalid}"
            );
        }

        let mut duplicate: syn::ImplItemFn = parse_quote! {
            #[craft(handler)]
            #[craft(endpoint)]
            fn both(&self) {}
        };
        let Err(err) = take_method_macro(&mut duplicate) else {
            panic!("expected duplicate craft attribute error");
        };
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn rejects_free_functions() {
        let error = super::generate(syn::parse_quote!(
            fn outside() {}
        ))
        .unwrap_err();
        assert!(error.to_string().contains("impl"));
    }

    #[test]
    fn test_fn_receiver() {
        let method: syn::ImplItemFn = parse_quote! {
            fn my_method(&self) {}
        };
        assert_eq!(FnReceiver::from_method(&method).unwrap(), FnReceiver::Ref);

        let method: syn::ImplItemFn = parse_quote! {
            fn my_method(self: &Self) {}
        };
        assert_eq!(FnReceiver::from_method(&method).unwrap(), FnReceiver::Ref);

        let method: syn::ImplItemFn = parse_quote! {
            fn my_method(self: ::std::sync::Arc<Self>) {}
        };
        assert_eq!(FnReceiver::from_method(&method).unwrap(), FnReceiver::Arc);

        let method: syn::ImplItemFn = parse_quote! {
            fn my_method(self: &::std::sync::Arc<Self>) {}
        };
        assert_eq!(FnReceiver::from_method(&method).unwrap(), FnReceiver::Arc);

        let method: syn::ImplItemFn = parse_quote! {
            fn my_method() {}
        };
        assert_eq!(FnReceiver::from_method(&method).unwrap(), FnReceiver::None);

        let method: syn::ImplItemFn = parse_quote! {
            fn my_method(self: Box<Self>) {}
        };
        assert!(FnReceiver::from_method(&method).is_err());
    }
}

#[cfg(test)]
mod conditional_diagnostic_tests {
    #[test]
    fn enabled_conditional_receiver_errors_keep_the_original_message() {
        let input = syn::parse_quote! {
            impl Service {
                #[cfg(all())]
                #[craft(handler)]
                fn invalid(&mut self) {}
            }
        };
        let generated = super::generate(input).unwrap().to_string();
        assert!(generated.contains("compile_error"));
        assert!(generated.contains("method receiver must be"));
        assert!(generated.contains("cfg (all ())"));
    }
}
