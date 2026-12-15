//! Map areas for walks, worked out once for the whole graph:
//! - **parks:** parks, gardens, nature reserves, commons, recreation grounds
//!   (`leisure=` or `landuse=recreation_ground`), dog parks, cemeteries,
//!   village greens and grave yards, 2,000 m² and up;
//! - **vibrant:** blocks with places worth walking past (shops, places to eat
//!   and drink, libraries, theatres, cinemas, museums, galleries...): a
//!   100 m cell with places of its own whose 3x3 neighbourhood has 8 or more;
//! - **busy:** busy streets, and the ways that run beside one, within 13 m of
//!   its line for at least half their length; asking for half the length keeps
//!   a side street's sidewalk ending at a busy street out, and crossings never
//!   count.
//! - **sights:** a stretch within 40 m of a sight worth a detour (detourScore
//!   4 or more) is graded by the best one's score.
//!
//! Parks and places are read directly from the OSM extract (`read_extract`)
//! via `sidewinder_osm` and its multipolygon assembler (`sidewinder_osm::area`).
//! Each stretch gets a byte of flags (`graph::AREA_*`), kept beside the graph
//! (`<graph>.areas`).
//!
//! With the region's places (`PlacesAreas`, the "areas places" file the
//! places build publishes), Explore's and wander's vibrant blocks
//! (AREA_VIBRANT_EXPLORE) count only independent places worth a look
//! (quality 3 or more, not a chain) of the vibrant kinds, so a strip mall of
//! chains isn't Cherokee Street; and sights come from them. Every other model
//! keeps the extract's count (AREA_VIBRANT). Without the file, or with one
//! that has no such places, Explore's vibrant blocks are the extract's too,
//! and no stretch has a sight.

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde_json::Value;
use sidewinder_core::geo::{interpolate, longitude_delta, to_deg, unwrap_longitude, wrap_longitude};
use sidewinder_core::graph::{self, AREA_BUSY, AREA_PARK, AREA_SIGHT_SHIFT, AREA_VIBRANT, AREA_VIBRANT_EXPLORE, Graph, SIGHT_REACH_M, Sight};
use sidewinder_core::kinds::{BUSY, RoadClass};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;

use sidewinder_osm::area::{self, Location};
use sidewinder_osm::pbf::{Pbf, Ty};

const PARK_LEISURE: &[&str] = &["park", "garden", "nature_reserve", "common", "recreation_ground", "dog_park"];
const PLACE_AMENITIES: &[&str] = &[
    "restaurant",
    "cafe",
    "bar",
    "pub",
    "fast_food",
    "ice_cream",
    "biergarten",
    "food_court",
    "marketplace",
    "library",
    "theatre",
    "cinema",
    "arts_centre",
    "nightclub",
];
/// The grid places are counted on: about 100 m across in the middle latitudes.
const CELL_LNG: f64 = 0.00125;
const CELL_LAT: f64 = 0.001;
/// A cell is vibrant when it and the eight around it have this many places.
const VIBRANT_MIN: u32 = 8;
/// ...or this many independent places worth a look, counted from the
/// region's places (`PlacesAreas`). Calibrated on St. Louis so the share of
/// vibrant stretches stays at ~5.0%, shifting blocks from chain strips to main streets.
pub const VIBRANT_MIN_PLACES: u32 = 5;
const MIN_PARK_M2: f64 = 2000.0;
/// A busy street and its sidewalks: this far either side of its line.
const BUSY_HALF_WIDTH_M: f64 = 13.0;
/// Stretches are looked at every this many metres.
const SAMPLE_M: f64 = 10.0;
/// Parks are found through a two-level grid: 0.01° cells for ordinary parks and
/// 0.25° coarse cells for large national parks/reserves, spilling to linear bbox
/// scans only for pathological polygons larger than ~16° x 16°.
const PARK_CELL: f64 = 0.01;
const PARK_COARSE_CELL: f64 = 0.25;
const MAX_FINE_PARK_CELLS: usize = 4_096;
const MAX_TOTAL_FINE_CELLS: usize = 25_000_000;
const MAX_COARSE_PARK_CELLS: usize = 4_096;
const MAX_TOTAL_COARSE_CELLS: usize = 10_000_000;
/// Busy streets are found through a grid of cells this many degrees across (about 50 m).
const BUSY_CELL: f64 = 0.0005;

/// What the areas read of an OSM object's tags.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AreaTags {
    pub leisure: Option<String>,
    pub landuse: Option<String>,
    pub amenity: Option<String>,
    pub shop: Option<String>,
    pub tourism: Option<String>,
    pub name: Option<String>,
}

impl AreaTags {
    fn set(&mut self, k: &str, v: &str) {
        let slot = match k {
            "leisure" => &mut self.leisure,
            "landuse" => &mut self.landuse,
            "amenity" => &mut self.amenity,
            "shop" => &mut self.shop,
            "tourism" => &mut self.tourism,
            "name" => &mut self.name,
            _ => return,
        };
        *slot = Some(v.to_string());
    }

    /// A park, garden, cemetery and the like (osmium's filter took these
    /// from ways and relations, and grave yards from ways alone).
    pub fn park(&self) -> bool {
        self.leisure.as_deref().is_some_and(|v| PARK_LEISURE.contains(&v))
            || matches!(self.landuse.as_deref(), Some("cemetery" | "village_green" | "recreation_ground"))
            || self.amenity.as_deref() == Some("grave_yard")
    }

    /// A shop, a place to eat or drink, a museum... (any shop: a vacant one
    /// is read, then not counted).
    pub fn place(&self) -> bool {
        self.shop.is_some()
            || self.amenity.as_deref().is_some_and(|v| PLACE_AMENITIES.contains(&v))
            || matches!(self.tourism.as_deref(), Some("museum" | "gallery"))
    }
}

/// A feature's shape, in degrees: `[lon, lat]`, rings closed.
#[derive(Clone, Debug, PartialEq)]
pub enum Geometry {
    Point([f64; 2]),
    Line(Vec<[f64; 2]>),
    /// Each polygon its outer ring, then its holes.
    Polygons(Vec<Vec<Vec<[f64; 2]>>>),
    Other,
}

/// An OSM object as the areas read it: osmium's export of it, a line of
/// `extract`'s GeoJSON, or what `read_extract` makes of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Feature {
    /// The object: its kind and id (osmium's `@type` and `@id`), where known.
    pub kind: Option<Ty>,
    pub id: Option<i64>,
    pub tags: AreaTags,
    pub geometry: Geometry,
}

impl Feature {
    /// A line of osmium's GeoJSON.
    fn from_geojson(feature: &Value) -> Feature {
        let props = &feature["properties"];
        let mut tags = AreaTags::default();
        if let Some(m) = props.as_object() {
            for (k, v) in m {
                if let Some(v) = v.as_str() {
                    tags.set(k, v);
                }
            }
        }
        let kind = match props["@type"].as_str() {
            Some("node") => Some(Ty::Node),
            Some("way") => Some(Ty::Way),
            Some("relation") => Some(Ty::Relation),
            _ => None,
        };
        let g = &feature["geometry"];
        let c = &g["coordinates"];
        let polygon = |p: &Value| p.as_array().map(|rings| rings.iter().map(points).collect::<Vec<_>>()).unwrap_or_default();
        let geometry = match g["type"].as_str() {
            Some("Point") => match (c[0].as_f64(), c[1].as_f64()) {
                (Some(x), Some(y)) => Geometry::Point([x, y]),
                _ => Geometry::Other,
            },
            Some("LineString") => Geometry::Line(points(c)),
            Some("Polygon") => Geometry::Polygons(vec![polygon(c)]),
            Some("MultiPolygon") => Geometry::Polygons(c.as_array().map(|ps| ps.iter().map(polygon).collect()).unwrap_or_default()),
            _ => Geometry::Other,
        };
        Feature {
            kind,
            id: props["@id"].as_i64(),
            tags,
            geometry,
        }
    }
}

/// osmium's GeoJSON lines (`extract`), as features.
pub fn read_features(path: &Path) -> Result<Vec<Feature>> {
    let f = std::io::BufReader::new(std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?);
    let mut features = Vec::new();
    for line in f.lines() {
        let line = line?;
        let line = line.trim_start_matches('\u{1e}').trim();
        if line.is_empty() {
            continue;
        }
        features.push(Feature::from_geojson(&serde_json::from_str(line)?));
    }
    Ok(features)
}

/// A place in degrees, as osmium writes it: its 1e-7 degrees as a decimal,
/// which reads back as this division, rounded once.
fn degrees(l: Location) -> [f64; 2] {
    [l[0] as f64 / 1e7, l[1] as f64 / 1e7]
}

/// What `read_extract` found and made, for the build's log.
#[derive(Debug, Default)]
pub struct ExtractStats {
    pub nodes: usize,
    pub ways: usize,
    pub relations: usize,
    /// Areas from closed ways and from relations, and those that made none
    /// (by why: crossing or overlapping segments, a ring left open, nothing
    /// left; and relations missing a member or a node).
    pub way_areas: usize,
    pub relation_areas: usize,
    pub invalid: [usize; 3],
    pub incomplete: usize,
    /// Each that made none, and why.
    pub none: Vec<(Ty, i64, area::Problem)>,
}

