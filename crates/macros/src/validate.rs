use proc_macro2::TokenStream;
use quote::quote;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::token::Comma;
use syn::{Data, DeriveInput, Error, Expr, Fields, GenericArgument, Meta, PathArguments, Type};

use crate::{attribute, salvo_crate};

#[derive(Default)]
struct FieldConstraints {
    min_length: Option<Expr>,
    max_length: Option<Expr>,
    minimum: Option<Expr>,
    maximum: Option<Expr>,
    exclusive_minimum: Option<Expr>,
    exclusive_maximum: Option<Expr>,
    multiple_of: Option<Expr>,
    min_items: Option<Expr>,
    max_items: Option<Expr>,
    min_properties: Option<Expr>,
    max_properties: Option<Expr>,
    pattern: Option<Expr>,
    nested: bool,
    custom: Vec<syn::Path>,
    message: Option<syn::LitStr>,
}

impl FieldConstraints {
    fn apply_meta(&mut self, meta: Meta, strict: bool) -> syn::Result<()> {
        match meta {
            Meta::Path(path) if path.is_ident("nested") => {
                self.nested = true;
                Ok(())
            }
            Meta::NameValue(nv) => {
                let Some(ident) = nv.path.get_ident() else {
                    return if strict {
                        Err(Error::new_spanned(
                            nv.path,
                            "unsupported `#[salvo(validate(...))]` key",
                        ))
                    } else {
                        Ok(())
                    };
                };
                match ident.to_string().as_str() {
                    "min_length" => self.min_length = Some(nv.value),
                    "max_length" => self.max_length = Some(nv.value),
                    "minimum" => self.minimum = Some(nv.value),
                    "maximum" => self.maximum = Some(nv.value),
                    "exclusive_minimum" => self.exclusive_minimum = Some(nv.value),
                    "exclusive_maximum" => self.exclusive_maximum = Some(nv.value),
                    "multiple_of" => self.multiple_of = Some(nv.value),
                    "min_items" => self.min_items = Some(nv.value),
                    "max_items" => self.max_items = Some(nv.value),
                    "min_properties" => self.min_properties = Some(nv.value),
                    "max_properties" => self.max_properties = Some(nv.value),
                    "pattern" => self.pattern = Some(nv.value),
                    "custom" => {
                        let path = match nv.value {
                            Expr::Path(ep) => ep.path,
                            Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Str(s),
                                ..
                            }) => s.parse::<syn::Path>()?,
                            other => {
                                return Err(Error::new_spanned(
                                    other,
                                    "`custom` validator must be a function path",
                                ));
                            }
                        };
                        self.custom.push(path);
                    }
                    "message" if strict => {
                        let Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(s),
                            ..
                        }) = nv.value
                        else {
                            return Err(Error::new_spanned(
                                nv.value,
                                "`message` must be a string literal",
                            ));
                        };
                        self.message = Some(s);
                    }
                    _ if strict => {
                        return Err(Error::new_spanned(
                            ident,
                            format!("unknown `#[salvo(validate(...))]` attribute `{ident}`"),
                        ));
                    }
                    _ => {}
                }
                Ok(())
            }
            other if strict => Err(Error::new_spanned(
                other,
                "unsupported `#[salvo(validate(...))]` syntax",
            )),
            _ => Ok(()),
        }
    }
}

enum NestedShape {
    Direct,
    Option,
    Vec,
}

fn detect_nested_shape(ty: &Type) -> NestedShape {
    let Type::Path(type_path) = ty else {
        return NestedShape::Direct;
    };
    let Some(last) = type_path.path.segments.last() else {
        return NestedShape::Direct;
    };
    if matches!(last.arguments, PathArguments::AngleBracketed(ref ab) if ab.args.iter().any(|a| matches!(a, GenericArgument::Type(_))))
    {
        match last.ident.to_string().as_str() {
            "Option" => return NestedShape::Option,
            "Vec" => return NestedShape::Vec,
            _ => {}
        }
    }
    NestedShape::Direct
}

