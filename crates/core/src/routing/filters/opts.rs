use std::fmt::{self, Formatter};

use crate::async_trait;
use crate::http::{Method, Request};
use crate::routing::{Filter, PathState};

#[derive(Clone, Copy, Debug)]
pub struct Or<T, U> {
    pub(super) first: T,
    pub(super) second: U,
}

#[async_trait]
impl<T, U> Filter for Or<T, U>
where
    T: Filter + Send,
    U: Filter + Send,
{
    fn collect_methods(&self, methods: &mut Vec<Method>) {
        self.first.collect_methods(methods);
        self.second.collect_methods(methods);
    }

    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        self.first.can_filter_for_method_sync() && self.second.can_filter_for_method_sync()
    }

    fn filter_for_method_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<Option<bool>> {
        if !self.can_filter_for_method_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.first.filter_for_method_sync(req, state, method) {
            Some(Some(true)) => Some(Some(true)),
            Some(None) => {
                state.rollback(checkpoint);
                Some(None)
            }
            Some(Some(false)) => {
                state.rollback(checkpoint);
                match self.second.filter_for_method_sync(req, state, method) {
                    Some(Some(true)) => Some(Some(true)),
                    Some(other) => {
                        state.rollback(checkpoint);
                        Some(other)
                    }
                    None => {
                        state.rollback(checkpoint);
                        None
                    }
                }
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    async fn filter_for_method(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<bool> {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_for_method_sync(req, state, method) {
            Some(res) => res,
            None => self.first.filter_for_method(req, state, method).await,
        };
        if first == Some(true) {
            return first;
        }
        state.rollback(checkpoint);
        first?;
        let second = match self.second.filter_for_method_sync(req, state, method) {
            Some(res) => res,
            None => self.second.filter_for_method(req, state, method).await,
        };
        if second != Some(true) {
            state.rollback(checkpoint);
        }
        second
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        self.first.can_filter_sync() && self.second.can_filter_sync()
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, state: &mut PathState<'_>) -> Option<bool> {
        if !self.can_filter_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.first.filter_sync(req, state) {
            Some(true) => Some(true),
            Some(false) => {
                state.rollback(checkpoint);
                match self.second.filter_sync(req, state) {
                    Some(true) => Some(true),
                    Some(false) => {
                        state.rollback(checkpoint);
                        Some(false)
                    }
                    None => {
                        state.rollback(checkpoint);
                        None
                    }
                }
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_sync(req, state) {
            Some(matched) => matched,
            None => self.first.filter(req, state).await,
        };
        if first {
            true
        } else {
            state.rollback(checkpoint);
            let second = match self.second.filter_sync(req, state) {
                Some(matched) => matched,
                None => self.second.filter(req, state).await,
            };
            if second {
                true
            } else {
                state.rollback(checkpoint);
                false
            }
        }
    }

    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        self.first.can_filter_head_fallback_sync() && self.second.can_filter_head_fallback_sync()
    }

    #[inline]
    fn filter_head_fallback_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
    ) -> Option<bool> {
        if !self.can_filter_head_fallback_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.first.filter_head_fallback_sync(req, state) {
            Some(true) => Some(true),
            Some(false) => {
                state.rollback(checkpoint);
                match self.second.filter_head_fallback_sync(req, state) {
                    Some(true) => Some(true),
                    Some(false) => {
                        state.rollback(checkpoint);
                        Some(false)
                    }
                    None => {
                        state.rollback(checkpoint);
                        None
                    }
                }
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter_head_fallback(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_head_fallback_sync(req, state) {
            Some(matched) => matched,
            None => self.first.filter_head_fallback(req, state).await,
        };
        if first {
            true
        } else {
            state.rollback(checkpoint);
            let second = match self.second.filter_head_fallback_sync(req, state) {
                Some(matched) => matched,
                None => self.second.filter_head_fallback(req, state).await,
            };
            if second {
                true
            } else {
                state.rollback(checkpoint);
                false
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct OrElse<T, F> {
    pub(super) filter: T,
    pub(super) callback: F,
}
#[async_trait]
impl<T, F> Filter for OrElse<T, F>
where
    T: Filter,
    F: for<'a> Fn(&mut Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
{
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(None)
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        self.filter.can_filter_sync()
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, state: &mut PathState<'_>) -> Option<bool> {
        if !self.can_filter_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.filter.filter_sync(req, state) {
            Some(true) => Some(true),
            Some(false) => {
                state.rollback(checkpoint);
                if (self.callback)(req, state) {
                    Some(true)
                } else {
                    state.rollback(checkpoint);
                    Some(false)
                }
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.filter.filter_sync(req, state) {
            Some(matched) => matched,
            None => self.filter.filter(req, state).await,
        };
        if first {
            true
        } else {
            state.rollback(checkpoint);
            if (self.callback)(req, state) {
                true
            } else {
                state.rollback(checkpoint);
                false
            }
        }
    }

    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        self.filter.can_filter_head_fallback_sync()
    }

    #[inline]
    fn filter_head_fallback_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
    ) -> Option<bool> {
        if !self.can_filter_head_fallback_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.filter.filter_head_fallback_sync(req, state) {
            Some(true) => Some(true),
            Some(false) => {
                state.rollback(checkpoint);
                if (self.callback)(req, state) {
                    Some(true)
                } else {
                    state.rollback(checkpoint);
                    Some(false)
                }
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter_head_fallback(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.filter.filter_head_fallback_sync(req, state) {
            Some(matched) => matched,
            None => self.filter.filter_head_fallback(req, state).await,
        };
        if first {
            true
        } else {
            state.rollback(checkpoint);
            if (self.callback)(req, state) {
                true
            } else {
                state.rollback(checkpoint);
                false
            }
        }
    }
}

impl<T, F> fmt::Debug for OrElse<T, F> {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "opt:or_else")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct And<T, U> {
    pub(super) first: T,
    pub(super) second: U,
}

#[async_trait]
impl<T, U> Filter for And<T, U>
where
    T: Filter,
    U: Filter,
{
    fn collect_methods(&self, methods: &mut Vec<Method>) {
        self.first.collect_methods(methods);
        self.second.collect_methods(methods);
    }

    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        self.first.can_filter_for_method_sync() && self.second.can_filter_for_method_sync()
    }

    fn filter_for_method_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<Option<bool>> {
        if !self.can_filter_for_method_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        let matched = match self.first.filter_for_method_sync(req, state, method) {
            Some(Some(true)) => self.second.filter_for_method_sync(req, state, method),
            other => other,
        };
        if matched != Some(Some(true)) {
            state.rollback(checkpoint);
        }
        matched
    }

    async fn filter_for_method(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<bool> {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_for_method_sync(req, state, method) {
            Some(res) => res,
            None => self.first.filter_for_method(req, state, method).await,
        };
        let matched = match first {
            Some(true) => match self.second.filter_for_method_sync(req, state, method) {
                Some(res) => res,
                None => self.second.filter_for_method(req, state, method).await,
            },
            other => other,
        };
        if matched != Some(true) {
            state.rollback(checkpoint);
        }
        matched
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        self.first.can_filter_sync() && self.second.can_filter_sync()
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, state: &mut PathState<'_>) -> Option<bool> {
        if !self.can_filter_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        let matched = match self.first.filter_sync(req, state) {
            Some(true) => self.second.filter_sync(req, state),
            other => other,
        };
        if matched != Some(true) {
            state.rollback(checkpoint);
        }
        matched
    }

    #[inline]
    async fn filter(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_sync(req, state) {
            Some(matched) => matched,
            None => self.first.filter(req, state).await,
        };
        let matched = if first {
            match self.second.filter_sync(req, state) {
                Some(matched) => matched,
                None => self.second.filter(req, state).await,
            }
        } else {
            false
        };
        if matched {
            true
        } else {
            state.rollback(checkpoint);
            false
        }
    }

    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        self.first.can_filter_head_fallback_sync() && self.second.can_filter_head_fallback_sync()
    }

    #[inline]
    fn filter_head_fallback_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
    ) -> Option<bool> {
        if !self.can_filter_head_fallback_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        let matched = match self.first.filter_head_fallback_sync(req, state) {
            Some(true) => self.second.filter_head_fallback_sync(req, state),
            other => other,
        };
        if matched != Some(true) {
            state.rollback(checkpoint);
        }
        matched
    }

    #[inline]
    async fn filter_head_fallback(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.first.filter_head_fallback_sync(req, state) {
            Some(matched) => matched,
            None => self.first.filter_head_fallback(req, state).await,
        };
        let matched = if first {
            match self.second.filter_head_fallback_sync(req, state) {
                Some(matched) => matched,
                None => self.second.filter_head_fallback(req, state).await,
            }
        } else {
            false
        };
        if matched {
            true
        } else {
            state.rollback(checkpoint);
            false
        }
    }
}

#[derive(Clone, Copy)]
pub struct AndThen<T, F> {
    pub(super) filter: T,
    pub(super) callback: F,
}

#[async_trait]
impl<T, F> Filter for AndThen<T, F>
where
    T: Filter,
    F: for<'a> Fn(&mut Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
{
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(None)
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        self.filter.can_filter_sync()
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, state: &mut PathState<'_>) -> Option<bool> {
        if !self.can_filter_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.filter.filter_sync(req, state) {
            Some(true) => {
                if (self.callback)(req, state) {
                    Some(true)
                } else {
                    state.rollback(checkpoint);
                    Some(false)
                }
            }
            Some(false) => {
                state.rollback(checkpoint);
                Some(false)
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.filter.filter_sync(req, state) {
            Some(matched) => matched,
            None => self.filter.filter(req, state).await,
        };
        if first && (self.callback)(req, state) {
            true
        } else {
            state.rollback(checkpoint);
            false
        }
    }

    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        self.filter.can_filter_head_fallback_sync()
    }

    #[inline]
    fn filter_head_fallback_sync(
        &self,
        req: &mut Request,
        state: &mut PathState<'_>,
    ) -> Option<bool> {
        if !self.can_filter_head_fallback_sync() {
            return None;
        }
        let checkpoint = state.checkpoint();
        match self.filter.filter_head_fallback_sync(req, state) {
            Some(true) => {
                if (self.callback)(req, state) {
                    Some(true)
                } else {
                    state.rollback(checkpoint);
                    Some(false)
                }
            }
            Some(false) => {
                state.rollback(checkpoint);
                Some(false)
            }
            None => {
                state.rollback(checkpoint);
                None
            }
        }
    }

    #[inline]
    async fn filter_head_fallback(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        let checkpoint = state.checkpoint();
        let first = match self.filter.filter_head_fallback_sync(req, state) {
            Some(matched) => matched,
            None => self.filter.filter_head_fallback(req, state).await,
        };
        if first && (self.callback)(req, state) {
            true
        } else {
            state.rollback(checkpoint);
            false
        }
    }
}

impl<T, F> fmt::Debug for AndThen<T, F> {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "opt:and_then")
    }
}

#[cfg(test)]
mod tests {
    use crate::routing::{Filter, PathState, filters};
    use crate::test::TestClient;

    #[tokio::test]
    async fn or_retries_from_the_original_path() {
        let filter = filters::path("a")
            .and(filters::get())
            .or(filters::path("a").and(filters::post()));
        let mut req = TestClient::post("http://localhost/a").build();
        let mut state = PathState::from_borrowed_path("/a");
        assert!(filter.filter(&mut req, &mut state).await);
        assert!(state.is_ended());
    }

    #[tokio::test]
    async fn or_discards_failed_captures() {
        let filter = filters::path("{leaked}/wrong").or(filters::path("{actual}/right"));
        let mut req = TestClient::get("http://localhost/alice/right").build();
        let mut state = PathState::from_borrowed_path("/alice/right");
        assert!(filter.filter(&mut req, &mut state).await);
        assert!(!state.params.contains_key("leaked"));
        assert_eq!(state.params["actual"], "alice");
        #[cfg(feature = "matched-path")]
        assert_eq!(state.matched_parts, ["{actual}", "right"]);
    }

    #[tokio::test]
    async fn or_rolls_back_failed_wildcard_captures() {
        let filter = filters::path("{**ignored}")
            .and(filters::post())
            .or(filters::path("{**actual}").and(filters::get()));
        let mut req = TestClient::get("http://localhost/some/path").build();
        let mut state = PathState::from_borrowed_path("/some/path");
        assert!(filter.filter(&mut req, &mut state).await);
        assert!(!state.params.contains_key("ignored"));
        assert_eq!(state.params.tail(), Some("some/path"));
        assert_eq!(state.params["actual"], "some/path");
    }

    #[tokio::test]
    async fn failed_composites_restore_ancestor_captures() {
        let mut req = TestClient::get("http://localhost/alice/edit").build();
        let mut state = PathState::from_borrowed_path("/alice/edit");
        assert!(filters::path("{id}").filter(&mut req, &mut state).await);
        let before = state.clone();
        let filter = filters::path("{id}").and(filters::post());
        assert!(!filter.filter(&mut req, &mut state).await);
        assert_eq!(state, before);

        let filter = filters::path("{id}").and_then(|_, _| false);
        assert!(!filter.filter(&mut req, &mut state).await);
        assert_eq!(state, before);

        let filter = filters::path("{id}/missing")
            .or_else(|_, state| state.pick() == Some("edit") && state.params["id"] == "alice");
        assert!(filter.filter(&mut req, &mut state).await);
        assert_eq!(state, before);
    }

    #[tokio::test]
    async fn failed_alternatives_restore_the_input_state() {
        let mut req = TestClient::get("http://localhost/alice").build();
        let mut state = PathState::from_borrowed_path("/alice");
        let before = state.clone();
        let filter = filters::path("{first}")
            .and(filters::post())
            .or(filters::path("{second}").and(filters::delete()));
        assert!(!filter.filter(&mut req, &mut state).await);
        assert_eq!(state, before);

        let filter = filters::path("{id}/missing").or_else(|_, state| {
            state.forward(1);
            false
        });
        assert!(!filter.filter(&mut req, &mut state).await);
        assert_eq!(state, before);

        assert!(!filters::path("{id}/missing").detect(&mut state));
        assert_eq!(state, before);
    }

    #[tokio::test]
    async fn sync_fallback_to_async_filter_rolls_back_intermediate_captures() {
        #[derive(Debug, Clone, Copy)]
        struct AsyncOnly(bool);

        #[crate::async_trait]
        impl Filter for AsyncOnly {
            async fn filter(&self, _req: &mut crate::Request, _path: &mut PathState<'_>) -> bool {
                self.0
            }
        }

        let router = crate::Router::new()
            .push(
                crate::Router::with_filter(filters::path("{id}/sub").and(AsyncOnly(true)))
                    .get(crate::handler::empty()),
            )
            .push(
                crate::Router::with_filter(
                    filters::path("{wrong}/nope").or(filters::path("{right}").and(AsyncOnly(true))),
                )
                .get(crate::handler::empty()),
            );

        let mut req = TestClient::get("http://localhost/42/sub").build();
        let mut state = PathState::from_borrowed_path("/42/sub");
        assert!(router.detect(&mut req, &mut state).await.is_some());
        assert_eq!(state.params["id"], "42");

        let mut req = TestClient::get("http://localhost/ok").build();
        let mut state = PathState::from_borrowed_path("/ok");
        assert!(router.detect(&mut req, &mut state).await.is_some());
        assert!(!state.params.contains_key("wrong"));
        assert_eq!(state.params["right"], "ok");

        // Side-effectful synchronous filters preceding an async-only filter must
        // execute only once, never replayed on async fallback.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let and_calls = Arc::new(AtomicUsize::new(0));
        let and_counter = Arc::clone(&and_calls);
        let or_calls = Arc::new(AtomicUsize::new(0));
        let or_counter = Arc::clone(&or_calls);

        fn fn_filter<F>(f: F) -> crate::routing::FnFilter<F>
        where
            F: for<'a> Fn(&mut crate::Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
        {
            crate::routing::FnFilter(f)
        }

        let side_effect_router = crate::Router::new()
            .push(
                crate::Router::with_filter(
                    filters::path("and")
                        .and(fn_filter(move |req, _| {
                            and_counter.fetch_add(1, Ordering::SeqCst);
                            req.headers_mut().remove("x-once").is_some()
                        }))
                        .and(AsyncOnly(true)),
                )
                .get(crate::handler::empty()),
            )
            .push(
                crate::Router::with_filter(
                    filters::path("or").and(
                        fn_filter(move |req, _| {
                            or_counter.fetch_add(1, Ordering::SeqCst);
                            req.headers_mut().remove("x-missing").is_some()
                        })
                        .or(AsyncOnly(true)),
                    ),
                )
                .get(crate::handler::empty()),
            );

        let mut req = TestClient::get("http://localhost/and")
            .add_header("x-once", "1", true)
            .build();
        let mut state = PathState::from_borrowed_path("/and");
        assert!(
            side_effect_router
                .detect(&mut req, &mut state)
                .await
                .is_some()
        );
        assert_eq!(and_calls.load(Ordering::SeqCst), 1);

        let mut req = TestClient::get("http://localhost/or").build();
        let mut state = PathState::from_borrowed_path("/or");
        assert!(
            side_effect_router
                .detect(&mut req, &mut state)
                .await
                .is_some()
        );
        assert_eq!(or_calls.load(Ordering::SeqCst), 1);
    }
}
