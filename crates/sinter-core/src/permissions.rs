//! Permission policy primitives (Week 7 sandbox skeleton).
//!
//! The types here are deliberately pure data: no network or upper-crate types,
//! no I/O, and no JavaScript. They are cheap to clone, `Send + Sync`, and are
//! seeded into [`crate::OpState`] through [`crate::RuntimeOptions`] as a
//! read-only snapshot per runtime. Extensions that perform an external
//! capability (currently only `op_fetch` in `sinter-web`) check it from Rust
//! before doing the work; JavaScript wrappers are convenience only and can
//! never grant access.
//!
//! # Semantics
//!
//! * **Fail closed**: [`Permissions::default()`] / [`Permissions::deny_all()`]
//!   deny every target. An `OpState` without a seeded policy is treated as
//!   deny-all by [`crate::OpState::permissions`].
//! * **Deny wins**: an explicit `--deny-net` rule always takes precedence over
//!   any `--allow-net` rule, including the allow-all rule.
//! * **Normalization**: host names are ASCII-lowercased with one trailing dot
//!   removed; IPv6 literals lose their surrounding brackets and are compared
//!   as parsed addresses (so `[::1]` and `::1` match and `2001:db8::1` equals
//!   its canonical compressed form); default ports are resolved for
//!   `http` (80) and `https` (443) before matching. IP literals are folded to
//!   the address they actually reach: IPv4-mapped IPv6
//!   (`::ffff:a.b.c.d`), IPv4-compatible IPv6 (`::a.b.c.d`, excluding `::`
//!   and `::1`) and unspecified addresses (`0.0.0.0` → `127.0.0.1`,
//!   `::` → `::1`) match the same rules as their effective IPv4/loopback
//!   address, so a `127.0.0.1` deny rule also blocks `[::ffff:127.0.0.1]`,
//!   `[::127.0.0.1]` and `0.0.0.0`.
//! * **Host literals vs. resolved addresses**: allow/deny rules match the
//!   host named in the URL. Because a domain can resolve to an address that an
//!   IP deny rule names, [`NetPermissions::denies_resolved`] lets callers
//!   evaluate IP deny rules against the addresses a domain resolves to
//!   (`--deny-net=127.0.0.1` blocks `localhost` once resolved); literal
//!   matching alone stays host-based.
//!
//! # Rule syntax
//!
//! A network rule is `host[port]`, where `host` is one of:
//!
//! * an exact domain (`example.com`, `localhost`, `my_host`), matching that
//!   host only. Labels may contain ASCII letters, digits, `-` and `_` (WHATWG
//!   URL hosts allow underscores) and must not start or end with `-`;
//! * a subdomain wildcard (`*.example.com`), matching any non-empty subdomain
//!   (`a.example.com`, `a.b.example.com`) but not the apex `example.com` and
//!   never an IP address;
//! * an IPv4 address (`127.0.0.1`);
//! * an IPv6 address in brackets (`[::1]`, `[::1]:8080`). Brackets are
//!   mandatory in rules: an unbracketed IPv6 literal such as `::1` or
//!   `::1:443` is rejected as ambiguous instead of being silently parsed as a
//!   different host. [`HostPattern::parse`] and [`NetTarget::new`] still
//!   accept bare IPv6 host strings for programmatic use;
//! * `*` (any host).
//!
//! The optional `:port` is a `u16`; when omitted the rule matches every port
//! on that host. Port selection never implies a scheme: `example.com:80`
//! matches `http://example.com` (default port 80) and any explicit `:80`, but
//! not `https://example.com` (port 443).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

use crate::state::OpState;

/// `OpState` extension key holding the runtime's [`Permissions`] snapshot.
pub(crate) const PERMISSIONS_EXTENSION_KEY: &str = "sinter.permissions";

/// Fallback policy used when an [`OpState`] has no seeded permissions.
pub(crate) static DENY_ALL_PERMISSIONS: Permissions = Permissions::deny_all();

/// Error returned when a permission rule or network target cannot be parsed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid {context} `{text}`: {message}")]
pub struct PermissionParseError {
    context: &'static str,
    text: String,
    message: &'static str,
}

impl PermissionParseError {
    fn new(context: &'static str, text: &str, message: &'static str) -> Self {
        Self {
            context,
            text: text.to_owned(),
            message,
        }
    }
}

/// Canonical host used for matching: a lower-cased domain or a parsed IP.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CanonicalHost {
    Domain(String),
    Ip(IpAddr),
}

/// A host pattern from a network rule (`example.com`, `*.example.com`,
/// `127.0.0.1`, `::1`, `*`).
///
/// Parsing normalizes the pattern (ASCII lowercase, one trailing dot removed,
/// IPv6 brackets stripped, IP addresses parsed) so equality and matching are
/// canonical. Matching is host-only; port constraints live on the rule inside
/// [`NetRuleSet`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPattern {
    kind: HostPatternKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostPatternKind {
    Any,
    Exact(CanonicalHost),
    Subdomains(String),
}

impl HostPattern {
    fn any() -> Self {
        Self {
            kind: HostPatternKind::Any,
        }
    }

    /// Parses and normalizes one host pattern.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionParseError`] for empty patterns, whitespace,
    /// invalid domain labels, malformed bracketed IPv6 literals, wildcard
    /// patterns whose suffix is an IP address, or hosts containing URL
    /// punctuation (scheme, path, credentials or query markers).
    pub fn parse(input: &str) -> Result<Self, PermissionParseError> {
        parse_host_pattern(input)
            .map(|kind| Self { kind })
            .map_err(|message| PermissionParseError::new("host pattern", input, message))
    }

