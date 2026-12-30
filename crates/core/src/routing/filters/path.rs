//! Path filter implementation.
//!
//! A request path is matched segment by segment against a pattern. The smallest
//! matching unit of such a pattern is called a **wisp**: it inspects the current
//! position of the path and decides whether it matches, optionally capturing a
//! named parameter. For example, the pattern `/users/{id}/posts` is made up of the
//! constant wisps `users` and `posts` plus the named wisp `id`.
//!
//! Every wisp implements the [`PathWisp`] trait. The concrete kinds are enumerated
//! by [`WispKind`] (constant, named, chars, regex and comb), and custom wisps can be
//! registered through the [`WispBuilder`] trait.

use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
#[cfg(feature = "routing-regex")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use indexmap::IndexSet;
use parking_lot::RwLock;
#[cfg(feature = "routing-regex")]
use regex::Regex;

use crate::async_trait;
use crate::http::{Method, Request};
use crate::routing::{Filter, FilterInfo, PathState};

/// A single matching unit of a path pattern.
///
/// A wisp inspects the current position of the [`PathState`] and reports whether
/// the path matches, capturing named parameters along the way. A path pattern is
/// composed of one or more wisps; see [`WispKind`] for the available kinds.
pub trait PathWisp: Send + Sync + fmt::Debug + 'static {
    #[doc(hidden)]
    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<Self>()
    }
    #[doc(hidden)]
    fn type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
    /// Validate the wisp. Returns an error if invalid.
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
    /// Return whether the path matches.
    fn detect(&self, state: &mut PathState<'_>) -> bool;
}
/// Builds a [`PathWisp`] from a parsed pattern fragment.
///
/// Builders are registered by name (e.g. `num`, `hex`) and invoked while a path
/// pattern is parsed, allowing custom wisp kinds to be plugged in.
pub trait WispBuilder: Send + Sync {
    /// Builds a [`WispKind`] from a parsed pattern fragment.
    ///
    /// * `name` - the captured parameter name.
    /// * `sign` - the builder name that selected this builder (e.g. `num`).
    /// * `args` - any arguments passed to the builder in the pattern.
    fn build(&self, name: String, sign: String, args: Vec<String>) -> Result<WispKind, String>;
}

/// An isolated set of named rules for parsing path filters.
///
/// Each registry starts with the built-in num and hex rules and is independent
/// of registrations on [PathFilter]. Use [Self::parse] when building routes
/// and pass the resulting filter to [crate::Router::filter].
#[derive(Clone)]
pub struct WispRegistry {
    builders: HashMap<String, Arc<dyn WispBuilder>>,
}

impl Debug for WispRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.builders.keys()).finish()
    }
}

impl Default for WispRegistry {
    fn default() -> Self {
        let mut builders: HashMap<String, Arc<dyn WispBuilder>> = HashMap::with_capacity(8);
        builders.insert("num".into(), Arc::new(CharsWispBuilder::builtin(is_num)));
        builders.insert("hex".into(), Arc::new(CharsWispBuilder::builtin(is_hex)));
        Self { builders }
    }
}

impl WispRegistry {
    /// Register or replace a named rule in this registry only.
    pub fn register(
        &mut self,
        name: impl Into<String>,
        builder: impl WispBuilder + 'static,
    ) -> &mut Self {
        self.builders.insert(name.into(), Arc::new(builder));
        self
    }

    /// Parse a filter using only this registry. The returned filter owns its matchers.
    pub fn parse(&self, pattern: impl Into<String>) -> Result<PathFilter, String> {
        PathFilter::parse(pattern.into(), Some(self))
    }
}

static WISP_BUILDERS: LazyLock<RwLock<WispRegistry>> = LazyLock::new(RwLock::default);

#[inline]
fn is_num(ch: char) -> bool {
    ch.is_ascii_digit()
}
#[inline]
fn is_hex(ch: char) -> bool {
    ch.is_ascii_hexdigit()
}

#[cfg(feature = "matched-path")]
#[inline]
fn push_named_part(matched_parts: &mut Vec<String>, name: &str) {
    let mut s = String::with_capacity(name.len() + 2);
    s.push('{');
    s.push_str(name);
    s.push('}');
    matched_parts.push(s);
}

/// Enum of all wisp kinds.
pub enum WispKind {
    /// Matches a literal constant string in the path. See [`ConstWisp`].
    Const(ConstWisp),
    /// Captures a whole segment, or the remaining path for wildcards. See [`NamedWisp`].
    Named(NamedWisp),
    /// Matches a run of characters accepted by a checker. See [`CharsWisp`].
    Chars(CharsWisp),
    /// Matches part of a segment with a regex pattern. See [`RegexWisp`].
    #[cfg(feature = "routing-regex")]
    Regex(RegexWisp),
    /// Combines several wisps within a single segment. See [`CombWisp`].
    #[cfg(feature = "routing-regex")]
    Comb(CombWisp),
}
impl PathWisp for WispKind {
    #[inline]
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Const(wisp) => wisp.validate(),
            Self::Named(wisp) => wisp.validate(),
            Self::Chars(wisp) => wisp.validate(),
            #[cfg(feature = "routing-regex")]
            Self::Regex(wisp) => wisp.validate(),
            #[cfg(feature = "routing-regex")]
            Self::Comb(wisp) => wisp.validate(),
        }
    }
    #[inline]
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        match self {
            Self::Const(wisp) => wisp.detect(state),
            Self::Named(wisp) => wisp.detect(state),
            Self::Chars(wisp) => wisp.detect(state),
            #[cfg(feature = "routing-regex")]
            Self::Regex(wisp) => wisp.detect(state),
            #[cfg(feature = "routing-regex")]
            Self::Comb(wisp) => wisp.detect(state),
        }
    }
}
impl Debug for WispKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Const(wisp) => wisp.fmt(f),
            Self::Named(wisp) => wisp.fmt(f),
            Self::Chars(wisp) => wisp.fmt(f),
            #[cfg(feature = "routing-regex")]
            Self::Regex(wisp) => wisp.fmt(f),
            #[cfg(feature = "routing-regex")]
            Self::Comb(wisp) => wisp.fmt(f),
        }
    }
}
impl From<ConstWisp> for WispKind {
    #[inline]
    fn from(wisp: ConstWisp) -> Self {
        Self::Const(wisp)
    }
}
impl From<NamedWisp> for WispKind {
    #[inline]
    fn from(wisp: NamedWisp) -> Self {
        Self::Named(wisp)
    }
}
impl From<CharsWisp> for WispKind {
    #[inline]
    fn from(wisp: CharsWisp) -> Self {
        Self::Chars(wisp)
    }
}
#[cfg(feature = "routing-regex")]
impl From<RegexWisp> for WispKind {
    #[inline]
    fn from(wisp: RegexWisp) -> Self {
        Self::Regex(wisp)
    }
}
#[cfg(feature = "routing-regex")]
impl From<CombWisp> for WispKind {
    #[inline]
    fn from(wisp: CombWisp) -> Self {
        Self::Comb(wisp)
    }
}

#[cfg(feature = "routing-regex")]
static NEXT_REGEX_BUILDER_ID: AtomicU64 = AtomicU64::new(1);

/// A [`WispBuilder`] that builds a [`RegexWisp`] from a shared regex pattern.
#[derive(Debug)]
#[cfg(feature = "routing-regex")]
pub struct RegexWispBuilder {
    checker: Regex,
    builder_id: u64,
}
#[cfg(feature = "routing-regex")]
impl RegexWispBuilder {
    /// Creates a new `RegexWispBuilder`.
    #[inline]
    #[must_use]
    pub fn new(checker: Regex) -> Self {
        Self {
            checker,
            builder_id: NEXT_REGEX_BUILDER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}
#[cfg(feature = "routing-regex")]
impl WispBuilder for RegexWispBuilder {
    fn build(&self, name: String, _sign: String, _args: Vec<String>) -> Result<WispKind, String> {
        Ok(RegexWisp {
            name,
            regex: self.checker.clone(),
            builder_id: self.builder_id,
        }
        .into())
    }
}

/// A [`WispBuilder`] that builds a [`CharsWisp`] from a per-character checker.
pub struct CharsWispBuilder {
    checker: Arc<dyn Fn(char) -> bool + Send + Sync + 'static>,
    method_probe_safe: bool,
}
impl CharsWispBuilder {
    /// Creates a new `CharsWispBuilder`.
    #[inline]
    pub fn new<C>(checker: C) -> Self
    where
        C: Fn(char) -> bool + Send + Sync + 'static,
    {
        Self {
            checker: Arc::new(checker),
            method_probe_safe: false,
        }
    }

    fn builtin(checker: fn(char) -> bool) -> Self {
        Self {
            checker: Arc::new(checker),
            method_probe_safe: true,
        }
    }
}
impl Debug for CharsWispBuilder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CharsWispBuilder").finish()
    }
}
impl WispBuilder for CharsWispBuilder {
    fn build(&self, name: String, _sign: String, args: Vec<String>) -> Result<WispKind, String> {
        if args.is_empty() {
            return Ok(CharsWisp {
                name,
                checker: self.checker.clone(),
                method_probe_safe: self.method_probe_safe,
                min_width: 1,
                max_width: None,
            }
            .into());
        }
        let ps = args[0]
            .splitn(2, "..")
            .map(|s| s.trim())
            .collect::<Vec<_>>();
        let (min_width, max_width) = if ps.is_empty() {
            (1, None)
        } else {
            let min = if ps[0].is_empty() {
                1
            } else {
                let min = ps[0]
                    .parse::<usize>()
                    .map_err(|_| format!("parse range for {name} failed"))?;
                if min < 1 {
                    return Err("min_width must be greater than or equal to 1".to_owned());
                }
                min
            };
            if ps.len() == 1 {
                // A single number is an exact width, as in `{id:num[10]}`.
                (min, Some(min))
            } else {
                let max = ps[1];
                if max.is_empty() {
                    (min, None)
                } else {
                    let trimmed_max = max.trim_start_matches('=');
                    let max = if trimmed_max == max {
                        let max = trimmed_max
                            .parse::<usize>()
                            .map_err(|_| format!("parse range for {name} failed"))?;
                        if max <= 1 {
                            return Err("max_width must be greater than 1".to_owned());
                        }
                        max - 1
                    } else {
                        let max = trimmed_max
                            .parse::<usize>()
                            .map_err(|_| format!("parse range for {name} failed"))?;
                        if max < 1 {
                            return Err("max_width must be greater than or equal to 1".to_owned());
                        }
                        max
                    };
                    (min, Some(max))
                }
            }
        };
        Ok(CharsWisp {
            name,
            checker: self.checker.clone(),
            method_probe_safe: self.method_probe_safe,
            min_width,
            max_width,
        }
        .into())
    }
}

