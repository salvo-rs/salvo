use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use http::Method;
use smallvec::SmallVec;

use super::filters::{HostFilter, MethodFilter, PathFilter};
use super::{FilterInfo, PathState, Router};
use crate::{Handler, Request};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WildcardMode {
    /// `{**rest}` or `{*rest}`: 0 or more segments (including empty).
    Any,
    /// `{*+rest}`: non-empty remaining tail.
    NonEmpty,
    /// `{*?rest}`: at most 1 remaining segment (0 or 1).
    AtMostOne,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CompiledSegment {
    Literal(Box<str>),
    Param(Box<str>),
    CatchAll { name: Box<str>, mode: WildcardMode },
}

#[derive(Clone)]
pub(crate) struct CompiledLeaf {
    pub(crate) order: usize,
    pub(crate) method: Option<Method>,
    /// Pre-flattened `[service_hoops..., route_hoops..., default_status_ok, goal]` for `Service`.
    pub(crate) service_chain: Arc<[Arc<dyn Handler>]>,
    #[cfg(feature = "matched-path")]
    pub(crate) matched_path: Arc<str>,
}

#[derive(Clone)]
struct CatchAllBranch {
    min_order: usize,
    name: Box<str>,
    mode: WildcardMode,
    leaves: Vec<CompiledLeaf>,
}

#[derive(Clone)]
struct TrieNode {
    min_order: usize,
    literals: HashMap<Box<str>, Self>,
    params: Vec<(Box<str>, Self)>,
    catch_all_branches: Vec<CatchAllBranch>,
    leaves: Vec<CompiledLeaf>,
}

impl TrieNode {
    fn new() -> Self {
        Self {
            min_order: usize::MAX,
            literals: HashMap::new(),
            params: Vec::new(),
            catch_all_branches: Vec::new(),
            leaves: Vec::new(),
        }
    }

    fn record_order(&mut self, order: usize) {
        if order < self.min_order {
            self.min_order = order;
        }
    }
}

/// Immutable path-segment trie compiled from a declarative [`Router`] tree.
///
/// Resolves route matching, `HEAD` -> `GET` fallback, and `405 Allow` discovery in a single
/// trie traversal without per-request middleware chain `Vec` allocations or
/// `matched_parts.join("/")` string allocations.
#[derive(Clone)]
pub(crate) struct CompiledRouter {
    root: TrieNode,
    hosts: HashMap<String, TrieNode>,
    missing_host: Option<Box<TrieNode>>,
    pub(crate) routes: usize,
}

pub(crate) enum CompiledServiceMatch<'a> {
    Matched(&'a CompiledLeaf),
    MethodNotAllowed(Vec<Method>),
    NotFound,
}

#[derive(Clone)]
enum CaptureKind<'a> {
    None,
    Tail { depth: usize, name: &'a str },
}

#[derive(Clone)]
struct WinningMatch<'a> {
    leaf: &'a CompiledLeaf,
    params: SmallVec<[(&'a str, usize); 8]>,
    capture: CaptureKind<'a>,
}

enum NextStep<'a> {
    Literal(&'a TrieNode),
    Param(&'a str, &'a TrieNode),
    CatchAll(&'a CatchAllBranch),
}

impl<'a> NextStep<'a> {
    #[inline]
    fn min_order(&self) -> usize {
        match self {
            Self::Literal(node) | Self::Param(_, node) => node.min_order,
            Self::CatchAll(branch) => branch.min_order,
        }
    }
}

pub(super) fn service_chain(
    service_hoops: &[Arc<dyn Handler>],
    hoops: &[Arc<dyn Handler>],
    default_ok: Option<&Arc<dyn Handler>>,
    goal: &Arc<dyn Handler>,
) -> Arc<[Arc<dyn Handler>]> {
    service_hoops
        .iter()
        .chain(hoops)
        .chain(default_ok)
        .chain([goal])
        .cloned()
        .collect()
}

impl CompiledRouter {
    pub(crate) fn host_count(&self) -> usize {
        self.hosts.len()
    }

    pub(crate) fn try_compile(
        router: &Router,
        service_hoops: &[Arc<dyn Handler>],
        default_ok: Option<&Arc<dyn Handler>>,
    ) -> Option<Self> {
        let mut compiled = Self {
            root: TrieNode::new(),
            hosts: HashMap::new(),
            missing_host: None,
            routes: 0,
        };
        let mut next_order = 0usize;
        let mut segments = Vec::new();
        let mut hoops = Vec::new();
        Self::compile_node(
            router,
            &mut compiled,
            None,
            &mut next_order,
            None,
            &mut segments,
            &mut hoops,
            service_hoops,
            default_ok,
        )?;
        compiled.routes = next_order;
        Some(compiled)
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_node<'a>(
        router: &'a Router,
        compiled: &mut Self,
        mut host: Option<&'a HostFilter>,
        next_order: &mut usize,
        inherited_method: Option<Method>,
        segments: &mut Vec<CompiledSegment>,
        hoops: &mut Vec<Arc<dyn Handler>>,
        service_hoops: &[Arc<dyn Handler>],
        default_ok: Option<&Arc<dyn Handler>>,
    ) -> Option<()> {
        let seg_checkpoint = segments.len();
        let hoop_checkpoint = hoops.len();
        let mut current_method = inherited_method;
        let mut unreachable_method = false;

        for filter in &router.filters {
            let kind = filter.type_id();
            if kind == TypeId::of::<MethodFilter>() {
                let FilterInfo::Method(candidate) = filter.info() else {
                    return None;
                };
                if let Some(prev) = &current_method {
                    if prev != candidate {
                        unreachable_method = true;
                    }
                } else {
                    current_method = Some(candidate);
                }
            } else if kind == TypeId::of::<HostFilter>() {
                // Intersecting multiple host constraints (including fallback)
                // is handled by the ordered partial matcher.
                if host.is_some() {
                    return None;
                }
                host = Some(filter.as_any()?.downcast_ref::<HostFilter>()?);
            } else if kind == TypeId::of::<PathFilter>() {
                let path_filter = filter.as_any()?.downcast_ref::<PathFilter>()?;
                let parsed = path_filter.compilable_segments()?;
                // A catch-all must remain the terminal segment across nested routers.
                if segments
                    .last()
                    .is_some_and(|seg| matches!(seg, CompiledSegment::CatchAll { .. }))
                    && !parsed.is_empty()
                {
                    return None;
                }
                segments.extend(parsed);
            } else {
                return None;
            }
        }

        if unreachable_method {
            segments.truncate(seg_checkpoint);
            return Some(());
        }

        hoops.extend(router.hoops.iter().cloned());

        for child in &router.routers {
            Self::compile_node(
                child,
                compiled,
                host,
                next_order,
                current_method.clone(),
                segments,
                hoops,
                service_hoops,
                default_ok,
            )?;
        }

        if let Some(goal) = &router.goal {
            // Duplicate parameter names across nested routers have non-trivial overwrite
            // vs wildcard rules unless the last segment is a catch-all reusing an ancestor
            // name; `insert_tracked` and `capture_tail` handle both in order.
            let order = *next_order;
            *next_order += 1;

            #[cfg(feature = "matched-path")]
            let matched_path: Arc<str> = {
                let mut template = String::new();
                for (idx, seg) in segments.iter().enumerate() {
                    if idx > 0 {
                        template.push('/');
                    }
                    match seg {
                        CompiledSegment::Literal(lit) => template.push_str(lit),
                        CompiledSegment::Param(name) | CompiledSegment::CatchAll { name, .. } => {
                            template.push('{');
                            template.push_str(name);
                            template.push('}');
                        }
                    }
                }
                Arc::from(template)
            };

            let service_chain = service_chain(service_hoops, hoops, default_ok, goal);
            let leaf = CompiledLeaf {
                order,
                method: current_method,
                service_chain,
                #[cfg(feature = "matched-path")]
                matched_path,
            };

            if let Some(host) = host {
                if host.fallback {
                    let missing = compiled
                        .missing_host
                        .get_or_insert_with(|| Box::new(TrieNode::new()));
                    Self::insert_leaf(missing, segments, leaf.clone());
                }
                let root = compiled
                    .hosts
                    .entry(host.host.to_ascii_lowercase())
                    .or_insert_with(TrieNode::new);
                Self::insert_leaf(root, segments, leaf);
            } else {
                Self::insert_leaf(&mut compiled.root, segments, leaf);
            }
        }

        hoops.truncate(hoop_checkpoint);
        segments.truncate(seg_checkpoint);
        Some(())
    }

    fn insert_leaf(root: &mut TrieNode, segments: &[CompiledSegment], leaf: CompiledLeaf) {
        let order = leaf.order;
        let mut node = root;
        node.record_order(order);

        for (idx, seg) in segments.iter().enumerate() {
            match seg {
                CompiledSegment::Literal(lit) => {
                    node = node
                        .literals
                        .entry(lit.clone())
                        .or_insert_with(TrieNode::new);
                    node.record_order(order);
                }
                CompiledSegment::Param(name) => {
                    let pos = node.params.iter().position(|(n, _)| n == name);
                    let child_idx = if let Some(i) = pos {
                        i
                    } else {
                        node.params.push((name.clone(), TrieNode::new()));
                        node.params.len() - 1
                    };
                    node = &mut node.params[child_idx].1;
                    node.record_order(order);
                }
                CompiledSegment::CatchAll { name, mode } => {
                    debug_assert_eq!(idx + 1, segments.len());
                    if let Some(branch) = node
                        .catch_all_branches
                        .iter_mut()
                        .find(|b| &b.name == name && b.mode == *mode)
                    {
                        if order < branch.min_order {
                            branch.min_order = order;
                        }
                        branch.leaves.push(leaf);
                    } else {
                        node.catch_all_branches.push(CatchAllBranch {
                            min_order: order,
                            name: name.clone(),
                            mode: *mode,
                            leaves: vec![leaf],
                        });
                    }
                    return;
                }
            }
        }
        node.leaves.push(leaf);
    }

    /// Resolve a request against the compiled trie for [`crate::Service`], returning either the
    /// winning route (exact or `HEAD` -> `GET` fallback), `405` allowed methods, or `404`.
    pub(crate) fn match_for_service<'a>(
        &'a self,
        req: &Request,
        path_state: &mut PathState<'_>,
    ) -> CompiledServiceMatch<'a> {
        let mut param_stack: SmallVec<[(&'a str, usize); 8]> = SmallVec::new();
        let mut best_exact: Option<WinningMatch<'a>> = None;
        let mut best_head: Option<WinningMatch<'a>> = None;
        let mut allowed: SmallVec<[Method; 8]> = SmallVec::new();

        // Global and host-specific matches compete by the same registration
        // order. A later exact HEAD still beats an earlier GET fallback.
        let host_root = if self.hosts.is_empty() {
            None
        } else if let Some(key) = HostFilter::lookup_key(req) {
            self.hosts.get(key.as_ref())
        } else {
            self.missing_host.as_deref()
        };
        for root in host_root.into_iter().chain(std::iter::once(&self.root)) {
            self.search_node(
                root,
                0,
                req.method(),
                path_state,
                &mut param_stack,
                &mut best_exact,
                &mut best_head,
                &mut allowed,
            );
        }

        if let Some(winner) = best_exact.or(best_head) {
            Self::commit_winner(&winner, path_state);
            return CompiledServiceMatch::Matched(winner.leaf);
        }

        if !allowed.is_empty() {
            if allowed.contains(&Method::GET) && !allowed.contains(&Method::HEAD) {
                allowed.push(Method::HEAD);
            }
            let mut methods: Vec<Method> = allowed.into_vec();
            methods.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
            methods.dedup();
            return CompiledServiceMatch::MethodNotAllowed(methods);
        }

        CompiledServiceMatch::NotFound
    }

    fn commit_winner(winner: &WinningMatch<'_>, path_state: &mut PathState<'_>) {
        for &(name, seg_idx) in &winner.params {
            if let Some(seg) = path_state.segment_at(seg_idx) {
                path_state.params.insert_tracked(name, seg.to_owned());
            }
        }
        match winner.capture {
            CaptureKind::None => {
                path_state.cursor = (path_state.parts_len(), 0);
            }
            CaptureKind::Tail { depth, name } => {
                path_state.cursor = (depth, 0);
                let rest = path_state.all_rest().unwrap_or_default().into_owned();
                let ok = path_state.capture_tail(name, rest);
                debug_assert!(ok, "validated catch-all capture must succeed");
                path_state.cursor = (path_state.parts_len(), 0);
            }
        }
        path_state.once_ended = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn search_node<'a>(
        &'a self,
        node: &'a TrieNode,
        depth: usize,
        method: &Method,
        path_state: &mut PathState<'_>,
        param_stack: &mut SmallVec<[(&'a str, usize); 8]>,
        best_exact: &mut Option<WinningMatch<'a>>,
        best_head: &mut Option<WinningMatch<'a>>,
        allowed: &mut SmallVec<[Method; 8]>,
    ) {
        if let Some(best) = best_exact
            && node.min_order >= best.leaf.order
        {
            return;
        }

        let parts_len = path_state.parts_len();
        if depth == parts_len && !node.leaves.is_empty() {
            path_state.once_ended = true;
            Self::inspect_leaves(
                &node.leaves,
                method,
                param_stack,
                CaptureKind::None,
                best_exact,
                best_head,
                allowed,
            );
        }

        let mut steps: SmallVec<[NextStep<'a>; 4]> = SmallVec::new();
        if depth < parts_len {
            if let Some(seg) = path_state.segment_at(depth)
                && let Some(lit_child) = node.literals.get(seg)
            {
                steps.push(NextStep::Literal(lit_child));
            }
            for (param_name, param_child) in &node.params {
                steps.push(NextStep::Param(param_name.as_ref(), param_child));
            }
        }
        for branch in &node.catch_all_branches {
            let rem_segments = parts_len.saturating_sub(depth);
            let tail_matches = match branch.mode {
                WildcardMode::Any => true,
                WildcardMode::NonEmpty => rem_segments > 0,
                WildcardMode::AtMostOne => rem_segments <= 1,
            };
            if tail_matches {
                steps.push(NextStep::CatchAll(branch));
            }
        }

        if steps.len() > 1 {
            steps.sort_unstable_by_key(NextStep::min_order);
        }

        for step in steps {
            if let Some(best) = best_exact
                && step.min_order() >= best.leaf.order
            {
                break;
            }
            match step {
                NextStep::Literal(child) => {
                    self.search_node(
                        child,
                        depth + 1,
                        method,
                        path_state,
                        param_stack,
                        best_exact,
                        best_head,
                        allowed,
                    );
                }
                NextStep::Param(name, child) => {
                    param_stack.push((name, depth));
                    self.search_node(
                        child,
                        depth + 1,
                        method,
                        path_state,
                        param_stack,
                        best_exact,
                        best_head,
                        allowed,
                    );
                    param_stack.pop();
                }
                NextStep::CatchAll(branch) => {
                    path_state.once_ended = true;
                    Self::inspect_leaves(
                        &branch.leaves,
                        method,
                        param_stack,
                        CaptureKind::Tail {
                            depth,
                            name: branch.name.as_ref(),
                        },
                        best_exact,
                        best_head,
                        allowed,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inspect_leaves<'a>(
        leaves: &'a [CompiledLeaf],
        method: &Method,
        param_stack: &SmallVec<[(&'a str, usize); 8]>,
        capture: CaptureKind<'a>,
        best_exact: &mut Option<WinningMatch<'a>>,
        best_head: &mut Option<WinningMatch<'a>>,
        allowed: &mut SmallVec<[Method; 8]>,
    ) {
        for leaf in leaves {
            let exact_hit = match &leaf.method {
                None => true,
                Some(leaf_method) => leaf_method == method,
            };
            if exact_hit {
                if best_exact
                    .as_ref()
                    .is_none_or(|prev| leaf.order < prev.leaf.order)
                {
                    *best_exact = Some(WinningMatch {
                        leaf,
                        params: param_stack.clone(),
                        capture: capture.clone(),
                    });
                }
            } else {
                if method == Method::HEAD
                    && leaf.method.as_ref() == Some(&Method::GET)
                    && best_head
                        .as_ref()
                        .is_none_or(|prev| leaf.order < prev.leaf.order)
                {
                    *best_head = Some(WinningMatch {
                        leaf,
                        params: param_stack.clone(),
                        capture: capture.clone(),
                    });
                }
                if best_exact.is_none()
                    && let Some(leaf_method) = &leaf.method
                    && !allowed.contains(leaf_method)
                {
                    allowed.push(leaf_method.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::StatusCode;
    use crate::routing::RouterCompilation;
    use crate::test::{ResponseExt, TestClient};
    use crate::{Depot, FlowCtrl, Request, Response, Service, handler};

    #[handler]
    async fn echo_label(req: &mut Request) -> String {
        #[cfg(feature = "matched-path")]
        let matched = req.matched_path().to_owned();
        #[cfg(not(feature = "matched-path"))]
        let matched = String::new();
        format!("{}:{matched}", req.uri().path())
    }

    #[handler]
    async fn created() -> StatusCode {
        StatusCode::CREATED
    }

    #[handler]
    async fn accepted() -> StatusCode {
        StatusCode::ACCEPTED
    }

    #[tokio::test]
    async fn host_and_global_tries_share_priority_and_allow() {
        let service = Service::new(
            Router::new()
                .push(Router::with_path("first").get(created))
                .push(Router::with_host("EXAMPLE.com").path("first").get(accepted))
                .push(
                    Router::with_host("example.com")
                        .path("second")
                        .get(accepted),
                )
                .push(
                    Router::with_path("second")
                        .get(created)
                        .head(created)
                        .post(created),
                )
                .push(Router::with_host("other.dev").path("second").put(accepted)),
        );
        assert_eq!(
            service.router_compilation(),
            RouterCompilation::Full {
                routes: 7,
                hosts: 2
            }
        );
        for (path, status) in [
            ("first", StatusCode::CREATED),
            ("second", StatusCode::ACCEPTED),
        ] {
            let mut req = Request::default();
            *req.uri_mut() = format!("http://ExAmPlE.Com:8080/{path}").parse().unwrap();
            req.headers_mut()
                .insert("host", "other.dev".parse().unwrap());
            assert_eq!(service.handle(req).await.status_code, Some(status));
        }
        let url = "http://example.com/second";
        assert_eq!(
            TestClient::head(url).send(&service).await.status_code,
            Some(StatusCode::CREATED)
        );
        let res = TestClient::delete(url).send(&service).await;
        assert_eq!(res.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(res.headers()["allow"], "GET, HEAD, POST");
    }

    #[tokio::test]
    async fn ipv6_and_missing_authority_in_both_plans() {
        for partial in [false, true] {
            let mut router = Router::new()
                .push(Router::with_host("[::1]").path("p").get(created))
                .push(
                    Router::with_filter(HostFilter::new("a.dev").fallback(true))
                        .path("p")
                        .get(accepted),
                );
            if partial {
                router = router.push(Router::with_filter_fn(|_, _| false).goal(created));
            }
            let service = Service::new(router);
            for (url, status) in [
                ("http://[::1]:8443/p", StatusCode::CREATED),
                ("http://other.dev/p", StatusCode::NOT_FOUND),
                ("/p", StatusCode::ACCEPTED),
            ] {
                let mut req = Request::default();
                *req.uri_mut() = url.parse().unwrap();
                assert_eq!(service.handle(req).await.status_code, Some(status), "{url}");
            }
            #[cfg(not(feature = "fix-http1-request-uri"))]
            {
                let mut req = Request::default();
                *req.uri_mut() = "/p".parse().unwrap();
                req.headers_mut()
                    .insert("host", "[::1]:8888".parse().unwrap());
                assert_eq!(
                    service.handle(req).await.status_code,
                    Some(StatusCode::CREATED)
                );
            }
        }
    }

    #[tokio::test]
    async fn partial_plan_preserves_filter_order_and_falls_back_to_a_wildcard() {
        #[handler]
        async fn tail(req: &mut Request) -> StatusCode {
            assert_eq!(req.param::<String>("rest").as_deref(), Some("item/42"));
            assert!(req.headers().contains_key("x-visited"));
            StatusCode::ACCEPTED
        }
        let service = Service::new(
            Router::with_path("api")
                .push(
                    Router::with_filter_fn(|req, _| {
                        req.headers_mut().insert("x-visited", "1".parse().unwrap());
                        true
                    })
                    .path("wrong")
                    .get(created),
                )
                .push(
                    Router::with_path("item/42")
                        .filter_fn(|_, _| false)
                        .get(created),
                )
                .push(
                    Router::with_path("item/{**rest}")
                        .filter_fn(|_, _| false)
                        .get(created),
                )
                .push(Router::with_path("{**rest}").get(tail))
                .push(Router::with_path("item/42").get(created)),
        );
        let res = TestClient::get("http://t.dev/api/item/42")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::ACCEPTED));
    }

    #[tokio::test]
    async fn partial_plan_rechecks_authority_but_keeps_original_path() {
        let service = Service::new(
            Router::new()
                .push(Router::with_host("new.dev").path("a").get(created))
                .push(Router::with_filter_fn(|req, _| {
                    *req.uri_mut() = "http://new.dev/b".parse().unwrap();
                    false
                }))
                .push(Router::with_host("old.dev").path("a").get(created))
                .push(Router::with_host("new.dev").path("a").get(accepted)),
        );
        let res = TestClient::get("http://old.dev/a").send(&service).await;
        assert_eq!(res.status_code, Some(StatusCode::ACCEPTED));
    }

    #[tokio::test]
    async fn partial_plan_rolls_back_captures_and_does_not_replay_callbacks_for_allow() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[handler]
        async fn check(req: &mut Request) -> StatusCode {
            assert!(req.param::<String>("discard").is_none());
            assert_eq!(req.param::<String>("id").as_deref(), Some("42"));
            #[cfg(feature = "matched-path")]
            assert_eq!(req.matched_path(), "api/items/{id}");
            StatusCode::ACCEPTED
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let service = Service::new(
            Router::new()
                .push(
                    Router::with_host("t.dev")
                        .push(
                            Router::with_path("api/items/{discard}")
                                .filter_fn(move |req, _| {
                                    counter.fetch_add(1, Ordering::Relaxed);
                                    req.headers().contains_key("x-preview")
                                })
                                .get(created),
                        )
                        .push(Router::with_path("api/items/{id}").get(check))
                        .push(Router::with_path("api/items/42").post(created)),
                )
                .push(
                    Router::with_host("other.dev")
                        .path("api/items/42")
                        .put(created),
                ),
        );
        assert_eq!(
            service.router_compilation(),
            RouterCompilation::Partial {
                routes: 4,
                indexed_paths: 3,
                indexed_hosts: 2
            }
        );
        let url = "http://t.dev/api/items/42";
        let res = TestClient::delete(url).send(&service).await;
        assert_eq!(res.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(res.headers()["allow"], "GET, HEAD, POST");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            TestClient::get(url).send(&service).await.status_code,
            Some(StatusCode::ACCEPTED)
        );
        assert_eq!(
            TestClient::get(url)
                .add_header("x-preview", "1", true)
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::CREATED)
        );
        assert_eq!(
            TestClient::head(url).send(&service).await.status_code,
            Some(StatusCode::ACCEPTED)
        );
    }

    #[tokio::test]
    async fn compiled_router_handles_large_sibling_sets() {
        let mut router = Router::new();
        for idx in 0..1_024 {
            router = router.push(Router::with_path(format!("items/route-{idx}")).get(echo_label));
        }
        assert!(CompiledRouter::try_compile(&router, &[], None).is_some());

        let service = Service::new(router);
        let mut res = TestClient::get("http://127.0.0.1:5800/items/route-1023")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        let text = res.take_string().await.unwrap();
        assert!(text.starts_with("/items/route-1023:"));
        #[cfg(feature = "matched-path")]
        assert_eq!(text, "/items/route-1023:items/route-1023");
    }

    #[tokio::test]
    async fn compiled_router_preserves_registration_priority_between_static_and_param() {
        #[handler]
        async fn hit_static() -> &'static str {
            "static"
        }
        #[handler]
        async fn hit_param(req: &mut Request) -> String {
            format!("param:{}", req.param::<String>("id").unwrap())
        }

        // Static before `{id}` -> static wins on `/users/me`.
        let static_first = Service::new(
            Router::with_path("users")
                .push(Router::with_path("me").get(hit_static))
                .push(Router::with_path("{id}").get(hit_param)),
        );
        let mut res = TestClient::get("http://127.0.0.1:5800/users/me")
            .send(&static_first)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "static");

        // `{id}` before static -> `{id}` wins on `/users/me`, while POST on `/users/me`
        // still finds a later `POST /users/me` static route!
        let param_first = Service::new(
            Router::with_path("users")
                .push(Router::with_path("{id}").get(hit_param))
                .push(Router::with_path("me").get(hit_static).post(hit_static)),
        );
        let mut get_res = TestClient::get("http://127.0.0.1:5800/users/me")
            .send(&param_first)
            .await;
        assert_eq!(get_res.take_string().await.unwrap(), "param:me");
        let mut post_res = TestClient::post("http://127.0.0.1:5800/users/me")
            .send(&param_first)
            .await;
        assert_eq!(post_res.take_string().await.unwrap(), "static");
    }

    #[tokio::test]
    async fn compiled_router_supports_wildcard_modes_head_fallback_and_405_allow() {
        #[handler]
        async fn non_empty_tail(req: &mut Request) -> String {
            format!("plus:{}", req.param::<String>("path").unwrap_or_default())
        }
        #[handler]
        async fn optional_one(req: &mut Request) -> String {
            format!("opt:{}", req.param::<String>("slug").unwrap_or_default())
        }
        #[handler]
        async fn any_tail(req: &mut Request) -> String {
            format!("any:{}", req.param::<String>("rest").unwrap_or_default())
        }

        let router = Router::new()
            .push(Router::with_path("files/{*+path}").get(non_empty_tail))
            .push(
                Router::with_path("posts/{*?slug}")
                    .get(optional_one)
                    .post(optional_one),
            )
            .push(Router::with_path("archive/{**rest}").get(any_tail));
        assert!(CompiledRouter::try_compile(&router, &[], None).is_some());
        let service = Service::new(router);

        // `{*+path}` rejects empty tail (404) and captures multi-segment tail.
        let empty_plus = TestClient::get("http://127.0.0.1:5800/files")
            .send(&service)
            .await;
        assert_eq!(empty_plus.status_code, Some(StatusCode::NOT_FOUND));

        let mut deep_plus = TestClient::get("http://127.0.0.1:5800/files/a/b/c.txt")
            .send(&service)
            .await;
        assert_eq!(deep_plus.take_string().await.unwrap(), "plus:a/b/c.txt");

        // `{*?slug}` matches 0 or 1 segment, rejects 2 segments, supports HEAD fallback & 405
        // Allow.
        let mut zero_opt = TestClient::get("http://127.0.0.1:5800/posts")
            .send(&service)
            .await;
        assert_eq!(zero_opt.take_string().await.unwrap(), "opt:");

        let mut one_opt = TestClient::get("http://127.0.0.1:5800/posts/hello")
            .send(&service)
            .await;
        assert_eq!(one_opt.take_string().await.unwrap(), "opt:hello");

        let two_opt = TestClient::get("http://127.0.0.1:5800/posts/a/b")
            .send(&service)
            .await;
        assert_eq!(two_opt.status_code, Some(StatusCode::NOT_FOUND));

        let head_opt = TestClient::head("http://127.0.0.1:5800/posts/hello")
            .send(&service)
            .await;
        assert_eq!(head_opt.status_code, Some(StatusCode::OK));

        let delete_opt = TestClient::delete("http://127.0.0.1:5800/posts/hello")
            .send(&service)
            .await;
        assert_eq!(delete_opt.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(
            delete_opt
                .headers()
                .get(http::header::ALLOW)
                .and_then(|v| v.to_str().ok()),
            Some("GET, HEAD, POST")
        );

        // `{**rest}` matches empty tail and multi-segment tail.
        let mut zero_any = TestClient::get("http://127.0.0.1:5800/archive")
            .send(&service)
            .await;
        assert_eq!(zero_any.take_string().await.unwrap(), "any:");
        let mut deep_any = TestClient::get("http://127.0.0.1:5800/archive/2026/05/report.pdf")
            .send(&service)
            .await;
        assert_eq!(
            deep_any.take_string().await.unwrap(),
            "any:2026/05/report.pdf"
        );
    }

    #[tokio::test]
    async fn compiled_chain_respects_successful_status_and_explicit_delegation() {
        #[handler]
        async fn early(res: &mut Response) {
            res.status_code(StatusCode::NO_CONTENT);
        }

        #[handler]
        async fn around(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.status_code(StatusCode::OK);
            ctrl.call_next(req, depot, res).await;
        }

        #[handler]
        async fn header_only(res: &mut Response) {
            res.headers_mut()
                .insert("x-hoop", http::HeaderValue::from_static("1"));
        }

        #[handler]
        async fn goal() -> StatusCode {
            StatusCode::CREATED
        }

        let router = Router::new()
            .push(Router::with_path("early").hoop(early).get(goal))
            .push(
                Router::with_path("around")
                    .hoop(around)
                    .hoop(header_only)
                    .get(goal),
            );
        assert!(CompiledRouter::try_compile(&router, &[], None).is_some());
        let service = Service::new(router);

        let early_response = TestClient::get("http://localhost/early")
            .send(&service)
            .await;
        assert_eq!(early_response.status_code, Some(StatusCode::NO_CONTENT));
        let delegated = TestClient::get("http://localhost/around")
            .send(&service)
            .await;
        assert_eq!(delegated.status_code, Some(StatusCode::CREATED));
        assert_eq!(delegated.headers()["x-hoop"], "1");
    }

    #[tokio::test]
    async fn compiled_service_chain_supports_hoops_splice_and_custom_filter_fallback() {
        #[handler]
        async fn step_a(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            depot.insert("trace", "A".to_owned());
            ctrl.call_next(req, depot, res).await;
        }

        #[handler]
        async fn step_b(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            let prev = depot.get::<String>("trace").cloned().unwrap_or_default();
            depot.insert("trace", format!("{prev}->B"));
            ctrl.call_next(req, depot, res).await;
        }

        #[handler]
        async fn goal(depot: &mut Depot) -> String {
            let prev = depot.get::<String>("trace").cloned().unwrap_or_default();
            format!("{prev}->goal")
        }

        let compiled_service =
            Service::new(Router::with_path("chained").get(goal.hoop(step_a).hoop(step_b)));
        let mut res = TestClient::get("http://127.0.0.1:5800/chained")
            .send(&compiled_service)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "A->B->goal");

        // Opaque filters retain the shared service chain in a partial plan.
        let fallback_router = Router::with_path("filtered")
            .filter_fn(|req, _| req.headers().contains_key("x-allow"))
            .get(goal);
        assert!(CompiledRouter::try_compile(&fallback_router, &[], None).is_none());
        let fallback_service = Service::new(fallback_router);
        let denied = TestClient::get("http://127.0.0.1:5800/filtered")
            .send(&fallback_service)
            .await;
        assert_eq!(denied.status_code, Some(StatusCode::NOT_FOUND));
        let allowed = TestClient::get("http://127.0.0.1:5800/filtered")
            .add_header("x-allow", "1", true)
            .send(&fallback_service)
            .await;
        assert_eq!(allowed.status_code, Some(StatusCode::OK));
    }
}
