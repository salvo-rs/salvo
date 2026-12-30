use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use crate::http::{Request, Response, StatusCode};
use crate::{ConnCtrl, Depot, Handler};

#[derive(Default)]
pub(crate) enum HandlerChain {
    #[default]
    Empty,
    Shared(Arc<[Arc<dyn Handler>]>),
    Owned(Vec<Arc<dyn Handler>>),
}

impl HandlerChain {
    #[inline]
    fn as_slice(&self) -> &[Arc<dyn Handler>] {
        match self {
            Self::Empty => &[],
            Self::Shared(slice) => slice,
            Self::Owned(vec) => vec,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.as_slice().len()
    }
}

/// Controls execution of a matched handler chain.
///
/// When a request arrives, [`Router`] matches it against the routing tree. Salvo
/// then collects the matched goal handler and all middleware handlers from the
/// matched route branch. Handlers in that list are executed in order.
///
/// Most middleware only needs to read or write request state and then return.
/// Use [`FlowCtrl::call_next`] for around-style middleware that needs to run
/// logic after later handlers have finished, or [`FlowCtrl::skip_rest`] to stop
/// the remaining handlers.
///
/// A stamped response skips the remaining handlers in a regular flow. A handler
/// that sets a successful status and returns without calling
/// [`FlowCtrl::call_next`] also ends the flow. Call [`FlowCtrl::call_next`]
/// explicitly when setting a successful status ahead of downstream handlers.
///
/// # Replacing a controller
///
/// Delegation state belongs to the controller. Replacing `*ctrl` also replaces
/// that state. A call to [`FlowCtrl::call_next`] on the old controller does
/// not carry over, and a saved controller can bring its own delegation state.
/// Running a separate local chain does not delegate on the supplied controller.
///
/// To run pending handlers after setting a successful status, install the
/// replacement first, then call [`FlowCtrl::call_next`] on it. To discard
/// the remaining handlers explicitly, call [`FlowCtrl::skip_rest`] on it.
///
/// # Example
///
/// ```
/// use salvo_core::http::header::{HeaderValue, SERVER};
/// use salvo_core::prelude::*;
///
/// #[handler]
/// async fn add_server_header(
///     req: &mut Request,
///     depot: &mut Depot,
///     res: &mut Response,
///     ctrl: &mut FlowCtrl,
/// ) {
///     ctrl.call_next(req, depot, res).await;
///     if !ctrl.is_ceased() {
///         res.headers_mut()
///             .insert(SERVER, HeaderValue::from_static("salvo"));
///     }
/// }
/// ```
///
/// [`Router`]: crate::routing::Router
#[derive(Default)]
pub struct FlowCtrl {
    catching: Option<bool>,
    baseline_status: Option<StatusCode>,
    default_goal_status_ok: bool,
    is_ceased: bool,
    is_skipped: bool,
    delegated: bool,
    pub(crate) cursor: usize,
    pub(crate) handlers: HandlerChain,
    conn: ConnCtrl,
}

impl Debug for FlowCtrl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowCtrl")
            .field("catching", &self.catching)
            .field("is_ceased", &self.is_ceased)
            .field("cursor", &self.cursor)
            .finish()
    }
}

impl FlowCtrl {
    /// Creates a new `FlowCtrl`.
    #[inline]
    #[must_use]
    pub fn new(handlers: Vec<Arc<dyn Handler>>) -> Self {
        Self::with_conn(handlers, ConnCtrl::new())
    }

    /// Creates a handler flow bound to an existing connection control.
    #[inline]
    #[must_use]
    pub(crate) fn with_conn(handlers: Vec<Arc<dyn Handler>>, conn: ConnCtrl) -> Self {
        Self {
            catching: None,
            baseline_status: None,
            default_goal_status_ok: false,
            is_ceased: false,
            is_skipped: false,
            delegated: false,
            cursor: 0,
            handlers: HandlerChain::Owned(handlers),
            conn,
        }
    }

    /// Creates a handler flow from a pre-flattened shared handler slice without allocating.
    #[inline]
    #[must_use]
    pub(crate) fn with_chain(chain: Arc<[Arc<dyn Handler>]>, conn: ConnCtrl) -> Self {
        Self {
            catching: None,
            baseline_status: None,
            default_goal_status_ok: true,
            is_ceased: false,
            is_skipped: false,
            delegated: false,
            cursor: 0,
            handlers: HandlerChain::Shared(chain),
            conn,
        }
    }