/// Chars wisp matches a run of characters within a URL segment.
pub struct CharsWisp {
    name: String,
    checker: Arc<dyn Fn(char) -> bool + Send + Sync + 'static>,
    method_probe_safe: bool,
    min_width: usize,
    max_width: Option<usize>,
}
impl Debug for CharsWisp {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CharsWisp {{ name: {:?}, min_width: {:?}, max_width: {:?} }}",
            self.name, self.min_width, self.max_width
        )
    }
}
impl PathWisp for CharsWisp {
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        let Some(picked) = state.pick() else {
            return false;
        };
        // Match the longest *contiguous* run of checker-passing characters from
        // the start, capped at `max_width` characters. Track the consumed byte
        // length separately from the character count: `PathState::forward` is
        // byte-based, so forwarding by a character count would misalign the
        // cursor on multi-byte (non-ASCII) characters.
        let mut count = 0usize;
        let mut byte_len = 0usize;
        let mut value = String::new();
        for ch in picked.chars() {
            if !(self.checker)(ch) {
                break;
            }
            value.push(ch);
            byte_len += ch.len_utf8();
            count += 1;
            if self.max_width == Some(count) {
                break;
            }
        }
        if count >= self.min_width {
            state.forward(byte_len);
            state.params.insert_tracked(&self.name, value);
            #[cfg(feature = "matched-path")]
            if state.record_matched_parts {
                push_named_part(&mut state.matched_parts, &self.name);
            }
            true
        } else {
            false
        }
    }
}

/// Comb wisp is a group of other kinds of wisps within the same URL segment.
#[cfg(feature = "routing-regex")]
pub struct CombWisp {
    names: Vec<String>,
    comb_regex: Regex,
    regex_builder_ids: Box<[u64]>,
    #[cfg(feature = "matched-path")]
    static_template: Option<Box<str>>,
    wild_regex: Option<Regex>,
    wild_start: Option<String>,
}
#[cfg(feature = "routing-regex")]
impl Debug for CombWisp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CombWisp")
            .field("names", &self.names)
            .field("comb_regex", &self.comb_regex)
            .field("wild_regex", &self.wild_regex)
            .field("wild_start", &self.wild_start)
            .finish()
    }
}
#[cfg(feature = "routing-regex")]
impl CombWisp {
    /// Creates a new `CombWisp`.
    ///
    /// # Panics
    /// If it contains an unsupported `WispKind`.
    pub fn new(wisps: Vec<WispKind>) -> Result<Self, String> {
        let mut comb_regex = "^".to_owned();
        let mut names = Vec::with_capacity(wisps.len());
        let mut regex_builder_ids = Vec::new();
        #[cfg(feature = "matched-path")]
        let mut template = String::new();
        let mut is_prev_named = false;
        let mut is_greedy = false;
        let mut wild_start = None;
        let mut wild_regex = None;
        let any_chars_regex = Regex::new(".*").expect("regex should compile");
        for wisp in wisps {
            match wisp {
                WispKind::Const(wisp) => {
                    if is_greedy {
                        return Err(format!(
                            "ConstWisp `{}` follows a greedy wisp in CombWisp",
                            wisp.0
                        ));
                    }
                    is_prev_named = false;
                    #[cfg(feature = "matched-path")]
                    template.push_str(&wisp.0);
                    comb_regex.push_str(&regex::escape(&wisp.0))
                }
                WispKind::Named(wisp) => {
                    if is_greedy {
                        return Err(format!(
                            "NamedWisp `{}` follows a greedy wisp in CombWisp",
                            wisp.0
                        ));
                    }
                    if is_prev_named {
                        return Err(format!(
                            "NamedWisp `{}` should not be added after another NamedWisp when it is CombWisp's children",
                            wisp.0
                        ));
                    }
                    is_prev_named = true;
                    if wisp.0.starts_with('*') {
                        is_greedy = true;
                        let (star_mark, name) = crate::routing::split_wild_name(&wisp.0);
                        wild_regex = Some(any_chars_regex.clone());
                        wild_start = Some(star_mark.to_owned());
                        names.push(name.to_owned());
                    } else {
                        #[cfg(feature = "matched-path")]
                        {
                            template.push('{');
                            template.push_str(&wisp.0);
                            template.push('}');
                        }
                        comb_regex.push_str(&format!("(?<{}>.*)", regex::escape(&wisp.0)));
                        names.push(wisp.0);
                    }
                }
                WispKind::Regex(wisp) => {
                    if is_greedy {
                        return Err(format!(
                            "RegexWisp `{}` follows a greedy wisp in CombWisp",
                            wisp.name
                        ));
                    }
                    is_prev_named = false;
                    if wisp.name.starts_with('*') {
                        is_greedy = true;
                        let (star_mark, name) = crate::routing::split_wild_name(&wisp.name);
                        wild_regex = Some(wisp.regex);
                        wild_start = Some(star_mark.to_owned());
                        names.push(name.to_owned());
                    } else {
                        #[cfg(feature = "matched-path")]
                        {
                            template.push('{');
                            template.push_str(&wisp.name);
                            template.push('}');
                        }
                        regex_builder_ids.push(wisp.builder_id);
                        let regex = strip_unescaped_outer_anchors(wisp.regex.as_str());
                        comb_regex.push_str(&format!("(?<{}>{})", wisp.name, regex));
                        names.push(wisp.name);
                    }
                }
                WispKind::Chars(wisp) => {
                    return Err(format!(
                        "unsupported CharsWisp `{}` add to CombWisp",
                        wisp.name
                    ));
                }
                WispKind::Comb(_) => {
                    return Err(format!("unsupported wisp: {wisp:?} add to CombWisp"));
                }
            }
        }
        #[cfg(feature = "matched-path")]
        let static_template = wild_regex.is_none().then(|| template.into_boxed_str());
        if wild_regex.is_none() {
            comb_regex.push('$');
        }
        let regex_builder_ids = regex_builder_ids.into_boxed_slice();
        Regex::new(&comb_regex)
            .map(|comb_regex| Self {
                names,
                comb_regex,
                regex_builder_ids,
                #[cfg(feature = "matched-path")]
                static_template,
                wild_regex,
                wild_start,
            })
            .map_err(|e| format!("Regex error: {e}"))
    }
}
#[cfg(feature = "routing-regex")]
impl PathWisp for CombWisp {
    #[inline]
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        let Some(picked) = state.pick().map(|s| s.to_owned()) else {
            return false;
        };
        let caps = self.comb_regex.captures(&picked);
        if let Some(caps) = caps {
            let take_count = if self.wild_regex.is_some() {
                self.names.len() - 1
            } else {
                self.names.len()
            };
            #[cfg(feature = "matched-path")]
            let mut start = 0;
            #[cfg(feature = "matched-path")]
            let mut matched_part = String::new();
            for name in self.names.iter().take(take_count) {
                if let Some(value) = caps.name(name) {
                    state.params.insert_tracked(name, value.as_str().to_owned());
                    #[cfg(feature = "matched-path")]
                    if state.record_matched_parts {
                        if value.start() > start {
                            let Some(literal) = picked.get(start..value.start()) else {
                                return false;
                            };
                            matched_part.push_str(literal);
                        }
                        matched_part.reserve(name.len() + 2);
                        matched_part.push('{');
                        matched_part.push_str(name);
                        matched_part.push('}');
                        start = value.end();
                    }
                } else {
                    return false;
                }
            }
            #[cfg(feature = "matched-path")]
            if state.record_matched_parts {
                if start < picked.len() {
                    let Some(literal) = picked.get(start..) else {
                        return false;
                    };
                    matched_part.push_str(literal);
                }
                if !matched_part.is_empty() {
                    state.matched_parts.push(matched_part);
                }
            }
            let len = if let Some(cap) = caps.get(0) {
                cap.as_str().len()
            } else {
                return false;
            };
            state.forward(len);
        } else {
            return false;
        }
        if let (Some(wild_name), Some(wild_regex), Some(wild_start)) = (
            self.names.last(),
            self.wild_regex.as_ref(),
            self.wild_start.as_ref(),
        ) {
            // The cursor already points past the matched prefix.
            let name = format!("{wild_start}{wild_name}");
            if !state.capture_tail(&name, |tail| matches_tail(wild_regex, tail)) {
                return false;
            }
            #[cfg(feature = "matched-path")]
            if state.record_matched_parts {
                push_named_part(&mut state.matched_parts, wild_name);
            }
            true
        } else {
            true
        }
    }
}

