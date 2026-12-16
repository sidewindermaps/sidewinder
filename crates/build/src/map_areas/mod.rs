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
//! places build publishes), Explore's vibrant blocks (`AREA_VIBRANT_EXPLORE`)
//! count only independent places worth a look (quality 3 or more, not a chain)
//! of the vibrant kinds, so a strip mall of chains doesn't count as an
//! independent shopping street; and sights come from them. Every other model
//! keeps the extract's count (`AREA_VIBRANT`). Without the file, or with one
//! that has no such places, Explore's vibrant blocks are the extract's too,
//! and no stretch has a sight.

mod path_names;
mod places;
#[cfg(test)]
mod tests;
mod vibrance;

pub use path_names::path_names;
pub use places::{PLACES_AREAS_FORMAT, PLACES_AREAS_MAGIC, PLACES_AREAS_VIBRANT, PlacesAreas};
pub use vibrance::{VIBRANT_MIN_PLACES, vibrance};

use anyhow::{Context, Result};
use places::build_sight_grid;
use rayon::prelude::*;
use serde_json::Value;
use sidewinder_core::geo::{interpolate, longitude_delta, to_deg, unwrap_longitude, wrap_longitude};
use sidewinder_core::graph::{self, AREA_BUSY, AREA_PARK, AREA_SIGHT_SHIFT, AREA_VIBRANT, AREA_VIBRANT_EXPLORE, Graph, Sight};
use sidewinder_core::kinds::{BUSY, RoadClass};
use sidewinder_osm::area::{self, Location};
use sidewinder_osm::pbf::{Block, Pbf, Ty};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;
use vibrance::{VIBRANT_MIN, cell_of, edge_vibrance, neighbourhood_sums, places_enough, vibrant_cells, wrap_cell};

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

fn is_park_tags(leisure: Option<&str>, landuse: Option<&str>, amenity: Option<&str>) -> bool {
    leisure.is_some_and(|v| PARK_LEISURE.contains(&v))
        || matches!(landuse, Some("cemetery" | "village_green" | "recreation_ground"))
        || amenity == Some("grave_yard")
}

fn is_place_tags(shop: Option<&str>, amenity: Option<&str>, tourism: Option<&str>) -> bool {
    shop.is_some() || amenity.is_some_and(|v| PLACE_AMENITIES.contains(&v)) || matches!(tourism, Some("museum" | "gallery"))
}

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
        is_park_tags(self.leisure.as_deref(), self.landuse.as_deref(), self.amenity.as_deref())
    }

    /// A shop, a place to eat or drink, a museum... (any shop: a vacant one
    /// is read, then not counted).
    pub fn place(&self) -> bool {
        is_place_tags(self.shop.as_deref(), self.amenity.as_deref(), self.tourism.as_deref())
    }
}

/// Borrowed slice view of area-relevant tags so unrelated OSM objects allocate no `String`s.
#[derive(Default)]
struct BorrowedTags<'a> {
    leisure: Option<&'a str>,
    landuse: Option<&'a str>,
    amenity: Option<&'a str>,
    shop: Option<&'a str>,
    tourism: Option<&'a str>,
    name: Option<&'a str>,
    kind: Option<&'a str>,
    area: Option<&'a str>,
}

impl BorrowedTags<'_> {
    fn park(&self) -> bool {
        is_park_tags(self.leisure, self.landuse, self.amenity)
    }

    fn place(&self) -> bool {
        is_place_tags(self.shop, self.amenity, self.tourism)
    }

    fn into_area_tags(self) -> AreaTags {
        AreaTags {
            leisure: self.leisure.map(str::to_string),
            landuse: self.landuse.map(str::to_string),
            amenity: self.amenity.map(str::to_string),
            shop: self.shop.map(str::to_string),
            tourism: self.tourism.map(str::to_string),
            name: self.name.map(str::to_string),
        }
    }
}

