//! Browser keys: allowed-origin validation, matching and CORS headers.
//!
//! A key with no allowed origins is a **server key**: it works with or without
//! an `Origin` header and never receives `Access-Control-Allow-Origin`, so a
//! browser page cannot read responses made with it.
//!
//! A key with one or more allowed origins is a **browser key**: every request
//! on a keyed endpoint must carry a single valid `Origin` header matching one
//! of its entries (missing, duplicate, malformed or mismatched `Origin` is
//! refused with 403 `origin_not_allowed` before metering or reading the body).
//! `Origin` is authoritative rather than `Referer` because browsers always send
//! `Origin` on cross-origin fetches and cannot suppress it via
//! `Referrer-Policy`.
//!
//! Matching follows exact-origin rules plus two local-development patterns:
//! - exact origin: `scheme://host[:port]` (lowercased, no path/query/fragment);
//! - `scheme://host:*`: that scheme and host on any port (or none);
//! - `scheme://private:*`: that scheme and any private IPv4 address
//!   (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`) on any port (or none).
//!
//! No wildcard origins (`*`), no subdomain wildcards (`*.example.com`) and no
//! regexes. Plain `http://` is allowed only for `localhost`, `127.0.0.1` and
//! private IPv4 addresses; `capacitor://localhost` and `ionic://localhost` are
//! allowed for hybrid mobile WebViews.

use crate::{Problem, answer};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::net::Ipv4Addr;

/// At most this many allowed origins on one key.
pub const MAX_ORIGINS: usize = 10;
/// Maximum byte length of one origin or pattern string.
pub const MAX_ORIGIN_BYTES: usize = 255;

const ALLOWED_METHODS: &str = "GET, POST, OPTIONS";
const ALLOWED_HEADERS: &str = "Authorization, Content-Type";
const EXPOSED_HEADERS: &str = "Retry-After";
const PREFLIGHT_MAX_AGE: &str = "86400";

/// The `Origin` header parsed from an HTTP request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOrigin<'a> {
    /// No `Origin` header was present.
    Absent,
    /// Exactly one syntactically valid `Origin` header was present.
    Valid(&'a str),
    /// Multiple `Origin` headers or a malformed value (such as `null` or a path).
    Invalid,
}

/// Outcome of checking a key's allowed origins against a request's `Origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginDecision<'a> {
    /// Server key (no allowed origins): allowed without CORS headers.
    ServerKey,
    /// Browser key whose allowed origins matched this request `Origin`.
    Allowed(&'a str),
    /// Browser key whose allowed origins did not match (or `Origin` missing/invalid).
    Denied,
}

fn is_valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if !host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.') {
        return false;
    }
    // An all-digit/dot host must be a strict dotted-quad IPv4 address (no
    // leading zeros, no octets past 255, exactly four parts).
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
    }
    true
}

fn is_valid_scheme(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-'))
}

/// Parses an HTTP `Origin` value `scheme://host[:port]` into lowercased
/// `(scheme, host, port)`. Rejects paths, trailing slashes, non-loopback IPv6
/// brackets, empty or out-of-range ports, leading-zero ports, whitespace and
/// control characters.
pub fn parse_origin(raw: &str) -> Option<(String, String, Option<u16>)> {
    if raw.is_empty() || raw.len() > MAX_ORIGIN_BYTES || !raw.is_ascii() {
        return None;
    }
    if raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let (scheme, rest) = lower.split_once("://")?;
    if !is_valid_scheme(scheme) {
        return None;
    }
    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let (ip, tail) = after_open.split_once(']')?;
        if ip != "::1" {
            return None;
        }
        let port_str = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':')?),
        };
        ("[::1]", port_str)
    } else {
        match rest.split_once(':') {
            None => (rest, None),
            Some((h, p)) => (h, Some(p)),
        }
    };
    let port = match port_str {
        None => None,
        Some(p) => {
            if p.is_empty() || p.len() > 5 || p.starts_with('0') || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let port = p.parse::<u16>().ok()?;
            if port == 0 {
                return None;
            }
            Some(port)
        }
    };
    if host != "[::1]" && !is_valid_host(host) {
        return None;
    }
    Some((scheme.to_string(), host.to_string(), port))
}

