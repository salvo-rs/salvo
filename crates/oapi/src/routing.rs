use std::collections::BTreeSet;

use salvo_core::Router;
use salvo_core::http::Method;
use salvo_core::routing::FilterInfo;
use salvo_core::routing::filters::{PathFilter, PathSegment};

use crate::SecurityRequirement;
use crate::path::PathItemType;

/// Where an operation discovered on a route belongs inside a Path Item Object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OperationSlot {
    /// A method with a dedicated Path Item field.
    Standard(PathItemType),
    /// A method with no dedicated field, emitted under `additionalOperations`. The value is
    /// the method name with the capitalization sent in the request. Requires OpenAPI 3.2.
    Additional(String),
}

#[derive(Debug, Default)]
pub(crate) struct NormNode {
    pub(crate) handler_type_name: Option<&'static str>,
    pub(crate) handler_creator: Option<crate::EndpointCreator>,
    pub(crate) method: Option<OperationSlot>,
    pub(crate) path: Option<String>,
    pub(crate) raw_filters: Vec<String>,
    pub(crate) invalid_filters: Vec<String>,
    pub(crate) has_tail_wildcard: bool,
    pub(crate) segment_after_tail_wildcard: bool,
    pub(crate) children: Vec<Self>,
    pub(crate) metadata: Metadata,
}

impl NormNode {
    pub(crate) fn new(router: &Router, inherited_metadata: Metadata) -> Self {
        Self::with_method(router, inherited_metadata, None)
    }

    fn with_method(
        router: &Router,
        inherited_metadata: Metadata,
        mut method: Option<Method>,
    ) -> Self {
        let mut node = Self {
            // router_id: router.id,
            metadata: inherited_metadata,
            ..Self::default()
        };
        if let Some(metadata) = router.extensions().get::<Metadata>() {
            node.metadata.tags.extend(metadata.tags.iter().cloned());
            node.metadata
                .securities
                .extend(metadata.securities.iter().cloned());
            if metadata.skip {
                node.metadata.skip = true;
            }
        }

        for filter in router.filters() {
            match filter.info() {
                FilterInfo::Path(raw_path) => {
                    let template = filter.path_template();
                    if let Some(path_filter) = filter
                        .as_any()
                        .and_then(|any| any.downcast_ref::<PathFilter>())
                    {
                        if template.is_none() {
                            node.invalid_filters.push(raw_path.clone());
                        }
                        if node.has_tail_wildcard && !raw_path.trim_matches('/').is_empty() {
                            node.segment_after_tail_wildcard = true;
                        }
                        if path_filter.segments().any(|seg| {
                            matches!(
                                seg,
                                PathSegment::Tail
                                    | PathSegment::NonEmptyTail
                                    | PathSegment::Optional
                            )
                        }) || contains_unescaped_wildcard_brace(&raw_path)
                        {
                            node.has_tail_wildcard = true;
                        }
                    } else {
                        if node.has_tail_wildcard && !raw_path.trim_matches('/').is_empty() {
                            node.segment_after_tail_wildcard = true;
                        }
                        if contains_unescaped_wildcard_brace(&raw_path) {
                            node.has_tail_wildcard = true;
                        }
                    }
                    node.raw_filters.push(raw_path.clone());
                    let path = template.map(encode_literal_braces).unwrap_or(raw_path);
                    if let Some(current) = &mut node.path {
                        if !path.trim_matches('/').is_empty() {
                            if current.trim_matches('/').is_empty() {
                                *current = path;
                            } else {
                                current.truncate(current.trim_end_matches('/').len());
                                current.push('/');
                                current.push_str(path.trim_start_matches('/'));
                            }
                        }
                    } else {
                        node.path = Some(path);
                    }
                }
                FilterInfo::Method(current) => {
                    // Router filters and all ancestor filters are conjunctive. A
                    // different method cannot override an earlier constraint: no
                    // request can reach this node or any of its descendants.
                    if method.as_ref().is_some_and(|method| *method != current) {
                        return node;
                    }
                    method = Some(current);
                }
                // Other filter kinds (Scheme/Host/Port/Other) do not carry
                // information that maps to OpenAPI path items.
                _ => {}
            }
        }
        // Preserve extension method spelling; version compatibility is checked
        // when the operation is inserted into the OpenAPI document.
        node.method = method.as_ref().map(|method| match *method {
            Method::GET => OperationSlot::Standard(PathItemType::Get),
            Method::POST => OperationSlot::Standard(PathItemType::Post),
            Method::PUT => OperationSlot::Standard(PathItemType::Put),
            Method::DELETE => OperationSlot::Standard(PathItemType::Delete),
            Method::HEAD => OperationSlot::Standard(PathItemType::Head),
            Method::OPTIONS => OperationSlot::Standard(PathItemType::Options),
            Method::TRACE => OperationSlot::Standard(PathItemType::Trace),
            Method::PATCH => OperationSlot::Standard(PathItemType::Patch),
            Method::QUERY => OperationSlot::Standard(PathItemType::Query),
            _ => OperationSlot::Additional(method.as_str().to_owned()),
        });
        node.handler_type_name = router.goal.as_ref().map(|h| h.type_name());
        node.handler_creator = router.goal.as_ref().and_then(|handler| {
            handler
                .type_data()?
                .downcast_ref::<crate::EndpointCreator>()
                .copied()
        });
        let routers = router.routers();
        if !routers.is_empty() {
            for router in routers {
                node.children.push(Self::with_method(
                    router,
                    node.metadata.clone(),
                    method.clone(),
                ));
            }
        }
        node
    }
}

