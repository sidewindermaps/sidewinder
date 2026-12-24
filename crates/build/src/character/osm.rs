//! Streaming OpenStreetMap PBF extractor for waterfront geometry, railway
//! barriers, and standalone urban character fallback classification.

use super::waterfront::{WaterFeatures, is_rail_barrier, water_linear_qualifies, water_polygon_qualifies};
use super::{CharacterPoint, Tier};
use anyhow::{Context, Result};
use rayon::prelude::*;
use sidewinder_core::geo::{unwrap_longitude, wrap_longitude};
use sidewinder_core::graph::{CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT};
use sidewinder_osm::area::{self, Location};
use sidewinder_osm::pbf::{Block, Pbf, Ty};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Results from a single streaming pass over an `.osm.pbf` extract.
#[derive(Clone, Debug, Default)]
pub struct OsmCharacterExtract {
    pub urban_points: Vec<CharacterPoint>,
    pub water: WaterFeatures,
    pub poi_nodes: usize,
    pub poi_ways: usize,
    pub water_polygons: usize,
    pub water_lines: usize,
    pub rail_ways: usize,
}

#[derive(Default)]
struct BorrowedOsmTags<'a> {
    shop: Option<&'a str>,
    amenity: Option<&'a str>,
    tourism: Option<&'a str>,
    historic: Option<&'a str>,
    heritage: Option<&'a str>,
    craft: Option<&'a str>,
    leisure: Option<&'a str>,
    artwork_type: Option<&'a str>,
    brand: Option<&'a str>,
    brand_wikidata: Option<&'a str>,
    addr_street: Option<&'a str>,
    opening_hours: Option<&'a str>,
    cuisine: Option<&'a str>,
    microbrewery: Option<&'a str>,
    live_music: Option<&'a str>,
    natural: Option<&'a str>,
    waterway: Option<&'a str>,
    water: Option<&'a str>,
    railway: Option<&'a str>,
    tunnel: Option<&'a str>,
    location: Option<&'a str>,
    covered: Option<&'a str>,
    layer: Option<&'a str>,
    kind: Option<&'a str>,
    area: Option<&'a str>,
}

#[inline]
fn is_yes(v: Option<&str>) -> bool {
    v.is_some_and(|s| s.eq_ignore_ascii_case("yes") || s == "true" || s == "1")
}

#[inline]
fn is_accepted_shop(shop: Option<&str>) -> bool {
    shop.is_some_and(|v| {
        !v.is_empty()
            && !matches!(
                v,
                "vacant" | "no" | "storage_rental" | "car" | "car_repair" | "car_parts" | "tyres" | "funeral_directors" | "trade"
            )
    })
}

#[inline]
fn is_accepted_amenity(amenity: Option<&str>) -> bool {
    matches!(
        amenity,
        Some(
            "restaurant"
                | "cafe"
                | "bar"
                | "pub"
                | "fast_food"
                | "ice_cream"
                | "biergarten"
                | "food_court"
                | "marketplace"
                | "theatre"
                | "cinema"
                | "arts_centre"
                | "nightclub"
                | "music_venue"
                | "library"
                | "casino"
                | "concert_hall"
                | "planetarium"
        )
    )
}

#[inline]
fn is_accepted_historic(historic: Option<&str>) -> bool {
    matches!(
        historic,
        Some(
            "castle"
                | "cathedral"
                | "monument"
                | "ruins"
                | "archaeological_site"
                | "manor"
                | "palace"
                | "fort"
                | "city_gate"
                | "monastery"
                | "memorial"
                | "building"
                | "statue"
                | "landmark"
                | "plaque"
        )
    )
}