/// Parks and places from an extract, as osmium tags-filter and export gave
/// them (`extract`): the matching nodes as points; the matching ways as
/// lines (but closed ways tagged area=yes) and, when closed, as areas (but
/// those tagged area=no); and the matching multipolygon and boundary
/// relations as areas. In the file's order, nodes, then ways (each line
/// before its area), then relations. An area that can't be assembled, a way
/// or relation missing a node or a member, makes nothing, as with osmium.
pub fn read_extract(pbf: &Path) -> Result<(Vec<Feature>, ExtractStats)> {
    let pbf_path = pbf;
    let pbf = Pbf::open(pbf)?;
    let ranges = pbf.ranges()?;
    ranges.cover(pbf.len()).with_context(|| pbf_path.display().to_string())?;
    let mut stats = ExtractStats::default();
    let tags_of = |block: &sidewinder_osm::Block, t: sidewinder_osm::pbf::TagIdx| -> Result<(AreaTags, Option<String>, Option<String>)> {
        let mut tags = AreaTags::default();
        let (mut kind, mut area) = (None, None);
        for kv in block.tags(t) {
            let (k, v) = kv?;
            match k {
                "type" => kind = Some(v.to_string()),
                "area" => area = Some(v.to_string()),
                _ => tags.set(k, v),
            }
        }
        Ok((tags, kind, area))
    };
    // Relations: parks drawn as multipolygons (or boundaries).
    let relations: Vec<(i64, AreaTags, Vec<i64>)> = pbf
        .each(ranges.relations.clone(), |seq, block| {
            let mut out = Vec::new();
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            block
                .relations(|r| {
                    let (tags, kind, _) = tags_of(block, r.tags).with_context(|| format!("relation {}", r.id))?;
                    let matched = tags.leisure.as_deref().is_some_and(|v| PARK_LEISURE.contains(&v))
                        || matches!(tags.landuse.as_deref(), Some("cemetery" | "village_green" | "recreation_ground"));
                    if matched && matches!(kind.as_deref(), Some("multipolygon" | "boundary")) {
                        // Each member way once: osmium draws a way listed
                        // twice once, rather than cancelling it out.
                        let (mut ways, mut seen) = (Vec::new(), HashSet::new());
                        for m in r.members() {
                            let m = m?;
                            if m.kind == Ty::Way && seen.insert(m.id) {
                                ways.push(m.id);
                            }
                        }
                        if !ways.is_empty() {
                            out.push((r.id, tags, ways));
                        }
                    }
                    Ok(())
                })
                .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
            Ok(out)
        })?
        .into_iter()
        .flatten()
        .collect();
    let mut members: Vec<i64> = relations.iter().flat_map(|r| r.2.iter().copied()).collect();
    members.sort_unstable();
    members.dedup();
    // Ways: those matching, and every member of those relations.
    type Way = (i64, Option<(AreaTags, Option<String>)>, Vec<i64>);
    let ways: Vec<Way> = pbf
        .each(ranges.ways.clone(), |seq, block| {
            let mut out = Vec::new();
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            block
                .ways(|w| {
                    let member = members.binary_search(&w.id).is_ok();
                    let (tags, _, area) = tags_of(block, w.tags).with_context(|| format!("way {}", w.id))?;
                    let matched = tags.park() || tags.place();
                    if matched || member {
                        out.push((w.id, matched.then_some((tags, area)), sidewinder_osm::pbf::refs(w.refs)?));
                    }
                    Ok(())
                })
                .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
            Ok(out)
        })?
        .into_iter()
        .flatten()
        .collect();
    // Nodes: where those ways' nodes are, and the places drawn as points.
    let mut wanted: Vec<i64> = ways.iter().flat_map(|w| w.2.iter().copied()).collect();
    wanted.par_sort_unstable();
    wanted.dedup();
    type Found = (Vec<(usize, Location)>, Vec<(i64, AreaTags, Location)>);
    let found: Vec<Found> = pbf.each(ranges.nodes.clone(), |seq, block| {
        let (mut at, mut points) = (Vec::new(), Vec::new());
        let (mut from, mut last) = (0, i64::MIN);
        ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
        block
            .nodes(|id, lon, lat, node_tags| {
                // A block's nodes come by id: each search starts where the
                // last ended (from the start again if one doesn't).
                if id < last {
                    from = 0;
                }
                last = id;
                let i = from + wanted[from..].partition_point(|&x| x < id);
                if wanted.get(i) == Some(&id) {
                    at.push((i, [lon, lat]));
                }
                from = i;
                let mut tags = AreaTags::default();
                let mut any = false;
                for kv in block.tags(node_tags) {
                    let (k, v) = kv.with_context(|| format!("node {id}"))?;
                    tags.set(k, v);
                    any = true;
                }
                if any && tags.place() {
                    points.push((id, tags, [lon, lat]));
                }
                Ok(())
            })
            .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
        Ok((at, points))
    })?;
    let mut locations: Vec<Option<Location>> = vec![None; wanted.len()];
    let mut features = Vec::new();
    for (at, points) in found {
        for (i, l) in at {
            locations[i] = Some(l);
        }
        for (id, tags, l) in points {
            stats.nodes += 1;
            features.push(Feature {
                kind: Some(Ty::Node),
                id: Some(id),
                tags,
                geometry: Geometry::Point(degrees(l)),
            });
        }
    }
    let line_of = |refs: &[i64]| -> Option<Vec<Location>> { refs.iter().map(|id| wanted.binary_search(id).ok().and_then(|i| locations[i])).collect() };
    let polygons = |p: Vec<area::Polygon>| -> Geometry {
        Geometry::Polygons(
            p.into_iter()
                .map(|p| std::iter::once(p.outer).chain(p.inners).map(|r| r.into_iter().map(degrees).collect()).collect())
                .collect(),
        )
    };
    let note = |stats: &mut ExtractStats, kind: Ty, id: i64, e: area::Problem| {
        stats.none.push((kind, id, e));
        stats.invalid[match e {
            area::Problem::Intersection => 0,
            area::Problem::Open => 1,
            area::Problem::Empty => 2,
        }] += 1;
    };
    for (id, matched, refs) in &ways {
        let Some((tags, area_tag)) = matched else { continue };
        stats.ways += 1;
        // A way missing a node is neither a line nor an area.
        let Some(line) = line_of(refs) else { continue };
        let closed = line.first() == line.last();
        let area_tag = area_tag.as_deref();
        // A line of every node, as osmium's export writes it (two nodes in
        // one place in a row are two points).
        if !(closed && area_tag == Some("yes")) && line.len() >= 2 {
            features.push(Feature {
                kind: Some(Ty::Way),
                id: Some(*id),
                tags: tags.clone(),
                geometry: Geometry::Line(line.iter().map(|&l| degrees(l)).collect()),
            });
        }
        // osmium makes areas of closed ways of four nodes or more.
        if closed && refs.len() > 3 && area_tag != Some("no") {
            match area::assemble([line.as_slice()]) {
                Ok(p) => {
                    stats.way_areas += 1;
                    features.push(Feature {
                        kind: Some(Ty::Way),
                        id: Some(*id),
                        tags: tags.clone(),
                        geometry: polygons(p),
                    });
                }
                Err(e) => note(&mut stats, Ty::Way, *id, e),
            }
        }
    }
    let way_index: HashMap<i64, usize> = ways.iter().enumerate().map(|(i, w)| (w.0, i)).collect();
    for (id, tags, member_ways) in relations {
        stats.relations += 1;
        let lines: Option<Vec<Vec<Location>>> = member_ways.iter().map(|w| way_index.get(w).and_then(|&i| line_of(&ways[i].2))).collect();
        let Some(lines) = lines else {
            stats.incomplete += 1;
            continue;
        };
        match area::assemble(lines.iter().map(Vec::as_slice)) {
            Ok(p) => {
                stats.relation_areas += 1;
                features.push(Feature {
                    kind: Some(Ty::Relation),
                    id: Some(id),
                    tags,
                    geometry: polygons(p),
                });
            }
            Err(e) => note(&mut stats, Ty::Relation, id, e),
        }
    }
    Ok((features, stats))
}

/// One park polygon. Holes belong only to this outer, so a separate polygon
/// (including an island in a hole) can still contain the point.
struct Park {
    outer: Vec<[f64; 2]>,
    holes: Vec<Vec<[f64; 2]>>,
    bbox: [f64; 4],
}

pub struct Areas {
    pub named_parks: Vec<sidewinder_core::parks::Park>,
    polygons: Vec<Park>,
    /// Polygons whose box reaches into each PARK_CELL (0.01°) cell.
    park_grid: HashMap<(i32, i32), Vec<u32>>,
    /// Larger polygons whose box reaches into each PARK_COARSE_CELL (0.25°) cell.
    coarse_park_grid: HashMap<(i32, i32), Vec<u32>>,
    /// Pathologically oversized parks (past the coarse cell budget) checked directly by bbox.
    big: Vec<u32>,
    /// Vibrant cells by the extract's count, which every model but Explore
    /// and wander reads (AREA_VIBRANT),
    vibrant: HashSet<(i64, i64)>,
    /// and by the places' count, Explore's and wander's (AREA_VIBRANT_EXPLORE);
    /// None without places, when theirs are the extract's.
    vibrant_explore: Option<HashSet<(i64, i64)>>,
    pub parks: usize,
    /// Places in the extract (shops, eateries...), as a client counts them.
    pub places: usize,
    /// What Explore's vibrant blocks were counted from: "places" or "osm".
    pub vibrant_from: &'static str,
    /// The places counted for Explore's vibrant blocks, from whichever source.
    pub vibrant_places: usize,
    /// Sights worth a detour, and those by SIGHT_CELL cell.
    pub sights: Vec<Sight>,
    sight_grid: HashMap<(i64, i64), Vec<u32>>,
    /// The 3x3 neighbourhood sums of the count Explore's vibrant blocks are
    /// counted from (the places' or the extract's), by cell, where not 0:
    /// what `vibrance` grades (#151),
    vibrance_sums: HashMap<(i64, i64), u32>,
    /// and the threshold that count's yes/no flag uses (VIBRANT_MIN_PLACES
    /// or VIBRANT_MIN).
    pub vibrance_min: u32,
}

// ---------------------------------------------------------------- places
/// The "areas places" file: what the map's areas need from a places snapshot.
pub const PLACES_AREAS_MAGIC: &[u8; 8] = b"SWPLAC04";
pub const PLACES_AREAS_FORMAT: u64 = 4;
/// The vibrant places section and meta count key.
pub const PLACES_AREAS_VIBRANT: &str = "vibrant";