    /// Whether this pattern matches the host of `target` (ports ignored).
    #[must_use]
    pub fn matches_host(&self, target: &NetTarget) -> bool {
        match &self.kind {
            HostPatternKind::Any => true,
            HostPatternKind::Exact(expected) => &target.host == expected,
            HostPatternKind::Subdomains(suffix) => match &target.host {
                CanonicalHost::Domain(domain) => domain
                    .strip_suffix(suffix)
                    .and_then(|prefix| prefix.strip_suffix('.'))
                    .is_some_and(|label| !label.is_empty()),
                CanonicalHost::Ip(_) => false,
            },
        }
    }
}

impl FromStr for HostPattern {
    type Err = PermissionParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl fmt::Display for HostPattern {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            HostPatternKind::Any => formatter.write_str("*"),
            HostPatternKind::Exact(CanonicalHost::Domain(domain)) => formatter.write_str(domain),
            HostPatternKind::Exact(CanonicalHost::Ip(IpAddr::V4(addr))) => {
                write!(formatter, "{addr}")
            }
            HostPatternKind::Exact(CanonicalHost::Ip(IpAddr::V6(addr))) => {
                write!(formatter, "[{addr}]")
            }
            HostPatternKind::Subdomains(suffix) => write!(formatter, "*.{suffix}"),
        }
    }
}

/// A concrete host and port a permission check is evaluated against.
///
/// Construct it from a parsed URL's host and port (`with_scheme` resolves the
/// default port for `http`/`https`) or with an explicit port (`new`). The
/// host is normalized with the same rules as [`HostPattern`], so IPv6 targets
/// may be passed with or without brackets and domain case/trailing dots do
/// not affect matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetTarget {
    host: CanonicalHost,
    port: u16,
}

impl NetTarget {
    /// Creates a target from a host and an explicit port.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionParseError`] when `host` is not a valid domain or
    /// IP address.
    pub fn new(host: &str, port: u16) -> Result<Self, PermissionParseError> {
        let host = parse_canonical_host(host)
            .map_err(|message| PermissionParseError::new("network target", host, message))?;
        Ok(Self { host, port })
    }

    /// Creates a target from a scheme, host and optional explicit port.
    ///
    /// `None` resolves the default port: 80 for `http`, 443 for `https`.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionParseError`] when `host` is invalid or when `port`
    /// is `None` and `scheme` has no known default port.
    pub fn with_scheme(
        scheme: &str,
        host: &str,
        port: Option<u16>,
    ) -> Result<Self, PermissionParseError> {
        let port = match port {
            Some(port) => port,
            None => default_port(scheme).ok_or_else(|| {
                PermissionParseError::new(
                    "network target",
                    host,
                    "port is required for a scheme without a default port",
                )
            })?,
        };
        Self::new(host, port)
    }

    /// Resolved port of this target (after default-port normalization).
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for NetTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            CanonicalHost::Domain(domain) => write!(formatter, "{domain}:{}", self.port),
            CanonicalHost::Ip(IpAddr::V4(addr)) => write!(formatter, "{addr}:{}", self.port),
            CanonicalHost::Ip(IpAddr::V6(addr)) => write!(formatter, "[{addr}]:{}", self.port),
        }
    }
}

/// One parsed network rule: a host pattern plus an optional port.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NetRule {
    host: HostPattern,
    port: Option<u16>,
}

impl NetRule {
    fn matches(&self, target: &NetTarget) -> bool {
        self.port.is_none_or(|port| port == target.port) && self.host.matches_host(target)
    }
}

/// A set of network rules evaluated with OR semantics.
///
/// An empty set matches nothing; [`NetRuleSet::any`] contains the catch-all
/// `*` rule and matches every target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetRuleSet {
    rules: Vec<NetRule>,
}

impl NetRuleSet {
    /// Empty rule set (matches no target).
    #[must_use]
    pub const fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Rule set containing the catch-all rule (matches every host and port).
    #[must_use]
    pub fn any() -> Self {
        Self {
            rules: vec![NetRule {
                host: HostPattern::any(),
                port: None,
            }],
        }
    }

    /// Parses a comma-separated rule list such as `example.com,127.0.0.1:8080`.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionParseError`] for an empty list, empty entries
    /// (including a trailing comma), whitespace inside an entry, or any
    /// malformed rule.
    pub fn parse_list(input: &str) -> Result<Self, PermissionParseError> {
        let mut rules = Vec::new();
        for item in input.split(',') {
            let rule = parse_net_rule(item).map_err(|message| {
                PermissionParseError::new("network permission rule", item, message)
            })?;
            rules.push(rule);
        }
        Ok(Self { rules })
    }

    /// Appends every rule of `other` to this set.
    pub fn extend(&mut self, other: Self) {
        self.rules.extend(other.rules);
    }

    /// Whether the set contains no rules.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Number of rules in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether any rule in the set matches `target`.
    #[must_use]
    pub fn matches(&self, target: &NetTarget) -> bool {
        self.rules.iter().any(|rule| rule.matches(target))
    }

    /// Whether any rule is an exact IP-literal rule (port ignored).
    fn has_ip_rules(&self) -> bool {
        self.rules
            .iter()
            .any(|rule| matches!(rule.host.kind, HostPatternKind::Exact(CanonicalHost::Ip(_))))
    }
}

/// Network permission policy: an allow set and a deny set.
///
/// Evaluation is deny-first (`deny > allow`): a target matching any deny rule
/// is rejected with [`DenyReason::ExplicitDeny`] even if an allow rule (or the
/// allow-all rule) matches; otherwise it is allowed only when an allow rule
/// matches, else rejected with [`DenyReason::DefaultDeny`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetPermissions {
    allow: NetRuleSet,
    deny: NetRuleSet,
}

impl NetPermissions {
    /// Denies every target (the default).
    #[must_use]
    pub const fn deny_all() -> Self {
        Self {
            allow: NetRuleSet::empty(),
            deny: NetRuleSet::empty(),
        }
    }