impl BorrowedOsmTags<'_> {
    /// Exact tag-value predicate matching ONLY objects that `classify_borrowed_poi`
    /// can emit a `CharacterPoint` for. Rejects millions of unrelated OSM features
    /// (`amenity=parking|bench|waste_basket`, `leisure=pitch|swimming_pool|park`,
    /// `tourism=information|hotel`, etc.) without any heap allocation.
    #[inline]
    fn has_urban_interest(&self) -> bool {
        is_accepted_shop(self.shop)
            || is_accepted_amenity(self.amenity)
            || matches!(self.tourism, Some("museum" | "gallery" | "artwork"))
            || matches!(self.craft, Some("brewery" | "distillery" | "winery" | "roastery"))
            || matches!(self.leisure, Some("amusement_arcade" | "bowling_alley"))
            || is_accepted_historic(self.historic)
            || self.heritage.is_some_and(|h| !h.is_empty() && h != "no")
            || matches!(self.artwork_type, Some("mural" | "graffiti"))
            || is_yes(self.microbrewery)
            || is_yes(self.live_music)
    }

    fn into_poi_tags(self) -> OsmPoiTags {
        OsmPoiTags {
            shop: self.shop.map(str::to_string),
            amenity: self.amenity.map(str::to_string),
            tourism: self.tourism.map(str::to_string),
            historic: self.historic.map(str::to_string),
            heritage: self.heritage.map(str::to_string),
            craft: self.craft.map(str::to_string),
            leisure: self.leisure.map(str::to_string),
            artwork_type: self.artwork_type.map(str::to_string),
            brand: self.brand.map(str::to_string),
            brand_wikidata: self.brand_wikidata.map(str::to_string),
            addr_street: self.addr_street.map(str::to_string),
            opening_hours: self.opening_hours.map(str::to_string),
            cuisine: self.cuisine.map(str::to_string),
            microbrewery: self.microbrewery.map(str::to_string),
            live_music: self.live_music.map(str::to_string),
        }
    }
}

fn borrow_tags<'a>(block: &Block<'a>, iter: impl Iterator<Item = Result<(u64, u64)>>) -> Result<BorrowedOsmTags<'a>> {
    let mut t = BorrowedOsmTags::default();
    for kv in block.tags(iter) {
        let (k, v) = kv?;
        match k {
            "shop" => t.shop = Some(v),
            "amenity" => t.amenity = Some(v),
            "tourism" => t.tourism = Some(v),
            "historic" => t.historic = Some(v),
            "heritage" => t.heritage = Some(v),
            "craft" => t.craft = Some(v),
            "leisure" => t.leisure = Some(v),
            "artwork_type" => t.artwork_type = Some(v),
            "brand" => t.brand = Some(v),
            "brand:wikidata" => t.brand_wikidata = Some(v),
            "addr:street" => t.addr_street = Some(v),
            "opening_hours" => t.opening_hours = Some(v),
            "cuisine" => t.cuisine = Some(v),
            "microbrewery" => t.microbrewery = Some(v),
            "live_music" => t.live_music = Some(v),
            "natural" => t.natural = Some(v),
            "waterway" => t.waterway = Some(v),
            "water" => t.water = Some(v),
            "railway" => t.railway = Some(v),
            "tunnel" => t.tunnel = Some(v),
            "location" => t.location = Some(v),
            "covered" => t.covered = Some(v),
            "layer" => t.layer = Some(v),
            "type" => t.kind = Some(v),
            "area" => t.area = Some(v),
            _ => {}
        }
    }
    Ok(t)
}

/// Owned subset of OSM tags used for urban character fallback classification.
#[derive(Clone, Debug, Default)]
pub struct OsmPoiTags {
    pub shop: Option<String>,
    pub amenity: Option<String>,
    pub tourism: Option<String>,
    pub historic: Option<String>,
    pub heritage: Option<String>,
    pub craft: Option<String>,
    pub leisure: Option<String>,
    pub artwork_type: Option<String>,
    pub brand: Option<String>,
    pub brand_wikidata: Option<String>,
    pub addr_street: Option<String>,
    pub opening_hours: Option<String>,
    pub cuisine: Option<String>,
    pub microbrewery: Option<String>,
    pub live_music: Option<String>,
}

fn rule_is_closed(rule: &str) -> bool {
    rule.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok.eq_ignore_ascii_case("off") || tok.eq_ignore_ascii_case("closed"))
}

