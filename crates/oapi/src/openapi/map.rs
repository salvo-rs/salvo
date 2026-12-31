//! Ordered map containers and explicit output ordering for OpenAPI documents.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::{self, Debug, Formatter};
use std::hash::Hash;
use std::ops::{Index, IndexMut};

use indexmap::IndexMap;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

/// Controls key ordering when serializing OpenAPI map containers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MapOrder {
    /// Sort keys deterministically (`Ord` order for typed maps, lexicographical for JSON objects).
    #[default]
    Sorted,
    /// Preserve insertion order.
    Preserve,
}

/// Output ordering configuration for [`OpenApi`](crate::OpenApi) serialization.
///
/// Public map containers ([`PathMap`] and [`PropMap`]) unconditionally retain insertion order in
/// memory regardless of Cargo feature unification, while `OutputOrder` selects whether serialized
/// JSON/YAML output sorts keys or preserves insertion order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OutputOrder {
    /// Key ordering applied to [`PathMap`]s (`paths` and `webhooks`).
    pub path_order: MapOrder,
    /// Key ordering applied to [`PropMap`]s and nested JSON object values.
    pub prop_order: MapOrder,
}

impl OutputOrder {
    /// Create a new [`OutputOrder`] with explicit path and property orders.
    #[must_use]
    pub const fn new(path_order: MapOrder, prop_order: MapOrder) -> Self {
        Self {
            path_order,
            prop_order,
        }
    }

    /// Sort both paths/webhooks and properties deterministically.
    #[must_use]
    pub const fn sorted() -> Self {
        Self::new(MapOrder::Sorted, MapOrder::Sorted)
    }

    /// Preserve insertion order for both paths/webhooks and properties.
    #[must_use]
    pub const fn preserve() -> Self {
        Self::new(MapOrder::Preserve, MapOrder::Preserve)
    }

    /// Return a copy with `path_order` updated.
    #[must_use]
    pub const fn path_order(mut self, path_order: MapOrder) -> Self {
        self.path_order = path_order;
        self
    }

    /// Return a copy with `prop_order` updated.
    #[must_use]
    pub const fn prop_order(mut self, prop_order: MapOrder) -> Self {
        self.prop_order = prop_order;
        self
    }
}

/// Wrapper around [`OutputOrder`] stored on [`OpenApi`](crate::OpenApi) that does not participate
/// in structural document equality (matching other non-serialized document configuration).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DocOutputOrder(pub(crate) OutputOrder);

impl PartialEq for DocOutputOrder {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DocOutputOrder {}

#[derive(Clone, Copy, Debug)]
enum ScopedOrder {
    Unset,
    Document(OutputOrder),
    Explicit(OutputOrder),
}

thread_local! {
    static ACTIVE_OUTPUT_ORDER: Cell<ScopedOrder> = const { Cell::new(ScopedOrder::Unset) };
}

struct OrderGuard {
    previous: ScopedOrder,
}

impl Drop for OrderGuard {
    fn drop(&mut self) {
        ACTIVE_OUTPUT_ORDER.with(|cell| cell.set(self.previous));
    }
}

#[inline]
pub(crate) fn current_output_order() -> OutputOrder {
    ACTIVE_OUTPUT_ORDER.with(|cell| match cell.get() {
        ScopedOrder::Unset => OutputOrder::default(),
        ScopedOrder::Document(order) | ScopedOrder::Explicit(order) => order,
    })
}

/// Run `f` with an explicit [`OutputOrder`] applied to all [`PathMap`], [`PropMap`], and
/// [`OpenApi`](crate::OpenApi) serializations on the current thread.
pub fn with_output_order<R>(order: OutputOrder, f: impl FnOnce() -> R) -> R {
    let previous = ACTIVE_OUTPUT_ORDER.with(|cell| {
        let prev = cell.get();
        cell.set(ScopedOrder::Explicit(order));
        prev
    });
    let _guard = OrderGuard { previous };
    f()
}

pub(crate) fn with_document_output_order<R>(order: OutputOrder, f: impl FnOnce() -> R) -> R {
    let previous = ACTIVE_OUTPUT_ORDER.with(|cell| {
        let prev = cell.get();
        if !matches!(prev, ScopedOrder::Explicit(_)) {
            cell.set(ScopedOrder::Document(order));
        }
        prev
    });
    let _guard = OrderGuard { previous };
    f()
}

pub(crate) struct OrderedJsonValue<'a>(pub(crate) &'a serde_json::Value);

