//! A plain places file as a `PlaceSource` (docs/API.md, "A places file"):
//! a GeoJSON FeatureCollection of points, polygons and multipolygons that `serve --place-list` reads once,
//! at start, into memory behind a grid. `passPlaces` and a pass-by point's
//! `place` read it as they read the places index: the same rows, the same
//! measure (`sidewinder_core::outline`), null where the file has nothing.

use crate::place_source::{Along, AlongAsk, Found, OpenFilter, Passable, PlaceSource, Scores};
use crate::refs::{LookedUp, Lookup, Named, RefSource};
use serde_json::{Map, Value, json};
use sidewinder_core::credit;
use sidewinder_core::geo::haversine;
use sidewinder_core::outline::{M_PER_DEG_LAT, M_PER_DEG_LNG, Polygons, Prepared, project};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A grid cell's side, degrees (about 1.1 km).
const CELL: f64 = 0.01;
/// An outline over more cells than this isn't gridded: it's looked at by
/// every query.
const MAX_CELLS: i64 = 4096;
/// The longest id and tag, as the places index and `exclude` take.
const MAX_ID_CHARS: usize = 128;
const MAX_TAG_CHARS: usize = crate::place_source::MAX_TAG_CHARS;
/// `region` in `meta.places` when the file doesn't name one.
const DEFAULT_REGION: &str = "place-list";

struct Place {
    id: String,
    name: String,
    point: [f64; 2],
    scores: Scores,
    /// Its tags, sorted, its category among them.
    tags: Vec<String>,
    category: Option<String>,
    outline: Option<Polygons>,
    /// Lng/lat box of the point or the outline: `[min lng, min lat, max lng, max lat]`.
    bbox: [f64; 4],
}

/// A places file, loaded.
pub struct PlaceList {
    places: Vec<Place>,
    by_id: HashMap<String, usize>,
    cells: HashMap<(i32, i32), Vec<usize>>,
    /// Places with an outline too wide to grid.
    wide: Vec<usize>,
    /// Every tag any place has.
    vocab: HashSet<String>,
    credits: Vec<Value>,
    stamp: Value,
}

fn cell(x: f64) -> i32 {
    (x / CELL).floor() as i32
}

impl PlaceList {
    /// Reads and checks a file. Any problem is an error naming the file,
    /// and the feature and what's wrong with it.
    pub fn load(path: &Path) -> Result<PlaceList, String> {
        let name = path.display();
        let text = std::fs::read_to_string(path).map_err(|e| format!("the place list {name}: {e}"))?;
        let modified = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map_err(|e| format!("the place list {name}: {e}"))?;
        let built_at = chrono::DateTime::<chrono::Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        PlaceList::parse(&text, &built_at).map_err(|e| format!("the place list {name}: {e}"))
    }

    /// Checks `text`, a GeoJSON FeatureCollection. `built_at` is the
    /// stamp's `builtAt` unless the file has its own.
    pub fn parse(text: &str, built_at: &str) -> Result<PlaceList, String> {
        let root: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let root = root.as_object().ok_or("expected a GeoJSON FeatureCollection, a JSON object")?;
        if root.get("type").and_then(Value::as_str) != Some("FeatureCollection") {
            return Err("expected a GeoJSON FeatureCollection (\"type\": \"FeatureCollection\")".into());
        }
        let features = root
            .get("features")
            .and_then(Value::as_array)
            .ok_or("a FeatureCollection needs a \"features\" list")?;
        let credits = match root.get("attribution") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    credit::item(v).ok_or_else(|| format!("attribution item {}: each credit needs a source, a credit and a licence, as strings", i + 1))
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err("attribution is a list of credits".into()),
        };
        let text_of = |key: &str, default: &str| match root.get(key) {
            None | Some(Value::Null) => Ok(default.to_string()),
            Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
            Some(_) => Err(format!("{key} is a non-empty string")),
        };
        let stamp = json!({"region": text_of("region", DEFAULT_REGION)?, "builtAt": text_of("builtAt", built_at)?});