    /// Allows every target (no deny rules).
    #[must_use]
    pub fn allow_all() -> Self {
        Self {
            allow: NetRuleSet::any(),
            deny: NetRuleSet::empty(),
        }
    }

    /// Creates a policy from explicit allow and deny rule sets.
    #[must_use]
    pub fn new(allow: NetRuleSet, deny: NetRuleSet) -> Self {
        Self { allow, deny }
    }

    /// The allow rule set.
    #[must_use]
    pub fn allow_rules(&self) -> &NetRuleSet {
        &self.allow
    }

    /// The deny rule set.
    #[must_use]
    pub fn deny_rules(&self) -> &NetRuleSet {
        &self.deny
    }

    /// Checks `target` against deny-first policy.
    ///
    /// # Errors
    ///
    /// Returns [`DenyReason::ExplicitDeny`] when a deny rule matches, or
    /// [`DenyReason::DefaultDeny`] when no allow rule matches.
    pub fn check(&self, target: &NetTarget) -> Result<(), DenyReason> {
        if self.deny.matches(target) {
            return Err(DenyReason::ExplicitDeny);
        }
        if self.allow.matches(target) {
            Ok(())
        } else {
            Err(DenyReason::DefaultDeny)
        }
    }

    /// Whether the deny set contains IP-literal rules that must also be
    /// evaluated against the resolved addresses of a domain target.
    ///
    /// Callers can skip DNS resolution when this is `false`.
    #[must_use]
    pub fn deny_checks_resolved_addresses(&self) -> bool {
        self.deny.has_ip_rules()
    }

    /// Whether any of `addresses` is explicitly denied at `port` by an IP
    /// deny rule.
    ///
    /// Addresses go through the same canonicalization as literal targets
    /// (IPv4-mapped/compatible IPv6 and unspecified addresses fold to their
    /// effective IPv4/loopback address). Domain deny rules are not consulted
    /// here; this is the resolved-address companion to [`Self::check`] for
    /// hostnames that resolve to a denied IP.
    #[must_use]
    pub fn denies_resolved(&self, addresses: &[IpAddr], port: u16) -> bool {
        if addresses.is_empty() || !self.deny.has_ip_rules() {
            return false;
        }
        addresses.iter().any(|&address| {
            let target = NetTarget {
                host: CanonicalHost::Ip(canonicalize_ip(address)),
                port,
            };
            self.deny.matches(&target)
        })
    }
}

/// Why a network target was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyReason {
    /// No allow rule matched (default-closed policy).
    DefaultDeny,
    /// An explicit deny rule matched; deny takes precedence over allow.
    ExplicitDeny,
}

impl fmt::Display for DenyReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DefaultDeny => formatter.write_str("no matching --allow-net rule"),
            Self::ExplicitDeny => formatter.write_str("matched a --deny-net rule"),
        }
    }
}

/// Structured permission denial returned by policy checks and surfaced to
/// JavaScript as an `Error` whose `name` is `PermissionDenied` (and whose
/// `code` is `ERR_PERMISSION_DENIED`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionDenied {
    target: String,
    reason: DenyReason,
}

impl PermissionDenied {
    /// Creates a denial for `target` with `reason`.
    #[must_use]
    pub fn new(target: impl Into<String>, reason: DenyReason) -> Self {
        Self {
            target: target.into(),
            reason,
        }
    }

    /// The denied target, canonically formatted (`host:port`).
    #[must_use]
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Why the target was denied.
    #[must_use]
    pub fn reason(&self) -> DenyReason {
        self.reason
    }
}

impl fmt::Display for PermissionDenied {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            DenyReason::DefaultDeny => {
                write!(formatter, "Requires net access to \"{}\"", self.target)
            }
            DenyReason::ExplicitDeny => write!(
                formatter,
                "Requires net access to \"{}\" (denied by --deny-net)",
                self.target
            ),
        }
    }
}

impl std::error::Error for PermissionDenied {}

/// Complete permission policy for one runtime (`Clone + Send + Sync`).
///
/// The default is fail-closed ([`Permissions::deny_all`]). Only the network
/// capability exists in Week 7; the struct is the extension point for future
/// capabilities (fs/env/run) without changing the `OpState` extension map.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    net: NetPermissions,
}

impl Permissions {
    /// Denies every capability (the default).
    #[must_use]
    pub const fn deny_all() -> Self {
        Self {
            net: NetPermissions::deny_all(),
        }
    }

    /// Allows every capability (currently all network access).
    #[must_use]
    pub fn allow_all() -> Self {
        Self {
            net: NetPermissions::allow_all(),
        }
    }

    /// Replaces the network policy.
    #[must_use]
    pub fn with_net(mut self, net: NetPermissions) -> Self {
        self.net = net;
        self
    }

    /// The network policy.
    #[must_use]
    pub fn net(&self) -> &NetPermissions {
        &self.net
    }

    /// Checks `target` against the network policy.
    ///
    /// # Errors
    ///
    /// Returns a structured [`PermissionDenied`] when the target is not
    /// allowed.
    pub fn check_net(&self, target: &NetTarget) -> Result<(), PermissionDenied> {
        self.net
            .check(target)
            .map_err(|reason| PermissionDenied::new(target.to_string(), reason))
    }
}

impl OpState {
    /// The runtime's permission snapshot.
    ///
    /// Returns the deny-all policy when no policy was seeded into this
    /// `OpState` (for example a directly constructed `OpState::new()` in a
    /// unit test), keeping capability checks fail-closed.
    #[must_use]
    pub fn permissions(&self) -> &Permissions {
        self.extension::<Arc<Permissions>>(PERMISSIONS_EXTENSION_KEY)
            .map(AsRef::as_ref)
            .unwrap_or(&DENY_ALL_PERMISSIONS)
    }

