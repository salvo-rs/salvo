use std::borrow::Cow;
use std::fmt::Write as _;

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, EnumAccess, Error as DeError, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};

#[derive(Clone, Copy)]
enum PathSegment<'a> {
    Field(&'a str),
    Index(usize),
}

#[derive(Clone, Copy)]
struct PathNode<'a> {
    parent: Option<&'a Self>,
    segment: PathSegment<'a>,
}

// Preserve familiar dotted paths for ordinary names. Quote keys that could
// introduce another segment or break out of the surrounding diagnostic.
fn write_field(out: &mut String, name: &str) {
    if !name.is_empty()
        && !name.chars().any(|c| {
            matches!(
                c,
                '.' | '[' | ']' | '"' | '\\' | '`' | '\u{2028}' | '\u{2029}'
            ) || c.is_control()
        })
    {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(name);
        return;
    }

    out.push_str("[\"");
    for c in name.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '`' | '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            _ => out.push(c),
        }
    }
    out.push_str("\"]");
}

fn format_path(leaf: &PathNode<'_>) -> String {
    let mut segments = Vec::new();
    let mut cursor = Some(leaf);
    while let Some(node) = cursor {
        segments.push(node.segment);
        cursor = node.parent;
    }
    segments.reverse();

    let mut out = String::new();
    for segment in segments {
        match segment {
            PathSegment::Field(name) => write_field(&mut out, name),
            PathSegment::Index(idx) => {
                let _ = write!(out, "[{idx}]");
            }
        }
    }
    out
}

pub(crate) fn format_single_field_path(name: &str) -> String {
    let mut out = String::new();
    write_field(&mut out, name);
    out
}

fn record_path_if_unset(captured: &mut Option<String>, node: Option<&PathNode<'_>>) {
    if captured.is_none()
        && let Some(leaf) = node
    {
        let path = format_path(leaf);
        if !path.is_empty() {
            *captured = Some(path);
        }
    }
}

/// Deserializes `T` from `de`, annotating any deserialization error with the
/// dotted/indexed field path (such as ``field `user.items[1].id`: ...``) where failure occurred.
///
/// Path nodes live on the stack. Keys that cannot be borrowed from the input
/// (such as escaped JSON strings) use a reusable buffer per map.
pub(crate) fn deserialize_with_path<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserialize_tracked(de, attach_field_path)
}

pub(crate) fn deserialize_with_root_key<'de, D, T>(key: &str, de: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let root = PathNode {
        parent: None,
        segment: PathSegment::Field(key),
    };
    let mut captured_path = None;
    T::deserialize(TrackedDeserializer {
        de,
        parent: Some(&root),
        captured_path: &mut captured_path,
    })
    .map_err(|err| attach_field_path(err, captured_path.as_deref()))
}

fn deserialize_tracked<'de, D, T>(
    de: D,
    map_error: impl FnOnce(D::Error, Option<&str>) -> D::Error,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let mut captured_path = None;
    T::deserialize(TrackedDeserializer {
        de,
        parent: None,
        captured_path: &mut captured_path,
    })
    .map_err(|err| map_error(err, captured_path.as_deref()))
}

fn attach_field_path<E: DeError>(err: E, path: Option<&str>) -> E {
    if let Some(path) = path
        && !path.is_empty()
    {
        let msg = err.to_string();
        if msg.starts_with("field `") {
            err
        } else {
            E::custom(format!("field `{path}`: {msg}"))
        }
    } else {
        err
    }
}

struct TrackedDeserializer<'a, D> {
    de: D,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
}

impl<'a, 'de, D> TrackedDeserializer<'a, D>
where
    D: Deserializer<'de>,
{
    #[inline]
    fn record_err<T>(
        self_parent: Option<&PathNode<'_>>,
        captured: &mut Option<String>,
        res: Result<T, D::Error>,
    ) -> Result<T, D::Error> {
        if res.is_err() {
            record_path_if_unset(captured, self_parent);
        }
        res
    }
}

