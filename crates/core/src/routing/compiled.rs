use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use http::Method;
use smallvec::SmallVec;

use super::filters::{MethodFilter, PathFilter};
use super::{DetectMatched, FilterInfo, PathState, Router};
use crate::Handler;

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
    /// Route-level hoops (`Router` path from root to goal), used by `Router::detect`.
    pub(crate) route_hoops: Arc<[Arc<dyn Handler>]>,
    pub(crate) goal: Arc<dyn Handler>,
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

#[derive(Clone, Default)]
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

/// Immutable compressed segment/radix router compiled from a declarative [`Router`] tree.
///
/// Resolves route matching, `HEAD` -> `GET` fallback, and `405 Allow` discovery in a single
/// `O(path_segments)` traversal without per-request middleware chain `Vec` allocations or
/// `matched_parts.join("/")` string allocations.
#[derive(Clone)]
pub(crate) struct CompiledRouter {
    root: TrieNode,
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

impl CompiledRouter {
    pub(crate) fn try_compile(
        router: &Router,
        service_hoops: &[Arc<dyn Handler>],
        default_ok: Option<&Arc<dyn Handler>>,
    ) -> Option<Self> {
        let mut root = TrieNode::new();
        let mut next_order = 0usize;
        let mut segments = Vec::new();
        let mut hoops = Vec::new();
        Self::compile_node(
            router,
            &mut root,
            &mut next_order,
            None,
            &mut segments,
            &mut hoops,
            service_hoops,
            default_ok,
        )?;
        Some(Self { root })
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_node(
        router: &Router,
        root: &mut TrieNode,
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
                    if prev != &candidate {
                        unreachable_method = true;
                    }
                } else {
                    current_method = Some(candidate);
                }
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
                root,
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

            let route_hoops: Arc<[Arc<dyn Handler>]> = Arc::from(hoops.as_slice());
            let mut full_chain = Vec::with_capacity(
                service_hoops.len() + hoops.len() + usize::from(default_ok.is_some()) + 1,
            );
            full_chain.extend(service_hoops.iter().cloned());
            full_chain.extend(hoops.iter().cloned());
            if let Some(default_ok) = default_ok {
                full_chain.push(default_ok.clone());
            }
            full_chain.push(goal.clone());

            let leaf = CompiledLeaf {
                order,
                method: current_method,
                route_hoops,
                goal: goal.clone(),
                service_chain: Arc::from(full_chain),
                #[cfg(feature = "matched-path")]
                matched_path,
            };

            Self::insert_leaf(root, segments, leaf);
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
                    let child_idx = match pos {
                        Some(i) => i,
                        None => {
                            node.params.push((name.clone(), TrieNode::new()));
                            node.params.len() - 1
                        }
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
        method: &Method,
        path_state: &mut PathState<'_>,
    ) -> CompiledServiceMatch<'a> {
        let mut param_stack: SmallVec<[(&'a str, usize); 8]> = SmallVec::new();
        let mut best_exact: Option<WinningMatch<'a>> = None;
        let mut best_head: Option<WinningMatch<'a>> = None;
        let mut allowed: SmallVec<[Method; 8]> = SmallVec::new();

        self.search_node(
            &self.root,
            0,
            method,
            true,
            path_state,
            &mut param_stack,
            &mut best_exact,
            &mut best_head,
            &mut allowed,
        );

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

    /// Resolve a request for [`Router::detect`] (exact method match only).
    pub(crate) fn detect_exact<'a>(
        &'a self,
        method: &Method,
        path_state: &mut PathState<'_>,
    ) -> Option<DetectMatched> {
        let mut param_stack: SmallVec<[(&'a str, usize); 8]> = SmallVec::new();
        let mut best_exact: Option<WinningMatch<'a>> = None;
        let mut best_head: Option<WinningMatch<'a>> = None;
        let mut allowed: SmallVec<[Method; 8]> = SmallVec::new();

        self.search_node(
            &self.root,
            0,
            method,
            false,
            path_state,
            &mut param_stack,
            &mut best_exact,
            &mut best_head,
            &mut allowed,
        );

        let winner = best_exact?;
        Self::commit_winner(&winner, path_state);
        #[cfg(feature = "matched-path")]
        if !winner.leaf.matched_path.is_empty() {
            path_state
                .matched_parts
                .extend(winner.leaf.matched_path.split('/').map(str::to_owned));
        }
        Some(DetectMatched {
            hoops: winner.leaf.route_hoops.iter().cloned().collect(),
            goal: winner.leaf.goal.clone(),
        })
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
        collect_fallbacks: bool,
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
                collect_fallbacks,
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
                        collect_fallbacks,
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
                        collect_fallbacks,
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
                        collect_fallbacks,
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
        collect_fallbacks: bool,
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
            } else if collect_fallbacks {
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

        // Custom `filter_fn` opts out of `CompiledRouter` and falls back to `Router` seamlessly.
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