    /// Cheap shared handle to the runtime's permission snapshot.
    ///
    /// Ops that hand the policy to a worker thread should clone this `Arc`
    /// instead of deep-cloning the rule sets. Falls back to a deny-all
    /// snapshot when nothing was seeded.
    #[must_use]
    pub fn permissions_shared(&self) -> Arc<Permissions> {
        self.extension::<Arc<Permissions>>(PERMISSIONS_EXTENSION_KEY)
            .cloned()
            .unwrap_or_else(|| Arc::new(Permissions::deny_all()))
    }
}

// ------------------------------------------------------------- parsing ------

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

fn parse_host_pattern(input: &str) -> Result<HostPatternKind, &'static str> {
    if input.is_empty() {
        return Err("host must not be empty");
    }
    if input.chars().any(char::is_whitespace) {
        return Err("host must not contain whitespace");
    }
    if input == "*" {
        return Ok(HostPatternKind::Any);
    }
    if let Some(suffix) = input.strip_prefix("*.") {
        if suffix.is_empty() {
            return Err("wildcard pattern requires a domain suffix");
        }
        let lowered = suffix
            .strip_suffix('.')
            .unwrap_or(suffix)
            .to_ascii_lowercase();
        if lowered.parse::<IpAddr>().is_ok() {
            return Err("wildcard pattern must name a domain, not an IP address");
        }
        // An upper-case IPv6 literal with brackets also fails here as invalid
        // domain characters, which is the intended rejection.
        validate_domain(&lowered)?;
        return Ok(HostPatternKind::Subdomains(lowered));
    }
    Ok(HostPatternKind::Exact(parse_canonical_host(input)?))
}

/// Folds IP literals to the address they actually reach so equivalent spellings
/// compare equal in both rules and targets.
///
/// * IPv4-mapped IPv6 (`::ffff:a.b.c.d`) and IPv4-compatible IPv6
///   (`::a.b.c.d`, excluding `::` and `::1`) become the IPv4 address;
/// * the unspecified addresses `0.0.0.0` and `::` become the loopback address
///   (`127.0.0.1` / `::1`), because connecting to an unspecified address
///   reaches the local host.
fn canonicalize_ip(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() {
                return IpAddr::V6(Ipv6Addr::LOCALHOST);
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return canonicalize_ip(IpAddr::V4(v4));
            }
            if is_ipv4_compatible(v6)
                && let Some(v4) = v6.to_ipv4()
            {
                return canonicalize_ip(IpAddr::V4(v4));
            }
            IpAddr::V6(v6)
        }
    }
}

/// `::a.b.c.d` with the low 32 bits neither `0` (`::`) nor `1` (`::1`).
///
/// `Ipv6Addr::to_ipv4()` also accepts `::`/`::1` (mapping them to
/// `0.0.0.0`/`0.0.0.1`), so callers must exclude them before converting.
fn is_ipv4_compatible(addr: Ipv6Addr) -> bool {
    let segments = addr.segments();
    segments[..6].iter().all(|&segment| segment == 0) && (segments[6] != 0 || segments[7] > 1)
}

fn parse_canonical_host(input: &str) -> Result<CanonicalHost, &'static str> {
    if input.is_empty() {
        return Err("host must not be empty");
    }
    if input.chars().any(char::is_whitespace) {
        return Err("host must not contain whitespace");
    }
    if let Some(rest) = input.strip_prefix('[') {
        let Some(inner) = rest.strip_suffix(']') else {
            return Err("malformed bracketed IPv6 literal");
        };
        let addr: Ipv6Addr = inner.parse().map_err(|_| "invalid IPv6 literal")?;
        return Ok(CanonicalHost::Ip(canonicalize_ip(IpAddr::V6(addr))));
    }
    if input
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | '@' | '?' | '#' | '[' | ']'))
    {
        return Err("host contains URL punctuation or brackets");
    }
    let stripped = input.strip_suffix('.').unwrap_or(input);
    if stripped.is_empty() {
        return Err("host must not be empty");
    }
    if let Ok(addr) = stripped.parse::<IpAddr>() {
        return Ok(CanonicalHost::Ip(canonicalize_ip(addr)));
    }
    let lowered = stripped.to_ascii_lowercase();
    validate_domain(&lowered)?;
    Ok(CanonicalHost::Domain(lowered))
}

fn validate_domain(domain: &str) -> Result<(), &'static str> {
    if domain.is_empty() {
        return Err("host must not be empty");
    }
    if domain.len() > 253 {
        return Err("host name is too long");
    }
    for label in domain.split('.') {
        if label.is_empty() {
            return Err("host contains an empty label");
        }
        if label.len() > 63 {
            return Err("host label is too long");
        }
        // Underscores are valid in WHATWG URL hosts (`new URL` accepts
        // `my_host`), so rules and targets must be able to represent them.
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err("host contains invalid characters");
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("host labels must not start or end with '-'");
        }
    }
    Ok(())
}

fn parse_port(text: &str) -> Result<u16, &'static str> {
    if text.is_empty() {
        return Err("port must not be empty");
    }
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("port must be a number in 0..=65535");
    }
    text.parse::<u16>()
        .map_err(|_| "port must be a number in 0..=65535")
}

