//! Reverse-proxy trust chain middleware (`Forwarded` and `X-Forwarded-*`).
//!
//! [`TrustedProxies`] validates that the immediate TCP/IP peer belongs to an
//! explicitly configured set of reverse-proxy IP addresses or CIDR subnets before
//! parsing RFC 7239 `Forwarded` or `X-Forwarded-For` / `X-Forwarded-Proto` headers.
//!
//! # Security
//!
//! - **Secure by default**: [`TrustedProxies::new()`] trusts no proxies until you explicitly add
//!   IPs or CIDR ranges via [`TrustedProxies::add_cidr`], [`TrustedProxies::try_add_cidr`],
//!   [`TrustedProxies::trust_loopback`], or [`TrustedProxies::trust_private`].
//! - **Immediate-peer gate**: If the immediate connection peer is not in the trusted set (or is a
//!   Unix/unknown socket), all forwarding headers are ignored completely so untrusted clients
//!   cannot spoof their IP address or request scheme.
//! - **Right-to-left hop traversal**: Forwarding headers are traversed from the rightmost hop
//!   (closest to your server) toward the left up to [`TrustedProxies::max_hops`], stopping at the
//!   first untrusted IP address.
//! - **Header selection**: By default, RFC 7239 `Forwarded` takes precedence when present, falling
//!   back to `X-Forwarded-For` and `X-Forwarded-Proto`. If your reverse proxy only sets
//!   `X-Forwarded-*` and does **not** strip client-supplied `Forwarded` headers, disable RFC 7239
//!   parsing with `.use_forwarded(false)`. Conversely, if your proxy only sets `Forwarded` and does
//!   not strip `X-Forwarded-*`, call `.use_x_forwarded(false)`.
//! - **Explicit `X-Forwarded-Proto` provenance**: Because internal proxies and sidecars frequently
//!   append to `X-Forwarded-For` while passing `X-Forwarded-Proto` through unchanged,
//!   [`TrustedProxies`] defaults to [`XForwardedProtoPolicy::LastEntry`] (trusting only the
//!   rightmost `X-Forwarded-Proto` value). Multi-hop `X-Forwarded-Proto` traversal requires
//!   explicit opt-in via [`TrustedProxies::x_forwarded_proto_hops`],
//!   [`TrustedProxies::align_x_forwarded_proto_with_for`], or
//!   [`TrustedProxies::x_forwarded_proto_policy`].
//!
//! # Example
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::trusted_proxies::{DepotTrustedProxyExt, TrustedProxies};
//!
//! #[handler]
//! async fn whoami(req: &mut Request, depot: &mut Depot) -> String {
//!     format!(
//!         "ip={:?} remote={} scheme={}",
//!         depot.trusted_client_ip(),
//!         req.remote_addr(),
//!         req.scheme()
//!     )
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let proxies = TrustedProxies::new()
//!         .trust_loopback()
//!         .add_cidr("10.0.0.0/8")
//!         .max_hops(2);
//!
//!     let router = Router::new().get(whoami);
//!     let service = Service::new(router).hoop(proxies);
//!
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor).serve(service).await;
//! }
//! ```

use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::str::FromStr;

use salvo_core::conn::SocketAddr;
use salvo_core::http::header::{FORWARDED, HeaderMap};
use salvo_core::http::uri::Scheme;
use salvo_core::http::{Request, Response};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// Key used to store [`TrustedClientInfo`] in [`Depot`].
pub const TRUSTED_CLIENT_INFO_KEY: &str = "::salvo::trusted_proxies::client_info";

const X_FORWARDED_FOR: &str = "x-forwarded-for";
const X_FORWARDED_PROTO: &str = "x-forwarded-proto";

/// Error returned when parsing an [`IpNet`] CIDR subnet or IP address fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpNetParseError {
    /// The IP address portion could not be parsed as IPv4 or IPv6.
    InvalidAddr,
    /// The `/prefix` length could not be parsed or exceeded the address family width.
    InvalidPrefix,
}

impl Display for IpNetParseError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddr => f.write_str("invalid IP address in CIDR specification"),
            Self::InvalidPrefix => f.write_str("invalid prefix length in CIDR specification"),
        }
    }
}

impl StdError for IpNetParseError {}

/// An IPv4 or IPv6 CIDR network prefix (or single host address).
///
/// Both CIDR notation (`"10.0.0.0/8"`, `"fd00::/8"`) and bare IP literals
/// (`"127.0.0.1"`, `"::1"`) are accepted by [`FromStr`]. IPv4-mapped IPv6
/// addresses (`::ffff:a.b.c.d`) with prefix length `>= 96` are normalized to
/// their canonical IPv4 representation so dual-stack listeners match seamlessly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpNet {
    /// An IPv4 network prefix.
    V4 {
        /// Masked network address in host byte order.
        network: u32,
        /// Bitmask corresponding to `prefix_len`.
        mask: u32,
        /// Prefix length in bits (`0..=32`).
        prefix_len: u8,
    },
    /// An IPv6 network prefix.
    V6 {
        /// Masked network address in host byte order.
        network: u128,
        /// Bitmask corresponding to `prefix_len`.
        mask: u128,
        /// Prefix length in bits (`0..=128`).
        prefix_len: u8,
    },
}

impl IpNet {
    /// Creates a new [`IpNet`] from an [`IpAddr`] and prefix length.
    ///
    /// Host bits outside `prefix_len` are masked to zero.
    pub fn new(addr: IpAddr, prefix_len: u8) -> Result<Self, IpNetParseError> {
        match addr {
            IpAddr::V4(v4) => Self::new_v4(v4, prefix_len),
            IpAddr::V6(v6) => Self::new_v6(v6, prefix_len),
        }
    }

    /// Creates a new IPv4 [`IpNet`] from an [`Ipv4Addr`] and prefix length (`0..=32`).
    pub fn new_v4(addr: Ipv4Addr, prefix_len: u8) -> Result<Self, IpNetParseError> {
        if prefix_len > 32 {
            return Err(IpNetParseError::InvalidPrefix);
        }
        let mask = if prefix_len == 0 {
            0
        } else {
            u32::MAX << (32 - prefix_len)
        };
        let network = u32::from(addr) & mask;
        Ok(Self::V4 {
            network,
            mask,
            prefix_len,
        })
    }