/// Named wisp captures a path part under a name: a whole segment for `{name}`, or
/// the remaining path for wildcard names (`{**rest}`, `{*+rest}`, `{*?rest}`).
#[derive(Debug, Eq, PartialEq)]
pub struct NamedWisp(pub String);
impl PathWisp for NamedWisp {
    #[inline]
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        if self.0.starts_with('*') {
            let matched = state.capture_tail(&self.0, |_| true);
            #[cfg(feature = "matched-path")]
            if matched && state.record_matched_parts {
                push_named_part(&mut state.matched_parts, &self.0);
            }
            matched
        } else {
            let picked = state.pick();
            if picked.is_none() {
                return false;
            }
            let picked = picked.expect("picked should not be `None`").to_owned();
            state.forward(picked.len());
            state.params.insert_tracked(&self.0, picked);
            #[cfg(feature = "matched-path")]
            if state.record_matched_parts {
                push_named_part(&mut state.matched_parts, &self.0);
            }
            true
        }
    }
}

/// Regex wisp matches part of a URL segment with a regex pattern and captures it under a name.
#[non_exhaustive]
#[cfg(feature = "routing-regex")]
pub struct RegexWisp {
    /// The name of the wisp.
    pub name: String,
    /// The regex pattern.
    pub regex: Regex,
    pub(crate) builder_id: u64,
}
#[cfg(feature = "routing-regex")]
impl Debug for RegexWisp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegexWisp")
            .field("name", &self.name)
            .field("regex", &self.regex)
            .finish()
    }
}
#[cfg(feature = "routing-regex")]
fn has_unescaped_trailing_dollar(pattern: &str) -> bool {
    let Some(prefix) = pattern.strip_suffix('$') else {
        return false;
    };
    let trailing_backslashes = prefix.bytes().rev().take_while(|&b| b == b'\\').count();
    trailing_backslashes.is_multiple_of(2)
}

#[cfg(feature = "routing-regex")]
fn strip_unescaped_outer_anchors(mut pattern: &str) -> &str {
    while let Some(rest) = pattern.strip_prefix('^') {
        pattern = rest;
    }
    while has_unescaped_trailing_dollar(pattern) {
        pattern = &pattern[..pattern.len() - 1];
    }
    pattern
}

#[cfg(feature = "routing-regex")]
impl RegexWisp {
    #[inline]
    fn new(name: String, regex: &str) -> Result<Self, String> {
        let original_regex = regex;
        // Anchors added around `a|b` would bind to the first and last
        // alternative only, so group a pattern that has alternatives first.
        let regex = if regex.contains('|') {
            &*format!("^(?:{regex})$")
        } else {
            regex
        };
        let regex = if !regex.starts_with('^') {
            &*format!("^{regex}")
        } else {
            regex
        };
        let regex = if !has_unescaped_trailing_dollar(regex) {
            &*format!("{regex}$")
        } else {
            regex
        };
        Ok(Self {
            name,
            regex: Regex::new(regex)
                .or_else(|error| {
                    // A trailing comment in verbose mode can swallow the
                    // group's closing delimiter. Try terminating that comment
                    // only after grouping fails: an unconditional newline
                    // would become a literal when verbose mode is disabled.
                    if original_regex.contains('|') && Regex::new(original_regex).is_ok() {
                        Regex::new(&format!("^(?:{original_regex}\n)$")).map_err(|_| error)
                    } else {
                        Err(error)
                    }
                })
                .map_err(|e| format!("invalid regex: `{regex}`, {e}"))?,
            builder_id: 0,
        })
    }
}
#[cfg(feature = "routing-regex")]
impl PartialEq for RegexWisp {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.regex.as_str() == other.regex.as_str()
    }
}
#[cfg(feature = "routing-regex")]
fn matches_tail(regex: &Regex, tail: &str) -> bool {
    // A custom expression may be unanchored. A partial match cannot
    // represent the remaining segments.
    regex.find(tail).is_some_and(|m| m.len() == tail.len())
}

#[cfg(feature = "routing-regex")]
impl PathWisp for RegexWisp {
    #[inline]
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        if self.name.starts_with('*') {
            let matched = state.capture_tail(&self.name, |tail| matches_tail(&self.regex, tail));
            #[cfg(feature = "matched-path")]
            if matched && state.record_matched_parts {
                push_named_part(&mut state.matched_parts, &self.name);
            }
            matched
        } else {
            let Some(picked) = state.pick() else {
                return false;
            };
            let cap = self.regex.captures(picked).and_then(|caps| caps.get(0));
            if let Some(cap) = cap {
                let cap = cap.as_str().to_owned();
                state.forward(cap.len());
                state.params.insert_tracked(&self.name, cap);
                #[cfg(feature = "matched-path")]
                if state.record_matched_parts {
                    push_named_part(&mut state.matched_parts, &self.name);
                }
                true
            } else {
                false
            }
        }
    }
}

/// Const wisp matches a constant string in the path.
#[derive(Eq, PartialEq, Debug)]
pub struct ConstWisp(pub String);
impl PathWisp for ConstWisp {
    #[inline]
    fn detect(&self, state: &mut PathState<'_>) -> bool {
        let Some(picked) = state.pick() else {
            return false;
        };
        if picked.starts_with(&self.0) {
            state.forward(self.0.len());
            #[cfg(feature = "matched-path")]
            if state.record_matched_parts {
                state.matched_parts.push(self.0.clone());
            }
            true
        } else {
            false
        }
    }
}