        let mut list = PlaceList {
            places: Vec::with_capacity(features.len()),
            by_id: HashMap::new(),
            cells: HashMap::new(),
            wide: Vec::new(),
            // The signal tags mean the same in every source: never unknown.
            vocab: crate::place_source::SIGNALS.iter().map(|s| s.to_string()).collect(),
            credits,
            stamp,
        };
        for (i, feature) in features.iter().enumerate() {
            let place = place_of(feature).map_err(|(id, why)| match id {
                Some(id) => format!("feature {} (id {id:?}): {why}", i + 1),
                None => format!("feature {}: {why}", i + 1),
            })?;
            if list.by_id.insert(place.id.clone(), list.places.len()).is_some() {
                return Err(format!("feature {} (id {:?}): the id is used by an earlier feature", i + 1, place.id));
            }
            list.vocab.extend(place.tags.iter().cloned());
            list.places.push(place);
        }
        for n in 0..list.places.len() {
            let b = list.places[n].bbox;
            let (x0, x1, y0, y1) = (i64::from(cell(b[0])), i64::from(cell(b[2])), i64::from(cell(b[1])), i64::from(cell(b[3])));
            if (x1 - x0 + 1) * (y1 - y0 + 1) > MAX_CELLS {
                list.wide.push(n);
                continue;
            }
            for x in x0..=x1 {
                for y in y0..=y1 {
                    list.cells.entry((x as i32, y as i32)).or_default().push(n);
                }
            }
        }
        Ok(list)
    }

    /// How many places the file has.
    pub fn len(&self) -> usize {
        self.places.len()
    }

    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    /// Places whose box comes within `margin` degrees of `seg`'s.
    fn near(&self, seg: [f64; 4], margin: [f64; 2]) -> Vec<usize> {
        let (x0, x1) = (i64::from(cell(seg[0] - margin[0])), i64::from(cell(seg[2] + margin[0])));
        let (y0, y1) = (i64::from(cell(seg[1] - margin[1])), i64::from(cell(seg[3] + margin[1])));
        let mut out = Vec::new();
        if (x1 - x0 + 1) * (y1 - y0 + 1) > self.cells.len() as i64 {
            for (&(x, y), ns) in &self.cells {
                if (x0..=x1).contains(&i64::from(x)) && (y0..=y1).contains(&i64::from(y)) {
                    out.extend_from_slice(ns);
                }
            }
        } else {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    if let Some(ns) = self.cells.get(&(x as i32, y as i32)) {
                        out.extend_from_slice(ns);
                    }
                }
            }
        }
        out
    }
}

/// What a candidate's line measure comes to.
#[derive(Clone, Copy)]
struct Fit {
    off: f64,
    at: f64,
    cross: f64,
}

struct Cand {
    n: usize,
    fit: Fit,
}

impl PlaceSource for PlaceList {
    /// The places within `corridor` of the line, by the index's rule: the
    /// line in `limit` equal bins, each ranked (sightseeing or offbeat
    /// first, the higher the better, then quality, nearer, id), the best of
    /// each bin in route order, round after round. The filter is applied
    /// before the bins, which the file can afford.
    fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
        let mut unknown = Vec::new();
        for t in ask.filter.tags.iter().chain(&ask.filter.exclude_tags) {
            if !self.vocab.contains(t) && !unknown.contains(t) {
                unknown.push(t.clone());
            }
        }
        let excluded: HashSet<&str> = ask.exclude.iter().map(String::as_str).collect();
        let only: Option<HashSet<&str>> = ask.only.map(|ids| ids.iter().map(String::as_str).collect());
        let eligible = |p: &Place| {
            ask.filter.tags_pass(|t| p.tags.binary_search_by(|x| x.as_str().cmp(t)).is_ok())
                && ask.filter.scores_pass(&p.scores)
                && !excluded.contains(p.id.as_str())
                && only.as_ref().is_none_or(|o| o.contains(p.id.as_str()))
        };
        let found = |places: Vec<Passable>| {
            let credits = self.credits.clone();
            Found {
                places,
                unknown: unknown.clone(),
                credits: Box::new(move |src| if src != 0 { credits.clone() } else { Vec::new() }),
            }
        };
        let none = || {
            Ok(Some(Along {
                stamp: self.stamp.clone(),
                found: Ok(found(Vec::new())),
            }))
        };
        // Local GeoJSON places have no opening hours, even when selected by id.
        if ask.open_at.is_some() && ask.open_filter == Some(OpenFilter::Open) {
            return none();
        }
        let knows_none = !ask.filter.tags.is_empty() && ask.filter.tags.iter().all(|t| !self.vocab.contains(t));
        if line.len() < 2 || (ask.only.is_none() && ask.limit == 0) || knows_none {
            return none();
        }

