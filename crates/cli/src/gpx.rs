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

/// Escapes text for XML 1.0 element content and strips disallowed characters.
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
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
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
        let entity = &rest[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                let code = u32::from_str_radix(&e[2..], 16).map_err(|_| anyhow::anyhow!("invalid hex char reference &{e}; in GPX attribute"))?;
                let ch = char::from_u32(code).ok_or_else(|| anyhow::anyhow!("invalid Unicode scalar &{e}; in GPX attribute"))?;
                out.push(ch);
            }
            e if e.starts_with('#') => {
                let code: u32 = e[1..]
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid numeric char reference &{e}; in GPX attribute"))?;
                let ch = char::from_u32(code).ok_or_else(|| anyhow::anyhow!("invalid Unicode scalar &{e}; in GPX attribute"))?;
                out.push(ch);
            }
            other => bail!("unsupported XML entity &{other}; in GPX attribute"),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Formats a GPX 1.1 document with one `<trkseg>`, following XSD element order.
pub fn format_gpx(name: &str, points: &[GpxPoint], waypoints: &[GpxWaypoint], route_pts: &[GpxWaypoint]) -> String {
    if points.is_empty() {
        format_gpx_segments(name, &[], waypoints, route_pts)
    } else {
        format_gpx_segments(name, std::slice::from_ref(&points), waypoints, route_pts)
    }
}

/// Formats a GPX 1.1 document preserving separate `<trkseg>` blocks and
/// omitting empty segments (and `<trk>` entirely when all segments are empty).
pub fn format_gpx_segments(name: &str, segments: &[&[GpxPoint]], waypoints: &[GpxWaypoint], route_pts: &[GpxWaypoint]) -> String {
    use std::fmt::Write;
    let esc_name = escape_xml(name);
    let total_pts: usize = segments.iter().map(|s| s.len()).sum();
    let mut xml = String::with_capacity(256 + total_pts * 64 + (waypoints.len() + route_pts.len()) * 80);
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
    let non_empty: Vec<Vec<&GpxPoint>> = segments
        .iter()
        .map(|seg| seg.iter().filter(|pt| pt.lat.is_finite() && pt.lon.is_finite()).collect())
        .filter(|seg: &Vec<&GpxPoint>| !seg.is_empty())
        .collect();
    if !non_empty.is_empty() {
        let _ = writeln!(xml, "  <trk>\n    <name>{esc_name}</name>");
        for seg in non_empty {
            xml.push_str("    <trkseg>\n");
            for pt in seg {
                match pt.ele.filter(|z| z.is_finite()) {
                    Some(z) => {
                        let _ = writeln!(xml, "      <trkpt lat=\"{:.7}\" lon=\"{:.7}\"><ele>{z:.1}</ele></trkpt>", pt.lat, pt.lon);
                    }
                    None => {
                        let _ = writeln!(xml, "      <trkpt lat=\"{:.7}\" lon=\"{:.7}\"/>", pt.lat, pt.lon);
                    }
                }
            }
            xml.push_str("    </trkseg>\n");
        }
        xml.push_str("  </trk>\n");
    }
    xml.push_str("</gpx>\n");
    xml
}

/// Parses `<trkseg>` (preferred when total `<trkpt>` count >= 2) or `<rte>` segments
/// from a GPX file, returning `[lon, lat]` coordinates in Sidewinder order without
/// flattening across segment boundaries. Supports optional XML namespace prefixes,
/// UTF-8 BOM, `<!DOCTYPE ... [...]>` declarations, and numeric character references.
pub fn parse_gpx_segments(xml: &str) -> Result<Vec<Vec<[f64; 2]>>> {
    let xml = xml.strip_prefix('\u{FEFF}').unwrap_or(xml);
    let mut trk_segs: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut cur_trk_seg: Option<Vec<[f64; 2]>> = None;
    let mut loose_trk: Vec<[f64; 2]> = Vec::new();
    let mut rte_segs: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut cur_rte: Option<Vec<[f64; 2]>> = None;
    let mut loose_rte: Vec<[f64; 2]> = Vec::new();

    let flush = |cur: &mut Option<Vec<[f64; 2]>>, out: &mut Vec<Vec<[f64; 2]>>| {
        if let Some(seg) = cur.take()
            && !seg.is_empty()
        {
            out.push(seg);
        }
    };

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
        if rest.starts_with("<!DOCTYPE") || rest.starts_with("<!doctype") {
            let end = skip_doctype(rest)?;
            i = lt + end;
            continue;
        }
        let Some(end) = find_tag_end(rest)? else {
            bail!("unterminated XML tag in GPX");
        };
        let tag = &rest[1..end];
        let trimmed = tag.trim();
        if let Some(close) = trimmed.strip_prefix('/') {
            let local = local_tag_name(close);
            if local == "trkseg" {
                flush(&mut cur_trk_seg, &mut trk_segs);
            } else if local == "rte" {
                flush(&mut cur_rte, &mut rte_segs);
            }
        } else {
            let self_closing = trimmed.ends_with('/');
            let body = if self_closing { trimmed[..trimmed.len() - 1].trim_end() } else { trimmed };
            let (name, attrs) = split_tag_name_attrs(body);
            let local = local_tag_name(name);
            match local {
                "trkseg" => {
                    if !self_closing {
                        flush(&mut cur_trk_seg, &mut trk_segs);
                        cur_trk_seg = Some(Vec::new());
                    }
                }
                "rte" => {
                    if !self_closing {
                        flush(&mut cur_rte, &mut rte_segs);
                        cur_rte = Some(Vec::new());
                    }
                }
                "trkpt" => {
                    let pt = parse_lat_lon(attrs, "trkpt")?;
                    match &mut cur_trk_seg {
                        Some(seg) => seg.push(pt),
                        None => loose_trk.push(pt),
                    }
                }
                "rtept" => {
                    let pt = parse_lat_lon(attrs, "rtept")?;
                    match &mut cur_rte {
                        Some(seg) => seg.push(pt),
                        None => loose_rte.push(pt),
                    }
                }
                _ => {}
            }
        }
        i = lt + end + 1;
    }
    flush(&mut cur_trk_seg, &mut trk_segs);
    if !loose_trk.is_empty() {
        trk_segs.push(loose_trk);
    }
    flush(&mut cur_rte, &mut rte_segs);
    if !loose_rte.is_empty() {
        rte_segs.push(loose_rte);
    }

    trk_segs.retain(|s| s.len() >= 2);
    rte_segs.retain(|s| s.len() >= 2);
    let chosen = if !trk_segs.is_empty() { trk_segs } else { rte_segs };
    if chosen.is_empty() {
        bail!("GPX file needs at least 2 <trkpt> or <rtept> coordinates");
    }
    Ok(chosen)
}

