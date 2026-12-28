use std::any::type_name;
use std::fmt::{self, Debug, Formatter};
use std::ops::{Deref, DerefMut};

use crate::Depot;
use crate::extract::{Extractible, Metadata};
use crate::http::{Request, StatusError};

/// Extracts shared state or request-scoped data from [`Depot`].
///
/// `DepotParam<T>` clones a value of type `T` out of the request [`Depot`], allowing
/// handlers and OpenAPI `#[endpoint]` functions to declare depot dependencies directly
/// in their parameter list without taking `&mut Depot` or implementing `ToSchema` on
/// internal state types (such as database pools or service handles).
///
/// When used as a named handler parameter, extraction first checks for a string-keyed
/// entry matching the parameter name (inserted via [`Depot::insert`]) of type `T`, and
/// otherwise falls back to type-keyed storage (inserted via [`Depot::insert_typed`] or
/// `affix_state::inject`).
///
/// If no matching value of type `T` is present in [`Depot`], extraction fails with
/// `500 Internal Server Error`. Wrap in `Option<DepotParam<T>>` when the value may
/// legitimately be absent.
///
/// # Examples
///
/// ```
/// use salvo_core::extract::DepotParam;
/// use salvo_core::prelude::*;
///
/// #[derive(Clone, Debug)]
/// struct AppState {
///     prefix: String,
/// }
///
/// #[handler]
/// async fn inject_state(depot: &mut Depot) {
///     depot.insert_typed(AppState {
///         prefix: "Hello".to_owned(),
///     });
///     depot.insert("current_user", "Alice".to_owned());
/// }
///
/// #[handler]
/// async fn greet(
///     DepotParam(state): DepotParam<AppState>,
///     current_user: DepotParam<String>,
/// ) -> String {
///     format!("{}, {}!", state.prefix, *current_user)
/// }
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DepotParam<T>(pub T);

impl<T> DepotParam<T> {
    /// Consumes `self` and returns the inner extracted value.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for DepotParam<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for DepotParam<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> AsRef<T> for DepotParam<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        &self.0
    }
}

impl<T> AsMut<T> for DepotParam<T> {
    #[inline]
    fn as_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Debug> Debug for DepotParam<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: fmt::Display> fmt::Display for DepotParam<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

fn missing_typed_error<T>() -> StatusError {
    StatusError::internal_server_error()
        .brief("required depot state is missing")
        .detail(format!(
            "value of type `{}` was not found in Depot",
            type_name::<T>()
        ))
}

fn missing_named_or_typed_error<T>(arg: &str, key_type_mismatch: bool) -> StatusError {
    let detail = if key_type_mismatch {
        format!(
            "depot key `{arg}` does not contain `{}` and no typed `{}` entry was found in Depot",
            type_name::<T>(),
            type_name::<T>(),
        )
    } else {
        format!(
            "value of type `{}` (or key `{arg}`) was not found in Depot",
            type_name::<T>()
        )
    };
    StatusError::internal_server_error()
        .brief("required depot state is missing")
        .detail(detail)
}

impl<'ex, T> Extractible<'ex> for DepotParam<T>
where
    T: Clone + Send + Sync + 'static,
{
    fn metadata() -> &'static Metadata {
        static METADATA: Metadata = Metadata::new("");
        &METADATA
    }

    #[allow(refining_impl_trait)]
    async fn extract(_req: &'ex mut Request, depot: &'ex mut Depot) -> Result<Self, StatusError> {
        depot
            .get_typed::<T>()
            .cloned()
            .map(Self)
            .map_err(|_| missing_typed_error::<T>())
    }

