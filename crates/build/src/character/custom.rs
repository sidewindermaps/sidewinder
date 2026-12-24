//! Custom GeoJSON FeatureCollection importer (`--from <path>:<channel_name>`).

use super::{CharacterPoint, Tier};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sidewinder_core::geo::{unwrap_longitude, wrap_longitude};
use sidewinder_core::graph::validate_channel_name;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Parses a `--from <path>:<channel_name>` CLI specification, validating that
/// `channel_name` is a legal non-reserved character channel identifier.
pub fn parse_from_arg(spec: &str) -> Result<(PathBuf, String)> {
    let Some((path_str, channel)) = spec.rsplit_once(':') else {
        bail!("invalid --from argument {spec:?}: expected <path>:<channel_name>");
    };
    ensure!(!path_str.is_empty(), "invalid --from argument {spec:?}: empty path");
    validate_channel_name(channel)?;
    Ok((PathBuf::from(path_str), channel.to_string()))
}

fn parse_coord(v: &Value) -> Result<[f64; 2]> {
    let arr = v.as_array().context("GeoJSON position must be an array")?;
    ensure!(arr.len() >= 2, "GeoJSON position must have at least [lng, lat]");
    let lng = arr[0].as_f64().context("GeoJSON longitude must be a number")?;
    let lat = arr[1].as_f64().context("GeoJSON latitude must be a number")?;
    ensure!(
        lng.is_finite() && lat.is_finite() && (-180.0..=180.0).contains(&lng) && (-90.0..=90.0).contains(&lat),
        "GeoJSON coordinate [{lng}, {lat}] out of WGS84 bounds"
    );
    Ok([lng, lat])
}

fn parse_ring(v: &Value) -> Result<Vec<[f64; 2]>> {
    let arr = v.as_array().context("GeoJSON ring must be an array of positions")?;
    let mut ring = Vec::with_capacity(arr.len());
    for pt in arr {
        ring.push(parse_coord(pt)?);
    }
    ensure!(ring.len() >= 3, "GeoJSON polygon ring must have at least 3 positions");
    Ok(ring)
}

fn ring_centroid(ring: &[[f64; 2]]) -> Option<[f64; 2]> {
    let first = ring.first()?;
    let slice = if ring.len() >= 2 && ring.first() == ring.last() {
        &ring[..ring.len() - 1]
    } else {
        ring
    };
    if slice.is_empty() {
        return None;
    }
    let n = slice.len() as f64;
    let lon = wrap_longitude(slice.iter().map(|p| unwrap_longitude(first[0], p[0])).sum::<f64>() / n);
    let lat = slice.iter().map(|p| p[1]).sum::<f64>() / n;
    Some([lon, lat])
}

fn parse_tier(props: &Value) -> Result<Tier> {
    let Some(raw) = props.get("tier") else {
        return Ok(Tier::Hallmark);
    };
    if raw.is_null() {
        return Ok(Tier::Hallmark);
    }
    let s = raw.as_str().context("feature property `tier` must be a string")?;
    match s.trim().to_ascii_lowercase().as_str() {
        "hallmark" => Ok(Tier::Hallmark),
        "strong" => Ok(Tier::Strong),
        "supporting" => Ok(Tier::Supporting),
        other => bail!("invalid feature `tier` {other:?} (expected hallmark, strong, or supporting)"),
    }
}

/// Reads custom [`CharacterPoint`]s from a GeoJSON `FeatureCollection` file.
pub fn read_custom_geojson(path: &Path, channel_idx: u8) -> Result<Vec<CharacterPoint>> {
    let mut archetypes = HashMap::new();
    read_custom_geojson_with_archetypes(path, channel_idx, &mut archetypes)
}

/// Reads custom [`CharacterPoint`]s from a GeoJSON `FeatureCollection` file,
/// sharing `string_archetypes` across multiple files targeting the same channel.
/// Archetype `0` is reserved for untyped features; string archetypes are assigned `1..=63`.
pub fn read_custom_geojson_with_archetypes(path: &Path, channel_idx: u8, string_archetypes: &mut HashMap<String, u8>) -> Result<Vec<CharacterPoint>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    read_custom_geojson_str_with_archetypes(&raw, channel_idx, string_archetypes).with_context(|| format!("parsing GeoJSON {}", path.display()))
}

/// Parses custom [`CharacterPoint`]s from a GeoJSON `FeatureCollection` string.
pub fn read_custom_geojson_str(raw: &str, channel_idx: u8) -> Result<Vec<CharacterPoint>> {
    let mut archetypes = HashMap::new();
    read_custom_geojson_str_with_archetypes(raw, channel_idx, &mut archetypes)
}