/// Is `host` an IPv4 address in `10.0.0.0/8`, `172.16.0.0/12` or `192.168.0.0/16`?
pub fn is_private_ipv4(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok_and(|ip| {
        let [a, b, ..] = ip.octets();
        a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
    })
}

fn is_local_http_host(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1" || is_private_ipv4(host)
}

fn is_https_host(host: &str) -> bool {
    host == "localhost" || host.parse::<Ipv4Addr>().is_ok() || host.contains('.')
}

pub(crate) fn is_allowed_origin_scheme(origin: &str) -> bool {
    let Some((scheme, host, port)) = parse_origin(origin) else {
        return false;
    };
    match scheme.as_str() {
        "http" | "https" => true,
        "capacitor" | "ionic" => host == "localhost" && port.is_none(),
        _ => false,
    }
}

/// Parses an HTTP `Host` header (`host[:port]` or `[ipv6][:port]`) into a
/// normalized lowercase host string (preserving brackets around IPv6 addresses,
/// and normalizing any loopback IPv6 form to `"[::1]"`).
pub(crate) fn parse_host_header(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_ORIGIN_BYTES || !raw.is_ascii() {
        return None;
    }
    if raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let (host, port_str) = if let Some(after_open) = lower.strip_prefix('[') {
        let (ip_str, tail) = after_open.split_once(']')?;
        let ip: std::net::Ipv6Addr = ip_str.parse().ok()?;
        let port_str = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':')?),
        };
        let norm = if ip.is_loopback() { "[::1]".to_string() } else { format!("[{ip}]") };
        (norm, port_str)
    } else {
        let (h, p) = match lower.split_once(':') {
            None => (lower.as_str(), None),
            Some((h, p)) => (h, Some(p)),
        };
        if !is_valid_host(h) {
            return None;
        }
        (h.to_string(), p)
    };
    if let Some(p) = port_str {
        if p.is_empty() || p.len() > 5 || p.starts_with('0') || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
    }
    Some(host)
}

/// Parses an HTTP `Origin` header for open/keyless server checks: accepts
/// `http://` and `https://` with valid hostnames, IPv4, or any valid bracketed
/// IPv6 literal (normalizing loopback IPv6 to `"[::1]"` and other IPv6 literals
/// to canonical `"[addr]"`). Keyed browser-origin checks continue using the
/// stricter [`parse_origin`].
fn parse_open_origin(raw: &str) -> Option<(String, String, Option<u16>)> {
    if raw.is_empty() || raw.len() > MAX_ORIGIN_BYTES || !raw.is_ascii() {
        return None;
    }
    if raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let (scheme, rest) = lower.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let (ip_str, tail) = after_open.split_once(']')?;
        let ip: std::net::Ipv6Addr = ip_str.parse().ok()?;
        let port_str = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':')?),
        };
        let norm = if ip.is_loopback() { "[::1]".to_string() } else { format!("[{ip}]") };
        (norm, port_str)
    } else {
        let (h, p) = match rest.split_once(':') {
            None => (rest, None),
            Some((h, p)) => (h, Some(p)),
        };
        if !is_valid_host(h) {
            return None;
        }
        (h.to_string(), p)
    };
    let port = match port_str {
        None => None,
        Some(p) => {
            if p.is_empty() || p.len() > 5 || p.starts_with('0') || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let port = p.parse::<u16>().ok()?;
            if port == 0 {
                return None;
            }
            Some(port)
        }
    };
    Some((scheme.to_string(), host, port))
}