/// Lightweight check for OSM `opening_hours` indicating late-night service
/// (`>= 23:00` or past midnight, or `24/7`), handling spaces around `-` and
/// skipping `"off"` / `"closed"` rules.
pub fn is_late_night_hours(raw: &str) -> bool {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("24/7") {
        return true;
    }
    for rule in s.split(';') {
        let rule = rule.trim();
        if rule.is_empty() || rule_is_closed(rule) {
            continue;
        }
        if rule.eq_ignore_ascii_case("24/7") {
            return true;
        }
        // Look for `- [spaces] HH:MM` closing times where HH is 23, 24, or 00..=04.
        let bytes = rule.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] != b'-' {
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j + 4 < bytes.len()
                && bytes[j].is_ascii_digit()
                && bytes[j + 1].is_ascii_digit()
                && bytes[j + 2] == b':'
                && bytes[j + 3].is_ascii_digit()
                && bytes[j + 4].is_ascii_digit()
            {
                let hour = (bytes[j] - b'0') * 10 + (bytes[j + 1] - b'0');
                let min = (bytes[j + 3] - b'0') * 10 + (bytes[j + 4] - b'0');
                if hour <= 24 && min <= 59 && (hour >= 23 || hour <= 4) {
                    return true;
                }
            }
        }
    }
    false
}

