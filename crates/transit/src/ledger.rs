//! The feed ledger (`feeds.json`): each feed's address,
//! licence, credit, bike rules and fixes (docs/TRANSIT.md, "The feed ledger").

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Ledger {
    pub feeds: Vec<Entry>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub notice: Option<String>,
    pub region: String,
    /// Deployment region; the pilot keeps using `region`.
    #[serde(default)]
    pub server_region: Option<String>,
    /// Deployment opt-in, independent of the pilot licence override.
    #[serde(default)]
    pub serve: bool,
    /// Absent: every client; internal: environment and clients.json keys only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<Clients>,
    #[serde(default)]
    pub catalog: serde_json::Value,
    pub url: String,
    /// A dated switch to the next timetable year's address: the daily job
    /// fetches `url` before `next.from` (UTC) and `next.url` on and after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Next>,
    /// Where the daily job finds the feed's key and how it sends it; never a key.
    #[serde(default)]
    pub key: Option<Key>,
    /// Ask for a gzip transfer (Trafiklab refuses anything else); the job decodes it.
    #[serde(default)]
    pub gzip: bool,
    pub licence: Licence,
    #[serde(default)]
    pub exclude_files: Vec<String>,
    /// Agencies left out (international trains a rider books ahead).
    #[serde(default)]
    pub exclude_agencies: Vec<String>,
    pub bikes: Bikes,
    #[serde(default)]
    pub names: Names,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub notes: String,
}

/// The address a feed moves to on a given day (Switzerland's timetable years).
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Next {
    pub url: String,
    /// The first UTC day the job fetches `url` from here, as YYYY-MM-DD.
    pub from: String,
}

/// Which clients a feed's licence allows. Unknown policies are refused.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Clients {
    Internal,
}

/// A keyed feed: the key is read from `transit-keys/<file>.txt` on the server
/// and sent as one header or one query parameter.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub file: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    /// Hosts besides the feed's own a redirect may go to, over https; none by default.
    #[serde(default)]
    pub redirect_hosts: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Licence {
    /// cc0, cc-by, odbl, public-domain, agency-terms, ...
    pub kind: String,
    pub url: String,
    /// yes, no or unknown: whether a client's use (a commercial app) is allowed.
    pub commercial: String,
    pub credit: String,
    pub checked: String,
    pub by: String,
    #[serde(default)]
    pub terms_sha256: Option<String>,
    /// Where the credit links, when the licence asks for a link (511.org).
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub notes: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Bikes {
    /// yes, no or unknown, where the feed says nothing and no rule matches.
    pub default: String,
    #[serde(default)]
    pub rules: Vec<BikeRule>,
    /// Where the rules were read, and when.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub checked: String,
}

/// One rule: on these modes (and agencies), these days and times, bikes are
/// (or aren't) allowed. The first rule that matches a ride decides.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct BikeRule {
    /// Modes: tram, metro, rail, bus, ferry, cable, funicular. Empty: all.
    #[serde(default)]
    pub modes: Vec<String>,
    /// GTFS agency ids. Empty: all.
    #[serde(default)]
    pub agencies: Vec<String>,
    /// Mo-Fr, Sa-Su, Mo-Su, or single days, comma-separated. Empty: every day.
    #[serde(default)]
    pub days: String,
    /// Local times, "07:00-09:00". Empty: all day.
    #[serde(default)]
    pub times: Vec<String>,
    /// Months the rule applies in, 1-12. Empty: all year.
    #[serde(default)]
    pub months: Vec<u8>,
    pub bikes: String,
    #[serde(default)]
    pub why: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct Names {
    /// Names in capitals are title-cased by a client's rules.
    #[serde(default)]
    pub title_case: bool,
}

impl Ledger {
    pub fn read(path: &Path) -> Result<Ledger> {
        let ledger: Ledger = serde_json::from_slice(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?)
            .with_context(|| format!("reading {}", path.display()))?;
        for f in &ledger.feeds {
            for v in [&f.bikes.default].into_iter().chain(f.bikes.rules.iter().map(|r| &r.bikes)) {
                if !matches!(v.as_str(), "yes" | "no" | "unknown") {
                    bail!("{}: bikes are yes, no or unknown, not {v}", f.id);
                }
            }
            if let Some(n) = &f.next {
                if !feed_url(&n.url) {
                    bail!("{}: next.url is an http(s) address without spaces or control characters", f.id);
                }
                if n.url == f.url {
                    bail!("{}: next.url is the same address as url", f.id);
                }
                let b = n.from.as_bytes();
                let shape = b.len() == 10
                    && b.iter()
                        .enumerate()
                        .all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
                if !shape || chrono::NaiveDate::parse_from_str(&n.from, "%Y-%m-%d").is_err() {
                    bail!("{}: next.from is a date, YYYY-MM-DD", f.id);
                }
            }
            if let Some(k) = &f.key {
                let name = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                if !name(&k.file) {
                    bail!("{}: key.file is a bare name of letters, digits, - and _", f.id);
                }
                let host = |h: &String| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
                if !k.redirect_hosts.iter().all(host) {
                    bail!("{}: key.redirect_hosts are bare host names", f.id);
                }
                match (&k.header, &k.query) {
                    (Some(n), None) | (None, Some(n)) if name(n) => {}
                    _ => bail!("{}: a key is sent as exactly one header or one query parameter", f.id),
                }
            }
            if let Some(link) = &f.licence.link
                && !credit_link(link)
            {
                bail!(
                    "{}: licence.link is an https URL of at most 200 characters, without credentials or spaces",
                    f.id
                );
            }
            if !matches!(f.licence.commercial.as_str(), "yes" | "no" | "unknown") {
                bail!("{}: licence.commercial is yes, no or unknown", f.id);
            }
            for r in &f.bikes.rules {
                crate::bikes::Rule::compile(r).with_context(|| format!("{}: a bike rule", f.id))?;
            }
        }
        Ok(ledger)
    }

    pub fn region(&self, region: &str) -> Vec<&Entry> {
        self.feeds.iter().filter(|f| f.region == region).collect()
    }
}

/// A feed address: http or https, a host, no whitespace or control characters.
fn feed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && url.chars().all(|c| c.is_ascii_graphic())
}