/// Validates and normalizes one `--allow-host` entry for an open/keyless server.
/// Accepts hostnames, IPv4 addresses, and IPv6 literals (with or without
/// brackets); rejects wildcards, schemes, paths, ports, and invalid characters.
pub fn normalize_allowed_host(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > MAX_ORIGIN_BYTES || !trimmed.is_ascii() {
        return Err("Invalid --allow-host value: expected a hostname or IP address.");
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err("Invalid --allow-host value: expected a hostname or IP address.");
    }
    if matches!(trimmed.as_str(), "0.0.0.0" | "::" | "[::]" | "*") {
        return Err("Invalid --allow-host value: wildcards are not permitted.");
    }
    if trimmed.contains("://") || trimmed.contains('/') {
        return Err("Invalid --allow-host value: pass a bare hostname or IP without scheme or path.");
    }
    let bare = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(&trimmed);
    if let Ok(ip) = bare.parse::<std::net::Ipv6Addr>() {
        if ip.is_unspecified() {
            return Err("Invalid --allow-host value: wildcards are not permitted.");
        }
        return Ok(if ip.is_loopback() { "[::1]".to_string() } else { format!("[{ip}]") });
    }
    if is_valid_host(&trimmed) {
        Ok(trimmed)
    } else {
        Err("Invalid --allow-host value: expected a bare hostname or IP address without port.")
    }
}

/// Normalizes an explicit non-wildcard, non-loopback `--host` bind value for
/// open-server `Host`/`Origin` allowlisting. Wildcards (`0.0.0.0`, `::`) and
/// loopback hosts return `None` because loopback is always allowed and
/// wildcards must not implicitly open DNS-rebinding hosts.
pub(crate) fn normalize_bind_host(raw: &str) -> Option<String> {
    let norm = normalize_allowed_host(raw).ok()?;
    if matches!(norm.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        None
    } else {
        Some(norm)
    }
}