impl Serialize for OrderedJsonValue<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match current_output_order().prop_order {
            MapOrder::Preserve => self.0.serialize(serializer),
            MapOrder::Sorted => serialize_sorted_json_value(self.0, serializer),
        }
    }
}

fn serialize_sorted_json_value<S>(
    value: &serde_json::Value,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => value.serialize(serializer),
        serde_json::Value::Array(items) => {
            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items {
                seq.serialize_element(&OrderedJsonValue(item))?;
            }
            seq.end()
        }
        serde_json::Value::Object(obj) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = obj.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut map = serializer.serialize_map(Some(entries.len()))?;
            for (k, v) in entries {
                map.serialize_entry(k, &OrderedJsonValue(v))?;
            }
            map.end()
        }
    }
}

pub(crate) fn serialize_json_map<S>(
    map: &PropMap<String, serde_json::Value>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let order = current_output_order().prop_order;
    let mut ser_map = serializer.serialize_map(Some(map.len()))?;
    match order {
        MapOrder::Preserve => {
            for (k, v) in map {
                ser_map.serialize_entry(k, &OrderedJsonValue(v))?;
            }
        }
        MapOrder::Sorted => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            for (k, v) in entries {
                ser_map.serialize_entry(k, &OrderedJsonValue(v))?;
            }
        }
    }
    ser_map.end()
}

#[allow(clippy::ref_option)]
pub(crate) fn serialize_opt_json_value<S>(
    value: &Option<serde_json::Value>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(v) => OrderedJsonValue(v).serialize(serializer),
        None => serializer.serialize_none(),
    }
}

pub(crate) fn serialize_vec_json_value<S>(
    values: &[serde_json::Value],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut seq = serializer.serialize_seq(Some(values.len()))?;
    for v in values {
        seq.serialize_element(&OrderedJsonValue(v))?;
    }
    seq.end()
}

#[allow(clippy::ref_option)]
pub(crate) fn serialize_opt_vec_json_value<S>(
    values: &Option<Vec<serde_json::Value>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match values {
        Some(list) => serialize_vec_json_value(list, serializer),
        None => serializer.serialize_none(),
    }
}

