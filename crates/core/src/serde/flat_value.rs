use std::borrow::Cow;

use serde::de::value::{Error as ValError, SeqDeserializer};
use serde::de::{Deserializer, Error as DeError, IntoDeserializer, Visitor};
use serde::forward_to_deserialize_any;

use super::{CowValue, ValueEnumAccess};

macro_rules! forward_url_query_parsed_value {
    ($($ty:ident => $method:ident,)*) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
                where V: Visitor<'de>
            {
                if let Some(item) = self.0.into_iter().next() {
                    match item.0.parse::<$ty>() {
                        Ok(val) => val.into_deserializer().$method(visitor),
                        Err(e) => Err(DeError::custom(e))
                    }
                } else {
                    Err(DeError::custom("expected vec not empty"))
                }
            }
        )*
    }
}

fn looks_like_list(value: &CowValue<'_>, allow_empty: bool) -> bool {
    let raw = value.0.as_ref().trim();
    let Some(inner) = raw.strip_prefix('[').and_then(|raw| raw.strip_suffix(']')) else {
        return false;
    };
    let inner = inner.trim();
    if inner.is_empty() {
        // A typed sequence can unambiguously request an empty list. Keep
        // deserialize_any's existing treatment of a literal `[]` as a string.
        return allow_empty;
    }
    if inner.contains(',') || inner.contains('"') || inner.contains('\'') {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(inner).is_ok()
}

pub(super) struct FlatValue<'de>(pub(super) Vec<CowValue<'de>>);
impl<'de> IntoDeserializer<'de> for FlatValue<'de> {
    type Deserializer = Self;

    #[inline]
    fn into_deserializer(self) -> Self::Deserializer {
        self
    }
}

impl<'de> Deserializer<'de> for FlatValue<'de> {
    type Error = ValError;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let use_seq = match self.0.len() {
            0 => false,
            1 => self
                .0
                .first()
                .is_some_and(|value| looks_like_list(value, false)),
            _ => true,
        };
        if use_seq {
            return self.deserialize_seq(visitor);
        }
        if let Some(item) = self.0.into_iter().next() {
            item.deserialize_any(visitor)
        } else {
            Err(DeError::custom("expected url query not empty"))
        }
    }

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.0.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    #[inline]
    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if let Some(item) = self.0.into_iter().next() {
            item.deserialize_str(visitor)
        } else {
            Err(DeError::custom("expected url query not empty"))
        }
    }

    #[inline]
    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if let Some(item) = self.0.into_iter().next() {
            item.deserialize_string(visitor)
        } else {
            Err(DeError::custom("expected url query not empty"))
        }
    }

    #[inline]
    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if let Some(item) = self.0.into_iter().next() {
            visitor.visit_enum(ValueEnumAccess(item.0))
        } else {
            Err(DeError::custom("expected vec not empty"))
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    #[inline]
    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }
    #[inline]
    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }
    #[inline]
    fn deserialize_seq<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut items = std::mem::take(&mut self.0);
        let single_mode = if items.len() == 1 {
            items
                .first()
                .is_some_and(|value| looks_like_list(value, true))
        } else {
            false
        };
        if single_mode {
            let parser = FlatParser::new(items.remove(0).0);
            visitor.visit_seq(SeqDeserializer::new(parser.into_iter()))
        } else {
            visitor.visit_seq(SeqDeserializer::new(items.into_iter()))
        }
    }

    forward_to_deserialize_any! {
        char
        unit
        bytes
        byte_buf
        unit_struct
        struct
        identifier
        ignored_any
        map
    }

    forward_url_query_parsed_value! {
        bool => deserialize_bool,
        u8 => deserialize_u8,
        u16 => deserialize_u16,
        u32 => deserialize_u32,
        u64 => deserialize_u64,
        u128 => deserialize_u128,
        i8 => deserialize_i8,
        i16 => deserialize_i16,
        i32 => deserialize_i32,
        i64 => deserialize_i64,
        i128 => deserialize_i128,
        f32 => deserialize_f32,
        f64 => deserialize_f64,
    }
}