struct PathParser {
    // Build a template only when a parameter differs from its source spelling.
    template: String,
    copied: usize,
    offset: usize,
    path: Vec<char>,
}
impl PathParser {
    #[inline]
    fn new(raw_value: &str) -> Self {
        Self {
            offset: 0,
            template: String::new(),
            copied: 0,
            path: raw_value.trim_start_matches('/').chars().collect(),
        }
    }
    #[inline]
    fn next(&mut self, skip_blanks: bool) -> Option<char> {
        // `offset + 1 < len` rather than `offset < len - 1`: the latter underflows
        // to `usize::MAX` when `path` is empty (e.g. the root path `/`).
        if self.offset + 1 < self.path.len() {
            self.offset += 1;
            if skip_blanks {
                self.skip_blanks();
            }
            Some(self.path[self.offset])
        } else {
            self.offset = self.path.len();
            None
        }
    }
    #[inline]
    fn peek(&self, skip_blanks: bool) -> Option<char> {
        if self.offset + 1 < self.path.len() {
            if skip_blanks {
                let mut offset = self.offset + 1;
                let mut ch = self.path[offset];
                while ch == ' ' || ch == '\t' {
                    offset += 1;
                    if offset >= self.path.len() {
                        return None;
                    }
                    ch = self.path[offset]
                }
                Some(ch)
            } else {
                Some(self.path[self.offset + 1])
            }
        } else {
            None
        }
    }
    #[inline]
    fn curr(&self) -> Option<char> {
        self.path.get(self.offset).copied()
    }
    #[inline]
    fn scan_ident(&mut self) -> Result<String, String> {
        let mut ident = "".to_owned();
        let mut ch = self
            .curr()
            .ok_or_else(|| "current position is out of index when scan ident".to_owned())?;
        while !['/', ':', '|', '{', '}', '<', '>', '[', ']', '(', ')'].contains(&ch) {
            ident.push(ch);
            if let Some(c) = self.next(false) {
                ch = c;
            } else {
                break;
            }
        }
        if ident.is_empty() {
            Err("ident segment is empty".to_owned())
        } else {
            Ok(ident)
        }
    }
    #[inline]
    #[cfg(feature = "routing-regex")]
    fn scan_regex(&mut self) -> Result<String, String> {
        let mut regex = "".to_owned();
        let mut ch = self
            .curr()
            .ok_or_else(|| "current position is out of index when scan regex".to_owned())?;
        let mut escaping = false;
        let mut brace_opening = false;
        loop {
            regex.push(ch);
            if let Some(c) = self.next(false) {
                ch = c;
                if ch == '{' && !escaping {
                    brace_opening = true;
                } else if ch == '}' && !escaping {
                    if !brace_opening {
                        break;
                    }
                    brace_opening = false;
                }
                escaping = !escaping && ch == '\\';
            } else {
                break;
            }
        }
        if regex.is_empty() {
            Err("regex segment is empty".to_owned())
        } else {
            Ok(regex)
        }
    }
    #[inline]
    fn scan_const(&mut self) -> Result<String, String> {
        let mut cnst = "".to_owned();
        let mut ch = self
            .curr()
            .ok_or_else(|| "current position is out of index when scan const".to_owned())?;
        while ch != '/' {
            if ch == '{' || ch == '}' {
                // match `{{` or `}}`
                if self.peek(false) == Some(ch) {
                    self.next(false);
                } else {
                    return Ok(cnst);
                }
            }
            cnst.push(ch);
            if let Some(c) = self.next(false) {
                ch = c;
            } else {
                break;
            }
        }
        if cnst.is_empty() {
            Err("const segment is empty".to_owned())
        } else {
            Ok(cnst)
        }
    }
    #[inline]
    fn skip_blanks(&mut self) {
        if let Some(mut ch) = self.curr() {
            while ch == ' ' || ch == '\t' {
                if self.offset < self.path.len() - 1 {
                    self.offset += 1;
                    ch = self.path[self.offset];
                } else {
                    break;
                }
            }
        }
    }
    #[inline]
    fn skip_slashes(&mut self) {
        if let Some(mut ch) = self.curr() {
            while ch == '/' {
                if let Some(c) = self.next(false) {
                    ch = c;
                } else {
                    break;
                }
            }
        }
    }
    fn scan_wisps(&mut self, registry: Option<&WispRegistry>) -> Result<Vec<WispKind>, String> {
        let mut ch = self
            .curr()
            .ok_or_else(|| "current position is out of index when scan part".to_owned())?;
        let mut wisps: Vec<WispKind> = vec![];
        while ch != '/' {
            // An escaped opening brace starts a literal. Always advance
            // through the shared cursor update after scanning the segment.
            if ch == '{' && self.peek(false) != Some('{') {
                let start = self.offset;
                self.next(true)
                    .ok_or_else(|| "char is needed after <".to_owned())?;
                let name = self.scan_ident()?;
                if name.is_empty() {
                    return Err("name is empty string".to_owned());
                }
                self.skip_blanks();
                ch = self
                    .curr()
                    .ok_or_else(|| "current position is out of index".to_owned())?;
                let (_, capture) = crate::routing::split_wild_name(&name);
                let capture = if capture.is_empty() {
                    name.as_str()
                } else {
                    capture
                };
                let rewrite =
                    capture != name || ch != '}' || self.offset != start + 1 + name.chars().count();
                if rewrite {
                    self.template.extend(&self.path[self.copied..start]);
                    self.template.push('{');
                    self.template.push_str(capture);
                    self.template.push('}');
                }
                if ch == ':' {
                    // start to scan fn part
                    self.next(false);
                    let sign = self.scan_ident()?;
                    self.skip_blanks();
                    let lb = self
                        .curr()
                        .ok_or_else(|| "path ended unexpectedly".to_owned())?;
                    let args = if lb == '[' || lb == '(' {
                        let rb = if lb == '[' { ']' } else { ')' };
                        let mut args = "".to_owned();
                        ch = self.next(true).ok_or_else(|| {
                            "current position is out of index when scan ident".to_owned()
                        })?;
                        while ch != rb {
                            args.push(ch);
                            if let Some(c) = self.next(false) {
                                ch = c;
                            } else {
                                break;
                            }
                        }
                        if self.next(false).is_none() {
                            return Err(format!("ended unexpectedly, should end with: {rb}"));
                        }
                        if args.is_empty() {
                            vec![]
                        } else {
                            args.split(',').map(|s| s.trim().to_owned()).collect()
                        }
                    } else if lb == '}' {
                        vec![]
                    } else {
                        return Err(format!(
                            "except any char of '/,[,(', but found {:?} at offset: {}",
                            self.curr(),
                            self.offset
                        ));
                    };
                    // Drop the read guard before a custom builder can register another rule.
                    let builder = match registry {
                        Some(registry) => registry.builders.get(&sign).cloned(),
                        None => WISP_BUILDERS.read().builders.get(&sign).cloned(),
                    }
                    .ok_or_else(|| format!("unknown path wisp builder {sign}"))?;

                    wisps.push(builder.build(name, sign, args)?);
                } else if ch == '|' {
                    #[cfg(feature = "routing-regex")]
                    {
                        self.next(false);
                        let regex = &self.scan_regex()?;
                        wisps.push(RegexWisp::new(name, regex)?.into());
                    }
                    #[cfg(not(feature = "routing-regex"))]
                    return Err("regex paths require the `routing-regex` feature".to_owned());
                } else if ch == '}' {
                    wisps.push(NamedWisp(name).into());
                }
                if let Some(c) = self.curr() {
                    if c != '}' {
                        return Err(format!(
                            "except '}}' to end regex part or fn part, but found {:?} at offset: {}",
                            c, self.offset
                        ));
                    } else {
                        self.next(false);
                        if rewrite {
                            self.copied = self.offset;
                        }
                    }
                } else {
                    return Err(format!(
                        "except '}}' to end parameter part, but reached end of path at offset: {}",
                        self.offset
                    ));
                }
            } else {
                let part = self.scan_const().unwrap_or_default();
                if part.is_empty() {
                    return Err("const part is empty string".to_owned());
                }
                wisps.push(ConstWisp(part).into());
            }
            if let Some(c) = self.curr() {
                if c == '/' {
                    break;
                }
                ch = c;
            } else {
                break;
            }
        }
        Ok(wisps)
    }

    #[cfg(test)]
    fn parse(&mut self) -> Result<Vec<WispKind>, String> {
        self.parse_with(None)
    }
    fn parse_with(&mut self, registry: Option<&WispRegistry>) -> Result<Vec<WispKind>, String> {
        let mut wisps: Vec<WispKind> = vec![];
        if self.path.is_empty() {
            return Ok(wisps);
        }
        loop {
            self.skip_slashes();
            if self.curr().map(|c| c == '/').unwrap_or(false) {
                return Err(format!(
                    "'/' is not allowed after '/' at offset `{}`",
                    self.offset
                ));
            }
            let mut scanned = self.scan_wisps(registry)?;
            if scanned.len() > 1 {
                #[cfg(feature = "routing-regex")]
                wisps.push(CombWisp::new(scanned)?.into());
                #[cfg(not(feature = "routing-regex"))]
                return Err("mixed path segments require the `routing-regex` feature".to_owned());
            } else if let Some(wisp) = scanned.pop() {
                wisps.push(wisp);
            } else {
                return Err("scan parts is empty".to_owned());
            }
            if self.curr().map(|c| c != '/').unwrap_or(false) {
                return Err(format!(
                    "expect '/', but found {:?} at offset `{}`",
                    self.curr(),
                    self.offset
                ));
            }
            if self.next(true).is_none() {
                break;
            }
        }
        let mut all_names = IndexSet::new();
        self.validate(&wisps, &mut all_names)?;
        Ok(wisps)
    }
    fn validate(&self, wisps: &[WispKind], all_names: &mut IndexSet<String>) -> Result<(), String> {
        // Note: `validate` is only ever called once with an empty `all_names`,
        // so a wildcard check here would always see an empty set. The real
        // wildcard-position and duplicate-name validation happens below, after
        // `all_names` is populated from `wisps`.
        for (index, wisp) in wisps.iter().enumerate() {
            match wisp {
                WispKind::Named(wisp) => {
                    self.validate_param_name(&wisp.0, index, wisps.len(), all_names)?;
                }
                WispKind::Chars(wisp) => {
                    self.validate_param_name(&wisp.name, index, wisps.len(), all_names)?;
                }
                #[cfg(feature = "routing-regex")]
                WispKind::Regex(wisp) => {
                    self.validate_param_name(&wisp.name, index, wisps.len(), all_names)?;
                }
                #[cfg(feature = "routing-regex")]
                WispKind::Comb(comb) => {
                    let names_len = comb.names.len();
                    for (name_idx, raw_name) in comb.names.iter().enumerate() {
                        let reconstructed;
                        let effective_name = if name_idx + 1 == names_len
                            && let Some(star) = &comb.wild_start
                        {
                            reconstructed = format!("{star}{raw_name}");
                            &reconstructed
                        } else {
                            raw_name
                        };
                        self.validate_param_name(effective_name, index, wisps.len(), all_names)?;
                    }
                }
                WispKind::Const(_) => {}
            }
        }
        let wild_names = all_names
            .iter()
            .filter(|v| v.starts_with('*'))
            .map(|c| &**c)
            .collect::<Vec<_>>();
        if wild_names.len() > 1 {
            Err(format!(
                "many wildcard names: `[{}]` found in url: {}, only one wildcard name is allowed",
                wild_names.join(", "),
                self.path.iter().collect::<String>()
            ))
        } else if let Some(wild_name) = wild_names.first()
            && wild_name != all_names.last().expect("all_names should not be empty")
        {
            Err(format!(
                "wildcard name: `{}` should be the last one in url: `{}`",
                wild_name,
                self.path.iter().collect::<String>()
            ))
        } else {
            Ok(())
        }
    }