        // The line in the plane the index measures in, and metres along.
        let k = line[0][1].to_radians().cos();
        let plane = |p: [f64; 2]| [p[0] * k * M_PER_DEG_LNG, p[1] * M_PER_DEG_LAT];
        let pts: Vec<[f64; 2]> = line.iter().map(|&p| plane(p)).collect();
        let mut cum = vec![0.0];
        for w in line.windows(2) {
            cum.push(cum[cum.len() - 1] + haversine(w[0], w[1]));
        }
        let total = cum[cum.len() - 1];
        let margin = [ask.corridor / (k.abs().max(1e-6) * M_PER_DEG_LNG) + 1e-7, ask.corridor / M_PER_DEG_LAT + 1e-7];

        let mut best: HashMap<usize, Fit> = HashMap::new();
        let mut prepared: HashMap<usize, Prepared> = HashMap::new();
        let mut measure = |n: usize, i: usize| {
            let p = &self.places[n];
            let cap = best.get(&n).map_or(ask.corridor, |b| b.off.min(ask.corridor));
            let (t, off, cross) = match &p.outline {
                Some(outline) => prepared
                    .entry(n)
                    .or_insert_with(|| {
                        let projected = outline
                            .iter()
                            .map(|poly| poly.iter().map(|ring| ring.iter().map(|&q| plane(q)).collect()).collect())
                            .collect();
                        Prepared::new(projected)
                    })
                    .fit(pts[i], pts[i + 1], plane(p.point), cap),
                None => project(plane(p.point), pts[i], pts[i + 1]),
            };
            if best.get(&n).is_none_or(|b| off < b.off) {
                best.insert(
                    n,
                    Fit {
                        off,
                        at: cum[i] + t * (cum[i + 1] - cum[i]),
                        cross,
                    },
                );
            }
        };
        let near = |n: usize, seg: [f64; 4]| {
            let b = self.places[n].bbox;
            b[0] <= seg[2] + margin[0] && b[2] >= seg[0] - margin[0] && b[1] <= seg[3] + margin[1] && b[3] >= seg[1] - margin[1]
        };
        if let Some(ids) = &only {
            let mut indices: Vec<usize> = ids.iter().filter_map(|id| self.by_id.get(*id).copied()).collect();
            indices.sort_unstable();
            for i in 0..line.len() - 1 {
                let (a, b) = (line[i], line[i + 1]);
                let seg = [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])];
                for &n in &indices {
                    if near(n, seg) && eligible(&self.places[n]) {
                        measure(n, i);
                    }
                }
            }
        } else {
            for i in 0..line.len() - 1 {
                let (a, b) = (line[i], line[i + 1]);
                let seg = [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])];
                for n in self.near(seg, margin).into_iter().chain(self.wide.iter().copied()) {
                    if near(n, seg) && eligible(&self.places[n]) {
                        measure(n, i);
                    }
                }
            }
        }
        let mut cands: Vec<Cand> = best
            .into_iter()
            .filter(|(_, f)| f.off <= ask.corridor)
            .map(|(n, fit)| Cand { n, fit })
            .collect();
        cands.sort_by_key(|c| c.n);

        // When `only` is set, return every matching id in the corridor whatever
        // the usual `limit`; otherwise spread them across `limit` equal bins.
        let mut chosen: Vec<Cand> = if ask.only.is_some() {
            cands
        } else {
            let bin_len = total / ask.limit as f64;
            let mut bins: Vec<Vec<Cand>> = (0..ask.limit).map(|_| Vec::new()).collect();
            for c in cands {
                let b = if bin_len > 0.0 {
                    ((c.fit.at / bin_len).floor().max(0.0) as usize).min(ask.limit - 1)
                } else {
                    0
                };
                bins[b].push(c);
            }
            let rank = |a: &Cand, b: &Cand| rank_order(&self.rank_of(a), &self.rank_of(b));
            for b in &mut bins {
                // Worst first, so the best is popped.
                b.sort_by(|x, y| rank(y, x));
            }
            let mut chosen: Vec<Cand> = Vec::new();
            while chosen.len() < ask.limit && bins.iter().any(|b| !b.is_empty()) {
                for b in &mut bins {
                    if chosen.len() >= ask.limit {
                        break;
                    }
                    if let Some(c) = b.pop() {
                        chosen.push(c);
                    }
                }
            }
            chosen
        };
        chosen.sort_by(|a, b| {
            (a.fit.at.round() as i64)
                .cmp(&(b.fit.at.round() as i64))
                .then(self.places[a.n].id.cmp(&self.places[b.n].id))
        });
        let places = chosen.iter().map(|c| self.passable(&self.places[c.n], c.fit)).collect();
        Ok(Some(Along {
            stamp: self.stamp.clone(),
            found: Ok(found(places)),
        }))
    }

    fn outline(&self, _near: [f64; 2], id: &str) -> Option<([f64; 2], Polygons)> {
        let p = &self.places[*self.by_id.get(id)?];
        Some((p.point, p.outline.clone()?))
    }
}