/// Classifies one OSM POI from borrowed tag slices into `CharacterPoint`
/// contributions across built-in urban channels `0..5`
/// (`vibrant`, `indie`, `nightlife`, `food`, `culture`).
fn classify_borrowed_poi(lng: f64, lat: f64, outline: Option<Vec<Vec<[f64; 2]>>>, tags: &BorrowedOsmTags<'_>, out: &mut Vec<CharacterPoint>) {
    let shop = tags.shop;
    let amenity = tags.amenity;
    let tourism = tags.tourism;
    let historic = tags.historic;
    let heritage = tags.heritage;
    let craft = tags.craft;
    let leisure = tags.leisure;
    let artwork_type = tags.artwork_type;
    let cuisine = tags.cuisine;
    let microbrewery = is_yes(tags.microbrewery);
    let live_music = is_yes(tags.live_music);
    let chain = tags.brand.is_some_and(|b| !b.trim().is_empty()) || tags.brand_wikidata.is_some_and(|b| !b.trim().is_empty());
    let street_raw = tags.addr_street.map(str::trim).filter(|s| !s.is_empty());

    let mut emit = |channel: usize, archetype: u8, weight: f32, cap: f32, tier: Tier| {
        if weight > 0.0 {
            out.push(CharacterPoint {
                lng,
                lat,
                street: street_raw.map(str::to_string),
                outline: outline.clone(),
                channel: channel as u8,
                archetype,
                weight,
                cap,
                tier,
                chain,
            });
        }
    };

    // 0: vibrant (non-chain 1.0, chain 0.35)
    let is_vibrant_shop = is_accepted_shop(shop);
    let is_vibrant_amenity = matches!(
        amenity,
        Some(
            "restaurant"
                | "cafe"
                | "bar"
                | "pub"
                | "fast_food"
                | "ice_cream"
                | "biergarten"
                | "food_court"
                | "marketplace"
                | "theatre"
                | "cinema"
                | "arts_centre"
                | "nightclub"
                | "music_venue"
                | "library"
        )
    );
    let is_vibrant_tourism = matches!(tourism, Some("museum" | "gallery"));
    if is_vibrant_shop || is_vibrant_amenity || is_vibrant_tourism {
        let w = if chain { 0.35 } else { 1.0 };
        emit(CH_VIBRANT, 0, w, f32::INFINITY, Tier::Supporting);
    }

    // 1: indie (strictly non-chain)
    if !chain {
        if shop == Some("tattoo") {
            emit(CH_INDIE, 0, 2.0, 2.5, Tier::Hallmark);
        } else if matches!(shop, Some("music" | "musical_instrument" | "records")) {
            emit(CH_INDIE, 1, 2.0, 2.5, Tier::Hallmark);
        } else if matches!(shop, Some("second_hand" | "vintage")) {
            emit(CH_INDIE, 2, 2.0, 2.5, Tier::Hallmark);
        } else if matches!(shop, Some("books" | "comics")) {
            emit(CH_INDIE, 3, 2.0, 2.5, Tier::Hallmark);
        } else if matches!(artwork_type, Some("mural" | "graffiti")) {
            emit(CH_INDIE, 4, 2.0, 2.5, Tier::Hallmark);
        } else if amenity == Some("music_venue") || (live_music && !matches!(amenity, Some("restaurant" | "cafe"))) {
            emit(CH_INDIE, 5, 2.0, 2.5, Tier::Hallmark);
        } else if craft == Some("brewery") || microbrewery {
            emit(CH_INDIE, 6, 1.25, 2.5, Tier::Strong);
        } else if leisure == Some("amusement_arcade") {
            emit(CH_INDIE, 7, 1.25, 2.5, Tier::Strong);
        } else if craft == Some("roastery") || shop == Some("coffee") {
            emit(CH_INDIE, 8, 1.25, 2.5, Tier::Strong);
        } else if shop == Some("bicycle") {
            emit(CH_INDIE, 9, 1.25, 2.5, Tier::Strong);
        } else if (is_vibrant_amenity || is_vibrant_shop)
            && cuisine.is_some_and(|c| {
                let l = c.to_ascii_lowercase();
                l.contains("vegan") || l.contains("vegetarian")
            })
        {
            emit(CH_INDIE, 10, 1.25, 2.5, Tier::Strong);
        } else if live_music {
            emit(CH_INDIE, 11, 1.25, 2.5, Tier::Strong);
        } else if tourism == Some("gallery") || amenity == Some("arts_centre") {
            emit(CH_INDIE, 12, 1.0, 2.0, Tier::Strong);
        } else if matches!(shop, Some("antiques" | "craft" | "art" | "bakery" | "tea")) || matches!(amenity, Some("cafe" | "theatre")) {
            emit(CH_INDIE, 13, 0.5, 1.5, Tier::Supporting);
        }
    }

    // 2: nightlife (chains at 0.5x)
    {
        let mult = if chain { 0.5 } else { 1.0 };
        if amenity == Some("nightclub") {
            emit(CH_NIGHTLIFE, 0, 2.0 * mult, 3.0, Tier::Hallmark);
        } else if amenity == Some("music_venue") {
            emit(CH_NIGHTLIFE, 1, 2.0 * mult, 3.0, Tier::Hallmark);
        } else if matches!(amenity, Some("bar" | "pub" | "biergarten")) || live_music {
            emit(CH_NIGHTLIFE, 2, 1.5 * mult, 3.0, Tier::Hallmark);
        } else if matches!(craft, Some("brewery" | "distillery" | "winery")) || microbrewery {
            emit(CH_NIGHTLIFE, 3, 1.5 * mult, 3.0, Tier::Hallmark);
        } else if matches!(leisure, Some("amusement_arcade" | "bowling_alley")) || amenity == Some("casino") {
            emit(CH_NIGHTLIFE, 4, 0.75 * mult, 1.5, Tier::Supporting);
        } else if !chain && matches!(amenity, Some("restaurant" | "fast_food" | "cafe")) && tags.opening_hours.is_some_and(is_late_night_hours) {
            emit(CH_NIGHTLIFE, 5, 0.75, 1.5, Tier::Supporting);
        }
    }

    // 3: food (fast-food chains 0.0, other chains 0.25x, distinct food archetypes)
    {
        let mult = if chain { 0.25 } else { 1.0 };
        if amenity == Some("restaurant") {
            let tier = if cuisine.is_some() { Tier::Hallmark } else { Tier::Strong };
            emit(CH_FOOD, 0, 1.5 * mult, 3.0, tier);
        } else if amenity == Some("cafe") || craft == Some("roastery") || matches!(shop, Some("coffee" | "tea")) {
            emit(CH_FOOD, 1, 1.25 * mult, 2.5, Tier::Strong);
        } else if matches!(shop, Some("bakery" | "pastry" | "confectionery" | "chocolate")) || amenity == Some("ice_cream") {
            emit(CH_FOOD, 2, 1.25 * mult, 2.5, Tier::Strong);
        } else if matches!(amenity, Some("marketplace" | "food_court"))
            || matches!(
                shop,
                Some("deli" | "cheese" | "butcher" | "greengrocer" | "seafood" | "organic" | "farm" | "wine" | "spices")
            )
        {
            emit(CH_FOOD, 3, 1.5 * mult, 2.5, Tier::Hallmark);
        } else if matches!(amenity, Some("pub" | "biergarten")) || craft == Some("brewery") || microbrewery {
            emit(CH_FOOD, 4, 1.0 * mult, 2.0, Tier::Supporting);
        } else if amenity == Some("fast_food") && !chain {
            emit(CH_FOOD, 5, 0.75, 1.5, Tier::Supporting);
        }
    }

    // 4: culture (strictly non-chain)
    if !chain {
        if tourism == Some("museum") {
            emit(CH_CULTURE, 0, 2.0, 3.0, Tier::Hallmark);
        } else if tourism == Some("gallery") {
            emit(CH_CULTURE, 1, 2.0, 3.0, Tier::Hallmark);
        } else if matches!(amenity, Some("theatre" | "arts_centre" | "concert_hall" | "planetarium")) {
            emit(CH_CULTURE, 2, 2.0, 3.0, Tier::Hallmark);
        } else if amenity == Some("library") {
            emit(CH_CULTURE, 3, 1.5, 2.5, Tier::Hallmark);
        } else if heritage.is_some_and(|h| !h.is_empty() && h != "no")
            || matches!(
                historic,
                Some("castle" | "cathedral" | "monument" | "ruins" | "archaeological_site" | "manor" | "palace" | "fort" | "city_gate" | "monastery")
            )
        {
            emit(CH_CULTURE, 4, 1.5, 2.5, Tier::Hallmark);
        } else if tourism == Some("artwork") {
            emit(CH_CULTURE, 5, 1.0, 2.0, Tier::Strong);
        } else if matches!(historic, Some("memorial" | "building" | "statue" | "landmark")) {
            emit(CH_CULTURE, 6, 0.75, 1.5, Tier::Supporting);
        } else if historic == Some("plaque") {
            emit(CH_CULTURE, 7, 0.35, 1.0, Tier::Supporting);
        }
    }
}