/// Sights worth a detour, and the independent places worth a look of the
/// vibrant kinds, with what they came from.
#[derive(Default)]
pub struct PlacesAreas {
    pub sights: Vec<Sight>,
    /// Degrees times 1e7, as the graph's points.
    pub vibrant: Vec<[i32; 2]>,
    pub meta: Value,
}

impl PlacesAreas {
    pub fn write(&self, path: &Path) -> Result<u64> {
        let mut meta = self.meta.clone();
        if !meta.is_object() {
            meta = serde_json::json!({});
        }
        meta["format"] = PLACES_AREAS_FORMAT.into();
        meta["sights"] = self.sights.len().into();
        meta[PLACES_AREAS_VIBRANT] = self.vibrant.len().into();
        let meta = serde_json::to_vec(&meta)?;
        sidewinder_core::sections::write_atomic(
            path,
            PLACES_AREAS_MAGIC,
            &[
                ("meta", &meta),
                ("sights", bytemuck::cast_slice(&self.sights)),
                (PLACES_AREAS_VIBRANT, bytemuck::cast_slice(&self.vibrant)),
            ],
        )
    }

    /// The file, checked: its format, its counts, and every point on Earth.
    pub fn read(path: &Path) -> Result<PlacesAreas> {
        let secs = sidewinder_core::sections::MappedSections::open(path, PLACES_AREAS_MAGIC)?;
        let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?).context("its meta")?;
        if meta["format"].as_u64() != Some(PLACES_AREAS_FORMAT) {
            bail!("{}: format {} (this build reads {PLACES_AREAS_FORMAT})", path.display(), meta["format"]);
        }
        let vibrant = secs.get(PLACES_AREAS_VIBRANT).context("no vibrant places")?;
        let sights = secs.get("sights").context("no sights")?;
        if sights.len() % std::mem::size_of::<Sight>() != 0 || vibrant.len() % std::mem::size_of::<[i32; 2]>() != 0 {
            bail!("{}: truncated sections", path.display());
        }
        let misaligned = |e| anyhow::anyhow!("{}: misaligned section ({e:?})", path.display());
        let sights: Vec<Sight> = if sights.is_empty() {
            Vec::new()
        } else {
            bytemuck::try_cast_slice(sights).map_err(misaligned)?.to_vec()
        };
        let vibrant: Vec<[i32; 2]> = if vibrant.is_empty() {
            Vec::new()
        } else {
            bytemuck::try_cast_slice(vibrant).map_err(misaligned)?.to_vec()
        };
        let vibrant_n = meta.get(PLACES_AREAS_VIBRANT).and_then(Value::as_u64);
        if meta["sights"].as_u64() != Some(sights.len() as u64) || vibrant_n != Some(vibrant.len() as u64) {
            bail!("{}: counts differ from its meta", path.display());
        }
        let on_earth = |lon: i32, lat: i32| (-1_800_000_000..=1_800_000_000).contains(&lon) && (-900_000_000..=900_000_000).contains(&lat);
        if !sights.iter().all(|s| on_earth(s.lon, s.lat)) || !vibrant.iter().all(|p| on_earth(p[0], p[1])) {
            bail!("{}: a point off the map", path.display());
        }
        Ok(PlacesAreas { sights, vibrant, meta })
    }
}

/// The sights grid: cells this many degrees across (about 55 m of latitude).
const SIGHT_CELL: f64 = 0.0005;

fn sight_cell(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / SIGHT_CELL).floor() as i64, (360.0 / SIGHT_CELL) as i64),
        (p[1] / SIGHT_CELL).floor() as i64,
    )
}

fn ring_area_m2(ring: &[[f64; 2]], lat: f64) -> f64 {
    let (kx, ky) = (111_320.0 * lat.to_radians().cos(), 110_540.0);
    // Subtract a local origin before the shoelace sum, keeping small net
    // areas accurate even far from longitude/latitude zero.
    let [x, y] = ring[0];
    let mut s = 0.0;
    for w in ring.windows(2) {
        s += (longitude_delta(x, w[0][0]) * kx) * ((w[1][1] - y) * ky) - (longitude_delta(x, w[1][0]) * kx) * ((w[0][1] - y) * ky);
    }
    s.abs() / 2.0
}

fn points(v: &Value) -> Vec<[f64; 2]> {
    v.as_array()
        .map(|a| a.iter().filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?])).collect())
        .unwrap_or_default()
}

/// Keep each outer and its inner rings together, as assembled.
fn park_polygons(geometry: &Geometry) -> Vec<Park> {
    polygons_above(geometry, MIN_PARK_M2)
}

fn polygons_above(geometry: &Geometry, minimum: f64) -> Vec<Park> {
    let Geometry::Polygons(polygons) = geometry else {
        return Vec::new();
    };
    polygons
        .iter()
        .filter_map(|p| {
            let (outer, holes) = p.split_first()?;
            let mut outer = outer.clone();
            if outer.len() < 4 {
                return None;
            }
            // Ray casting, boxes and holes share one continuous local frame.
            let origin = outer[0][0];
            for p in &mut outer {
                p[0] = unwrap_longitude(origin, p[0]);
            }
            let holes: Vec<_> = holes
                .iter()
                .filter(|r| r.len() >= 4)
                .cloned()
                .map(|mut r| {
                    for p in &mut r {
                        p[0] = unwrap_longitude(origin, p[0]);
                    }
                    r
                })
                .collect();
            let lat = outer.iter().map(|p| p[1]).sum::<f64>() / outer.len() as f64;
            let area = ring_area_m2(&outer, lat) - holes.iter().map(|r| ring_area_m2(r, lat)).sum::<f64>();
            if area < minimum {
                return None;
            }
            let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
            for p in &outer {
                bbox = [bbox[0].min(p[0]), bbox[1].min(p[1]), bbox[2].max(p[0]), bbox[3].max(p[1])];
            }
            Some(Park { outer, holes, bbox })
        })
        .collect()
}

/// Where a place is: a point, or the middle of its outline.
fn centre(geometry: &Geometry) -> Option<[f64; 2]> {
    let pts = match geometry {
        Geometry::Point(p) => vec![*p],
        Geometry::Line(l) => l.clone(),
        Geometry::Polygons(p) => p.first()?.first()?.clone(),
        Geometry::Other => return None,
    };
    if pts.is_empty() {
        return None;
    }
    let n = pts.len() as f64;
    Some([
        wrap_longitude(pts.iter().map(|p| unwrap_longitude(pts[0][0], p[0])).sum::<f64>() / n),
        pts.iter().map(|p| p[1]).sum::<f64>() / n,
    ])
}

fn wrap_cell(x: i64, period: i64) -> i64 {
    (x + period / 2).rem_euclid(period) - period / 2
}

/// Explore's vibrant blocks come from the places only when they find at
/// least this share of the extract's vibrant cells. Below it the region's
/// places are too thin for the map (few places reach quality 3, or the places
/// cover less than the map), and Explore keeps the extract's blocks rather than
/// lose most of them (review of #128 stage 3).
const PLACES_VIBRANT_MIN_SHARE: f64 = 0.5;

fn places_enough(osm_cells: usize, places_cells: usize) -> bool {
    osm_cells == 0 || places_cells as f64 >= PLACES_VIBRANT_MIN_SHARE * osm_cells as f64
}

/// A cell with places of its own is vibrant when its 3x3 neighbourhood has
/// at least `min`: an empty cell beside a busy
/// block isn't vibrant itself.
fn vibrant_cells(counts: &HashMap<(i64, i64), u32>, min: u32) -> HashSet<(i64, i64)> {
    counts
        .keys()
        .copied()
        .filter(|&(i, j)| {
            let around: u32 = (i - 1..=i + 1)
                .flat_map(|a| (j - 1..=j + 1).map(move |b| (wrap_cell(a, (360.0 / CELL_LNG) as i64), b)))
                .filter_map(|k| counts.get(&k))
                .sum();
            around >= min
        })
        .collect()
}

fn cell_of(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / CELL_LNG).floor() as i64, (360.0 / CELL_LNG) as i64),
        (p[1] / CELL_LAT).floor() as i64,
    )
}

impl Areas {
    /// Parks and places from osmium's GeoJSON lines (`extract`).
    pub fn read(path: &Path) -> Result<Areas> {
        Areas::read_with(path, None)
    }

    /// The same, with the region's places when there are some: vibrant
    /// blocks from its independent places, and its sights.
    pub fn read_with(path: &Path, places: Option<&PlacesAreas>) -> Result<Areas> {
        Areas::read_tuned(path, places, VIBRANT_MIN_PLACES)
    }

    /// The same with another vibrant threshold for the places' count, for measuring it.
    pub fn read_tuned(path: &Path, places: Option<&PlacesAreas>, vibrant_min_places: u32) -> Result<Areas> {
        Ok(Areas::from_features(&read_features(path)?, places, vibrant_min_places))
    }

    /// Parks and places read from an extract (`read_extract`), with the
    /// region's places when there are some.
    pub fn from_extract(pbf: &Path, places: Option<&PlacesAreas>) -> Result<(Areas, ExtractStats)> {
        let (features, stats) = read_extract(pbf)?;
        Ok((Areas::from_features(&features, places, VIBRANT_MIN_PLACES), stats))
    }

