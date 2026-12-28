//! `sidewinder build-region`: download a regional OpenStreetMap `.osm.pbf`
//! extract from Geofabrik (or a validated HTTPS URL), optionally fetch
//! Copernicus elevation tiles, and run `build`, `areas`, `hierarchy`, and
//! `extract-places` in process.

use super::{areas, build, extract_places, fetch_dem, hierarchy};
use anyhow::{Context, Result, bail, ensure};
use sidewinder_core::{cost, graph};
use sidewinder_osm::pbf::Pbf;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GEOFABRIK_BASE: &str = "https://download.geofabrik.de";
const MAX_REDIRECTS: usize = 5;
const MAX_REGION_NAME_LEN: usize = 80;
const DEFAULT_PROFILES: &[&str] = &["safer", "direct", "explore", "walk-chill", "walk-direct", "car"];

#[derive(clap::Args)]
pub struct Args {
    /// Region slug (e.g. `missouri`, `netherlands`, `rhode-island`, `monaco`,
    /// `north-america/us/missouri`) or an HTTPS `.osm.pbf` URL.
    #[arg(value_name = "REGION")]
    pub region: String,
    /// Output directory for the downloaded extract, graph, and sidecars.
    #[arg(long, default_value = "maps")]
    pub out: PathBuf,
    /// Download Copernicus DEM elevation tiles and build with elevation.
    #[arg(long)]
    pub dem: bool,
    /// Shared Copernicus DEM tile cache directory (defaults to `<out>/dem`; implies `--dem`).
    #[arg(long)]
    pub dem_dir: Option<PathBuf>,
    /// Built-in profiles to customize in the contraction hierarchy, comma-separated.
    #[arg(
        long,
        value_delimiter = ',',
        default_values_t = DEFAULT_PROFILES.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
    )]
    pub profiles: Vec<String>,
    /// Binary graph format version (`4` = SWMAP004 default, `5` = SWMAP005 hot/cold layout).
    #[arg(long, default_value_t = graph::FORMAT, value_parser = clap::value_parser!(u32).range(4..=5))]
    pub format: u32,
    /// Skip extracting OSM places GeoJSON for `serve --place-list`.
    #[arg(long)]
    pub no_places: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegionSource {
    pub name: String,
    pub url: String,
}

/// Curated Geofabrik short-slug mapping (US states, major countries, continents).
const GEOFABRIK_SLUGS: &[(&str, &str)] = &[
    // Continents
    ("africa", "africa"),
    ("antarctica", "antarctica"),
    ("asia", "asia"),
    ("australia-oceania", "australia-oceania"),
    ("central-america", "central-america"),
    ("europe", "europe"),
    ("north-america", "north-america"),
    ("south-america", "south-america"),
    // US states + DC + Puerto Rico
    ("alabama", "north-america/us/alabama"),
    ("alaska", "north-america/us/alaska"),
    ("arizona", "north-america/us/arizona"),
    ("arkansas", "north-america/us/arkansas"),
    ("california", "north-america/us/california"),
    ("colorado", "north-america/us/colorado"),
    ("connecticut", "north-america/us/connecticut"),
    ("delaware", "north-america/us/delaware"),
    ("dc", "north-america/us/district-of-columbia"),
    ("district-of-columbia", "north-america/us/district-of-columbia"),
    ("florida", "north-america/us/florida"),
    ("georgia", "north-america/us/georgia"),
    ("hawaii", "north-america/us/hawaii"),
    ("idaho", "north-america/us/idaho"),
    ("illinois", "north-america/us/illinois"),
    ("indiana", "north-america/us/indiana"),
    ("iowa", "north-america/us/iowa"),
    ("kansas", "north-america/us/kansas"),
    ("kentucky", "north-america/us/kentucky"),
    ("louisiana", "north-america/us/louisiana"),
    ("maine", "north-america/us/maine"),
    ("maryland", "north-america/us/maryland"),
    ("massachusetts", "north-america/us/massachusetts"),
    ("michigan", "north-america/us/michigan"),
    ("minnesota", "north-america/us/minnesota"),
    ("mississippi", "north-america/us/mississippi"),
    ("missouri", "north-america/us/missouri"),
    ("montana", "north-america/us/montana"),
    ("nebraska", "north-america/us/nebraska"),
    ("nevada", "north-america/us/nevada"),
    ("new-hampshire", "north-america/us/new-hampshire"),
    ("new-jersey", "north-america/us/new-jersey"),
    ("new-mexico", "north-america/us/new-mexico"),
    ("new-york", "north-america/us/new-york"),
    ("north-carolina", "north-america/us/north-carolina"),
    ("north-dakota", "north-america/us/north-dakota"),
    ("ohio", "north-america/us/ohio"),
    ("oklahoma", "north-america/us/oklahoma"),
    ("oregon", "north-america/us/oregon"),
    ("pennsylvania", "north-america/us/pennsylvania"),
    ("puerto-rico", "north-america/us/puerto-rico"),
    ("rhode-island", "north-america/us/rhode-island"),
    ("south-carolina", "north-america/us/south-carolina"),
    ("south-dakota", "north-america/us/south-dakota"),
    ("tennessee", "north-america/us/tennessee"),
    ("texas", "north-america/us/texas"),
    ("utah", "north-america/us/utah"),
    ("vermont", "north-america/us/vermont"),
    ("virginia", "north-america/us/virginia"),
    ("washington", "north-america/us/washington"),
    ("west-virginia", "north-america/us/west-virginia"),
    ("wisconsin", "north-america/us/wisconsin"),
    ("wyoming", "north-america/us/wyoming"),
    // Popular countries & microstates
    ("andorra", "europe/andorra"),
    ("argentina", "south-america/argentina"),
    ("australia", "australia-oceania/australia"),
    ("austria", "europe/austria"),
    ("belgium", "europe/belgium"),
    ("brazil", "south-america/brazil"),
    ("canada", "north-america/canada"),
    ("chile", "south-america/chile"),
    ("colombia", "south-america/colombia"),
    ("croatia", "europe/croatia"),
    ("czech-republic", "europe/czech-republic"),
    ("denmark", "europe/denmark"),
    ("estonia", "europe/estonia"),
    ("finland", "europe/finland"),
    ("france", "europe/france"),
    ("germany", "europe/germany"),
    ("great-britain", "europe/great-britain"),
    ("greece", "europe/greece"),
    ("hungary", "europe/hungary"),
    ("iceland", "europe/iceland"),
    ("ireland", "europe/ireland-and-northern-ireland"),
    ("ireland-and-northern-ireland", "europe/ireland-and-northern-ireland"),
    ("israel-and-palestine", "asia/israel-and-palestine"),
    ("italy", "europe/italy"),
    ("japan", "asia/japan"),
    ("latvia", "europe/latvia"),
    ("liechtenstein", "europe/liechtenstein"),
    ("lithuania", "europe/lithuania"),
    ("luxembourg", "europe/luxembourg"),
    ("malta", "europe/malta"),
    ("mexico", "north-america/mexico"),
    ("monaco", "europe/monaco"),
    ("netherlands", "europe/netherlands"),
    ("new-zealand", "australia-oceania/new-zealand"),
    ("norway", "europe/norway"),
    ("poland", "europe/poland"),
    ("portugal", "europe/portugal"),
    ("romania", "europe/romania"),
    ("singapore", "asia/malaysia-singapore-brunei"),
    ("slovakia", "europe/slovakia"),
    ("slovenia", "europe/slovenia"),
    ("south-africa", "africa/south-africa"),
    ("south-korea", "asia/south-korea"),
    ("spain", "europe/spain"),
    ("sweden", "europe/sweden"),
    ("switzerland", "europe/switzerland"),
    ("taiwan", "asia/taiwan"),
    ("uk", "europe/great-britain"),
    ("united-kingdom", "europe/great-britain"),
    ("us", "north-america/us"),
    ("usa", "north-america/us"),
];