    /// Creates a new IPv6 [`IpNet`] from an [`Ipv6Addr`] and prefix length (`0..=128`).
    ///
    /// IPv4-mapped IPv6 networks (`::ffff:a.b.c.d/96..=128`) are normalized to IPv4.
    pub fn new_v6(addr: Ipv6Addr, prefix_len: u8) -> Result<Self, IpNetParseError> {
        if prefix_len > 128 {
            return Err(IpNetParseError::InvalidPrefix);
        }
        if prefix_len >= 96
            && let Some(v4) = addr.to_ipv4_mapped()
        {
            return Self::new_v4(v4, prefix_len - 96);
        }
        let mask = if prefix_len == 0 {
            0
        } else {
            u128::MAX << (128 - prefix_len)
        };
        let network = u128::from(addr) & mask;
        Ok(Self::V6 {
            network,
            mask,
            prefix_len,
        })
    }

    /// Returns `true` if `ip` belongs to this network prefix.
    ///
    /// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are normalized to IPv4
    /// before matching against IPv4 subnets.
    #[inline]
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, normalize_ip(ip)) {
            (Self::V4 { network, mask, .. }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V6 { network, mask, .. }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            _ => false,
        }
    }

    /// Returns the prefix length in bits.
    #[inline]
    #[must_use]
    pub fn prefix_len(&self) -> u8 {
        match *self {
            Self::V4 { prefix_len, .. } | Self::V6 { prefix_len, .. } => prefix_len,
        }
    }
}

impl Display for IpNet {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match *self {
            Self::V4 {
                network,
                prefix_len,
                ..
            } => write!(f, "{}/{prefix_len}", Ipv4Addr::from(network)),
            Self::V6 {
                network,
                prefix_len,
                ..
            } => write!(f, "{}/{prefix_len}", Ipv6Addr::from(network)),
        }
    }
}

impl From<Ipv4Addr> for IpNet {
    #[inline]
    fn from(addr: Ipv4Addr) -> Self {
        Self::V4 {
            network: u32::from(addr),
            mask: u32::MAX,
            prefix_len: 32,
        }
    }
}

impl From<Ipv6Addr> for IpNet {
    #[inline]
    fn from(addr: Ipv6Addr) -> Self {
        if let Some(v4) = addr.to_ipv4_mapped() {
            return Self::from(v4);
        }
        Self::V6 {
            network: u128::from(addr),
            mask: u128::MAX,
            prefix_len: 128,
        }
    }
}

impl From<IpAddr> for IpNet {
    #[inline]
    fn from(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(v4) => Self::from(v4),
            IpAddr::V6(v6) => Self::from(v6),
        }
    }
}

impl FromStr for IpNet {
    type Err = IpNetParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Some((addr_part, prefix_part)) = s.split_once('/') {
            if prefix_part.is_empty() || !prefix_part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(IpNetParseError::InvalidPrefix);
            }
            let addr = addr_part
                .parse::<IpAddr>()
                .map_err(|_| IpNetParseError::InvalidAddr)?;
            let prefix_len = prefix_part
                .parse::<u8>()
                .map_err(|_| IpNetParseError::InvalidPrefix)?;
            Self::new(addr, prefix_len)
        } else {
            let addr = s
                .parse::<IpAddr>()
                .map_err(|_| IpNetParseError::InvalidAddr)?;
            Ok(Self::from(addr))
        }
    }
}

/// Verified client metadata extracted from trusted proxy forwarding headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedClientInfo {
    /// Resolved client IP address (with IPv4-mapped IPv6 normalized to IPv4).
    pub client_ip: IpAddr,
    /// Optional client port parsed from the forwarding header, if present.
    pub client_port: Option<u16>,
    /// Optional validated request scheme (`http` or `https`) reported by the proxy chain.
    pub scheme: Option<Scheme>,
    /// Number of trusted proxy hops traversed in forwarding headers.
    pub hops: usize,
}

/// Extension trait for retrieving [`TrustedClientInfo`] from [`Depot`].
pub trait DepotTrustedProxyExt {
    /// Returns the full [`TrustedClientInfo`] extracted by [`TrustedProxies`], if present.
    fn trusted_client_info(&self) -> Option<&TrustedClientInfo>;

    /// Returns the verified client [`IpAddr`] extracted by [`TrustedProxies`], if present.
    fn trusted_client_ip(&self) -> Option<IpAddr>;
}

impl DepotTrustedProxyExt for Depot {
    #[inline]
    fn trusted_client_info(&self) -> Option<&TrustedClientInfo> {
        self.get::<TrustedClientInfo>(TRUSTED_CLIENT_INFO_KEY).ok()
    }

    #[inline]
    fn trusted_client_ip(&self) -> Option<IpAddr> {
        self.trusted_client_info().map(|info| info.client_ip)
    }
}

/// Policy controlling how `X-Forwarded-Proto` entries are selected across multiple
/// reverse-proxy hops.
///
/// Unlike RFC 7239 `Forwarded` (which binds `for=` and `proto=` parameters together on
/// each proxy hop), `X-Forwarded-For` and `X-Forwarded-Proto` are independent headers.
/// Internal proxies and sidecars commonly append to `X-Forwarded-For` while passing
/// `X-Forwarded-Proto` through unchanged, so inferring `X-Forwarded-Proto` depth from
/// `X-Forwarded-For` without an explicit alignment guarantee can select a
/// client-prepended scheme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XForwardedProtoPolicy {
    /// Trust only the rightmost `X-Forwarded-Proto` entry (default).
    ///
    /// Safe when an edge proxy sets or appends `X-Forwarded-Proto` and any inner
    /// proxies/sidecars pass `X-Forwarded-Proto` through unchanged (or also set the
    /// scheme they expect downstream to observe).
    #[default]
    LastEntry,
    /// Explicitly select the `hops`-th entry from the right of `X-Forwarded-Proto`
    /// (clamped by [`TrustedProxies::max_hops`]).
    ///
    /// `FixedHops(0)` disables `X-Forwarded-Proto` scheme extraction. If fewer than the
    /// required number of `X-Forwarded-Proto` entries are present, no scheme is trusted
    /// (`None`) rather than falling back to a potentially client-supplied leftmost entry.
    FixedHops(usize),
    /// Select the `X-Forwarded-Proto` entry aligned with the number of trusted
    /// `X-Forwarded-For` hops traversed (`ip_hops.max(1)` from the right).
    ///
    /// If `X-Forwarded-Proto` contains fewer entries than the traversed `X-Forwarded-For`
    /// hop count, no scheme is trusted (`None`).
    ///
    /// # Security
    ///
    /// Enable this **only** in topologies where every trusted proxy that appends to
    /// `X-Forwarded-For` is guaranteed to also append to (or overwrite)
    /// `X-Forwarded-Proto`.
    AlignWithFor,
}

