//! Minimal pure-Rust GPX 1.1 writer and reader (zero external XML dependencies).
//!
//! Coordinates in GPX attributes are `(lat, lon)`; Sidewinder uses `[lon, lat]`.

use anyhow::{Result, bail};

/// A track point in Sidewinder `[lon, lat]` order with optional elevation (metres).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpxPoint {
    pub lon: f64,
    pub lat: f64,
    pub ele: Option<f32>,
}

/// A named waypoint or route point (`<wpt>` / `<rtept>`).
#[derive(Clone, Debug, PartialEq)]
pub struct GpxWaypoint {
    pub lon: f64,
    pub lat: f64,
    pub name: Option<String>,
}

/// Escapes text for XML 1.0 element content and strips disallowed control characters.
pub fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_xml(s: &str) -> Result<String> {
    if !s.contains('&') {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            bail!("unterminated XML entity in GPX attribute");
        };
        match &rest[..semi] {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            other => bail!("unsupported XML entity &{other}; in GPX attribute"),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Formats a GPX 1.1 document following XSD element order (`metadata`, `wpt*`, `rte*`, `trk*`).
pub fn format_gpx(name: &str, points: &[GpxPoint], waypoints: &[GpxWaypoint], route_pts: &[GpxWaypoint]) -> String {
    use std::fmt::Write;
    let esc_name = escape_xml(name);
    let mut xml = String::with_capacity(256 + points.len() * 64 + (waypoints.len() + route_pts.len()) * 80);
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <gpx version=\"1.1\" creator=\"sidewinder\" xmlns=\"http://www.topografix.com/GPX/1/1\">\n",
    );
    let _ = writeln!(xml, "  <metadata><name>{esc_name}</name></metadata>");
    for wp in waypoints {
        if !wp.lat.is_finite() || !wp.lon.is_finite() {
            continue;
        }
        if let Some(n) = wp.name.as_deref().filter(|n| !n.is_empty()) {
            let _ = writeln!(xml, "  <wpt lat=\"{:.7}\" lon=\"{:.7}\"><name>{}</name></wpt>", wp.lat, wp.lon, escape_xml(n));
        } else {
            let _ = writeln!(xml, "  <wpt lat=\"{:.7}\" lon=\"{:.7}\"/>", wp.lat, wp.lon);
        }
    }
    if !route_pts.is_empty() {
        let _ = writeln!(xml, "  <rte>\n    <name>{esc_name}</name>");
        for rp in route_pts {
            if !rp.lat.is_finite() || !rp.lon.is_finite() {
                continue;
            }
            if let Some(n) = rp.name.as_deref().filter(|n| !n.is_empty()) {
                let _ = writeln!(
                    xml,
                    "    <rtept lat=\"{:.7}\" lon=\"{:.7}\"><name>{}</name></rtept>",
                    rp.lat,
                    rp.lon,
                    escape_xml(n)
                );
            } else {
                let _ = writeln!(xml, "    <rtept lat=\"{:.7}\" lon=\"{:.7}\"/>", rp.lat, rp.lon);
            }
        }
        xml.push_str("  </rte>\n");
    }
    let _ = writeln!(xml, "  <trk>\n    <name>{esc_name}</name>\n    <trkseg>");
    for pt in points {
        if !pt.lat.is_finite() || !pt.lon.is_finite() {
            continue;
        }
        match pt.ele.filter(|z| z.is_finite()) {
            Some(z) => {
                let _ = writeln!(xml, "      <trkpt lat=\"{:.7}\" lon=\"{:.7}\"><ele>{z:.1}</ele></trkpt>", pt.lat, pt.lon);
            }
            None => {
                let _ = writeln!(xml, "      <trkpt lat=\"{:.7}\" lon=\"{:.7}\"/>", pt.lat, pt.lon);
            }
        }
    }
    xml.push_str("    </trkseg>\n  </trk>\n</gpx>\n");
    xml
}

/// Parses `<trkpt>` (preferred when present) or `<rtept>` coordinates from a GPX file,
/// returning `[lon, lat]` pairs in Sidewinder order. Rejects malformed XML tags/attributes
/// and non-finite or out-of-range coordinates.
pub fn parse_gpx(xml: &str) -> Result<Vec<[f64; 2]>> {
    let mut trkpts = Vec::new();
    let mut rtepts = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_lt) = xml[i..].find('<') else {
            break;
        };
        let lt = i + rel_lt;
        let rest = &xml[lt..];
        if rest.starts_with("<!--") {
            let Some(end) = rest.find("-->") else {
                bail!("unterminated XML comment in GPX");
            };
            i = lt + end + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let Some(end) = rest.find("]]>") else {
                bail!("unterminated CDATA section in GPX");
            };
            i = lt + end + 3;
            continue;
        }
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                bail!("unterminated XML processing instruction in GPX");
            };
            i = lt + end + 2;
            continue;
        }
        let Some(end) = find_tag_end(rest)? else {
            bail!("unterminated XML tag in GPX");
        };
        let tag = &rest[1..end];
        if let Some(attrs) = strip_tag_name(tag, "trkpt") {
            trkpts.push(parse_lat_lon(attrs, "trkpt")?);
        } else if let Some(attrs) = strip_tag_name(tag, "rtept") {
            rtepts.push(parse_lat_lon(attrs, "rtept")?);
        }
        i = lt + end + 1;
    }
    let pts = if !trkpts.is_empty() { trkpts } else { rtepts };
    if pts.len() < 2 {
        bail!("GPX file needs at least 2 <trkpt> or <rtept> coordinates");
    }
    Ok(pts)
}