    fn validate_param_name(
        &self,
        name: &str,
        index: usize,
        wisps_len: usize,
        all_names: &mut IndexSet<String>,
    ) -> Result<(), String> {
        if name.starts_with('*') && index != wisps_len - 1 {
            return Err(format!(
                "wildcard name `{}` must added at the last in url: `{}`",
                name,
                self.path.iter().collect::<String>()
            ));
        }
        if all_names.contains(name) {
            return Err(format!(
                "name `{}` is duplicated with previous one in url: `{}`",
                name,
                self.path.iter().collect::<String>()
            ));
        }
        all_names.insert(name.to_owned());
        Ok(())
    }
}

/// The structural role of a segment, without exposing the parser's internal wisps.
/// Useful when ordering or validating a set of routes before building a router.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathSegment<'a> {
    /// A fixed decoded segment.
    Literal(&'a str),
    /// A single unconstrained capture.
    Parameter,
    /// A character rule, regular expression or mixed segment.
    Constrained,
    /// Any remaining path, including an empty tail.
    Tail,
    /// At least one remaining segment.
    NonEmptyTail,
    /// Zero or one remaining segment.
    Optional,
}

/// Filter requests by their path information.
///
/// With `routing-regex` disabled, literal segments, whole-segment parameters,
/// `num`/`hex` constraints and whole-segment wildcards remain available. Regex
/// patterns and mixed segments such as `file-{id}.txt` require `routing-regex`.
#[derive(Clone)]
pub struct PathFilter {
    template: Option<Box<str>>,
    raw_value: String,
    path_wisps: Arc<[WispKind]>,
    valid: bool,
}

impl PathFilter {
    /// Inspect the parsed segments without parsing names and constraints again.
    /// Regex and mixed segments are reported as [`PathSegment::Constrained`].
    pub fn segments(&self) -> impl ExactSizeIterator<Item = PathSegment<'_>> {
        self.path_wisps.iter().map(|wisp| match wisp {
            WispKind::Const(lit) => PathSegment::Literal(&lit.0),
            WispKind::Named(name) => match crate::routing::split_wild_name(&name.0).0 {
                "*+" => PathSegment::NonEmptyTail,
                "*?" => PathSegment::Optional,
                "*" | "**" => PathSegment::Tail,
                _ => PathSegment::Parameter,
            },
            _ => PathSegment::Constrained,
        })
    }

    /// Match a complete, already decoded path, returning the original captures.
    /// Literal percent signs in the input must not cause a second decoding pass.
    /// A slash is always a segment boundary in this representation.
    #[must_use]
    pub fn capture_decoded(&self, path: &str) -> Option<crate::routing::PathParams> {
        let mut state = PathState::from_decoded_path(path);
        (state.is_valid_path() && self.detect(&mut state) && state.is_ended())
            .then_some(state.params)
    }

    /// Only unconditional, whole literal segments before any dynamic wisp.
    pub(crate) fn literal_prefix(&self) -> impl Iterator<Item = &str> {
        self.path_wisps.iter().map_while(|wisp| match wisp {
            WispKind::Const(ConstWisp(lit)) if !lit.is_empty() => Some(lit.as_str()),
            _ => None,
        })
    }

    pub(crate) fn compilable_segments(&self) -> Option<Vec<crate::routing::CompiledSegment>> {
        use crate::routing::{CompiledChars, CompiledSegment, WildcardMode};
        #[cfg(feature = "routing-regex")]
        use crate::routing::{CompiledComb, CompiledRegex};

        if !self.valid {
            return None;
        }
        let mut out = Vec::with_capacity(self.path_wisps.len());
        for wisp in self.path_wisps.iter() {
            match wisp {
                WispKind::Const(ConstWisp(lit)) => {
                    out.push(CompiledSegment::Literal(lit.as_str().into()));
                }
                WispKind::Named(NamedWisp(name)) => {
                    if name.starts_with("*+") {
                        out.push(CompiledSegment::CatchAll {
                            name: name.as_str().into(),
                            mode: WildcardMode::NonEmpty,
                        });
                    } else if name.starts_with("*?") {
                        out.push(CompiledSegment::CatchAll {
                            name: name.as_str().into(),
                            mode: WildcardMode::AtMostOne,
                        });
                    } else if name.starts_with('*') {
                        out.push(CompiledSegment::CatchAll {
                            name: name.as_str().into(),
                            mode: WildcardMode::Any,
                        });
                    } else {
                        out.push(CompiledSegment::Param(name.as_str().into()));
                    }
                }
                WispKind::Chars(chars) if chars.method_probe_safe => {
                    out.push(CompiledSegment::Chars(CompiledChars {
                        name: chars.name.as_str().into(),
                        checker: chars.checker.clone(),
                        min_width: chars.min_width,
                        max_width: chars.max_width,
                    }));
                }
                #[cfg(feature = "routing-regex")]
                WispKind::Regex(wisp) if !wisp.name.starts_with('*') => {
                    out.push(CompiledSegment::Regex(CompiledRegex {
                        name: wisp.name.as_str().into(),
                        regex: wisp.regex.clone(),
                        builder_id: wisp.builder_id,
                    }));
                }
                #[cfg(feature = "routing-regex")]
                WispKind::Comb(comb) if comb.wild_regex.is_none() => {
                    out.push(CompiledSegment::Comb(CompiledComb {
                        names: comb
                            .names
                            .iter()
                            .map(|n| Box::<str>::from(n.as_str()))
                            .collect(),
                        regex: comb.comb_regex.clone(),
                        regex_builder_ids: Arc::from(&*comb.regex_builder_ids),
                        #[cfg(feature = "matched-path")]
                        template: comb
                            .static_template
                            .clone()
                            .expect("non-wildcard CombWisp always has a static template"),
                    }));
                }
                _ => return None,
            }
        }
        Some(out)
    }

    #[cfg(feature = "matched-path")]
    pub(crate) fn append_static_matched_parts(&self, parts: &mut Vec<String>) -> bool {
        if !self.valid {
            return false;
        }
        for wisp in self.path_wisps.iter() {
            match wisp {
                WispKind::Const(ConstWisp(lit)) => parts.push(lit.clone()),
                WispKind::Named(NamedWisp(name)) => push_named_part(parts, name),
                WispKind::Chars(chars) => push_named_part(parts, &chars.name),
                #[cfg(feature = "routing-regex")]
                WispKind::Regex(wisp) => push_named_part(parts, &wisp.name),
                #[cfg(feature = "routing-regex")]
                WispKind::Comb(comb) => {
                    let Some(template) = &comb.static_template else {
                        return false;
                    };
                    if !template.is_empty() {
                        parts.push((**template).to_owned());
                    }
                }
            }
        }
        true
    }
}

impl Debug for PathFilter {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "path:{}", self.raw_value)
    }
}
#[async_trait]
impl Filter for PathFilter {
    #[inline]
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        if self
            .path_wisps
            .iter()
            .any(|wisp| matches!(wisp, WispKind::Chars(chars) if !chars.method_probe_safe))
        {
            return Some(None);
        }
        Some(Some(self.detect(state)))
    }

    async fn filter_for_method(
        &self,
        _req: &mut Request,
        state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<bool> {
        // Character checkers registered by the application are callbacks too.
        // Only the built-in num/hex checkers are known to be safe to replay.
        if self
            .path_wisps
            .iter()
            .any(|wisp| matches!(wisp, WispKind::Chars(chars) if !chars.method_probe_safe))
        {
            return None;
        }
        Some(self.detect(state))
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, _req: &mut Request, state: &mut PathState<'_>) -> Option<bool> {
        Some(self.detect(state))
    }

    #[inline]
    async fn filter(&self, _req: &mut Request, state: &mut PathState<'_>) -> bool {
        self.detect(state)
    }
    #[inline]
    fn path_template(&self) -> Option<&str> {
        self.valid
            .then(|| self.template.as_deref().unwrap_or(&self.raw_value))
    }

    fn info(&self) -> FilterInfo {
        FilterInfo::Path(self.raw_value.clone())
    }
}
impl PathFilter {
    #[inline]
    fn parse(raw_value: String, registry: Option<&WispRegistry>) -> Result<Self, String> {
        if raw_value.is_empty() {
            tracing::warn!("you should not add empty string as path filter");
        } else if raw_value == "/" {
            tracing::warn!("you should not add '/' as path filter");
        }
        let mut parser = PathParser::new(&raw_value);
        let path_wisps = match parser.parse_with(registry) {
            Ok(path_wisps) => path_wisps,
            Err(e) => {
                return Err(format!("{e}, raw_value: {raw_value}"));
            }
        };
        let template = (parser.copied != 0).then(|| {
            parser.template.extend(&parser.path[parser.copied..]);
            if raw_value.starts_with('/') {
                parser.template.insert(0, '/');
            }
            parser.template.into_boxed_str()
        });
        Ok(Self {
            template,
            raw_value,
            path_wisps: path_wisps.into(),
            valid: true,
        })
    }