/// A stop's `ref` as a place's id in the file: a trip to it ends at the
/// nearest way the trip can use (the file names no street), and the answer
/// says which file it read and credits it.
impl RefSource for PlaceList {
    fn uses(&self, _id: &str) -> Option<crate::gates::Capability> {
        None
    }

    fn look_up(&self, ids: &[&str]) -> Result<LookedUp, crate::Problem> {
        let found: Vec<Lookup> = ids
            .iter()
            .map(|id| match self.by_id.get(*id) {
                None => Lookup::Unknown,
                Some(&n) => {
                    let p = &self.places[n];
                    Lookup::Found(Named {
                        kind: "place".into(),
                        name: p.name.clone(),
                        label: p.name.clone(),
                        point: p.point,
                        street: None,
                    })
                }
            })
            .collect();
        let mut meta = Map::new();
        meta.insert("places".into(), json!([self.stamp]));
        Ok(LookedUp {
            found,
            meta,
            credits: self.credits.clone(),
        })
    }
}

/// What ranks a candidate: the higher of its sightseeing and offbeat, its
/// quality, and metres off the line.
struct Rank<'a> {
    score: Option<f64>,
    quality: Option<f64>,
    off: f64,
    id: &'a str,
}

/// Places with sightseeing or offbeat first, the higher the better, then
/// higher quality (none is 0), nearer, then id.
fn rank_order(a: &Rank, b: &Rank) -> Ordering {
    let score = match (a.score, b.score) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    score
        .then(b.quality.unwrap_or(0.0).total_cmp(&a.quality.unwrap_or(0.0)))
        .then(a.off.total_cmp(&b.off))
        .then(a.id.cmp(b.id))
}

impl PlaceList {
    fn rank_of(&self, c: &Cand) -> Rank<'_> {
        let p = &self.places[c.n];
        Rank {
            score: [p.scores.sightseeing, p.scores.offbeat].into_iter().flatten().reduce(f64::max),
            quality: p.scores.quality,
            off: c.fit.off,
            id: &p.id,
        }
    }

    /// The place as `/v1/places/along` answers it, null (or empty, or
    /// false) where the file has nothing.
    fn passable(&self, p: &Place, fit: Fit) -> Passable {
        let has = |t: &str| p.tags.iter().any(|x| x == t);
        let row = json!({
            "id": p.id, "name": p.name, "category": p.category, "categoryLabel": null, "tags": p.tags,
            "point": p.point, "street": null, "streetName": null, "area": null,
            "quality": p.scores.quality, "prominence": p.scores.prominence,
            "sightseeing": p.scores.sightseeing, "offbeat": p.scores.offbeat,
            "chain": has("chain"), "heritage": has("heritage"), "confidence": null, "facts": [],
            "at": fit.at.max(0.0).round() as i64, "off": fit.off.max(0.0).round() as i64,
            "side": if fit.cross > 0.0 { "left" } else { "right" },
        });
        Passable {
            row,
            id: p.id.clone(),
            name: p.name.clone(),
            point: p.point,
            scores: p.scores,
            outline: p.outline.clone(),
            sources: 1,
        }
    }
}

// ---------------------------------------------------------------- reading

type Fault = (Option<String>, String);