    /// Parks and places from their features, in order.
    pub fn from_features(features: &[Feature], places: Option<&PlacesAreas>, vibrant_min_places: u32) -> Areas {
        let mut polygons = Vec::new();
        let mut named_parks = Vec::new();
        let mut counts: HashMap<(i64, i64), u32> = HashMap::new();
        let mut places_n = 0;
        let mut counted: HashSet<(Ty, i64)> = HashSet::new();
        for feature in features {
            let tags = &feature.tags;
            let park = tags.park();
            let place = tags.shop.as_deref().is_some_and(|v| v != "vacant" && v != "no")
                || tags.amenity.as_deref().is_some_and(|v| PLACE_AMENITIES.contains(&v))
                || matches!(tags.tourism.as_deref(), Some("museum" | "gallery"));
            if tags.leisure.as_deref() == Some("park")
                && let Some(name) = tags.name.as_deref().map(str::trim).filter(|n| !n.is_empty())
            {
                named_parks.extend(polygons_above(&feature.geometry, 0.0).into_iter().map(|p| sidewinder_core::parks::Park {
                    name: name.to_owned(),
                    outer: p.outer,
                    holes: p.holes,
                }));
            }
            if park {
                polygons.extend(park_polygons(&feature.geometry));
            }
            // A park can be a place too (a market on a green), as a client
            // counts them: its two queries don't exclude each other, and its
            // places are nodes and ways only.
            if place
                && feature.kind != Some(Ty::Relation)
                && let Some(c) = centre(&feature.geometry)
            {
                // A shop drawn as a building comes as a line and as an area: once.
                if let (Some(kind), Some(id)) = (feature.kind, feature.id)
                    && !counted.insert((kind, id))
                {
                    continue;
                }
                *counts.entry(cell_of(c)).or_default() += 1;
                places_n += 1;
            }
        }
        let mut park_grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut coarse_park_grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut big: Vec<u32> = Vec::new();
        let mut total_fine_cells: usize = 0;
        let mut total_coarse_cells: usize = 0;
        let grid_bounds = |bbox: [f64; 4], step: f64, max_cells: usize| -> Option<(i64, i64, i64, i64, usize)> {
            let (x0, x1) = ((bbox[0] / step).floor(), (bbox[2] / step).floor());
            let (y0, y1) = ((bbox[1] / step).floor(), (bbox[3] / step).floor());
            let nx = x1 - x0 + 1.0;
            let ny = y1 - y0 + 1.0;
            if nx.is_finite() && ny.is_finite() && nx >= 0.0 && ny >= 0.0 {
                let prod = nx * ny;
                if prod <= max_cells as f64 {
                    return Some((x0 as i64, x1 as i64, y0 as i64, y1 as i64, prod as usize));
                }
            }
            None
        };
        let fine_period = (360.0 / PARK_CELL) as i64;
        let coarse_period = (360.0 / PARK_COARSE_CELL) as i64;
        for (i, r) in polygons.iter().enumerate() {
            if let Some((x0, x1, y0, y1, n)) =
                grid_bounds(r.bbox, PARK_CELL, MAX_FINE_PARK_CELLS).filter(|&(_, _, _, _, n)| total_fine_cells.saturating_add(n) <= MAX_TOTAL_FINE_CELLS)
            {
                total_fine_cells += n;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        park_grid.entry((wrap_cell(x, fine_period) as i32, y as i32)).or_default().push(i as u32);
                    }
                }
            } else if let Some((x0, x1, y0, y1, n)) = grid_bounds(r.bbox, PARK_COARSE_CELL, MAX_COARSE_PARK_CELLS)
                .filter(|&(_, _, _, _, n)| total_coarse_cells.saturating_add(n) <= MAX_TOTAL_COARSE_CELLS)
            {
                total_coarse_cells += n;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        coarse_park_grid
                            .entry((wrap_cell(x, coarse_period) as i32, y as i32))
                            .or_default()
                            .push(i as u32);
                    }
                }
            } else {
                big.push(i as u32);
            }
        }
        let vibrant = vibrant_cells(&counts, VIBRANT_MIN);
        let mut places_counts = None;
        // Explore's and wander's: the places' count, where there is one.
        let (vibrant_from, vibrant_places, vibrant_explore) = match places {
            Some(p) if !p.vibrant.is_empty() => {
                let mut counts: HashMap<(i64, i64), u32> = HashMap::new();
                for q in &p.vibrant {
                    *counts.entry(cell_of([to_deg(q[0]), to_deg(q[1])])).or_default() += 1;
                }
                let from_places = vibrant_cells(&counts, vibrant_min_places);
                if places_enough(vibrant.len(), from_places.len()) {
                    places_counts = Some(counts);
                    ("places", p.vibrant.len(), Some(from_places))
                } else {
                    ("osm (places thin)", places_n, None)
                }
            }
            _ => ("osm", places_n, None),
        };
        let (vibrance_sums, vibrance_min) = match &places_counts {
            Some(c) => (neighbourhood_sums(c), vibrant_min_places),
            None => (neighbourhood_sums(&counts), VIBRANT_MIN),
        };
        let sights: Vec<Sight> = places
            .map(|p| p.sights.iter().copied().filter(|s| graph::grade_of_score(s.score()) > 0).collect())
            .unwrap_or_default();
        let mut sight_grid: HashMap<(i64, i64), Vec<u32>> = HashMap::new();
        for (i, s) in sights.iter().enumerate() {
            sight_grid.entry(sight_cell([to_deg(s.lon), to_deg(s.lat)])).or_default().push(i as u32);
        }
        Areas {
            named_parks,
            parks: polygons.len(),
            polygons,
            park_grid,
            coarse_park_grid,
            big,
            vibrant,
            vibrant_explore,
            places: places_n,
            vibrant_from,
            vibrant_places,
            sights,
            sight_grid,
            vibrance_sums,
            vibrance_min,
        }
    }

    /// On a vibrant block as Explore and wander count them: the places' count
    /// where the areas were made with it, else the extract's.
    pub fn is_vibrant_explore(&self, p: [f64; 2]) -> bool {
        match &self.vibrant_explore {
            Some(cells) => cells.contains(&cell_of(p)),
            None => self.is_vibrant(p),
        }
    }

    /// Explore's vibrant cells.
    pub fn vibrant_explore_cells(&self) -> usize {
        self.vibrant_explore.as_ref().map_or(self.vibrant.len(), HashSet::len)
    }

    /// The best grade of the sights within SIGHT_REACH_M of a point (0 for none).
    fn sight_grade(&self, p: [f64; 2]) -> u8 {
        if self.sight_grid.is_empty() {
            return 0;
        }
        let (kx, ky) = (111_320.0 * p[1].to_radians().cos().max(0.01), 110_540.0);
        let (dx, dy) = (SIGHT_REACH_M / kx, SIGHT_REACH_M / ky);
        let period = (360.0 / SIGHT_CELL) as i64;
        let (x0, y0) = sight_cell([p[0] - dx, p[1] - dy]);
        let (_, y1) = sight_cell([p[0] + dx, p[1] + dy]);
        // Cells to the east of x0, counted, so the date line needs no care.
        let span = ((2.0 * dx / SIGHT_CELL).ceil() as i64 + 1).min(period);
        let mut best = 0;
        for x in x0..=x0 + span {
            for y in y0..=y1 {
                let Some(ids) = self.sight_grid.get(&(wrap_cell(x, period), y)) else {
                    continue;
                };
                for &i in ids {
                    let s = &self.sights[i as usize];
                    let d = (longitude_delta(p[0], to_deg(s.lon)) * kx).hypot((to_deg(s.lat) - p[1]) * ky);
                    if d <= SIGHT_REACH_M {
                        best = best.max(graph::grade_of_score(s.score()));
                    }
                }
            }
        }
        best
    }

    fn contains_park(&self, i: u32, p: [f64; 2]) -> bool {
        let r = &self.polygons[i as usize];
        let p = [unwrap_longitude(r.outer[0][0], p[0]), p[1]];
        p[0] >= r.bbox[0] && p[0] <= r.bbox[2] && p[1] >= r.bbox[1] && p[1] <= r.bbox[3] && inside(&r.outer, p) && !r.holes.iter().any(|h| inside(h, p))
    }

    fn in_park(&self, p: [f64; 2]) -> bool {
        let fine = (
            wrap_cell((p[0] / PARK_CELL).floor() as i64, (360.0 / PARK_CELL) as i64) as i32,
            (p[1] / PARK_CELL).floor() as i32,
        );
        if self.park_grid.get(&fine).is_some_and(|ids| ids.iter().any(|&i| self.contains_park(i, p))) {
            return true;
        }
        if !self.coarse_park_grid.is_empty() {
            let coarse = (
                wrap_cell((p[0] / PARK_COARSE_CELL).floor() as i64, (360.0 / PARK_COARSE_CELL) as i64) as i32,
                (p[1] / PARK_COARSE_CELL).floor() as i32,
            );
            if self
                .coarse_park_grid
                .get(&coarse)
                .is_some_and(|ids| ids.iter().any(|&i| self.contains_park(i, p)))
            {
                return true;
            }
        }
        self.big.iter().any(|&i| self.contains_park(i, p))
    }

    pub fn is_vibrant(&self, p: [f64; 2]) -> bool {
        self.vibrant.contains(&cell_of(p))
    }

    pub fn vibrant_cells(&self) -> usize {
        self.vibrant.len()
    }

    fn explore_cells(&self) -> &HashSet<(i64, i64)> {
        self.vibrant_explore.as_ref().unwrap_or(&self.vibrant)
    }

    /// Explore's vibrant cells' south-west corners, in degrees.
    pub fn vibrant_corners(&self) -> Vec<[f64; 2]> {
        self.explore_cells().iter().map(|&(x, y)| [x as f64 * CELL_LNG, y as f64 * CELL_LAT]).collect()
    }

    /// Explore's vibrant cells whose south-west corner is in a box (west, south, east, north).
    pub fn vibrant_cells_in(&self, b: [f64; 4]) -> usize {
        let (w, s) = cell_of([b[0], b[1]]);
        let (e, n) = cell_of([b[2], b[3]]);
        self.explore_cells().iter().filter(|&&(x, y)| x >= w && x <= e && y >= s && y <= n).count()
    }
}

/// Whether a point is inside a ring (crossings of a ray to the east).
fn inside(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    let mut odd = false;
    for w in ring.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]) {
            odd = !odd;
        }
    }
    odd
}

