use std::borrow::Cow;

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::Parse;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, Data, Field, GenericParam, Generics, Ident, Lifetime, LifetimeParam, Token};

use crate::component::{self, ComponentSchema};
use crate::doc_comment::CommentAttributes;
use crate::extract::{
    ParsedExtractField, ParsedFieldOapiOverride, parse_extract_container_attrs,
    parse_extract_field_attrs, quote_source_parser, unwrap_option_type,
};
use crate::feature::attributes::{
    self, AdditionalProperties, AllowReserved, DefaultParameterIn, DefaultStyle, Example, Explode,
    Flatten, Format, Inline, Nullable, ReadOnly, Rename, RenameAll, SchemaWith, Style,
    ToParametersNames, ValueType, WriteOnly, XmlAttr,
};
use crate::feature::validation::{
    ExclusiveMaximum, ExclusiveMinimum, MaxItems, MaxLength, Maximum, MinItems, MinLength, Minimum,
    MultipleOf, Pattern,
};
use crate::feature::{
    Feature, FeaturesExt, Merge, TryToTokensExt, impl_into_inner, impl_merge, parse_features,
    pop_feature,
};
use crate::parameter::ParameterIn;
use crate::serde_util::{self, RenameRule, SerdeContainer, SerdeValue};
use crate::type_tree::TypeTree;
use crate::{
    Array, DiagLevel, DiagResult, Diagnostic, FieldRename, IntoInner, Required, TryToTokens,
    attribute,
};

impl_merge!(ToParametersFeatures, FieldFeatures);

const QUERYSTRING_DERIVE_ERROR: &str = "querystring is not supported by ToParameters; use Query for named parameters or construct a Parameter with content manually";

/// Container attribute `#[salvo(parameters(...))]`.
pub(crate) struct ToParametersFeatures(Vec<Feature>);

impl Parse for ToParametersFeatures {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        Ok(Self(parse_features!(
            input as DefaultStyle,
            DefaultParameterIn,
            ToParametersNames,
            RenameAll
        )))
    }
}

impl_into_inner!(ToParametersFeatures);

fn extract_from_to_parameter_in(from: &str, span: Span) -> DiagResult<ParameterIn> {
    match from {
        "query" => Ok(ParameterIn::Query),
        "header" => Ok(ParameterIn::Header),
        "param" => Ok(ParameterIn::Path),
        "cookie" => Ok(ParameterIn::Cookie),
        _ => Err(Diagnostic::spanned(
            span,
            DiagLevel::Error,
            format!(
                "`ToParameters` only represents single-location parameter sources (`param`, `query`, `header`, `cookie`), not `{from}`; use `#[derive(Extractible, EndpointArgRegister)]` for body, depot, or multi-source extractors"
            ),
        )),
    }
}

fn parameter_in_label(loc: ParameterIn) -> &'static str {
    match loc {
        ParameterIn::Path => "param",
        ParameterIn::Query | ParameterIn::QueryString => "query",
        ParameterIn::Header => "header",
        ParameterIn::Cookie => "cookie",
    }
}

#[derive(Debug)]
pub(crate) struct ToParameters {
    /// Attributes tagged on the whole struct or enum.
    pub(crate) attrs: Vec<Attribute>,
    /// Generics required to complete the definition.
    pub(crate) generics: Generics,
    /// Data within the struct or enum.
    pub(crate) data: Data,
    /// Name of the struct or enum.
    pub(crate) ident: Ident,
}

impl TryToTokens for ToParameters {
    fn try_to_tokens(&self, tokens: &mut TokenStream) -> DiagResult<()> {
        let ident = &self.ident;
        let struct_name_str = ident.unraw().to_string();
        let salvo = crate::salvo_crate();
        let oapi = crate::oapi_crate();
        let (_, ty_generics, _) = self.generics.split_for_impl();

        // Container-level config is spelled `parameters(...)`, but the singular
        // `parameter(...)` is accepted as an alias so the key matches its
        // field-level counterpart (see `resolve_field_features`).
        let mut parameters_features = self
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("salvo"))
            .filter_map(|attr| {
                attribute::find_nested_list_any(attr, &["parameters", "parameter"])
                    .ok()
                    .flatten()
            })
            .map(|meta| {
                meta.parse_args::<ToParametersFeatures>()
                    .map_err(Diagnostic::from)
                    .map(ToParametersFeatures::into_inner)
            })
            .collect::<Result<Vec<_>, Diagnostic>>()?
            .into_iter()
            .reduce(|acc, item| acc.merge(item));
        let serde_container =
            serde_util::parse_container_for_deserialize(&self.attrs).map_err(Diagnostic::from)?;
        let extract_container = parse_extract_container_attrs(&self.attrs)?;

        let names = parameters_features.as_mut().and_then(|features| {
            let to_parameters_names = pop_feature!(features => Feature::ToParametersNames(_));
            IntoInner::<Option<ToParametersNames>>::into_inner(to_parameters_names)
                .map(|names| names.into_values())
        });