fn is_valid_slug_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= MAX_REGION_NAME_LEN
        && seg.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && !seg.starts_with('-')
        && !seg.ends_with('-')
}

/// Validates every requested `--profiles` entry up front against the engine's
/// built-in profile definitions before any download begins.
pub(crate) fn validate_profiles(profiles: &[String]) -> Result<()> {
    ensure!(!profiles.is_empty(), "--profiles requires at least one profile name");
    for name in profiles {
        if let Some((base, influence)) = name.split_once("-at-") {
            let v: f32 = influence
                .parse()
                .with_context(|| format!("invalid profile {name:?}: expected a positive number after -at-"))?;
            ensure!(v.is_finite() && v > 0.0, "invalid profile {name:?}: influence must be > 0");
            cost::Params::builtin(base, None).with_context(|| format!("unknown profile {name:?}"))?;
        } else {
            cost::Params::builtin(name, None).with_context(|| format!("unknown profile {name:?}"))?;
        }
    }
    Ok(())
}

pub(crate) fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

pub(crate) fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 "this network"
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || a >= 240 // 240.0.0.0/4 reserved
}

pub(crate) fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let segs = ip.segments();
    // IPv4-compatible IPv6 (deprecated `::a.b.c.d`): check embedded IPv4 too.
    if segs[0..6] == [0; 6] {
        let embedded = Ipv4Addr::new((segs[6] >> 8) as u8, (segs[6] & 0xff) as u8, (segs[7] >> 8) as u8, (segs[7] & 0xff) as u8);
        if is_disallowed_ipv4(embedded) {
            return true;
        }
    }
    // NAT64 well-known prefix `64:ff9b::/96` and local-use `64:ff9b:1::/48`.
    if segs[0] == 0x0064 && segs[1] == 0xff9b && (segs[2..6] == [0; 4] || segs[2] == 0x0001) {
        return true;
    }
    let seg0 = segs[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (seg0 & 0xffc0) == 0xfec0 // fec0::/10 deprecated site-local
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 documentation
}

/// DNS resolver wrapper that rejects any resolved private, loopback, or
/// reserved IP address to prevent SSRF via hostnames, short/octal/hex IPv4
/// forms, redirect chains, and DNS rebinding.
#[derive(Debug, Default)]
struct SafeResolver(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for SafeResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = self.0.resolve(uri, config, timeout)?;
        for addr in &addrs {
            if is_disallowed_ip(addr.ip()) {
                return Err(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing resolved disallowed IP address {}", addr.ip()),
                )));
            }
        }
        Ok(addrs)
    }
}