/// A feature's place, or what's wrong with it (and its id, once read).
fn place_of(feature: &Value) -> Result<Place, Fault> {
    let bad = |id: &Option<String>, why: &str| -> Fault { (id.clone(), why.to_string()) };
    let none = None;
    let f = feature.as_object().ok_or_else(|| bad(&none, "is not a GeoJSON Feature, a JSON object"))?;
    if f.get("type").and_then(Value::as_str) != Some("Feature") {
        return Err(bad(&none, "is not a GeoJSON Feature (\"type\": \"Feature\")"));
    }
    let empty = Map::new();
    let props = match f.get("properties") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(o)) => o,
        Some(_) => return Err(bad(&none, "properties is an object")),
    };
    let id = match props.get("id").or_else(|| f.get("id")) {
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= MAX_ID_CHARS => s.clone(),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        None | Some(Value::Null) => return Err(bad(&none, "id is missing (properties.id: a string of 1 to 128 characters)")),
        Some(_) => return Err(bad(&none, "id is a string of 1 to 128 characters")),
    };
    let key = id.clone();
    let id = Some(id);
    let name = match props.get("name") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        None | Some(Value::Null) => return Err(bad(&id, "name is missing")),
        Some(_) => return Err(bad(&id, "name is a non-empty string")),
    };
    let number = |key: &str, top: f64| -> Result<Option<f64>, Fault> {
        match props.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => match v.as_f64() {
                Some(x) if x.is_finite() && (0.0..=top).contains(&x) => Ok(Some(x)),
                _ if top == f64::MAX => Err(bad(&id, &format!("{key} is a number of 0 or more"))),
                _ => Err(bad(&id, &format!("{key} is a number from 0 to 10"))),
            },
        }
    };
    let scores = Scores {
        quality: number("quality", 10.0)?,
        prominence: number("prominence", f64::MAX)?,
        sightseeing: number("sightseeing", 10.0)?,
        offbeat: number("offbeat", 10.0)?,
    };
    let category = match props.get("category") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= MAX_TAG_CHARS => Some(s.clone()),
        Some(_) => return Err(bad(&id, "category is a string of 1 to 100 characters")),
    };
    const TAGS: &str = "tags is a list of words of 1 to 100 characters";
    let mut tags: Vec<String> = match props.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| match v.as_str() {
                Some(s) if !s.is_empty() && s.chars().count() <= MAX_TAG_CHARS => Ok(s.to_string()),
                _ => Err(bad(&id, TAGS)),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(bad(&id, TAGS)),
    };
    // Its category is one of its tags, as in the places index.
    tags.extend(category.iter().cloned());
    tags.sort();
    tags.dedup();
    let geometry = f.get("geometry").and_then(Value::as_object).ok_or_else(|| bad(&id, "geometry is missing"))?;
    let coordinates = geometry.get("coordinates").ok_or_else(|| bad(&id, "geometry has no coordinates"))?;
    let given = match props.get("point") {
        None | Some(Value::Null) => None,
        Some(v) => Some(position(v).ok_or_else(|| bad(&id, "point is a position, [lng, lat], within the world"))?),
    };
    let kind = geometry.get("type").and_then(Value::as_str).unwrap_or("");
    let (point, outline) = match kind {
        "Point" => {
            if given.is_some() {
                return Err(bad(&id, "point is for a polygon's point; a Point feature's geometry is its point"));
            }
            let p = position(coordinates).ok_or_else(|| bad(&id, "a Point's coordinates are [lng, lat], within the world"))?;
            (p, None)
        }
        "Polygon" | "MultiPolygon" => {
            let parts: Vec<&Value> = if kind == "Polygon" {
                vec![coordinates]
            } else {
                coordinates
                    .as_array()
                    .ok_or_else(|| bad(&id, "a MultiPolygon's coordinates are a list of polygons"))?
                    .iter()
                    .collect()
            };
            let mut polygons: Polygons = Vec::new();
            for part in parts {
                let rings = part.as_array().ok_or_else(|| bad(&id, "a polygon's coordinates are a list of rings"))?;
                if rings.is_empty() {
                    return Err(bad(&id, "a polygon has no rings"));
                }
                let mut poly = Vec::new();
                for ring in rings {
                    let ring: Option<Vec<[f64; 2]>> = ring.as_array().and_then(|a| a.iter().map(position).collect());
                    match ring {
                        Some(r) if r.len() >= 4 => poly.push(r),
                        Some(_) => return Err(bad(&id, "a ring needs at least 4 positions")),
                        None => return Err(bad(&id, "a ring is a list of positions, [lng, lat], within the world")),
                    }
                }
                polygons.push(poly);
            }
            if polygons.is_empty() {
                return Err(bad(&id, "a MultiPolygon has no polygons"));
            }
            let b = bbox_of(polygons.iter().flatten().flatten());
            let point = given.unwrap_or([(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]);
            (point, Some(polygons))
        }
        "" => return Err(bad(&id, "geometry has no type")),
        other => return Err(bad(&id, &format!("a {other} isn't a place: use a Point, a Polygon or a MultiPolygon"))),
    };
    let bbox = match &outline {
        Some(o) => bbox_of(o.iter().flatten().flatten().chain(std::iter::once(&point))),
        None => [point[0], point[1], point[0], point[1]],
    };
    Ok(Place {
        id: key,
        name,
        point,
        scores,
        tags,
        category,
        outline,
        bbox,
    })
}

/// `[lng, lat]` (a third number is an altitude, left out), within the world.
fn position(v: &Value) -> Option<[f64; 2]> {
    let a = v.as_array()?;
    if !(2..=3).contains(&a.len()) {
        return None;
    }
    let (lng, lat) = (a[0].as_f64()?, a[1].as_f64()?);
    (a.get(2).is_none_or(Value::is_number) && lng.is_finite() && lat.is_finite() && (-180.0..=180.0).contains(&lng) && (-90.0..=90.0).contains(&lat))
        .then_some([lng, lat])
}