macro_rules! forward_tracked_primitive {
    ($($method:ident),* $(,)?) => {
        $(
            #[inline]
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                let parent = self.parent;
                let captured = self.captured_path;
                let res = self.de.$method(TrackedVisitor {
                    visitor,
                    parent,
                    captured_path: captured,
                    struct_fields: None,
                });
                Self::record_err(parent, captured, res)
            }
        )*
    };
}

impl<'a, 'de, D> Deserializer<'de> for TrackedDeserializer<'a, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    forward_tracked_primitive!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    #[inline]
    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_unit_struct(
            name,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: None,
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_newtype_struct(
            name,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: None,
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_tuple(
            len,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: None,
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_tuple_struct(
            name,
            len,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: None,
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_struct(
            name,
            fields,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: Some(fields),
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.de.deserialize_enum(
            name,
            variants,
            TrackedVisitor {
                visitor,
                parent,
                captured_path: captured,
                struct_fields: None,
            },
        );
        Self::record_err(parent, captured, res)
    }

    #[inline]
    fn is_human_readable(&self) -> bool {
        self.de.is_human_readable()
    }
}

struct TrackedVisitor<'a, V> {
    visitor: V,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
    struct_fields: Option<&'static [&'static str]>,
}

macro_rules! forward_visitor_leaf {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            #[inline]
            fn $method<E>(self, v: $ty) -> Result<Self::Value, E>
            where
                E: DeError,
            {
                let res = self.visitor.$method(v);
                if res.is_err() {
                    record_path_if_unset(self.captured_path, self.parent);
                }
                res
            }
        )*
    };
}

impl<'a, 'de, V> Visitor<'de> for TrackedVisitor<'a, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.visitor.expecting(formatter)
    }

    forward_visitor_leaf!(
        visit_bool(bool),
        visit_i8(i8),
        visit_i16(i16),
        visit_i32(i32),
        visit_i64(i64),
        visit_i128(i128),
        visit_u8(u8),
        visit_u16(u16),
        visit_u32(u32),
        visit_u64(u64),
        visit_u128(u128),
        visit_f32(f32),
        visit_f64(f64),
        visit_char(char),
        visit_str(&str),
        visit_borrowed_str(&'de str),
        visit_string(String),
        visit_bytes(&[u8]),
        visit_borrowed_bytes(&'de [u8]),
        visit_byte_buf(Vec<u8>),
    );

    #[inline]
    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        let res = self.visitor.visit_none();
        if res.is_err() {
            record_path_if_unset(self.captured_path, self.parent);
        }
        res
    }

    #[inline]
    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.visitor.visit_some(TrackedDeserializer {
            de: deserializer,
            parent,
            captured_path: captured,
        });
        if res.is_err() {
            record_path_if_unset(captured, parent);
        }
        res
    }

    #[inline]
    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        let res = self.visitor.visit_unit();
        if res.is_err() {
            record_path_if_unset(self.captured_path, self.parent);
        }
        res
    }

    #[inline]
    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.visitor.visit_newtype_struct(TrackedDeserializer {
            de: deserializer,
            parent,
            captured_path: captured,
        });
        if res.is_err() {
            record_path_if_unset(captured, parent);
        }
        res
    }

    #[inline]
    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.visitor.visit_seq(TrackedSeqAccess {
            seq,
            parent,
            captured_path: captured,
            struct_fields: self.struct_fields,
            index: 0,
        });
        if res.is_err() {
            record_path_if_unset(captured, parent);
        }
        res
    }

    #[inline]
    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.visitor.visit_map(TrackedMapAccess {
            map,
            parent,
            captured_path: captured,
            borrowed_key: None,
            owned_key: String::new(),
            has_owned_key: false,
        });
        if res.is_err() {
            record_path_if_unset(captured, parent);
        }
        res
    }

    #[inline]
    fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
    where
        A: EnumAccess<'de>,
    {
        let parent = self.parent;
        let captured = self.captured_path;
        let res = self.visitor.visit_enum(TrackedEnumAccess {
            en: data,
            parent,
            captured_path: captured,
        });
        if res.is_err() {
            record_path_if_unset(captured, parent);
        }
        res
    }
}

struct TrackedSeqAccess<'a, A> {
    seq: A,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
    struct_fields: Option<&'static [&'static str]>,
    index: usize,
}