/// Parses `<trkpt>` (preferred when >= 2 points) or `<rtept>` coordinates flattened into one list.
pub fn parse_gpx(xml: &str) -> Result<Vec<[f64; 2]>> {
    Ok(parse_gpx_segments(xml)?.into_iter().flatten().collect())
}

/// Skips a `<!DOCTYPE ...>` declaration including an optional `[...]` internal subset.
fn skip_doctype(s: &str) -> Result<usize> {
    let mut quote: Option<u8> = None;
    let mut in_subset = false;
    for (idx, &b) in s.as_bytes().iter().enumerate().skip(2) {
        match (quote, b) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'[') => in_subset = true,
            (None, b']') => in_subset = false,
            (None, b'>') if !in_subset => return Ok(idx + 1),
            _ => {}
        }
    }
    bail!("unterminated DOCTYPE declaration in GPX")
}

/// Splits an opening tag body (without `<`, `>`, or trailing `/`) into `(name, attrs)`.
fn split_tag_name_attrs(body: &str) -> (&str, &str) {
    match body.find(|c: char| c.is_ascii_whitespace()) {
        Some(pos) => (&body[..pos], &body[pos..]),
        None => (body, ""),
    }
}

/// Strips any XML namespace prefix (`gpx:trkpt` -> `trkpt`).
fn local_tag_name(name: &str) -> &str {
    let name = name.split(|c: char| c.is_ascii_whitespace() || c == '/').next().unwrap_or(name);
    name.rsplit_once(':').map_or(name, |(_, local)| local)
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

        // Namespace-prefixed tags, UTF-8 BOM, DOCTYPE internal subset, multiline tags,
        // numeric char refs, and singleton <trkpt> falling back to <rte>.
        let complex = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!DOCTYPE gpx [ <!ELEMENT gpx ANY> <!ENTITY note \"ok\"> ]>\n\
            <gpx:gpx xmlns:gpx=\"http://www.topografix.com/GPX/1/1\">\n\
              <gpx:trk><gpx:trkseg><gpx:trkpt lat=\"0\" lon=\"0\"/></gpx:trkseg></gpx:trk>\n\
              <gpx:rte>\n\
                <gpx:rtept\n  lat=\"&#51;8.60\"\n  lon=\"&#x2d;90.25\"/>\n\
                <gpx:rtept lat=\"38.61\" lon=\"-90.24\"/>\n\
              </gpx:rte>\n\
            </gpx:gpx>";
        assert_eq!(parse_gpx(complex).unwrap(), vec![[-90.25, 38.6], [-90.24, 38.61]]);

        // Two singleton <trkseg> blocks still fall back to a valid multi-point <rte>.
        let two_singletons = r#"<gpx>
            <trk>
              <trkseg><trkpt lat="0" lon="0"/></trkseg>
              <trkseg><trkpt lat="1" lon="1"/></trkseg>
            </trk>
            <rte><rtept lat="38.60" lon="-90.25"/><rtept lat="38.61" lon="-90.24"/></rte>
        </gpx>"#;
        assert_eq!(parse_gpx(two_singletons).unwrap(), vec![[-90.25, 38.6], [-90.24, 38.61]]);

        // Multi-segment track preserves separate <trkseg> blocks without flattening.
        let multi = r#"<gpx><trk>
            <trkseg><trkpt lat="38.60" lon="-90.25"/><trkpt lat="38.601" lon="-90.251"/></trkseg>
            <trkseg><trkpt lat="38.61" lon="-90.26"/><trkpt lat="38.611" lon="-90.261"/></trkseg>
        </trk></gpx>"#;
        assert_eq!(
            parse_gpx_segments(multi).unwrap(),
            vec![vec![[-90.25, 38.6], [-90.251, 38.601]], vec![[-90.26, 38.61], [-90.261, 38.611]],]
        );

        // Non-characters U+FFFE and U+FFFF are stripped from escaped XML.
        assert!(!escape_xml("ok\u{FFFE}\u{FFFF}!").contains(['\u{FFFE}', '\u{FFFF}']));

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
            r#"<!DOCTYPE gpx [ unclosed"#,
            r#"<gpx><trkpt lat="&#xD800;" lon="0"/><trkpt lat="1" lon="0"/></gpx>"#,
        ] {
            assert!(parse_gpx(bad).is_err(), "expected error for: {bad}");
        }
    }
}