/// Finds the closing `>` of an XML tag starting at `s[0] == '<'`, respecting quoted attributes.
fn find_tag_end(s: &str) -> Result<Option<usize>> {
    let mut quote: Option<u8> = None;
    for (idx, &b) in s.as_bytes().iter().enumerate().skip(1) {
        match (quote, b) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Ok(Some(idx)),
            (None, b'<') => bail!("unexpected '<' inside XML tag in GPX"),
            _ => {}
        }
    }
    if quote.is_some() {
        bail!("unterminated quoted attribute in GPX");
    }
    Ok(None)
}

/// Matches opening/self-closing tag `name` with a strict word boundary and returns its attributes.
fn strip_tag_name<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let rest = tag.strip_prefix(name)?;
    let first = rest.as_bytes().first().copied();
    if matches!(first, None | Some(b'/') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
        Some(rest.strip_suffix('/').unwrap_or(rest))
    } else {
        None
    }
}

fn parse_lat_lon(attrs: &str, tag: &str) -> Result<[f64; 2]> {
    let mut lat: Option<f64> = None;
    let mut lon: Option<f64> = None;
    let mut s = attrs;
    loop {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        let name_end = s.find(|c: char| c.is_ascii_whitespace() || c == '=').unwrap_or(s.len());
        let name = &s[..name_end];
        if name.is_empty() {
            bail!("malformed attribute in <{tag}>");
        }
        s = s[name_end..].trim_start();
        let Some(after_eq) = s.strip_prefix('=') else {
            bail!("expected '=' after attribute '{name}' in <{tag}>");
        };
        s = after_eq.trim_start();
        let Some(quote) = s.chars().next().filter(|&c| c == '"' || c == '\'') else {
            bail!("expected quoted value for attribute '{name}' in <{tag}>");
        };
        s = &s[1..];
        let Some(val_end) = s.find(quote) else {
            bail!("unterminated value for attribute '{name}' in <{tag}>");
        };
        let raw_val = &s[..val_end];
        s = &s[val_end + 1..];
        if name == "lat" || name == "lon" {
            let unescaped = unescape_xml(raw_val)?;
            let v: f64 = unescaped
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid {name} value '{unescaped}' in <{tag}>"))?;
            if !v.is_finite() {
                bail!("non-finite {name} value '{unescaped}' in <{tag}>");
            }
            if name == "lat" {
                if !(-90.0..=90.0).contains(&v) {
                    bail!("latitude {v} out of range [-90, 90] in <{tag}>");
                }
                if lat.replace(v).is_some() {
                    bail!("duplicate lat attribute in <{tag}>");
                }
            } else {
                if !(-180.0..=180.0).contains(&v) {
                    bail!("longitude {v} out of range [-180, 180] in <{tag}>");
                }
                if lon.replace(v).is_some() {
                    bail!("duplicate lon attribute in <{tag}>");
                }
            }
        }
    }
    let (Some(lat), Some(lon)) = (lat, lon) else {
        bail!("<{tag}> is missing required lat/lon attribute");
    };
    Ok([lon, lat])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_lat_lon_order_elevation_and_escapes_xml() {
        let pts = vec![
            GpxPoint {
                lon: -90.255,
                lat: 38.6075,
                ele: Some(142.3),
            },
            GpxPoint {
                lon: -90.246,
                lat: 38.608,
                ele: None,
            },
        ];
        let wpts = vec![GpxWaypoint {
            lon: -90.255,
            lat: 38.6075,
            name: Some("Start & <Main> \"1st\" 'Ave'\u{0007}".into()),
        }];
        let rpts = vec![GpxWaypoint {
            lon: -90.246,
            lat: 38.608,
            name: Some("Turn onto Oak & Pine".into()),
        }];
        let xml = format_gpx("A & B <route>", &pts, &wpts, &rpts);
        assert!(xml.contains("lat=\"38.6075000\" lon=\"-90.2550000\""));
        assert!(xml.contains("<ele>142.3</ele>"));
        assert!(xml.contains("A &amp; B &lt;route&gt;"));
        assert!(xml.contains("Start &amp; &lt;Main&gt; &quot;1st&quot; &apos;Ave&apos;"));
        assert!(!xml.contains('\u{0007}'));
        assert!(xml.find("<metadata>").unwrap() < xml.find("<wpt ").unwrap());
        assert!(xml.find("<wpt ").unwrap() < xml.find("<rte>").unwrap());
        assert!(xml.find("<rte>").unwrap() < xml.find("<trk>").unwrap());

        let parsed = parse_gpx(&xml).unwrap();
        assert_eq!(parsed, vec![[-90.255, 38.6075], [-90.246, 38.608]]);
    }

    #[test]
    fn parser_prefers_trkpt_over_rtept_ignores_comments_and_rejects_bad_coords() {
        let with_comments = r#"<?xml version="1.0"?>
        <gpx version="1.1">
          <!-- <trkpt lat="999" lon="999"/> -->
          <rte><rtept lat="1.0" lon="2.0"/><rtept lat="3.0" lon="4.0"/></rte>
          <trk><trkseg>
            <trkpt lat='38.60' lon='-90.25' data-lat="0"/>
            <trkpt my_lat="0" lon="-90.24" lat="38.61"><ele>150</ele></trkpt>
          </trkseg></trk>
        </gpx>"#;
        assert_eq!(parse_gpx(with_comments).unwrap(), vec![[-90.25, 38.6], [-90.24, 38.61]]);

        let rte_only = r#"<gpx><rte><rtept lat="38.6" lon="-90.25"/><rtept lat="38.61" lon="-90.24"/></rte></gpx>"#;
        assert_eq!(parse_gpx(rte_only).unwrap(), vec![[-90.25, 38.6], [-90.24, 38.61]]);

        for bad in [
            r#"<gpx><trk><trkseg><trkpt lat="38.6" lon="-90.25"/></trkseg></trk></gpx>"#,
            r#"<gpx><trkpt lat="NaN" lon="0"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="inf" lon="0"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="91" lon="0"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="0" lon="181"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="0"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="0" lat="0" lon="0"/><trkpt lat="1" lon="0"/></gpx>"#,
            r#"<gpx><trkpt lat="0" lon="0</gpx>"#,
            r#"<gpx><!-- unclosed"#,
        ] {
            assert!(parse_gpx(bad).is_err(), "expected error for: {bad}");
        }
    }
}
