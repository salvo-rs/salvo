use std::borrow::Cow;

use serde::de::value::{Error as ValError, SeqDeserializer};
use serde::de::{Deserializer, Error as DeError, IntoDeserializer, Visitor};
use serde::forward_to_deserialize_any;

use super::{CowValue, ValueEnumAccess};

enum HeaderCommaSplit<B, O> {
    Borrowed(B),
    Owned(O),
}

impl<T, B, O> Iterator for HeaderCommaSplit<B, O>
where
    B: Iterator<Item = T>,
    O: Iterator<Item = T>,
{
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Borrowed(iter) => iter.next(),
            Self::Owned(iter) => iter.next(),
        }
    }
}

macro_rules! forward_vec_parsed_value {
    ($($ty:ident => $method:ident,)*) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
                where V: Visitor<'de>
            {
                if let Some(item) = self.values.into_iter().next() {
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

pub(super) struct VecValue<I> {
    values: I,
    split_header_commas: bool,
}

impl<I> VecValue<I> {
    pub(super) fn new(values: I) -> Self {
        Self {
            values,
            split_header_commas: false,
        }
    }

    pub(super) fn header(values: I) -> Self {
        Self {
            values,
            split_header_commas: true,
        }
    }
}
impl<'de, I> IntoDeserializer<'de> for VecValue<I>
where
    I: Iterator<Item = CowValue<'de>>,
{
    type Deserializer = Self;

    #[inline]
    fn into_deserializer(self) -> Self::Deserializer {
        self
    }
}

impl<'de, I> Deserializer<'de> for VecValue<I>
where
    I: IntoIterator<Item = CowValue<'de>>,
{
    type Error = ValError;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut iter = self.values.into_iter();
        let Some(first) = iter.next() else {
            return Err(DeError::custom("expected vec not empty"));
        };
        if let Some(second) = iter.next() {
            let mut items = Vec::with_capacity(2);
            items.push(first);
            items.push(second);
            items.extend(iter);
            return visitor.visit_seq(SeqDeserializer::new(items.into_iter()));
        }
        first.deserialize_any(visitor)
    }

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut iter = self.values.into_iter();
        let Some(first) = iter.next() else {
            return visitor.visit_none();
        };
        let mut items = Vec::with_capacity(2);
        items.push(first);
        items.extend(iter);
        visitor.visit_some(VecValue {
            values: items.into_iter(),
            split_header_commas: self.split_header_commas,
        })
    }

    #[inline]
    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if let Some(item) = self.values.into_iter().next() {
            item.deserialize_str(visitor)
        } else {
            Err(DeError::custom("expected vec not empty"))
        }
    }

    #[inline]
    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if let Some(item) = self.values.into_iter().next() {
            item.deserialize_string(visitor)
        } else {
            Err(DeError::custom("expected vec not empty"))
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
        if let Some(item) = self.values.into_iter().next() {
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
    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.split_header_commas {
            // Split only when serde requests a sequence. Scalar strings, custom
            // string deserializers and enums must retain commas in their values.
            let values = self.values.into_iter().flat_map(|value| match value.0 {
                Cow::Borrowed(value) => HeaderCommaSplit::Borrowed(
                    value
                        .split(',')
                        .map(|item| CowValue(Cow::Borrowed(item.trim_matches([' ', '\t'])))),
                ),
                Cow::Owned(value) => HeaderCommaSplit::Owned(
                    value
                        .split(',')
                        .map(|item| CowValue(Cow::Owned(item.trim_matches([' ', '\t']).to_owned())))
                        .collect::<Vec<_>>()
                        .into_iter(),
                ),
            });
            visitor.visit_seq(SeqDeserializer::new(values))
        } else {
            visitor.visit_seq(SeqDeserializer::new(self.values.into_iter()))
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

    forward_vec_parsed_value! {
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
