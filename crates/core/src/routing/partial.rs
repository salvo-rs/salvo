//! Ordered indexes for trees with opaque filters. A node mirrors one
//! immutable Router. Only a necessary condition can skip a child; the
//! original filters still own captures, side effects and backtracking.
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use http::Method;

use super::compiled::service_chain;
use super::filters::HostLookup;
#[cfg(feature = "matched-path")]
use super::filters::{PortFilter, SchemeFilter};
use super::{CompiledRouter, HostFilter, MethodFilter, PathFilter, PathState, Router};
use crate::{Handler, Request};

/// How a service will dispatch requests. Counts refer to the immutable router
/// tree at service initialization, independent of request traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouterCompilation {
    /// All reachable goals are stored in path tries.
    Full {
        /// Number of route goals in the tries.
        routes: usize,
        /// Distinct explicit host names, excluding the unconstrained trie.
        hosts: usize,
    },
    /// Some filters need ordered evaluation. All handler chains are shared.
    Partial {
        /// Number of prebuilt handler chains.
        routes: usize,
        /// Child branches indexed by a leading literal path.
        indexed_paths: usize,
        /// Child branches indexed by a leading host filter.
        indexed_hosts: usize,
    },
}

pub(crate) enum RoutingPlan {
    Full(CompiledRouter),
    Partial(PartialRouter),
}

impl RoutingPlan {
    pub(crate) fn new(router: &Router, hoops: &[Arc<dyn Handler>]) -> Self {
        if let Some(full) = CompiledRouter::try_compile(router, hoops) {
            return Self::Full(full);
        }
        let mut stats = Stats::default();
        #[cfg(feature = "matched-path")]
        let mut matched_parts = Vec::new();
        let root = Node::build(
            router,
            &mut hoops.to_vec(),
            &mut stats,
            #[cfg(feature = "matched-path")]
            &mut matched_parts,
            #[cfg(feature = "matched-path")]
            true,
        );
        stats
            .methods
            .sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        stats.methods.dedup();
        Self::Partial(PartialRouter { root, stats })
    }

    pub(crate) fn report(&self) -> RouterCompilation {
        match self {
            Self::Full(full) => RouterCompilation::Full {
                routes: full.routes,
                hosts: full.host_count(),
            },
            Self::Partial(plan) => RouterCompilation::Partial {
                routes: plan.stats.routes,
                indexed_paths: plan.stats.paths,
                indexed_hosts: plan.stats.hosts,
            },
        }
    }
}

#[derive(Default)]
struct Stats {
    routes: usize,
    paths: usize,
    hosts: usize,
    methods: Vec<Method>,
    #[cfg(feature = "matched-path")]
    needs_matched_parts: bool,
}

pub(crate) struct PartialRouter {
    pub(super) root: Node,
    stats: Stats,
}

impl PartialRouter {
    pub(super) fn methods(&self) -> &[Method] {
        &self.stats.methods
    }

    #[cfg(feature = "matched-path")]
    #[inline]
    pub(crate) fn needs_matched_parts(&self) -> bool {
        self.stats.needs_matched_parts
    }
}

pub(crate) struct Node {
    pub(crate) chain: Option<Arc<[Arc<dyn Handler>]>>,
    #[cfg(feature = "matched-path")]
    pub(crate) matched_path: Option<Arc<str>>,
    pub(super) children: Vec<Self>,
    index: Option<Box<ChildIndex>>,
}

impl Node {
    fn build(
        router: &Router,
        hoops: &mut Vec<Arc<dyn Handler>>,
        stats: &mut Stats,
        #[cfg(feature = "matched-path")] matched_parts: &mut Vec<String>,
        #[cfg(feature = "matched-path")] mut static_matched_ok: bool,
    ) -> Self {
        #[cfg(feature = "matched-path")]
        let matched_base = matched_parts.len();
        for filter in &router.filters {
            filter.collect_methods(&mut stats.methods);
            #[cfg(feature = "matched-path")]
            if static_matched_ok {
                let kind = filter.type_id();
                if kind == TypeId::of::<PathFilter>() {
                    let ok = filter
                        .as_any()
                        .and_then(|any| any.downcast_ref::<PathFilter>())
                        .is_some_and(|pf| pf.append_static_matched_parts(matched_parts));
                    if !ok {
                        static_matched_ok = false;
                        stats.needs_matched_parts = true;
                    }
                } else if kind != TypeId::of::<MethodFilter>()
                    && kind != TypeId::of::<HostFilter>()
                    && kind != TypeId::of::<PortFilter>()
                    && kind != TypeId::of::<SchemeFilter>()
                {
                    static_matched_ok = false;
                    stats.needs_matched_parts = true;
                }
            }
        }
        let base = hoops.len();
        hoops.extend_from_slice(&router.hoops);
        let chain = router.goal.as_ref().map(|goal| {
            stats.routes += 1;
            service_chain(&[], hoops, goal)
        });
        #[cfg(feature = "matched-path")]
        let matched_path = if router.goal.is_some() && static_matched_ok {
            Some(Arc::from(matched_parts.join("/")))
        } else {
            None
        };
        let children = router
            .routers
            .iter()
            .map(|child| {
                Self::build(
                    child,
                    hoops,
                    stats,
                    #[cfg(feature = "matched-path")]
                    matched_parts,
                    #[cfg(feature = "matched-path")]
                    static_matched_ok,
                )
            })
            .collect();
        hoops.truncate(base);
        #[cfg(feature = "matched-path")]
        matched_parts.truncate(matched_base);
        let index = ChildIndex::build(&router.routers, stats);
        Self {
            chain,
            #[cfg(feature = "matched-path")]
            matched_path,
            children,
            index,
        }
    }