/// True when `host_header` names a loopback host (`localhost`, `127.0.0.1`,
/// `[::1]`) or an explicitly configured bind/allowed host.
pub(crate) fn is_allowed_open_host(host_header: &str, allowed_hosts: &[String]) -> bool {
    let Some(host) = parse_host_header(host_header) else {
        return false;
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") || allowed_hosts.iter().any(|h| h == &host)
}

/// True when `origin` is a plain `http://` loopback origin (`localhost`,
/// `127.0.0.1`, or `[::1]`, with or without a port).
#[cfg(test)]
pub(crate) fn is_loopback_http_origin(origin: &str) -> bool {
    parse_origin(origin).is_some_and(|(scheme, host, _)| scheme == "http" && matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
}

/// True when `origin` is allowed to drive an open/keyless server: `http://` or
/// `https://` loopback origins (`localhost`, `127.0.0.1`, `[::1]`) or an origin
/// matching an explicitly configured bind/allowed host (including IPv6 literals).
pub(crate) fn is_allowed_open_origin(origin: &str, allowed_hosts: &[String]) -> bool {
    let Some((_, host, _)) = parse_open_origin(origin) else {
        return false;
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") || allowed_hosts.iter().any(|h| h == &host)
}

/// Validates and normalizes one allowed-origin entry (trims and lowercases).
pub fn normalize_allowed(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ORIGIN_BYTES || !trimmed.is_ascii() {
        return Err("Invalid allowed origin");
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err("Invalid allowed origin");
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix) = lower.strip_suffix(":*") {
        let Some((scheme, host)) = prefix.split_once("://") else {
            return Err("Invalid allowed origin pattern");
        };
        if !is_valid_host(host) {
            return Err("Invalid allowed origin pattern");
        }
        let ok = match scheme {
            "https" => host == "private" || is_https_host(host),
            "http" => host == "private" || is_local_http_host(host),
            _ => false,
        };
        return if ok { Ok(lower) } else { Err("Invalid allowed origin pattern") };
    }
    let Some((scheme, host, port)) = parse_origin(&lower) else {
        return Err("Invalid allowed origin");
    };
    let ok = match scheme.as_str() {
        "https" => is_https_host(&host),
        "http" => is_local_http_host(&host),
        "capacitor" | "ionic" => host == "localhost" && port.is_none(),
        _ => false,
    };
    if ok { Ok(lower) } else { Err("Origin scheme or host is not allowed") }
}

/// True when `s` is already a canonical, valid allowed-origin entry (lowercase,
/// no surrounding whitespace). Used when validating stored key files.
pub fn is_valid_allowed(s: &str) -> bool {
    normalize_allowed(s).is_ok_and(|normalized| normalized == s)
}

/// Does one allowed-origin entry (`scheme://host[:port]`, `scheme://host:*` or
/// `scheme://private:*`) match the request's `Origin`?
pub fn matches_entry(entry: &str, origin: &str) -> bool {
    let Some((o_scheme, o_host, o_port)) = parse_origin(origin) else {
        return false;
    };
    if let Some(prefix) = entry.strip_suffix(":*") {
        let Some((p_scheme, p_host)) = prefix.split_once("://") else {
            return false;
        };
        let p_host_lower = p_host.to_ascii_lowercase();
        if !is_valid_host(&p_host_lower) || !p_scheme.eq_ignore_ascii_case(&o_scheme) {
            return false;
        }
        return if p_host_lower == "private" {
            is_private_ipv4(&o_host)
        } else {
            p_host_lower == o_host
        };
    }
    parse_origin(entry).is_some_and(|e| e == (o_scheme, o_host, o_port))
}

/// Does any entry in `allowed` match `origin`?
pub fn is_allowed(allowed: &[String], origin: &str) -> bool {
    allowed.iter().any(|entry| matches_entry(entry, origin))
}

/// Authorizes `origin` against a key's `allowed` origins.
pub fn authorize<'a>(allowed: &[String], origin: RequestOrigin<'a>) -> OriginDecision<'a> {
    if allowed.is_empty() {
        return OriginDecision::ServerKey;
    }
    match origin {
        RequestOrigin::Valid(o) if is_allowed(allowed, o) => OriginDecision::Allowed(o),
        _ => OriginDecision::Denied,
    }
}

/// Reads and validates the request's `Origin` header. Multiple `Origin` headers
/// are rejected as `RequestOrigin::Invalid`.
pub fn request_origin(headers: &HeaderMap) -> RequestOrigin<'_> {
    let mut iter = headers.get_all(header::ORIGIN).iter();
    let Some(first) = iter.next() else {
        return RequestOrigin::Absent;
    };
    if iter.next().is_some() {
        return RequestOrigin::Invalid;
    }
    match first.to_str().ok().filter(|s| parse_origin(s).is_some()) {
        Some(origin) => RequestOrigin::Valid(origin),
        None => RequestOrigin::Invalid,
    }
}

/// Reads and validates the request's `Origin` header for open/keyless servers
/// (accepting explicit non-loopback bracketed IPv6 literals as well).
pub(crate) fn request_open_origin(headers: &HeaderMap) -> RequestOrigin<'_> {
    let mut iter = headers.get_all(header::ORIGIN).iter();
    let Some(first) = iter.next() else {
        return RequestOrigin::Absent;
    };
    if iter.next().is_some() {
        return RequestOrigin::Invalid;
    }
    match first.to_str().ok().filter(|s| parse_open_origin(s).is_some()) {
        Some(origin) => RequestOrigin::Valid(origin),
        None => RequestOrigin::Invalid,
    }
}

/// 403 `origin_not_allowed`, without `Access-Control-Allow-Origin`.
pub fn origin_not_allowed() -> Response {
    answer(Err(Problem::new(403, "origin_not_allowed", "This key isn't allowed from this origin.")))
}

/// 403 `host_not_allowed` for DNS-rebinding attempts against an open server.
pub(crate) fn host_not_allowed() -> Response {
    answer(Err(Problem::new(
        403,
        "host_not_allowed",
        "Requests to an open server must use a local or configured Host header.",
    )))
}

pub(crate) fn add_vary(headers: &mut HeaderMap, name: &'static str) {
    let has = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(name));
    if !has {
        headers.append(header::VARY, HeaderValue::from_static(name));
    }
}