impl<'a, 'de, A> SeqAccess<'de> for TrackedSeqAccess<'a, A>
where
    A: SeqAccess<'de>,
{
    type Error = A::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let idx = self.index;
        self.index += 1;
        let segment = match self
            .struct_fields
            .and_then(|fields| fields.get(idx).copied())
        {
            Some(field_name) => PathSegment::Field(field_name),
            None => PathSegment::Index(idx),
        };
        let node = PathNode {
            parent: self.parent,
            segment,
        };
        let res = self.seq.next_element_seed(TrackedSeed {
            seed,
            parent: Some(&node),
            captured_path: self.captured_path,
        });
        if res.is_err() {
            record_path_if_unset(self.captured_path, Some(&node));
        }
        res
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        self.seq.size_hint()
    }
}

struct TrackedMapAccess<'a, 'de, A> {
    map: A,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
    borrowed_key: Option<&'de str>,
    owned_key: String,
    has_owned_key: bool,
}

impl<'a, 'de, A> MapAccess<'de> for TrackedMapAccess<'a, 'de, A>
where
    A: MapAccess<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        self.borrowed_key = None;
        self.has_owned_key = false;
        let res = self.map.next_key_seed(KeyCaptureSeed {
            seed,
            borrowed_key: &mut self.borrowed_key,
            owned_key: &mut self.owned_key,
            has_owned_key: &mut self.has_owned_key,
        });
        if res.is_err() {
            let current_key = if let Some(borrowed) = self.borrowed_key {
                Some(borrowed)
            } else if self.has_owned_key {
                Some(self.owned_key.as_str())
            } else {
                None
            };
            if let Some(key) = current_key {
                let node = PathNode {
                    parent: self.parent,
                    segment: PathSegment::Field(key),
                };
                record_path_if_unset(self.captured_path, Some(&node));
            } else {
                record_path_if_unset(self.captured_path, self.parent);
            }
        }
        res
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let current_key = if let Some(borrowed) = self.borrowed_key {
            Some(borrowed)
        } else if self.has_owned_key {
            Some(self.owned_key.as_str())
        } else {
            None
        };

        if let Some(key) = current_key {
            let node = PathNode {
                parent: self.parent,
                segment: PathSegment::Field(key),
            };
            let res = self.map.next_value_seed(TrackedSeed {
                seed,
                parent: Some(&node),
                captured_path: self.captured_path,
            });
            if res.is_err() {
                record_path_if_unset(self.captured_path, Some(&node));
            }
            res
        } else {
            let res = self.map.next_value_seed(TrackedSeed {
                seed,
                parent: self.parent,
                captured_path: self.captured_path,
            });
            if res.is_err() {
                record_path_if_unset(self.captured_path, self.parent);
            }
            res
        }
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        self.map.size_hint()
    }
}

struct TrackedEnumAccess<'a, A> {
    en: A,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
}

impl<'a, 'de, A> EnumAccess<'de> for TrackedEnumAccess<'a, A>
where
    A: EnumAccess<'de>,
{
    type Error = A::Error;
    type Variant = TrackedVariantAccess<'a, 'de, A::Variant>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let mut borrowed_variant = None;
        let mut owned_variant = String::new();
        let mut has_owned_variant = false;
        let res = self.en.variant_seed(KeyCaptureSeed {
            seed,
            borrowed_key: &mut borrowed_variant,
            owned_key: &mut owned_variant,
            has_owned_key: &mut has_owned_variant,
        });
        match res {
            Ok((val, variant)) => {
                let variant_name = if let Some(b) = borrowed_variant {
                    Some(Cow::Borrowed(b))
                } else if has_owned_variant {
                    Some(Cow::Owned(owned_variant))
                } else {
                    None
                };
                Ok((
                    val,
                    TrackedVariantAccess {
                        variant,
                        parent: self.parent,
                        captured_path: self.captured_path,
                        variant_name,
                    },
                ))
            }
            Err(err) => {
                record_path_if_unset(self.captured_path, self.parent);
                Err(err)
            }
        }
    }
}