fn is_numeric_or_hex_label(label: &str) -> bool {
    label.bytes().all(|b| b.is_ascii_digit())
        || label
            .strip_prefix("0x")
            .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_https_url_host_and_path(url: &str) -> Result<(&str, &str)> {
    ensure!(
        url.is_ascii() && !url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "URL contains invalid whitespace or control characters"
    );
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| anyhow::anyhow!("only https:// URLs are allowed (got {url})"))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => bail!("URL must include a path: {url}"),
    };
    ensure!(!authority.is_empty(), "URL is missing a host: {url}");
    ensure!(!authority.contains('@'), "URL must not embed credentials: {url}");

    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            bail!("malformed IPv6 host in URL: {url}");
        };
        if let Some(port) = tail.strip_prefix(':') {
            ensure!(
                !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0),
                "invalid port in URL: {url}"
            );
        } else {
            ensure!(tail.is_empty(), "malformed host authority in URL: {url}");
        }
        ipv6
    } else {
        match authority.split_once(':') {
            Some((h, port)) => {
                ensure!(
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0),
                    "invalid port in URL: {url}"
                );
                h
            }
            None => authority,
        }
    };

    let lower_host = host.to_ascii_lowercase();
    ensure!(
        !lower_host.is_empty() && lower_host != "localhost" && !lower_host.ends_with(".localhost") && !lower_host.ends_with(".local"),
        "refusing local host in URL: {url}"
    );
    if let Ok(ip) = lower_host.parse::<IpAddr>() {
        ensure!(!is_disallowed_ip(ip), "refusing private or reserved IP in URL: {url}");
    } else {
        let labels: Vec<&str> = lower_host.split('.').collect();
        let valid_labels = labels.len() >= 2
            && lower_host.len() <= 253
            && labels.iter().all(|lbl| {
                !lbl.is_empty()
                    && lbl.len() <= 63
                    && !lbl.starts_with('-')
                    && !lbl.ends_with('-')
                    && lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        ensure!(valid_labels, "invalid hostname in URL: {url}");
        let tld = labels.last().copied().unwrap_or("");
        ensure!(
            !is_numeric_or_hex_label(tld) && tld.bytes().any(|b| b.is_ascii_alphabetic()),
            "refusing numeric or hex TLD host in URL: {url}"
        );
    }

    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    ensure!(!path.split('/').any(|seg| seg == ".."), "URL path must not contain `..`: {url}");
    Ok((host, path))
}

/// Validate a user-provided `.osm.pbf` HTTPS URL (rejects non-HTTPS, credentials,
/// local/private hosts, path traversal, and non-`.osm.pbf` targets).
pub(crate) fn validate_https_pbf_url(url: &str) -> Result<String> {
    let (_host, path) = parse_https_url_host_and_path(url)?;
    let lower_path = path.to_ascii_lowercase();
    ensure!(lower_path.ends_with(".osm.pbf"), "URL path must end with .osm.pbf (got {url})");
    let file_name = path.rsplit('/').next().unwrap_or("");
    let stem = file_name
        .strip_suffix(".osm.pbf")
        .or_else(|| file_name.strip_suffix(".OSM.PBF"))
        .unwrap_or(file_name);
    let stem = stem.strip_suffix("-latest").unwrap_or(stem);
    let clean: String = stem
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean
        .trim_matches('-')
        .chars()
        .take(MAX_REGION_NAME_LEN)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();
    ensure!(!clean.is_empty(), "could not derive region name from URL: {url}");
    Ok(clean)
}

/// Resolve a region slug, Geofabrik path, or HTTPS `.osm.pbf` URL into a
/// canonical `(name, url)` pair.
pub(crate) fn resolve_region_source(input: &str) -> Result<RegionSource> {
    let trimmed = input.trim();
    ensure!(!trimmed.is_empty(), "region name or URL cannot be empty");

    if trimmed.contains("://") {
        let name = validate_https_pbf_url(trimmed)?;
        return Ok(RegionSource {
            name,
            url: trimmed.to_string(),
        });
    }

    let lower = trimmed.to_ascii_lowercase();
    let normalized = lower.strip_suffix(".osm.pbf").unwrap_or(&lower);
    let normalized = normalized.strip_suffix("-latest").unwrap_or(normalized);
    ensure!(!normalized.is_empty(), "invalid region slug: {input:?}");

    if normalized.contains('/') {
        let segments: Vec<&str> = normalized.split('/').collect();
        ensure!(
            segments.len() >= 2 && segments.iter().all(|s| is_valid_slug_segment(s)),
            "invalid Geofabrik region path {input:?}: expected lowercase path segments like `north-america/us/missouri`"
        );
        let name = (*segments.last().expect("non-empty")).to_string();
        return Ok(RegionSource {
            name,
            url: format!("{GEOFABRIK_BASE}/{normalized}-latest.osm.pbf"),
        });
    }

    ensure!(
        is_valid_slug_segment(normalized),
        "invalid region slug {input:?}: use lowercase letters, digits, and hyphens, or a full https:// URL"
    );

    if let Some((_, geofabrik_path)) = GEOFABRIK_SLUGS.iter().find(|(k, _)| *k == normalized) {
        let name = geofabrik_path.rsplit('/').next().unwrap_or(normalized).to_string();
        return Ok(RegionSource {
            name,
            url: format!("{GEOFABRIK_BASE}/{geofabrik_path}-latest.osm.pbf"),
        });
    }

    bail!(
        "unknown short region slug {input:?}; pass a Geofabrik path like `north-america/us/missouri` or `europe/germany/berlin`, or a full https://...osm.pbf URL"
    );
}

pub(crate) fn resolve_redirect_url(current: &str, location: &str) -> Result<String> {
    let location = location.trim();
    if location.starts_with("https://") {
        parse_https_url_host_and_path(location)?;
        return Ok(location.to_string());
    }
    if location.starts_with("//") {
        let candidate = format!("https:{location}");
        parse_https_url_host_and_path(&candidate)?;
        return Ok(candidate);
    }
    if location.starts_with('/') {
        let rest = current.strip_prefix("https://").context("non-HTTPS current URL")?;
        let authority = rest.split('/').next().context("missing host")?;
        let candidate = format!("https://{authority}{location}");
        parse_https_url_host_and_path(&candidate)?;
        return Ok(candidate);
    }
    bail!("refusing unsafe redirect location: {location}")
}

/// Parses an HTTP `Content-Range: bytes <start>-<end>/<total|*>` header.
pub(crate) fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    let (unit, rest) = trimmed.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start: u64 = start_str.parse().ok()?;
    let end: u64 = end_str.parse().ok()?;
    if start > end || end == u64::MAX {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        let total: u64 = total_part.parse().ok()?;
        if end >= total {
            return None;
        }
        Some(total)
    };
    Some((start, end, total))
}

