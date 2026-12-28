use std::any::Any;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList};
use std::fmt::{self, Debug, Display, Formatter};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
#[cfg(feature = "routing-regex")]
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};

#[cfg(feature = "cookie")]
use crate::extract::CookieParam;
use crate::extract::{
    Extractible, FormBody, HeaderParam, JsonBody, Metadata, PathParam, QueryParam,
};
use crate::http::{ParseError, Request, Response, StatusError};
use crate::{Depot, Writer};

/// Structured collection of field-level and object-level validation errors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationErrors {
    fields: BTreeMap<Cow<'static, str>, Vec<Cow<'static, str>>>,
    messages: Vec<Cow<'static, str>>,
}

impl ValidationErrors {
    /// Creates an empty [`ValidationErrors`] container.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when no validation errors have been recorded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.messages.is_empty()
    }

    /// Records a validation error message for `field`.
    pub fn add_field(
        &mut self,
        field: impl Into<Cow<'static, str>>,
        message: impl Into<Cow<'static, str>>,
    ) {
        self.fields
            .entry(field.into())
            .or_default()
            .push(message.into());
    }

    /// Records an object-level validation error message not tied to a single field.
    pub fn add(&mut self, message: impl Into<Cow<'static, str>>) {
        self.messages.push(message.into());
    }

    /// Merges nested [`ValidationErrors`] under `prefix` (for example `address` -> `address.city`).
    pub fn merge_nested(&mut self, prefix: &str, nested: Self) {
        for (field, msgs) in nested.fields {
            let full = if field.starts_with('[') {
                format!("{prefix}{field}")
            } else {
                format!("{prefix}.{field}")
            };
            self.fields
                .entry(Cow::Owned(full))
                .or_default()
                .extend(msgs);
        }
        for msg in nested.messages {
            self.add_field(Cow::Owned(prefix.to_owned()), msg);
        }
    }

    /// Returns the map of per-field validation error messages.
    #[inline]
    #[must_use]
    pub fn fields(&self) -> &BTreeMap<Cow<'static, str>, Vec<Cow<'static, str>>> {
        &self.fields
    }

    /// Returns object-level validation error messages.
    #[inline]
    #[must_use]
    pub fn messages(&self) -> &[Cow<'static, str>] {
        &self.messages
    }

    /// Finishes validation, returning `Ok(())` if empty or `Err(self)` otherwise.
    #[inline]
    pub fn finish(self) -> Result<(), Self> {
        if self.is_empty() { Ok(()) } else { Err(self) }
    }
}

impl Display for ValidationErrors {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (field, msgs) in &self.fields {
            for msg in msgs {
                if !first {
                    f.write_str("; ")?;
                }
                first = false;
                write!(f, "field `{field}`: {msg}")?;
            }
        }
        for msg in &self.messages {
            if !first {
                f.write_str("; ")?;
            }
            first = false;
            f.write_str(msg)?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

impl Writer for ValidationErrors {
    async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
        let detail = self.to_string();
        res.render(
            StatusError::bad_request()
                .brief("request validation failed")
                .detail(detail)
                .cause(self),
        );
    }
}

/// Validates extracted request data before a handler executes.
///
/// Types can derive `Validate` (which automatically honors both `#[salvo(validate(...))]` and
/// OpenAPI `#[salvo(schema(...))]` constraints without duplicating annotations) or implement this
/// trait manually for custom domain rules or external validation crates.
///
/// A `pattern` constraint requires the default `routing-regex` feature. Without it,
/// deriving a validator with a pattern fails at compile time.
#[cfg_attr(
    not(feature = "routing-regex"),
    doc = r#"
```compile_fail,E0425
use salvo_core::prelude::*;

#[derive(Validate)]
struct Tag {
    #[salvo(validate(pattern = "^[a-z]+$"))]
    name: String,
}
```
"#
)]
pub trait Validate {
    /// Error type returned when validation fails.
    type Error: Display + Send + Sync + 'static;