pub(crate) fn add_vary_origin(headers: &mut HeaderMap) {
    add_vary(headers, "Origin");
}

/// Attaches CORS headers for a verified browser key's matched `origin`. Never
/// sets `Access-Control-Allow-Credentials`.
pub fn attach_cors(response: &mut Response, origin: &str) {
    let Ok(value) = HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static(EXPOSED_HEADERS));
    add_vary_origin(headers);
}

/// Answers a CORS preflight (`OPTIONS` with `Origin` and
/// `Access-Control-Request-Method`), or returns `None` if the request is not a
/// CORS preflight. Never reads a body and never sets
/// `Access-Control-Allow-Credentials`.
pub fn preflight(headers: &HeaderMap) -> Option<Response> {
    preflight_with(headers, request_origin, is_allowed_origin_scheme)
}

/// Like [`preflight`], restricted to loopback (and explicitly configured bind /
/// allowed) origins for open/keyless servers so remote websites cannot preflight
/// cross-origin JSON `POST` requests against a local server.
pub(crate) fn preflight_open(headers: &HeaderMap, allowed_hosts: &[String]) -> Option<Response> {
    preflight_with(headers, request_open_origin, |origin| is_allowed_open_origin(origin, allowed_hosts))
}

fn preflight_with<'a>(
    headers: &'a HeaderMap,
    parse_req_origin: impl Fn(&'a HeaderMap) -> RequestOrigin<'a>,
    allow: impl FnOnce(&str) -> bool,
) -> Option<Response> {
    let mut req_method: Option<&str> = None;
    for value in headers.get_all(header::ACCESS_CONTROL_REQUEST_METHOD) {
        let Some(method) = value.to_str().ok().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        match req_method {
            None => req_method = Some(method),
            Some(prev) if prev != method => {
                if matches!(parse_req_origin(headers), RequestOrigin::Absent) {
                    return None;
                }
                return Some(answer(Err(Problem::bad("Conflicting Access-Control-Request-Method headers."))));
            }
            Some(_) => {}
        }
    }
    req_method?;
    match parse_req_origin(headers) {
        RequestOrigin::Absent => None,
        RequestOrigin::Invalid => Some(origin_not_allowed()),
        RequestOrigin::Valid(origin) => {
            if !allow(origin) {
                return Some(origin_not_allowed());
            }
            let Ok(origin_val) = HeaderValue::from_str(origin) else {
                return Some(origin_not_allowed());
            };
            let mut response = StatusCode::NO_CONTENT.into_response();
            let h = response.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
            h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static(ALLOWED_METHODS));
            h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static(ALLOWED_HEADERS));
            h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static(PREFLIGHT_MAX_AGE));
            add_vary_origin(h);
            Some(response)
        }
    }
}