fn read_part_validator(meta_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(meta_path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !trimmed.bytes().any(|b| b.is_ascii_control())).then(|| trimmed.to_string())
}

fn write_part_validator(meta_path: &Path, response: &ureq::http::Response<ureq::Body>) {
    let validator = response
        .headers()
        .get("etag")
        .or_else(|| response.headers().get("last-modified"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b.is_ascii_control()));
    match validator {
        Some(val) => {
            let _ = fs::write(meta_path, format!("{val}\n"));
        }
        None => {
            let _ = fs::remove_file(meta_path);
        }
    }
}

fn validate_pbf_file(path: &Path) -> Result<()> {
    let pbf = Pbf::open(path).with_context(|| format!("validating downloaded PBF {}", path.display()))?;
    ensure!(!pbf.is_empty(), "downloaded PBF {} is empty", path.display());
    Ok(())
}

fn build_download_agent(enforce_safe_resolver: bool) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build();
    if enforce_safe_resolver {
        ureq::Agent::with_parts(config, ureq::unversioned::transport::DefaultConnector::default(), SafeResolver::default())
    } else {
        config.new_agent()
    }
}

/// Hard download cap for a single OSM PBF extract (150 GiB, well above a full planet extract).
const MAX_PBF_DOWNLOAD_BYTES: u64 = 150 * 1024 * 1024 * 1024;

fn download_pbf(url: &str, dest: &Path, enforce_https_redirects: bool) -> Result<()> {
    download_pbf_with_limit(url, dest, enforce_https_redirects, MAX_PBF_DOWNLOAD_BYTES)
}