struct FlatParser<'de> {
    input: Cow<'de, str>,
    start: usize,
}
impl<'de> FlatParser<'de> {
    fn new(input: Cow<'de, str>) -> Self {
        // `looks_like_list` only checks the *trimmed* value, so the raw input may
        // have leading whitespace (or otherwise not start with `[`). Locate the
        // opening `[` instead of assuming it is byte 0 — a hardcoded `start = 1`
        // would otherwise scan from the wrong offset (or land inside a multi-byte
        // char and silently yield nothing).
        let start = input.find('[').map_or(0, |index| index + 1);
        Self { input, start }
    }
}
fn unescape_flat_item(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

impl<'de> FlatParser<'de> {
    fn slice_or_unescape(&self, start: usize, end: usize, trim_end: bool) -> Option<Cow<'de, str>> {
        let raw = self.input.get(start..end)?;
        let raw = if trim_end { raw.trim_end() } else { raw };
        if raw.contains('\\') {
            return Some(Cow::Owned(unescape_flat_item(raw)));
        }
        match &self.input {
            Cow::Borrowed(borrowed) => {
                let slice = borrowed.get(start..end)?;
                Some(Cow::Borrowed(if trim_end {
                    slice.trim_end()
                } else {
                    slice
                }))
            }
            Cow::Owned(_) => Some(Cow::Owned(raw.to_owned())),
        }
    }
}

impl<'de> Iterator for FlatParser<'de> {
    type Item = CowValue<'de>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut quote = None;
        let mut in_escape = false;
        let base_start = self.start;
        let mut item_start = None;
        let rest = self.input.get(base_start..)?;
        for (offset, c) in rest.char_indices() {
            let current = base_start + offset;
            if in_escape {
                in_escape = false;
                continue;
            }
            if let Some(delimiter) = quote {
                if c == '\\' {
                    in_escape = true;
                } else if c == delimiter {
                    let item = self.slice_or_unescape(item_start?, current, false)?;
                    // Resume at the separator rather than skipping an assumed
                    // one-byte separator after the closing quote.
                    self.start = current + c.len_utf8();
                    return Some(CowValue(item));
                }
                continue;
            }
            if item_start.is_none() {
                if c.is_whitespace() || c == ',' {
                    continue;
                }
                if c == ']' {
                    self.start = current + c.len_utf8();
                    return None;
                }
                if matches!(c, '"' | '\'') {
                    quote = Some(c);
                    item_start = Some(current + c.len_utf8());
                    continue;
                }
                item_start = Some(current);
            }
            if matches!(c, ',' | ']') {
                let item = self.slice_or_unescape(item_start?, current, true)?;
                self.start = current + c.len_utf8();
                return Some(CowValue(item));
            }
            in_escape = c == '\\';
        }
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_flat_parser_1() {
        let parser = super::FlatParser::new("[1,2, 3]".into());
        let mut iter = parser.into_iter();
        assert_eq!(iter.next().unwrap().0, "1");
        assert_eq!(iter.next().unwrap().0, "2");
        assert_eq!(iter.next().unwrap().0, "3");
        assert!(iter.next().is_none());
    }
    #[test]
    fn test_flat_parser_2() {
        let parser = super::FlatParser::new(r#"['3',  '2',"11","1,2"]"#.into());
        let mut iter = parser.into_iter();
        assert_eq!(iter.next().unwrap().0, "3");
        assert_eq!(iter.next().unwrap().0, "2");
        assert_eq!(iter.next().unwrap().0, "11");
        assert_eq!(iter.next().unwrap().0, "1,2");
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_flat_parser_utf8() {
        let parser = super::FlatParser::new("[\"\u{4E2D}\u{6587}\",\"\u{1F600}\"]".into());
        let mut iter = parser.into_iter();
        assert_eq!(iter.next().unwrap().0, "\u{4E2D}\u{6587}");
        assert_eq!(iter.next().unwrap().0, "\u{1F600}");
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_flat_parser_leading_whitespace() {
        // A list value may arrive with leading whitespace; the parser must locate
        // the `[` rather than assume it is byte 0.
        let parser = super::FlatParser::new("  [1,2,3]".into());
        let mut iter = parser.into_iter();
        assert_eq!(iter.next().unwrap().0, "1");
        assert_eq!(iter.next().unwrap().0, "2");
        assert_eq!(iter.next().unwrap().0, "3");
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_flat_parser_unescapes_backslash_sequences() {
        let parser = super::FlatParser::new(r#"["a\"b", 'c\'d', "e\\f", g\,h]"#.into());
        let items: Vec<_> = parser.map(|v| v.0.into_owned()).collect();
        assert_eq!(items, vec![r#"a"b"#, "c'd", r#"e\f"#, "g,h"]);
    }
}