fn contains_unescaped_wildcard_brace(raw_path: &str) -> bool {
    let mut chars = raw_path.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' if chars.next_if_eq(&'{').is_some() => {}
            '}' if chars.next_if_eq(&'}').is_some() => {}
            '{' => {
                while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
                if chars.peek() == Some(&'*') {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

// The router escapes literal braces by doubling them. OpenAPI reserves
// braces for template parameters. Consume a parameter's closing brace
// before looking for an adjacent escaped literal (e.g. "{{{id}}}").
fn encode_literal_braces(template: &str) -> String {
    let mut path = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' if chars.next_if_eq(&'{').is_some() => path.push_str("%7B"),
            '}' if chars.next_if_eq(&'}').is_some() => path.push_str("%7D"),
            '{' => {
                path.push(ch);
                for part in chars.by_ref() {
                    path.push(part);
                    if part == '}' {
                        break;
                    }
                }
            }
            _ => path.push(ch),
        }
    }
    path
}

fn router_metadata(router: &mut Router) -> &mut Metadata {
    let extensions = router.extensions_mut();
    if extensions.get::<Metadata>().is_none() {
        extensions.insert(Metadata::default());
    }
    extensions
        .get_mut::<Metadata>()
        .expect("metadata was inserted")
}

/// Router extension trait for openapi metadata.
pub trait RouterExt {
    /// Add security requirement to the router.
    ///
    /// All endpoints in the router and its descendants will inherit this security requirement.
    #[must_use]
    fn oapi_security(self, security: SecurityRequirement) -> Self;

    /// Add security requirements to the router.
    ///
    /// All endpoints in the router and its descendants will inherit these security requirements.
    #[must_use]
    fn oapi_securities<I>(self, security: I) -> Self
    where
        I: IntoIterator<Item = SecurityRequirement>;

    /// Add tag to the router.
    ///
    /// All endpoints in the router and its descendants will inherit this tag.
    #[must_use]
    fn oapi_tag(self, tag: impl Into<String>) -> Self;

    /// Add tags to the router.
    ///
    /// All endpoints in the router and its descendants will inherit these tags.
    #[must_use]
    fn oapi_tags<I, V>(self, tags: I) -> Self
    where
        I: IntoIterator<Item = V>,
        V: Into<String>;

    /// Exclude this router and all of its descendants from OpenAPI document generation.
    #[must_use]
    fn oapi_skip(self) -> Self;
}

impl RouterExt for Router {
    fn oapi_security(mut self, security: SecurityRequirement) -> Self {
        router_metadata(&mut self).securities.push(security);
        self
    }
    fn oapi_securities<I>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = SecurityRequirement>,
    {
        router_metadata(&mut self).securities.extend(iter);
        self
    }
    fn oapi_tag(mut self, tag: impl Into<String>) -> Self {
        router_metadata(&mut self).tags.insert(tag.into());
        self
    }
    fn oapi_tags<I, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = V>,
        V: Into<String>,
    {
        router_metadata(&mut self)
            .tags
            .extend(iter.into_iter().map(Into::into));
        self
    }
    fn oapi_skip(mut self) -> Self {
        router_metadata(&mut self).skip = true;
        self
    }
}

#[non_exhaustive]
#[derive(Default, Clone, Debug)]
pub(crate) struct Metadata {
    pub(crate) tags: BTreeSet<String>,
    pub(crate) securities: Vec<SecurityRequirement>,
    pub(crate) skip: bool,
}

#[cfg(test)]
mod tests {
    fn route_path(path: &str) -> String {
        let router = salvo_core::Router::with_path(path);
        super::NormNode::new(&router, Default::default())
            .path
            .unwrap()
    }

    #[test]
    fn repeated_path_filters_keep_constraints_and_slash_boundaries() {
        let router = salvo_core::Router::new()
            .path("/api/")
            .path("/{version:num}/")
            .path("/");
        let node = super::NormNode::new(&router, Default::default());
        assert_eq!(node.path.as_deref(), Some("/api/{version}/"));
    }

    #[test]
    fn escaped_braces_do_not_create_path_parameters() {
        assert_eq!(route_path("/a{{b}}c/{id}"), "/a%7Bb%7Dc/{id}");
        assert_eq!(route_path("/{{literal}}"), "/%7Bliteral%7D");
        assert_eq!(super::encode_literal_braces("/{{{id}}}"), "/%7B{id}%7D");
    }

    #[test]
    fn normalize_braced_path_constraints() {
        assert_eq!(route_path("/posts/{id}"), "/posts/{id}");
        assert_eq!(route_path(r"/posts/{id|\(\d{1,3}\)}"), "/posts/{id}");
        assert_eq!(
            route_path(r"/posts/{id:num}/v{revision|\d+}"),
            "/posts/{id}/v{revision}"
        );
        assert_eq!(route_path(r"/posts/{id|\d{1,3}}"), "/posts/{id}");
        assert_eq!(route_path("/posts/{id:num}"), "/posts/{id}");
        assert_eq!(route_path("/posts/{id:num(3..=10)}"), "/posts/{id}");
        assert_eq!(route_path(r"/posts/{id|\d+}"), "/posts/{id}");
        assert_eq!(route_path("/posts/{id|[a-z]{2}}"), "/posts/{id}");
        assert_eq!(
            route_path(r"/posts/article_{id|\d+}"),
            "/posts/article_{id}"
        );
    }

    #[test]
    fn normalize_wildcard_path_parameters() {
        for wildcard in ["{**rest}", "{*+rest}", "{*?rest}", "{*rest}"] {
            assert_eq!(
                route_path(&format!("/files/{wildcard}")),
                "/files/{rest}",
                "{wildcard}"
            );
        }
        assert_eq!(route_path(r"/files/{**rest|public/.*}"), "/files/{rest}");
        // A wildcard in a non-final segment is rejected by the router.
        assert_eq!(route_path("/a/{*+rest}/b"), "/a/{*+rest}/b");
        // There is no name to expose for an unnamed wildcard.
        for wildcard in ["{**}", "{*+}", "{*?}", "{*}"] {
            let path = format!("/files/{wildcard}");
            assert_eq!(route_path(&path), path);
        }
    }

    /// Building a document while another thread adds router metadata must not
    /// deadlock: `NormNode::new` must not hold a registry read guard while it
    /// recurses, or a queued writer blocks the nested read.
    #[test]
    fn merge_router_does_not_deadlock_against_concurrent_oapi_security() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        use salvo_core::Router;

        use crate::{OpenApi, RouterExt, SecurityRequirement};

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let done = Arc::new(AtomicBool::new(false));
            let writer = {
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let _ =
                            Router::new().oapi_security(SecurityRequirement::new("key", ["scope"]));
                    }
                })
            };
            for _ in 0..2_000 {
                let tree = Router::with_path("a").push(
                    Router::with_path("b")
                        .push(Router::with_path("c").push(Router::with_path("d"))),
                );
                let _ = OpenApi::new("test", "0.0.1").merge_router(&tree);
            }
            done.store(true, Ordering::Relaxed);
            writer.join().expect("writer thread panicked");
            tx.send(()).expect("receiver is alive");
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("merge_router deadlocked against a concurrent oapi_security");
    }
}