/// Middleware that resolves real client IP and scheme behind trusted reverse proxies.
///
/// By default, no proxies are trusted. Add trusted proxy IPs or CIDR blocks using
/// [`TrustedProxies::add_cidr`], [`TrustedProxies::try_add_cidr`],
/// [`TrustedProxies::trust_loopback`], or [`TrustedProxies::trust_private`].
#[derive(Clone, Debug)]
pub struct TrustedProxies {
    subnets: Vec<IpNet>,
    max_hops: usize,
    use_forwarded: bool,
    use_x_forwarded: bool,
    x_forwarded_proto_policy: XForwardedProtoPolicy,
    rewrite_remote_addr: bool,
    rewrite_scheme: bool,
}

impl Default for TrustedProxies {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl TrustedProxies {
    /// Creates a new `TrustedProxies` middleware with an empty trust list.
    ///
    /// Defaults:
    /// - `max_hops`: unlimited (`usize::MAX`) across trusted proxy hops
    /// - `use_forwarded`: `true` (RFC 7239 `Forwarded`)
    /// - `use_x_forwarded`: `true` (`X-Forwarded-For` / `X-Forwarded-Proto`)
    /// - `x_forwarded_proto_policy`: [`XForwardedProtoPolicy::LastEntry`]
    /// - `rewrite_remote_addr`: `true`
    /// - `rewrite_scheme`: `true`
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            subnets: Vec::new(),
            max_hops: usize::MAX,
            use_forwarded: true,
            use_x_forwarded: true,
            x_forwarded_proto_policy: XForwardedProtoPolicy::LastEntry,
            rewrite_remote_addr: true,
            rewrite_scheme: true,
        }
    }

    /// Adds a trusted proxy CIDR subnet or single IP address (fallible).
    ///
    /// Accepts both CIDR notation (`"10.0.0.0/8"`, `"fd00::/8"`) and single IP
    /// literals (`"127.0.0.1"`, `"::1"`).
    #[inline]
    pub fn try_add_cidr(mut self, cidr: impl AsRef<str>) -> Result<Self, IpNetParseError> {
        let net = IpNet::from_str(cidr.as_ref())?;
        self.subnets.push(net);
        Ok(self)
    }

    /// Adds a trusted proxy CIDR subnet or single IP address.
    ///
    /// # Panics
    ///
    /// Panics if `cidr` is not a valid IP address or CIDR prefix. Use
    /// [`TrustedProxies::try_add_cidr`] for runtime/fallible configuration.
    #[inline]
    #[must_use]
    pub fn add_cidr(self, cidr: impl AsRef<str>) -> Self {
        match self.try_add_cidr(cidr) {
            Ok(this) => this,
            Err(err) => panic!("invalid trusted proxy CIDR: {err}"),
        }
    }

    /// Adds a pre-parsed [`IpNet`] to the trusted proxy list.
    #[inline]
    #[must_use]
    pub fn add_net(mut self, net: IpNet) -> Self {
        self.subnets.push(net);
        self
    }

    /// Adds a single [`IpAddr`] to the trusted proxy list.
    #[inline]
    #[must_use]
    pub fn add_ip(mut self, ip: IpAddr) -> Self {
        self.subnets.push(IpNet::from(ip));
        self
    }

    /// Trusts IPv4 (`127.0.0.0/8`) and IPv6 (`::1/128`) loopback addresses.
    #[inline]
    #[must_use]
    pub fn trust_loopback(mut self) -> Self {
        self.subnets.push(IpNet::V4 {
            network: 0x7F00_0000,
            mask: 0xFF00_0000,
            prefix_len: 8,
        });
        self.subnets.push(IpNet::from(Ipv6Addr::LOCALHOST));
        self
    }

    /// Trusts RFC 1918 private IPv4 networks (`10.0.0.0/8`, `172.16.0.0/12`,
    /// `192.168.0.0/16`) and RFC 4193 Unique Local IPv6 addresses (`fc00::/7`).
    #[inline]
    #[must_use]
    pub fn trust_private(mut self) -> Self {
        // 10.0.0.0/8
        self.subnets.push(IpNet::V4 {
            network: 0x0A00_0000,
            mask: 0xFF00_0000,
            prefix_len: 8,
        });
        // 172.16.0.0/12
        self.subnets.push(IpNet::V4 {
            network: 0xAC10_0000,
            mask: 0xFFF0_0000,
            prefix_len: 12,
        });
        // 192.168.0.0/16
        self.subnets.push(IpNet::V4 {
            network: 0xC0A8_0000,
            mask: 0xFFFF_0000,
            prefix_len: 16,
        });
        // fc00::/7
        self.subnets.push(IpNet::V6 {
            network: 0xFC00_0000_0000_0000_0000_0000_0000_0000,
            mask: 0xFE00_0000_0000_0000_0000_0000_0000_0000,
            prefix_len: 7,
        });
        self
    }

    /// Sets the maximum number of forwarding hops to traverse from right to left.
    ///
    /// Setting `0` disables forwarding header traversal.
    #[inline]
    #[must_use]
    pub fn max_hops(mut self, max_hops: usize) -> Self {
        self.max_hops = max_hops;
        self
    }

    /// Enables or disables parsing of the RFC 7239 `Forwarded` header.
    ///
    /// Defaults to `true`. Disable this if your upstream proxy only sets
    /// `X-Forwarded-*` and does not strip incoming `Forwarded` headers.
    #[inline]
    #[must_use]
    pub fn use_forwarded(mut self, enabled: bool) -> Self {
        self.use_forwarded = enabled;
        self
    }

    /// Enables or disables parsing of `X-Forwarded-For` and `X-Forwarded-Proto`.
    ///
    /// Defaults to `true`.
    #[inline]
    #[must_use]
    pub fn use_x_forwarded(mut self, enabled: bool) -> Self {
        self.use_x_forwarded = enabled;
        self
    }

    /// Sets the [`XForwardedProtoPolicy`] controlling how `X-Forwarded-Proto` is selected
    /// when multiple reverse-proxy hops are present.
    ///
    /// Defaults to [`XForwardedProtoPolicy::LastEntry`].
    #[inline]
    #[must_use]
    pub fn x_forwarded_proto_policy(mut self, policy: XForwardedProtoPolicy) -> Self {
        self.x_forwarded_proto_policy = policy;
        self
    }

    /// Explicitly trusts `hops` rightmost `X-Forwarded-Proto` entries
    /// ([`XForwardedProtoPolicy::FixedHops`]).
    ///
    /// Pass `1` for the default single-entry behavior, `0` to ignore `X-Forwarded-Proto`
    /// completely, or `N > 1` when `N` trusted proxies in front of your service each
    /// append to `X-Forwarded-Proto`. If a request arrives with fewer than `hops`
    /// `X-Forwarded-Proto` entries, no scheme is trusted (`None`).
    #[inline]
    #[must_use]
    pub fn x_forwarded_proto_hops(mut self, hops: usize) -> Self {
        self.x_forwarded_proto_policy = XForwardedProtoPolicy::FixedHops(hops);
        self
    }

    /// Aligns `X-Forwarded-Proto` selection with the number of trusted `X-Forwarded-For`
    /// hops traversed ([`XForwardedProtoPolicy::AlignWithFor`]) when `align` is `true`,
    /// or resets to [`XForwardedProtoPolicy::LastEntry`] when `align` is `false`.
    ///
    /// # Security
    ///
    /// Enable `align_x_forwarded_proto_with_for(true)` **only** when every trusted proxy
    /// hop that appends to `X-Forwarded-For` is also configured to append to (or
    /// overwrite) `X-Forwarded-Proto`. If an internal sidecar appends `X-Forwarded-For`
    /// while passing `X-Forwarded-Proto` through unchanged, leave this disabled (`false`)
    /// so client-prepended `X-Forwarded-Proto` entries cannot be selected.
    #[inline]
    #[must_use]
    pub fn align_x_forwarded_proto_with_for(mut self, align: bool) -> Self {
        self.x_forwarded_proto_policy = if align {
            XForwardedProtoPolicy::AlignWithFor
        } else {
            XForwardedProtoPolicy::LastEntry
        };
        self
    }

    /// Controls whether [`Request::remote_addr_mut`] is updated with the resolved client IP.
    ///
    /// When updated, any port explicitly included in the forwarding header is preserved;
    /// otherwise port `0` is used so the proxy's ephemeral source port is not misattributed
    /// to the client. Defaults to `true`.
    #[inline]
    #[must_use]
    pub fn rewrite_remote_addr(mut self, enabled: bool) -> Self {
        self.rewrite_remote_addr = enabled;
        self
    }

    /// Controls whether [`Request::scheme_mut`] is updated with the validated proxy scheme
    /// (`http` or `https` only).
    ///
    /// Defaults to `true`.
    #[inline]
    #[must_use]
    pub fn rewrite_scheme(mut self, enabled: bool) -> Self {
        self.rewrite_scheme = enabled;
        self
    }

    /// Returns `true` if `ip` matches any configured trusted proxy subnet.
    #[inline]
    #[must_use]
    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        let normalized = normalize_ip(ip);
        self.subnets.iter().any(|net| net.contains(normalized))
    }

    /// Resolves [`TrustedClientInfo`] for `headers` given an already-extracted immediate `peer_ip`.
    ///
    /// Returns `None` if `peer_ip` is not trusted, `max_hops == 0`, or no valid forwarding
    /// metadata could be extracted.
    #[must_use]
    pub fn resolve(&self, peer_ip: IpAddr, headers: &HeaderMap) -> Option<TrustedClientInfo> {
        let peer_ip = normalize_ip(peer_ip);
        if self.max_hops == 0 || !self.is_trusted(peer_ip) {
            return None;
        }

        if self.use_forwarded && headers.contains_key(FORWARDED) {
            return self.resolve_rfc7239(peer_ip, headers);
        }

        if self.use_x_forwarded {
            return self.resolve_x_forwarded(peer_ip, headers);
        }

        None
    }

    fn resolve_rfc7239(&self, peer_ip: IpAddr, headers: &HeaderMap) -> Option<TrustedClientInfo> {
        let mut elements = Vec::new();
        for value in headers.get_all(FORWARDED) {
            let Ok(raw) = value.to_str() else {
                // Non-ASCII / opaque bytes in Forwarded header: fail closed on this header set.
                return None;
            };
            split_unquoted(raw, ',', |elem| {
                let elem = elem.trim();
                if !elem.is_empty() {
                    elements.push(parse_forwarded_element(elem));
                }
            });
        }

        if elements.is_empty() {
            return None;
        }

        let mut chosen_ip: Option<(IpAddr, Option<u16>)> = None;
        let mut chosen_scheme: Option<Scheme> = None;
        let mut hops = 0usize;

        for elem in elements.iter().rev() {
            if hops >= self.max_hops {
                break;
            }
            if elem.invalid {
                break;
            }

            let elem_scheme = elem.proto.as_deref().and_then(parse_scheme);
            let has_disallowed_proto = elem.proto.is_some() && elem_scheme.is_none();

            match elem.for_node {
                Some(ParsedNode::Ip(ip, port)) => {
                    hops += 1;
                    chosen_ip = Some((ip, port));
                    if let Some(scheme) = elem_scheme {
                        chosen_scheme = Some(scheme);
                    } else if has_disallowed_proto {
                        chosen_scheme = None;
                    }
                    if !self.is_trusted(ip) {
                        break;
                    }
                }
                Some(ParsedNode::Obfuscated) => {
                    // Obfuscated (`_hidden`) or `unknown` node: ignore as an IP address, accept
                    // validated `proto=` if this hop came from an already-trusted proxy, and
                    // stop traversing further left because an obfuscated node's trust cannot be
                    // verified.
                    if let Some(scheme) = elem_scheme {
                        hops += 1;
                        chosen_scheme = Some(scheme);
                    } else if has_disallowed_proto {
                        chosen_scheme = None;
                    }
                    break;
                }
                Some(ParsedNode::Invalid) => {
                    // Malformed `for=` value: stop walking further left.
                    break;
                }
                None => {
                    // Element without `for=` (e.g. `Forwarded: proto=https` from a TLS terminator).
                    if let Some(scheme) = elem_scheme {
                        hops += 1;
                        chosen_scheme = Some(scheme);
                    } else if has_disallowed_proto {
                        chosen_scheme = None;
                    }
                    break;
                }
            }
        }

        match (chosen_ip, chosen_scheme) {
            (Some((client_ip, client_port)), scheme) => Some(TrustedClientInfo {
                client_ip,
                client_port,
                scheme,
                hops,
            }),
            (None, Some(scheme)) => Some(TrustedClientInfo {
                client_ip: peer_ip,
                client_port: None,
                scheme: Some(scheme),
                hops,
            }),
            (None, None) => None,
        }
    }

    fn resolve_x_forwarded(
        &self,
        peer_ip: IpAddr,
        headers: &HeaderMap,
    ) -> Option<TrustedClientInfo> {
        let mut xff_tokens = Vec::new();
        for value in headers.get_all(X_FORWARDED_FOR) {
            let Ok(raw) = value.to_str() else {
                return None;
            };
            for token in raw.split(',') {
                let trimmed = token.trim();
                if !trimmed.is_empty() {
                    xff_tokens.push(trimmed);
                }
            }
        }

        let mut chosen_ip: Option<(IpAddr, Option<u16>)> = None;
        let mut ip_hops = 0usize;

        for token in xff_tokens.iter().rev() {
            if ip_hops >= self.max_hops {
                break;
            }
            match parse_forwarded_node(token) {
                ParsedNode::Ip(ip, port) => {
                    ip_hops += 1;
                    chosen_ip = Some((ip, port));
                    if !self.is_trusted(ip) {
                        break;
                    }
                }
                ParsedNode::Obfuscated | ParsedNode::Invalid => {
                    // Cannot verify trust of obfuscated/unknown/malformed hop; stop traversing
                    // left.
                    break;
                }
            }
        }

        let mut proto_tokens = Vec::new();
        let mut proto_invalid = false;
        for value in headers.get_all(X_FORWARDED_PROTO) {
            let Ok(raw) = value.to_str() else {
                proto_invalid = true;
                break;
            };
            for token in raw.split(',') {
                let trimmed = token.trim();
                if !trimmed.is_empty() {
                    proto_tokens.push(trimmed);
                }
            }
        }

        let (chosen_scheme, proto_hops) = if !proto_invalid && !proto_tokens.is_empty() {
            let required_hops = match self.x_forwarded_proto_policy {
                XForwardedProtoPolicy::LastEntry => Some(1),
                XForwardedProtoPolicy::FixedHops(0) => None,
                XForwardedProtoPolicy::FixedHops(hops) => Some(hops.min(self.max_hops)),
                XForwardedProtoPolicy::AlignWithFor => Some(ip_hops.max(1).min(self.max_hops)),
            };

            match required_hops {
                Some(needed) if needed > 0 && proto_tokens.len() >= needed => {
                    let idx = proto_tokens.len() - needed;
                    (parse_scheme(proto_tokens[idx]), needed)
                }
                _ => (None, 0),
            }
        } else {
            (None, 0)
        };

        match (chosen_ip, chosen_scheme) {
            (Some((client_ip, client_port)), scheme) => Some(TrustedClientInfo {
                client_ip,
                client_port,
                scheme,
                hops: ip_hops,
            }),
            (None, Some(scheme)) => Some(TrustedClientInfo {
                client_ip: peer_ip,
                client_port: None,
                scheme: Some(scheme),
                hops: proto_hops.max(1),
            }),
            (None, None) => None,
        }
    }
}

