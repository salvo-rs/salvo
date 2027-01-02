use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::sync::Arc;

use serde::de::value::Error as ValError;
use serde::de::{self, Deserialize, Error as DeError, IntoDeserializer};
use serde::forward_to_deserialize_any;
use serde_json::value::RawValue;

use crate::extract::metadata::{Field, Metadata, Source, SourceFrom, SourceParser};
use crate::http::ParseError;
use crate::http::form::FormData;
use crate::http::request::{is_form_content_type, is_json_content_type};
use crate::serde::path_tracker::format_single_field_path;
use crate::serde::{
    CowValue, FlatValue, VecValue, deserialize_with_path, from_json_slice_with_path,
};
use crate::{Depot, Request};

/// Helper function to extract a value from Depot and convert it to a `Cow<str>`.
/// Supports `String`, `&str`, `Arc<String>`, `Arc<str>`, and common primitive types (integers,
/// floats, bool).
///
/// Does a single map lookup and then probes the candidate types with cheap
/// `downcast_ref`s, rather than one map lookup per candidate type.
fn get_depot_value<'a>(depot: &'a Depot, key: &str) -> Option<Cow<'a, str>> {
    let any = depot.get_any(key)?;
    // Borrowable string types (most common, listed first).
    if let Some(v) = any.downcast_ref::<String>() {
        return Some(Cow::Borrowed(v.as_str()));
    }
    if let Some(v) = any.downcast_ref::<&'static str>() {
        return Some(Cow::Borrowed(*v));
    }
    if let Some(v) = any.downcast_ref::<Arc<String>>() {
        return Some(Cow::Borrowed(v.as_str()));
    }
    if let Some(v) = any.downcast_ref::<Arc<str>>() {
        return Some(Cow::Borrowed(&**v));
    }
    // Numeric and boolean types, rendered to an owned string.
    macro_rules! try_display {
        ($($t:ty),* $(,)?) => {$(
            if let Some(v) = any.downcast_ref::<$t>() {
                return Some(Cow::Owned(v.to_string()));
            }
        )*};
    }
    try_display!(
        i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize, f32, f64, bool
    );
    None
}

pub async fn from_request<'de, T>(
    req: &'de mut Request,
    depot: &'de mut Depot,
    metadata: &'de Metadata,
) -> Result<T, ParseError>
where
    T: Deserialize<'de>,
{
    let mut is_json_body = false;
    // Ensure body is parsed correctly.
    if metadata.has_body_required()
        && let Some(ctype) = req.content_type()
    {
        if is_form_content_type(&ctype) {
            req.form_data().await?;
        } else if is_json_content_type(&ctype) {
            req.payload().await?;
            is_json_body = true;
        }
    }
    if is_json_body
        && metadata.is_pure_json_body()
        && let Some(data) = req.payload.get()
        && data
            .iter()
            .copied()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|first| first == b'{')
    {
        match from_json_slice_with_path::<T>(data) {
            Ok(value) => return Ok(value),
            Err(err) if err.is_eof() || err.is_io() => return Err(ParseError::SerdeJson(err)),
            // Retry data errors as well as syntax-classified conversion errors
            // (such as `NumberOutOfRange` or invalid numeric/float map keys on
            // an earlier duplicate member) through the `RawValue` last-value-wins map.
            Err(_) => {}
        }
    }
    let deserializer = RequestDeserializer::new(req, depot, metadata)?;
    if metadata.has_deny_unknown_fields() {
        deserializer.check_unknown_fields()?;
    }
    match deserialize_with_path(deserializer) {
        Ok(value) => Ok(value),
        Err(err) => {
            if let Some(limit_err) = req.query_limit_error() {
                return Err(limit_err);
            }
            Err(err.into())
        }
    }
}

// JSON member names can borrow the input when unescaped, but need owned storage
// when serde_json decodes an escape. Values remain borrowed RawValue slices.
#[derive(Debug, serde::Deserialize, Eq, Hash, PartialEq)]
pub(crate) struct JsonKey<'a>(#[serde(borrow)] Cow<'a, str>);