struct TrackedVariantAccess<'a, 'de, V> {
    variant: V,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
    variant_name: Option<Cow<'de, str>>,
}

impl<'a, 'de, V> VariantAccess<'de> for TrackedVariantAccess<'a, 'de, V>
where
    V: VariantAccess<'de>,
{
    type Error = V::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        let res = self.variant.unit_variant();
        if res.is_err() {
            record_path_if_unset(self.captured_path, self.parent);
        }
        res
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        if let Some(ref name) = self.variant_name {
            let node = PathNode {
                parent: self.parent,
                segment: PathSegment::Field(name),
            };
            let res = self.variant.newtype_variant_seed(TrackedSeed {
                seed,
                parent: Some(&node),
                captured_path: self.captured_path,
            });
            if res.is_err() {
                record_path_if_unset(self.captured_path, Some(&node));
            }
            res
        } else {
            self.variant.newtype_variant_seed(TrackedSeed {
                seed,
                parent: self.parent,
                captured_path: self.captured_path,
            })
        }
    }

    fn tuple_variant<Vi>(self, len: usize, visitor: Vi) -> Result<Vi::Value, Self::Error>
    where
        Vi: Visitor<'de>,
    {
        if let Some(ref name) = self.variant_name {
            let node = PathNode {
                parent: self.parent,
                segment: PathSegment::Field(name),
            };
            let res = self.variant.tuple_variant(
                len,
                TrackedVisitor {
                    visitor,
                    parent: Some(&node),
                    captured_path: self.captured_path,
                    struct_fields: None,
                },
            );
            if res.is_err() {
                record_path_if_unset(self.captured_path, Some(&node));
            }
            res
        } else {
            self.variant.tuple_variant(
                len,
                TrackedVisitor {
                    visitor,
                    parent: self.parent,
                    captured_path: self.captured_path,
                    struct_fields: None,
                },
            )
        }
    }

    fn struct_variant<Vi>(
        self,
        fields: &'static [&'static str],
        visitor: Vi,
    ) -> Result<Vi::Value, Self::Error>
    where
        Vi: Visitor<'de>,
    {
        if let Some(ref name) = self.variant_name {
            let node = PathNode {
                parent: self.parent,
                segment: PathSegment::Field(name),
            };
            let res = self.variant.struct_variant(
                fields,
                TrackedVisitor {
                    visitor,
                    parent: Some(&node),
                    captured_path: self.captured_path,
                    struct_fields: Some(fields),
                },
            );
            if res.is_err() {
                record_path_if_unset(self.captured_path, Some(&node));
            }
            res
        } else {
            self.variant.struct_variant(
                fields,
                TrackedVisitor {
                    visitor,
                    parent: self.parent,
                    captured_path: self.captured_path,
                    struct_fields: Some(fields),
                },
            )
        }
    }
}

struct TrackedSeed<'a, S> {
    seed: S,
    parent: Option<&'a PathNode<'a>>,
    captured_path: &'a mut Option<String>,
}

impl<'a, 'de, S> DeserializeSeed<'de> for TrackedSeed<'a, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    #[inline]
    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.seed.deserialize(TrackedDeserializer {
            de: deserializer,
            parent: self.parent,
            captured_path: self.captured_path,
        })
    }
}

struct KeyCaptureSeed<'a, 'de, S> {
    seed: S,
    borrowed_key: &'a mut Option<&'de str>,
    owned_key: &'a mut String,
    has_owned_key: &'a mut bool,
}

impl<'a, 'de, S> DeserializeSeed<'de> for KeyCaptureSeed<'a, 'de, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    #[inline]
    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.seed.deserialize(KeyCaptureDeserializer {
            de: deserializer,
            borrowed_key: self.borrowed_key,
            owned_key: self.owned_key,
            has_owned_key: self.has_owned_key,
        })
    }
}

struct KeyCaptureDeserializer<'a, 'de, D> {
    de: D,
    borrowed_key: &'a mut Option<&'de str>,
    owned_key: &'a mut String,
    has_owned_key: &'a mut bool,
}