#[async_trait]
impl Handler for TrustedProxies {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        _res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let Some(peer_ip) = req.remote_addr().ip() else {
            return;
        };
        let Some(info) = self.resolve(peer_ip, req.headers()) else {
            return;
        };

        if self.rewrite_remote_addr {
            let port = info.client_port.unwrap_or(0);
            *req.remote_addr_mut() = match info.client_ip {
                IpAddr::V4(v4) => SocketAddr::IPv4(SocketAddrV4::new(v4, port)),
                IpAddr::V6(v6) => SocketAddr::IPv6(SocketAddrV6::new(v6, port, 0, 0)),
            };
        }

        if self.rewrite_scheme
            && let Some(ref scheme) = info.scheme
        {
            *req.scheme_mut() = scheme.clone();
        }

        depot.insert(TRUSTED_CLIENT_INFO_KEY, info);
    }
}

#[inline]
fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

#[inline]
fn parse_scheme(raw: &str) -> Option<Scheme> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("https") {
        Some(Scheme::HTTPS)
    } else if trimmed.eq_ignore_ascii_case("http") {
        Some(Scheme::HTTP)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedNode {
    Ip(IpAddr, Option<u16>),
    Obfuscated,
    Invalid,
}

#[derive(Debug, Default)]
struct ForwardedElement {
    for_node: Option<ParsedNode>,
    proto: Option<String>,
    invalid: bool,
}

/// Splits `s` on `delimiter` only when outside RFC 7239 double-quoted strings (`"..."`).
fn split_unquoted(s: &str, delimiter: char, mut on_part: impl FnMut(&str)) {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;

    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == delimiter {
            on_part(&s[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    on_part(&s[start..]);
}

/// Unquotes an RFC 7239 `token / quoted-string` parameter value.
fn unquote_rfc7239_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(inner) = raw.strip_prefix('"') {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let escaped_ch = chars.next()?;
                out.push(escaped_ch);
            } else if ch == '"' {
                closed = true;
                break;
            } else {
                out.push(ch);
            }
        }
        if !closed || chars.next().is_some() {
            return None;
        }
        Some(out)
    } else if raw.contains('"') {
        None
    } else {
        Some(raw.to_owned())
    }
}

fn parse_forwarded_element(elem: &str) -> ForwardedElement {
    let mut out = ForwardedElement::default();
    split_unquoted(elem, ';', |param| {
        let param = param.trim();
        if param.is_empty() {
            return;
        }
        let Some((key, raw_val)) = param.split_once('=') else {
            out.invalid = true;
            return;
        };
        let key = key.trim();
        let Some(val) = unquote_rfc7239_value(raw_val) else {
            out.invalid = true;
            return;
        };
        if key.eq_ignore_ascii_case("for") {
            if out.for_node.is_some() {
                // Duplicate `for=` parameter in the same Forwarded element is invalid per RFC 7239.
                out.invalid = true;
            } else {
                out.for_node = Some(parse_forwarded_node(&val));
            }
        } else if key.eq_ignore_ascii_case("proto") {
            if out.proto.is_some() {
                out.invalid = true;
            } else {
                out.proto = Some(val);
            }
        }
    });
    out
}

#[inline]
fn is_obfuscated_token(s: &str) -> bool {
    s.starts_with('_')
        && s.len() > 1
        && s[1..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_optional_port(port_str: &str) -> Result<Option<u16>, ()> {
    if !port_str.is_empty() && port_str.bytes().all(|b| b.is_ascii_digit()) {
        port_str.parse::<u16>().map(Some).map_err(|_| ())
    } else if is_obfuscated_token(port_str) {
        Ok(None)
    } else {
        Err(())
    }
}

fn parse_forwarded_node(raw: &str) -> ParsedNode {
    let raw = raw.trim();
    if raw.is_empty() {
        return ParsedNode::Invalid;
    }
    if raw.eq_ignore_ascii_case("unknown") || is_obfuscated_token(raw) {
        return ParsedNode::Obfuscated;
    }
    if let Some(after_open) = raw.strip_prefix('[') {
        let Some((ip_str, rest)) = after_open.split_once(']') else {
            return ParsedNode::Invalid;
        };
        let Ok(v6) = ip_str.parse::<Ipv6Addr>() else {
            return ParsedNode::Invalid;
        };
        let port = if rest.is_empty() {
            None
        } else if let Some(port_str) = rest.strip_prefix(':') {
            let Ok(port) = parse_optional_port(port_str) else {
                return ParsedNode::Invalid;
            };
            port
        } else {
            return ParsedNode::Invalid;
        };
        return ParsedNode::Ip(normalize_ip(IpAddr::V6(v6)), port);
    }

    if let Ok(ip) = raw.parse::<IpAddr>() {
        return ParsedNode::Ip(normalize_ip(ip), None);
    }

    if let Some((ip_str, port_str)) = raw.split_once(':')
        && !port_str.contains(':')
        && let Ok(v4) = ip_str.parse::<Ipv4Addr>()
        && let Ok(port) = parse_optional_port(port_str)
    {
        return ParsedNode::Ip(IpAddr::V4(v4), port);
    }

    ParsedNode::Invalid
}

#[cfg(test)]
mod tests {
    use super::*;

    fn socket_v4(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::IPv4(SocketAddrV4::new(Ipv4Addr::from(ip), port))
    }

    fn socket_v6(addr: &str, port: u16) -> SocketAddr {
        SocketAddr::IPv6(SocketAddrV6::new(addr.parse().unwrap(), port, 0, 0))
    }

    #[test]
    fn ip_net_cidr_parsing_and_matching() {
        let v4_all: IpNet = "0.0.0.0/0".parse().unwrap();
        assert!(v4_all.contains("203.0.113.9".parse().unwrap()));
        assert!(!v4_all.contains("2001:db8::1".parse().unwrap()));

        let v6_all: IpNet = "::/0".parse().unwrap();
        assert!(v6_all.contains("2001:db8::1".parse().unwrap()));
        assert!(!v6_all.contains("203.0.113.9".parse().unwrap()));

        let net10: IpNet = "10.0.0.5/8".parse().unwrap();
        assert_eq!(net10.to_string(), "10.0.0.0/8");
        assert!(net10.contains("10.255.1.2".parse().unwrap()));
        assert!(net10.contains("::ffff:10.1.2.3".parse().unwrap()));
        assert!(!net10.contains("11.0.0.1".parse().unwrap()));

        let single_v4: IpNet = "127.0.0.1".parse().unwrap();
        assert_eq!(single_v4.prefix_len(), 32);
        assert!(single_v4.contains("127.0.0.1".parse().unwrap()));
        assert!(single_v4.contains("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!single_v4.contains("127.0.0.2".parse().unwrap()));

        let single_v6: IpNet = "::1".parse().unwrap();
        assert_eq!(single_v6.prefix_len(), 128);
        assert!(single_v6.contains("::1".parse().unwrap()));
        assert!(!single_v6.contains("::2".parse().unwrap()));

        let mapped_cidr: IpNet = "::ffff:192.168.0.0/112".parse().unwrap();
        assert!(mapped_cidr.contains("192.168.42.9".parse().unwrap()));
        assert!(mapped_cidr.contains("::ffff:192.168.42.9".parse().unwrap()));

        // Invalid inputs rejected cleanly without panicking.
        for invalid in [
            "",
            "10.0.0.0/",
            "10.0.0.0/+8",
            "10.0.0.0/-1",
            "10.0.0.0/33",
            "2001:db8::/129",
            "not-an-ip/24",
            "999.999.999.999",
        ] {
            assert!(
                invalid.parse::<IpNet>().is_err(),
                "expected err for {invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn untrusted_immediate_peer_cannot_spoof_ip_or_scheme() {
        let middleware = TrustedProxies::new().trust_loopback().trust_private();

        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v4([198, 51, 100, 42], 54321);
        req.headers_mut()
            .insert(FORWARDED, "for=1.1.1.1;proto=https".parse().unwrap());
        req.headers_mut()
            .insert(X_FORWARDED_FOR, "1.1.1.1, 127.0.0.1".parse().unwrap());
        req.headers_mut()
            .insert(X_FORWARDED_PROTO, "https".parse().unwrap());

        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::default();
        middleware
            .handle(&mut req, &mut depot, &mut res, &mut ctrl)
            .await;

        assert_eq!(
            req.remote_addr().ip(),
            Some("198.51.100.42".parse().unwrap())
        );
        assert_eq!(req.remote_addr().port(), Some(54321));
        assert_eq!(req.scheme(), &Scheme::HTTP);
        assert!(depot.trusted_client_ip().is_none());
    }

    #[tokio::test]
    async fn unknown_peer_addr_ignores_forwarding_headers() {
        let middleware = TrustedProxies::new().add_cidr("0.0.0.0/0").add_cidr("::/0");
        let mut req = Request::new();
        req.headers_mut()
            .insert(X_FORWARDED_FOR, "203.0.113.5".parse().unwrap());
        req.headers_mut()
            .insert(X_FORWARDED_PROTO, "https".parse().unwrap());

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        assert!(req.remote_addr().ip().is_none());
        assert_eq!(req.scheme(), &Scheme::HTTP);
        assert!(depot.trusted_client_info().is_none());
    }

    #[tokio::test]
    async fn multi_hop_right_to_left_stops_at_first_untrusted_ip_and_ignores_spoofed_prefix() {
        let middleware = TrustedProxies::new().trust_loopback().trust_private();

        // Client (203.0.113.50) sends spoofed `X-Forwarded-For: 1.1.1.1` and `X-Forwarded-Proto:
        // https` to plain-HTTP edge ALB (10.0.1.2), which appends `, http` and forwards to a
        // local sidecar (::ffff:127.0.0.1) that appends `10.0.1.2` to `X-Forwarded-For` while
        // passing `X-Forwarded-Proto` through unchanged (`https, http`).
        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v6("::ffff:127.0.0.1", 49000);
        req.headers_mut()
            .append(X_FORWARDED_FOR, "1.1.1.1".parse().unwrap());
        req.headers_mut()
            .append(X_FORWARDED_FOR, "203.0.113.50, 10.0.1.2".parse().unwrap());
        req.headers_mut()
            .append(X_FORWARDED_PROTO, "https, http".parse().unwrap());

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        let info = depot.trusted_client_info().unwrap();
        assert_eq!(info.client_ip, "203.0.113.50".parse::<IpAddr>().unwrap());
        assert_eq!(info.client_port, None);
        assert_eq!(info.scheme, Some(Scheme::HTTP));
        assert_eq!(info.hops, 2);
        assert_eq!(
            req.remote_addr().ip(),
            Some("203.0.113.50".parse().unwrap())
        );
        assert_eq!(req.remote_addr().port(), Some(0));
        assert_eq!(req.scheme(), &Scheme::HTTP);
    }

    #[tokio::test]
    async fn explicit_x_forwarded_proto_policies_handle_aligned_and_short_chains() {
        // Topology where EVERY trusted hop appends X-Forwarded-Proto:
        // Client (203.0.113.50) spoofs `XFP: http`, TLS edge proxy (10.0.1.2) terminates HTTPS
        // and appends `https`, and local sidecar (127.0.0.1) forwards over plain HTTP and appends
        // `http` -> `XFP: http, https, http`.
        for middleware in [
            TrustedProxies::new()
                .trust_loopback()
                .trust_private()
                .x_forwarded_proto_hops(2),
            TrustedProxies::new()
                .trust_loopback()
                .trust_private()
                .align_x_forwarded_proto_with_for(true),
            TrustedProxies::new()
                .trust_loopback()
                .trust_private()
                .x_forwarded_proto_policy(XForwardedProtoPolicy::AlignWithFor),
        ] {
            let mut req = Request::new();
            *req.remote_addr_mut() = socket_v4([127, 0, 0, 1], 49000);
            req.headers_mut().insert(
                X_FORWARDED_FOR,
                "1.1.1.1, 203.0.113.50, 10.0.1.2".parse().unwrap(),
            );
            req.headers_mut()
                .insert(X_FORWARDED_PROTO, "http, https, http".parse().unwrap());

            let mut depot = Depot::new();
            middleware
                .handle(
                    &mut req,
                    &mut depot,
                    &mut Response::new(),
                    &mut FlowCtrl::default(),
                )
                .await;

            let info = depot.trusted_client_info().unwrap();
            assert_eq!(info.client_ip, "203.0.113.50".parse::<IpAddr>().unwrap());
            assert_eq!(info.scheme, Some(Scheme::HTTPS));
            assert_eq!(req.scheme(), &Scheme::HTTPS);

            // If fewer X-Forwarded-Proto tokens arrive than required (e.g. an outer proxy omitted
            // XFP while a client sent a single `https`), fail closed (`scheme: None`) rather than
            // falling back to index 0.
            let mut short_req = Request::new();
            *short_req.remote_addr_mut() = socket_v4([127, 0, 0, 1], 49000);
            short_req
                .headers_mut()
                .insert(X_FORWARDED_FOR, "203.0.113.50, 10.0.1.2".parse().unwrap());
            short_req
                .headers_mut()
                .insert(X_FORWARDED_PROTO, "https".parse().unwrap());

            let mut short_depot = Depot::new();
            middleware
                .handle(
                    &mut short_req,
                    &mut short_depot,
                    &mut Response::new(),
                    &mut FlowCtrl::default(),
                )
                .await;

            let short_info = short_depot.trusted_client_info().unwrap();
            assert_eq!(
                short_info.client_ip,
                "203.0.113.50".parse::<IpAddr>().unwrap()
            );
            assert_eq!(short_info.scheme, None);
            assert_eq!(short_req.scheme(), &Scheme::HTTP);
        }

        // `x_forwarded_proto_hops(0)` disables X-Forwarded-Proto extraction completely.
        let disabled_proto = TrustedProxies::new()
            .trust_loopback()
            .x_forwarded_proto_hops(0);
        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v4([127, 0, 0, 1], 49000);
        req.headers_mut()
            .insert(X_FORWARDED_FOR, "203.0.113.50".parse().unwrap());
        req.headers_mut()
            .insert(X_FORWARDED_PROTO, "https".parse().unwrap());
        let mut depot = Depot::new();
        disabled_proto
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;
        assert_eq!(depot.trusted_client_info().unwrap().scheme, None);
        assert_eq!(req.scheme(), &Scheme::HTTP);
    }

    #[tokio::test]
    async fn max_hops_bounds_trusted_chain_traversal() {
        let middleware = TrustedProxies::new().trust_private().max_hops(1);

        // Internal client 10.0.9.9 attempts to spoof 10.0.0.1 through single proxy 10.0.1.2.
        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v4([10, 0, 1, 2], 40000);
        req.headers_mut()
            .insert(X_FORWARDED_FOR, "10.0.0.1, 10.0.9.9".parse().unwrap());

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        assert_eq!(depot.trusted_client_ip(), Some("10.0.9.9".parse().unwrap()));
        assert_eq!(depot.trusted_client_info().unwrap().hops, 1);
    }

    #[tokio::test]
    async fn rfc7239_forwarded_handles_ipv6_brackets_ports_quotes_and_obfuscated_nodes() {
        let middleware = TrustedProxies::new()
            .trust_loopback()
            .add_cidr("2001:db8:cafe::/48");

        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v6("::1", 55555);
        req.headers_mut().insert(
            FORWARDED,
            r#"for=1.2.3.4;proto=http, For="[2001:db8:dead::7]:4711";Proto="HTTPS", for="[2001:db8:cafe::17]:8443";proto=http"#
                .parse()
                .unwrap(),
        );

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        let info = depot.trusted_client_info().unwrap();
        assert_eq!(
            info.client_ip,
            "2001:db8:dead::7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(info.client_port, Some(4711));
        assert_eq!(info.scheme, Some(Scheme::HTTPS));
        assert_eq!(info.hops, 2);
        assert_eq!(
            req.remote_addr().as_ipv6().unwrap().to_string(),
            "[2001:db8:dead::7]:4711"
        );
        assert_eq!(req.scheme(), &Scheme::HTTPS);

        // Obfuscated `_hidden` / `unknown` stops IP walk so spoofed earlier `for=` cannot leak
        // through.
        let mut req2 = Request::new();
        *req2.remote_addr_mut() = socket_v4([127, 0, 0, 1], 12345);
        req2.headers_mut().insert(
            FORWARDED,
            r#"for=8.8.8.8;proto=http, for="_hidden";proto=https"#
                .parse()
                .unwrap(),
        );
        let mut depot2 = Depot::new();
        middleware
            .handle(
                &mut req2,
                &mut depot2,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        let info2 = depot2.trusted_client_info().unwrap();
        assert_eq!(info2.client_ip, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(req2.remote_addr().ip(), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(req2.scheme(), &Scheme::HTTPS);

        // Inner sidecar omitting `proto=` preserves the outer trusted edge proxy's `proto=http`
        // while still ignoring attacker-prepended `for=1.1.1.1;proto=https`.
        let middleware_priv = TrustedProxies::new().trust_loopback().trust_private();
        let mut req3 = Request::new();
        *req3.remote_addr_mut() = socket_v4([127, 0, 0, 1], 12345);
        req3.headers_mut().insert(
            FORWARDED,
            "for=1.1.1.1;proto=https, for=203.0.113.50;proto=http, for=10.0.1.2"
                .parse()
                .unwrap(),
        );
        let mut depot3 = Depot::new();
        middleware_priv
            .handle(
                &mut req3,
                &mut depot3,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;
        let info3 = depot3.trusted_client_info().unwrap();
        assert_eq!(info3.client_ip, "203.0.113.50".parse::<IpAddr>().unwrap());
        assert_eq!(info3.scheme, Some(Scheme::HTTP));
        assert_eq!(req3.scheme(), &Scheme::HTTP);
    }

    #[tokio::test]
    async fn malformed_ips_and_disallowed_schemes_are_rejected_cleanly() {
        let middleware = TrustedProxies::new().trust_loopback();

        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v4([127, 0, 0, 1], 12345);
        req.headers_mut()
            .insert(X_FORWARDED_FOR, "8.8.8.8, [::1]:99999".parse().unwrap());
        req.headers_mut()
            .insert(X_FORWARDED_PROTO, "javascript".parse().unwrap());

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        // Neither the spoofed IP behind malformed hop nor `javascript` scheme is accepted.
        assert_eq!(req.remote_addr().ip(), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(req.remote_addr().port(), Some(12345));
        assert_eq!(req.scheme(), &Scheme::HTTP);
        assert!(depot.trusted_client_info().is_none());
    }

    #[tokio::test]
    async fn rewrite_flags_allow_depot_only_extraction() {
        let middleware = TrustedProxies::new()
            .trust_loopback()
            .rewrite_remote_addr(false)
            .rewrite_scheme(false);

        let mut req = Request::new();
        *req.remote_addr_mut() = socket_v4([127, 0, 0, 1], 8080);
        req.headers_mut().insert(
            FORWARDED,
            "for=192.0.2.99:6000;proto=https".parse().unwrap(),
        );

        let mut depot = Depot::new();
        middleware
            .handle(
                &mut req,
                &mut depot,
                &mut Response::new(),
                &mut FlowCtrl::default(),
            )
            .await;

        // Request remains untouched, while Depot carries verified client info.
        assert_eq!(req.remote_addr().ip(), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(req.remote_addr().port(), Some(8080));
        assert_eq!(req.scheme(), &Scheme::HTTP);
        let info = depot.trusted_client_info().unwrap();
        assert_eq!(info.client_ip, "192.0.2.99".parse::<IpAddr>().unwrap());
        assert_eq!(info.client_port, Some(6000));
        assert_eq!(info.scheme, Some(Scheme::HTTPS));
    }

    #[cfg(feature = "force-https")]
    #[tokio::test]
    async fn composes_with_force_https_across_trusted_and_untrusted_peers() {
        use salvo_core::conn::ConnCtrl;
        use salvo_core::http::ReqBody;
        use salvo_core::http::header::{HOST, LOCATION};
        use salvo_core::hyper::service::Service as _;
        use salvo_core::prelude::*;

        use crate::force_https::ForceHttps;

        #[handler]
        async fn ok_handler(depot: &mut Depot) -> String {
            depot
                .trusted_client_ip()
                .map_or_else(|| "direct".to_owned(), |ip| ip.to_string())
        }

        let service = Service::new(Router::with_path("items").get(ok_handler))
            .hoop(TrustedProxies::new().trust_loopback().trust_private())
            .hoop(ForceHttps::new().canonical_host("example.com"));

        // 1. Trusted proxy (and pass-through sidecar) forwarding HTTPS -> no redirect.
        let trusted_handler = service.hyper_handler(
            socket_v4([127, 0, 0, 1], 8080),
            socket_v4([127, 0, 0, 1], 43210),
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );
        let req = salvo_core::hyper::Request::builder()
            .uri("/items")
            .header(HOST, "example.com")
            .header(X_FORWARDED_FOR, "203.0.113.7, 10.0.1.2")
            .header(X_FORWARDED_PROTO, "https")
            .body(ReqBody::None)
            .unwrap();
        let resp = trusted_handler.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key(LOCATION));

        // 2. Multi-hop sidecar passes `X-Forwarded-Proto: https, http` unchanged while appending
        //    `X-Forwarded-For: 203.0.113.50, 10.0.1.2` -> attacker-prepended `https` cannot bypass
        //    `ForceHttps`!
        let sidecar_handler = service.hyper_handler(
            socket_v4([127, 0, 0, 1], 8080),
            socket_v4([127, 0, 0, 1], 43211),
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );
        let sidecar_spoofed_req = salvo_core::hyper::Request::builder()
            .uri("/items")
            .header(HOST, "example.com")
            .header(X_FORWARDED_FOR, "203.0.113.50, 10.0.1.2")
            .header(X_FORWARDED_PROTO, "https, http")
            .body(ReqBody::None)
            .unwrap();
        let sidecar_spoofed_resp = sidecar_handler.call(sidecar_spoofed_req).await.unwrap();
        assert_eq!(
            sidecar_spoofed_resp.status(),
            StatusCode::PERMANENT_REDIRECT
        );
        assert_eq!(
            sidecar_spoofed_resp.headers()[LOCATION],
            "https://example.com/items"
        );

        // 3. Untrusted direct peer spoofing X-Forwarded-Proto: https -> still redirected!
        let untrusted_handler = service.hyper_handler(
            socket_v4([0, 0, 0, 0], 8080),
            socket_v4([198, 51, 100, 77], 43210),
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );
        let spoofed_req = salvo_core::hyper::Request::builder()
            .uri("/items")
            .header(HOST, "example.com")
            .header(X_FORWARDED_FOR, "1.1.1.1")
            .header(X_FORWARDED_PROTO, "https")
            .body(ReqBody::None)
            .unwrap();
        let spoofed_resp = untrusted_handler.call(spoofed_req).await.unwrap();
        assert_eq!(spoofed_resp.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            spoofed_resp.headers()[LOCATION],
            "https://example.com/items"
        );
    }
}