impl Borrow<str> for JsonKey<'_> {
    fn borrow(&self) -> &str {
        self.0.as_ref()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Payload<'a> {
    FormData(&'a FormData),
    JsonStr(&'a str),
    // Behind an `Arc` so cloning a `Payload` (e.g. once per flattened field) is a
    // refcount bump instead of rebuilding the whole map.
    JsonMap(Arc<HashMap<JsonKey<'a>, &'a RawValue>>),
}
impl Payload<'_> {
    #[allow(dead_code)]
    pub(crate) fn is_form_data(&self) -> bool {
        matches!(*self, Self::FormData(_))
    }
    pub(crate) fn is_json_str(&self) -> bool {
        matches!(*self, Self::JsonStr(_))
    }
    pub(crate) fn is_json_map(&self) -> bool {
        matches!(*self, Self::JsonMap(_))
    }
}

fn body_field_count(metadata: &Metadata, inherited_defaults: &[Source]) -> usize {
    metadata
        .fields
        .iter()
        .map(|field| {
            if field.flatten {
                let child_defaults = metadata.flattened_field_defaults(field, inherited_defaults);
                field
                    .metadata
                    .map_or(0, |child| body_field_count(child, child_defaults))
            } else {
                let sources = metadata.effective_sources(field, inherited_defaults);
                usize::from(sources.iter().any(|source| source.from == SourceFrom::Body))
            }
        })
        .sum()
}

// Use raw separators to retain escaped commas/pipes inside elements, while
// borrowing slices of Request's decoded query cache for borrowed extractors.
fn split_query_values<'de>(
    raw_query: Option<&str>,
    name: &str,
    values: &'de [String],
    delimiter: char,
) -> Vec<CowValue<'de>> {
    let raw_values = raw_query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|pair| {
            let (key, decoded) = form_urlencoded::parse(pair.as_bytes()).next()?;
            (key == name).then(|| (pair.split_once('=').map_or("", |(_, value)| value), decoded))
        })
        .collect::<Vec<_>>();
    values
        .iter()
        .enumerate()
        .flat_map(|(index, value)| {
            if let Some((raw, decoded)) = raw_values.get(index)
                && decoded.as_ref() == value
            {
                let mut offset = 0;
                let mut parts = Vec::new();
                let mut valid = true;
                for raw_part in raw.split(delimiter) {
                    let spaced = raw_part.replace('+', " ");
                    let len = percent_encoding::percent_decode_str(&spaced)
                        .decode_utf8_lossy()
                        .len();
                    let Some(part) = value.get(offset..offset + len) else {
                        valid = false;
                        break;
                    };
                    parts.push(CowValue(Cow::Borrowed(part)));
                    offset += len + delimiter.len_utf8();
                }
                if valid {
                    return parts;
                }
            }
            // Middleware may replace the parsed query cache independently of the URI.
            value
                .split(delimiter)
                .map(|part| CowValue(Cow::Borrowed(part)))
                .collect()
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct RequestDeserializer<'de> {
    request: &'de Request,
    payload: Option<Payload<'de>>,
    metadata: &'de Metadata,
    inherited_defaults: &'de [Source],
    depot: &'de Depot,
    field_index: isize,
    field_flatten: bool,
    field_source: Option<Source>,
    field_str_value: Option<Cow<'de, str>>,
    field_vec_value: Option<Vec<CowValue<'de>>>,
}

impl<'de> RequestDeserializer<'de> {
    /// Construct a new `RequestDeserializer<I, E>`.
    pub(crate) fn new(
        request: &'de Request,
        depot: &'de Depot,
        metadata: &'de Metadata,
    ) -> Result<Self, ParseError> {
        let mut payload = None;

        if metadata.has_body_required()
            && let Some(ctype) = request.content_type()
        {
            if is_form_content_type(&ctype) {
                payload = request.form_data.get().map(Payload::FormData);
            } else if is_json_content_type(&ctype)
                && let Some(data) = request.payload.get()
                && !data.is_empty()
            {
                // https://github.com/serde-rs/json/issues/903
                payload = match serde_json::from_slice::<HashMap<JsonKey<'_>, &RawValue>>(data) {
                    Ok(map) => Some(Payload::JsonMap(Arc::new(map))),
                    Err(e) => {
                        tracing::debug!(error = ?e, "`RequestDeserializer` json payload is not a map");
                        let raw = serde_json::from_slice::<&RawValue>(data)?;
                        Some(Payload::JsonStr(raw.get()))
                    }
                };
            }
        }
        Ok(RequestDeserializer {
            request,
            payload,
            metadata,
            inherited_defaults: &[],
            depot,
            field_index: -1,
            field_flatten: false,
            field_source: None,
            field_str_value: None,
            field_vec_value: None,
        })
    }

    fn real_parser(&self, source: Source) -> SourceParser {
        let mut parser = source.parser;
        if parser == SourceParser::Smart {
            if source.from == SourceFrom::Body {
                if let Some(payload) = &self.payload {
                    if payload.is_json_map() || payload.is_json_str() {
                        parser = SourceParser::Json;
                    } else {
                        parser = SourceParser::MultiMap;
                    }
                } else {
                    parser = SourceParser::MultiMap;
                }
            } else if source.from == SourceFrom::Query || source.from == SourceFrom::Header {
                parser = SourceParser::Flat;
            } else {
                parser = SourceParser::MultiMap;
            }
        }
        parser
    }

    fn with_metadata(&self, metadata: &'de Metadata) -> Self {
        let inherited_defaults = if std::ptr::eq(self.metadata, metadata) {
            self.inherited_defaults
        } else {
            self.metadata
                .effective_default_sources(self.inherited_defaults)
        };
        Self {
            request: self.request,
            payload: self.payload.clone(),
            metadata,
            inherited_defaults,
            depot: self.depot,
            field_index: -1,
            field_flatten: false,
            field_source: None,
            field_str_value: None,
            field_vec_value: None,
        }
    }

    fn for_flattened_field(&self, field: &Field, metadata: &'de Metadata) -> Self {
        let inherited_defaults = self
            .metadata
            .flattened_field_defaults(field, self.inherited_defaults);
        Self {
            request: self.request,
            payload: self.payload.clone(),
            metadata,
            inherited_defaults,
            depot: self.depot,
            field_index: -1,
            field_flatten: false,
            field_source: None,
            field_str_value: None,
            field_vec_value: None,
        }
    }

    fn check_unknown_fields(&self) -> Result<(), ParseError> {
        let mut deny_body = false;
        let mut deny_query = false;
        collect_denied_sources(
            self.metadata,
            false,
            self.inherited_defaults,
            &mut deny_body,
            &mut deny_query,
        );
        if !deny_body && !deny_query {
            return Ok(());
        }

        let mut allowed_body = Vec::new();
        let mut allowed_query = Vec::new();
        collect_allowed_field_names(
            self.metadata,
            self.inherited_defaults,
            &mut allowed_body,
            &mut allowed_query,
        );

        if deny_body && let Some(payload) = &self.payload {
            match payload {
                Payload::JsonMap(map) => {
                    for key in map.keys() {
                        let key_str = key.borrow();
                        if !allowed_body.iter().any(|allowed| allowed == key_str) {
                            return Err(unknown_field_parse_error(key_str, &allowed_body));
                        }
                    }
                }
                Payload::FormData(form_data) => {
                    for key in form_data.fields.keys() {
                        if !allowed_body.iter().any(|allowed| allowed == key.as_str()) {
                            return Err(unknown_field_parse_error(key, &allowed_body));
                        }
                    }
                }
                Payload::JsonStr(_) if allowed_body.is_empty() => {
                    return Err(ParseError::Deserialize(ValError::custom(
                        "expected an empty JSON object for strict empty body extractor",
                    )));
                }
                Payload::JsonStr(_) => {}
            }
        }

        if deny_query {
            for key in self.request.try_queries()?.keys() {
                if !allowed_query.iter().any(|allowed| allowed == key.as_str()) {
                    return Err(unknown_field_parse_error(key, &allowed_query));
                }
            }
        }

        Ok(())
    }

    fn has_value(mut self) -> Result<bool, ValError> {
        let metadata = self.metadata;
        for field in &metadata.fields {
            let present = if field.flatten {
                if let Some(metadata) = field.metadata {
                    self.for_flattened_field(field, metadata).has_value()?
                } else {
                    false
                }
            } else {
                self.fill_value(field)?
            };
            if present {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn deserialize_value<T>(&mut self, seed: T) -> Result<T::Value, ValError>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.field_flatten {
            // `field_index` is an `isize` cursor whose `-1` sentinel means
            // "before the first field"; guard the conversion so a broken
            // invariant returns an error instead of indexing with `usize::MAX`.
            let field = usize::try_from(self.field_index)
                .ok()
                .and_then(|index| self.metadata.fields.get(index))
                .ok_or_else(|| ValError::custom("flatten field index out of range"))?;
            let Some(metadata) = field.metadata else {
                return Err(ValError::custom("flatten field has no metadata"));
            };
            seed.deserialize(self.for_flattened_field(field, metadata))
        } else {
            let source = self
                .field_source
                .take()
                .expect("`MapAccess::next_value` called before next_key");

            let parser = self.real_parser(source);
            let parse_json = parser == SourceParser::Json
                && match source.from {
                    SourceFrom::Body | SourceFrom::Query | SourceFrom::Header => true,
                    #[cfg(feature = "cookie")]
                    SourceFrom::Cookie => true,
                    _ => false,
                };
            if parse_json {
                // A JSON source contains one complete document, including when
                // the source supports repeated query or header values.
                let value = if let Some(value) = self.field_str_value.take() {
                    value
                } else if let Some(mut values) = self.field_vec_value.take() {
                    if values.len() != 1 {
                        return Err(ValError::custom("JSON source requires exactly one value"));
                    }
                    values.remove(0).0
                } else {
                    return Err(ValError::custom("JSON source has no value"));
                };
                let Cow::Borrowed(s) = value else {
                    return Err(ValError::custom("JSON source value must be borrowed"));
                };
                let mut de = serde_json::Deserializer::new(serde_json::de::StrRead::new(s));
                let value = seed
                    .deserialize(&mut de)
                    // Preserve the underlying serde_json error (line/column and the
                    // expected/actual type) instead of a generic message.
                    .map_err(ValError::custom)?;
                de.end().map_err(ValError::custom)?;
                Ok(value)
            } else if let Some(value) = self.field_str_value.take() {
                seed.deserialize(CowValue(value))
            } else if let Some(value) = self.field_vec_value.take() {
                let delimited = self
                    .metadata
                    .fields
                    .get(self.field_index as usize)
                    .is_some_and(|field| field.value_delimiter.is_some());
                if !delimited
                    && (source.from == SourceFrom::Query || source.from == SourceFrom::Header)
                {
                    seed.deserialize(FlatValue(value))
                } else {
                    seed.deserialize(VecValue::new(value.into_iter()))
                }
            } else {
                Err(ValError::custom("parse value error"))
            }
        }
    }

    #[allow(unreachable_patterns)]
    fn fill_value(&mut self, field: &'de Field) -> Result<bool, ValError> {
        if field.flatten {
            self.field_flatten = true;
            return Ok(true);
        }
        let sources = self
            .metadata
            .effective_sources(field, self.inherited_defaults);
        if sources.is_empty() {
            tracing::error!("no sources for field {}", field.decl_name);
            return Ok(false);
        }

        let field_name = self.metadata.effective_field_name(field);
        let field_name = field_name.as_ref();

        for source in sources.iter().cloned() {
            match source.from {
                SourceFrom::Param => {
                    let params = self.request.params();
                    let mut value = params.get(field_name);
                    if value.is_none() {
                        for alias in &field.aliases {
                            value = params.get(*alias);
                            if value.is_some() {
                                break;
                            }
                        }
                    }
                    if let Some(value) = value {
                        self.field_str_value = Some(Cow::Borrowed(value));
                        self.field_source = Some(source);
                        return Ok(true);
                    }
                }
                SourceFrom::Query => {
                    let queries = self.request.try_queries().map_err(ValError::custom)?;
                    let mut query_name = field_name;
                    let mut value = queries.get_vec(field_name);
                    if value.is_none() {
                        for alias in &field.aliases {
                            value = queries.get_vec(*alias);
                            if value.is_some() {
                                query_name = *alias;
                                break;
                            }
                        }
                    }
                    if let Some(value) = value {
                        self.field_vec_value =
                            Some(if let Some(delimiter) = field.value_delimiter {
                                split_query_values(
                                    self.request.raw_uri().query(),
                                    query_name,
                                    value,
                                    delimiter,
                                )
                            } else {
                                value.iter().map(|v| CowValue(v.into())).collect()
                            });
                        self.field_source = Some(source);
                        return Ok(true);
                    }
                }
                SourceFrom::Header => {
                    let headers = self.request.headers();
                    let mut value = None;
                    if headers.contains_key(field_name) {
                        value = Some(headers.get_all(field_name))
                    } else {
                        for alias in &field.aliases {
                            if headers.contains_key(*alias) {
                                value = Some(headers.get_all(*alias));
                                break;
                            }
                        }
                    };
                    if let Some(value) = value {
                        let values = value
                            .iter()
                            .map(|v| v.to_str())
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(ValError::custom)?;
                        self.field_vec_value =
                            Some(if let Some(delimiter) = field.value_delimiter {
                                values
                                    .into_iter()
                                    .flat_map(|value| value.split(delimiter))
                                    .map(|value| CowValue(Cow::Borrowed(value.trim())))
                                    .collect()
                            } else {
                                values
                                    .into_iter()
                                    .map(|value| CowValue(Cow::Borrowed(value)))
                                    .collect()
                            });
                        self.field_source = Some(source);
                        return Ok(true);
                    }
                }
                #[cfg(feature = "cookie")]
                SourceFrom::Cookie => {
                    let cookies = self.request.cookies();
                    let mut value = None;
                    if let Some(cookie) = cookies.get(field_name) {
                        value = Some(cookie.value());
                    } else {
                        for alias in &field.aliases {
                            if let Some(cookie) = cookies.get(alias) {
                                value = Some(cookie.value());
                                break;
                            }
                        }
                    };
                    if let Some(value) = value {
                        self.field_str_value = Some(Cow::Borrowed(value));
                        self.field_source = Some(source);
                        return Ok(true);
                    }
                }
                SourceFrom::Depot => {
                    let mut value = get_depot_value(self.depot, field_name);
                    if value.is_none() {
                        for alias in &field.aliases {
                            value = get_depot_value(self.depot, alias);
                            if value.is_some() {
                                break;
                            }
                        }
                    }
                    if let Some(value) = value {
                        self.field_str_value = Some(value);
                        self.field_source = Some(source);
                        return Ok(true);
                    }
                }
                SourceFrom::Body => {
                    let parser = self.real_parser(source);
                    match parser {
                        SourceParser::Json => {
                            if let Some(payload) = &self.payload {
                                match payload {
                                    Payload::FormData(form_data) => {
                                        let mut value = form_data.fields.get(field_name);
                                        if value.is_none() {
                                            for alias in &field.aliases {
                                                value = form_data.fields.get(*alias);
                                                if value.is_some() {
                                                    break;
                                                }
                                            }
                                        }
                                        if let Some(value) = value {
                                            self.field_str_value = Some(Cow::Borrowed(value));
                                            self.field_source = Some(source);
                                            return Ok(true);
                                        }
                                    }
                                    Payload::JsonMap(map) => {
                                        let mut value = map.get(field_name);
                                        if value.is_none() {
                                            for alias in &field.aliases {
                                                value = map.get(*alias);
                                                if value.is_some() {
                                                    break;
                                                }
                                            }
                                        }
                                        if let Some(value) = value {
                                            self.field_str_value = Some(Cow::Borrowed(value.get()));
                                            self.field_source = Some(source);
                                            return Ok(true);
                                        }
                                    }
                                    Payload::JsonStr(value) => {
                                        if body_field_count(self.metadata, self.inherited_defaults)
                                            > 1
                                        {
                                            return Err(ValError::custom(
                                                "non-object JSON payload cannot populate multiple body fields",
                                            ));
                                        }
                                        self.field_str_value = Some(Cow::Borrowed(*value));
                                        self.field_source = Some(source);
                                        return Ok(true);
                                    }
                                }
                            }
                        }
                        SourceParser::MultiMap => {
                            if let Some(Payload::FormData(form_data)) = self.payload {
                                let mut value = form_data.fields.get_vec(field_name);
                                if value.is_none() {
                                    for alias in &field.aliases {
                                        value = form_data.fields.get_vec(*alias);
                                        if value.is_some() {
                                            break;
                                        }
                                    }
                                }
                                if let Some(value) = value {
                                    self.field_vec_value = Some(
                                        value.iter().map(|v| CowValue(Cow::from(v))).collect(),
                                    );
                                    self.field_source = Some(source);
                                    return Ok(true);
                                }
                            }
                        }
                        _ => {
                            // `Source` and `Metadata` are public API, so a caller
                            // can construct an unsupported (from, parser) pair.
                            // Skip the field instead of panicking.
                            tracing::error!(?parser, "unsupported source parser");
                            return Ok(false);
                        }
                    }
                }
            }
        }
        Ok(false)
    }
    fn next(&mut self) -> Result<Option<Cow<'_, str>>, ValError> {
        while self.field_index < self.metadata.fields.len() as isize - 1 {
            self.field_index += 1;
            let field = &self.metadata.fields[self.field_index as usize];
            self.field_flatten = field.flatten;
            self.field_str_value = None;
            self.field_vec_value = None;

            if self.fill_value(field)? {
                return Ok(field.serde_rename.map(Cow::from).or_else(|| {
                    if let Some(serde_rename_all) = self.metadata.serde_rename_all {
                        Some(serde_rename_all.apply_to_field(field.decl_name))
                    } else {
                        Some(Cow::from(field.decl_name))
                    }
                }));
            }
        }
        Ok(None)
    }
}

impl<'de> de::Deserializer<'de> for RequestDeserializer<'de> {
    type Error = ValError;

    #[inline]
    fn deserialize_any<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_map(&mut self)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        // The nested extractor is absent only when none of its declared
        // sources has a value. Once present, serde validates the complete
        // child so malformed or partial input still returns an error.
        if self.with_metadata(self.metadata).has_value()? {
            visitor.visit_some(self)
        } else {
            visitor.visit_none()
        }
    }

    #[inline]
    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_seq<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_seq(&mut self)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_newtype_struct<V>(
        mut self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_seq(&mut self)
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct map
        struct enum identifier ignored_any
    }
}