    /// Validates `self`, returning `Ok(())` when valid.
    fn validate(&self) -> Result<(), Self::Error>;
}

impl<T: Validate> Validate for Option<T> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        if let Some(ref inner) = *self {
            inner.validate()?;
        }
        Ok(())
    }
}

impl<T: Validate> Validate for JsonBody<T> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        self.0.validate()
    }
}

impl<T: Validate> Validate for FormBody<T> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        self.0.validate()
    }
}

impl<T: Validate> Validate for PathParam<T> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        self.0.validate()
    }
}

impl<T: Validate> Validate for QueryParam<T, true> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        (**self).validate()
    }
}

impl<T: Validate> Validate for QueryParam<T, false> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        if let Some(ref inner) = **self {
            inner.validate()?;
        }
        Ok(())
    }
}

impl<T: Validate> Validate for HeaderParam<T, true> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        (**self).validate()
    }
}

impl<T: Validate> Validate for HeaderParam<T, false> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        if let Some(ref inner) = **self {
            inner.validate()?;
        }
        Ok(())
    }
}

#[cfg(feature = "cookie")]
impl<T: Validate> Validate for CookieParam<T, true> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        (**self).validate()
    }
}

#[cfg(feature = "cookie")]
impl<T: Validate> Validate for CookieParam<T, false> {
    type Error = T::Error;

    #[inline]
    fn validate(&self) -> Result<(), Self::Error> {
        if let Some(ref inner) = **self {
            inner.validate()?;
        }
        Ok(())
    }
}

/// Wrapper extractor that extracts `E` and validates it via [`Validate`] before running the
/// handler.
///
/// `Validated<E>` composes with any [`Extractible`] type implementing [`Validate`], including
/// `Validated<JsonBody<T>>`, `Validated<FormBody<T>>`, `Validated<QueryParam<T>>`,
/// `Validated<PathParam<T>>`, and structs deriving both `Extractible` and `Validate`.
///
/// If extraction fails, `E`'s original extraction error is written to the response. If validation
/// fails, a `400 Bad Request` [`StatusError`] is rendered with `brief = "request validation
/// failed"` and `detail` containing the formatted validation error message.
///
/// # Examples
///
/// ```
/// use salvo_core::extract::{JsonBody, Validated};
/// use salvo_core::prelude::*;
/// use serde::Deserialize;
///
/// #[derive(Debug, Deserialize, Validate)]
/// struct CreateGroup {
///     #[salvo(schema(min_length = 2, max_length = 50))]
///     name: String,
/// }
///
/// #[handler]
/// async fn create_group(input: Validated<JsonBody<CreateGroup>>) -> String {
///     input.name.clone()
/// }
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Validated<E>(pub E);

impl<E> Validated<E> {
    /// Consumes `self` and returns the validated extractor `E`.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> E {
        self.0
    }
}

impl<E> Deref for Validated<E> {
    type Target = E;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<E> DerefMut for Validated<E> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<E> AsRef<E> for Validated<E> {
    #[inline]
    fn as_ref(&self) -> &E {
        &self.0
    }
}

impl<E> AsMut<E> for Validated<E> {
    #[inline]
    fn as_mut(&mut self) -> &mut E {
        &mut self.0
    }
}

impl<E: Debug> Debug for Validated<E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<E: Display> Display for Validated<E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

trait ErasedWriter: Debug + Send {
    fn as_any(&self) -> &dyn Any;
    fn write_erased<'a>(
        self: Box<Self>,
        req: &'a mut Request,
        depot: &'a mut Depot,
        res: &'a mut Response,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

impl<W> ErasedWriter for W
where
    W: Writer + Debug + Send + 'static,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn write_erased<'a>(
        self: Box<Self>,
        req: &'a mut Request,
        depot: &'a mut Depot,
        res: &'a mut Response,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            (*self).write(req, depot, res).await;
        })
    }
}