/// Classifies one OSM POI into `CharacterPoint` contributions across built-in
/// urban channels `0..5` (`vibrant`, `indie`, `nightlife`, `food`, `culture`).
pub fn classify_osm_poi(lng: f64, lat: f64, outline: Option<Vec<Vec<[f64; 2]>>>, tags: &OsmPoiTags, out: &mut Vec<CharacterPoint>) {
    let borrowed = BorrowedOsmTags {
        shop: tags.shop.as_deref(),
        amenity: tags.amenity.as_deref(),
        tourism: tags.tourism.as_deref(),
        historic: tags.historic.as_deref(),
        heritage: tags.heritage.as_deref(),
        craft: tags.craft.as_deref(),
        leisure: tags.leisure.as_deref(),
        artwork_type: tags.artwork_type.as_deref(),
        brand: tags.brand.as_deref(),
        brand_wikidata: tags.brand_wikidata.as_deref(),
        addr_street: tags.addr_street.as_deref(),
        opening_hours: tags.opening_hours.as_deref(),
        cuisine: tags.cuisine.as_deref(),
        microbrewery: tags.microbrewery.as_deref(),
        live_music: tags.live_music.as_deref(),
        ..BorrowedOsmTags::default()
    };
    classify_borrowed_poi(lng, lat, outline, &borrowed, out);
}

#[inline]
fn loc_to_deg(l: Location) -> [f64; 2] {
    [l[0] as f64 / 1e7, l[1] as f64 / 1e7]
}

fn centroid_of_line(pts: &[[f64; 2]]) -> Option<[f64; 2]> {
    let first = pts.first()?;
    let slice = if pts.len() >= 2 && pts.first() == pts.last() {
        &pts[..pts.len() - 1]
    } else {
        pts
    };
    let n = slice.len() as f64;
    if n == 0.0 {
        return None;
    }
    let lon = wrap_longitude(slice.iter().map(|p| unwrap_longitude(first[0], p[0])).sum::<f64>() / n);
    let lat = slice.iter().map(|p| p[1]).sum::<f64>() / n;
    Some([lon, lat])
}