impl<'de> de::SeqAccess<'de> for RequestDeserializer<'de> {
    type Error = ValError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        let index = self.field_index + 1;
        let Some(field) = self.metadata.fields.get(index as usize) else {
            return Ok(None);
        };
        self.field_index = index;
        self.field_flatten = field.flatten;
        self.field_source = None;
        self.field_str_value = None;
        self.field_vec_value = None;
        if self.fill_value(field)? {
            self.deserialize_value(seed).map(Some)
        } else if field.defaulted {
            // Serde's tuple visitor invokes the configured default only for an
            // absent element. A supplied unit value would bypass that default.
            Ok(None)
        } else {
            // A missing optional slot must not shift subsequent tuple fields.
            seed.deserialize(de::value::UnitDeserializer::<ValError>::new())
                .map(Some)
        }
    }
}

impl<'de> de::MapAccess<'de> for RequestDeserializer<'de> {
    type Error = ValError;

    #[inline]
    fn next_key_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        match self.next()? {
            Some(key) => seed.deserialize(key.into_deserializer()).map(Some),
            None => Ok(None),
        }
    }

    #[inline]
    fn next_value_seed<T>(&mut self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        self.deserialize_value(seed)
    }

    #[inline]
    fn next_entry_seed<TK, TV>(
        &mut self,
        kseed: TK,
        vseed: TV,
    ) -> Result<Option<(TK::Value, TV::Value)>, Self::Error>
    where
        TK: de::DeserializeSeed<'de>,
        TV: de::DeserializeSeed<'de>,
    {
        match self.next()? {
            Some(key) => {
                let key = kseed.deserialize(key.into_deserializer())?;
                let value = self.deserialize_value(vseed)?;
                Ok(Some((key, value)))
            }
            None => Ok(None),
        }
    }
}