fn download_pbf_with_limit(url: &str, dest: &Path, enforce_https_redirects: bool, max_bytes: u64) -> Result<()> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let file_name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("extract.osm.pbf");
    let part_path = parent.join(format!(".{file_name}.part"));
    let meta_path = parent.join(format!(".{file_name}.part.meta"));

    let agent = build_download_agent(enforce_https_redirects);

    let mut attempt_fresh = false;
    loop {
        let existing_len = if attempt_fresh {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            0
        } else {
            fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
        };
        let validator = if existing_len > 0 { read_part_validator(&meta_path) } else { None };

        let mut current_url = url.to_string();
        let mut response = None;
        for _ in 0..=MAX_REDIRECTS {
            let mut req = agent.get(&current_url).header("User-Agent", concat!("sidewinder/", env!("CARGO_PKG_VERSION")));
            if existing_len > 0 {
                req = req.header("Range", &format!("bytes={existing_len}-"));
                if let Some(val) = &validator {
                    req = req.header("If-Range", val);
                }
            }
            let res = req.call().with_context(|| format!("requesting {current_url}"))?;
            let status = res.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = res
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow::anyhow!("redirect {status} missing Location header from {current_url}"))?;
                current_url = if enforce_https_redirects {
                    resolve_redirect_url(&current_url, loc)?
                } else {
                    loc.to_string()
                };
                continue;
            }
            response = Some(res);
            break;
        }
        let response = response.ok_or_else(|| anyhow::anyhow!("too many redirects downloading {url}"))?;
        let status = response.status().as_u16();

        if status == 416 && existing_len > 0 && !attempt_fresh {
            attempt_fresh = true;
            continue;
        }
        ensure!(status == 200 || status == 206, "download failed with HTTP {status} for {current_url}");

        let content_len = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());

        let (resuming, expected_total) = if status == 206 {
            let valid_range = if existing_len > 0 {
                response
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .filter(|&(start, end, total)| {
                        let Some(range_len) = end.checked_sub(start).and_then(|d| d.checked_add(1)) else {
                            return false;
                        };
                        let Some(end_next) = end.checked_add(1) else {
                            return false;
                        };
                        let cl_ok = content_len.is_none_or(|cl| cl == range_len);
                        let total_ok = total.is_none_or(|t| end_next == t);
                        start == existing_len && cl_ok && total_ok
                    })
            } else {
                None
            };
            let Some((start, end, total)) = valid_range else {
                if !attempt_fresh {
                    eprintln!("warning: inconsistent 206 Content-Range response; restarting download from scratch");
                    attempt_fresh = true;
                    continue;
                }
                bail!("unexpected or invalid HTTP 206 Content-Range response from {current_url}");
            };
            (
                true,
                total.or_else(|| end.checked_add(1)).or_else(|| content_len.and_then(|n| start.checked_add(n))),
            )
        } else {
            write_part_validator(&meta_path, &response);
            (false, content_len)
        };
        if let Some(total) = expected_total
            && total > max_bytes
        {
            bail!("extract size {total} bytes exceeds maximum download limit of {max_bytes} bytes");
        }

        let mut file = if resuming {
            eprintln!("resuming download at {:.1} MB: {}", existing_len as f64 / 1e6, current_url);
            OpenOptions::new().create(true).append(true).open(&part_path)
        } else {
            eprintln!("downloading {}", current_url);
            OpenOptions::new().create(true).write(true).truncate(true).open(&part_path)
        }
        .with_context(|| format!("opening {}", part_path.display()))?;

        let mut reader = response.into_body().into_reader();
        let mut buf = vec![0u8; 256 * 1024];
        let mut written: u64 = if resuming { existing_len } else { 0 };
        let started = Instant::now();
        let mut last_log = Instant::now();

        loop {
            let n = reader.read(&mut buf).with_context(|| format!("reading response from {current_url}"))?;
            if n == 0 {
                break;
            }
            let next_written = written
                .checked_add(n as u64)
                .ok_or_else(|| anyhow::anyhow!("download size overflowed while reading {current_url}"))?;
            if let Some(total) = expected_total
                && next_written > total
            {
                drop(file);
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
                bail!("download exceeded expected {total} bytes from {current_url}");
            }
            if next_written > max_bytes {
                drop(file);
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
                bail!("download exceeded maximum size limit of {max_bytes} bytes from {current_url}");
            }
            file.write_all(&buf[..n]).with_context(|| format!("writing {}", part_path.display()))?;
            written = next_written;
            if last_log.elapsed() >= Duration::from_secs(1) {
                let mb = written as f64 / 1e6;
                let secs = started.elapsed().as_secs_f64().max(0.001);
                let rate = ((written.saturating_sub(if resuming { existing_len } else { 0 })) as f64 / 1e6) / secs;
                match expected_total {
                    Some(total) if total > 0 => {
                        let pct = (written as f64 / total as f64) * 100.0;
                        eprintln!("  {mb:.1} / {:.1} MB ({pct:.0}%, {rate:.1} MB/s)", total as f64 / 1e6);
                    }
                    _ => eprintln!("  {mb:.1} MB ({rate:.1} MB/s)"),
                }
                last_log = Instant::now();
            }
        }
        file.flush()?;
        drop(file);

        if let Some(total) = expected_total {
            ensure!(
                written == total,
                "truncated download: expected {total} bytes, got {written} bytes (re-run to resume)"
            );
        }
        if let Err(err) = validate_pbf_file(&part_path) {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            if resuming && !attempt_fresh {
                eprintln!("warning: resumed extract failed validation ({err:#}); restarting download from scratch");
                attempt_fresh = true;
                continue;
            }
            return Err(err);
        }
        fs::rename(&part_path, dest).with_context(|| format!("renaming {} to {}", part_path.display(), dest.display()))?;
        let _ = fs::remove_file(&meta_path);
        eprintln!(
            "downloaded {:.1} MB in {:.1}s -> {}",
            written as f64 / 1e6,
            started.elapsed().as_secs_f64(),
            dest.display()
        );
        return Ok(());
    }
}