/// Points along a line every SAMPLE_M metres, its ends included.
fn samples(pts: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut out = vec![pts[0]];
    for w in pts.windows(2) {
        let d = sidewinder_core::geo::haversine(w[0], w[1]);
        let n = (d / SAMPLE_M).ceil().max(1.0) as usize;
        for k in 1..=n {
            let f = k as f64 / n as f64;
            out.push(interpolate(w[0], w[1], f));
        }
    }
    out
}

fn is_road(rc: RoadClass) -> bool {
    !(rc.is_path() || matches!(rc, RoadClass::Steps | RoadClass::Platform | RoadClass::Corridor | RoadClass::Bridleway))
}

/// Pieces of lines, listed under each grid cell their box reaches into: a
/// piece is a stretch and the number of its segment, and its ends are read
/// back from the graph when it's looked at. One sorted list, looked up by
/// binary search. (A map of lists, one per cell, holding copies of the ends,
/// took more than 60 GB for the US's named streets.)
struct Pieces {
    /// (cell, stretch, segment), sorted.
    list: Vec<(u64, u32, u32)>,
}

fn cell_key(x: i64, y: i64) -> u64 {
    ((x as i32 as u32 as u64) << 32) | y as i32 as u32 as u64
}

impl Pieces {
    /// Each segment of the stretches `keep` picks, under every cell of its
    /// box (`at` gives a point's cell).
    fn new<K, C>(g: &Graph, keep: K, at: C, wrap_x: Option<i64>) -> Pieces
    where
        K: Fn(usize) -> bool + Sync,
        C: Fn([i32; 2]) -> (i64, i64) + Sync,
    {
        let (keep, at) = (&keep, &at);
        let mut list: Vec<(u64, u32, u32)> = (0..g.n_edges())
            .into_par_iter()
            .filter(|&e| keep(e))
            .flat_map_iter(|e| {
                g.edge_points(e).windows(2).enumerate().flat_map(move |(i, w)| {
                    let (a, b) = (at(w[0]), at(w[1]));
                    let (mut lo, mut hi) = (a.0.min(b.0), a.0.max(b.0));
                    // Longitude cells are periodic for path names. A piece
                    // crossing ±180 belongs at the seam, not across the world.
                    if let Some(period) = wrap_x
                        && hi - lo > period / 2
                    {
                        (lo, hi) = (hi, lo + period);
                    }
                    (lo..=hi).flat_map(move |x| {
                        let x = wrap_x.map_or(x, |period| x.rem_euclid(period));
                        (a.1.min(b.1)..=a.1.max(b.1)).map(move |y| (cell_key(x, y), e as u32, i as u32))
                    })
                })
            })
            .collect();
        list.par_sort_unstable();
        Pieces { list }
    }

    /// The pieces under a cell: (cell, stretch, segment).
    fn at(&self, x: i64, y: i64) -> &[(u64, u32, u32)] {
        let k = cell_key(x, y);
        let lo = self.list.partition_point(|p| p.0 < k);
        let hi = lo + self.list[lo..].partition_point(|p| p.0 == k);
        &self.list[lo..hi]
    }
}

fn busy_cell(v: f64) -> i64 {
    (v / BUSY_CELL).floor() as i64
}

/// Grid cell window and longitude scale for `near_busy` around `p`.
/// Floors `cos(lat)` and clamps `dx` to `180.0` so polar latitudes stay bounded.
fn busy_reach(p: [f64; 2]) -> (f64, f64, i64, i64, i64, i64) {
    let kx = 111_320.0 * p[1].to_radians().cos().abs().max(1e-3);
    // The cells a piece within reach of p must pass through.
    let (dx, dy) = ((BUSY_HALF_WIDTH_M / kx).min(180.0), BUSY_HALF_WIDTH_M / 110_540.0);
    (kx, dx, busy_cell(p[0] - dx), busy_cell(p[0] + dx), busy_cell(p[1] - dy), busy_cell(p[1] + dy))
}