fn split_host_port(text: &str) -> Result<(&str, Option<u16>), &'static str> {
    if let Some(rest) = text.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err("unterminated IPv6 literal");
        };
        let host = &text[..close + 2];
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Ok((host, None));
        }
        let Some(port_text) = after.strip_prefix(':') else {
            return Err("unexpected characters after ']'");
        };
        return Ok((host, Some(parse_port(port_text)?)));
    }
    let colons = text.bytes().filter(|&byte| byte == b':').count();
    if colons > 1 {
        // Unbracketed IPv6 (with or without a port) is ambiguous in a rule:
        // `::1:443` could be the IPv6 address `::1:443` or `[::1]:443`.
        // Reject instead of guessing a different host.
        return Err(
            "IPv6 literals in rules must be enclosed in brackets (e.g. `[::1]` or `[::1]:8080`)",
        );
    }
    if let Some((host, port_text)) = text.rsplit_once(':') {
        if host.is_empty() {
            return Err("missing host before port");
        }
        return Ok((host, Some(parse_port(port_text)?)));
    }
    Ok((text, None))
}

fn parse_net_rule(text: &str) -> Result<NetRule, &'static str> {
    if text.is_empty() {
        return Err("rule must not be empty");
    }
    if text.chars().any(char::is_whitespace) {
        return Err("rule must not contain whitespace");
    }
    if text.contains("://") {
        return Err("rule must be host[:port], not a URL");
    }
    let (host_text, port) = split_host_port(text)?;
    let host = parse_host_pattern(host_text)?;
    Ok(NetRule {
        host: HostPattern { kind: host },
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(host: &str, port: u16) -> NetTarget {
        NetTarget::new(host, port).expect("valid target")
    }

    fn net(allow: &str, deny: &str) -> Permissions {
        let allow = if allow.is_empty() {
            NetRuleSet::empty()
        } else {
            NetRuleSet::parse_list(allow).expect("valid allow rules")
        };
        let deny = if deny.is_empty() {
            NetRuleSet::empty()
        } else {
            NetRuleSet::parse_list(deny).expect("valid deny rules")
        };
        Permissions::deny_all().with_net(NetPermissions::new(allow, deny))
    }

    #[test]
    fn permissions_and_rules_are_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<Permissions>();
        assert_traits::<NetPermissions>();
        assert_traits::<NetRuleSet>();
        assert_traits::<NetTarget>();
        assert_traits::<HostPattern>();
        assert_traits::<PermissionDenied>();
        assert_traits::<DenyReason>();
    }

    #[test]
    fn default_and_empty_op_state_are_fail_closed() {
        let deny = Permissions::default();
        assert_eq!(deny, Permissions::deny_all());
        let target = target("example.com", 443);
        let denied = deny.check_net(&target).expect_err("default must deny");
        assert_eq!(denied.reason(), DenyReason::DefaultDeny);
        assert_eq!(denied.target(), "example.com:443");
        assert_eq!(
            denied.to_string(),
            "Requires net access to \"example.com:443\""
        );

        let state = OpState::new();
        assert_eq!(state.permissions(), &Permissions::deny_all());
    }

    #[test]
    fn allow_all_allows_every_host_and_port() {
        let allow = Permissions::allow_all();
        assert!(allow.check_net(&target("example.com", 80)).is_ok());
        assert!(allow.check_net(&target("127.0.0.1", 1)).is_ok());
        assert!(allow.check_net(&target("::1", 65535)).is_ok());
    }

    #[test]
    fn host_normalization_lowercase_and_trailing_dot() {
        let pattern = HostPattern::parse("Example.COM.").expect("pattern");
        assert_eq!(pattern.to_string(), "example.com");
        let t = target("EXAMPLE.com.", 443);
        assert_eq!(t.to_string(), "example.com:443");
        assert!(pattern.matches_host(&t));

        let rules = net("Example.COM.", "");
        assert!(rules.check_net(&t).is_ok());
    }

    #[test]
    fn ipv6_brackets_are_stripped_and_canonicalized() {
        let bracketed = HostPattern::parse("[::1]").expect("bracket pattern");
        let bare = HostPattern::parse("::1").expect("bare pattern");
        assert_eq!(bracketed, bare);
        assert_eq!(bracketed.to_string(), "[::1]");

        let t = target("[::1]", 8080);
        assert_eq!(t.to_string(), "[::1]:8080");
        assert!(bracketed.matches_host(&t));
        assert_eq!(target("::1", 8080), t);

        // Target from URL-style bracket string and rule with brackets + port.
        let rules = net("[::1]:8080", "");
        assert!(rules.check_net(&target("[0:0:0:0:0:0:0:1]", 8080)).is_ok());
        assert!(rules.check_net(&target("::1", 8081)).is_err());
        assert!(rules.check_net(&t).is_ok());
    }

    #[test]
    fn ip_literals_fold_to_the_address_they_reach() {
        // IPv4-mapped and IPv4-compatible IPv6 addresses are the IPv4 address
        // they actually connect to; unspecified addresses reach loopback.
        let mapped = HostPattern::parse("[::ffff:127.0.0.1]").expect("mapped pattern");
        assert_eq!(mapped, HostPattern::parse("127.0.0.1").unwrap());
        assert_eq!(mapped.to_string(), "127.0.0.1");
        let mapped_hex = HostPattern::parse("[::ffff:7f00:1]").expect("mapped hex pattern");
        assert_eq!(mapped_hex, mapped);
        let compatible = HostPattern::parse("[::127.0.0.1]").expect("compatible pattern");
        assert_eq!(compatible, mapped);
        let compatible_hex = HostPattern::parse("[::7f00:1]").expect("compatible hex pattern");
        assert_eq!(compatible_hex, mapped);

        assert_eq!(target("[::ffff:127.0.0.1]", 80), target("127.0.0.1", 80));
        assert_eq!(target("[::127.0.0.1]", 80), target("127.0.0.1", 80));
        assert_eq!(target("0.0.0.0", 80), target("127.0.0.1", 80));
        assert_eq!(target("[::]", 80), target("[::1]", 80));
        // Loopback and unspecified v6 addresses are not folded into IPv4.
        assert_ne!(target("[::1]", 80), target("127.0.0.1", 80));
        assert_ne!(target("::0.0.0.2", 80), target("::1", 80));
        assert_eq!(target("::0.0.0.2", 80), target("0.0.0.2", 80));

        // Deny on the IPv4 spelling blocks every equivalent spelling...
        let deny_loopback = net("*", "127.0.0.1");
        for spelling in [
            "127.0.0.1",
            "[::ffff:127.0.0.1]",
            "[::ffff:7f00:1]",
            "[0:0:0:0:0:ffff:127.0.0.1]",
            "[::127.0.0.1]",
            "0.0.0.0",
        ] {
            let denied = deny_loopback
                .check_net(&target(spelling, 8080))
                .expect_err(&format!("{spelling} must be denied"));
            assert_eq!(denied.reason(), DenyReason::ExplicitDeny);
        }
        // ...and deny on the mapped spelling blocks the IPv4 target too.
        let deny_mapped = net("*", "[::ffff:127.0.0.1]");
        assert_eq!(
            deny_mapped
                .check_net(&target("127.0.0.1", 8080))
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        // Allow on the IPv4 spelling admits the mapped spelling.
        let allow_loopback = net("127.0.0.1:8080", "");
        assert!(
            allow_loopback
                .check_net(&target("[::ffff:127.0.0.1]", 8080))
                .is_ok()
        );
        assert!(allow_loopback.check_net(&target("0.0.0.0", 8080)).is_ok());
    }

    #[test]
    fn resolved_address_deny_check_only_consults_ip_rules() {
        let policy = net("*", "127.0.0.1:8080");
        assert!(policy.net().deny_checks_resolved_addresses());
        let localhost: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let other: IpAddr = "192.0.2.10".parse().unwrap();
        assert!(policy.net().denies_resolved(&[localhost], 8080));
        assert!(policy.net().denies_resolved(&[mapped], 8080));
        assert!(!policy.net().denies_resolved(&[localhost], 8081));
        assert!(!policy.net().denies_resolved(&[other], 8080));
        assert!(!policy.net().denies_resolved(&[], 8080));

        let host_only_deny = net("*", "localhost");
        assert!(!host_only_deny.net().deny_checks_resolved_addresses());
        assert!(!host_only_deny.net().denies_resolved(&[localhost], 8080));

        // Only deny IP rules trigger resolved-address checks: a wildcard deny
        // or an allow IP rule alone never queries resolution results.
        let wildcard_deny = net("*", "*.example.com");
        assert!(!wildcard_deny.net().deny_checks_resolved_addresses());
        assert!(!wildcard_deny.net().denies_resolved(&[localhost], 8080));
        let allow_ip_only = net("127.0.0.1", "");
        assert!(!allow_ip_only.net().deny_checks_resolved_addresses());
        assert!(!allow_ip_only.net().denies_resolved(&[localhost], 8080));
        let deny_mapped = net("*", "[::ffff:127.0.0.1]");
        assert!(deny_mapped.net().deny_checks_resolved_addresses());
        assert!(deny_mapped.net().denies_resolved(&[localhost], 8080));
    }

    #[test]
    fn underscore_domains_are_valid_hosts() {
        let pattern = HostPattern::parse("My_Host.Example").expect("underscore host");
        assert_eq!(pattern.to_string(), "my_host.example");
        assert!(pattern.matches_host(&target("my_host.example", 80)));
        let rules = net("my_host:8080", "");
        assert!(rules.check_net(&target("MY_HOST", 8080)).is_ok());
        assert!(rules.check_net(&target("my_host", 8081)).is_err());
        // Wildcards over underscore labels work too.
        let wildcard = net("*.my_host", "");
        assert!(wildcard.check_net(&target("api.my_host", 80)).is_ok());
    }

    #[test]
    fn default_ports_for_http_and_https() {
        let http = NetTarget::with_scheme("http", "example.com", None).expect("http target");
        assert_eq!(http.to_string(), "example.com:80");
        let https = NetTarget::with_scheme("https", "example.com", None).expect("https target");
        assert_eq!(https.to_string(), "example.com:443");
        assert_eq!(https.port(), 443);

        let rules = net("example.com:80", "");
        assert!(rules.check_net(&http).is_ok());
        assert!(rules.check_net(&https).is_err());

        let rules = net("example.com:443", "");
        assert!(rules.check_net(&https).is_ok());
        assert!(rules.check_net(&http).is_err());

        // A host-only rule matches every port.
        let rules = net("example.com", "");
        assert!(rules.check_net(&http).is_ok());
        assert!(rules.check_net(&https).is_ok());
        assert!(rules.check_net(&target("example.com", 8443)).is_ok());

        assert!(NetTarget::with_scheme("ftp", "example.com", None).is_err());

        // An explicit port wins over the scheme default.
        let explicit = NetTarget::with_scheme("http", "example.com", Some(443)).expect("target");
        assert_eq!(explicit.to_string(), "example.com:443");
        let https_rules = net("example.com:443", "");
        assert!(https_rules.check_net(&explicit).is_ok());
        assert!(https_rules.check_net(&http).is_err());
    }

    #[test]
    fn ipv6_default_ports_brackets_and_case_canonicalization() {
        let http = NetTarget::with_scheme("http", "[::1]", None).expect("http ipv6 target");
        let https = NetTarget::with_scheme("https", "::1", None).expect("https ipv6 target");
        assert_eq!(http.to_string(), "[::1]:80");
        assert_eq!(https.to_string(), "[::1]:443");

        let http_only = net("[::1]:80", "");
        assert!(http_only.check_net(&http).is_ok());
        assert!(http_only.check_net(&https).is_err());

        let https_only = net("[2001:DB8::1]:443", "");
        let canonical =
            NetTarget::with_scheme("https", "[2001:db8:0:0:0:0:0:1]", None).expect("target");
        assert_eq!(canonical.to_string(), "[2001:db8::1]:443");
        assert!(https_only.check_net(&canonical).is_ok());

        // A bracketed IPv6 rule without a port matches every port, but never
        // a different address or a domain.
        let any_port = net("[::1]", "");
        assert!(any_port.check_net(&http).is_ok());
        assert!(any_port.check_net(&https).is_ok());
        assert!(any_port.check_net(&target("127.0.0.1", 80)).is_err());
        assert!(any_port.check_net(&target("[::2]", 80)).is_err());
        assert!(any_port.check_net(&target("example.com", 80)).is_err());
    }

    #[test]
    fn wildcard_suffix_normalizes_case_trailing_dot_and_label_boundaries() {
        let wildcard = net("*.Example.COM.", "");
        for host in [
            "a.example.com",
            "A.EXAMPLE.COM.",
            "a.b.example.com",
            "a.b.example.com.",
        ] {
            assert!(
                wildcard.check_net(&target(host, 443)).is_ok(),
                "{host} should match *.example.com"
            );
        }
        for host in [
            "example.com",
            "example.com.",
            "badexample.com",
            "notexample.com",
            "aexample.com",
            "example.com.evil",
        ] {
            assert!(
                wildcard.check_net(&target(host, 443)).is_err(),
                "{host} must not match *.example.com"
            );
        }
        // Wildcards never match IP addresses (v4 or v6).
        assert!(wildcard.check_net(&target("127.0.0.1", 443)).is_err());
        assert!(wildcard.check_net(&target("[::1]", 443)).is_err());

        // The default port rules apply to wildcard rules too.
        let https_wildcard = net("*.example.com:443", "");
        let https = NetTarget::with_scheme("https", "api.example.com", None).expect("https target");
        let http = NetTarget::with_scheme("http", "api.example.com", None).expect("http target");
        assert!(https_wildcard.check_net(&https).is_ok());
        assert!(https_wildcard.check_net(&http).is_err());

        for bad in [
            "*.*.example.com",
            "*..example.com",
            "*.",
            "*.[::1]",
            "*.example.com:",
        ] {
            assert!(
                NetRuleSet::parse_list(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn allow_and_deny_composition_accumulates_and_deny_always_wins() {
        let allow = NetRuleSet::parse_list("127.0.0.1:8080,example.com,*.example.org")
            .expect("allow rules");
        let deny = NetRuleSet::parse_list("127.0.0.1,example.com:443").expect("deny rules");
        let policy = Permissions::deny_all().with_net(NetPermissions::new(allow, deny));

        // Same target present in both sets: deny wins.
        let denied = policy
            .check_net(&target("127.0.0.1", 8080))
            .expect_err("deny must win over allow for the same target");
        assert_eq!(denied.reason(), DenyReason::ExplicitDeny);
        assert_eq!(
            denied.to_string(),
            "Requires net access to \"127.0.0.1:8080\" (denied by --deny-net)"
        );
        assert_eq!(
            policy
                .check_net(&target("example.com", 443))
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        // A deny rule with a different port leaves the allowed port open.
        assert!(policy.check_net(&target("example.com", 80)).is_ok());
        // Allowed targets not covered by deny still pass, and unlisted ones
        // stay default-denied.
        assert!(policy.check_net(&target("api.example.org", 443)).is_ok());
        assert_eq!(
            policy
                .check_net(&target("other.example", 443))
                .unwrap_err()
                .reason(),
            DenyReason::DefaultDeny
        );

        // Repeated allow rules accumulate (duplicates do not change matching).
        let mut accumulated = NetRuleSet::empty();
        accumulated.extend(NetRuleSet::parse_list("127.0.0.1:8080").expect("first"));
        accumulated
            .extend(NetRuleSet::parse_list("127.0.0.1:8080,example.com:80").expect("second"));
        assert_eq!(accumulated.len(), 3);
        let policy =
            Permissions::deny_all().with_net(NetPermissions::new(accumulated, NetRuleSet::empty()));
        assert!(policy.check_net(&target("127.0.0.1", 8080)).is_ok());
        assert!(policy.check_net(&target("example.com", 80)).is_ok());
        assert!(policy.check_net(&target("example.com", 443)).is_err());

        // Repeated deny rules accumulate too: every listed rule is enforced.
        let mut deny = NetRuleSet::parse_list("127.0.0.1:8080").expect("first deny");
        deny.extend(NetRuleSet::parse_list("example.com").expect("second deny"));
        let policy =
            Permissions::allow_all().with_net(NetPermissions::new(NetRuleSet::any(), deny));
        assert_eq!(
            policy
                .check_net(&target("127.0.0.1", 8080))
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        assert_eq!(
            policy
                .check_net(&target("example.com", 1234))
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        assert!(policy.check_net(&target("127.0.0.1", 8081)).is_ok());
    }

    #[test]
    fn wildcard_and_exact_host_matching() {
        let wildcard = net("*.example.com", "");
        assert!(wildcard.check_net(&target("a.example.com", 443)).is_ok());
        assert!(wildcard.check_net(&target("a.b.example.com", 443)).is_ok());
        assert!(wildcard.check_net(&target("example.com", 443)).is_err());
        assert!(wildcard.check_net(&target("badexample.com", 443)).is_err());
        assert!(wildcard.check_net(&target("127.0.0.1", 443)).is_err());

        let exact = net("example.com", "");
        assert!(exact.check_net(&target("example.com", 443)).is_ok());
        assert!(exact.check_net(&target("www.example.com", 443)).is_err());
    }

    #[test]
    fn wildcard_with_port_and_any_rule_with_port() {
        let rules = net("*.example.com:443", "");
        assert!(rules.check_net(&target("a.example.com", 443)).is_ok());
        assert!(rules.check_net(&target("a.example.com", 444)).is_err());

        let any_port = net("*:8080", "");
        assert!(any_port.check_net(&target("anything.test", 8080)).is_ok());
        assert!(any_port.check_net(&target("anything.test", 8081)).is_err());
    }

    #[test]
    fn exact_ipv4_host_and_port_matching() {
        let rules = net("127.0.0.1:8080", "");
        assert!(rules.check_net(&target("127.0.0.1", 8080)).is_ok());
        assert!(rules.check_net(&target("127.0.0.1", 8081)).is_err());
        assert!(rules.check_net(&target("127.0.0.2", 8080)).is_err());
    }

    #[test]
    fn deny_wins_over_allow_include_allow_all() {
        // Allow-all + deny loopback blocks loopback but keeps other hosts.
        let rules = net("*", "127.0.0.1");
        let denied = rules
            .check_net(&target("127.0.0.1", 8080))
            .expect_err("deny must win over allow-all");
        assert_eq!(denied.reason(), DenyReason::ExplicitDeny);
        assert_eq!(
            denied.to_string(),
            "Requires net access to \"127.0.0.1:8080\" (denied by --deny-net)"
        );
        assert!(rules.check_net(&target("example.com", 443)).is_ok());

        // Exact allow still loses to a matching deny on the same target.
        let rules = net("127.0.0.1:8080", "127.0.0.1:8080");
        let denied = rules.check_net(&target("127.0.0.1", 8080)).unwrap_err();
        assert_eq!(denied.reason(), DenyReason::ExplicitDeny);

        // Deny on one port only blocks that port.
        let rules = net("127.0.0.1", "127.0.0.1:9");
        assert!(rules.check_net(&target("127.0.0.1", 8080)).is_ok());
        assert_eq!(
            rules
                .check_net(&target("127.0.0.1", 9))
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
    }

    #[test]
    fn allow_list_without_matching_rule_is_default_deny() {
        let rules = net("127.0.0.1:8080,example.com", "");
        assert!(rules.check_net(&target("127.0.0.1", 8080)).is_ok());
        assert!(rules.check_net(&target("example.com", 443)).is_ok());
        let denied = rules
            .check_net(&target("127.0.0.1", 8081))
            .expect_err("port mismatch is default-deny");
        assert_eq!(denied.reason(), DenyReason::DefaultDeny);
        assert_eq!(
            rules
                .check_net(&target("other.example", 443))
                .unwrap_err()
                .reason(),
            DenyReason::DefaultDeny
        );
    }

    #[test]
    fn rule_list_parsing_merges_and_counts() {
        let error = NetRuleSet::parse_list("example.com, 127.0.0.1:80")
            .expect_err("whitespace after comma is rejected");
        assert!(error.to_string().contains("whitespace"), "{error}");

        let mut allow = NetRuleSet::parse_list("example.com").expect("first rule");
        assert_eq!(allow.len(), 1);
        assert!(!allow.is_empty());
        let more = NetRuleSet::parse_list("[::1]:443,*.example.org:8443").expect("more rules");
        allow.extend(more);
        assert_eq!(allow.len(), 3);
        assert!(allow.matches(&target("example.com", 1)));
        assert!(allow.matches(&target("::1", 443)));
        assert!(allow.matches(&target("api.example.org", 8443)));
        assert!(!allow.matches(&target("api.example.org", 443)));
    }

    #[test]
    fn invalid_rules_are_rejected_with_reason() {
        for (rule, needle) in [
            ("", "must not be empty"),
            ("example.com,", "must not be empty"),
            (" example.com", "whitespace"),
            ("example.com ", "whitespace"),
            ("http://example.com", "not a URL"),
            ("example.com/path", "URL punctuation"),
            ("user@example.com", "URL punctuation"),
            ("example.com:", "port must not be empty"),
            ("example.com:abc", "port must be a number"),
            ("example.com:65536", "port must be a number"),
            ("example.com:-1", "port must be a number"),
            (":8080", "missing host"),
            ("[::1", "unterminated IPv6"),
            ("[::1]x", "unexpected characters after ']'"),
            ("[::1]:99999", "port must be a number"),
            ("*.", "wildcard pattern requires"),
            ("*.127.0.0.1", "must name a domain"),
            ("*.example..com", "empty label"),
            ("*example.com", "invalid characters"),
            ("exa!mple.com", "invalid characters"),
            ("-bad.example", "must not start or end"),
            ("bad-.example", "must not start or end"),
            ("a..b", "empty label"),
            ("::1", "enclosed in brackets"),
            ("::1:443", "enclosed in brackets"),
            ("::ffff:127.0.0.1", "enclosed in brackets"),
            ("2001:db8::1:443", "enclosed in brackets"),
        ] {
            let error = NetRuleSet::parse_list(rule)
                .expect_err(&format!("rule {rule:?} should be rejected"));
            let rendered = error.to_string();
            assert!(
                rendered.contains(needle),
                "rule {rule:?}: expected {needle:?} in {rendered:?}"
            );
        }
    }

    #[test]
    fn host_pattern_parse_rejects_ports_and_bad_targets() {
        assert!(HostPattern::parse("example.com:80").is_err());
        assert!(HostPattern::parse("").is_err());
        assert!(NetTarget::new("bad host", 80).is_err());
        assert!(NetTarget::new("", 80).is_err());
        assert!(NetTarget::new("[::1", 80).is_err());
        // Not reachable through rules (which require brackets), but the
        // programmatic host API still accepts bare IPv6 literals.
        assert!(HostPattern::parse("2001:db8::1").is_ok());
        assert!(NetTarget::new("::1", 80).is_ok());
        assert!(
            HostPattern::parse("example.com")
                .unwrap()
                .matches_host(&target("example.com", 1))
        );
    }
}