/// An absolute https URL a client may put behind a credit: a host, no
/// credentials, no whitespace or control characters, at most 200 characters.
pub fn credit_link(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    url.len() <= 200 && !host.is_empty() && !host.contains('@') && url.chars().all(|c| c.is_ascii_graphic())
}

impl Entry {
    /// Where a client links the credit: the licence's link, else its page when that's https.
    pub fn credit_url(&self) -> Option<&str> {
        self.licence.link.as_deref().or(Some(self.licence.url.as_str()).filter(|u| credit_link(u)))
    }

    /// Whether the feed may be served: a licence recorded as allowing a client's use.
    pub fn live(&self) -> bool {
        self.licence.commercial == "yes"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(next: &str) -> Result<Ledger> {
        let feed = format!(
            r#"{{"id": "t", "name": "T", "region": "r", "url": "https://example.invalid/2026",{next}
            "licence": {{"kind": "cc0", "url": "https://example.invalid/", "commercial": "yes", "credit": "c", "checked": "2026-11-11", "by": "Platform"}},
            "bikes": {{"default": "unknown"}}}}"#
        );
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ledger-next-{}-{n}.json", std::process::id()));
        std::fs::write(&path, format!(r#"{{"feeds": [{feed}]}}"#)).unwrap();
        let read = Ledger::read(&path);
        std::fs::remove_file(&path).ok();
        read
    }

    #[test]
    fn next_is_optional_and_a_dated_address() {
        assert!(read("").unwrap().feeds[0].next.is_none());
        let ok = read(r#""next": {"url": "https://example.invalid/2027", "from": "2026-12-13"},"#).unwrap();
        let n = ok.feeds[0].next.as_ref().unwrap();
        assert_eq!((n.url.as_str(), n.from.as_str()), ("https://example.invalid/2027", "2026-12-13"));
    }

    #[test]
    fn a_malformed_next_is_refused() {
        for bad in [
            r#""next": {"url": "https://example.invalid/2027"},"#,
            r#""next": {"from": "2026-12-13"},"#,
            r#""next": {"url": "https://example.invalid/2027", "from": "2026-12-13", "extra": 1},"#,
            r#""next": {"url": "https://example.invalid/2027", "from": "2026-13-01"},"#,
            r#""next": {"url": "https://example.invalid/2027", "from": "2026-2-3"},"#,
            r#""next": {"url": "https://example.invalid/2027", "from": "13 Dec 2026"},"#,
            r#""next": {"url": "ftp://example.invalid/2027", "from": "2026-12-13"},"#,
            r#""next": {"url": "https://example.invalid/a b", "from": "2026-12-13"},"#,
            r#""next": {"url": "https://example.invalid/2026", "from": "2026-12-13"},"#,
            r#""next": "2026-12-13","#,
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }
}