/// Each stretch's flags: busy, park, vibrant.
pub fn flags(g: &Graph, areas: &Areas) -> Vec<u8> {
    let deg = |p: [i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    let line = |e: usize| -> Vec<[f64; 2]> { g.street_points(e).iter().map(|&p| deg(p)).collect() };
    let busy_edge = |e: usize| {
        let w = g.way_of((e * 2) as u32);
        w.level == BUSY && is_road(w.rc())
    };
    // Busy streets' segments, by grid cell.
    let period = (360.0 / BUSY_CELL) as i64;
    let busy = Pieces::new(g, busy_edge, |p| (busy_cell(to_deg(p[0])), busy_cell(to_deg(p[1]))), Some(period));
    let near_busy = |p: [f64; 2], own: usize| -> bool {
        let (kx, _, x0, x1, y0, y1) = busy_reach(p);
        let ky = 110_540.0;
        (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y))).any(|(x, y)| {
            busy.at(x.rem_euclid(period), y).iter().any(|&(_, e, i)| {
                if e as usize == own {
                    return false;
                }
                let pts = g.edge_points(e as usize);
                let (a, b) = (deg(pts[i as usize]), deg(pts[i as usize + 1]));
                let (ax, ay) = (longitude_delta(p[0], a[0]) * kx, (a[1] - p[1]) * ky);
                let (bx, by) = (longitude_delta(p[0], b[0]) * kx, (b[1] - p[1]) * ky);
                let (vx, vy) = (bx - ax, by - ay);
                let l2 = vx * vx + vy * vy;
                let t = if l2 > 0.0 { (-(ax * vx + ay * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                (ax + t * vx).hypot(ay + t * vy) <= BUSY_HALF_WIDTH_M
            })
        })
    };
    (0..g.n_edges())
        .into_par_iter()
        .map(|e| {
            let w = g.way_of((e * 2) as u32);
            let pts = samples(&line(e));
            let mut f = 0u8;
            if pts.iter().any(|&p| areas.in_park(p)) {
                f |= AREA_PARK;
            }
            if pts.iter().any(|&p| areas.is_vibrant(p)) {
                f |= AREA_VIBRANT;
            }
            if pts.iter().any(|&p| areas.is_vibrant_explore(p)) {
                f |= AREA_VIBRANT_EXPLORE;
            }
            if !areas.sights.is_empty() {
                let grade = pts.iter().map(|&p| areas.sight_grade(p)).max().unwrap_or(0);
                f |= grade << AREA_SIGHT_SHIFT;
            }
            if busy_edge(e) {
                f |= AREA_BUSY;
            } else if !w.has2(graph::W2_CROSSING) {
                let near = pts.iter().filter(|&&p| near_busy(p, e)).count();
                if near * 2 >= pts.len() {
                    f |= AREA_BUSY;
                }
            }
            f
        })
        .collect()
}

// ---------------------------------------------------------------- vibrance
/// The 3x3 neighbourhood sums of a cell count: each cell's own count and
/// its eight neighbours', for every cell where it isn't 0.
fn neighbourhood_sums(counts: &HashMap<(i64, i64), u32>) -> HashMap<(i64, i64), u32> {
    let period = (360.0 / CELL_LNG) as i64;
    let mut out: HashMap<(i64, i64), u32> = HashMap::with_capacity(counts.len() * 4);
    for (&(i, j), &n) in counts {
        for a in i - 1..=i + 1 {
            for b in j - 1..=j + 1 {
                *out.entry((wrap_cell(a, period), b)).or_default() += n;
            }
        }
    }
    out
}

impl Areas {
    /// The vibrance count at a point (#151): the 3x3 neighbourhood sums of
    /// the vibrant places' count (the one Explore's blocks are counted
    /// from), taken at the cells' centres and blended between the four
    /// nearest, so it changes smoothly along a street rather than in steps
    /// at the cells' edges. At a cell's centre it is the count the yes/no
    /// flag compares with its threshold.
    pub fn vibrance_at(&self, p: [f64; 2]) -> f64 {
        if self.vibrance_sums.is_empty() {
            return 0.0;
        }
        let period = (360.0 / CELL_LNG) as i64;
        let (u, v) = (p[0] / CELL_LNG - 0.5, p[1] / CELL_LAT - 0.5);
        let (i, j) = (u.floor(), v.floor());
        let (fx, fy) = (u - i, v - j);
        let (i, j) = (i as i64, j as i64);
        let at = |a: i64, b: i64| f64::from(self.vibrance_sums.get(&(wrap_cell(a, period), b)).copied().unwrap_or(0));
        at(i, j) * (1.0 - fx) * (1.0 - fy) + at(i + 1, j) * fx * (1.0 - fy) + at(i, j + 1) * (1.0 - fx) * fy + at(i + 1, j + 1) * fx * fy
    }
}

/// Each stretch's vibrance count, coded (`graph::vibrance_code`): the mean
/// of `Areas::vibrance_at` over its points every SAMPLE_M metres; 0 where
/// there are no vibrant places near.
pub fn vibrance(g: &Graph, areas: &Areas) -> Vec<u8> {
    if areas.vibrance_sums.is_empty() {
        return vec![0; g.n_edges()];
    }
    let deg = |p: [i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    (0..g.n_edges())
        .into_par_iter()
        .map(|e| {
            let line: Vec<[f64; 2]> = g.street_points(e).iter().map(|&p| deg(p)).collect();
            let pts = samples(&line);
            let mean = pts.iter().map(|&p| areas.vibrance_at(p)).sum::<f64>() / pts.len() as f64;
            graph::vibrance_code(mean)
        })
        .collect()
}

// ---------------------------------------------------------------- paths' streets
/// A sidewalk is this close to its street's line (a wide boulevard's are furthest).
const BESIDE_M: f64 = 20.0;
/// ...and runs this close to its direction, in degrees.
const IN_LINE: f64 = 25.0;
/// A line this close to a street's runs along it, not across.
const MIN_CROSSING_ANGLE: f64 = 25.0;
/// Paths are looked at every this many metres for the street beside them.
const NAME_SAMPLE_M: f64 = 5.0;
/// Named streets are found through a grid of cells this many metres across.
const NAME_CELL_M: f64 = 50.0;
/// The sphere used by geo::haversine and the graph's stretch lengths.
const NAME_DEG_M: f64 = 6_371_008.8 * std::f64::consts::PI / 180.0;
/// Fixed longitude cells, about NAME_CELL_M wide at the equator. Queries
/// widen with latitude. An integer period keeps the cells joined at ±180.
const NAME_LNG_CELLS: i64 = (360.0 * NAME_DEG_M / NAME_CELL_M) as i64;

fn name_cell(p: [f64; 2]) -> (i64, i64) {
    (
        ((p[0] + 180.0) / 360.0 * NAME_LNG_CELLS as f64).floor() as i64,
        (p[1] * NAME_DEG_M / NAME_CELL_M).floor() as i64,
    )
}

fn wrap_lng(d: f64) -> f64 {
    (d + 180.0).rem_euclid(360.0) - 180.0
}

/// A shared tangent frame for a path segment and every street compared
/// with it. All distances, angles and credited lengths use these metres.
#[derive(Clone, Copy)]
struct NameFrame {
    origin: [f64; 2],
    kx: f64,
}

impl NameFrame {
    fn new(a: [f64; 2], b: [f64; 2]) -> Self {
        let lat = (a[1] + b[1]) / 2.0;
        Self {
            origin: [a[0], lat],
            kx: (NAME_DEG_M * lat.to_radians().cos()).max(1e-9),
        }
    }

    fn project(self, p: [f64; 2]) -> (f64, f64) {
        (wrap_lng(p[0] - self.origin[0]) * self.kx, (p[1] - self.origin[1]) * NAME_DEG_M)
    }

    fn unproject(self, p: (f64, f64)) -> [f64; 2] {
        [self.origin[0] + p.0 / self.kx, self.origin[1] + p.1 / NAME_DEG_M]
    }
}

/// A named street's piece, in the path segment's local frame, with the name.
#[derive(Clone, Copy)]
struct Named {
    a: (f64, f64),
    b: (f64, f64),
    name: u32,
}

fn is_named_street(g: &Graph, e: usize) -> bool {
    let w = g.way_of((e * 2) as u32);
    w.name != 0
        && !w.has2(graph::W2_AREA)
        && matches!(
            w.rc(),
            RoadClass::Trunk
                | RoadClass::Primary
                | RoadClass::Secondary
                | RoadClass::Tertiary
                | RoadClass::Unclassified
                | RoadClass::Residential
                | RoadClass::LivingStreet
                | RoadClass::Pedestrian
                | RoadClass::Service
        )
}

fn is_unnamed_path(g: &Graph, e: usize) -> bool {
    let w = g.way_of((e * 2) as u32);
    w.name == 0
        && matches!(
            w.rc(),
            RoadClass::Footway | RoadClass::Path | RoadClass::Cycleway | RoadClass::Pedestrian | RoadClass::Track
        )
}

/// The smallest angle between two directions, ignoring which way they run (0..90).
fn line_angle(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    let x = ((b.1 - a.1).atan2(b.0 - a.0) - (d.1 - c.1).atan2(d.0 - c.0)).to_degrees().abs() % 180.0;
    x.min(180.0 - x)
}

fn to_segment(p: (f64, f64), s: &Named) -> f64 {
    let (sx, sy) = (s.b.0 - s.a.0, s.b.1 - s.a.1);
    let l2 = (sx * sx + sy * sy).max(1e-12);
    let t = (((p.0 - s.a.0) * sx + (p.1 - s.a.1) * sy) / l2).clamp(0.0, 1.0);
    (p.0 - (s.a.0 + t * sx)).hypot(p.1 - (s.a.1 + t * sy))
}

/// Where a-b meets the street's piece, as a share along a-b.
fn intersect(a: (f64, f64), b: (f64, f64), s: &Named) -> Option<f64> {
    let (rx, ry) = (b.0 - a.0, b.1 - a.1);
    let (sx, sy) = (s.b.0 - s.a.0, s.b.1 - s.a.1);
    let denom = rx * sy - ry * sx;
    if denom.abs() < 1e-9 {
        return None;
    }
    let (qx, qy) = (s.a.0 - a.0, s.a.1 - a.1);
    let t = (qx * sy - qy * sx) / denom;
    let u = (qx * ry - qy * rx) / denom;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then_some(t)
}

/// What each unnamed path is to the named streets around it: the street it
/// runs beside for most of its length (and how far), and the first street
/// it crosses. A client's sidewalks.py, worked out per stretch at build.
pub fn path_names(g: &Graph) -> Vec<graph::PathName> {
    let deg = |p: [i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    let named = Pieces::new(g, |e| is_named_street(g, e), |p| name_cell(deg(p)), Some(NAME_LNG_CELLS));
    let named = &named;
    let mut out: Vec<graph::PathName> = (0..g.n_edges())
        .into_par_iter()
        .filter(|&e| is_unnamed_path(g, e))
        .filter_map(|e| {
            let pts = g.edge_points(e);
            let mut by_name: HashMap<u32, f64> = HashMap::new();
            let mut crosses = 0;
            for w in pts.windows(2) {
                let frame = NameFrame::new(deg(w[0]), deg(w[1]));
                let (a, b) = (frame.project(deg(w[0])), frame.project(deg(w[1])));
                let near = |p: (f64, f64), pad: f64| {
                    let p = frame.unproject(p);
                    let (dx, dy) = ((pad / frame.kx).min(180.0), pad / NAME_DEG_M);
                    let (lo, hi) = (name_cell([p[0] - dx, p[1] - dy]), name_cell([p[0] + dx, p[1] + dy]));
                    (lo.0..=hi.0)
                        .flat_map(move |x| (lo.1..=hi.1).map(move |y| (x, y)))
                        .flat_map(move |(x, y)| named.at(x.rem_euclid(NAME_LNG_CELLS), y))
                        .map(move |&(_, e, i)| {
                            let pts = g.edge_points(e as usize);
                            Named {
                                a: frame.project(deg(pts[i as usize])),
                                b: frame.project(deg(pts[i as usize + 1])),
                                name: g.way_of(e * 2).name,
                            }
                        })
                };
                let len = (b.0 - a.0).hypot(b.1 - a.1);
                if len == 0.0 {
                    continue;
                }
                let n = ((len / NAME_SAMPLE_M) as usize).max(1);
                for i in 0..n {
                    let t = (i as f64 + 0.5) / n as f64;
                    let p = (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1));
                    let best = near(p, BESIDE_M)
                        .filter(|s| line_angle(a, b, s.a, s.b) <= IN_LINE)
                        .map(|s| (to_segment(p, &s), s.name))
                        .filter(|&(d, _)| d <= BESIDE_M)
                        .min_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal));
                    if let Some((_, name)) = best {
                        *by_name.entry(name).or_default() += len / n as f64;
                    }
                }
                if crosses == 0 {
                    let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
                    crosses = near(mid, len / 2.0 + 1.0)
                        .filter(|s| line_angle(a, b, s.a, s.b) >= MIN_CROSSING_ANGLE)
                        .filter_map(|s| intersect(a, b, &s).map(|t| (t, s.name)))
                        .min_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal))
                        .map_or(0, |(_, name)| name);
                }
            }
            // The street beside it for the most metres; a tie goes to the
            // lower name number, so each build says the same.
            let (beside, metres) = by_name
                .into_iter()
                .max_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal).then(y.0.cmp(&x.0)))
                .unwrap_or((0, 0.0));
            (beside != 0 || crosses != 0).then(|| graph::PathName {
                edge: e as u32,
                beside,
                beside_dm: (metres * 10.0).round() as u32,
                crosses,
            })
        })
        .collect();
    out.sort_by_key(|p| p.edge);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seam_samples_parks_holes_and_vibrant_neighbours_stay_local() {
        let pts = samples(&[[179.9995, 0.0], [-179.9995, 0.0]]);
        assert!(pts.len() > 10);
        assert!(pts.iter().all(|p| p[0].abs() > 179.99));
        let geometry = serde_json::json!({"type":"Polygon", "coordinates":[
            [[179.9995,0.0],[-179.9995,0.0],[-179.9995,0.002],[179.9995,0.002],[179.9995,0.0]],
            [[179.9999,0.0005],[-179.9999,0.0005],[-179.9999,0.0015],[179.9999,0.0015],[179.9999,0.0005]]
        ]});
        let feature = Feature::from_geojson(&serde_json::json!({"geometry": geometry}));
        assert!(centre(&feature.geometry).unwrap()[0].abs() > 179.99);
        let dir = std::env::temp_dir().join(format!("sidewinder-areas-seam-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("areas.geojsonseq");
        let mut lines = format!(
            "{}\n",
            serde_json::json!({"type":"Feature", "properties":{"leisure":"park"}, "geometry":geometry})
        );
        for lon in [179.99995, -179.99995] {
            for _ in 0..4 {
                lines.push_str(&format!(
                    "{}\n",
                    serde_json::json!({"type":"Feature", "properties":{"amenity":"cafe"},
                    "geometry":{"type":"Point","coordinates":[lon,0.001]}})
                ));
            }
        }
        std::fs::write(&path, lines).unwrap();
        let a = Areas::read(&path).unwrap();
        assert_eq!(a.parks, 1);
        assert!(a.in_park([179.9997, 0.001]));
        assert!(a.in_park([-179.9997, 0.001]));
        assert!(!a.in_park([180.0, 0.001]), "in the hole");
        assert!(!a.in_park([0.0, 0.001]), "not across Greenwich");
        assert_eq!(a.vibrant_cells(), 2, "neighbouring cells across the date line");
        assert!(a.is_vibrant([179.99995, 0.001]));
        assert!(a.is_vibrant([-179.99995, 0.001]));
        assert!(a.park_grid.len() < 10, "a local box");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_only_real_named_parks_including_small_ones() {
        let dir = std::env::temp_dir().join(format!("named-parks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("areas.jsonl");
        let geometry = serde_json::json!({"type":"Polygon","coordinates":[[[0.0,0.0],[0.0001,0.0],[0.0001,0.0001],[0.0,0.0001],[0.0,0.0]]]});
        let props = [
            serde_json::json!({"leisure":"park","name":"Pocket Park"}),
            serde_json::json!({"leisure":"park"}),
            serde_json::json!({"leisure":"park","name":"  "}),
            serde_json::json!({"leisure":"garden","name":"Garden"}),
            serde_json::json!({"landuse":"cemetery","name":"Cemetery"}),
        ];
        let lines = props
            .iter()
            .map(|p| format!("{}\n", serde_json::json!({"properties":p,"geometry":geometry})))
            .collect::<String>();
        std::fs::write(&path, lines).unwrap();
        let areas = Areas::read(&path).unwrap();
        assert_eq!(areas.named_parks.len(), 1);
        assert_eq!(areas.named_parks[0].name, "Pocket Park");
        assert_eq!(areas.parks, 0, "walking flags retain their existing size cutoff");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_point_in_a_ring() {
        let square = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]];
        assert!(inside(&square, [0.5, 0.5]));
        assert!(!inside(&square, [1.5, 0.5]));
        assert!(!inside(&square, [0.5, -0.1]));
    }

    #[test]
    fn sidewalk_radius_includes_twenty_metres_and_checks_segment_ends() {
        let street = Named {
            a: (-10.0, 0.0),
            b: (10.0, 0.0),
            name: 1,
        };
        assert_eq!(to_segment((0.0, 20.0), &street), BESIDE_M);
        assert!(to_segment((0.0, 20.001), &street) > BESIDE_M);
        assert!(to_segment((0.0, 19.999), &street) < BESIDE_M);
        assert_eq!(to_segment((30.0, 0.0), &street), BESIDE_M);
        assert!(to_segment((30.001, 0.0), &street) > BESIDE_M, "distance to the finite segment, not its line");
    }

    #[test]
    fn parks_and_vibrant_blocks_from_osmium_lines() {
        let dir = std::env::temp_dir().join(format!("sidewinder-areas-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("areas.geojsonseq");
        let mut lines = Vec::new();
        // A park about 280 m square, and a pond too small to count.
        let ring = |w: f64, s: f64, e: f64, n: f64| serde_json::json!([[[w, s], [e, s], [e, n], [w, n], [w, s]]]);
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "MultiPolygon", "coordinates": [ring(-90.262, 38.606, -90.259, 38.6085)]}, "properties": {"leisure": "park"}}));
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.25, 38.60, -90.2499, 38.6001)}, "properties": {"leisure": "garden"}}));
        // Playing fields, as most of the map tags a recreation ground, with a
        // market on them: a park and a place both, as a client counts it.
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.28, 38.62, -90.278, 38.6215)}, "properties": {"landuse": "recreation_ground", "amenity": "marketplace", "@type": "way", "@id": 7}}));
        // A park that's a relation isn't a place: a client asks for nodes and ways.
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.29, 38.63, -90.288, 38.6315)}, "properties": {"leisure": "park", "amenity": "marketplace", "@type": "relation", "@id": 8}}));
        // Eight cafés on one block make that block vibrant, not the empty ones
        // around it; a vacant shop and a kerb don't count.
        for k in 0..8 {
            lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.2433 + k as f64 * 0.00001, 38.6036]}, "properties": {"amenity": "cafe"}}));
        }
        // A bakery drawn as a building comes twice from osmium, as a line and
        // as an area; seven of them aren't eight places.
        for k in 0..7 {
            let square = ring(-90.255 + k as f64 * 0.00002, 38.611, -90.25499 + k as f64 * 0.00002, 38.61101);
            let props = serde_json::json!({"shop": "bakery", "@type": "way", "@id": 100 + k});
            lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "LineString", "coordinates": square[0]}, "properties": props}));
            lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "MultiPolygon", "coordinates": [square]}, "properties": props}));
        }
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.30, 38.70]}, "properties": {"shop": "vacant"}}));
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.30, 38.70]}, "properties": {"barrier": "kerb"}}));
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let areas = Areas::read(&path).unwrap();
        assert_eq!((areas.parks, areas.places), (3, 16));
        assert_eq!(areas.vibrant_cells(), 1, "the cafés' cell, as a client's lively_cells");
        assert!(areas.in_park([-90.2605, 38.607]));
        assert!(areas.in_park([-90.279, 38.6207]), "a recreation ground");
        assert!(!areas.in_park([-90.2499, 38.60005]), "too small to be a park");
        assert!(areas.is_vibrant([-90.2433, 38.6036]));
        assert!(!areas.is_vibrant([-90.2433, 38.6036 + 0.001]), "the empty block next door");
        assert!(!areas.is_vibrant([-90.30, 38.70]));
        assert!(!areas.is_vibrant([-90.25495, 38.611005]), "seven bakeries, each drawn once");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn e7(lon: f64, lat: f64) -> [i32; 2] {
        [(lon * 1e7).round() as i32, (lat * 1e7).round() as i32]
    }

    /// Eight OSM cafés on one block (vibrant by the extract), and the places
    /// file's five independent places on another.
    fn osm_and_places(dir: &Path) -> (std::path::PathBuf, PlacesAreas) {
        let path = dir.join("areas.geojsonseq");
        let lines: String = (0..8)
            .map(|k| {
                format!(
                    "{}\n",
                    serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.2433 + k as f64 * 0.00001, 38.6036]}, "properties": {"amenity": "cafe"}})
                )
            })
            .collect();
        std::fs::write(&path, lines).unwrap();
        let places = PlacesAreas {
            sights: vec![
                Sight::new(-90.2280, 38.5930, 7.5, "history"),
                Sight::new(-90.2290, 38.5930, 3.5, "art"),
                Sight::new(-90.2200, 38.5930, 4.0, "art"),
            ],
            vibrant: (0..VIBRANT_MIN_PLACES).map(|k| e7(-90.2280 + f64::from(k) * 0.00001, 38.5932)).collect(),
            meta: serde_json::json!({"region": "test", "builtAt": "2026-11-10T00:00:00Z"}),
        };
        (path, places)
    }

    /// The vibrance count (#151): the flag's own count at a cell's centre,
    /// blended between cells' centres with no step at their edges, from the
    /// places' count when Explore's blocks are, with that count's threshold.
    #[test]
    fn vibrance_is_the_flags_count_smoothed() {
        let dir = std::env::temp_dir().join(format!("areas-vibrance-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (lines, places) = osm_and_places(&dir);
        let osm = Areas::read(&lines).unwrap();
        assert_eq!(osm.vibrance_min, VIBRANT_MIN);
        let (i, j) = cell_of([-90.2433, 38.6036]);
        let centre = |i: i64, j: i64| [(i as f64 + 0.5) * CELL_LNG, (j as f64 + 0.5) * CELL_LAT];
        // The eight cafés' cell and its neighbours all sum 8 at their centres;
        // two cells off, nothing.
        assert!((osm.vibrance_at(centre(i, j)) - 8.0).abs() < 1e-9);
        assert!((osm.vibrance_at(centre(i + 1, j - 1)) - 8.0).abs() < 1e-9);
        assert!(osm.vibrance_at(centre(i + 3, j)) < 1e-9);
        // Walking east from the cafés' cell, it falls off without a jump.
        let mut last = osm.vibrance_at(centre(i, j));
        for k in 1..=300 {
            let p = [centre(i, j)[0] + f64::from(k) * CELL_LNG / 100.0, centre(i, j)[1]];
            let v = osm.vibrance_at(p);
            assert!(v <= last + 1e-9 && last - v < 0.1, "{k}: {last} to {v}");
            last = v;
        }
        assert!(last < 1e-9);
        // With places: their count, and their threshold.
        let with = Areas::read_with(&lines, Some(&places)).unwrap();
        assert_eq!(with.vibrance_min, VIBRANT_MIN_PLACES);
        let (pi, pj) = cell_of([-90.2280, 38.5932]);
        assert!((with.vibrance_at(centre(pi, pj)) - f64::from(VIBRANT_MIN_PLACES)).abs() < 1e-9);
        assert!(with.vibrance_at(centre(i, j)) < 1e-9, "the extract's cafés don't count");
        // The byte keeps the count to about 2%.
        for c in [0.3, 1.0, 5.0, 37.5, 200.0] {
            let back = graph::vibrance_count(graph::vibrance_code(c));
            assert!((back - c).abs() / c < 0.025, "{c} {back}");
        }
        assert_eq!(graph::vibrance_code(0.0), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn short_points(places: &PlacesAreas) -> Vec<[f64; 2]> {
        places.vibrant[1..].iter().map(|q| [to_deg(q[0]), to_deg(q[1])]).collect()
    }

    #[test]
    fn vibrant_blocks_from_independent_places_with_osm_as_fallback() {
        let dir = std::env::temp_dir().join(format!("areas-places-vibrant-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (lines, places) = osm_and_places(&dir);
        let (cafes, cherokee) = ([-90.2433, 38.6036], [-90.2280, 38.5932]);
        // Without places, as before: the cafés' block, for every model.
        let osm = Areas::read(&lines).unwrap();
        assert_eq!(
            (osm.vibrant_from, osm.vibrant_cells(), osm.vibrant_explore_cells(), osm.sights.len()),
            ("osm", 1, 1, 0)
        );
        assert!(osm.is_vibrant(cafes) && !osm.is_vibrant(cherokee));
        assert!(osm.is_vibrant_explore(cafes) && !osm.is_vibrant_explore(cherokee));
        // With them: Explore's is the places' block, not the cafés' (chains,
        // say); every other model's stays the cafés'.
        let with = Areas::read_with(&lines, Some(&places)).unwrap();
        assert_eq!(
            (with.vibrant_from, with.vibrant_places, with.vibrant_explore_cells()),
            ("places", VIBRANT_MIN_PLACES as usize, 1)
        );
        assert!(with.is_vibrant_explore(cherokee) && !with.is_vibrant_explore(cafes));
        assert!(with.is_vibrant(cafes) && !with.is_vibrant(cherokee), "the extract's count, unchanged");
        // One place short of the threshold isn't vibrant: the places then find
        // none of the extract's one vibrant cell, too thin, so Explore keeps
        // the extract's block.
        let short = PlacesAreas {
            vibrant: places.vibrant[1..].to_vec(),
            ..PlacesAreas::default()
        };
        let short = Areas::read_with(&lines, Some(&short)).unwrap();
        assert_eq!(
            vibrant_cells(
                &{
                    let mut c = HashMap::new();
                    for q in &short_points(&places) {
                        *c.entry(cell_of(*q)).or_insert(0u32) += 1;
                    }
                    c
                },
                VIBRANT_MIN_PLACES
            )
            .len(),
            0
        );
        assert_eq!(
            (short.vibrant_from, short.vibrant_explore_cells(), short.vibrant_cells()),
            ("osm (places thin)", 1, 1)
        );
        assert!(short.is_vibrant_explore(cafes) && !short.is_vibrant_explore(cherokee));
        // A places file with no vibrant places at all (an index without
        // quality) falls back to the extract's count; its sights still count.
        let sights_only = PlacesAreas {
            sights: places.sights.clone(),
            ..PlacesAreas::default()
        };
        let fallback = Areas::read_with(&lines, Some(&sights_only)).unwrap();
        assert_eq!((fallback.vibrant_from, fallback.vibrant_explore_cells(), fallback.sights.len()), ("osm", 1, 2));
        assert!(fallback.is_vibrant_explore(cafes));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn thin_places_keep_the_extracts_vibrant_blocks() {
        // St. Louis measured 557 places-vibrant cells against 560 from OSM: kept.
        assert!(places_enough(560, 557));
        assert!(places_enough(560, 280));
        // A region whose places find a seventh of the extract's (the review's
        // St. Louis-only file on Missouri's map): the extract's blocks stay.
        assert!(!places_enough(560, 80));
        assert!(!places_enough(10, 4));
        // No OSM blocks at all: the places' count, whatever it is.
        assert!(places_enough(0, 0) && places_enough(0, 3));
    }

    #[test]
    fn sights_grade_points_within_forty_metres_by_the_best_score() {
        let dir = std::env::temp_dir().join(format!("areas-places-sights-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (lines, places) = osm_and_places(&dir);
        let areas = Areas::read_with(&lines, Some(&places)).unwrap();
        assert_eq!(areas.sights.len(), 2, "a 3.5 isn't worth a detour");
        let m = 1.0 / (111_320.0 * 38.593_f64.to_radians().cos());
        let at = |metres: f64| areas.sight_grade([-90.2280 + metres * m, 38.5930]);
        assert_eq!(at(0.0), graph::grade_of_score(7.5));
        assert_eq!(at(39.0), graph::grade_of_score(7.5), "within 40 m");
        assert_eq!(at(-41.0), 0, "beyond, and the 3.5 nearby doesn't count");
        assert_eq!(areas.sight_grade([-90.2240, 38.5930]), 0, "350 m from either");
        assert_eq!(areas.sight_grade([-90.2200, 38.5933]), graph::grade_of_score(4.0));
        // Two in reach: the better one's grade.
        let two = PlacesAreas {
            sights: vec![Sight::new(-90.2200, 38.5930, 4.0, "art"), Sight::new(-90.2200, 38.5932, 9.0, "view")],
            ..PlacesAreas::default()
        };
        let both = Areas::read_with(&lines, Some(&two)).unwrap();
        assert_eq!(both.sight_grade([-90.2200, 38.5931]), graph::grade_of_score(9.0));
        // No places: no grades.
        assert_eq!(Areas::read(&lines).unwrap().sight_grade([-90.2280, 38.5930]), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_places_file_reads_back_and_refuses_damage() {
        let dir = std::env::temp_dir().join(format!("areas-places-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (_, places) = osm_and_places(&dir);
        let path = dir.join("test.areas-places");
        places.write(&path).unwrap();
        let back = PlacesAreas::read(&path).unwrap();
        assert_eq!((back.sights, back.vibrant.clone()), (places.sights.clone(), places.vibrant.clone()));
        let secs = sidewinder_core::sections::MappedSections::open(&path, PLACES_AREAS_MAGIC).unwrap();
        let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").unwrap()).unwrap();
        assert_eq!(secs.get("vibrant").unwrap().len(), places.vibrant.len() * 8);
        assert_eq!(secs.get("sights").unwrap().len(), places.sights.len() * std::mem::size_of::<Sight>());
        assert_eq!(
            (meta["format"].as_u64(), meta["sights"].as_u64(), meta["vibrant"].as_u64()),
            (Some(PLACES_AREAS_FORMAT), Some(places.sights.len() as u64), Some(places.vibrant.len() as u64))
        );
        assert!(secs.get("lively").is_none() && meta.get("lively").is_none());
        assert_eq!(
            (back.meta["region"].as_str(), back.meta["format"].as_u64()),
            (Some("test"), Some(PLACES_AREAS_FORMAT))
        );
        let bytes = std::fs::read(&path).unwrap();
        let refused = |name: &str, data: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            assert!(PlacesAreas::read(&p).is_err(), "{name}");
        };
        refused("truncated", &bytes[..bytes.len() - 5]);
        refused("empty", b"");
        refused("other magic", &[b"SWAREA04".as_slice(), &bytes[8..]].concat());
        refused("garbage", &[7u8; 300]);
        // Another format, or counts that disagree with the sections.
        let rewrite = |name: &str, meta: serde_json::Value| {
            let p = dir.join(name);
            let m = serde_json::to_vec(&meta).unwrap();
            sidewinder_core::sections::write(
                &p,
                PLACES_AREAS_MAGIC,
                &[
                    ("meta", &m),
                    ("sights", bytemuck::cast_slice(&places.sights)),
                    ("vibrant", bytemuck::cast_slice(&places.vibrant)),
                ],
            )
            .unwrap();
            assert!(PlacesAreas::read(&p).is_err(), "{name}");
        };
        rewrite("format 2", serde_json::json!({"format": 2, "sights": 3, "vibrant": places.vibrant.len()}));
        rewrite(
            "counts",
            serde_json::json!({"format": PLACES_AREAS_FORMAT, "sights": 2, "vibrant": places.vibrant.len()}),
        );
        assert!(PlacesAreas::read(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_park_polygon_spills_without_oom_and_in_park_works() {
        let huge = Feature {
            kind: Some(Ty::Way),
            id: Some(1),
            tags: AreaTags {
                leisure: Some("park".into()),
                ..Default::default()
            },
            geometry: Geometry::Polygons(vec![vec![vec![
                [0.0, -80.0],
                [179.0, -80.0],
                [179.0, 80.0],
                [-179.0, 80.0],
                [-179.0, -80.0],
                [0.0, -80.0],
            ]]]),
        };
        let areas = Areas::from_features(&[huge], None, VIBRANT_MIN_PLACES);
        assert_eq!(areas.parks, 1);
        assert!(areas.park_grid.is_empty());
        assert!(areas.coarse_park_grid.is_empty());
        assert_eq!(areas.big, vec![0]);
        assert!(areas.in_park([0.0, 0.0]));
        assert!(areas.in_park([100.0, 40.0]));
        assert!(areas.in_park([-100.0, -40.0]));
        assert!(!areas.in_park([0.0, 85.0]));
        assert!(!areas.in_park([179.5, 0.0]));
    }

    #[test]
    fn large_national_park_uses_coarse_grid_without_spilling_to_big() {
        let reserve = Feature {
            kind: Some(Ty::Way),
            id: Some(2),
            tags: AreaTags {
                leisure: Some("nature_reserve".into()),
                ..Default::default()
            },
            // 6° x 6° reserve straddling the antimeridian.
            geometry: Geometry::Polygons(vec![vec![vec![
                [177.0, -25.0],
                [-177.0, -25.0],
                [-177.0, -19.0],
                [177.0, -19.0],
                [177.0, -25.0],
            ]]]),
        };
        let areas = Areas::from_features(&[reserve], None, VIBRANT_MIN_PLACES);
        assert_eq!(areas.parks, 1);
        assert!(areas.park_grid.is_empty());
        assert!(!areas.coarse_park_grid.is_empty());
        assert!(areas.big.is_empty());
        assert!(areas.in_park([179.5, -22.0]));
        assert!(areas.in_park([-179.5, -22.0]));
        assert!(!areas.in_park([176.0, -22.0]));
        assert!(!areas.in_park([0.0, -22.0]));
    }

    #[test]
    fn near_busy_reach_stays_finite_and_bounded_near_poles() {
        let max_x_cells = (360.0 / BUSY_CELL) as i64 + 1;
        for p in [[0.0, 89.999], [179.9, 89.999], [-45.0, -90.0], [0.0, 90.0], [0.0, 0.0]] {
            let (kx, dx, x0, x1, y0, y1) = busy_reach(p);
            assert!(kx.is_finite() && kx > 0.0, "kx for {p:?}: {kx}");
            assert!(dx.is_finite() && dx > 0.0 && dx <= 180.0, "dx for {p:?}: {dx}");
            assert!(x1 >= x0 && x1 - x0 <= max_x_cells, "x span for {p:?}: {x0}..={x1}");
            assert!(y1 >= y0 && y1 - y0 <= 4, "y span for {p:?}: {y0}..={y1}");
        }
    }
}