fn collect_denied_sources(
    metadata: &Metadata,
    inherited_deny: bool,
    inherited_defaults: &[Source],
    deny_body: &mut bool,
    deny_query: &mut bool,
) {
    let active_deny = inherited_deny || metadata.deny_unknown_fields;
    let defaults = metadata.effective_default_sources(inherited_defaults);
    for field in &metadata.fields {
        if field.flatten {
            if let Some(child) = field.metadata {
                let child_defaults = metadata.flattened_field_defaults(field, inherited_defaults);
                collect_denied_sources(child, active_deny, child_defaults, deny_body, deny_query);
            }
            continue;
        }
        if !active_deny {
            continue;
        }
        let sources = metadata.effective_sources(field, inherited_defaults);
        for source in sources {
            match source.from {
                SourceFrom::Body => *deny_body = true,
                SourceFrom::Query => *deny_query = true,
                _ => {}
            }
        }
    }
    if active_deny && !metadata.has_leaf_fields() {
        for source in defaults {
            match source.from {
                SourceFrom::Body => *deny_body = true,
                SourceFrom::Query => *deny_query = true,
                _ => {}
            }
        }
    }
}

fn collect_allowed_field_names<'a>(
    metadata: &'a Metadata,
    inherited_defaults: &'a [Source],
    allowed_body: &mut Vec<Cow<'a, str>>,
    allowed_query: &mut Vec<Cow<'a, str>>,
) {
    for field in &metadata.fields {
        if field.flatten {
            if let Some(child) = field.metadata {
                let child_defaults = metadata.flattened_field_defaults(field, inherited_defaults);
                collect_allowed_field_names(child, child_defaults, allowed_body, allowed_query);
            }
            continue;
        }
        let sources = metadata.effective_sources(field, inherited_defaults);
        let wire_name = metadata.effective_field_name(field);
        if sources.iter().any(|s| s.from == SourceFrom::Body) {
            allowed_body.push(wire_name.clone());
            for alias in &field.aliases {
                allowed_body.push(Cow::Borrowed(alias));
            }
        }
        if sources.iter().any(|s| s.from == SourceFrom::Query) {
            allowed_query.push(wire_name);
            for alias in &field.aliases {
                allowed_query.push(Cow::Borrowed(alias));
            }
        }
    }
}