fn borrow_tags<'a>(block: &Block<'a>, t: impl Iterator<Item = Result<(u64, u64)>>) -> Result<BorrowedTags<'a>> {
    let mut tags = BorrowedTags::default();
    for kv in block.tags(t) {
        let (k, v) = kv?;
        match k {
            "leisure" => tags.leisure = Some(v),
            "landuse" => tags.landuse = Some(v),
            "amenity" => tags.amenity = Some(v),
            "shop" => tags.shop = Some(v),
            "tourism" => tags.tourism = Some(v),
            "name" => tags.name = Some(v),
            "type" => tags.kind = Some(v),
            "area" => tags.area = Some(v),
            _ => {}
        }
    }
    Ok(tags)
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
    // Relations: parks drawn as multipolygons (or boundaries).
    let relations: Vec<(i64, AreaTags, Vec<i64>)> = pbf
        .each(ranges.relations.clone(), |seq, block| {
            let mut out = Vec::new();
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            block
                .relations(|r| {
                    let bt = borrow_tags(block, r.tags).with_context(|| format!("relation {}", r.id))?;
                    let matched =
                        bt.leisure.is_some_and(|v| PARK_LEISURE.contains(&v)) || matches!(bt.landuse, Some("cemetery" | "village_green" | "recreation_ground"));
                    if matched && matches!(bt.kind, Some("multipolygon" | "boundary")) {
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
                            out.push((r.id, bt.into_area_tags(), ways));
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
                    let bt = borrow_tags(block, w.tags).with_context(|| format!("way {}", w.id))?;
                    let matched = bt.park() || bt.place();
                    if matched || member {
                        let tag_data = matched.then(|| {
                            let area = bt.area.map(str::to_string);
                            (bt.into_area_tags(), area)
                        });
                        out.push((w.id, tag_data, sidewinder_osm::pbf::refs(w.refs)?));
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
                let bt = borrow_tags(block, node_tags).with_context(|| format!("node {id}"))?;
                if bt.place() {
                    points.push((id, bt.into_area_tags(), [lon, lat]));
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
    /// Vibrant cells by the extract's count (`AREA_VIBRANT`),
    vibrant: HashSet<(i64, i64)>,
    /// and by the places' count, Explore's (`AREA_VIBRANT_EXPLORE`);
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
    /// used by vibrance grading,
    vibrance_sums: HashMap<(i64, i64), u32>,
    /// and the threshold that count's yes/no flag uses (VIBRANT_MIN_PLACES
    /// or VIBRANT_MIN).
    pub vibrance_min: u32,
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
    let pts: &[[f64; 2]] = match geometry {
        Geometry::Point(p) => std::slice::from_ref(p),
        Geometry::Line(l) => l.as_slice(),
        Geometry::Polygons(p) => p.first()?.first()?.as_slice(),
        Geometry::Other => return None,
    };
    let first = pts.first()?;
    let n = pts.len() as f64;
    Some([
        wrap_longitude(pts.iter().map(|p| unwrap_longitude(first[0], p[0])).sum::<f64>() / n),
        pts.iter().map(|p| p[1]).sum::<f64>() / n,
    ])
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
    fn read_tuned(path: &Path, places: Option<&PlacesAreas>, vibrant_min_places: u32) -> Result<Areas> {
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
        // Explore's: the places' count, where there is one.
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
        let places::SightGrid { sights, cells: sight_grid } = build_sight_grid(places);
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

/// Samples a slice of `[f64; 2]` polyline points every `SAMPLE_M` metres (ends included).
fn append_samples(pts: impl Iterator<Item = [f64; 2]>, out: &mut Vec<[f64; 2]>) {
    out.clear();
    let mut iter = pts;
    let Some(mut prev) = iter.next() else { return };
    out.push(prev);
    for next in iter {
        let d = sidewinder_core::geo::haversine(prev, next);
        let n = (d / SAMPLE_M).ceil().max(1.0) as usize;
        for k in 1..=n {
            let f = k as f64 / n as f64;
            out.push(interpolate(prev, next, f));
        }
        prev = next;
    }
}

/// Populates `out` with points along stretch `e` sampled every `SAMPLE_M` metres.
pub(super) fn sample_street(g: &Graph, e: usize, out: &mut Vec<[f64; 2]>) {
    append_samples(g.street_points(e).iter().map(|&p| [to_deg(p[0]), to_deg(p[1])]), out);
}

#[cfg(test)]
fn samples(pts: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    append_samples(pts.iter().copied(), &mut out);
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

fn is_busy_edge(g: &Graph, e: usize) -> bool {
    let w = g.way_of((e * 2) as u32);
    w.level == BUSY && is_road(w.rc())
}

fn edge_flags(g: &Graph, e: usize, pts: &[[f64; 2]], areas: &Areas, busy: &Pieces) -> u8 {
    let deg = |p: [i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    let period = (360.0 / BUSY_CELL) as i64;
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
    let w = g.way_of((e * 2) as u32);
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
    if is_busy_edge(g, e) {
        f |= AREA_BUSY;
    } else if !w.has2(graph::W2_CROSSING) {
        let near = pts.iter().filter(|&&p| near_busy(p, e)).count();
        if near * 2 >= pts.len() {
            f |= AREA_BUSY;
        }
    }
    f
}

/// Each stretch's flags: busy, park, vibrant.
pub fn flags(g: &Graph, areas: &Areas) -> Vec<u8> {
    let period = (360.0 / BUSY_CELL) as i64;
    let busy = Pieces::new(g, |e| is_busy_edge(g, e), |p| (busy_cell(to_deg(p[0])), busy_cell(to_deg(p[1]))), Some(period));
    (0..g.n_edges())
        .into_par_iter()
        .map_init(Vec::new, |pts, e| {
            sample_street(g, e, pts);
            edge_flags(g, e, pts, areas, &busy)
        })
        .collect()
}

/// Computes both `flags` and `vibrance` in a single pass, sampling each stretch once.
pub fn flags_and_vibrance(g: &Graph, areas: &Areas) -> (Vec<u8>, Vec<u8>) {
    let period = (360.0 / BUSY_CELL) as i64;
    let busy = Pieces::new(g, |e| is_busy_edge(g, e), |p| (busy_cell(to_deg(p[0])), busy_cell(to_deg(p[1]))), Some(period));
    let compute_vib = !areas.vibrance_sums.is_empty();
    let mut area_flags = vec![0u8; g.n_edges()];
    let mut vib = vec![0u8; g.n_edges()];
    area_flags
        .par_iter_mut()
        .zip(vib.par_iter_mut())
        .enumerate()
        .for_each_init(Vec::new, |pts, (e, (f_out, v_out))| {
            sample_street(g, e, pts);
            *f_out = edge_flags(g, e, pts, areas, &busy);
            if compute_vib {
                *v_out = edge_vibrance(pts, areas);
            }
        });
    (area_flags, vib)
}