/// Parses custom [`CharacterPoint`]s from a GeoJSON `FeatureCollection` string,
/// sharing `string_archetypes` (`1..=63`, with `0` reserved for untyped features).
pub fn read_custom_geojson_str_with_archetypes(raw: &str, channel_idx: u8, string_archetypes: &mut HashMap<String, u8>) -> Result<Vec<CharacterPoint>> {
    let root: Value = serde_json::from_str(raw).context("invalid JSON")?;
    ensure!(
        root.get("type").and_then(Value::as_str) == Some("FeatureCollection"),
        "expected GeoJSON FeatureCollection"
    );
    let features = root
        .get("features")
        .and_then(Value::as_array)
        .context("GeoJSON FeatureCollection missing `features` array")?;

    let mut points = Vec::with_capacity(features.len());

    for (idx, feat) in features.iter().enumerate() {
        let geom = feat.get("geometry").unwrap_or(&Value::Null);
        if geom.is_null() {
            continue;
        }
        let gtype = geom
            .get("type")
            .and_then(Value::as_str)
            .with_context(|| format!("feature[{idx}] missing geometry.type"))?;
        let coords = geom
            .get("coordinates")
            .with_context(|| format!("feature[{idx}] missing geometry.coordinates"))?;

        let (center, outline) = match gtype {
            "Point" => (parse_coord(coords).with_context(|| format!("feature[{idx}]"))?, None),
            "Polygon" => {
                let rings = coords
                    .as_array()
                    .with_context(|| format!("feature[{idx}] Polygon coordinates must be an array"))?;
                let outer = parse_ring(rings.first().with_context(|| format!("feature[{idx}] empty Polygon"))?).with_context(|| format!("feature[{idx}]"))?;
                let c = ring_centroid(&outer).with_context(|| format!("feature[{idx}] degenerate Polygon"))?;
                (c, Some(vec![outer]))
            }
            "MultiPolygon" => {
                let polys = coords
                    .as_array()
                    .with_context(|| format!("feature[{idx}] MultiPolygon coordinates must be an array"))?;
                let mut outers = Vec::with_capacity(polys.len());
                for poly in polys {
                    let rings = poly.as_array().with_context(|| format!("feature[{idx}] invalid MultiPolygon member"))?;
                    if let Some(first) = rings.first() {
                        outers.push(parse_ring(first).with_context(|| format!("feature[{idx}]"))?);
                    }
                }
                ensure!(!outers.is_empty(), "feature[{idx}] empty MultiPolygon");
                let primary = outers.iter().max_by_key(|r| r.len()).unwrap();
                let c = ring_centroid(primary).with_context(|| format!("feature[{idx}] degenerate MultiPolygon"))?;
                (c, Some(outers))
            }
            // Skip non-point/polygon features (e.g. LineString) gracefully.
            _ => continue,
        };

        let props = feat.get("properties").unwrap_or(&Value::Null);
        let weight = match props.get("weight") {
            None | Some(Value::Null) => 1.0f32,
            Some(v) => {
                let w = v.as_f64().with_context(|| format!("feature[{idx}] `weight` must be a number"))?;
                let wf = w as f32;
                ensure!(
                    w.is_finite() && wf.is_finite() && wf > 0.0,
                    "feature[{idx}] `weight` must be finite and > 0 in f32 (got {w})"
                );
                wf
            }
        };
        let cap = match props.get("cap") {
            None | Some(Value::Null) => f32::INFINITY,
            Some(v) => {
                let c = v.as_f64().with_context(|| format!("feature[{idx}] `cap` must be a number"))?;
                let cf = c as f32;
                ensure!(
                    c.is_finite() && cf.is_finite() && cf > 0.0,
                    "feature[{idx}] `cap` must be finite and > 0 in f32 (got {c})"
                );
                cf
            }
        };
        let street = props
            .get("street")
            .or_else(|| props.get("addr:street"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let archetype = match props.get("archetype") {
            None | Some(Value::Null) => 0u8,
            Some(Value::Number(n)) => {
                let a = n
                    .as_u64()
                    .with_context(|| format!("feature[{idx}] `archetype` must be a non-negative integer"))?;
                ensure!(a < 64, "feature[{idx}] `archetype` {a} out of range (0..64)");
                a as u8
            }
            Some(Value::String(s)) => {
                let key = s.trim().to_ascii_lowercase();
                if key.is_empty() {
                    0
                } else if let Some(&existing) = string_archetypes.get(&key) {
                    existing
                } else {
                    let next = string_archetypes.len() + 1;
                    ensure!(next <= 63, "feature[{idx}] exceeds maximum of 63 distinct string archetypes in channel");
                    let id = next as u8;
                    string_archetypes.insert(key, id);
                    id
                }
            }
            Some(_) => bail!("feature[{idx}] `archetype` must be an integer (0..64) or string"),
        };

        let tier = parse_tier(props).with_context(|| format!("feature[{idx}]"))?;
        let chain = match props.get("chain") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().with_context(|| format!("feature[{idx}] `chain` must be a boolean"))?,
        };
        let tod_weights = match props.get("todWeights") {
            None | Some(Value::Null) => props
                .get("opening_hours")
                .or_else(|| props.get("openingHours"))
                .and_then(Value::as_str)
                .and_then(super::osm::parse_opening_hours_tod),
            Some(Value::Array(arr)) => {
                ensure!(arr.len() == 4, "feature[{idx}] `todWeights` must be an array of 4 numbers in 0.0..=1.0");
                let mut w = [0.0f32; 4];
                for (i, item) in arr.iter().enumerate() {
                    let x = item
                        .as_f64()
                        .with_context(|| format!("feature[{idx}] `todWeights[{i}]` must be a number in 0.0..=1.0"))?;
                    ensure!(
                        x.is_finite() && (0.0..=1.0).contains(&x),
                        "feature[{idx}] `todWeights[{i}]` ({x}) must be finite and in 0.0..=1.0"
                    );
                    w[i] = x as f32;
                }
                Some(w)
            }
            Some(_) => bail!("feature[{idx}] `todWeights` must be an array of 4 numbers in 0.0..=1.0"),
        };

        points.push(CharacterPoint {
            lng: center[0],
            lat: center[1],
            street,
            outline,
            channel: channel_idx,
            archetype,
            weight,
            cap,
            tier,
            chain,
            tod_weights,
        });
    }

    Ok(points)
}