    /// Creates a handler flow for [`Catcher`](crate::catcher::Catcher) execution.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn for_catcher(handlers: Vec<Arc<dyn Handler>>, conn: ConnCtrl) -> Self {
        Self {
            catching: Some(true),
            baseline_status: None,
            default_goal_status_ok: false,
            is_ceased: false,
            is_skipped: false,
            delegated: false,
            cursor: 0,
            handlers: HandlerChain::Owned(handlers),
            conn,
        }
    }

    /// Creates a handler flow for [`Catcher`](crate::catcher::Catcher) execution
    /// from a pre-flattened shared handler slice without allocating.
    #[inline]
    #[must_use]
    pub(crate) fn for_catcher_chain(chain: Arc<[Arc<dyn Handler>]>, conn: ConnCtrl) -> Self {
        Self {
            catching: Some(true),
            baseline_status: None,
            default_goal_status_ok: false,
            is_ceased: false,
            is_skipped: false,
            delegated: false,
            cursor: 0,
            handlers: HandlerChain::Shared(chain),
            conn,
        }
    }

    /// Creates a service middleware flow when a fallback error status has already
    /// been populated on the response before middleware runs.
    #[inline]
    #[must_use]
    pub(crate) fn with_baseline_chain(
        chain: Arc<[Arc<dyn Handler>]>,
        conn: ConnCtrl,
        baseline: StatusCode,
    ) -> Self {
        Self {
            catching: Some(false),
            baseline_status: Some(baseline),
            default_goal_status_ok: false,
            is_ceased: false,
            is_skipped: false,
            delegated: false,
            cursor: 0,
            handlers: HandlerChain::Shared(chain),
            conn,
        }
    }

    pub(crate) fn splice_at_cursor(&mut self, hoops: &[Arc<dyn Handler>], inner: Arc<dyn Handler>) {
        let existing = self.handlers.as_slice();
        let split_at = self.cursor.min(existing.len());
        let mut combined = Vec::with_capacity(existing.len() + hoops.len() + 1);
        combined.extend_from_slice(&existing[..split_at]);
        combined.extend(hoops.iter().cloned());
        combined.push(inner);
        combined.extend_from_slice(&existing[split_at..]);
        self.handlers = HandlerChain::Owned(combined);
    }

    #[inline]
    fn should_skip_stamped(&self, res: &Response) -> bool {
        if self.catching.unwrap_or_default() || !res.is_stamped() {
            return false;
        }
        match self.baseline_status {
            None => true,
            Some(baseline) => {
                res.status_modified || res.status_code != Some(baseline) || !res.body.is_none()
            }
        }
    }

    #[inline]
    fn should_skip_after_handler(
        &self,
        res: &Response,
        called_next: bool,
        handler_modified_status: bool,
    ) -> bool {
        if self.catching.unwrap_or_default() {
            return false;
        }
        if self.should_skip_stamped(res) {
            return true;
        }
        if called_next {
            return false;
        }
        handler_modified_status && res.status_code.is_some_and(|status| status.is_success())
    }

    // Tuple members and top-level handlers share the same status and delegation rules.
    pub(crate) async fn call_handler(
        &mut self,
        handler: &dyn Handler,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
    ) -> bool {
        if self.is_skipped || self.should_skip_stamped(res) {
            return true;
        }

        let previous_status = res.status_code;
        let previous_status_modified = std::mem::take(&mut res.status_modified);
        let previous_delegated = std::mem::take(&mut self.delegated);
        handler.handle(req, depot, res, self).await;
        let status_modified = res.status_modified || res.status_code != previous_status;
        let called_next = self.delegated;
        // Check this handler in isolation, then propagate delegation to enclosing tuples.
        self.delegated |= previous_delegated;
        res.status_modified |= previous_status_modified;

        if self.should_skip_after_handler(res, called_next, status_modified) {
            self.skip_rest();
        }
        self.is_skipped
    }

    /// Returns the control for the connection serving this handler flow.
    #[inline]
    #[must_use]
    pub fn conn(&self) -> &ConnCtrl {
        &self.conn
    }
    /// Returns whether this flow is executing [`Catcher`](crate::catcher::Catcher)
    /// error handlers.
    #[inline]
    #[must_use]
    pub fn is_catching(&self) -> bool {
        self.catching.unwrap_or_default()
    }
    /// Returns whether there is another handler in the chain.
    #[inline]
    #[must_use]
    pub fn has_next(&self) -> bool {
        self.cursor < self.handlers.len()
    }

    /// Runs the next handler in the chain.
    ///
    /// Returns `true` if this call ran at least one handler, even if a handler
    /// moved or replaced the controller. Returns `false` if no handler ran.
    ///
    /// **NOTE**: If the response is already in a terminal state (an error or
    /// redirection status code, as reported by [`Response::is_stamped`]) when this
    /// method is called — or becomes terminal after a handler runs — the remaining
    /// handlers are skipped. The first call to `call_next` latches whether catcher
    /// mode is active, so subsequent calls behave consistently within the same
    /// request.
    ///
    /// [`Response::is_stamped`]: crate::http::Response::is_stamped
    #[inline]
    pub async fn call_next(
        &mut self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
    ) -> bool {
        self.delegated = true;
        if self.catching.is_none() {
            self.catching = Some(res.is_stamped());
        }
        if self.should_skip_stamped(res) {
            self.skip_rest();
            return false;
        }
        let mut ran = false;
        while self.cursor < self.handlers.len() {
            let was_last_before_call = self.cursor + 1 == self.handlers.len();
            let handler = self.handlers.as_slice()[self.cursor].clone();
            self.cursor += 1;
            ran = true;
            let skipped = self.call_handler(handler.as_ref(), req, depot, res).await;
            if was_last_before_call
                && self.default_goal_status_ok
                && self.cursor == self.handlers.len()
                && res.status_code.is_none()
            {
                res.status_code = Some(StatusCode::OK);
            }
            if skipped {
                break;
            }
        }
        ran
    }

    /// Skip all remaining handlers.
    ///
    /// This only exhausts the remaining chain — it does **not** mark the flow as
    /// ceased: an upstream around-style middleware that checks
    /// [`is_ceased`](FlowCtrl::is_ceased) after [`call_next`](FlowCtrl::call_next)
    /// will still run its post-processing. Call [`cease`](FlowCtrl::cease) instead
    /// when that post-processing must be suppressed too.
    #[inline]
    pub fn skip_rest(&mut self) {
        self.is_skipped = true;
        self.cursor = self.handlers.len()
    }

    /// Checks whether the handler chain has been ceased.
    ///
    /// This flag is only set by an explicit [`cease`](FlowCtrl::cease) call —
    /// neither [`skip_rest`](FlowCtrl::skip_rest) nor the automatic skip on
    /// terminal ("stamped") responses sets it.
    ///
    /// **Note:** around-style middleware should check this after
    /// [`FlowCtrl::call_next`] and skip post-processing when it returns `true`.
    #[inline]
    #[must_use]
    pub fn is_ceased(&self) -> bool {
        self.is_ceased
    }
    /// Ceases the remaining handler chain.
    ///
    /// This marks the flow as ceased and skips all remaining handlers. Middleware
    /// that has already called [`FlowCtrl::call_next`] should still check
    /// [`FlowCtrl::is_ceased`] before running any post-processing.
    #[inline]
    pub fn cease(&mut self) {
        self.skip_rest();
        self.is_ceased = true;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::prelude::*;
    use crate::routing::FlowCtrl;
    use crate::{Depot, Handler, Request, Response};

    #[handler]
    async fn stash(depot: &mut Depot, ctrl: &mut FlowCtrl) {
        depot.insert_typed(std::mem::take(ctrl));
    }

    #[tokio::test]
    async fn call_next_reports_a_handler_that_takes_the_controller() {
        let mut ctrl = FlowCtrl::new(vec![Arc::new(stash)]);
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();

        assert!(ctrl.call_next(&mut req, &mut depot, &mut res).await);
        assert!(depot.remove_typed::<FlowCtrl>().is_ok());
        assert!(!ctrl.call_next(&mut req, &mut depot, &mut res).await);
    }

    #[tokio::test]
    async fn successful_status_uses_the_replacement_controllers_delegation_state() {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Delegate {
            Never,
            BeforeReplacement,
            AfterReplacement,
        }

        #[handler]
        async fn around(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            ctrl.call_next(req, depot, res).await;
        }

        #[handler]
        async fn tail(res: &mut Response) {
            res.status_code(StatusCode::CREATED);
        }

        #[handler]
        async fn replace(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            let (inner, delegate) = *depot.get_typed::<(usize, Delegate)>().unwrap();
            let mut handlers = vec![Arc::new(around) as Arc<dyn Handler>; inner];
            handlers.push(Arc::new(stash));
            handlers.push(Arc::new(tail));
            let mut local = FlowCtrl::new(handlers);
            assert!(local.call_next(req, depot, res).await);

            if delegate == Delegate::BeforeReplacement {
                // Delegation on the exhausted original chain must not run the new tail.
                assert!(!ctrl.call_next(req, depot, res).await);
            }
            tokio::task::yield_now().await;
            *ctrl = depot.remove_typed::<FlowCtrl>().ok().unwrap();
            assert!(ctrl.has_next());
            res.status_code(StatusCode::OK);
            if delegate == Delegate::AfterReplacement {
                assert!(ctrl.call_next(req, depot, res).await);
            }
        }

        for inner in 0..5usize {
            for outer in 0..4 {
                for (delegate, expected) in [
                    (Delegate::Never, StatusCode::OK),
                    (Delegate::BeforeReplacement, StatusCode::OK),
                    (Delegate::AfterReplacement, StatusCode::CREATED),
                ] {
                    let mut handlers = vec![Arc::new(around) as Arc<dyn Handler>; outer];
                    handlers.push(Arc::new(replace));
                    let mut ctrl = FlowCtrl::new(handlers);
                    let mut depot = Depot::new();
                    depot.insert_typed((inner, delegate));
                    let mut res = Response::new();
                    assert!(
                        ctrl.call_next(&mut Request::new(), &mut depot, &mut res)
                            .await
                    );
                    assert_eq!(
                        res.status_code,
                        Some(expected),
                        "inner={inner}, outer={outer}, delegate={delegate:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn tuple_members_do_not_inherit_delegation_from_siblings() {
        #[handler]
        async fn around(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.status_code(StatusCode::OK);
            assert!(!ctrl.call_next(req, depot, res).await);
        }

        #[handler]
        async fn finish() -> StatusCode {
            StatusCode::NO_CONTENT
        }

        #[handler]
        async fn unexpected() {
            panic!("the next tuple member must be skipped after a non-delegating 204");
        }

        let mut ctrl = FlowCtrl::new(vec![Arc::new(((around, finish), unexpected))]);
        let mut res = Response::new();
        assert!(
            ctrl.call_next(&mut Request::new(), &mut Depot::new(), &mut res)
                .await
        );
        assert_eq!(res.status_code, Some(StatusCode::NO_CONTENT));
    }

    #[tokio::test]
    async fn test_reentrant_call_next() {
        #[handler]
        async fn around_a(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("enter_a");
            assert!(ctrl.call_next(req, depot, res).await);
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("exit_a");
        }

        #[handler]
        async fn around_b(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("enter_b");
            assert!(ctrl.call_next(req, depot, res).await);
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("exit_b");
        }

        #[handler]
        async fn goal(res: &mut Response, depot: &mut Depot) {
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("goal");
            res.status_code(StatusCode::OK);
        }

        let order: Vec<&str> = Vec::new();
        let handlers: Vec<Arc<dyn Handler>> =
            vec![Arc::new(around_a), Arc::new(around_b), Arc::new(goal)];

        let mut req = Request::new();
        let mut depot = Depot::new();
        depot.insert_typed(order);
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(handlers);
        let ran = ctrl.call_next(&mut req, &mut depot, &mut res).await;

        assert!(ran);
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert!(!ctrl.has_next());
        assert_eq!(
            depot.get_typed::<Vec<&str>>().unwrap(),
            &["enter_a", "enter_b", "goal", "exit_b", "exit_a"]
        );
    }

    #[tokio::test]
    async fn test_empty_handler_chain() {
        let handlers: Vec<Arc<dyn Handler>> = Vec::new();
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(handlers);
        assert!(!ctrl.call_next(&mut req, &mut depot, &mut res).await);
        assert!(!ctrl.has_next());
    }

    #[tokio::test]
    async fn macro_handler_can_abort_connection() {
        #[handler]
        async fn abort(conn: &mut ConnCtrl) {
            conn.abort();
        }

        let conn = ConnCtrl::new();
        let mut ctrl = FlowCtrl::with_conn(vec![Arc::new(abort)], conn.clone());
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();

        assert!(ctrl.call_next(&mut req, &mut depot, &mut res).await);
        assert!(conn.is_aborted());
    }

    #[tokio::test]
    async fn clearing_status_keeps_the_handler_chain_running() {
        #[handler]
        async fn clear_status(res: &mut Response) {
            res.status_code = None;
        }

        #[handler]
        async fn goal(res: &mut Response) {
            res.status_code(StatusCode::CREATED);
        }

        let mut res = Response::new();
        res.status_code(StatusCode::OK);
        let mut ctrl = FlowCtrl::new(vec![Arc::new(clear_status), Arc::new(goal)]);
        ctrl.call_next(&mut Request::new(), &mut Depot::new(), &mut res)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::CREATED));
    }

    #[tokio::test]
    async fn early_2xx_status_hoop_short_circuits_without_manual_skip_rest() {
        #[handler]
        async fn early_no_content(res: &mut Response, depot: &mut Depot) {
            depot
                .get_typed_mut::<Vec<&str>>()
                .unwrap()
                .push("early_204");
            res.status_code(StatusCode::NO_CONTENT);
        }

        #[handler]
        async fn early_ok(depot: &mut Depot) -> (StatusCode, &'static str) {
            depot
                .get_typed_mut::<Vec<&str>>()
                .unwrap()
                .push("early_200");
            (StatusCode::OK, "cached-response")
        }

        #[handler]
        async fn header_only(res: &mut Response, depot: &mut Depot) {
            depot
                .get_typed_mut::<Vec<&str>>()
                .unwrap()
                .push("header_only");
            res.headers_mut()
                .insert("x-hoop", crate::http::HeaderValue::from_static("1"));
        }

        #[handler]
        async fn goal(depot: &mut Depot) -> &'static str {
            depot.get_typed_mut::<Vec<&str>>().unwrap().push("goal");
            "goal-response"
        }

        // 1. Explicit 204 status without `call_next` or `skip_rest` stops before `goal`.
        let mut depot = Depot::new();
        depot.insert_typed(Vec::<&str>::new());
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![Arc::new(early_no_content), Arc::new(goal)]);
        assert!(
            ctrl.call_next(&mut Request::new(), &mut depot, &mut res)
                .await
        );
        assert_eq!(res.status_code, Some(StatusCode::NO_CONTENT));
        assert_eq!(depot.get_typed::<Vec<&str>>().unwrap(), &["early_204"]);

        // 2. Explicit 200 OK status without `call_next` or `skip_rest` stops before `goal`.
        let mut depot = Depot::new();
        depot.insert_typed(Vec::<&str>::new());
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![Arc::new(early_ok), Arc::new(goal)]);
        assert!(
            ctrl.call_next(&mut Request::new(), &mut depot, &mut res)
                .await
        );
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(depot.get_typed::<Vec<&str>>().unwrap(), &["early_200"]);

        // 3. Header-only before-middleware still advances to `goal`.
        let mut depot = Depot::new();
        depot.insert_typed(Vec::<&str>::new());
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![Arc::new(header_only), Arc::new(goal)]);
        assert!(
            ctrl.call_next(&mut Request::new(), &mut depot, &mut res)
                .await
        );
        assert_eq!(
            depot.get_typed::<Vec<&str>>().unwrap(),
            &["header_only", "goal"]
        );

        // 4. Around-style middleware setting 200 OK before `call_next` still allows
        // downstream header-only middleware to advance to `goal`.
        #[handler]
        async fn around_ok(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            depot
                .get_typed_mut::<Vec<&str>>()
                .unwrap()
                .push("around_ok");
            res.status_code(StatusCode::OK);
            ctrl.call_next(req, depot, res).await;
        }

        let mut depot = Depot::new();
        depot.insert_typed(Vec::<&str>::new());
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![
            Arc::new(around_ok),
            Arc::new(header_only),
            Arc::new(goal),
        ]);
        assert!(
            ctrl.call_next(&mut Request::new(), &mut depot, &mut res)
                .await
        );
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(
            depot.get_typed::<Vec<&str>>().unwrap(),
            &["around_ok", "header_only", "goal"]
        );
    }
}
