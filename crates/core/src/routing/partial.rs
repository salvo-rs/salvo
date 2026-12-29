//! Ordered indexes for trees with opaque filters. A node mirrors one
//! immutable Router. Only a necessary condition can skip a child; the
//! original filters still own captures, side effects and backtracking.
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use http::Method;

use super::compiled::service_chain;
use super::filters::HostLookup;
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
    pub(crate) fn new(
        router: &Router,
        hoops: &[Arc<dyn Handler>],
        default_ok: &Arc<dyn Handler>,
    ) -> Self {
        if let Some(full) = CompiledRouter::try_compile(router, hoops, Some(default_ok)) {
            return Self::Full(full);
        }
        let mut stats = Stats::default();
        let root = Node::build(router, &mut hoops.to_vec(), default_ok, &mut stats);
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
}

pub(crate) struct PartialRouter {
    pub(super) root: Node,
    stats: Stats,
}

impl PartialRouter {
    pub(super) fn methods(&self) -> &[Method] {
        &self.stats.methods
    }
}

pub(super) struct Node {
    pub(super) chain: Option<Arc<[Arc<dyn Handler>]>>,
    pub(super) children: Vec<Self>,
    index: Option<Box<ChildIndex>>,
}

impl Node {
    fn build(
        router: &Router,
        hoops: &mut Vec<Arc<dyn Handler>>,
        default_ok: &Arc<dyn Handler>,
        stats: &mut Stats,
    ) -> Self {
        for filter in &router.filters {
            filter.collect_methods(&mut stats.methods);
        }
        let base = hoops.len();
        hoops.extend_from_slice(&router.hoops);
        let chain = router.goal.as_ref().map(|goal| {
            stats.routes += 1;
            service_chain(&[], hoops, Some(default_ok), goal)
        });
        let children = router
            .routers
            .iter()
            .map(|child| Self::build(child, hoops, default_ok, stats))
            .collect();
        hoops.truncate(base);
        let index = ChildIndex::build(&router.routers, stats);
        Self {
            chain,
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