/// `OPTIONS /v1/health`: answers CORS preflight, or 405 for non-preflight OPTIONS.
pub(crate) async fn health_preflight(axum::extract::State(app): axum::extract::State<std::sync::Arc<crate::App>>, headers: HeaderMap) -> Response {
    let pre = if app.keys.open() {
        preflight_open(&headers, &app.allowed_hosts)
    } else {
        preflight(&headers)
    };
    pre.unwrap_or_else(|| {
        let mut response = answer(Err(Problem::new(405, "method_not_allowed", "Use GET for /v1/health.")));
        response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET"));
        response
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_allowed_origins_and_patterns() {
        for ok in [
            "https://example.com",
            "https://app.example.com",
            "https://app.example.com:8443",
            "https://localhost",
            "https://localhost:5443",
            "https://localhost:*",
            "https://dev-box.local:*",
            "https://private:*",
            "https://192.168.1.20:5443",
            "http://localhost",
            "http://localhost:5173",
            "http://localhost:*",
            "http://127.0.0.1",
            "http://127.0.0.1:8080",
            "http://127.0.0.1:*",
            "http://private:*",
            "http://192.168.1.20:5180",
            "http://10.0.0.5:3000",
            "http://172.16.0.1:3000",
            "http://172.31.255.254",
            "capacitor://localhost",
            "ionic://localhost",
        ] {
            assert!(is_valid_allowed(ok), "should accept {ok}");
        }
        assert_eq!(normalize_allowed("  HTTPS://App.Example.COM:8443  ").unwrap(), "https://app.example.com:8443");
        assert!(!is_valid_allowed("HTTPS://App.Example.COM"));
        assert!(!is_valid_allowed(" https://example.com "));
    }

    #[test]
    fn rejected_allowed_origins() {
        for bad in [
            "",
            "*",
            "null",
            "https://*",
            "https://*.example.com",
            "https://*.example.com:*",
            "http://*:*",
            "*://localhost:*",
            "http://local*:*",
            "http://localhost:5*",
            "http://localhost:*:*",
            "http://localhost:**",
            "http://:*",
            ":*",
            "https://example.com/",
            "https://example.com/path",
            "https://example.com?q=1",
            "https://example.com#frag",
            "https://user@example.com",
            "http://example.com",
            "http://example.com:8080",
            "http://example.com:*",
            "http://8.8.8.8",
            "http://8.8.8.8:8080",
            "http://172.15.0.1",
            "http://172.32.0.1",
            "http://192.169.1.1",
            "http://11.0.0.1",
            "http://private",
            "https://private",
            "https://singlelabel",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:080",
            "http://localhost:65536",
            "http://localhost:80a",
            "http://localhost:80:80",
            "http://[::1]:5173",
            "http://192.168.1:5180",
            "http://192.168.1.256",
            "http://192.168.01.1",
            "ftp://example.com",
            "file:///index.html",
            "javascript:alert(1)",
            "data:text/html,hi",
            "capacitor://example.com",
            "capacitor://localhost:8080",
            "capacitor://localhost:*",
            "https://.example.com",
            "https://example.com.",
            "https://example..com",
            "https://-example.com",
            "https://example-.com",
            "https://example.com\r\nX-Injected: 1",
        ] {
            assert!(normalize_allowed(bad).is_err(), "should reject {bad:?}");
            assert!(!is_valid_allowed(bad), "is_valid_allowed should reject {bad:?}");
        }
    }

    #[test]
    fn exact_and_port_pattern_matching() {
        let allowed = vec![
            "https://app.example.com".into(),
            "http://localhost:*".into(),
            "http://127.0.0.1:*".into(),
            "https://dev-box.local:*".into(),
            "capacitor://localhost".into(),
        ];
        for ok in [
            "https://app.example.com",
            "HTTPS://App.Example.com",
            "http://localhost",
            "http://localhost:5173",
            "http://localhost:80",
            "http://localhost:65535",
            "http://127.0.0.1:5180",
            "https://dev-box.local:5443",
            "https://Dev-Box.local",
            "capacitor://localhost",
        ] {
            assert!(is_allowed(&allowed, ok), "should match {ok}");
        }
        for bad in [
            "https://app.example.com.evil.com",
            "https://sub.app.example.com",
            "https://app.example.com:8443",
            "https://app.example.com/",
            "http://app.example.com",
            "https://localhost:5173",
            "http://dev-box.local:5180",
            "http://localhost.evil.com:5173",
            "http://evil.localhost:5173",
            "http://notlocalhost",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:65536",
            "http://localhost:80a",
            "http://localhost:80:80",
            "http://[::1]:5173",
            "http://localhost/",
            "http://localhost:5173/x",
            "localhost:5173",
            "null",
        ] {
            assert!(!is_allowed(&allowed, bad), "should not match {bad}");
        }
    }

    #[test]
    fn private_ipv4_pattern_matching() {
        let allowed = vec!["http://private:*".into(), "https://private:*".into()];
        for ok in [
            "http://192.168.1.20:5180",
            "https://192.168.1.20:5443",
            "http://192.168.0.1",
            "http://10.0.0.5:8080",
            "http://10.255.255.255",
            "http://172.16.0.1:3000",
            "http://172.31.255.254:3000",
            "https://10.1.2.3",
        ] {
            assert!(is_allowed(&allowed, ok), "should match {ok}");
        }
        for bad in [
            "capacitor://192.168.1.20",
            "http://8.8.8.8:5180",
            "http://172.15.0.1",
            "http://172.32.0.1",
            "http://192.169.1.1",
            "http://11.0.0.1",
            "http://192.168.1.1.evil.com",
            "http://192.168.1.1.evil.com:80",
            "http://10.0.0.1.nip.io:5180",
            "http://192.168.1:5180",
            "http://192.168.1.256",
            "http://192.168.01.1",
            "http://private",
            "http://192.168.1.20:",
            "http://[::ffff:192.168.1.20]:80",
            "http://[fd00::1]:80",
            "http://192.168.1.20/",
        ] {
            assert!(!is_allowed(&allowed, bad), "should not match {bad}");
        }
        assert!(!is_allowed(&["https://private:*".into()], "http://10.0.0.1:5180"));
    }

    #[test]
    fn duplicate_origin_headers_are_invalid() {
        let mut h = HeaderMap::new();
        assert_eq!(request_origin(&h), RequestOrigin::Absent);
        h.append(header::ORIGIN, HeaderValue::from_static("https://a.example"));
        assert_eq!(request_origin(&h), RequestOrigin::Valid("https://a.example"));
        h.append(header::ORIGIN, HeaderValue::from_static("https://b.example"));
        assert_eq!(request_origin(&h), RequestOrigin::Invalid);
    }

    #[test]
    fn authorize_distinguishes_server_and_browser_keys() {
        assert_eq!(authorize(&[], RequestOrigin::Absent), OriginDecision::ServerKey);
        assert_eq!(authorize(&[], RequestOrigin::Valid("https://any.example")), OriginDecision::ServerKey);
        let browser = vec!["https://app.example.com".into()];
        assert_eq!(authorize(&browser, RequestOrigin::Absent), OriginDecision::Denied);
        assert_eq!(authorize(&browser, RequestOrigin::Invalid), OriginDecision::Denied);
        assert_eq!(authorize(&browser, RequestOrigin::Valid("https://evil.example")), OriginDecision::Denied);
        assert_eq!(
            authorize(&browser, RequestOrigin::Valid("https://app.example.com")),
            OriginDecision::Allowed("https://app.example.com")
        );
    }

    #[test]
    fn preflight_enforces_scheme_allowlist_and_request_method_headers() {
        let preflight_for = |origin: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            h.insert(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
            preflight(&h)
        };

        for ok in [
            "https://app.example.com",
            "http://localhost:5173",
            "http://127.0.0.1:8080",
            "capacitor://localhost",
            "ionic://localhost",
        ] {
            let res = preflight_for(ok).unwrap_or_else(|| panic!("expected preflight response for {ok}"));
            assert_eq!(res.status(), StatusCode::NO_CONTENT, "{ok}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ok);
            assert_eq!(res.headers()[header::VARY], "Origin");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
        }

        for bad in [
            "ftp://example.com",
            "javascript://alert(1)",
            "data://text/html",
            "file://localhost",
            "capacitor://example.com",
            "capacitor://localhost:8080",
            "ionic://example.com",
            "ionic://localhost:3000",
        ] {
            let res = preflight_for(bad).unwrap_or_else(|| panic!("expected preflight rejection for {bad}"));
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{bad}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{bad}");
        }

        // Duplicate conflicting Access-Control-Request-Method headers are rejected cleanly.
        let mut conflict = HeaderMap::new();
        conflict.insert(header::ORIGIN, HeaderValue::from_static("https://app.example.com"));
        conflict.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
        conflict.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("DELETE"));
        let res = preflight(&conflict).expect("conflicting preflight returns a rejection");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }

    #[test]
    fn loopback_http_origin_allows_only_plain_http_loopback() {
        for ok in [
            "http://localhost:8080",
            "http://localhost",
            "HTTP://LOCALHOST:3000",
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "http://[::1]:8080",
            "http://[::1]",
        ] {
            assert!(is_loopback_http_origin(ok), "should accept {ok}");
        }
        for bad in [
            "https://evil.com",
            "https://localhost:8080",
            "https://127.0.0.1:8080",
            "https://[::1]:8080",
            "http://192.168.1.5:8080",
            "http://10.0.0.1:8080",
            "http://172.16.0.1:8080",
            "http://example.com",
            "http://127.0.0.2:8080",
            "http://localhost.evil.com:8080",
            "http://[::ffff:127.0.0.1]:8080",
            "http://[fd00::1]:8080",
            "http://localhost:8080/path",
            "null",
            "",
        ] {
            assert!(!is_loopback_http_origin(bad), "should reject {bad}");
        }
    }

    #[test]
    fn preflight_skips_blank_request_method_headers_consistently() {
        // One blank header -> not a preflight.
        let mut one_blank = HeaderMap::new();
        one_blank.insert(header::ORIGIN, HeaderValue::from_static("https://app.example.com"));
        one_blank.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static(""));
        assert!(preflight(&one_blank).is_none());

        // Two blank/whitespace headers -> also not a preflight (never 400).
        let mut two_blank = HeaderMap::new();
        two_blank.insert(header::ORIGIN, HeaderValue::from_static("https://app.example.com"));
        two_blank.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static(""));
        two_blank.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("   "));
        assert!(preflight(&two_blank).is_none());

        // Blank header followed by a valid method -> treated consistently as that method.
        let mut blank_then_post = HeaderMap::new();
        blank_then_post.insert(header::ORIGIN, HeaderValue::from_static("http://[::1]:8080"));
        blank_then_post.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("  "));
        blank_then_post.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
        let res = preflight(&blank_then_post).expect("blank + POST succeeds");
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "http://[::1]:8080");

        // Identical non-empty methods succeed; genuinely different methods with Origin return 400.
        let mut dup_same = HeaderMap::new();
        dup_same.insert(header::ORIGIN, HeaderValue::from_static("https://app.example.com"));
        dup_same.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
        dup_same.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static(" POST "));
        assert_eq!(preflight(&dup_same).unwrap().status(), StatusCode::NO_CONTENT);

        let mut dup_diff = HeaderMap::new();
        dup_diff.insert(header::ORIGIN, HeaderValue::from_static("https://app.example.com"));
        dup_diff.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
        dup_diff.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("GET"));
        assert_eq!(preflight(&dup_diff).unwrap().status(), StatusCode::BAD_REQUEST);

        // Conflicting methods without Origin are still ignored as non-preflight.
        let mut dup_no_origin = HeaderMap::new();
        dup_no_origin.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
        dup_no_origin.append(header::ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("GET"));
        assert!(preflight(&dup_no_origin).is_none());
    }

    #[test]
    fn normalize_allowed_host_validates_hostnames_ipv4_and_ipv6() {
        assert_eq!(normalize_allowed_host("Sidewinder").unwrap(), "sidewinder");
        assert_eq!(normalize_allowed_host("routing.example.com").unwrap(), "routing.example.com");
        assert_eq!(normalize_allowed_host("192.168.1.20").unwrap(), "192.168.1.20");
        assert_eq!(normalize_allowed_host("fd00::1").unwrap(), "[fd00::1]");
        assert_eq!(normalize_allowed_host("[FD00::1]").unwrap(), "[fd00::1]");
        assert_eq!(normalize_allowed_host("::1").unwrap(), "[::1]");
        for bad in [
            "",
            "0.0.0.0",
            "::",
            "[::]",
            "*",
            "http://sidewinder",
            "sidewinder:8780",
            "sidewinder/v1",
            "bad host",
        ] {
            assert!(normalize_allowed_host(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