pub fn run(args: Args) -> Result<()> {
    let source = resolve_region_source(&args.region)?;
    validate_profiles(&args.profiles)?;
    let use_dem = args.dem || args.dem_dir.is_some();
    let out_dir = args.out;
    fs::create_dir_all(&out_dir).with_context(|| format!("creating output directory {}", out_dir.display()))?;

    let pbf_path = out_dir.join(format!("{}-latest.osm.pbf", source.name));
    let graph_path = out_dir.join(format!("{}.swmap", source.name));
    let order_path = out_dir.join(format!("{}.order", source.name));
    let places_path = out_dir.join(format!("{}.places.geojson", source.name));
    let dem_dir = args.dem_dir.unwrap_or_else(|| out_dir.join("dem"));

    let total_steps = 4 + usize::from(use_dem) + usize::from(!args.no_places);
    let mut step = 1usize;

    if pbf_path.exists() && validate_pbf_file(&pbf_path).is_ok() {
        eprintln!("==> [{step}/{total_steps}] Reusing existing extract {}", pbf_path.display());
    } else {
        eprintln!("==> [{step}/{total_steps}] Downloading {} ({})", source.name, source.url);
        download_pbf(&source.url, &pbf_path, true)?;
    }
    step += 1;

    if use_dem {
        eprintln!("==> [{step}/{total_steps}] Fetching Copernicus DEM tiles into {}", dem_dir.display());
        fetch_dem::run(fetch_dem::Args {
            bbox: None,
            pbf: Some(pbf_path.clone()),
            graph: None,
            cells: None,
            out: dem_dir.clone(),
            resolution: 30,
            glo30_min: None,
            jobs: 8,
            no_fallback: false,
            dry_run: false,
        })?;
        step += 1;
    }

    eprintln!("==> [{step}/{total_steps}] Building graph {}", graph_path.display());
    build::run(build::Args {
        pbf: pbf_path.clone(),
        dem: use_dem.then_some(dem_dir),
        region: Some(source.name.clone()),
        area: None,
        within: Vec::new(),
        default_speeds: None,
        format: args.format,
        out: graph_path.clone(),
    })?;
    step += 1;

    eprintln!("==> [{step}/{total_steps}] Computing walk and Explore areas");
    areas::run(areas::Args {
        graph: graph_path.clone(),
        pbf: pbf_path.clone(),
        places: None,
    })?;
    step += 1;

    eprintln!("==> [{step}/{total_steps}] Building contraction hierarchy ({})", args.profiles.join(","));
    hierarchy::build::run_quiet(hierarchy::build::Args {
        graph: graph_path.clone(),
        out: None,
        dry_run: false,
        no_down: false,
        customize: args.profiles,
        turn_tables: Vec::new(),
        tt_format: 1,
        tt_hot_min: sidewinder_core::hierarchy::turn_table::DEFAULT_HOT_MIN,
        distance: false,
        distance_scope: None,
        perfect_prune_tt: true,
        from_hier: None,
        prune_dominated: false,
        leaf: 256,
        balance: 0.25,
        threads: None,
        order_file: Some(order_path),
        fresh_order: false,
        order_rules: sidewinder_core::hierarchy::reuse::Rules {
            max_age_days: 7.0,
            max_new_share: 0.02,
            tolerance: 0.05,
        },
        expanded: false,
        lift: "stretch".to_string(),
        collapse: false,
        within: None,
    })?;
    step += 1;

    if !args.no_places {
        eprintln!("==> [{step}/{total_steps}] Extracting OSM places to {}", places_path.display());
        extract_places::run(extract_places::Args {
            pbf: pbf_path,
            out: places_path.clone(),
            region: Some(source.name),
            bbox: None,
            min_quality: None,
        })?;
    }

    println!();
    println!("Ready. Start the local server and interactive viewer with:");
    if args.no_places {
        println!("  sidewinder serve {} --explore", graph_path.display());
    } else {
        println!("  sidewinder serve {} --place-list {} --explore", graph_path.display(), places_path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sidewinder-build-region-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_http_headers(reader: &mut BufReader<std::net::TcpStream>) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        let mut first = true;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if first {
                first = false;
                continue;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        headers
    }

    #[test]
    fn resolves_short_slugs_paths_and_https_urls() {
        let mo = resolve_region_source("missouri").unwrap();
        assert_eq!(mo.name, "missouri");
        assert_eq!(mo.url, "https://download.geofabrik.de/north-america/us/missouri-latest.osm.pbf");

        let nl = resolve_region_source("Netherlands").unwrap();
        assert_eq!(nl.name, "netherlands");
        assert_eq!(nl.url, "https://download.geofabrik.de/europe/netherlands-latest.osm.pbf");

        let ri = resolve_region_source("rhode-island").unwrap();
        assert_eq!(ri.name, "rhode-island");
        assert_eq!(ri.url, "https://download.geofabrik.de/north-america/us/rhode-island-latest.osm.pbf");

        let mc = resolve_region_source("monaco").unwrap();
        assert_eq!(mc.name, "monaco");
        assert_eq!(mc.url, "https://download.geofabrik.de/europe/monaco-latest.osm.pbf");

        let path_slug = resolve_region_source("europe/germany/berlin").unwrap();
        assert_eq!(path_slug.name, "berlin");
        assert_eq!(path_slug.url, "https://download.geofabrik.de/europe/germany/berlin-latest.osm.pbf");

        let full = resolve_region_source("https://download.geofabrik.de/europe/monaco-latest.osm.pbf").unwrap();
        assert_eq!(full.name, "monaco");
        assert_eq!(full.url, "https://download.geofabrik.de/europe/monaco-latest.osm.pbf");
    }

    #[test]
    fn rejects_unsafe_urls_expanded_ip_ranges_and_numeric_tlds() {
        for bad in [
            "http://download.geofabrik.de/europe/monaco-latest.osm.pbf",
            "file:///etc/passwd.osm.pbf",
            "ftp://download.geofabrik.de/europe/monaco-latest.osm.pbf",
            "https://localhost/monaco-latest.osm.pbf",
            "https://127.0.0.1/monaco-latest.osm.pbf",
            "https://127.1/monaco-latest.osm.pbf",
            "https://0177.0.0.1/monaco-latest.osm.pbf",
            "https://0x7f.0.0.1/monaco-latest.osm.pbf",
            "https://example.0x1/monaco-latest.osm.pbf",
            "https://10.0.0.1/monaco-latest.osm.pbf",
            "https://192.168.1.10/monaco-latest.osm.pbf",
            "https://169.254.169.254/latest.osm.pbf",
            "https://192.0.0.1/monaco-latest.osm.pbf",
            "https://192.0.2.1/monaco-latest.osm.pbf",
            "https://198.18.0.1/monaco-latest.osm.pbf",
            "https://240.0.0.1/monaco-latest.osm.pbf",
            "https://[::1]/monaco-latest.osm.pbf",
            "https://[::127.0.0.1]/monaco-latest.osm.pbf",
            "https://[64:ff9b::127.0.0.1]/monaco-latest.osm.pbf",
            "https://[fec0::1]/monaco-latest.osm.pbf",
            "https://[2001:db8::1]/monaco-latest.osm.pbf",
            "https://user:pass@download.geofabrik.de/europe/monaco-latest.osm.pbf",
            "https://download.geofabrik.de/europe/../../etc/passwd.osm.pbf",
            "https://download.geofabrik.de/europe/monaco.zip",
            "../monaco",
            "europe/../monaco",
            "not-a-known-slug",
        ] {
            assert!(resolve_region_source(bad).is_err(), "should reject {bad}");
        }

        // Direct IP range unit assertions
        for ip in [
            "192.0.0.1",
            "192.0.2.55",
            "198.51.100.1",
            "203.0.113.9",
            "198.18.0.1",
            "198.19.255.254",
            "240.0.0.1",
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::1.2.3.4",
            "64:ff9b:1::1",
            "fec0::1",
            "2001:db8::1",
        ] {
            assert!(is_disallowed_ip(ip.parse().unwrap()), "should disallow {ip}");
        }
        assert!(!is_disallowed_ip("93.184.216.34".parse().unwrap()));
        assert!(!is_disallowed_ip("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()));
    }

    #[test]
    fn safe_resolver_blocks_loopback_and_localhost_resolutions() {
        use ureq::unversioned::resolver::Resolver;
        let resolver = SafeResolver::default();
        let cfg = ureq::config::Config::default();
        let timeout = ureq::unversioned::transport::NextTimeout::default();
        for uri_str in ["https://127.0.0.1:443/a.osm.pbf", "https://localhost:443/a.osm.pbf"] {
            let uri: ureq::http::Uri = uri_str.parse().unwrap();
            let err = resolver.resolve(&uri, &cfg, timeout).unwrap_err();
            assert!(
                err.to_string().contains("disallowed IP"),
                "expected SafeResolver refusal for {uri_str}, got: {err}"
            );
        }
    }

    #[test]
    fn redirect_url_handles_protocol_relative_and_caps_region_filename_length() {
        assert_eq!(
            resolve_redirect_url(
                "https://download.geofabrik.de/europe/monaco-latest.osm.pbf",
                "//cdn.example.com/osm/monaco-latest.osm.pbf"
            )
            .unwrap(),
            "https://cdn.example.com/osm/monaco-latest.osm.pbf"
        );
        assert!(resolve_redirect_url("https://download.geofabrik.de/a.osm.pbf", "//127.0.0.1/evil.osm.pbf").is_err());
        assert!(resolve_redirect_url("https://download.geofabrik.de/a.osm.pbf", "//localhost/evil.osm.pbf").is_err());

        let long_stem = "a".repeat(140);
        let url = format!("https://download.geofabrik.de/europe/{long_stem}-latest.osm.pbf");
        let derived = validate_https_pbf_url(&url).unwrap();
        assert_eq!(derived.len(), MAX_REGION_NAME_LEN);
    }

    #[test]
    fn cli_profiles_flag_is_not_greedy_and_validates_upfront() {
        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::Args,
        }
        let parsed = Wrapper::try_parse_from(["build-region", "--profiles", "safer,direct", "missouri"])
            .expect("--profiles must not swallow positional REGION")
            .args;
        assert_eq!(parsed.region, "missouri");
        assert_eq!(parsed.profiles, vec!["safer", "direct"]);
        validate_profiles(&parsed.profiles).unwrap();
        validate_profiles(&["safer-at-1600".to_string()]).unwrap();
        assert!(validate_profiles(&["not-a-real-profile".to_string()]).is_err());
    }

    #[test]
    fn resumable_download_verifies_content_range_and_sends_if_range() {
        let dir = unique_tmp_dir("resume");
        let pbf_bytes = include_bytes!("../../../../tests/fixtures/lanes.osm.pbf").to_vec();
        let split = pbf_bytes.len() / 2;

        let dest = dir.join("lanes-latest.osm.pbf");
        let part = dir.join(".lanes-latest.osm.pbf.part");
        let meta = dir.join(".lanes-latest.osm.pbf.part.meta");
        fs::write(&part, &pbf_bytes[..split]).unwrap();
        fs::write(&meta, "\"v1-etag\"\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = pbf_bytes.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let headers = read_http_headers(&mut reader);
            assert_eq!(headers.get("if-range").map(String::as_str), Some("\"v1-etag\""));
            let range_start: usize = headers["range"]
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .unwrap()
                .0
                .parse()
                .unwrap();
            let slice = &payload[range_start..];
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                slice.len(),
                range_start,
                payload.len() - 1,
                payload.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(slice).unwrap();
            stream.flush().unwrap();
        });

        let url = format!("http://{addr}/lanes-latest.osm.pbf");
        download_pbf(&url, &dest, false).expect("resumed download");
        server.join().unwrap();

        assert!(dest.exists());
        assert!(!part.exists());
        assert!(!meta.exists());
        assert_eq!(fs::read(&dest).unwrap(), pbf_bytes);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_content_range_and_corrupt_resume_restart_fresh_and_clean_up() {
        // Case 1: Bad Content-Range triggers fresh retry
        let dir = unique_tmp_dir("bad-range");
        let pbf_bytes = include_bytes!("../../../../tests/fixtures/lanes.osm.pbf").to_vec();
        let split = pbf_bytes.len() / 2;
        let dest = dir.join("lanes-latest.osm.pbf");
        let part = dir.join(".lanes-latest.osm.pbf.part");
        fs::write(&part, &pbf_bytes[..split]).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = pbf_bytes.clone();
        let server = std::thread::spawn(move || {
            // Request 1: return 206 with mismatched start offset
            let (mut s1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let _ = read_http_headers(&mut r1);
            let bad = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{}/{}\r\nConnection: close\r\n\r\n",
                payload.len(),
                payload.len() - 1,
                payload.len()
            );
            s1.write_all(bad.as_bytes()).unwrap();
            s1.write_all(&payload).unwrap();
            drop(s1);

            // Request 2: fresh request without Range header -> 200 OK
            let (mut s2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            let h2 = read_http_headers(&mut r2);
            assert!(!h2.contains_key("range"), "fresh retry should omit Range");
            let ok = format!(
                "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            s2.write_all(ok.as_bytes()).unwrap();
            s2.write_all(&payload).unwrap();
        });

        download_pbf(&format!("http://{addr}/lanes-latest.osm.pbf"), &dest, false).expect("recovered fresh");
        server.join().unwrap();
        assert_eq!(fs::read(&dest).unwrap(), pbf_bytes);
        let _ = fs::remove_dir_all(&dir);

        // Case 2: Corrupt partial file fails PBF validation, gets removed, and succeeds on fresh retry
        let dir2 = unique_tmp_dir("corrupt-resume");
        let dest2 = dir2.join("lanes-latest.osm.pbf");
        let part2 = dir2.join(".lanes-latest.osm.pbf.part");
        fs::write(&part2, vec![0xde; split]).unwrap();

        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let payload2 = pbf_bytes.clone();
        let server2 = std::thread::spawn(move || {
            // Request 1: resume appends valid tail to corrupt head -> fails PBF validation
            let (mut s1, _) = listener2.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let _ = read_http_headers(&mut r1);
            let tail = &payload2[split..];
            let res1 = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                tail.len(),
                split,
                payload2.len() - 1,
                payload2.len()
            );
            s1.write_all(res1.as_bytes()).unwrap();
            s1.write_all(tail).unwrap();
            drop(s1);

            // Request 2: fresh retry returns full valid PBF
            let (mut s2, _) = listener2.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            let h2 = read_http_headers(&mut r2);
            assert!(!h2.contains_key("range"));
            let res2 = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload2.len());
            s2.write_all(res2.as_bytes()).unwrap();
            s2.write_all(&payload2).unwrap();
        });

        download_pbf(&format!("http://{addr2}/lanes-latest.osm.pbf"), &dest2, false).expect("recovered from corrupt part");
        server2.join().unwrap();
        assert_eq!(fs::read(&dest2).unwrap(), pbf_bytes);
        assert!(!part2.exists());
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn content_range_rejects_u64_max_and_download_aborts_on_size_cap() {
        assert_eq!(parse_content_range("bytes 0-18446744073709551615/*"), None);
        assert_eq!(parse_content_range("bytes 10-18446744073709551615/*"), None);
        assert_eq!(parse_content_range("bytes 10-19/20"), Some((10, 19, Some(20))));

        // Chunked response exceeding `max_bytes` aborts early and cleans up `.part`.
        let dir = unique_tmp_dir("over-limit");
        let dest = dir.join("huge.osm.pbf");
        let part = dir.join(".huge.osm.pbf.part");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = read_http_headers(&mut reader);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            let chunk = vec![b'A'; 4096];
            for _ in 0..8 {
                let hdr = format!("{:x}\r\n", chunk.len());
                if stream.write_all(hdr.as_bytes()).is_err() || stream.write_all(&chunk).is_err() || stream.write_all(b"\r\n").is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        });

        let err = download_pbf_with_limit(&format!("http://{addr}/huge.osm.pbf"), &dest, false, 8192).unwrap_err();
        let _ = server.join();
        assert!(format!("{err:#}").contains("exceeded maximum size limit"), "{err:#}");
        assert!(!dest.exists());
        assert!(!part.exists(), "part file must be removed when size limit is exceeded");
        let _ = fs::remove_dir_all(&dir);
    }
}