macro_rules! define_ordered_map {
    (
        $(#[$meta:meta])*
        pub struct $Name:ident, $order_field:ident
    ) => {
        $(#[$meta])*
        pub struct $Name<K, V>(IndexMap<K, V>);

        impl<K, V> $Name<K, V> {
            /// Create an empty map.
            #[inline]
            #[must_use]
            pub fn new() -> Self {
                Self(IndexMap::new())
            }

            /// Create an empty map with pre-allocated capacity for `n` entries.
            #[inline]
            #[must_use]
            pub fn with_capacity(n: usize) -> Self {
                Self(IndexMap::with_capacity(n))
            }

            /// Return the number of entries in the map.
            #[inline]
            #[must_use]
            pub fn len(&self) -> usize {
                self.0.len()
            }

            /// Return `true` if the map contains no entries.
            #[inline]
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }

            /// Remove all entries from the map.
            #[inline]
            pub fn clear(&mut self) {
                self.0.clear();
            }

            /// Return an iterator over the keys in insertion order.
            #[inline]
            pub fn keys(&self) -> indexmap::map::Keys<'_, K, V> {
                self.0.keys()
            }

            /// Return an iterator over the values in insertion order.
            #[inline]
            pub fn values(&self) -> indexmap::map::Values<'_, K, V> {
                self.0.values()
            }

            /// Return a mutable iterator over the values in insertion order.
            #[inline]
            pub fn values_mut(&mut self) -> indexmap::map::ValuesMut<'_, K, V> {
                self.0.values_mut()
            }

            /// Return an iterator over key-value pairs in insertion order.
            #[inline]
            pub fn iter(&self) -> indexmap::map::Iter<'_, K, V> {
                self.0.iter()
            }

            /// Return a mutable iterator over key-value pairs in insertion order.
            #[inline]
            pub fn iter_mut(&mut self) -> indexmap::map::IterMut<'_, K, V> {
                self.0.iter_mut()
            }

            /// Retain only the elements specified by the predicate, preserving insertion order.
            #[inline]
            pub fn retain<F>(&mut self, keep: F)
            where
                F: FnMut(&K, &mut V) -> bool,
            {
                self.0.retain(keep);
            }
        }

        impl<K, V> $Name<K, V>
        where
            K: Hash + Eq,
        {
            /// Insert a key-value pair into the map.
            ///
            /// If an equivalent key already exists, its value is updated in-place without
            /// changing the key's position and the old value is returned.
            #[inline]
            pub fn insert(&mut self, key: K, value: V) -> Option<V> {
                self.0.insert(key, value)
            }

            /// Remove the entry for `key`, preserving the relative order of all remaining entries.
            #[inline]
            pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.shift_remove(key)
            }

            /// Alias for [`remove`](Self::remove) preserving the relative order of remaining entries.
            #[inline]
            pub fn shift_remove<Q>(&mut self, key: &Q) -> Option<V>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.shift_remove(key)
            }

            /// Remove and return the `(key, value)` pair for `key`, preserving remaining order.
            #[inline]
            pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.shift_remove_entry(key)
            }

            /// Return a reference to the value corresponding to `key`.
            #[inline]
            #[must_use]
            pub fn get<Q>(&self, key: &Q) -> Option<&V>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.get(key)
            }

            /// Return a mutable reference to the value corresponding to `key`.
            #[inline]
            #[must_use]
            pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.get_mut(key)
            }

            /// Return the `(key, value)` pair corresponding to `key`.
            #[inline]
            #[must_use]
            pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.get_key_value(key)
            }

            /// Return `true` if an equivalent to `key` exists in the map.
            #[inline]
            #[must_use]
            pub fn contains_key<Q>(&self, key: &Q) -> bool
            where
                Q: ?Sized + Hash + indexmap::Equivalent<K>,
            {
                self.0.contains_key(key)
            }

            /// Get the given key's entry in the map for in-place manipulation.
            #[inline]
            pub fn entry(&mut self, key: K) -> indexmap::map::Entry<'_, K, V> {
                self.0.entry(key)
            }

            /// Move all entries from `other` into `self`, leaving `other` empty.
            ///
            /// Equivalent keys already in `self` have their values overwritten in-place at their
            /// existing positions; new keys are appended in `other`'s order.
            #[inline]
            pub fn append(&mut self, other: &mut Self) {
                for (k, v) in other.0.drain(..) {
                    self.0.insert(k, v);
                }
            }
        }

        impl<K, V> $Name<K, V>
        where
            K: Ord,
        {
            /// Sort the map's keys in place using `K`'s [`Ord`] ordering.
            #[inline]
            pub fn sort_keys(&mut self) {
                self.0.sort_keys();
            }
        }

        impl<K, V> Default for $Name<K, V> {
            #[inline]
            fn default() -> Self {
                Self::new()
            }
        }

        impl<K, V> Clone for $Name<K, V>
        where
            K: Clone,
            V: Clone,
        {
            #[inline]
            fn clone(&self) -> Self {
                Self(self.0.clone())
            }
        }

        impl<K, V> Debug for $Name<K, V>
        where
            K: Debug,
            V: Debug,
        {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl<K, V> PartialEq for $Name<K, V>
        where
            K: Hash + Eq,
            V: PartialEq,
        {
            #[inline]
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }

        impl<K, V> Eq for $Name<K, V>
        where
            K: Hash + Eq,
            V: Eq,
        {
        }

        impl<K, V, Q> Index<&Q> for $Name<K, V>
        where
            K: Hash + Eq,
            Q: ?Sized + Hash + indexmap::Equivalent<K>,
        {
            type Output = V;

            #[inline]
            fn index(&self, key: &Q) -> &Self::Output {
                &self.0[key]
            }
        }

        impl<K, V, Q> IndexMut<&Q> for $Name<K, V>
        where
            K: Hash + Eq,
            Q: ?Sized + Hash + indexmap::Equivalent<K>,
        {
            #[inline]
            fn index_mut(&mut self, key: &Q) -> &mut Self::Output {
                &mut self.0[key]
            }
        }

        impl<K, V, const N: usize> From<[(K, V); N]> for $Name<K, V>
        where
            K: Hash + Eq,
        {
            #[inline]
            fn from(arr: [(K, V); N]) -> Self {
                Self(IndexMap::from(arr))
            }
        }

        impl<K, V> From<BTreeMap<K, V>> for $Name<K, V>
        where
            K: Hash + Eq,
        {
            #[inline]
            fn from(map: BTreeMap<K, V>) -> Self {
                Self(map.into_iter().collect())
            }
        }

        impl<K, V> From<IndexMap<K, V>> for $Name<K, V> {
            #[inline]
            fn from(map: IndexMap<K, V>) -> Self {
                Self(map)
            }
        }

        impl<K, V> From<$Name<K, V>> for IndexMap<K, V> {
            #[inline]
            fn from(map: $Name<K, V>) -> Self {
                map.0
            }
        }

        impl<K, V> FromIterator<(K, V)> for $Name<K, V>
        where
            K: Hash + Eq,
        {
            #[inline]
            fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
                Self(IndexMap::from_iter(iter))
            }
        }

        impl<K, V> Extend<(K, V)> for $Name<K, V>
        where
            K: Hash + Eq,
        {
            #[inline]
            fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
                self.0.extend(iter);
            }
        }

        impl<'a, K, V> Extend<(&'a K, &'a V)> for $Name<K, V>
        where
            K: Hash + Eq + Copy,
            V: Copy,
        {
            #[inline]
            fn extend<T: IntoIterator<Item = (&'a K, &'a V)>>(&mut self, iter: T) {
                self.0.extend(iter);
            }
        }

        impl<K, V> IntoIterator for $Name<K, V> {
            type Item = (K, V);
            type IntoIter = indexmap::map::IntoIter<K, V>;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                self.0.into_iter()
            }
        }

        impl<'a, K, V> IntoIterator for &'a $Name<K, V> {
            type Item = (&'a K, &'a V);
            type IntoIter = indexmap::map::Iter<'a, K, V>;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                self.0.iter()
            }
        }

        impl<'a, K, V> IntoIterator for &'a mut $Name<K, V> {
            type Item = (&'a K, &'a mut V);
            type IntoIter = indexmap::map::IterMut<'a, K, V>;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                self.0.iter_mut()
            }
        }

        impl<K, V> Serialize for $Name<K, V>
        where
            K: Serialize + Ord,
            V: Serialize,
        {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                let order = current_output_order().$order_field;
                let mut map = serializer.serialize_map(Some(self.0.len()))?;
                match order {
                    MapOrder::Preserve => {
                        for (k, v) in &self.0 {
                            map.serialize_entry(k, v)?;
                        }
                    }
                    MapOrder::Sorted => {
                        let mut entries: Vec<(&K, &V)> = self.0.iter().collect();
                        entries.sort_by_key(|(a, _)| *a);
                        for (k, v) in entries {
                            map.serialize_entry(k, v)?;
                        }
                    }
                }
                map.end()
            }
        }

        impl<'de, K, V> Deserialize<'de> for $Name<K, V>
        where
            K: Deserialize<'de> + Hash + Eq,
            V: Deserialize<'de>,
        {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct OrderedMapVisitor<K, V>(std::marker::PhantomData<(K, V)>);

                impl<'de, K, V> Visitor<'de> for OrderedMapVisitor<K, V>
                where
                    K: Deserialize<'de> + Hash + Eq,
                    V: Deserialize<'de>,
                {
                    type Value = $Name<K, V>;

                    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a map")
                    }

                    fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
                    where
                        M: MapAccess<'de>,
                    {
                        let mut values =
                            $Name::with_capacity(access.size_hint().unwrap_or(0));
                        while let Some((key, value)) = access.next_entry()? {
                            values.insert(key, value);
                        }
                        Ok(values)
                    }
                }

                deserializer.deserialize_map(OrderedMapVisitor(std::marker::PhantomData))
            }
        }
    };
}

define_ordered_map!(
    /// Ordered map container used for OpenAPI path and webhook collections.
    ///
    /// Preserves insertion order in memory unconditionally regardless of Cargo features. Serialized
    /// key ordering is controlled by [`OutputOrder::path_order`].
    pub struct PathMap, path_order
);

define_ordered_map!(
    /// Ordered map container used for OpenAPI properties, components, responses, and extensions.
    ///
    /// Preserves insertion order in memory unconditionally regardless of Cargo features. Serialized
    /// key ordering is controlled by [`OutputOrder::prop_order`].
    pub struct PropMap, prop_order
);