/// Streams an OSM PBF extract once to collect waterfront geometry, railway
/// barriers, and (when `include_urban` is true) standalone urban POIs.
pub fn extract_from_pbf(pbf_path: &Path, include_urban: bool, include_water: bool) -> Result<OsmCharacterExtract> {
    let pbf = Pbf::open(pbf_path)?;
    let ranges = pbf.ranges()?;
    ranges.cover(pbf.len()).with_context(|| pbf_path.display().to_string())?;

    // Pass 1: water multipolygon / boundary relations.
    let water_relations: Vec<(i64, f32, f64, Vec<i64>)> = if include_water {
        pbf.each(ranges.relations.clone(), |seq, block| {
            let mut out = Vec::new();
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            block
                .relations(|r| {
                    let bt = borrow_tags(block, r.tags).with_context(|| format!("relation {}", r.id))?;
                    if matches!(bt.kind, Some("multipolygon" | "boundary"))
                        && let Some((prom, min_area)) = water_polygon_qualifies(bt.natural, bt.waterway, bt.water)
                    {
                        let (mut ways, mut seen) = (Vec::new(), HashSet::new());
                        for m in r.members() {
                            let m = m?;
                            if m.kind == Ty::Way && seen.insert(m.id) {
                                ways.push(m.id);
                            }
                        }
                        if !ways.is_empty() {
                            out.push((r.id, prom, min_area, ways));
                        }
                    }
                    Ok(())
                })
                .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
            Ok(out)
        })?
        .into_iter()
        .flatten()
        .collect()
    } else {
        Vec::new()
    };

    let mut rel_member_ways: Vec<i64> = water_relations.iter().flat_map(|r| r.3.iter().copied()).collect();
    rel_member_ways.sort_unstable();
    rel_member_ways.dedup();

    struct CapturedWay {
        id: i64,
        refs: Vec<i64>,
        water_poly: Option<(f32, f64)>,
        water_linear: Option<(f32, bool)>,
        rail: bool,
        area_no: bool,
        poi: Option<OsmPoiTags>,
    }

    // Pass 2: ways (water polygons, linear waterways, surface rail barriers, relation members, urban POI ways).
    let ways: Vec<CapturedWay> = pbf
        .each(ranges.ways.clone(), |seq, block| {
            let mut out = Vec::new();
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            block
                .ways(|w| {
                    let is_member = include_water && rel_member_ways.binary_search(&w.id).is_ok();
                    let bt = borrow_tags(block, w.tags).with_context(|| format!("way {}", w.id))?;
                    let water_poly = if include_water {
                        water_polygon_qualifies(bt.natural, bt.waterway, bt.water)
                    } else {
                        None
                    };
                    let water_linear = if include_water {
                        water_linear_qualifies(bt.natural, bt.waterway, bt.tunnel, bt.covered)
                    } else {
                        None
                    };
                    let rail = is_rail_barrier(bt.railway, bt.tunnel, bt.location, bt.covered, bt.layer);
                    let poi_interest = include_urban && bt.has_urban_interest();
                    if is_member || water_poly.is_some() || water_linear.is_some() || rail || poi_interest {
                        let area_no = bt.area == Some("no");
                        let poi = poi_interest.then(|| bt.into_poi_tags());
                        out.push(CapturedWay {
                            id: w.id,
                            refs: sidewinder_osm::pbf::refs(w.refs)?,
                            water_poly,
                            water_linear,
                            rail,
                            area_no,
                            poi,
                        });
                    }
                    Ok(())
                })
                .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
            Ok(out)
        })?
        .into_iter()
        .flatten()
        .collect();

    // Collect every referenced node ID across captured ways.
    let mut wanted: Vec<i64> = ways.iter().flat_map(|w| w.refs.iter().copied()).collect();
    wanted.par_sort_unstable();
    wanted.dedup();

    // Pass 3: nodes — resolve way node coords and classify urban POI nodes directly
    // from borrowed tags with zero `OsmPoiTags` String allocations.
    type NodeChunk = (Vec<(usize, Location)>, Vec<CharacterPoint>, usize);
    let node_chunks: Vec<NodeChunk> = pbf.each(ranges.nodes.clone(), |seq, block| {
        let (mut at, mut pts, mut poi_nodes) = (Vec::new(), Vec::new(), 0usize);
        let (mut from, mut last) = (0usize, i64::MIN);
        ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
        block
            .nodes(|id, lon, lat, node_tags| {
                if id < last {
                    from = 0;
                }
                last = id;
                let idx = from + wanted[from..].partition_point(|&x| x < id);
                if wanted.get(idx) == Some(&id) {
                    at.push((idx, [lon, lat]));
                }
                from = idx;
                if include_urban {
                    let bt = borrow_tags(block, node_tags).with_context(|| format!("node {id}"))?;
                    if bt.has_urban_interest() {
                        let p = loc_to_deg([lon, lat]);
                        let before = pts.len();
                        classify_borrowed_poi(p[0], p[1], None, &bt, &mut pts);
                        if pts.len() > before {
                            poi_nodes += 1;
                        }
                    }
                }
                Ok(())
            })
            .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
        Ok((at, pts, poi_nodes))
    })?;

    let mut locations: Vec<Option<Location>> = vec![None; wanted.len()];
    let mut extract = OsmCharacterExtract::default();
    for (at, pts, poi_nodes) in node_chunks {
        for (i, loc) in at {
            locations[i] = Some(loc);
        }
        extract.urban_points.extend(pts);
        extract.poi_nodes += poi_nodes;
    }

    let line_of = |refs: &[i64]| -> Option<Vec<Location>> { refs.iter().map(|id| wanted.binary_search(id).ok().and_then(|i| locations[i])).collect() };

    let mut way_index: HashMap<i64, usize> = HashMap::new();
    if include_water && !water_relations.is_empty() {
        way_index.reserve(ways.len());
        for (i, w) in ways.iter().enumerate() {
            way_index.insert(w.id, i);
        }
    }

    for w in &ways {
        let Some(locs) = line_of(&w.refs) else {
            continue;
        };
        if locs.len() < 2 {
            continue;
        }
        let closed = locs.first() == locs.last();
        let degs: Vec<[f64; 2]> = locs.iter().map(|&l| loc_to_deg(l)).collect();

        if w.rail {
            extract.water.add_rail_barrier(&degs);
            extract.rail_ways += 1;
        }

        if let Some((prom, is_linear)) = w.water_linear {
            extract.water.add_linear(&degs, prom, is_linear);
            extract.water_lines += 1;
        }

        if let Some((prom, min_area)) = w.water_poly
            && closed
            && w.refs.len() > 3
            && !w.area_no
            && let Ok(polys) = area::assemble([locs.as_slice()])
        {
            for p in polys {
                let outer: Vec<[f64; 2]> = p.outer.into_iter().map(loc_to_deg).collect();
                let holes: Vec<Vec<[f64; 2]>> = p.inners.into_iter().map(|r| r.into_iter().map(loc_to_deg).collect()).collect();
                if extract.water.add_polygon(outer, holes, prom, min_area) {
                    extract.water_polygons += 1;
                }
            }
        }

        if let Some(ref poi_tags) = w.poi
            && let Some(center) = centroid_of_line(&degs)
        {
            let outline = if closed && degs.len() >= 4 && degs.len() <= 65 {
                Some(vec![degs])
            } else {
                None
            };
            let before = extract.urban_points.len();
            classify_osm_poi(center[0], center[1], outline, poi_tags, &mut extract.urban_points);
            if extract.urban_points.len() > before {
                extract.poi_ways += 1;
            }
        }
    }

    for (_rel_id, prom, min_area, member_ways) in water_relations {
        let lines: Option<Vec<Vec<Location>>> = member_ways.iter().map(|wid| way_index.get(wid).and_then(|&i| line_of(&ways[i].refs))).collect();
        let Some(lines) = lines else { continue };
        if let Ok(polys) = area::assemble(lines.iter().map(Vec::as_slice)) {
            for p in polys {
                let outer: Vec<[f64; 2]> = p.outer.into_iter().map(loc_to_deg).collect();
                let holes: Vec<Vec<[f64; 2]>> = p.inners.into_iter().map(|r| r.into_iter().map(loc_to_deg).collect()).collect();
                if extract.water.add_polygon(outer, holes, prom, min_area) {
                    extract.water_polygons += 1;
                }
            }
        }
    }

    Ok(extract)
}