pub(crate) fn generate(input: DeriveInput) -> syn::Result<TokenStream> {
    let salvo = salvo_crate();
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let Data::Struct(data_struct) = &input.data else {
        return Err(Error::new(
            input.span(),
            "`#[derive(Validate)]` only supports structs",
        ));
    };

    let mut checks = Vec::new();

    match &data_struct.fields {
        Fields::Named(named) => {
            for field in &named.named {
                let field_ident = field.ident.as_ref().expect("named field");
                let raw_name = field_ident.to_string();
                let field_label = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
                let accessor = quote! { &self.#field_ident };
                checks.extend(build_field_checks(&salvo, field, accessor, field_label)?);
            }
        }
        Fields::Unnamed(unnamed) => {
            for (idx, field) in unnamed.unnamed.iter().enumerate() {
                let member = syn::Index::from(idx);
                let field_label = idx.to_string();
                let accessor = quote! { &self.#member };
                checks.extend(build_field_checks(&salvo, field, accessor, &field_label)?);
            }
        }
        Fields::Unit => {}
    }

    let support = quote! { #salvo::extract::__macro_support };

    Ok(quote! {
        impl #impl_generics #salvo::extract::Validate for #ident #ty_generics #where_clause {
            type Error = #salvo::extract::ValidationErrors;

            fn validate(&self) -> ::std::result::Result<(), Self::Error> {
                let _ = &#support::check_min_length::<::std::string::String>;
                let mut __salvo_errors = #salvo::extract::ValidationErrors::new();
                #(#checks)*
                __salvo_errors.finish()
            }
        }
    })
}

// An unsuffixed integer inside a generic conversion would default to i32.
fn numeric_bound(expr: Expr) -> TokenStream {
    match &expr {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(n),
            ..
        }) if n.suffix().is_empty() => {
            if n.base10_digits().starts_with('-') {
                quote!({ let value: i128 = #expr; value })
            } else {
                quote!({ let value: u128 = #expr; value })
            }
        }
        Expr::Unary(neg)
            if matches!(neg.op, syn::UnOp::Neg(_))
                && matches!(&*neg.expr, Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(n), .. }) if n.suffix().is_empty()) =>
        {
            quote!({ let value: i128 = #expr; value })
        }
        _ => quote!(#expr),
    }
}

fn build_field_checks(
    salvo: &syn::Path,
    field: &syn::Field,
    accessor: TokenStream,
    default_label: &str,
) -> syn::Result<Vec<TokenStream>> {
    let mut constraints = FieldConstraints::default();

    // First read `#[salvo(schema(...))]` constraints so OpenAPI schema rules do not
    // need to be duplicated. Explicit `#[salvo(validate(...))]` rules parsed afterwards
    // take precedence if both are specified.
    for attr in &field.attrs {
        if attr.path().is_ident("salvo")
            && let Some(list) = attribute::find_nested_list(attr, "schema")?
        {
            list.parse_args_with(|input: syn::parse::ParseStream<'_>| {
                while !input.is_empty() {
                    // These options take Rust types, which need not be valid expressions.
                    if input.peek(syn::Ident)
                        && matches!(
                            input.fork().parse::<syn::Ident>()?.to_string().as_str(),
                            "value_type" | "schema_with"
                        )
                    {
                        input.parse::<syn::Ident>()?;
                        input.parse::<syn::Token![=]>()?;
                        input.parse::<Type>()?;
                    } else {
                        constraints.apply_meta(input.parse()?, false)?;
                    }
                    if !input.is_empty() {
                        input.parse::<Comma>()?;
                    }
                }
                Ok(())
            })?;
        }
    }
    for attr in &field.attrs {
        if attr.path().is_ident("salvo")
            && let Some(list) = attribute::find_nested_list(attr, "validate")?
        {
            let metas = list.parse_args_with(Punctuated::<Meta, Comma>::parse_terminated)?;
            for meta in metas {
                constraints.apply_meta(meta, true)?;
            }
        }
    }

    let label = if let Ok(Some(serde_val)) =
        crate::serde_util::parse_value_for_deserialize(&field.attrs)
        && let Some(rename) = serde_val.rename
    {
        rename
    } else {
        default_label.to_owned()
    };

    let msg = if let Some(lit) = &constraints.message {
        quote! { ::std::option::Option::Some(#lit) }
    } else {
        quote! { ::std::option::Option::None }
    };

    let support = quote! { #salvo::extract::__macro_support };
    let mut stmts = Vec::new();

    if let Some(min_len) = constraints.min_length {
        stmts.push(quote! {
            #support::check_min_length(#accessor, (#min_len) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(max_len) = constraints.max_length {
        stmts.push(quote! {
            #support::check_max_length(#accessor, (#max_len) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(min_items) = constraints.min_items {
        stmts.push(quote! {
            #support::check_min_items(#accessor, (#min_items) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(max_items) = constraints.max_items {
        stmts.push(quote! {
            #support::check_max_items(#accessor, (#max_items) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(min_props) = constraints.min_properties {
        stmts.push(quote! {
            #support::check_min_properties(#accessor, (#min_props) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(max_props) = constraints.max_properties {
        stmts.push(quote! {
            #support::check_max_properties(#accessor, (#max_props) as usize, #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(minimum) = constraints.minimum {
        let minimum = numeric_bound(minimum);
        stmts.push(quote! {
            #support::check_minimum(#accessor, #support::Number::from(#minimum), #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(maximum) = constraints.maximum {
        let maximum = numeric_bound(maximum);
        stmts.push(quote! {
            #support::check_maximum(#accessor, #support::Number::from(#maximum), #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(ex_min) = constraints.exclusive_minimum {
        let ex_min = numeric_bound(ex_min);
        stmts.push(quote! {
            #support::check_exclusive_minimum(#accessor, #support::Number::from(#ex_min), #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(ex_max) = constraints.exclusive_maximum {
        let ex_max = numeric_bound(ex_max);
        stmts.push(quote! {
            #support::check_exclusive_maximum(#accessor, #support::Number::from(#ex_max), #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(mult) = constraints.multiple_of {
        let mult = numeric_bound(mult);
        stmts.push(quote! {
            #support::check_multiple_of(#accessor, #support::Number::from(#mult), #label, #msg, &mut __salvo_errors);
        });
    }
    if let Some(pattern) = constraints.pattern {
        stmts.push(quote! {
            #support::check_pattern(#accessor, #pattern, #label, #msg, &mut __salvo_errors);
        });
    }
    if constraints.nested {
        match detect_nested_shape(&field.ty) {
            NestedShape::Direct => stmts.push(quote! {
                #support::ValidateNested::validate_nested(#accessor, #label, &mut __salvo_errors);
            }),
            NestedShape::Option => stmts.push(quote! {
                #support::check_nested_option(#accessor, #label, &mut __salvo_errors);
            }),
            NestedShape::Vec => stmts.push(quote! {
                #support::check_nested_slice((#accessor).as_slice(), #label, &mut __salvo_errors);
            }),
        }
    }
    for custom_fn in constraints.custom {
        if matches!(detect_nested_shape(&field.ty), NestedShape::Option) {
            stmts.push(quote! {
                if let ::std::option::Option::Some(ref __salvo_inner_val) = *(#accessor) {
                    #support::check_custom(__salvo_inner_val, #custom_fn, #label, #msg, &mut __salvo_errors);
                }
            });
        } else {
            stmts.push(quote! {
                #support::check_custom(#accessor, #custom_fn, #label, #msg, &mut __salvo_errors);
            });
        }
    }

    Ok(stmts)
}