    #[allow(refining_impl_trait)]
    async fn extract_with_arg(
        _req: &'ex mut Request,
        depot: &'ex mut Depot,
        arg: &str,
    ) -> Result<Self, StatusError> {
        let key_type_mismatch = match depot.get::<T>(arg) {
            Ok(value) => return Ok(Self(value.clone())),
            Err(Some(_)) => true,
            Err(None) => false,
        };
        depot
            .get_typed::<T>()
            .cloned()
            .map(Self)
            .map_err(|_| missing_named_or_typed_error::<T>(arg, key_type_mismatch))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::prelude::*;
    use crate::test::{ResponseExt, TestClient};

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct AppConfig {
        app_name: String,
    }

    trait Greeter: Send + Sync {
        fn greet(&self, who: &str) -> String;
    }

    struct EnglishGreeter;
    impl Greeter for EnglishGreeter {
        fn greet(&self, who: &str) -> String {
            format!("Hello, {who}!")
        }
    }

    #[derive(Clone)]
    struct DynServiceState {
        greeter: Arc<dyn Greeter>,
    }

    #[test]
    fn test_depot_param_accessors() {
        let mut param = DepotParam(String::from("salvo"));
        assert_eq!(&*param, "salvo");
        assert_eq!(param.as_ref(), "salvo");
        param.push_str("-rs");
        assert_eq!(param.as_mut(), "salvo-rs");
        assert_eq!(format!("{param}"), "salvo-rs");
        assert_eq!(format!("{param:?}"), "\"salvo-rs\"");
        assert_eq!(param.into_inner(), "salvo-rs");
    }

    #[tokio::test]
    async fn test_extract_typed_and_named_from_depot() {
        #[handler]
        async fn setup(depot: &mut Depot) {
            depot.insert_typed(AppConfig {
                app_name: "SalvoApp".to_owned(),
            });
            depot.insert_typed(DynServiceState {
                greeter: Arc::new(EnglishGreeter),
            });
            depot.insert("current_user", "Alice".to_owned());
            depot.insert("other_user", "Bob".to_owned());
        }

        #[handler]
        async fn show(
            DepotParam(cfg): DepotParam<AppConfig>,
            svc: DepotParam<DynServiceState>,
            current_user: DepotParam<String>,
            other_user: DepotParam<String>,
            missing_opt: Option<DepotParam<u64>>,
        ) -> String {
            format!(
                "{}:{}:{}:{:?}",
                cfg.app_name,
                svc.greeter.greet(&current_user),
                *other_user,
                missing_opt.map(DepotParam::into_inner),
            )
        }

        let router = Router::new().hoop(setup).get(show);
        let mut res = TestClient::get("http://127.0.0.1:8698/").send(router).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(
            res.take_string().await.unwrap(),
            "SalvoApp:Hello, Alice!:Bob:None"
        );
    }

    #[tokio::test]
    async fn test_typed_fallback_when_named_key_has_different_type() {
        #[handler]
        async fn setup(depot: &mut Depot) {
            // Another middleware stored a `&'static str` under key "state", while
            // `AppConfig` was stored via `insert_typed`.
            depot.insert("state", "unrelated-string");
            depot.insert_typed(AppConfig {
                app_name: "FallbackWorks".to_owned(),
            });
        }

        #[handler]
        async fn show(state: DepotParam<AppConfig>) -> String {
            state.app_name.clone()
        }

        let router = Router::new().hoop(setup).get(show);
        let mut res = TestClient::get("http://127.0.0.1:8698/").send(router).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), "FallbackWorks");
    }

    #[tokio::test]
    async fn named_value_takes_precedence_over_typed_default() {
        let mut req = Request::default();
        let mut depot = Depot::new();
        depot.insert_typed(1_u32);
        depot.insert("tenant", 2_u32);

        let tenant = DepotParam::<u32>::extract_with_arg(&mut req, &mut depot, "tenant")
            .await
            .unwrap();
        assert_eq!(*tenant, 2);
        assert_eq!(*depot.get_typed::<u32>().unwrap(), 1);
    }

    #[tokio::test]
    async fn wrong_named_type_without_fallback_reports_the_key_and_expected_type() {
        let mut req = Request::default();
        let mut depot = Depot::new();
        depot.insert("tenant", "private value");

        let error = DepotParam::<u32>::extract_with_arg(&mut req, &mut depot, "tenant")
            .await
            .unwrap_err();
        assert_eq!(error.code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = error.detail.unwrap();
        assert!(detail.contains("key `tenant` does not contain `u32`"));
        assert!(!detail.contains("private value"));
    }

    #[tokio::test]
    async fn test_missing_required_depot_param_returns_500() {
        #[handler]
        async fn show(state: DepotParam<AppConfig>) -> String {
            state.app_name.clone()
        }

        let router = Router::new().get(show);
        let res = TestClient::get("http://127.0.0.1:8698/").send(router).await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn test_direct_extract_without_arg() {
        let mut req = Request::default();
        let mut depot = Depot::new();
        assert!(
            DepotParam::<AppConfig>::extract(&mut req, &mut depot)
                .await
                .is_err()
        );

        depot.insert_typed(AppConfig {
            app_name: "Direct".to_owned(),
        });
        let extracted = DepotParam::<AppConfig>::extract(&mut req, &mut depot)
            .await
            .unwrap();
        assert_eq!(extracted.app_name, "Direct");
    }
}