fn bbox_of<'a>(pts: impl Iterator<Item = &'a [f64; 2]>) -> [f64; 4] {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for p in pts {
        b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place_source::PlaceFilter;

    fn parse(features: Value) -> Result<PlaceList, String> {
        PlaceList::parse(&json!({"type": "FeatureCollection", "features": features}).to_string(), "2026-11-17T00:00:00Z")
    }

    fn point(id: &str, name: &str, at: [f64; 2], extra: Value) -> Value {
        let mut props = json!({"id": id, "name": name});
        for (k, v) in extra.as_object().unwrap() {
            props[k] = v.clone();
        }
        json!({"type": "Feature", "properties": props, "geometry": {"type": "Point", "coordinates": at}})
    }

    fn ask<'a>(filter: &'a PlaceFilter, exclude: &'a [String]) -> AlongAsk<'a> {
        AlongAsk {
            corridor: 200.0,
            limit: 10,
            filter,
            exclude,
            only: None,
            open_at: None,
            open_filter: None,
        }
    }

    fn tags(list: &[&str]) -> PlaceFilter {
        PlaceFilter {
            tags: list.iter().map(|s| s.to_string()).collect(),
            ..PlaceFilter::default()
        }
    }

    #[test]
    fn unknown_hours_match_only_when_allowed_even_for_explicit_ids() {
        let list = parse(json!([point("a", "A", [0.001, 0.0], json!({"tags": ["cafe"]}))])).unwrap();
        let line = [[0.0, 0.0], [0.003, 0.0]];
        let filter = tags(&["cafe", "missing"]);
        let ids = ["a".to_string()];
        for only in [None, Some(ids.as_slice())] {
            let mut query = ask(&filter, &[]);
            query.only = only;
            query.open_at = Some("2026-11-17T12:00");
            query.open_filter = Some(OpenFilter::Open);
            let along = list.along(&line, &query).unwrap().unwrap();
            assert_eq!(along.stamp, list.stamp);
            let found = along.found.unwrap();
            assert_eq!(found.unknown, ["missing"]);
            assert!(found.places.is_empty());

            for mode in [Some(OpenFilter::OpenOrUnknown), None] {
                query.open_filter = mode;
                let found = list.along(&line, &query).unwrap().unwrap().found.unwrap();
                assert_eq!(found.places.len(), 1);
                assert_eq!(found.places[0].id, "a");
            }
        }
    }

    #[test]
    fn only_keeps_those_ids_past_the_limit_and_keeps_other_filters() {
        let mut features: Vec<Value> = (0..15)
            .map(|i| point(&format!("p{i}"), &format!("P{i}"), [0.0001 * (i as f64 + 1.0), 0.0], json!({"sightseeing": 8})))
            .collect();
        features.push(point("far", "Far", [0.001, 0.01], json!({"sightseeing": 9})));
        features.push(point("low", "Low", [0.0005, 0.0], json!({"sightseeing": 4})));
        let list = parse(json!(features)).unwrap();
        let line = [[0.0, 0.0], [0.003, 0.0]];
        let floor = PlaceFilter {
            min_sightseeing: Some(6.0),
            ..PlaceFilter::default()
        };
        // More ids in `only` than `limit`, plus one out of corridor, one excluded and one below floor.
        let mut wanted: Vec<String> = (0..12).map(|i| format!("p{i}")).collect();
        wanted.extend(["far".into(), "low".into(), "missing".into()]);
        let excluded = vec!["p3".to_string()];
        let ask = AlongAsk {
            corridor: 200.0,
            limit: 5,
            filter: &floor,
            exclude: &excluded,
            only: Some(&wanted),
            open_at: None,
            open_filter: None,
        };
        let found = list.along(&line, &ask).unwrap().unwrap().found.unwrap();
        let mut got: Vec<String> = found.places.into_iter().map(|p| p.id).collect();
        got.sort();
        let mut expected: Vec<String> = (0..12).filter(|&i| i != 3).map(|i| format!("p{i}")).collect();
        expected.sort();
        assert_eq!(got, expected);
    }

    #[test]
    fn a_polygon_without_a_point_has_its_centre() {
        let square = json!({"type": "Feature", "properties": {"id": "g", "name": "Green"},
            "geometry": {"type": "Polygon", "coordinates": [[[0.0, 0.0], [0.002, 0.0], [0.002, 0.004], [0.0, 0.004], [0.0, 0.0]]]}});
        let list = parse(json!([square])).unwrap();
        let (point, outline) = list.outline([0.0, 0.0], "g").unwrap();
        assert_eq!(point, [0.001, 0.002]);
        assert_eq!(outline.len(), 1);
        assert!(list.outline([0.0, 0.0], "nope").is_none());
    }

    #[test]
    fn rows_have_alongs_fields_and_null_where_the_file_has_none() {
        let list = parse(json!([point(
            "a",
            "A",
            [0.0005, 0.0003],
            json!({"sightseeing": 8, "tags": ["sight", "arts_and_culture"], "category": "museum"})
        )]))
        .unwrap();
        let line = [[0.0, 0.0], [0.002, 0.0]];
        let every = PlaceFilter::default();
        let found = list.along(&line, &ask(&every, &[])).unwrap().unwrap().found.unwrap();
        let row = &found.places[0].row;
        assert_eq!(
            row,
            &json!({"id": "a", "name": "A", "category": "museum", "categoryLabel": null, "tags": ["arts_and_culture", "museum", "sight"],
                "point": [0.0005, 0.0003], "street": null, "streetName": null, "area": null,
                "quality": null, "prominence": null, "sightseeing": 8.0, "offbeat": null,
                "chain": false, "heritage": false, "confidence": null, "facts": [],
                "at": 56, "off": 33, "side": "left"})
        );
    }

    #[test]
    fn the_filter_picks() {
        let list = parse(json!([
            point("scored", "Scored", [0.0005, 0.0], json!({"sightseeing": 9, "tags": ["sight"]})),
            point(
                "art",
                "Art",
                [0.0006, 0.0],
                json!({"category": "mural", "tags": ["artwork", "arts_and_culture"], "quality": 7})
            ),
            point("plain", "Plain", [0.0007, 0.0], json!({})),
            point("chain", "Chain", [0.0008, 0.0], json!({"sightseeing": 9, "tags": ["sight", "chain"]})),
        ]))
        .unwrap();
        let line = [[0.0, 0.0], [0.002, 0.0]];
        let ids = |filter: &PlaceFilter, exclude: &[String]| {
            let a = list.along(&line, &ask(filter, exclude)).unwrap().unwrap().found.unwrap();
            (a.places.iter().map(|p| p.id.clone()).collect::<Vec<_>>(), a.unknown)
        };
        // An empty filter: every place; a tag, those with it, whatever it's under.
        assert_eq!(ids(&PlaceFilter::default(), &[]).0, ["scored", "art", "plain", "chain"]);
        assert_eq!(ids(&tags(&["sight"]), &[]).0, ["scored", "chain"]);
        assert_eq!(ids(&tags(&["arts_and_culture"]), &[]).0, ["art"]);
        assert_eq!(ids(&tags(&["mural"]), &[]).0, ["art"], "its category is a tag");
        let no_chains = PlaceFilter {
            tags: vec!["sight".into()],
            exclude_tags: vec!["chain".into()],
            ..PlaceFilter::default()
        };
        assert_eq!(ids(&no_chains, &[]).0, ["scored"]);
        // Only unknown tags: nothing, and they're said.
        assert_eq!(ids(&tags(&["jazz"]), &[]), (vec![], vec!["jazz".to_string()]));
        assert_eq!(
            ids(&tags(&["sight", "jazz"]), &[]),
            (vec!["scored".to_string(), "chain".to_string()], vec!["jazz".to_string()])
        );
        assert_eq!(ids(&tags(&["sight"]), &["scored".into()]).0, ["chain"]);
        // A minimum fails a place without the score.
        let floor = PlaceFilter {
            min_quality: Some(5.0),
            ..PlaceFilter::default()
        };
        assert_eq!(ids(&floor, &[]).0, ["art"]);
        let every = PlaceFilter::default();
        // Credits only for places named.
        let list = PlaceList::parse(
            &json!({"type": "FeatureCollection", "features": [point("a", "A", [0.0, 0.0], json!({}))],
                "attribution": [{"source": "mine", "credit": "My places", "licence": "CC0-1.0"}]})
            .to_string(),
            "t",
        )
        .unwrap();
        let a = list.along(&line, &ask(&every, &[])).unwrap().unwrap().found.unwrap();
        assert_eq!((a.credits)(0), Vec::<Value>::new());
        assert_eq!((a.credits)(1)[0]["licenceUrl"], json!("https://creativecommons.org/publicdomain/zero/1.0/"));
    }

    #[test]
    fn what_is_wrong_names_the_feature() {
        let line = |gt: &str, c: Value| json!({"type": "Feature", "properties": {"id": "x", "name": "X"}, "geometry": {"type": gt, "coordinates": c}});
        let cases: Vec<(Value, &str)> = vec![
            (
                json!([point("a", "A", [0.0, 0.0], json!({})), point("a", "B", [0.0, 0.0], json!({}))]),
                "feature 2 (id \"a\"): the id is used by an earlier feature",
            ),
            (
                json!([{"type": "Feature", "properties": {"name": "A"}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]),
                "feature 1: id is missing (properties.id: a string of 1 to 128 characters)",
            ),
            (
                json!([{"type": "Feature", "properties": {"id": "a"}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]),
                "feature 1 (id \"a\"): name is missing",
            ),
            (
                json!([point("a", "A", [0.0, 0.0], json!({})), point("b", "B", [0.0, 0.0], json!({"sightseeing": 11}))]),
                "feature 2 (id \"b\"): sightseeing is a number from 0 to 10",
            ),
            (
                json!([point("a", "A", [0.0, 0.0], json!({"quality": "high"}))]),
                "feature 1 (id \"a\"): quality is a number from 0 to 10",
            ),
            (
                json!([point("a", "A", [0.0, 0.0], json!({"tags": "art"}))]),
                "feature 1 (id \"a\"): tags is a list of words of 1 to 100 characters",
            ),
            (
                json!([point("a", "A", [0.0, 0.0], json!({"prominence": -1}))]),
                "feature 1 (id \"a\"): prominence is a number of 0 or more",
            ),
            (
                json!([point("a", "A", [181.0, 0.0], json!({}))]),
                "feature 1 (id \"a\"): a Point's coordinates are [lng, lat], within the world",
            ),
            (
                json!([line("LineString", json!([[0, 0], [1, 1]]))]),
                "feature 1 (id \"x\"): a LineString isn't a place: use a Point, a Polygon or a MultiPolygon",
            ),
            (
                json!([line("Polygon", json!([[[0, 0], [1, 0], [0, 0]]]))]),
                "feature 1 (id \"x\"): a ring needs at least 4 positions",
            ),
            (json!([line("Polygon", json!([]))]), "feature 1 (id \"x\"): a polygon has no rings"),
            (json!([line("MultiPolygon", json!([]))]), "feature 1 (id \"x\"): a MultiPolygon has no polygons"),
            (
                json!([{"type": "Feature", "properties": {"id": "x", "name": "X"}}]),
                "feature 1 (id \"x\"): geometry is missing",
            ),
            (json!(["place"]), "feature 1: is not a GeoJSON Feature, a JSON object"),
        ];
        for (features, message) in cases {
            assert_eq!(parse(features.clone()).err().as_deref(), Some(message), "{features}");
        }
        for (text, message) in [
            ("{", "not JSON"),
            ("[]", "expected a GeoJSON FeatureCollection, a JSON object"),
            (
                "{\"type\": \"Feature\"}",
                "expected a GeoJSON FeatureCollection (\"type\": \"FeatureCollection\")",
            ),
            ("{\"type\": \"FeatureCollection\"}", "a FeatureCollection needs a \"features\" list"),
            (
                "{\"type\": \"FeatureCollection\", \"features\": [], \"attribution\": [{\"source\": \"x\"}]}",
                "attribution item 1: each credit needs a source, a credit and a licence, as strings",
            ),
            (
                "{\"type\": \"FeatureCollection\", \"features\": [], \"attribution\": \"x\"}",
                "attribution is a list of credits",
            ),
        ] {
            assert!(PlaceList::parse(text, "t").err().is_some_and(|e| e.starts_with(message)), "{text}");
        }
    }

    #[test]
    fn the_bins_spread_places_along_the_line() {
        // Eight places crowded at the start and one at the end, a limit of 2:
        // the end isn't crowded out.
        let mut features: Vec<Value> = (0..8)
            .map(|i| point(&format!("c{i}"), "Crowd", [0.0001 * f64::from(i), 0.0001], json!({"sightseeing": 9})))
            .collect();
        features.push(point("end", "End", [0.0199, 0.0001], json!({"sightseeing": 7})));
        let list = parse(json!(features)).unwrap();
        let every = PlaceFilter::default();
        let mut a = ask(&every, &[]);
        a.limit = 2;
        let found = list.along(&[[0.0, 0.0], [0.02, 0.0]], &a).unwrap().unwrap().found.unwrap();
        let ids: Vec<_> = found.places.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["c0", "end"]);
    }
}