fn unknown_field_parse_error(unknown: &str, allowed: &[Cow<'_, str>]) -> ParseError {
    let path = format_single_field_path(unknown);
    let detail = if allowed.is_empty() {
        format!("field `{path}`: unknown field `{unknown}`, there are no fields")
    } else {
        let expected = allowed
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("field `{path}`: unknown field `{unknown}`, expected one of {expected}")
    };
    ParseError::Deserialize(ValError::custom(detail))
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use crate::Depot;
    use crate::macros::Extractible;
    use crate::test::TestClient;

    #[tokio::test]
    async fn test_de_request_from_query() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData {
            q1: String,
            q2: i64,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("q1", "q1v")
            .query("q2", "23")
            .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                q1: "q1v".to_owned(),
                q2: 23
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_query_untagged_multi() {
        #[derive(Clone, Copy, Deserialize, Eq, PartialEq, Debug)]
        enum DBState {
            #[serde(alias = "open")]
            Open,
            #[serde(alias = "closed_cooperative")]
            ClosedCooperative,
        }

        #[derive(Deserialize, Eq, PartialEq, Debug)]
        #[serde(untagged)]
        enum State {
            Single(DBState),
            Multiple(Vec<DBState>),
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct ByStateParams {
            state: State,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test")
            .query("state", "open")
            .query("state", "closed_cooperative")
            .build();
        let mut depot = Depot::new();
        let data: ByStateParams = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data.state,
            State::Multiple(vec![DBState::Open, DBState::ClosedCooperative])
        );
    }

    #[tokio::test]
    async fn test_de_request_with_lifetime() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param"), source(from = "query")))]
            #[salvo(extract(source(from = "body")))]
            q1: &'a str,
            // #[salvo(extract(source(from = "query")))]
            // #[serde(alias = "param2", alias = "param3")]
            // q2: i64,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("q1", "q1v")
            .query("q2", "23")
            .build();
        let mut depot = Depot::new();
        let data: RequestData<'_> = req.extract(&mut depot).await.unwrap();
        assert_eq!(data, RequestData { q1: "q1v" });
    }

    #[tokio::test]
    async fn test_de_request_with_rename() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param"), source(from = "query"), rename = "abc"))]
            q1: &'a str,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("abc", "q1v")
            .build();
        let mut depot = Depot::new();
        let data: RequestData<'_> = req.extract(&mut depot).await.unwrap();
        assert_eq!(data, RequestData { q1: "q1v" });
    }

    #[tokio::test]
    async fn test_de_request_with_serde_alias() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData {
            #[serde(alias = "alias1", alias = "alias2")]
            q1: String,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("alias1", "q1v")
            .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                q1: "q1v".to_owned()
            }
        );

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("alias2", "q2v")
            .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                q1: "q2v".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_rename_all() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query"), rename_all = "PascalCase"))]
        struct RequestData<'a> {
            first_name: &'a str,
            #[salvo(extract(rename = "lastName"))]
            last_name: &'a str,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("FirstName", "chris")
            .query("lastName", "young")
            .build();
        let mut depot = Depot::new();
        let data: RequestData<'_> = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                first_name: "chris",
                last_name: "young"
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_multi_sources() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param")))]
            #[salvo(extract(alias = "param1"))]
            p1: String,
            #[salvo(extract(source(from = "param"), alias = "param2"))]
            p2: &'a str,
            #[salvo(extract(source(from = "param"), alias = "param3"))]
            p3: usize,
            // #[salvo(extract(source(from = "query")))]
            q1: String,
            // #[salvo(extract(source(from = "query")))]
            q2: i64,
            // #[salvo(extract(source(from = "body", parse = "json")))]
            // body: RequestBody<'a>,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .query("q1", "q1v")
            .query("q2", "23")
            .build();
        req.params.insert("param1", "param1v".into());
        req.params.insert("p2", "921".into());
        req.params.insert("p3", "89785".into());
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                p1: "param1v".into(),
                p2: "921",
                p3: 89785,
                q1: "q1v".into(),
                q2: 23
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_json_vec() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param")))]
            p2: &'a str,
            users: Vec<User>,
        }
        #[derive(Deserialize, Serialize, Eq, PartialEq, Debug)]
        struct User {
            id: i64,
            name: String,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .json(&vec![
                User {
                    id: 1,
                    name: "chris".into(),
                },
                User {
                    id: 2,
                    name: "young".into(),
                },
            ])
            .build();
        req.params.insert("p2", "921".into());
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                p2: "921",
                users: vec![
                    User {
                        id: 1,
                        name: "chris".into()
                    },
                    User {
                        id: 2,
                        name: "young".into()
                    }
                ]
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_json_bool() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param")))]
            p2: &'a str,
            b: bool,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .json(&true)
            .build();
        req.params.insert("p2", "921".into());
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(data, RequestData { p2: "921", b: true });
    }

    #[tokio::test]
    async fn test_de_request_with_json_str() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param")))]
            p2: &'a str,
            s: &'a str,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .json(&"abcd-good")
            .build();
        req.params.insert("p2", "921".into());
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                p2: "921",
                s: "abcd-good"
            }
        );
    }

    #[cfg(feature = "cookie")]
    #[tokio::test]
    async fn test_de_request_with_json_cookie() {
        #[derive(Deserialize, Serialize, Eq, PartialEq, Debug)]
        struct AuthToken<'a> {
            pkce_verifier: &'a str,
            csrf_token: &'a str,
            nonce: &'a str,
            from_url: Option<&'a str>,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct RequestData<'a> {
            #[serde(borrow)]
            #[salvo(extract(source(from = "cookie", parse = "json")))]
            tok: AuthToken<'a>,
        }

        let expected = AuthToken {
            pkce_verifier: "verifier",
            csrf_token: "csrf",
            nonce: "nonce",
            from_url: Some("/dashboard"),
        };
        let cookie = cookie::Cookie::new(
            "tok",
            serde_json::to_string(&expected).expect("serialize cookie value"),
        );
        let mut req = TestClient::get("http://127.0.0.1:8698/callback")
            .add_header("cookie", cookie.encoded().to_string(), true)
            .build();
        let mut depot = Depot::new();

        let data: RequestData<'_> = req.extract(&mut depot).await.unwrap();
        assert_eq!(data.tok, expected);
    }

    #[cfg(feature = "cookie")]
    #[tokio::test]
    async fn test_de_request_rejects_trailing_data_in_json_cookie() {
        #[derive(Deserialize, Extractible, Debug)]
        struct RequestData {
            #[salvo(extract(source(from = "cookie", parse = "json")))]
            tok: serde_json::Value,
        }

        let cookie = cookie::Cookie::new("tok", r#"{"valid":true}junk"#);
        let mut req = TestClient::get("http://127.0.0.1:8698/callback")
            .add_header("cookie", cookie.encoded().to_string(), true)
            .build();
        let mut depot = Depot::new();

        let result: Result<RequestData, _> = req.extract(&mut depot).await;
        let error = match result {
            Ok(data) => panic!("accepted JSON cookie with trailing data: {:?}", data.tok),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("trailing characters"),
            "unexpected extraction error: {error}"
        );
    }

    #[tokio::test]
    async fn test_de_request_with_form_json_str() {
        #[derive(Deserialize, Eq, PartialEq, Debug)]
        struct User<'a> {
            name: &'a str,
            age: usize,
        }
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct RequestData<'a> {
            #[salvo(extract(source(from = "param")))]
            p2: &'a str,
            user: User<'a>,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test/1234/param2v")
            .raw_form(r#"user={"name": "chris", "age": 20}"#)
            .build();
        req.params.insert("p2", "921".into());
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                p2: "921",
                user: User {
                    name: "chris",
                    age: 20
                }
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_extract_rename_all() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(rename_all = "kebab-case", default_source(from = "query")))]
        struct RequestData {
            full_name: String,
            #[salvo(extract(rename = "currAge"))]
            curr_age: usize,
        }
        let mut req = TestClient::get(
            "http://127.0.0.1:8698/test/1234/param2v?full-name=chris+young&currAge=20",
        )
        .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                full_name: "chris young".into(),
                curr_age: 20
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_serde_rename_all() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        #[serde(rename_all = "kebab-case")]
        struct RequestData {
            full_name: String,
            #[salvo(extract(rename = "currAge"))]
            curr_age: usize,
        }
        let mut req = TestClient::get(
            "http://127.0.0.1:8698/test/1234/param2v?full-name=chris+young&currAge=20",
        )
        .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                full_name: "chris young".into(),
                curr_age: 20
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_both_rename_all() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(rename_all = "kebab-case", default_source(from = "query")))]
        #[serde(rename_all = "camelCase")]
        struct RequestData {
            full_name: String,
            #[salvo(extract(rename = "currAge"))]
            curr_age: usize,
        }
        let mut req = TestClient::get(
            "http://127.0.0.1:8698/test/1234/param2v?full-name=chris+young&currAge=20",
        )
        .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                full_name: "chris young".into(),
                curr_age: 20
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_url_array() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData {
            ids: Vec<String>,
        }
        let mut req =
            TestClient::get("http://127.0.0.1:8698/test/1234/param2v?ids=[3,2,11]").build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                ids: vec!["3".to_owned(), "2".to_owned(), "11".to_owned()]
            }
        );
        let mut req = TestClient::get(
            r#"http://127.0.0.1:8698/test/1234/param2v?ids=['3',  '2',"11","1,2"]"#,
        )
        .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                ids: vec![
                    "3".to_owned(),
                    "2".to_owned(),
                    "11".to_owned(),
                    "1,2".to_owned()
                ]
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_url_array2() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        struct RequestData {
            ids: Vec<i64>,
        }
        let mut req =
            TestClient::get("http://127.0.0.1:8698/test/1234/param2v?ids=[3,2,11]").build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                ids: vec![3, 2, 11]
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_depot() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "depot")))]
        struct RequestData {
            user_id: String,
            username: String,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test").build();
        let mut depot = Depot::new();
        depot.insert("user_id", "12345".to_owned());
        depot.insert("username", "alice".to_owned());
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                user_id: "12345".to_owned(),
                username: "alice".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_depot_with_alias() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "depot")))]
        struct RequestData {
            #[salvo(extract(alias = "uid"))]
            user_id: String,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test").build();
        let mut depot = Depot::new();
        depot.insert("uid", "12345".to_owned());
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                user_id: "12345".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_depot_and_query() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct RequestData {
            #[salvo(extract(source(from = "depot")))]
            user_id: String,
            #[salvo(extract(source(from = "query")))]
            page: i64,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test?page=5").build();
        let mut depot = Depot::new();
        depot.insert("user_id", "12345".to_owned());
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                user_id: "12345".to_owned(),
                page: 5
            }
        );
    }

    #[tokio::test]
    #[allow(clippy::approx_constant)]
    async fn test_de_request_from_depot_with_primitives() {
        #[derive(Deserialize, Extractible, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "depot")))]
        struct RequestData {
            int_val: i64,
            uint_val: u32,
            float_val: f64,
            bool_val: bool,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test").build();
        let mut depot = Depot::new();
        depot.insert("int_val", -42i64);
        depot.insert("uint_val", 100u32);
        depot.insert("float_val", 3.14f64);
        depot.insert("bool_val", true);
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                int_val: -42,
                uint_val: 100,
                float_val: 3.14,
                bool_val: true
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_depot_with_static_str() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "depot")))]
        struct RequestData {
            message: String,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test").build();
        let mut depot = Depot::new();
        depot.insert("message", "hello world");
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                message: "hello world".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_from_depot_with_arc_string() {
        use std::sync::Arc;

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "depot")))]
        struct RequestData {
            user_id: String,
            username: String,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/test").build();
        let mut depot = Depot::new();
        depot.insert("user_id", Arc::new("12345".to_owned()));
        depot.insert("username", Arc::<str>::from("alice"));
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                user_id: "12345".to_owned(),
                username: "alice".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn test_de_request_with_salvo_flatten() {
        // `#[salvo(extract(flatten))]` flattens an extractible sub-struct: its
        // fields are pulled from the same (flat) request sources as the parent.
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct Inner {
            name: String,
            age: usize,
        }
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct RequestData {
            id: u64,
            #[salvo(extract(flatten))]
            inner: Inner,
        }
        #[derive(Serialize)]
        struct Body {
            id: u64,
            name: &'static str,
            age: usize,
        }

        let mut req = TestClient::get("http://127.0.0.1:8698/test")
            .json(&Body {
                id: 7,
                name: "chris",
                age: 20,
            })
            .build();
        let mut depot = Depot::new();
        let data: RequestData = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            data,
            RequestData {
                id: 7,
                inner: Inner {
                    name: "chris".to_owned(),
                    age: 20,
                },
            }
        );
    }

    #[tokio::test]
    async fn json_body_extraction_skips_lazy_queries_and_cookies() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[serde(rename_all = "camelCase")]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct DirectPayload<'a> {
            user_name: &'a str,
            item_count: usize,
        }

        let mut req = TestClient::post("http://127.0.0.1:8698/items?unused=1&other=2")
            .add_header("cookie", "sid=abc123; theme=dark", true)
            .add_header("content-type", "application/json", true)
            .body(r#"{"userName":"alice","itemCount":3}"#)
            .build();

        assert!(req.queries.get().is_none());
        #[cfg(feature = "cookie")]
        assert!(req.cookies.get().is_none());

        let mut depot = Depot::new();
        let extracted: DirectPayload<'_> = req.extract(&mut depot).await.unwrap();
        assert_eq!(
            extracted,
            DirectPayload {
                user_name: "alice",
                item_count: 3,
            }
        );
        // Neither queries nor cookies should be parsed when extracting a pure JSON body.
        assert!(req.queries.get().is_none());
        #[cfg(feature = "cookie")]
        assert!(req.cookies.get().is_none());
    }

    #[tokio::test]
    async fn json_body_extraction_uses_last_duplicate_field() {
        use std::collections::HashMap;

        #[derive(Deserialize, Extractible)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct BodyOnly {
            id: i64,
        }

        #[derive(Deserialize, Extractible)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct FloatBodyOnly {
            id: f64,
        }

        #[derive(Deserialize, Extractible)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct NumericMapBodyOnly {
            counts: HashMap<u32, u32>,
        }

        for body in [
            r#"{"id":1,"id":2}"#,
            r#"{"id":"ignored","id":2}"#,
            r#"{"id":18446744073709551616,"id":2}"#,
        ] {
            let mut req = TestClient::post("http://127.0.0.1:8698/items")
                .add_header("content-type", "application/json", true)
                .body(body)
                .build();

            let extracted: BodyOnly = req.extract(&mut Depot::new()).await.unwrap();
            assert_eq!(extracted.id, 2);
        }

        // `serde_json` classifies `NumberOutOfRange` (e.g. `1e400` for `f64`) as
        // `Category::Syntax`, while `RawValue` retains the raw token and lets a
        // later duplicate key overwrite it.
        let mut float_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"id":1e400,"id":2}"#)
            .build();
        let float_extracted: FloatBodyOnly = float_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(float_extracted.id, 2.0);

        // Non-numeric map keys also produce a syntax-classified error in `serde_json`
        // that must still be recoverable when overwritten by a later duplicate key.
        let mut map_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"counts":{"not_u32":1},"counts":{"7":9}}"#)
            .build();
        let map_extracted: NumericMapBodyOnly = map_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(map_extracted.counts.get(&7), Some(&9));
    }

    #[tokio::test]
    #[allow(clippy::empty_enums)]
    async fn empty_strict_body_extractor_parses_and_rejects_unexpected_fields() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[serde(deny_unknown_fields)]
        #[salvo(extract(default_source(from = "body")))]
        struct EmptyStrictBody {}

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body")))]
        struct EmptyBodyChild {}

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct FlattenedStrictChildParent {
            #[salvo(extract(source(from = "query")))]
            page: u32,
            #[salvo(extract(flatten))]
            guard: EmptyStrictBody,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[serde(deny_unknown_fields)]
        struct StrictParentFlatteningEmptyChild {
            #[salvo(extract(source(from = "query")))]
            page: u32,
            #[salvo(extract(flatten))]
            child: EmptyBodyChild,
        }

        let mut ok_empty_obj = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body("{}")
            .build();
        assert_eq!(
            ok_empty_obj
                .extract::<EmptyStrictBody>(&mut Depot::new())
                .await
                .unwrap(),
            EmptyStrictBody {}
        );

        let mut bad_json = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"unexpected":1}"#)
            .build();
        let json_err = bad_json
            .extract::<EmptyStrictBody>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            json_err.to_string().contains("field `unexpected`:"),
            "unexpected json error: {json_err}"
        );
        assert!(
            json_err.to_string().contains("there are no fields"),
            "unexpected json error: {json_err}"
        );

        let mut bad_form = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .body("unexpected=1")
            .build();
        let form_err = bad_form
            .extract::<EmptyStrictBody>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            form_err.to_string().contains("field `unexpected`:"),
            "unexpected form error: {form_err}"
        );

        let mut bad_non_obj = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body("[1,2]")
            .build();
        assert!(
            bad_non_obj
                .extract::<EmptyStrictBody>(&mut Depot::new())
                .await
                .is_err()
        );

        let mut bad_flattened_child =
            TestClient::post("http://127.0.0.1:8698/items?page=1&extra_query=allowed")
                .add_header("content-type", "application/json", true)
                .body(r#"{"unexpected":1}"#)
                .build();
        let child_err = bad_flattened_child
            .extract::<FlattenedStrictChildParent>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            child_err.to_string().contains("field `unexpected`:"),
            "unexpected child error: {child_err}"
        );

        let mut bad_inherited_parent = TestClient::post("http://127.0.0.1:8698/items?page=1")
            .add_header("content-type", "application/json", true)
            .body(r#"{"unexpected":1}"#)
            .build();
        let inherited_err = bad_inherited_parent
            .extract::<StrictParentFlatteningEmptyChild>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            inherited_err.to_string().contains("field `unexpected`:"),
            "unexpected inherited error: {inherited_err}"
        );
    }

    #[tokio::test]
    async fn deny_unknown_fields_rejects_unmapped_json_form_and_query_members_with_field_path() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[serde(deny_unknown_fields)]
        #[salvo(extract(default_source(from = "body")))]
        struct StrictBody {
            id: i64,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body")))]
        struct PermissiveBody {
            id: i64,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[serde(deny_unknown_fields)]
        #[salvo(extract(default_source(from = "query")))]
        struct StrictQuery {
            page: u32,
        }

        let mut ok_req = TestClient::post("http://127.0.0.1:8698/items?ignored_query=1")
            .add_header("content-type", "application/json", true)
            .body(r#"{"id":1}"#)
            .build();
        let extracted: StrictBody = ok_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(extracted, StrictBody { id: 1 });

        // Without #[serde(deny_unknown_fields)], extra fields remain ignored.
        let mut permissive_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"id":1,"extra":2}"#)
            .build();
        let permissive: PermissiveBody = permissive_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(permissive, PermissiveBody { id: 1 });

        // Pure JSON fast-path rejects unknown field with `field `extra`:` path.
        let mut json_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"id":1,"extra":2}"#)
            .build();
        let json_err = json_req
            .extract::<StrictBody>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            json_err.to_string().contains("field `extra`:"),
            "unexpected json error: {json_err}"
        );
        assert!(
            json_err.to_string().contains("unknown field `extra`"),
            "unexpected json error: {json_err}"
        );

        // Form body rejects unknown field with `field `extra_form`:` path.
        let mut form_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .body("id=1&extra_form=2")
            .build();
        let form_err = form_req
            .extract::<StrictBody>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            form_err.to_string().contains("field `extra_form`:"),
            "unexpected form error: {form_err}"
        );

        // Query extractor rejects unknown query key with `field `surprise`:` path.
        let mut query_req =
            TestClient::get("http://127.0.0.1:8698/items?page=2&surprise=yes").build();
        let query_err = query_req
            .extract::<StrictQuery>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            query_err.to_string().contains("field `surprise`:"),
            "unexpected query error: {query_err}"
        );
    }

    #[tokio::test]
    async fn pure_json_single_pass_preserves_nested_field_path_errors() {
        #[allow(dead_code)]
        #[derive(Deserialize, Extractible, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct OrderInput {
            items: Vec<OrderItemInput>,
        }

        #[allow(dead_code)]
        #[derive(Deserialize, Debug)]
        struct OrderItemInput {
            qty: u32,
        }

        let mut req = TestClient::post("http://127.0.0.1:8698/orders")
            .add_header("content-type", "application/json", true)
            .body(r#"{"items":[{"qty":1},{"qty":"oops"}]}"#)
            .build();
        let err = req
            .extract::<OrderInput>(&mut Depot::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("field `items[1].qty`:"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn flattened_child_inherits_parent_default_sources_and_optional_flatten() {
        use crate::extract::Extractible as _;
        use crate::extract::metadata::{Source, SourceFrom, SourceParser};

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct InheritedChild {
            page: u32,
            #[serde(default)]
            tag: String,
            cursor: Option<String>,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "query")))]
        #[serde(deny_unknown_fields)]
        struct ParentQuery {
            #[salvo(extract(flatten(inherit)))]
            child: InheritedChild,
            #[salvo(extract(flatten(inherit)))]
            extra: Option<OptionalExtra>,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct OptionalExtra {
            filter: String,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(
            default_source(from = "body", parse = "json"),
            rename_all = "camelCase"
        ))]
        #[serde(deny_unknown_fields)]
        struct ParentBody {
            #[salvo(extract(flatten(inherit = true)))]
            child: InheritedChild,
        }

        let child_meta = InheritedChild::metadata();
        assert!(child_meta.default_sources.is_empty());
        assert!(child_meta.is_field_required(&child_meta.fields[0]));
        assert!(!child_meta.is_field_required(&child_meta.fields[1]));
        assert!(!child_meta.is_field_required(&child_meta.fields[2]));
        let parent_meta = ParentQuery::metadata();
        assert_eq!(
            child_meta.effective_sources(&child_meta.fields[0], &parent_meta.default_sources),
            &[Source::new(SourceFrom::Query, SourceParser::Smart)]
        );

        let mut q_req = TestClient::get("http://127.0.0.1:8698/items?page=3").build();
        let extracted: ParentQuery = q_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(
            extracted,
            ParentQuery {
                child: InheritedChild {
                    page: 3,
                    tag: String::new(),
                    cursor: None,
                },
                extra: None,
            }
        );

        let mut q_req_with_opt =
            TestClient::get("http://127.0.0.1:8698/items?page=4&filter=active").build();
        let extracted: ParentQuery = q_req_with_opt.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(
            extracted.extra,
            Some(OptionalExtra {
                filter: "active".to_owned()
            })
        );

        let mut q_unknown =
            TestClient::get("http://127.0.0.1:8698/items?page=3&unexpected=1").build();
        assert!(
            q_unknown
                .extract::<ParentQuery>(&mut Depot::new())
                .await
                .is_err()
        );

        let mut b_req = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"page":7,"tag":"featured"}"#)
            .build();
        let extracted_body: ParentBody = b_req.extract(&mut Depot::new()).await.unwrap();
        assert_eq!(
            extracted_body,
            ParentBody {
                child: InheritedChild {
                    page: 7,
                    tag: "featured".to_owned(),
                    cursor: None,
                }
            }
        );

        let mut b_unknown = TestClient::post("http://127.0.0.1:8698/items")
            .add_header("content-type", "application/json", true)
            .body(r#"{"page":7,"unknownField":1}"#)
            .build();
        assert!(
            b_unknown
                .extract::<ParentBody>(&mut Depot::new())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn flatten_no_inherit_blocks_body_mass_assignment_on_context_substructs() {
        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(no_inherit))]
        struct AuthContext {
            #[salvo(extract(source(from = "depot")))]
            tenant_id: String,
            // Unannotated internal flag: because `no_inherit` is set, an attacker must NOT be
            // able to populate `is_admin` from the outer struct's JSON body!
            #[serde(default)]
            is_admin: bool,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct UpdateProfileWithContainerIsolation {
            display_name: String,
            #[salvo(extract(flatten))]
            ctx: AuthContext,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        struct PlainSubContext {
            #[salvo(extract(source(from = "header"), rename = "x-trace-id"))]
            trace_id: String,
            #[serde(default)]
            elevated_role: Option<String>,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        struct DefaultIsolatedUpdate {
            display_name: String,
            // Plain `#[salvo(extract(flatten))]` defaults to `no_inherit`, isolating
            // `PlainSubContext` even without container- or field-level `no_inherit`.
            #[salvo(extract(flatten))]
            sub: PlainSubContext,
        }

        #[derive(Deserialize, Extractible, Eq, PartialEq, Debug)]
        #[salvo(extract(default_source(from = "body", parse = "json")))]
        #[serde(deny_unknown_fields)]
        struct StrictUpdateWithFieldIsolation {
            display_name: String,
            #[salvo(extract(flatten(no_inherit)))]
            sub: PlainSubContext,
        }

        let mut depot = Depot::new();
        depot.insert("tenant_id", "acme-corp".to_owned());

        // 0. Default `#[salvo(extract(flatten))]` isolation: body field `"elevated_role"` is never
        //    mass-assigned onto an unannotated `PlainSubContext` field.
        let mut default_req = TestClient::post("http://127.0.0.1:8698/profile")
            .add_header("content-type", "application/json", true)
            .add_header("x-trace-id", "tr-default", true)
            .body(r#"{"display_name":"Alice","elevated_role":"superadmin"}"#)
            .build();
        let default_extracted: DefaultIsolatedUpdate =
            default_req.extract(&mut depot).await.unwrap();
        assert_eq!(default_extracted.display_name, "Alice");
        assert_eq!(default_extracted.sub.trace_id, "tr-default");
        assert_eq!(default_extracted.sub.elevated_role, None);

        // 1. Container-level `no_inherit`: body field `"is_admin": true` is ignored instead of
        //    mass-assigning `ctx.is_admin`.
        let mut req = TestClient::post("http://127.0.0.1:8698/profile")
            .add_header("content-type", "application/json", true)
            .body(r#"{"display_name":"Alice","is_admin":true}"#)
            .build();
        let extracted: UpdateProfileWithContainerIsolation = req.extract(&mut depot).await.unwrap();
        assert_eq!(extracted.display_name, "Alice");
        assert_eq!(extracted.ctx.tenant_id, "acme-corp");
        assert!(!extracted.ctx.is_admin);

        // 2. Field-level `flatten(no_inherit)` + `deny_unknown_fields`: injecting `"elevated_role"`
        //    in JSON body is rejected as an unknown body field!
        let mut attack_req = TestClient::post("http://127.0.0.1:8698/profile")
            .add_header("content-type", "application/json", true)
            .add_header("x-trace-id", "tr-1", true)
            .body(r#"{"display_name":"Alice","elevated_role":"superadmin"}"#)
            .build();
        assert!(
            attack_req
                .extract::<StrictUpdateWithFieldIsolation>(&mut depot)
                .await
                .is_err(),
            "uninherited flattened field must not be accepted from JSON body"
        );

        let mut clean_req = TestClient::post("http://127.0.0.1:8698/profile")
            .add_header("content-type", "application/json", true)
            .add_header("x-trace-id", "tr-1", true)
            .body(r#"{"display_name":"Alice"}"#)
            .build();
        let clean: StrictUpdateWithFieldIsolation = clean_req.extract(&mut depot).await.unwrap();
        assert_eq!(clean.display_name, "Alice");
        assert_eq!(clean.sub.trace_id, "tr-1");
        assert_eq!(clean.sub.elevated_role, None);
    }
}