/// Error returned when [`Validated<E>`] fails either during extraction of `E` or during
/// [`Validate::validate`].
pub struct ValidatedError {
    inner: ValidatedErrorInner,
}

enum ValidatedErrorInner {
    Extract(Box<dyn ErasedWriter>),
    Validate(String),
}

impl ValidatedError {
    pub(super) fn inner_parse_error(&self) -> Option<&ParseError> {
        match &self.inner {
            ValidatedErrorInner::Extract(writer) => writer.as_any().downcast_ref::<ParseError>(),
            ValidatedErrorInner::Validate(_) => None,
        }
    }

    pub(super) fn validation_detail(&self) -> Option<&str> {
        match &self.inner {
            ValidatedErrorInner::Extract(_) => None,
            ValidatedErrorInner::Validate(msg) => Some(msg.as_str()),
        }
    }
}

impl Debug for ValidatedError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.inner {
            ValidatedErrorInner::Extract(err) => f.debug_tuple("Extract").field(err).finish(),
            ValidatedErrorInner::Validate(msg) => f.debug_tuple("Validate").field(msg).finish(),
        }
    }
}

#[derive(Debug)]
struct ValidationCauseMessage(String);

impl Display for ValidationCauseMessage {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationCauseMessage {}

impl Writer for ValidatedError {
    async fn write(self, req: &mut Request, depot: &mut Depot, res: &mut Response) {
        match self.inner {
            ValidatedErrorInner::Extract(err) => err.write_erased(req, depot, res).await,
            ValidatedErrorInner::Validate(detail) => {
                res.render(
                    StatusError::bad_request()
                        .brief("request validation failed")
                        .detail(detail.clone())
                        .cause(ValidationCauseMessage(detail)),
                );
            }
        }
    }
}

fn validate_extracted<E, Err>(result: Result<E, Err>) -> Result<Validated<E>, ValidatedError>
where
    E: Validate,
    Err: Writer + Debug + Send + 'static,
{
    match result {
        Ok(value) => match value.validate() {
            Ok(()) => Ok(Validated(value)),
            Err(err) => Err(ValidatedError {
                inner: ValidatedErrorInner::Validate(err.to_string()),
            }),
        },
        Err(err) => Err(ValidatedError {
            inner: ValidatedErrorInner::Extract(Box::new(err)),
        }),
    }
}

impl<'ex, E> Extractible<'ex> for Validated<E>
where
    E: Extractible<'ex> + Validate + Send,
{
    fn metadata() -> &'static Metadata {
        E::metadata()
    }

    #[allow(refining_impl_trait)]
    async fn extract(req: &'ex mut Request, depot: &'ex mut Depot) -> Result<Self, ValidatedError> {
        validate_extracted(E::extract(req, depot).await)
    }

    #[allow(refining_impl_trait)]
    fn extract_with_arg(
        req: &'ex mut Request,
        depot: &'ex mut Depot,
        arg: &str,
    ) -> impl Future<Output = Result<Self, ValidatedError>> + Send {
        futures_util::FutureExt::map(E::extract_with_arg(req, depot, arg), validate_extracted)
    }
}

#[doc(hidden)]
pub mod __macro_support {
    use super::*;

    /// Inspects Unicode character length for string-like fields (matching OpenAPI `minLength` /
    /// `maxLength`).
    pub trait ValidateChars {
        fn char_len(&self) -> Option<usize>;
        fn as_validation_str(&self) -> Option<&str>;
    }