macro_rules! forward_key_capture {
    ($($method:ident),* $(,)?) => {
        $(
            #[inline]
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.de.$method(KeyCaptureVisitor {
                    visitor,
                    borrowed_key: self.borrowed_key,
                    owned_key: self.owned_key,
                    has_owned_key: self.has_owned_key,
                })
            }
        )*
    };
}

impl<'a, 'de, D> Deserializer<'de> for KeyCaptureDeserializer<'a, 'de, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    forward_key_capture!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    #[inline]
    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_unit_struct(name, visitor)
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_newtype_struct(
            name,
            KeyCaptureVisitor {
                visitor,
                borrowed_key: self.borrowed_key,
                owned_key: self.owned_key,
                has_owned_key: self.has_owned_key,
            },
        )
    }

    #[inline]
    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_tuple(len, visitor)
    }

    #[inline]
    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_tuple_struct(name, len, visitor)
    }

    #[inline]
    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_struct(name, fields, visitor)
    }

    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.de.deserialize_enum(
            name,
            variants,
            KeyCaptureVisitor {
                visitor,
                borrowed_key: self.borrowed_key,
                owned_key: self.owned_key,
                has_owned_key: self.has_owned_key,
            },
        )
    }

    #[inline]
    fn is_human_readable(&self) -> bool {
        self.de.is_human_readable()
    }
}

// An enum map key is decoded through its variant seed, not visit_str on the key itself.
impl<'de, A: EnumAccess<'de>> EnumAccess<'de> for KeyCaptureDeserializer<'_, 'de, A> {
    type Error = A::Error;
    type Variant = A::Variant;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        self.de.variant_seed(KeyCaptureSeed {
            seed,
            borrowed_key: self.borrowed_key,
            owned_key: self.owned_key,
            has_owned_key: self.has_owned_key,
        })
    }
}

struct KeyCaptureVisitor<'a, 'de, V> {
    visitor: V,
    borrowed_key: &'a mut Option<&'de str>,
    owned_key: &'a mut String,
    has_owned_key: &'a mut bool,
}

impl<'a, 'de, V> KeyCaptureVisitor<'a, 'de, V> {
    fn set_owned(&mut self, text: impl std::fmt::Display) {
        self.owned_key.clear();
        let _ = write!(self.owned_key, "{text}");
        *self.has_owned_key = true;
    }
}

macro_rules! capture_scalar_key {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            #[inline]
            fn $method<E: DeError>(mut self, v: $ty) -> Result<Self::Value, E> {
                self.set_owned(v);
                self.visitor.$method(v)
            }
        )*
    };
}

impl<'a, 'de, V> Visitor<'de> for KeyCaptureVisitor<'a, 'de, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.visitor.expecting(formatter)
    }

    #[inline]
    fn visit_borrowed_str<E: DeError>(self, v: &'de str) -> Result<Self::Value, E> {
        *self.borrowed_key = Some(v);
        self.visitor.visit_borrowed_str(v)
    }

    #[inline]
    fn visit_str<E: DeError>(mut self, v: &str) -> Result<Self::Value, E> {
        self.set_owned(v);
        self.visitor.visit_str(v)
    }

    #[inline]
    fn visit_string<E: DeError>(mut self, v: String) -> Result<Self::Value, E> {
        self.set_owned(&v);
        self.visitor.visit_string(v)
    }

    #[inline]
    fn visit_borrowed_bytes<E: DeError>(self, v: &'de [u8]) -> Result<Self::Value, E> {
        if let Ok(s) = std::str::from_utf8(v) {
            *self.borrowed_key = Some(s);
        }
        self.visitor.visit_borrowed_bytes(v)
    }

    #[inline]
    fn visit_bytes<E: DeError>(mut self, v: &[u8]) -> Result<Self::Value, E> {
        if let Ok(s) = std::str::from_utf8(v) {
            self.set_owned(s);
        }
        self.visitor.visit_bytes(v)
    }

    #[inline]
    fn visit_byte_buf<E: DeError>(mut self, v: Vec<u8>) -> Result<Self::Value, E> {
        if let Ok(s) = std::str::from_utf8(&v) {
            self.set_owned(s);
        }
        self.visitor.visit_byte_buf(v)
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_enum(KeyCaptureDeserializer {
            de: data,
            borrowed_key: self.borrowed_key,
            owned_key: self.owned_key,
            has_owned_key: self.has_owned_key,
        })
    }

    capture_scalar_key!(
        visit_bool(bool),
        visit_char(char),
        visit_i8(i8),
        visit_i16(i16),
        visit_i32(i32),
        visit_i64(i64),
        visit_i128(i128),
        visit_u8(u8),
        visit_u16(u16),
        visit_u32(u32),
        visit_u64(u64),
        visit_u128(u128),
        visit_f32(f32),
        visit_f64(f64),
    );

    #[inline]
    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.visitor.visit_some(KeyCaptureDeserializer {
            de: deserializer,
            borrowed_key: self.borrowed_key,
            owned_key: self.owned_key,
            has_owned_key: self.has_owned_key,
        })
    }

    #[inline]
    fn visit_none<E: DeError>(self) -> Result<Self::Value, E> {
        self.visitor.visit_none()
    }

    #[inline]
    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.visitor.visit_newtype_struct(KeyCaptureDeserializer {
            de: deserializer,
            borrowed_key: self.borrowed_key,
            owned_key: self.owned_key,
            has_owned_key: self.has_owned_key,
        })
    }
}