    pub(super) fn next_child(
        &self,
        start: usize,
        req: &Request,
        state: &PathState<'_>,
    ) -> Option<usize> {
        if start >= self.children.len() {
            return None;
        }
        // A custom filter may advance into the middle of a segment.
        if let Some(index) = &self.index
            && state.cursor.1 == 0
        {
            index.next(start, req, state)
        } else {
            Some(start)
        }
    }
}

#[derive(Default)]
struct Prefix {
    literals: HashMap<Box<str>, Self>,
    candidates: Vec<usize>,
}

#[derive(Default)]
struct ChildIndex {
    paths: Prefix,
    hosts: HashMap<String, Vec<usize>>,
    missing_host: Vec<usize>,
    other: Vec<usize>,
}

impl ChildIndex {
    fn build(children: &[Router], stats: &mut Stats) -> Option<Box<Self>> {
        if children.len() < 2 {
            return None;
        }
        let mut index = Self::default();
        for (i, child) in children.iter().enumerate() {
            // Never move a test across an opaque filter. In particular a
            // rejected callback can rewrite the authority for later siblings.
            let first = child
                .filters
                .iter()
                .find(|f| f.type_id() != TypeId::of::<MethodFilter>());
            if let Some(filter) = first {
                if filter.type_id() == TypeId::of::<HostFilter>()
                    && let Some(host) = filter.as_any()?.downcast_ref::<HostFilter>()
                {
                    index
                        .hosts
                        .entry(host.host.to_ascii_lowercase())
                        .or_default()
                        .push(i);
                    if host.fallback {
                        index.missing_host.push(i);
                    }
                    stats.hosts += 1;
                    continue;
                }
                if filter.type_id() == TypeId::of::<PathFilter>()
                    && let Some(path) = filter.as_any()?.downcast_ref::<PathFilter>()
                {
                    let mut prefix = path.literal_prefix().peekable();
                    if prefix.peek().is_some() {
                        let mut node = &mut index.paths;
                        // Bound recursive storage even for very long templates.
                        for segment in prefix.take(64) {
                            node = node.literals.entry(segment.into()).or_default();
                        }
                        node.candidates.push(i);
                        stats.paths += 1;
                        continue;
                    }
                }
            }
            index.other.push(i);
        }
        (index.other.len() < children.len()).then(|| Box::new(index))
    }

    fn next(&self, start: usize, req: &Request, state: &PathState<'_>) -> Option<usize> {
        // Merge ordered candidate lists lazily, without allocating or
        // enumerating lower-priority matches on a successful early hit.
        let mut best = usize::MAX;
        let mut consider = |list: &[usize]| {
            let pos = list.partition_point(|&i| i < start);
            if let Some(&i) = list.get(pos) {
                best = best.min(i);
            }
        };
        consider(&self.other);
        if !self.hosts.is_empty() {
            match HostFilter::lookup_key(req) {
                HostLookup::Present(host) => {
                    if let Some(list) = self.hosts.get(host.as_ref()) {
                        consider(list);
                    }
                }
                HostLookup::Absent => consider(&self.missing_host),
                HostLookup::Invalid => {}
            }
        }
        let mut node = &self.paths;
        for depth in state.cursor.0..state.parts_len() {
            let Some(next) = node.literals.get(state.segment_at(depth)?) else {
                break;
            };
            node = next;
            consider(&node.candidates);
        }
        (best != usize::MAX).then_some(best)
    }
}