    impl ValidateChars for str {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            Some(self.chars().count())
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            Some(self)
        }
    }

    impl ValidateChars for &str {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            Some(self.chars().count())
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            Some(self)
        }
    }

    impl ValidateChars for String {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            Some(self.chars().count())
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            Some(self.as_str())
        }
    }

    impl ValidateChars for Cow<'_, str> {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            Some(self.chars().count())
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            Some(self.as_ref())
        }
    }

    impl<T: ValidateChars> ValidateChars for Option<T> {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            self.as_ref().and_then(ValidateChars::char_len)
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            self.as_ref().and_then(ValidateChars::as_validation_str)
        }
    }

    impl<T: ValidateChars> ValidateChars for Box<T> {
        #[inline]
        fn char_len(&self) -> Option<usize> {
            (**self).char_len()
        }
        #[inline]
        fn as_validation_str(&self) -> Option<&str> {
            (**self).as_validation_str()
        }
    }

    /// Inspects item count for array/sequence/set fields (`min_items` / `max_items`).
    pub trait ValidateItems {
        fn item_len(&self) -> Option<usize>;
    }

    impl<T> ValidateItems for [T] {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T> ValidateItems for &[T] {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T, const N: usize> ValidateItems for [T; N] {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(N)
        }
    }

    impl<T> ValidateItems for Vec<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T> ValidateItems for HashSet<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T> ValidateItems for BTreeSet<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T> ValidateItems for IndexSet<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T> ValidateItems for LinkedList<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T: ValidateItems> ValidateItems for Option<T> {
        #[inline]
        fn item_len(&self) -> Option<usize> {
            self.as_ref().and_then(ValidateItems::item_len)
        }
    }

    /// Inspects property count for map fields (`min_properties` / `max_properties`).
    pub trait ValidateProperties {
        fn prop_len(&self) -> Option<usize>;
    }

    impl<K, V, S> ValidateProperties for HashMap<K, V, S> {
        #[inline]
        fn prop_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<K, V> ValidateProperties for BTreeMap<K, V> {
        #[inline]
        fn prop_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<K, V, S> ValidateProperties for IndexMap<K, V, S> {
        #[inline]
        fn prop_len(&self) -> Option<usize> {
            Some(self.len())
        }
    }

    impl<T: ValidateProperties> ValidateProperties for Option<T> {
        #[inline]
        fn prop_len(&self) -> Option<usize> {
            self.as_ref().and_then(ValidateProperties::prop_len)
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub enum Number {
        Signed(i128),
        Unsigned(u128),
        Float32(f32),
        Float(f64),
    }

    impl Display for Number {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            match self {
                Self::Signed(n) => Display::fmt(n, f),
                Self::Unsigned(n) => Display::fmt(n, f),
                Self::Float32(n) => Display::fmt(n, f),
                Self::Float(n) => Display::fmt(n, f),
            }
        }
    }

    impl Number {
        // Sign and magnitude cover both i128::MIN and u128::MAX without narrowing.
        fn integer(self) -> Option<(bool, u128)> {
            match self {
                Self::Signed(n) => Some((n < 0, n.unsigned_abs())),
                Self::Unsigned(n) => Some((false, n)),
                Self::Float32(n) => Self::Float(f64::from(n)).integer(),
                Self::Float(n) if n.fract() == 0.0 && n.abs() < 2.0_f64.powi(128) => {
                    Some((n < 0.0, n.abs() as u128))
                }
                Self::Float(_) => None,
            }
        }

        #[allow(clippy::cast_precision_loss)]
        fn float(self) -> f64 {
            match self {
                Self::Signed(n) => n as f64,
                Self::Unsigned(n) => n as f64,
                Self::Float32(n) => f64::from(n),
                Self::Float(n) => n,
            }
        }

        fn compare(self, bound: Self) -> Option<std::cmp::Ordering> {
            use std::cmp::Ordering;
            match (self.integer(), bound.integer()) {
                (Some((false, a)), Some((false, b))) => Some(a.cmp(&b)),
                (Some((true, a)), Some((true, b))) => Some(b.cmp(&a)),
                (Some((true, _)), Some(_)) => Some(Ordering::Less),
                (Some(_), Some((true, _))) => Some(Ordering::Greater),
                (Some(_), None) if bound.float().abs() >= 2.0_f64.powi(128) => {
                    0.0_f64.partial_cmp(&bound.float())
                }
                (None, Some(_)) if self.float().abs() >= 2.0_f64.powi(128) => {
                    self.float().partial_cmp(&0.0)
                }
                _ => self.float().partial_cmp(&bound.float()),
            }
        }

        // Widening to f64 cannot recover the precision lost when an operand was
        // rounded to f32. Allow half the distance to the adjacent f32 value.
        fn f32_roundoff(self) -> f64 {
            let Self::Float32(n) = self else {
                return 0.0;
            };
            let n = n.abs();
            let spacing = if n == f32::MAX {
                n - n.next_down()
            } else {
                n.next_up() - n
            };
            f64::from(spacing) / 2.0
        }

        fn is_multiple_of(self, factor: Self) -> bool {
            if let (Some((_, n)), Some((negative, divisor))) = (self.integer(), factor.integer()) {
                return !negative && divisor != 0 && n.is_multiple_of(divisor);
            }
            let value = self.float();
            let divisor = factor.float();
            if !value.is_finite() || !divisor.is_finite() || divisor <= 0.0 {
                return false;
            }
            let quotient = value / divisor;
            if !quotient.is_finite() {
                return false;
            }
            let nearest = quotient.round();
            if nearest == 0.0 {
                return value == 0.0;
            }
            let input_error = nearest
                .abs()
                .mul_add(factor.f32_roundoff(), self.f32_roundoff());
            let tolerance = f64::EPSILON.mul_add(quotient.abs(), input_error / divisor);
            (quotient - nearest).abs() <= tolerance
        }
    }

    pub trait ValidateNumber {
        fn number(&self) -> Option<Number>;
    }

    macro_rules! impl_validate_number {
        ($variant:ident, $repr:ty, $($ty:ty),* $(,)?) => {
            $(
                impl From<$ty> for Number {
                    fn from(value: $ty) -> Self {
                        Self::$variant(value as $repr)
                    }
                }

                impl ValidateNumber for $ty {
                    fn number(&self) -> Option<Number> {
                        Some(Number::from(*self))
                    }
                }
            )*
        };
    }

    impl_validate_number!(Signed, i128, i8, i16, i32, i64, i128, isize);
    impl_validate_number!(Unsigned, u128, u8, u16, u32, u64, u128, usize);
    impl_validate_number!(Float32, f32, f32);
    impl_validate_number!(Float, f64, f64);

    impl<T: ValidateNumber> ValidateNumber for Option<T> {
        fn number(&self) -> Option<Number> {
            self.as_ref().and_then(ValidateNumber::number)
        }
    }

    /// Recursively validates nested structs, optional structs, or sequences of structs.
    pub trait ValidateNested {
        fn validate_nested(&self, prefix: &'static str, errors: &mut ValidationErrors);
    }

    impl<T: Validate> ValidateNested for T {
        fn validate_nested(&self, prefix: &'static str, errors: &mut ValidationErrors) {
            if let Err(err) = self.validate() {
                if let Some(nested) =
                    (&err as &dyn std::any::Any).downcast_ref::<ValidationErrors>()
                {
                    errors.merge_nested(prefix, nested.clone());
                } else {
                    errors.add_field(prefix, err.to_string());
                }
            }
        }
    }

    pub fn check_nested_option<T: Validate>(
        value: &Option<T>,
        prefix: &'static str,
        errors: &mut ValidationErrors,
    ) {
        if let Some(inner) = value {
            inner.validate_nested(prefix, errors);
        }
    }

    pub fn check_nested_slice<T: Validate>(
        values: &[T],
        prefix: &'static str,
        errors: &mut ValidationErrors,
    ) {
        for (idx, item) in values.iter().enumerate() {
            if let Err(err) = item.validate() {
                let item_prefix = format!("{prefix}[{idx}]");
                if let Some(nested) =
                    (&err as &dyn std::any::Any).downcast_ref::<ValidationErrors>()
                {
                    errors.merge_nested(&item_prefix, nested.clone());
                } else {
                    errors.add_field(Cow::Owned(item_prefix), err.to_string());
                }
            }
        }
    }

    pub fn check_min_length<T: ValidateChars>(
        value: &T,
        min: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.char_len()
            && len < min
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("length must be at least {min} (got {len})")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_max_length<T: ValidateChars>(
        value: &T,
        max: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.char_len()
            && len > max
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("length must be at most {max} (got {len})")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_min_items<T: ValidateItems>(
        value: &T,
        min: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.item_len()
            && len < min
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must contain at least {min} items (got {len})")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_max_items<T: ValidateItems>(
        value: &T,
        max: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.item_len()
            && len > max
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must contain at most {max} items (got {len})")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_min_properties<T: ValidateProperties>(
        value: &T,
        min: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.prop_len()
            && len < min
        {
            let msg = custom_msg.map_or_else(
                || {
                    Cow::Owned(format!(
                        "must contain at least {min} properties (got {len})"
                    ))
                },
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_max_properties<T: ValidateProperties>(
        value: &T,
        max: usize,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(len) = value.prop_len()
            && len > max
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must contain at most {max} properties (got {len})")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_minimum<T: ValidateNumber>(
        value: &T,
        min: Number,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(num) = value.number()
            && !num.compare(min).is_some_and(std::cmp::Ordering::is_ge)
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must be greater than or equal to {min}")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_maximum<T: ValidateNumber>(
        value: &T,
        max: Number,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(num) = value.number()
            && !num.compare(max).is_some_and(std::cmp::Ordering::is_le)
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must be less than or equal to {max}")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_exclusive_minimum<T: ValidateNumber>(
        value: &T,
        min: Number,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(num) = value.number()
            && !num.compare(min).is_some_and(std::cmp::Ordering::is_gt)
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must be strictly greater than {min}")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_exclusive_maximum<T: ValidateNumber>(
        value: &T,
        max: Number,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(num) = value.number()
            && !num.compare(max).is_some_and(std::cmp::Ordering::is_lt)
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must be strictly less than {max}")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_multiple_of<T: ValidateNumber>(
        value: &T,
        factor: Number,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Some(num) = value.number()
            && !num.is_multiple_of(factor)
        {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("must be a multiple of {factor}")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    #[cfg(feature = "routing-regex")]
    static PATTERN_CACHE: LazyLock<parking_lot::RwLock<HashMap<&'static str, regex::Regex>>> =
        LazyLock::new(|| parking_lot::RwLock::new(HashMap::new()));

    #[cfg(feature = "routing-regex")]
    pub fn check_pattern<T: ValidateChars>(
        value: &T,
        pattern: &'static str,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        let Some(s) = value.as_validation_str() else {
            return;
        };
        // Release the read lock before compiling and inserting a new pattern.
        let cached = PATTERN_CACHE.read().get(pattern).map(|re| re.is_match(s));
        let matched = match cached {
            Some(matched) => matched,
            None => match regex::Regex::new(pattern) {
                Ok(re) => {
                    let matched = re.is_match(s);
                    PATTERN_CACHE.write().insert(pattern, re);
                    matched
                }
                Err(err) => {
                    errors.add_field(
                        field,
                        format!("invalid validation pattern `{pattern}`: {err}"),
                    );
                    return;
                }
            },
        };
        if !matched {
            let msg = custom_msg.map_or_else(
                || Cow::Owned(format!("does not match pattern `{pattern}`")),
                Cow::Borrowed,
            );
            errors.add_field(field, msg);
        }
    }

    pub fn check_custom<T, E: Display>(
        value: &T,
        validator: impl FnOnce(&T) -> Result<(), E>,
        field: &'static str,
        custom_msg: Option<&'static str>,
        errors: &mut ValidationErrors,
    ) {
        if let Err(err) = validator(value) {
            let msg = custom_msg.map_or_else(|| Cow::Owned(err.to_string()), Cow::Borrowed);
            errors.add_field(field, msg);
        }
    }
}