/// Deserializes JSON bytes into `T`, preserving field paths in any `serde_json::Error`.
pub(crate) fn from_json_slice_with_path<'de, T>(slice: &'de [u8]) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    let mut de = serde_json::Deserializer::from_slice(slice);
    let value = deserialize_tracked(&mut de, |err, path| {
        // A custom serde_json error always has the Data category. Preserve parser
        // errors verbatim so callers can still distinguish syntax errors from EOF.
        if err.is_data() {
            attach_field_path(err, path)
        } else {
            err
        }
    })?;
    de.end()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    struct Order {
        id: u32,
        user: OrderUser,
        items: Vec<OrderItem>,
    }

    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    struct OrderUser {
        age: u8,
    }

    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    struct OrderItem {
        quantity: u32,
    }

    #[test]
    fn reports_top_level_and_nested_json_field_paths() {
        let err =
            from_json_slice_with_path::<Order>(br#"{"id":"not_u32","user":{"age":20},"items":[]}"#)
                .unwrap_err();
        assert!(
            err.to_string().contains("field `id`:"),
            "unexpected error: {err}"
        );

        let err =
            from_json_slice_with_path::<Order>(br#"{"id":1,"user":{"age":"twenties"},"items":[]}"#)
                .unwrap_err();
        assert!(
            err.to_string().contains("field `user.age`:"),
            "unexpected error: {err}"
        );

        let err = from_json_slice_with_path::<Order>(
            br#"{"id":1,"user":{"age":20},"items":[{"quantity":2},{"quantity":"bad"}]}"#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("field `items[1].quantity`:"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn distinguishes_literal_keys_from_fields_and_indices() {
        use std::collections::BTreeMap;

        type Map = BTreeMap<String, u32>;
        for (key, path) in [
            ("user.age", r#"["user.age"]"#),
            ("items[0]", r#"["items[0]"]"#),
            ("", r#"[""]"#),
            ("a\"b\\c", r#"["a\"b\\c"]"#),
            ("a\nb", r#"["a\nb"]"#),
            ("\0", r#"["\u0000"]"#),
            ("行\u{2028}名", r#"["行\u2028名"]"#),
            ("a`b", r#"["a\u0060b"]"#),
            ("normal-key", "normal-key"),
        ] {
            let json = serde_json::json!({ (key): false }).to_string();
            let err = from_json_slice_with_path::<Map>(json.as_bytes()).expect_err("invalid value");
            let expected = format!("field `{path}`:");
            assert!(err.to_string().starts_with(&expected), "{err}");
            let err = crate::serde::from_str_map::<_, Map, _, _>([(key, "bad")])
                .expect_err("invalid value");
            assert!(err.to_string().starts_with(&expected), "{err}");
        }

        type Nested = BTreeMap<String, Vec<BTreeMap<String, OrderItem>>>;
        let err =
            from_json_slice_with_path::<Nested>(br#"{"orders":[{"item.id":{"quantity":false}}]}"#)
                .expect_err("invalid quantity");
        assert!(
            err.to_string()
                .starts_with(r#"field `orders[0]["item.id"].quantity`:"#),
            "{err}"
        );
    }

    #[test]
    fn preserves_enum_and_large_integer_map_keys() {
        use std::collections::BTreeMap;

        #[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
        enum Key {
            Primary,
        }

        let map = from_json_slice_with_path::<BTreeMap<Key, u8>>(br#"{"Primary":3}"#).unwrap();
        assert_eq!(map[&Key::Primary], 3);
        let err =
            from_json_slice_with_path::<BTreeMap<Key, u8>>(br#"{"Primary":false}"#).unwrap_err();
        assert!(err.to_string().contains("field `Primary`"), "{err}");
        let map = from_json_slice_with_path::<BTreeMap<u128, u8>>(br#"{"18446744073709551616":7}"#)
            .unwrap();
        assert_eq!(map[&(1_u128 << 64)], 7);
        let err =
            from_json_slice_with_path::<BTreeMap<i128, u8>>(br#"{"-18446744073709551616":false}"#)
                .unwrap_err();
        assert!(
            err.to_string().contains("field `-18446744073709551616`"),
            "{err}"
        );
    }

    #[test]
    fn tracks_variant_payloads_and_escaped_keys() {
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        enum Change {
            Add(OrderItem),
            #[serde(rename = "item.add")]
            AddNamed(OrderItem),
            Move(u32, u32),
            Update {
                quantity: Option<u32>,
            },
        }

        for (json, path) in [
            (r#"[{"Add":{"quantity":false}}]"#, "[0].Add.quantity"),
            (
                r#"[{"item.add":{"quantity":false}}]"#,
                r#"[0]["item.add"].quantity"#,
            ),
            (r#"[{"Move":[1,false]}]"#, "[0].Move[1]"),
            (
                r#"[{"Upda\u0074e":{"quanti\u0074y":false}}]"#,
                "[0].Update.quantity",
            ),
        ] {
            let err = from_json_slice_with_path::<Vec<Change>>(json.as_bytes()).unwrap_err();
            assert!(
                err.to_string().starts_with(&format!("field `{path}`:")),
                "{err}"
            );
        }
    }

    #[test]
    fn preserves_json_error_category_and_position_within_fields() {
        for json in [r#"{"age":"bad"}"#, r#"{"age":}"#, "{\n  \"age\":"] {
            let original = serde_json::from_str::<OrderUser>(json).unwrap_err();
            let tracked = from_json_slice_with_path::<OrderUser>(json.as_bytes()).unwrap_err();
            assert_eq!(tracked.classify(), original.classify(), "{json}");
            assert_eq!(tracked.line(), original.line(), "{json}");
            assert_eq!(tracked.column(), original.column(), "{json}");
            if original.is_data() {
                assert!(tracked.to_string().starts_with("field `age`:"), "{tracked}");
            } else {
                assert_eq!(tracked.to_string(), original.to_string());
            }
        }
    }

    #[test]
    fn forwards_floating_point_keys_in_json_and_string_maps() {
        use std::collections::BTreeMap;

        #[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
        #[serde(from = "f64")]
        struct Key(u64);

        impl From<f64> for Key {
            fn from(value: f64) -> Self {
                Self(value.to_bits())
            }
        }

        type Map = BTreeMap<Key, u8>;
        let json = from_json_slice_with_path::<Map>(br#"{"1.5":7}"#).unwrap();
        let form: Map = crate::serde::from_str_map([("1.5", "7")]).unwrap();
        assert_eq!(json[&Key::from(1.5)], 7);
        assert_eq!(form, json);
        let err = from_json_slice_with_path::<Map>(br#"{"1.5":false}"#).unwrap_err();
        assert!(err.to_string().contains(r#"field `["1.5"]`"#), "{err}");
    }

    #[test]
    fn syntax_error_at_root_keeps_original_message() {
        let err = from_json_slice_with_path::<Order>(br#"not json"#).unwrap_err();
        assert!(!err.to_string().starts_with("field `"), "unexpected: {err}");
    }
}