    #[inline]
    fn invalid(raw_value: String) -> Self {
        Self {
            template: None,
            raw_value,
            path_wisps: Arc::default(),
            valid: false,
        }
    }

    /// Creates a new `PathFilter`.
    ///
    /// Invalid path patterns are logged and converted into a filter that never matches.
    /// Use [`PathFilter::try_new`] to handle malformed patterns explicitly.
    #[inline]
    pub fn new(value: impl Into<String>) -> Self {
        let raw_value = value.into();
        match Self::parse(raw_value.clone(), None) {
            Ok(filter) => filter,
            Err(error) => {
                tracing::error!(error = %error, "invalid path filter pattern");
                Self::invalid(raw_value)
            }
        }
    }

    /// Try creating new `PathFilter`.
    ///
    /// # Errors
    ///
    /// Returns an error when the path pattern is malformed.
    #[inline]
    pub fn try_new(value: impl Into<String>) -> Result<Self, String> {
        Self::parse(value.into(), None)
    }

    /// Register new path wisp builder.
    #[inline]
    pub fn register_wisp_builder<B>(name: impl Into<String>, builder: B)
    where
        B: WispBuilder + 'static,
    {
        let name = name.into();
        // A replaced builder may register another rule from its destructor.
        let previous = WISP_BUILDERS
            .write()
            .builders
            .insert(name, Arc::new(builder));
        drop(previous);
    }
    /// Register new path part regex.
    #[inline]
    #[cfg(feature = "routing-regex")]
    pub fn register_wisp_regex(name: impl Into<String>, regex: Regex) {
        Self::register_wisp_builder(name, RegexWispBuilder::new(regex));
    }
    /// Detect is that path is match.
    pub fn detect(&self, state: &mut PathState<'_>) -> bool {
        if !self.valid {
            return false;
        }
        let checkpoint = state.checkpoint();
        for ps in self.path_wisps.iter() {
            let row = state.cursor.0;
            if ps.detect(state) {
                if row == state.cursor.0 && row != state.parts_len() {
                    state.rollback(checkpoint);
                    return false;
                }
            } else {
                state.rollback(checkpoint);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::PathParser;
    use crate::routing::{PathFilter, PathState};

    #[test]
    fn escaped_opening_brace_at_segment_start() {
        for path in ["/{{literal}}", "/{{literal}}/{id}"] {
            let filter = PathFilter::try_new(path).unwrap();
            assert_eq!(
                filter.segments().next(),
                Some(super::PathSegment::Literal("{literal}"))
            );
            let decoded = if path.ends_with("/{id}") {
                "/{literal}/42"
            } else {
                "/{literal}"
            };
            assert!(filter.capture_decoded(decoded).is_some());
        }
    }

    #[test]
    fn compiled_pattern_inspection_and_decoded_captures() {
        use super::PathSegment::{Constrained, Literal, NonEmptyTail, Optional, Parameter, Tail};
        let filter = PathFilter::try_new("/api/{id:num}/{name}/{*+tail}").unwrap();
        assert_eq!(
            filter.segments().collect::<Vec<_>>(),
            [Literal("api"), Constrained, Parameter, NonEmptyTail]
        );
        let cloned = filter.clone();
        assert!(std::sync::Arc::ptr_eq(
            &filter.path_wisps,
            &cloned.path_wisps
        ));
        let params = cloned.capture_decoded("/api/42/%2F/a/b").unwrap();
        assert_eq!(params["name"], "%2F");
        assert_eq!(params["tail"], "a/b");
        assert!(filter.capture_decoded("/api/42/x").is_none());
        assert!(filter.capture_decoded("/api/no/x/y").is_none());
        let single = PathFilter::try_new("/{x}").unwrap();
        assert!(single.capture_decoded("/x/y").is_none());
        assert_eq!(single.capture_decoded("/%2e").unwrap()["x"], "%2e");
        assert!(single.capture_decoded("/a\0b").is_none());
        assert!(single.capture_decoded("/a\\b").is_none());
        for (pattern, segment) in [("/{*r}", Tail), ("/{**r}", Tail), ("/{*?r}", Optional)] {
            assert_eq!(
                PathFilter::try_new(pattern).unwrap().segments().next(),
                Some(segment)
            );
        }
    }

    #[test]
    fn decoded_wildcard_encodes_each_segment_once() {
        let filter = PathFilter::try_new("/files/{**rest}").unwrap();
        let params = filter.capture_decoded("/files/%2F/a b/猫/").unwrap();
        assert_eq!(
            params.tail_segments().unwrap().collect::<Vec<_>>(),
            ["%2F", "a b", "猫", ""]
        );
        assert_eq!(
            params.tail_raw_segments().unwrap().collect::<Vec<_>>(),
            ["%252F", "a%20b", "%E7%8C%AB", ""]
        );

        let empty = filter.capture_decoded("/files").unwrap();
        assert_eq!(empty.tail(), Some(""));
        assert_eq!(empty.tail_segments().unwrap().len(), 0);
        assert_eq!(empty.tail_raw_segments().unwrap().count(), 0);
    }

    #[cfg(feature = "routing-regex")]
    #[test]
    fn decoded_wildcard_uses_decoded_prefix_length() {
        let filter = PathFilter::try_new("/first{id}world{**rest}").unwrap();
        for suffix in ["report", "x", "猫"] {
            let path = format!("/first%20world{suffix}");
            let params = filter.capture_decoded(&path).unwrap();
            assert_eq!(params["id"], "%20");
            assert_eq!(params.tail(), Some(suffix));
            let raw = params.tail_raw_segments().unwrap().next().unwrap();
            assert_eq!(crate::routing::decode_url_path(raw), suffix);
        }

        // URI input must retain the original spelling of percent escapes.
        let mut state = PathState::from_borrowed_path("/first%20worlda%2fb");
        assert!(filter.detect(&mut state));
        assert_eq!(state.params.tail(), Some("a/b"));
        assert_eq!(
            state.params.tail_raw_segments().unwrap().next(),
            Some("a%2fb")
        );
    }

    #[test]
    fn decoded_tail_matches_per_segment_encoding_after_normalization() {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

        let filter = PathFilter::try_new("/files/{**rest}").unwrap();
        for (input, segments) in [
            ("/files/", &[][..]),
            (
                "/files/old/../css//./site/main.css",
                &["css", "site", "main.css"],
            ),
            ("/files/%2f/猫/%/a b/", &["%2f", "猫", "%", "a b", ""]),
            ("/files/a-b_c.~!/@?=/", &["a-b_c.~!", "@?=", ""]),
            (
                "/files/a/b/c/d/e/f/g/h/i",
                &["a", "b", "c", "d", "e", "f", "g", "h", "i"],
            ),
        ] {
            let params = filter.capture_decoded(input).unwrap();
            let untouched = params.clone();
            let expected = segments
                .iter()
                .map(|s| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string())
                .collect::<Vec<_>>();
            assert_eq!(params.tail(), Some(segments.join("/").as_str()), "{input}");
            assert_eq!(
                params.tail_segments().unwrap().collect::<Vec<_>>(),
                segments,
                "{input}"
            );
            for _ in 0..2 {
                assert_eq!(
                    params.tail_raw_segments().unwrap().collect::<Vec<_>>(),
                    expected,
                    "{input}"
                );
            }
            assert_eq!(params, untouched);
            assert_eq!(format!("{params:?}"), format!("{untouched:?}"));
        }
    }

    #[cfg(feature = "routing-regex")]
    #[test]
    fn partial_wildcard_regex_leaves_cursor_and_captures_untouched() {
        use super::{PathWisp, RegexWisp};

        let mut state = PathState::from_borrowed_path("/prefix%2fpart/file.txt/");
        state.forward(6);
        let before = state.clone();
        let partial = RegexWisp {
            name: "**rest".into(),
            regex: regex::Regex::new("part").unwrap(),
            builder_id: 0,
        };
        assert!(!partial.detect(&mut state));
        assert_eq!(state, before);
        let full = RegexWisp::new("**rest".into(), ".+").unwrap();
        assert!(full.detect(&mut state));
        assert!(state.is_ended());
        assert_eq!(
            state.params.tail_segments().unwrap().collect::<Vec<_>>(),
            ["/part", "file.txt", ""]
        );
        assert_eq!(
            state
                .params
                .tail_raw_segments()
                .unwrap()
                .collect::<Vec<_>>(),
            ["%2fpart", "file.txt", ""]
        );
    }

    #[test]
    fn independent_registries_can_share_a_rule_name() {
        use super::{CharsWispBuilder, WispRegistry};
        let mut decimal = WispRegistry::default();
        let mut hex = WispRegistry::default();
        decimal.register("custom", CharsWispBuilder::builtin(super::is_num));
        hex.register("custom", CharsWispBuilder::builtin(super::is_hex));
        let first = decimal.parse("/{id:custom}").unwrap();
        let second = hex.parse("/{id:custom}").unwrap();
        assert!(!first.detect(&mut PathState::from_borrowed_path("/ff")));
        assert!(second.detect(&mut PathState::from_borrowed_path("/ff")));
        assert!(WispRegistry::default().parse("/{id:custom}").is_err());
    }

    #[test]
    fn builder_can_register_another_rule() {
        use super::{CharsWispBuilder, WISP_BUILDERS, WispBuilder, WispKind};

        struct Register;
        impl WispBuilder for Register {
            fn build(
                &self,
                name: String,
                sign: String,
                args: Vec<String>,
            ) -> Result<WispKind, String> {
                // Fail instead of hanging if a read guard survives into this callback.
                assert!(
                    WISP_BUILDERS
                        .try_write_for(std::time::Duration::from_secs(2))
                        .is_some()
                );
                PathFilter::register_wisp_builder(
                    "nestedhex",
                    CharsWispBuilder::builtin(super::is_hex),
                );
                CharsWispBuilder::builtin(super::is_num).build(name, sign, args)
            }
        }

        PathFilter::register_wisp_builder("registerhex", Register);
        let filter = PathFilter::try_new("/{id:registerhex}/{value:nestedhex}").unwrap();
        assert!(filter.detect(&mut PathState::from_borrowed_path("/42/ff")));
    }

    #[cfg(not(feature = "routing-regex"))]
    #[test]
    fn minimal_routes_reject_regex_and_mixed_segments() {
        for pattern in [r"/{id|\d+}", "/file-{id}.txt"] {
            let error = PathFilter::try_new(pattern).unwrap_err();
            assert!(error.contains("routing-regex"), "{error}");
            let filter = PathFilter::new(pattern);
            for path in ["", "/", "/file-123.txt", "/123"] {
                let mut state = PathState::from_borrowed_path(path);
                let cursor = state.cursor;
                assert!(!filter.detect(&mut state));
                assert_eq!(state.cursor, cursor);
                assert!(state.params.is_empty());
            }
        }
    }

    #[test]
    fn basic_routes_work_without_regex() {
        for (pattern, path, name, value) in [
            ("/hello", "/hello", "", ""),
            ("/你好/{name}", "/你好/世界", "name", "世界"),
            ("/users/{id:num}", "/users/123", "id", "123"),
            ("/files/{id:hex}", "/files/aF09", "id", "aF09"),
            ("/files/{**rest}", "/files/a/b.txt", "rest", "a/b.txt"),
        ] {
            let filter = PathFilter::try_new(pattern).unwrap();
            let mut state = PathState::from_borrowed_path(path);
            assert!(filter.detect(&mut state), "{pattern}: {path}");
            assert!(state.is_ended());
            if !name.is_empty() {
                assert_eq!(state.params.get(name).map(String::as_str), Some(value));
            }
        }
        for (pattern, path) in [
            ("/users/{id:num}", "/users/abc"),
            ("/files/{id:hex}", "/files/xyz"),
            ("/files/{*+rest}", "/files"),
        ] {
            let filter = PathFilter::try_new(pattern).unwrap();
            let mut state = PathState::from_borrowed_path(path);
            assert!(!filter.detect(&mut state), "{pattern}: {path}");
        }
    }
    #[test]
    fn test_parse_empty() {
        let segments = PathParser::new("").parse().unwrap();
        assert!(segments.is_empty());
    }
    #[test]
    fn test_parse_root() {
        let segments = PathParser::new("/").parse().unwrap();
        assert!(segments.is_empty());
    }

    #[test]
    fn test_parse_single_const() {
        let segments = PathParser::new("/hello").parse().unwrap();
        assert_eq!(format!("{segments:?}"), r#"[ConstWisp("hello")]"#);
    }
    #[test]
    fn test_parse_multi_const() {
        let segments = PathParser::new("/hello/world").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[ConstWisp("hello"), ConstWisp("world")]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_single_regex() {
        let segments = PathParser::new(r"/{abc|\d+}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[RegexWisp { name: "abc", regex: Regex("^\\d+$") }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_wildcard_regex() {
        let segments = PathParser::new(r"/{abc|\d+\.+}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[RegexWisp { name: "abc", regex: Regex("^\\d+\\.+$") }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_single_regex_with_prefix() {
        let segments = PathParser::new(r"/prefix_{abc|\d+}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["abc"], comb_regex: Regex("^prefix_(?<abc>\\d+)$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_single_regex_with_suffix() {
        let segments = PathParser::new(r"/{abc|\d+}_suffix.png").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["abc"], comb_regex: Regex("^(?<abc>\\d+)_suffix\\.png$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_single_regex_with_prefix_and_suffix() {
        let segments = PathParser::new(r"/prefix{abc|\d+}suffix.png")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["abc"], comb_regex: Regex("^prefix(?<abc>\\d+)suffix\\.png$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_dot_after_param() {
        let segments = PathParser::new(r"/{pid}/show/{table_name}.bu")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[NamedWisp("pid"), ConstWisp("show"), CombWisp { names: ["table_name"], comb_regex: Regex("^(?<table_name>.*)\\.bu$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_multi_regex() {
        let segments = PathParser::new(r"/first{id}/prefix{abc|\d+}")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, CombWisp { names: ["abc"], comb_regex: Regex("^prefix(?<abc>\\d+)$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_multi_regex_with_prefix() {
        let segments = PathParser::new(r"/first{id}/prefix{abc|\d+}")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, CombWisp { names: ["abc"], comb_regex: Regex("^prefix(?<abc>\\d+)$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_multi_regex_with_suffix() {
        let segments = PathParser::new(r"/first{id|\d+}/prefix{abc|\d+}")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>\\d+)$"), wild_regex: None, wild_start: None }, CombWisp { names: ["abc"], comb_regex: Regex("^prefix(?<abc>\\d+)$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_multi_regex_with_prefix_and_suffix() {
        let segments = PathParser::new(r"/first{id}/prefix{abc|\d+}ext")
            .parse()
            .unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, CombWisp { names: ["abc"], comb_regex: Regex("^prefix(?<abc>\\d+)ext$"), wild_regex: None, wild_start: None }]"#
        );
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_rest() {
        let segments = PathParser::new(r"/first{id}/{**rest}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, NamedWisp("**rest")]"#
        );

        let segments = PathParser::new(r"/first{id}/{*+rest}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, NamedWisp("*+rest")]"#
        );

        let segments = PathParser::new(r"/first{id}/{*?rest}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id"], comb_regex: Regex("^first(?<id>.*)$"), wild_regex: None, wild_start: None }, NamedWisp("*?rest")]"#
        );
    }
    #[test]
    fn test_parse_num() {
        assert!(PathParser::new(r"/first{id:num}").parse().is_err());
    }
    #[test]
    fn test_chars_wisp_contiguous_and_byte_forward() {
        use std::sync::Arc;

        use super::{CharsWisp, PathWisp, is_num};
        // Stops at the first non-matching char (a contiguous run): "1a2"
        // captures only "1" and leaves "a2".
        let wisp = CharsWisp {
            name: "id".to_owned(),
            checker: Arc::new(is_num),
            method_probe_safe: false,
            min_width: 1,
            max_width: None,
        };
        let mut state = PathState::from_borrowed_path("1a2");
        assert!(wisp.detect(&mut state));
        assert_eq!(state.params.get("id").map(String::as_str), Some("1"));
        assert_eq!(state.pick(), Some("a2"));

        // Multi-byte chars: the cursor advances by byte length, not char count,
        // so the whole `é` segment is consumed and the next part is reachable.
        // (With a char-count forward the cursor would land inside `é`.)
        let wisp = CharsWisp {
            name: "x".to_owned(),
            checker: Arc::new(|c: char| c != '/'),
            method_probe_safe: false,
            min_width: 1,
            max_width: None,
        };
        let mut state = PathState::from_borrowed_path("\u{00E9}/rest");
        assert!(wisp.detect(&mut state));
        assert_eq!(state.params.get("x").map(String::as_str), Some("\u{00E9}"));
        assert_eq!(state.pick(), Some("rest"));
    }
    #[test]
    fn test_parse_named_follow_another_panic() {
        assert!(PathParser::new(r"/first{id}{id2}ext2").parse().is_err());
    }

    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_comb_1() {
        let segments = PathParser::new(r"/first{id}world{**rest}").parse().unwrap();
        assert_eq!(
            format!("{segments:?}"),
            r#"[CombWisp { names: ["id", "rest"], comb_regex: Regex("^first(?<id>.*)world"), wild_regex: Some(Regex(".*")), wild_start: Some("**") }]"#
        );

        let filter = PathFilter::new("/first{id}world{**rest}");
        let mut state = PathState::from_borrowed_path("first123world.ext");
        assert!(filter.detect(&mut state));
        // The wild capture must be the tail only, not include the comb prefix.
        assert_eq!(state.params.get("id").map(String::as_str), Some("123"));
        assert_eq!(state.params.get("rest").map(String::as_str), Some(".ext"));
    }

    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_comb_2() {
        let filter = PathFilter::new("/abc/hello{id}world{**rest}");
        let mut state = PathState::from_borrowed_path("abc/hello123world.ext");
        assert!(filter.detect(&mut state));
    }

    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_comb_3() {
        let filter = PathFilter::new("/{id}/{name}!hello.bu");
        let mut state = PathState::from_borrowed_path("123/gold!hello.bu");
        assert!(filter.detect(&mut state));
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_comb_4() {
        let filter = PathFilter::new("/abc/l{**rest}");
        let mut state = PathState::from_borrowed_path("abc/llo1");
        assert!(filter.detect(&mut state));

        let mut state = PathState::from_borrowed_path("abc/hello1");
        assert!(!filter.detect(&mut state));
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_parse_comb_5() {
        let filter = PathFilter::new(r"/abc/t{**rest|\d+}");
        // After the literal `t` is consumed, the remaining `11` matches `\d+`, so
        // this is a match with `rest = "11"` (the wild regex is checked against the
        // tail, not the already-consumed `t` prefix).
        let mut state = PathState::from_borrowed_path("abc/t11");
        assert!(filter.detect(&mut state));
        assert_eq!(state.params.get("rest").map(String::as_str), Some("11"));

        // `lo1` / `11a` tails are not all digits, so `\d+` rejects them.
        let mut state = PathState::from_borrowed_path("abc/tlo1");
        assert!(!filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("abc/t11a");
        assert!(!filter.detect(&mut state));
    }

    #[test]
    fn test_parse_rest2_failed() {
        assert!(
            PathParser::new(r"/first{id}{*ext}/{**rest}")
                .parse()
                .is_err()
        );
    }

    #[test]
    fn test_parse_rest_failed1() {
        assert!(
            PathParser::new(r"/first{id}ext2/{**rest}{id}")
                .parse()
                .is_err()
        );
    }
    #[test]
    fn test_parse_rest_failed2() {
        assert!(
            PathParser::new(r"/first{id}ext2/{**rest}wefwe")
                .parse()
                .is_err()
        );
    }
    #[test]
    fn test_parse_many_slashes() {
        let wisps = PathParser::new(r"/first///second//{id}").parse().unwrap();
        assert_eq!(wisps.len(), 3);
    }

    #[test]
    fn test_detect_consts() {
        let filter = PathFilter::new("/hello/world");
        let mut state = PathState::from_borrowed_path("hello/world");
        assert!(filter.detect(&mut state));
    }
    #[test]
    fn test_detect_consts0() {
        let filter = PathFilter::new("/hello/world/");
        let mut state = PathState::from_borrowed_path("hello/world");
        assert!(filter.detect(&mut state));
    }
    #[test]
    fn test_detect_consts1() {
        let filter = PathFilter::new("/hello/world");
        let mut state = PathState::from_borrowed_path("hello/world/");
        assert!(filter.detect(&mut state));
    }
    #[test]
    fn test_detect_consts2() {
        let filter = PathFilter::new("/hello/world2");
        let mut state = PathState::from_borrowed_path("hello/world");
        assert!(!filter.detect(&mut state));
    }

    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_detect_const_and_named() {
        let filter = PathFilter::new("/hello/world{id}");
        let mut state = PathState::from_borrowed_path("hello/worldabc");
        filter.detect(&mut state);
    }

    #[test]
    fn test_detect_many() {
        let filter = PathFilter::new("/users/{id}/emails");
        let mut state = PathState::from_borrowed_path("/users/29/emails");
        assert!(filter.detect(&mut state));
    }
    #[test]
    fn test_detect_many_slashes() {
        let filter = PathFilter::new("/users/{id}/emails");
        let mut state = PathState::from_borrowed_path("/users///29//emails");
        assert!(filter.detect(&mut state));
    }
    #[test]
    #[cfg(feature = "routing-regex")]
    fn test_detect_named_regex() {
        PathFilter::register_wisp_regex(
            "guid",
            regex::Regex::new("[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}").unwrap(),
        );
        let filter = PathFilter::new("/users/{id:guid}");
        let mut state =
            PathState::from_borrowed_path("/users/123e4567-h89b-12d3-a456-9AC7CBDCEE52");
        assert!(!filter.detect(&mut state));

        let mut state =
            PathState::from_borrowed_path("/users/123e4567-e89b-12d3-a456-9AC7CBDCEE52");
        assert!(filter.detect(&mut state));
        #[cfg(feature = "matched-path")]
        assert_eq!(
            state.matched_parts,
            vec!["users".to_owned(), "{id}".to_owned()]
        );
    }
    #[test]
    fn test_detect_wildcard() {
        let filter = PathFilter::new("/users/{id}/{**rest}");
        let mut state = PathState::from_borrowed_path("/users/12/facebook/insights/23");
        assert!(filter.detect(&mut state));
        #[cfg(feature = "matched-path")]
        assert_eq!(
            state.matched_parts,
            vec!["users".to_owned(), "{id}".to_owned(), "{**rest}".to_owned()]
        );
        let mut state = PathState::from_borrowed_path("/users/12/");
        assert!(filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12");
        assert!(filter.detect(&mut state));
        #[cfg(feature = "matched-path")]
        assert_eq!(
            state.matched_parts,
            vec!["users".to_owned(), "{id}".to_owned(), "{**rest}".to_owned()]
        );

        let filter = PathFilter::new("/users/{id}/{*+rest}");
        let mut state = PathState::from_borrowed_path("/users/12/facebook/insights/23");
        assert!(filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12/");
        assert!(!filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12");
        assert!(!filter.detect(&mut state));

        let filter = PathFilter::new("/users/{id}/{*?rest}");
        let mut state = PathState::from_borrowed_path("/users/12/facebook/insights/23");
        assert!(!filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12/");
        assert!(filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12");
        assert!(filter.detect(&mut state));
        let mut state = PathState::from_borrowed_path("/users/12/abc");
        assert!(filter.detect(&mut state));
        #[cfg(feature = "matched-path")]
        assert_eq!(
            state.matched_parts,
            vec!["users".to_owned(), "{id}".to_owned(), "{*?rest}".to_owned()]
        );
    }

    #[test]
    fn test_try_new_invalid_pattern_returns_err() {
        let payload = [
            0x2f, 0x75, 0x73, 0xe5, 0x72, 0x73, 0x2f, 0x3c, 0x01, 0x00, 0x7d, 0x06, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x0a,
        ];
        let pattern = String::from_utf8_lossy(&payload);
        let error = PathFilter::try_new(pattern.as_ref()).unwrap_err();
        assert!(error.contains("const part is empty string"));
    }

    #[test]
    fn test_new_invalid_pattern_never_matches() {
        let payload = [
            0x2f, 0x75, 0x73, 0xe5, 0x72, 0x73, 0x2f, 0x3c, 0x01, 0x00, 0x7d, 0x06, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x0a,
        ];
        let pattern = String::from_utf8_lossy(&payload);
        let filter = std::panic::catch_unwind(|| PathFilter::new(pattern.as_ref()))
            .expect("PathFilter::new should not panic on malformed patterns");

        let mut state = PathState::from_borrowed_path("/users/29/emails");
        assert!(!filter.detect(&mut state));
    }

    #[test]
    fn unclosed_braces_are_rejected() {
        for malformed in ["/{id", "/users/{id", "/{id:num", "/{id:num[1..3]"] {
            assert!(
                PathFilter::try_new(malformed).is_err(),
                "expected error for unclosed pattern `{malformed}`"
            );
        }
        #[cfg(feature = "routing-regex")]
        for malformed in [r"/{id|\d+", r"/prefix-{id|\d+"] {
            assert!(
                PathFilter::try_new(malformed).is_err(),
                "expected error for unclosed regex pattern `{malformed}`"
            );
        }
    }

    #[cfg(feature = "routing-regex")]
    #[test]
    fn templates_preserve_runtime_capture_names() {
        use crate::routing::Filter;
        let filter = PathFilter::try_new(r"/posts/{id|\d{1,3}}/v{revision|\d+}/{**tail}").unwrap();
        assert_eq!(
            filter.path_template(),
            Some("/posts/{id}/v{revision}/{tail}")
        );
        assert!(filter.detect(&mut PathState::from_borrowed_path("/posts/42/v3/a/b")));
    }

    #[test]
    #[cfg(feature = "routing-regex")]
    fn escaped_trailing_dollar_and_comb_validation_work() {
        let single = PathFilter::try_new(r"/price/{amount|\d+\$}").unwrap();
        let mut state = PathState::from_borrowed_path("/price/42$");
        assert!(single.detect(&mut state));
        assert_eq!(state.params.get("amount").map(String::as_str), Some("42$"));

        let mut trailing_garbage = PathState::from_borrowed_path("/price/42$extra");
        assert!(!single.detect(&mut trailing_garbage));

        let combined = PathFilter::try_new(r"/item-{amount|\d+\$}-ok").unwrap();
        let mut state = PathState::from_borrowed_path("/item-99$-ok");
        assert!(combined.detect(&mut state));
        assert_eq!(state.params.get("amount").map(String::as_str), Some("99$"));

        // Duplicate parameter names and non-terminal wildcards inside CombWisp must fail.
        assert!(PathFilter::try_new("/{id}/prefix-{id}.txt").is_err());
        assert!(PathFilter::try_new("/a-{id}-b-{id}").is_err());
        assert!(PathFilter::try_new("/prefix-{**rest}/trailing").is_err());
    }
}