        let default_style = pop_feature!(parameters_features => Feature::DefaultStyle(_));
        let mut default_parameter_in =
            pop_feature!(parameters_features => Feature::DefaultParameterIn(_));
        let mut container_default_parser = "multimap";
        if !extract_container.default_sources.is_empty() {
            if extract_container.default_sources.len() > 1 {
                return Err(Diagnostic::spanned(
                    ident.span(),
                    DiagLevel::Error,
                    "`ToParameters` cannot represent multiple `default_source(...)` fallbacks; use `#[derive(Extractible, EndpointArgRegister)]` instead",
                ));
            }
            let (from, parser) = &extract_container.default_sources[0];
            let p_in = extract_from_to_parameter_in(from, ident.span())?;
            container_default_parser = parser.as_str();
            if default_parameter_in.is_none() {
                default_parameter_in = Some(Feature::DefaultParameterIn(DefaultParameterIn(p_in)));
            }
        }
        let rename_all = pop_feature!(parameters_features => Feature::RenameAll(_));
        let effective_container_rename_all: Option<RenameRule> = rename_all
            .as_ref()
            .and_then(|feature| match feature {
                Feature::RenameAll(ra) => Some(ra.to_rename_rule()),
                _ => None,
            })
            .or(extract_container.rename_all);
        let default_source_from =
            if let Some(Feature::DefaultParameterIn(DefaultParameterIn(default_parameter_in))) =
                default_parameter_in
            {
                match default_parameter_in {
                    ParameterIn::QueryString => {
                        return Err(Diagnostic::spanned(
                            ident.span(),
                            DiagLevel::Error,
                            QUERYSTRING_DERIVE_ERROR,
                        ));
                    }
                    ParameterIn::Query => {
                        quote! { #salvo::extract::metadata::SourceFrom::Query }
                    }
                    ParameterIn::Header => quote! { #salvo::extract::metadata::SourceFrom::Header },
                    ParameterIn::Path => quote! { #salvo::extract::metadata::SourceFrom::Param },
                    ParameterIn::Cookie => quote! { #salvo::extract::metadata::SourceFrom::Cookie },
                }
            } else {
                quote! { #salvo::extract::metadata::SourceFrom::Query }
            };
        let default_source_parser = quote_source_parser(&salvo, container_default_parser);
        let default_source = quote! {
            #salvo::extract::metadata::Source::new(#default_source_from, #default_source_parser)
        };
        let entries = self
            .get_struct_fields(names.as_ref())?
            .enumerate()
            .map(|(index, field)| {
                let field_serde_params = serde_util::parse_value_for_deserialize(&field.attrs).map_err(Diagnostic::from)?;
                if field_serde_params.as_ref().is_some_and(|params| params.flatten && !params.skip) {
                    return Err(Diagnostic::spanned(
                        field.span(),
                        DiagLevel::Error,
                        "serde(flatten) is not supported by ToParameters; use #[salvo(parameter(flatten))] to flatten a ToParameters sub-struct, list named parameters explicitly, or use a custom extractor",
                    ));
                }
                if !matches!(&field_serde_params, Some(params) if !params.skip) {
                    return Ok(None);
                }
                let raw_features = parse_raw_field_features(field)?;
                let extract_field = parse_extract_field_attrs(&field.attrs)?;
                let mut is_flatten = extract_field.flatten;
                let mut other_features = false;
                for feature in &raw_features {
                    if let Feature::Flatten(Flatten(flag)) = feature {
                        is_flatten = *flag;
                    } else {
                        other_features = true;
                    }
                }
                if is_flatten {
                    let Some(field_ident) = &field.ident else {
                        return Err(Diagnostic::spanned(
                            field.span(),
                            DiagLevel::Error,
                            "`#[salvo(parameter(flatten))]` is only supported on named struct fields",
                        ));
                    };
                    if other_features || !extract_field.sources.is_empty() || !extract_field.aliases.is_empty() {
                        return Err(Diagnostic::spanned(
                            field.span(),
                            DiagLevel::Error,
                            "flattened ToParameters field cannot specify additional parameter or source attributes",
                        ));
                    }
                    let is_optional = unwrap_option_type(&field.ty).is_some();
                    let inner_ty = unwrap_option_type(&field.ty)
                        .unwrap_or_else(|| serde_util::proc_macro_util::unwrapped_type(&field.ty));
                    let syn::Type::Path(type_path) = inner_ty else {
                        return Err(Diagnostic::spanned(
                            field.ty.span(),
                            DiagLevel::Error,
                            "flattened ToParameters field must be a struct path type",
                        ));
                    };
                    let skip_oapi = matches!(
                        extract_field.oapi_override,
                        ParsedFieldOapiOverride::Skip
                    );
                    return Ok(Some(ParameterEntry::Flatten {
                        field,
                        field_name: field_ident.unraw().to_string(),
                        is_optional,
                        skip_oapi,
                        elided_type_path: serde_util::proc_macro_util::omit_type_path_lifetimes(
                            type_path,
                        ),
                    }));
                }

                if extract_field.sources.len() > 1 {
                    return Err(Diagnostic::spanned(
                        field.span(),
                        DiagLevel::Error,
                        "`ToParameters` cannot represent multi-source fallbacks on a single field; use `#[derive(Extractible, EndpointArgRegister)]` instead",
                    ));
                }

                Ok(Some(ParameterEntry::Field(Parameter {
                    field,
                    field_serde_params,
                    extract_field,
                    container_attributes: FieldParameterContainerAttributes {
                        rename_all: effective_container_rename_all,
                        default_style: &default_style,
                        default_parameter_in: &default_parameter_in,
                        default_parser: container_default_parser,
                        explicit_oapi: extract_container.explicit_oapi,
                        struct_name: &struct_name_str,
                        name: names.as_ref().map(|names| names.get(index).ok_or_else(|| Diagnostic::spanned(
                            ident.span(),
                            DiagLevel::Error,
                            format!("There is no name specified in the names(...) container attribute for tuple struct field {index}")
                        ))).transpose()?,
                    },
                    serde_container: serde_container.as_ref(),
                })))
            })
            .collect::<DiagResult<Vec<Option<ParameterEntry>>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<ParameterEntry>>();

        let ex_life = &Lifetime::new("'__macro_gen_ex", Span::call_site());
        let ex_lifetime = GenericParam::Lifetime(LifetimeParam::new(ex_life.clone()));
        let mut reg_generics = self.generics.clone();
        let mut ex_generics = self.generics.clone();
        ex_generics.params.insert(0, ex_lifetime);
        if !self.generics.params.is_empty() {
            ex_generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote! {
                    Self: #salvo::serde::Deserialize<'__macro_gen_ex>
                });
            for entry in &entries {
                if let ParameterEntry::Flatten {
                    elided_type_path,
                    skip_oapi,
                    ..
                } = entry
                {
                    if !skip_oapi {
                        reg_generics
                            .make_where_clause()
                            .predicates
                            .push(syn::parse_quote! {
                                for<'__macro_gen_p> #elided_type_path: #oapi::oapi::ToParameters<'__macro_gen_p> + #oapi::oapi::EndpointArgRegister
                            });
                        ex_generics
                            .make_where_clause()
                            .predicates
                            .push(syn::parse_quote! {
                                for<'__macro_gen_p> #elided_type_path: #oapi::oapi::ToParameters<'__macro_gen_p> + #oapi::oapi::EndpointArgRegister
                            });
                    }
                    ex_generics
                        .make_where_clause()
                        .predicates
                        .push(syn::parse_quote! {
                            #elided_type_path: #salvo::extract::Extractible<'__macro_gen_ex>
                        });
                }
            }
        }
        let (reg_impl_generics, _, reg_where_clause) = reg_generics.split_for_impl();
        let (ex_impl_generics, _, ex_where_clause) = ex_generics.split_for_impl();

        let generic_metadata = self.generics.type_params().next().is_some()
            || self.generics.const_params().next().is_some();
        let mut nested_bindings = Vec::new();
        let mut nested_keys = Vec::new();
        let mut extract_fields = Vec::with_capacity(entries.len());

        let mut needs_shared_builder = entries
            .iter()
            .any(|entry| matches!(entry, ParameterEntry::Flatten { .. }));
        let mut field_plans = Vec::with_capacity(entries.len());
        for entry in &entries {
            match entry {
                ParameterEntry::Field(param) => {
                    extract_fields.push(param.to_extract_field_token_stream(&salvo)?);
                    let plan = param.build_oapi_plan(&oapi)?;
                    if !matches!(plan, FieldOapiPlan::Simple(_)) {
                        needs_shared_builder = true;
                    }
                    field_plans.push(EntryPlan::Field(plan));
                }
                ParameterEntry::Flatten {
                    field_name,
                    is_optional,
                    skip_oapi,
                    elided_type_path,
                    ..
                } => {
                    let nested = if generic_metadata {
                        let binding = Ident::new(
                            &format!("__salvo_nested_metadata_{}", nested_bindings.len()),
                            Span::call_site(),
                        );
                        nested_bindings.push(quote! {
                            let #binding = <#elided_type_path as #salvo::extract::Extractible>::metadata();
                        });
                        nested_keys.push(quote! { ::std::ptr::from_ref(#binding).addr() });
                        quote! { #binding }
                    } else {
                        quote! { <#elided_type_path as #salvo::extract::Extractible>::metadata() }
                    };
                    let opt_flag = is_optional.then(|| quote! { .is_optional(true) });
                    extract_fields.push(quote! {
                        #salvo::extract::metadata::Field::new(#field_name)
                            .metadata(#nested)
                            .flatten(true)
                            #opt_flag
                    });
                    field_plans.push(EntryPlan::Flatten {
                        is_optional: *is_optional,
                        skip_oapi: *skip_oapi,
                        elided_type_path: elided_type_path.clone(),
                    });
                }
            }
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
        let rename_all = effective_container_rename_all.map(|rename_rule| {
            let rule = quote_rename_rule(&salvo, rename_rule);
            quote! {
                .rename_all(#rule)
            }
        });
        let serde_rename_all = if let Some(serde_rename_all) = serde_container
            .as_ref()
            .and_then(|container| container.rename_all)
        {
            let rule = quote_rename_rule(&salvo, serde_rename_all);
            Some(quote! {
                .serde_rename_all(#rule)
            })
        } else {
            None
        };
        let serde_default = serde_container
            .as_ref()
            .is_some_and(|container| container.is_default)
            .then(|| quote! { .serde_default(true) });
        let deny_unknown_fields = serde_container
            .as_ref()
            .is_some_and(|container| container.deny_unknown_fields)
            .then(|| quote! { .deny_unknown_fields(true) });

        let name = ident.to_string();
        let initialize_metadata = quote! {
            #salvo::extract::Metadata::new(#name)
                .default_sources(vec![#default_source])
                .fields(vec![#(#extract_fields),*])
                #rename_all
                #serde_rename_all
                #serde_default
                #deny_unknown_fields
        };
        let metadata_body = if nested_bindings.is_empty() {
            quote! {
                static METADATA: ::std::sync::OnceLock<#salvo::extract::Metadata> = ::std::sync::OnceLock::new();
                METADATA.get_or_init(|| #initialize_metadata)
            }
        } else {
            let nested_count = nested_keys.len();
            quote! {
                #(#nested_bindings)*
                static METADATA: ::std::sync::OnceLock<::std::sync::Mutex<
                    ::std::collections::HashMap<[usize; #nested_count], &'static #salvo::extract::Metadata>
                >> = ::std::sync::OnceLock::new();
                let mut cache = METADATA.get_or_init(::std::default::Default::default)
                    .lock().unwrap_or_else(|error| error.into_inner());
                *cache.entry([#(#nested_keys),*]).or_insert_with(|| {
                    ::std::boxed::Box::leak(::std::boxed::Box::new(#initialize_metadata))
                })
            }
        };

        if !needs_shared_builder {
            let direct_params: Vec<TokenStream> = field_plans
                .into_iter()
                .filter_map(|plan| match plan {
                    EntryPlan::Field(FieldOapiPlan::Simple(ts)) => Some(ts),
                    _ => None,
                })
                .collect();
            let params = Array::Owned(direct_params);
            tokens.extend(quote! {
                const _: () = {
                    impl #reg_impl_generics #ident #ty_generics #reg_where_clause {
                        fn __salvo_oapi_to_parameters(
                            components: &mut #oapi::oapi::Components,
                        ) -> #oapi::oapi::Parameters {
                            #oapi::oapi::Parameters(#params.into_iter().map(#oapi::oapi::RefOr::Type).collect())
                        }
                    }
                    impl #ex_impl_generics #oapi::oapi::ToParameters<'__macro_gen_ex> for #ident #ty_generics #ex_where_clause {
                        fn to_parameters(components: &mut #oapi::oapi::Components) -> #oapi::oapi::Parameters {
                            Self::__salvo_oapi_to_parameters(components)
                        }
                    }
                    impl #reg_impl_generics #oapi::oapi::EndpointArgRegister for #ident #ty_generics #reg_where_clause {
                        fn register(components: &mut #oapi::oapi::Components, operation: &mut #oapi::oapi::Operation, _arg: &str) {
                            // Registering schemas does not deserialize a request, so it
                            // must not inherit the extraction impl's serde bounds.
                            operation.parameters.extend(Self::__salvo_oapi_to_parameters(components));
                        }
                    }
                    impl #ex_impl_generics #salvo::Extractible<'__macro_gen_ex> for #ident #ty_generics #ex_where_clause {
                        fn metadata() -> &'static #salvo::extract::Metadata {
                            #metadata_body
                        }
                        async fn extract(req: &'__macro_gen_ex mut #salvo::Request, depot: &'__macro_gen_ex mut #salvo::Depot) -> ::std::result::Result<Self, impl #salvo::Writer + ::std::marker::Send + ::std::fmt::Debug + 'static> {
                            #salvo::serde::from_request(req, depot, Self::metadata()).await
                        }
                        async fn extract_with_arg(req: &'__macro_gen_ex mut #salvo::Request, depot: &'__macro_gen_ex mut #salvo::Depot, _arg: &str) -> ::std::result::Result<Self, impl #salvo::Writer + ::std::marker::Send + ::std::fmt::Debug + 'static> {
                            Self::extract(req, depot).await
                        }
                    }
                };
            });
            return Ok(());
        }

        let mut step_tokens = Vec::with_capacity(field_plans.len());
        for plan in field_plans {
            match plan {
                EntryPlan::Field(FieldOapiPlan::Skip) => {}
                EntryPlan::Field(FieldOapiPlan::Simple(param_expr)) => {
                    step_tokens.push(quote! {
                        {
                            let mut __param = #param_expr;
                            if __salvo_outer_optional {
                                if __param.parameter_in == #oapi::oapi::parameter::ParameterIn::Path {
                                    if let ::std::option::Option::Some(ref mut __op) = __salvo_operation {
                                        __param.required = #oapi::oapi::Required::True;
                                        __op.record_conditional_path_parameter(
                                            ::std::vec![__param.name.clone()],
                                            __param,
                                            false,
                                        );
                                    } else {
                                        __salvo_params.0.push(#oapi::oapi::RefOr::Type(__param));
                                    }
                                } else {
                                    __param.required = #oapi::oapi::Required::False;
                                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__param));
                                }
                            } else {
                                __salvo_params.0.push(#oapi::oapi::RefOr::Type(__param));
                            }
                        }
                    });
                }
                EntryPlan::Field(FieldOapiPlan::Custom(custom_step)) => {
                    step_tokens.push(custom_step);
                }
                EntryPlan::Flatten {
                    is_optional,
                    skip_oapi,
                    elided_type_path,
                } => {
                    if !skip_oapi {
                        step_tokens.push(quote! {
                            if let ::std::option::Option::Some(ref mut __op) = __salvo_operation {
                                (*__op).parameters.extend(::std::mem::take(&mut __salvo_params));
                                if __salvo_outer_optional || #is_optional {
                                    <#elided_type_path as #oapi::oapi::EndpointArgRegister>::register_optional(components, *__op, "");
                                } else {
                                    <#elided_type_path as #oapi::oapi::EndpointArgRegister>::register(components, *__op, "");
                                }
                            } else if #is_optional {
                                for mut __entry in <#elided_type_path as #oapi::oapi::ToParameters>::to_parameters(components).0 {
                                    if let #oapi::oapi::RefOr::Type(ref mut __param) = __entry
                                        && __param.parameter_in != #oapi::oapi::parameter::ParameterIn::Path
                                    {
                                        __param.required = #oapi::oapi::Required::False;
                                    }
                                    __salvo_params.0.push(__entry);
                                }
                            } else {
                                __salvo_params.extend(
                                    <#elided_type_path as #oapi::oapi::ToParameters>::to_parameters(components)
                                );
                            }
                        });
                    }
                }
            }
        }

        tokens.extend(quote! {
            const _: () = {
                impl #reg_impl_generics #ident #ty_generics #reg_where_clause {
                    fn __salvo_oapi_build_parameters(
                        components: &mut #oapi::oapi::Components,
                        mut __salvo_operation: ::std::option::Option<&mut #oapi::oapi::Operation>,
                        __salvo_outer_optional: bool,
                    ) -> #oapi::oapi::Parameters {
                        let _ = (&mut __salvo_operation, __salvo_outer_optional);
                        let mut __salvo_params = #oapi::oapi::Parameters::new();
                        #(#step_tokens)*
                        __salvo_params
                    }

                    fn __salvo_oapi_to_parameters(
                        components: &mut #oapi::oapi::Components,
                    ) -> #oapi::oapi::Parameters {
                        Self::__salvo_oapi_build_parameters(
                            components,
                            ::std::option::Option::None,
                            false,
                        )
                    }
                }
                impl #ex_impl_generics #oapi::oapi::ToParameters<'__macro_gen_ex> for #ident #ty_generics #ex_where_clause {
                    fn to_parameters(components: &mut #oapi::oapi::Components) -> #oapi::oapi::Parameters {
                        Self::__salvo_oapi_to_parameters(components)
                    }
                }
                impl #reg_impl_generics #oapi::oapi::EndpointArgRegister for #ident #ty_generics #reg_where_clause {
                    fn register(components: &mut #oapi::oapi::Components, operation: &mut #oapi::oapi::Operation, _arg: &str) {
                        let __params = Self::__salvo_oapi_build_parameters(
                            components,
                            ::std::option::Option::Some(operation),
                            false,
                        );
                        operation.parameters.extend(__params);
                    }

                    fn register_optional(components: &mut #oapi::oapi::Components, operation: &mut #oapi::oapi::Operation, _arg: &str) {
                        let __params = Self::__salvo_oapi_build_parameters(
                            components,
                            ::std::option::Option::Some(operation),
                            true,
                        );
                        operation.parameters.extend(__params);
                    }
                }
                impl #ex_impl_generics #salvo::Extractible<'__macro_gen_ex> for #ident #ty_generics #ex_where_clause {
                    fn metadata() -> &'static #salvo::extract::Metadata {
                        #metadata_body
                    }
                    async fn extract(req: &'__macro_gen_ex mut #salvo::Request, depot: &'__macro_gen_ex mut #salvo::Depot) -> ::std::result::Result<Self, impl #salvo::Writer + ::std::marker::Send + ::std::fmt::Debug + 'static> {
                        #salvo::serde::from_request(req, depot, Self::metadata()).await
                    }
                    async fn extract_with_arg(req: &'__macro_gen_ex mut #salvo::Request, depot: &'__macro_gen_ex mut #salvo::Depot, _arg: &str) -> ::std::result::Result<Self, impl #salvo::Writer + ::std::marker::Send + ::std::fmt::Debug + 'static> {
                        Self::extract(req, depot).await
                    }
                }
            };
        });
        Ok(())
    }
}

enum FieldOapiPlan {
    Skip,
    Simple(TokenStream),
    Custom(TokenStream),
}

enum EntryPlan {
    Field(FieldOapiPlan),
    Flatten {
        is_optional: bool,
        skip_oapi: bool,
        elided_type_path: syn::TypePath,
    },
}

impl ToParameters {
    fn get_struct_fields(
        &self,
        field_names: Option<&Vec<String>>,
    ) -> DiagResult<impl Iterator<Item = &Field>> {
        let ident = &self.ident;
        let abort = |note: &str| {
            let msg = format!(
                "unsupported data type, expected struct with named fields `struct {ident} {{...}}` or unnamed fields `struct {ident}(...)`"
            );
            Err(Diagnostic::spanned(ident.span(), DiagLevel::Error, msg).note(note))
        };

        match &self.data {
            Data::Struct(data_struct) => match &data_struct.fields {
                syn::Fields::Named(named_fields) => {
                    if field_names.is_some() {
                        return Err(Diagnostic::spanned(
                            ident.span(),
                            DiagLevel::Error,
                            "`#[salvo(parameters(names(...)))]` is not supported attribute on a struct with named fields",
                        ));
                    }
                    Ok(named_fields.named.iter())
                }
                syn::Fields::Unnamed(unnamed_fields) => {
                    self.validate_unnamed_field_names(&unnamed_fields.unnamed, field_names)?;
                    Ok(unnamed_fields.unnamed.iter())
                }
                _ => abort("Unit type struct is not supported"),
            },
            _ => abort("Only struct type is supported"),
        }
    }

    fn validate_unnamed_field_names(
        &self,
        unnamed_fields: &Punctuated<Field, Token![,]>,
        field_names: Option<&Vec<String>>,
    ) -> DiagResult<()> {
        let ident = &self.ident;
        match field_names {
            Some(names) => {
                if names.len() != unnamed_fields.len() {
                    Err(Diagnostic::spanned(
                        ident.span(),
                        DiagLevel::Error,
                        format!(
                            "declared names amount '{}' does not match to the unnamed fields amount '{}' in type: {}",
                            names.len(),
                            unnamed_fields.len(),
                            ident
                        ),
                    )
                    .help(
                        r#"Did you forget to add a field name to `#[salvo(parameters(names(... , "field_name")))]`
                    Or have you added extra name but haven't defined a type?"#,
                    ))
                } else {
                    Ok(())
                }
            }
            None => Err(Diagnostic::spanned(
                ident.span(),
                DiagLevel::Error,
                "struct with unnamed fields must have explicit name declarations.",
            )
            .help(format!(
                "Try defining `#[salvo(parameters(names(...)))]` over your type: {ident}"
            ))),
        }
    }
}

#[derive(Debug)]
pub(crate) struct FieldParameterContainerAttributes<'a> {
    /// See [`ToParameterAttr::style`].
    default_style: &'a Option<Feature>,
    /// See [`ToParametersAttr::names`]. The name that applies to this field.
    name: Option<&'a String>,
    /// See [`ToParametersAttr::parameter_in`].
    default_parameter_in: &'a Option<Feature>,
    /// Container `default_source` parser (`"multimap"`, `"json"`, or `"smart"`).
    default_parser: &'a str,
    /// Container `#[salvo(extract(oapi = "explicit" / oapi(explicit)))]`.
    explicit_oapi: bool,
    /// Enclosing struct identifier string.
    struct_name: &'a str,
    /// Custom rename all if serde attribute is not present.
    rename_all: Option<RenameRule>,
}

struct FieldFeatures(Vec<Feature>);

impl_into_inner!(FieldFeatures);

impl Parse for FieldFeatures {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        Ok(Self(parse_features!(
            // param features
            input as ValueType,
            Flatten,
            Rename,
            Style,
            attributes::ParameterIn,
            AllowReserved,
            Example,
            Explode,
            SchemaWith,
            attributes::Required,
            // param schema features
            Inline,
            Format,
            attributes::Default,
            WriteOnly,
            ReadOnly,
            Nullable,
            XmlAttr,
            MultipleOf,
            Maximum,
            Minimum,
            ExclusiveMaximum,
            ExclusiveMinimum,
            MaxLength,
            MinLength,
            Pattern,
            MaxItems,
            MinItems,
            AdditionalProperties
        )))
    }
}

fn parse_raw_field_features(field: &Field) -> DiagResult<Vec<Feature>> {
    Ok(field
        .attrs
        .iter()
        .filter_map(|attr| {
            if attr.path().is_ident("salvo") {
                attribute::find_nested_list_any(attr, &["parameter", "parameters"])
                    .ok()
                    .flatten()
                    .map(|metas| {
                        metas
                            .parse_args::<FieldFeatures>()
                            .map_err(Diagnostic::from)
                            .map(|m| m.into_inner())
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

#[derive(Debug)]
enum ParameterEntry<'a> {
    Field(Parameter<'a>),
    Flatten {
        #[allow(dead_code)]
        field: &'a Field,
        field_name: String,
        is_optional: bool,
        skip_oapi: bool,
        elided_type_path: syn::TypePath,
    },
}

#[derive(Debug)]
struct Parameter<'a> {
    /// Field in the container used to create a single parameter.
    field: &'a Field,
    //// Field serde params parsed from field attributes.
    field_serde_params: Option<SerdeValue>,
    /// Parsed `#[salvo(extract(...))]` field attributes, if any.
    extract_field: ParsedExtractField,
    /// Attributes on the container which are relevant for this macro.
    container_attributes: FieldParameterContainerAttributes<'a>,
    /// Either serde rename all rule or to_parameters rename all rule if provided.
    serde_container: Option<&'a SerdeContainer>,
}

impl Parameter<'_> {
    fn effective_parser(&self, has_explicit_param_in: bool) -> &str {
        if let Some((_, parser)) = self.extract_field.sources.first() {
            parser.as_str()
        } else if has_explicit_param_in && self.container_attributes.default_parser == "multimap" {
            "smart"
        } else {
            self.container_attributes.default_parser
        }
    }

    fn distinct_aliases(&self, wire_name: &str) -> Vec<String> {
        let mut out = Vec::new();
        for alias in self.extract_field.aliases.iter().chain(
            self.field_serde_params
                .iter()
                .flat_map(|rules| &rules.aliases),
        ) {
            if alias != wire_name && !out.iter().any(|existing| existing == alias) {
                out.push(alias.clone());
            }
        }
        out
    }

    fn sequence_delimiter(&self, features: &[Feature], parser: &str) -> DiagResult<Option<char>> {
        use crate::parameter::ParameterStyle;
        use crate::type_tree::GenericType;
        let location = features
            .iter()
            .find_map(|feature| match feature {
                Feature::ParameterIn(value) => Some(&value.0),
                _ => None,
            })
            .or(match &self.container_attributes.default_parameter_in {
                Some(Feature::DefaultParameterIn(value)) => Some(&value.0),
                _ => None,
            })
            .unwrap_or(&ParameterIn::Query);
        if parser == "json" && !matches!(location, ParameterIn::Path) {
            return Ok(None);
        }

        let mut ty = TypeTree::from_type(&self.field.ty)?;
        while matches!(
            ty.generic_type,
            Some(
                GenericType::Option
                    | GenericType::Box
                    | GenericType::Arc
                    | GenericType::Rc
                    | GenericType::Cow
                    | GenericType::RefCell
            )
        ) {
            let Some(child) = ty.children.as_mut().and_then(|children| children.pop()) else {
                break;
            };
            ty = child;
        }
        let sequence = matches!(
            ty.generic_type,
            Some(GenericType::Vec | GenericType::Set | GenericType::LinkedList)
        );
        let style = features
            .iter()
            .find_map(|feature| match feature {
                Feature::Style(value) => Some(value.0),
                _ => None,
            })
            .or(match self.container_attributes.default_style {
                Some(Feature::DefaultStyle(value)) => Some(value.0),
                _ => None,
            })
            .unwrap_or(match location {
                ParameterIn::Header | ParameterIn::Path => ParameterStyle::Simple,
                _ => ParameterStyle::Form,
            });
        let explode = features
            .iter()
            .find_map(|feature| match feature {
                Feature::Explode(value) => Some(value.0),
                _ => None,
            })
            .unwrap_or(matches!(style, ParameterStyle::Form));
        if !sequence {
            if !matches!(ty.generic_type, Some(GenericType::Map))
                && matches!(
                    (location, style),
                    (ParameterIn::Query, ParameterStyle::Form)
                        | (
                            ParameterIn::Header | ParameterIn::Path,
                            ParameterStyle::Simple
                        )
                        | (
                            ParameterIn::Cookie,
                            ParameterStyle::Form | ParameterStyle::Cookie
                        )
                )
            {
                return Ok(None);
            }
            return Err(Diagnostic::spanned(
                self.field.span(),
                DiagLevel::Error,
                "unsupported parameter encoding in ToParameters; scalar query/cookie parameters use Form, scalar path/header parameters use Simple; object parameters and other styles require a custom extractor",
            ));
        }
        match (location, style, explode) {
            (ParameterIn::Query, ParameterStyle::Form, true) => Ok(None),
            (ParameterIn::Query, ParameterStyle::Form, false)
            | (ParameterIn::Header, ParameterStyle::Simple, _) => Ok(Some(',')),
            (ParameterIn::Query, ParameterStyle::PipeDelimited, false) => Ok(Some('|')),
            _ => Err(Diagnostic::spanned(
                self.field.span(),
                DiagLevel::Error,
                "unsupported array parameter encoding in ToParameters; use Form or PipeDelimited query arrays, Simple header arrays, or a custom extractor",
            )),
        }
    }

    /// Resolve [`Parameter`] features and split features into two [`Vec`]s. Features are split by
    /// whether they should be rendered in [`Parameter`] itself or in [`Parameter`]s schema.
    fn resolve_field_features(&self) -> DiagResult<(Vec<Feature>, Vec<Feature>, bool)> {
        let mut field_features = parse_raw_field_features(self.field)?;
        let had_raw_param_in = field_features
            .iter()
            .any(|f| matches!(f, Feature::ParameterIn(_)));

        if !had_raw_param_in && let Some((from, _)) = self.extract_field.sources.first() {
            let p_in = extract_from_to_parameter_in(from, self.field.span())?;
            field_features.push(Feature::ParameterIn(attributes::ParameterIn(p_in)));
        }
        if !field_features
            .iter()
            .any(|f| matches!(f, Feature::Rename(_)))
            && let Some(ref ex_rename) = self.extract_field.rename
        {
            field_features.push(Feature::Rename(Rename(ex_rename.clone())));
        }

        if field_features.iter().any(|feature| {
            matches!(
                feature,
                Feature::ParameterIn(attributes::ParameterIn(ParameterIn::QueryString))
            )
        }) {
            return Err(Diagnostic::spanned(
                self.field.span(),
                DiagLevel::Error,
                QUERYSTRING_DERIVE_ERROR,
            ));
        }

        let (schema_features, param_features) = field_features.into_iter().fold(
            (Vec::<Feature>::new(), Vec::<Feature>::new()),
            |(mut schema_features, mut param_features), feature| {
                match feature {
                    Feature::Inline(_)
                    | Feature::Format(_)
                    | Feature::Default(_)
                    | Feature::WriteOnly(_)
                    | Feature::ReadOnly(_)
                    | Feature::Nullable(_)
                    | Feature::XmlAttr(_)
                    | Feature::MultipleOf(_)
                    | Feature::Maximum(_)
                    | Feature::Minimum(_)
                    | Feature::ExclusiveMaximum(_)
                    | Feature::ExclusiveMinimum(_)
                    | Feature::MaxLength(_)
                    | Feature::MinLength(_)
                    | Feature::Pattern(_)
                    | Feature::MaxItems(_)
                    | Feature::MinItems(_)
                    | Feature::AdditionalProperties(_) => {
                        schema_features.push(feature);
                    }
                    _ => {
                        param_features.push(feature);
                    }
                };

                (schema_features, param_features)
            },
        );
        Ok((schema_features, param_features, had_raw_param_in))
    }

    fn to_extract_field_token_stream(&self, salvo: &syn::Path) -> DiagResult<TokenStream> {
        let (_, mut param_features, had_raw_param_in) = self.resolve_field_features()?;
        let parser = self.effective_parser(had_raw_param_in);
        let delimiter = self
            .sequence_delimiter(&param_features, parser)?
            .map(|delimiter| quote! { .value_delimiter(Some(#delimiter)) });
        let name = self
            .field
            .ident
            .as_ref()
            .map(|ident| ident.unraw().to_string())
            .or_else(|| self.container_attributes.name.cloned())
            .ok_or_else(|| {
                Diagnostic::spanned(
                    self.field.span(),
                    DiagLevel::Error,
                    "No name specified for unnamed field",
                )
            })?;

        let rename = param_features
            .pop_rename_feature()
            .map(|rename| rename.into_value());
        let rename = rename.map(|rename| quote!(.rename(#rename)));
        let serde_rename = self.field_serde_params.as_ref().map(|field_param_serde| {
            field_param_serde
                .rename
                .as_ref()
                .map(|rename| quote!(.serde_rename(#rename)))
        });
        let mut seen_aliases = std::collections::HashSet::new();
        let aliases: Vec<_> = self
            .extract_field
            .aliases
            .iter()
            .chain(
                self.field_serde_params
                    .iter()
                    .flat_map(|rules| &rules.aliases),
            )
            .filter(|alias| seen_aliases.insert(alias.as_str()))
            .map(|alias| quote!(.add_alias(#alias)))
            .collect();
        let has_default = self
            .field_serde_params
            .as_ref()
            .is_some_and(|rules| rules.is_default)
            .then(|| quote!(.has_default(true)));
        let is_optional = TypeTree::from_type(&self.field.ty)?
            .is_option()
            .then(|| quote!(.is_optional(true)));
        let defaulted = (self.field.ident.is_none()
            && (self
                .field_serde_params
                .as_ref()
                .is_some_and(|rules| rules.is_default)
                || self.serde_container.is_some_and(|rules| rules.is_default)))
        .then(|| quote!(.defaulted(true)));
        let parser_tokens = quote_source_parser(salvo, parser);
        if let Some(parameter_in) = param_features.pop_parameter_in_feature() {
            let source = match parameter_in {
                attributes::ParameterIn(
                    crate::parameter::ParameterIn::Query
                    | crate::parameter::ParameterIn::QueryString,
                ) => {
                    quote! { #salvo::extract::metadata::Source::new(#salvo::extract::metadata::SourceFrom::Query, #parser_tokens) }
                }
                attributes::ParameterIn(crate::parameter::ParameterIn::Header) => {
                    quote! { #salvo::extract::metadata::Source::new(#salvo::extract::metadata::SourceFrom::Header, #parser_tokens) }
                }
                attributes::ParameterIn(crate::parameter::ParameterIn::Path) => {
                    quote! { #salvo::extract::metadata::Source::new(#salvo::extract::metadata::SourceFrom::Param, #parser_tokens) }
                }
                attributes::ParameterIn(crate::parameter::ParameterIn::Cookie) => {
                    quote! { #salvo::extract::metadata::Source::new(#salvo::extract::metadata::SourceFrom::Cookie, #parser_tokens) }
                }
            };
            Ok(quote! {
                #salvo::extract::metadata::Field::new(#name)
                    .add_source(#source)
                    #rename
                    #serde_rename
                    #(#aliases)*
                    #defaulted
                    #has_default
                    #is_optional
                    #delimiter
            })
        } else {
            Ok(quote! {
                #salvo::extract::metadata::Field::new(#name)
                #rename
                #serde_rename
                #(#aliases)*
                #defaulted
                #has_default
                #is_optional
                #delimiter
            })
        }
    }

    fn build_oapi_plan(&self, oapi: &syn::Path) -> DiagResult<FieldOapiPlan> {
        let field = self.field;
        let ident = &field.ident;
        let raw_decl = ident
            .as_ref()
            .map(|ident| ident.to_string())
            .or_else(|| self.container_attributes.name.cloned())
            .ok_or_else(|| {
                Diagnostic::spanned(
                    field.span(),
                    DiagLevel::Error,
                    "No name specified for unnamed field.",
                )
                .help("Try adding #[salvo(parameters(names(...)))] container attribute to specify the name for this field")
            })?;
        let decl_name = raw_decl.strip_prefix("r#").unwrap_or(raw_decl.as_str());

        let (schema_features, mut param_features, had_raw_param_in) =
            self.resolve_field_features()?;
        let parser = self.effective_parser(had_raw_param_in);

        let rename = param_features
            .pop_rename_feature()
            .map(|rename| Cow::Owned(rename.into_value()))
            .or_else(|| {
                self.field_serde_params
                    .as_ref()
                    .and_then(|field_param_serde| {
                        field_param_serde.rename.as_deref().map(Cow::Borrowed)
                    })
            });
        let rename_all = self.container_attributes.rename_all.or_else(|| {
            self.serde_container
                .as_ref()
                .and_then(|serde_container| serde_container.rename_all)
        });
        let wire_name = crate::rename::<FieldRename>(decl_name, rename, rename_all)
            .unwrap_or(Cow::Borrowed(decl_name));
        let wire_name_str = wire_name.as_ref();

        let runtime_loc =
            if let Some(attributes::ParameterIn(loc)) = param_features.pop_parameter_in_feature() {
                loc
            } else if let Some(Feature::DefaultParameterIn(DefaultParameterIn(loc))) =
                &self.container_attributes.default_parameter_in
            {
                *loc
            } else {
                ParameterIn::Query
            };

        if matches!(
            self.extract_field.oapi_override,
            ParsedFieldOapiOverride::Required {
                required: false,
                ..
            }
        ) && runtime_loc == ParameterIn::Path
        {
            return Err(Diagnostic::spanned(
                field.span(),
                DiagLevel::Error,
                "`oapi(required = false)` cannot be used on `in: path` parameters because OpenAPI path parameters must always be `required: true`",
            ));
        }

        if matches!(
            self.extract_field.oapi_override,
            ParsedFieldOapiOverride::Skip
        ) {
            return Ok(FieldOapiPlan::Skip);
        }

        let (effective_loc, pinned_req) = match &self.extract_field.oapi_override {
            ParsedFieldOapiOverride::Pin { source, required } => (
                extract_from_to_parameter_in(source, field.span())?,
                Some(*required),
            ),
            _ => (runtime_loc, None),
        };
        let is_json_content = parser == "json" && effective_loc != ParameterIn::Path;

        let type_tree = TypeTree::from_type(&field.ty)?;
        let mut builder = quote! {
            #oapi::oapi::parameter::Parameter::new(#wire_name_str)
                .location(#effective_loc)
        };

        if !is_json_content {
            if let Some(style) = param_features.pop_style_feature() {
                builder.extend(quote! { .style(#style) });
            } else if let Some(style) = &self.container_attributes.default_style {
                builder.extend(style.try_to_token_stream());
            }
        } else {
            let _ = param_features.pop_style_feature();
            let _ = pop_feature!(param_features => Feature::Explode(_));
        }

        if let Some(deprecated) = crate::get_deprecated(&field.attrs) {
            builder.extend(quote! { .deprecated(#deprecated) });
        }

        let schema_with = pop_feature!(param_features => Feature::SchemaWith(_))
            .map(|f| f.try_to_token_stream())
            .transpose()?;
        let description = CommentAttributes::from_attributes(&field.attrs).as_formatted_string();
        if !description.is_empty() {
            builder.extend(quote! { .description(#description) });
        }

        let value_type = param_features.pop_value_type_feature();
        let component = value_type
            .as_ref()
            .map(|value_type| value_type.as_type_tree())
            .transpose()?
            .unwrap_or(type_tree);

        let param_attr_req: Option<attributes::Required> =
            pop_feature!(param_features => Feature::Required(_)).into_inner();
        let component_required = !component.is_option()
            && crate::is_required(self.field_serde_params.as_ref(), self.serde_container);

        let base_bool_req = if effective_loc == ParameterIn::Path {
            true
        } else if let Some(pinned_opt) = pinned_req {
            pinned_opt.unwrap_or(component_required)
        } else if let ParsedFieldOapiOverride::Required { required, .. } =
            self.extract_field.oapi_override
        {
            required
        } else if let Some(ref req_feat) = param_attr_req {
            req_feat.is_true()
        } else {
            component_required
        };

        let required_enum: Required = base_bool_req.into();
        builder.extend(quote! { .required(#required_enum) });
        builder.extend(param_features.try_to_token_stream()?);

        let schema_expr = if let Some(schema_with) = schema_with {
            schema_with
        } else {
            let schema = ComponentSchema::for_params(
                component::ComponentSchemaProps {
                    type_tree: &component,
                    features: Some(schema_features),
                    description: None,
                    deprecated: None,
                    object_name: "",
                    compose_context: None,
                },
                value_type
                    .as_ref()
                    .map(|value_type| &value_type.0)
                    .unwrap_or(&field.ty),
            )?;
            quote! { #schema }
        };

        if is_json_content {
            builder.extend(quote! {
                .content("application/json", #oapi::oapi::Content::new(#schema_expr))
            });
        } else {
            builder.extend(quote! { .schema(#schema_expr) });
        }

        let aliases = self.distinct_aliases(wire_name_str);
        if aliases.is_empty() || pinned_req.is_some() {
            return Ok(FieldOapiPlan::Simple(builder));
        }

        if effective_loc == ParameterIn::Path {
            let mut candidates = Vec::with_capacity(1 + aliases.len());
            candidates.push(wire_name_str.to_owned());
            candidates.extend(aliases);
            return Ok(FieldOapiPlan::Custom(quote! {
                {
                    let mut __param = #builder;
                    __param.required = #oapi::oapi::Required::True;
                    if let ::std::option::Option::Some(ref mut __op) = __salvo_operation {
                        __op.record_conditional_path_parameter(
                            ::std::vec![#(::std::string::String::from(#candidates)),*],
                            __param,
                            !__salvo_outer_optional,
                        );
                    } else {
                        __salvo_params.0.push(#oapi::oapi::RefOr::Type(__param));
                    }
                }
            }));
        }

        // Non-path parameter with aliases:
        let explicit_req_true = matches!(
            self.extract_field.oapi_override,
            ParsedFieldOapiOverride::Required { required: true, .. }
        ) || param_attr_req
            .as_ref()
            .is_some_and(attributes::Required::is_true);
        let is_explicit = self.container_attributes.explicit_oapi
            || matches!(
                self.extract_field.oapi_override,
                ParsedFieldOapiOverride::Explicit
                    | ParsedFieldOapiOverride::Required {
                        required: false,
                        ..
                    }
                    | ParsedFieldOapiOverride::Required { explicit: true, .. }
            );

        if !base_bool_req {
            return Ok(FieldOapiPlan::Custom(quote! {
                {
                    let mut __base = #builder;
                    __base.required = #oapi::oapi::Required::False;
                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__base.clone()));
                    #(
                        {
                            let mut __alias = __base.clone();
                            __alias.name = ::std::string::String::from(#aliases);
                            __salvo_params.0.push(#oapi::oapi::RefOr::Type(__alias));
                        }
                    )*
                }
            }));
        }

        if explicit_req_true {
            return Ok(FieldOapiPlan::Custom(quote! {
                {
                    let mut __base = #builder;
                    if __salvo_outer_optional {
                        __base.required = #oapi::oapi::Required::False;
                    }
                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__base.clone()));
                    #(
                        {
                            let mut __alias = __base.clone();
                            __alias.name = ::std::string::String::from(#aliases);
                            __alias.required = #oapi::oapi::Required::False;
                            __salvo_params.0.push(#oapi::oapi::RefOr::Type(__alias));
                        }
                    )*
                }
            }));
        }

        if is_explicit {
            return Ok(FieldOapiPlan::Custom(quote! {
                {
                    let mut __base = #builder;
                    __base.required = #oapi::oapi::Required::False;
                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__base.clone()));
                    #(
                        {
                            let mut __alias = __base.clone();
                            __alias.name = ::std::string::String::from(#aliases);
                            __salvo_params.0.push(#oapi::oapi::RefOr::Type(__alias));
                        }
                    )*
                }
            }));
        }

        // Unannotated required non-path parameter with aliases:
        // - Standalone `ToParameters::to_parameters` (`__salvo_operation.is_none()`) keeps
        //   returning the primary required parameter for backward compatibility.
        // - `EndpointArgRegister` (`__salvo_operation.is_some()`) emits primary + aliases all as
        //   optional and records `RouterIssue::UnrepresentableExtraction` unless outer_optional!
        let qualified_field = format!("{}::{decl_name}", self.container_attributes.struct_name);
        let reason = format!(
            "required `{}` parameter `{wire_name_str}` defines aliases {:?}, which OpenAPI Parameter Objects cannot express as an `anyOf`/`oneOf` requirement",
            parameter_in_label(effective_loc),
            aliases
        );
        let mut all_names = Vec::with_capacity(1 + aliases.len());
        all_names.push(wire_name_str.to_owned());
        all_names.extend(aliases.iter().cloned());

        Ok(FieldOapiPlan::Custom(quote! {
            {
                let mut __base = #builder;
                if let ::std::option::Option::Some(ref mut __op) = __salvo_operation {
                    __base.required = #oapi::oapi::Required::False;
                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__base.clone()));
                    #(
                        {
                            let mut __alias = __base.clone();
                            __alias.name = ::std::string::String::from(#aliases);
                            __salvo_params.0.push(#oapi::oapi::RefOr::Type(__alias));
                        }
                    )*
                    if !__salvo_outer_optional {
                        __op.record_extraction_issue(
                            #qualified_field,
                            #reason,
                            ::std::vec![#(::std::string::String::from(#all_names)),*],
                            false,
                        );
                    }
                } else {
                    __salvo_params.0.push(#oapi::oapi::RefOr::Type(__base));
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use syn::parse_quote;

    #[test]
    fn unsupported_non_array_encodings_require_a_custom_extractor() {
        for input in [
            parse_quote! { struct Query { #[salvo(parameter(style = DeepObject, explode = true))] filter: Filter } },
            parse_quote! { struct Path { #[salvo(parameter(parameter_in = Path, style = Label))] id: u32 } },
            parse_quote! { #[salvo(parameters(default_parameter_in = Path, default_style = Matrix))] struct Path { id: u32 } },
            parse_quote! { struct Query { #[salvo(parameter(style = Simple))] id: String } },
            parse_quote! { struct Query { #[salvo(parameter(style = PipeDelimited))] id: String } },
            parse_quote! { struct Header { #[salvo(parameter(parameter_in = Header, style = Form))] id: String } },
            parse_quote! { struct Map { values: std::collections::BTreeMap<String, String> } },
        ] {
            let error = crate::parameter::to_parameters(input).unwrap_err();
            assert!(
                error
                    .emit_as_item_tokens()
                    .to_string()
                    .contains("custom extractor")
            );
        }
    }

    #[test]
    fn unsupported_array_encodings_produce_derive_errors() {
        for input in [
            parse_quote! { struct Array { #[salvo(parameter(style = DeepObject))] values: Vec<String> } },
            parse_quote! { #[salvo(parameters(default_parameter_in = Path, default_style = Matrix))] struct Array { values: Vec<String> } },
            parse_quote! { struct Array { #[salvo(parameter(style = PipeDelimited, explode = true))] values: Vec<String> } },
        ] {
            assert!(crate::parameter::to_parameters(input).is_err());
        }
    }

    #[test]
    fn querystring_container_is_rejected_instead_of_generating_an_invalid_schema() {
        let input = parse_quote! {
            #[salvo(parameters(default_parameter_in = QueryString))]
            struct WholeQuery { filter: String }
        };
        assert!(crate::parameter::to_parameters(input).is_err());
    }

    #[test]
    fn querystring_field_is_rejected_instead_of_extracting_a_named_query() {
        let input = parse_quote! {
            struct WholeQuery {
                #[salvo(parameter(parameter_in = QueryString))]
                filter: String,
            }
        };
        assert!(crate::parameter::to_parameters(input).is_err());
    }

    #[test]
    fn serde_flatten_is_rejected_before_building_an_unusable_extractor() {
        let input = parse_quote! { struct Params { #[serde(flatten)] nested: Nested } };
        let error = crate::parameter::to_parameters(input).unwrap_err();
        assert!(
            error
                .emit_as_item_tokens()
                .to_string()
                .contains("serde(flatten)")
        );
    }

    #[test]
    fn ordinary_query_parameters_remain_supported() {
        let input = parse_quote! {
            #[salvo(parameters(default_parameter_in = Query))]
            struct Query {
                #[salvo(parameter(parameter_in = Query))]
                filter: String,
            }
        };
        assert!(crate::parameter::to_parameters(input).is_ok());
    }

    #[test]
    fn salvo_parameter_flatten_merges_parameters_and_deduplicates_builder() {
        let input = parse_quote! {
            struct OuterParams {
                id: u64,
                #[salvo(parameter(flatten))]
                pagination: PaginationParams,
            }
        };
        let tokens = crate::parameter::to_parameters(input).unwrap().to_string();
        assert_eq!(
            tokens.matches("Parameter :: new").count(),
            1,
            "parameter construction AST must only be expanded once: {tokens}"
        );
        assert!(tokens.contains("PaginationParams as"), "{tokens}");
        assert!(tokens.contains(". flatten (true)"), "{tokens}");

        let invalid_extra_attr = parse_quote! {
            struct BadFlatten {
                #[salvo(parameter(flatten, parameter_in = Header))]
                pagination: PaginationParams,
            }
        };
        assert!(crate::parameter::to_parameters(invalid_extra_attr).is_err());

        let invalid_tuple_flatten = parse_quote! {
            #[salvo(parameters(names("pagination")))]
            struct TupleFlatten(#[salvo(parameter(flatten))] PaginationParams);
        };
        assert!(crate::parameter::to_parameters(invalid_tuple_flatten).is_err());
    }

    #[test]
    fn to_parameters_rejects_empty_conflicting_or_optional_path_oapi_overrides() {
        for bad in [
            parse_quote! {
                struct BadEmpty {
                    #[salvo(extract(oapi()))]
                    x: String,
                }
            },
            parse_quote! {
                struct BadConflict {
                    #[salvo(extract(oapi(skip, source = "query")))]
                    x: String,
                }
            },
            parse_quote! {
                struct BadSkipExplicit {
                    #[salvo(extract(oapi(skip, explicit)))]
                    x: String,
                }
            },
            parse_quote! {
                struct BadPathNotRequired {
                    #[salvo(extract(oapi(source = "param", required = false)))]
                    id: String,
                }
            },
            parse_quote! {
                struct BadPathSourceNotRequired {
                    #[salvo(extract(source(from = "param"), oapi(required = false)))]
                    id: String,
                }
            },
        ] {
            assert!(crate::parameter::to_parameters(bad).is_err());
        }
    }
}
