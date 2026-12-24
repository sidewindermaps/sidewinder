//! `sidewinder extract-places`: extract named places from an OpenStreetMap PBF
//! into the GeoJSON FeatureCollection format consumed by `sidewinder serve --place-list`.
//!
//! Reads nodes, closed ways, and multipolygon relations in parallel using
//! `sidewinder-osm`, classifies named `tourism`, `historic`, `amenity`, `shop`,
//! `leisure`, and `natural` features, derives flat `tags` and heuristic scores
//! (`quality`, `prominence`, `sightseeing`, `offbeat`) solely from OSM tags,
//! and writes valid GeoJSON with OpenStreetMap attribution so self-hosters get
//! working `passPlaces`, corner `cues`, and `ref` stops out of the box.

use crate::{PartGuard, unique_part_path};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde_json::{Map, Value, json};
use sidewinder_osm::area::{self, Location};
use sidewinder_osm::pbf::{Pbf, Ty};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(clap::Args)]
pub struct Args {
    /// Input OpenStreetMap `.osm.pbf` extract.
    #[arg(long)]
    pub pbf: PathBuf,
    /// Output GeoJSON FeatureCollection path (for `sidewinder serve --place-list`).
    #[arg(long)]
    pub out: PathBuf,
    /// Region name written into the FeatureCollection's top-level `region` field.
    #[arg(long)]
    pub region: Option<String>,
    /// Optional clip box: west,south,east,north in decimal degrees.
    #[arg(long, allow_hyphen_values = true)]
    pub bbox: Option<String>,
    /// Minimum quality score (0 to 10) required to keep a place.
    #[arg(long)]
    pub min_quality: Option<f64>,
}

/// Extracted OSM tag subset relevant to classifying and scoring a place.
#[derive(Clone, Default)]
struct RawTags {
    name: Option<String>,
    tourism: Option<String>,
    historic: Option<String>,
    amenity: Option<String>,
    shop: Option<String>,
    leisure: Option<String>,
    natural: Option<String>,
    artwork_type: Option<String>,
    information: Option<String>,
    heritage: Option<String>,
    access: Option<String>,
    brand: Option<String>,
    has_brand_wikidata: bool,
    has_wikidata: bool,
    has_wikipedia: bool,
    has_website: bool,
    has_opening_hours: bool,
    has_description: bool,
    has_address: bool,
    relation_type: Option<String>,
    area_flag: Option<String>,
    disused: bool,
}

impl RawTags {
    fn set(&mut self, k: &str, v: &str) {
        if v.is_empty() {
            return;
        }
        match k {
            "name" => self.name = Some(v.trim().to_string()),
            "tourism" => self.tourism = Some(v.to_string()),
            "historic" => self.historic = Some(v.to_string()),
            "amenity" => self.amenity = Some(v.to_string()),
            "shop" => self.shop = Some(v.to_string()),
            "leisure" => self.leisure = Some(v.to_string()),
            "natural" => self.natural = Some(v.to_string()),
            "artwork_type" => self.artwork_type = Some(v.to_string()),
            "information" => self.information = Some(v.to_string()),
            "heritage" => self.heritage = Some(v.to_string()),
            "access" => self.access = Some(v.to_string()),
            "brand" => self.brand = Some(v.to_string()),
            "brand:wikidata" => self.has_brand_wikidata = true,
            "wikidata" => self.has_wikidata = true,
            "wikipedia" => self.has_wikipedia = true,
            "website" | "contact:website" | "url" => self.has_website = true,
            "opening_hours" => self.has_opening_hours = true,
            "description" => self.has_description = true,
            "addr:street" | "addr:housenumber" | "addr:full" => self.has_address = true,
            "type" => self.relation_type = Some(v.to_string()),
            "area" => self.area_flag = Some(v.to_string()),
            "disused" | "abandoned" | "demolished" | "razed" if v != "no" => self.disused = true,
            _ if k.starts_with("disused:") || k.starts_with("abandoned:") || k.starts_with("demolished:") || k.starts_with("was:") => {
                // Only mark disused if no active primary tag was set; handled below.
            }
            _ => {}
        }
    }

    fn has_name(&self) -> bool {
        self.name.as_deref().is_some_and(|n| !n.is_empty())
    }
}

struct Classified {
    category: String,
    tags: Vec<String>,
    quality: f64,
    prominence: f64,
    sightseeing: Option<f64>,
    offbeat: Option<f64>,
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

fn deg(loc: Location) -> [f64; 2] {
    [round6(f64::from(loc[0]) / 1e7), round6(f64::from(loc[1]) / 1e7)]
}

fn valid_coord(pt: [f64; 2]) -> bool {
    pt[0].is_finite() && pt[1].is_finite() && (-180.0..=180.0).contains(&pt[0]) && (-90.0..=90.0).contains(&pt[1])
}

fn valid_deg(loc: Location) -> Option<[f64; 2]> {
    let pt = deg(loc);
    valid_coord(pt).then_some(pt)
}

fn unwrap_dlon(dlon: i64) -> f64 {
    const TURN: i64 = 3_600_000_000;
    const HALF_TURN: i64 = 1_800_000_000;
    let d = dlon.rem_euclid(TURN);
    let wrapped = if d > HALF_TURN { d - TURN } else { d };
    wrapped as f64
}

/// Approximate polygon area in square metres (equirectangular projection,
/// using `i64` deltas with antimeridian unwrapping).
fn polygons_area_m2(polys: &[area::Polygon]) -> f64 {
    let ring_area = |ring: &[Location]| -> f64 {
        if ring.len() < 4 {
            return 0.0;
        }
        let lat0 = f64::from(ring[0][1]) / 1e7;
        let kx = lat0.to_radians().cos().abs() * 111_320.0 / 1e7;
        let ky = 110_540.0 / 1e7;
        let o = ring[0];
        let mut x0 = 0.0_f64;
        let mut y0 = 0.0_f64;
        let mut sum = 0.0_f64;
        for w in ring.windows(2) {
            let x1 = x0 + unwrap_dlon(i64::from(w[1][0]) - i64::from(w[0][0])) * kx;
            let y1 = (i64::from(w[1][1]) - i64::from(o[1])) as f64 * ky;
            sum += x0 * y1 - x1 * y0;
            x0 = x1;
            y0 = y1;
        }
        0.5 * sum.abs()
    };
    polys
        .iter()
        .map(|p| {
            let outer = ring_area(&p.outer);
            let holes: f64 = p.inners.iter().map(|r| ring_area(r)).sum();
            (outer - holes).max(0.0)
        })
        .sum()
}

fn bounds_centroid<'a>(pts: impl Iterator<Item = &'a [f64; 2]>) -> Option<[f64; 2]> {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut shifted_lon = [f64::INFINITY, f64::NEG_INFINITY];
    let mut any = false;
    for &d in pts {
        if !valid_coord(d) {
            continue;
        }
        any = true;
        b[0] = b[0].min(d[0]);
        b[1] = b[1].min(d[1]);
        b[2] = b[2].max(d[0]);
        b[3] = b[3].max(d[1]);
        let s = if d[0] < 0.0 { d[0] + 360.0 } else { d[0] };
        shifted_lon[0] = shifted_lon[0].min(s);
        shifted_lon[1] = shifted_lon[1].max(s);
    }
    if !any {
        return None;
    }
    let mut lon = if b[2] - b[0] > 180.0 {
        (shifted_lon[0] + shifted_lon[1]) * 0.5
    } else {
        (b[0] + b[2]) * 0.5
    };
    if lon > 180.0 {
        lon -= 360.0;
    }
    let center = [round6(lon), round6((b[1] + b[3]) * 0.5)];
    valid_coord(center).then_some(center)
}

fn polygons_centroid(coords: &[Vec<Vec<[f64; 2]>>]) -> Option<[f64; 2]> {
    bounds_centroid(coords.iter().filter_map(|rings| rings.first()).flatten())
}

fn line_centroid(locs: &[Location]) -> Option<[f64; 2]> {
    let pts: Vec<[f64; 2]> = locs.iter().copied().map(valid_deg).collect::<Option<_>>()?;
    bounds_centroid(pts.iter())
}

#[derive(Clone, Copy)]
struct TagRule {
    osm_value: &'static str,
    category: &'static str,
    tags: &'static [&'static str],
    quality: f64,
    prominence: f64,
    sight: Option<f64>,
    offbeat: Option<f64>,
    commercial: bool,
}

const DEFAULT_RULE: TagRule = TagRule {
    osm_value: "",
    category: "",
    tags: &[],
    quality: 4.2,
    prominence: 10.0,
    sight: None,
    offbeat: None,
    commercial: false,
};

const TOURISM_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "museum",
        category: "museum",
        tags: &["arts_and_culture", "sight"],
        quality: 5.8,
        prominence: 30.0,
        sight: Some(6.8),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "gallery",
        category: "gallery",
        tags: &["arts_and_culture", "sight"],
        quality: 5.4,
        prominence: 22.0,
        sight: Some(6.0),
        offbeat: Some(5.2),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "attraction",
        category: "attraction",
        tags: &["sightseeing", "sight"],
        quality: 5.5,
        prominence: 28.0,
        sight: Some(6.6),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "viewpoint",
        category: "viewpoint",
        tags: &["sightseeing", "outdoors", "sight", "offbeat"],
        quality: 5.2,
        prominence: 18.0,
        sight: Some(6.2),
        offbeat: Some(5.6),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "zoo",
        category: "zoo",
        tags: &["sightseeing", "outdoors", "sight"],
        quality: 6.0,
        prominence: 35.0,
        sight: Some(7.0),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "aquarium",
        category: "aquarium",
        tags: &["sightseeing", "sight"],
        quality: 6.0,
        prominence: 32.0,
        sight: Some(6.8),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "theme_park",
        category: "theme_park",
        tags: &["sightseeing", "sight"],
        quality: 5.6,
        prominence: 30.0,
        sight: Some(6.4),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "picnic_site",
        category: "picnic_site",
        tags: &["parks_and_nature", "outdoors"],
        quality: 4.4,
        prominence: 8.0,
        ..DEFAULT_RULE
    },
];

const HISTORIC_CASTLE: TagRule = TagRule {
    tags: &["history", "arts_and_culture", "heritage", "sight"],
    quality: 6.2,
    prominence: 36.0,
    sight: Some(7.4),
    ..DEFAULT_RULE
};
const HISTORIC_RUIN: TagRule = TagRule {
    tags: &["history", "heritage", "sight", "offbeat"],
    quality: 5.5,
    prominence: 24.0,
    sight: Some(6.4),
    offbeat: Some(6.4),
    ..DEFAULT_RULE
};
const HISTORIC_ODD: TagRule = TagRule {
    tags: &["history", "heritage", "sight", "offbeat"],
    quality: 5.4,
    prominence: 22.0,
    sight: Some(6.2),
    offbeat: Some(6.2),
    ..DEFAULT_RULE
};

const HISTORIC_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "monument",
        category: "monument",
        tags: &["history", "arts_and_culture", "heritage", "sight"],
        quality: 5.5,
        prominence: 25.0,
        sight: Some(6.5),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "memorial",
        category: "memorial",
        tags: &["history", "heritage", "sight"],
        quality: 5.0,
        prominence: 18.0,
        sight: Some(5.8),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "castle",
        category: "castle",
        ..HISTORIC_CASTLE
    },
    TagRule {
        osm_value: "palace",
        category: "palace",
        ..HISTORIC_CASTLE
    },
    TagRule {
        osm_value: "fort",
        category: "fort",
        ..HISTORIC_CASTLE
    },
    TagRule {
        osm_value: "ruins",
        category: "ruins",
        ..HISTORIC_RUIN
    },
    TagRule {
        osm_value: "archaeological_site",
        category: "archaeological_site",
        ..HISTORIC_RUIN
    },
    TagRule {
        osm_value: "lighthouse",
        category: "lighthouse",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "windmill",
        category: "windmill",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "city_gate",
        category: "city_gate",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "tower",
        category: "tower",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "manor",
        category: "manor",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "battlefield",
        category: "battlefield",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "locomotive",
        category: "locomotive",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "aircraft",
        category: "aircraft",
        ..HISTORIC_ODD
    },
    TagRule {
        osm_value: "ship",
        category: "ship",
        ..HISTORIC_ODD
    },
];

const AMENITY_BAR: TagRule = TagRule {
    tags: &["food_and_drink", "nightlife"],
    quality: 4.8,
    prominence: 13.0,
    commercial: true,
    ..DEFAULT_RULE
};
const AMENITY_VENUE: TagRule = TagRule {
    tags: &["arts_and_culture", "sight"],
    quality: 5.4,
    prominence: 22.0,
    sight: Some(5.8),
    ..DEFAULT_RULE
};

const AMENITY_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "cafe",
        category: "cafe",
        tags: &["food_and_drink", "coffee"],
        quality: 4.8,
        prominence: 12.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "restaurant",
        category: "restaurant",
        tags: &["food_and_drink"],
        quality: 4.8,
        prominence: 14.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "bar",
        category: "bar",
        ..AMENITY_BAR
    },
    TagRule {
        osm_value: "pub",
        category: "pub",
        ..AMENITY_BAR
    },
    TagRule {
        osm_value: "biergarten",
        category: "biergarten",
        ..AMENITY_BAR
    },
    TagRule {
        osm_value: "ice_cream",
        category: "ice_cream",
        tags: &["food_and_drink"],
        quality: 4.5,
        prominence: 10.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "fast_food",
        category: "fast_food",
        tags: &["food_and_drink"],
        quality: 3.8,
        prominence: 10.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "food_court",
        category: "food_court",
        tags: &["food_and_drink"],
        quality: 4.5,
        prominence: 10.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "marketplace",
        category: "marketplace",
        tags: &["food_and_drink", "shopping", "sight"],
        quality: 5.4,
        prominence: 22.0,
        sight: Some(5.8),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "theatre",
        category: "theatre",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "cinema",
        category: "cinema",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "arts_centre",
        category: "arts_centre",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "music_venue",
        category: "music_venue",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "concert_hall",
        category: "concert_hall",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "planetarium",
        category: "planetarium",
        ..AMENITY_VENUE
    },
    TagRule {
        osm_value: "fountain",
        category: "fountain",
        tags: &["sightseeing", "sight"],
        quality: 4.9,
        prominence: 15.0,
        sight: Some(5.6),
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "bicycle_rental",
        category: "bicycle_rental",
        tags: &["cycling"],
        quality: 4.5,
        prominence: 10.0,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "bicycle_repair_station",
        category: "bicycle_repair",
        tags: &["cycling"],
        quality: 4.5,
        prominence: 10.0,
        ..DEFAULT_RULE
    },
];

const LEISURE_PARK: TagRule = TagRule {
    tags: &["parks_and_nature", "outdoors"],
    quality: 5.2,
    prominence: 20.0,
    ..DEFAULT_RULE
};
const LEISURE_BANDSTAND: TagRule = TagRule {
    tags: &["parks_and_nature", "outdoors", "sight", "offbeat"],
    quality: 5.0,
    prominence: 14.0,
    sight: Some(5.5),
    offbeat: Some(5.6),
    ..DEFAULT_RULE
};
const LEISURE_VENUE: TagRule = TagRule {
    tags: &["outdoors"],
    quality: 5.0,
    prominence: 25.0,
    ..DEFAULT_RULE
};

const LEISURE_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "park",
        category: "park",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "garden",
        category: "garden",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "nature_reserve",
        category: "nature_reserve",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "dog_park",
        category: "dog_park",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "common",
        category: "common",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "playground",
        category: "playground",
        ..LEISURE_PARK
    },
    TagRule {
        osm_value: "bandstand",
        category: "bandstand",
        ..LEISURE_BANDSTAND
    },
    TagRule {
        osm_value: "bird_hide",
        category: "bird_hide",
        ..LEISURE_BANDSTAND
    },
    TagRule {
        osm_value: "stadium",
        category: "stadium",
        ..LEISURE_VENUE
    },
    TagRule {
        osm_value: "marina",
        category: "marina",
        ..LEISURE_VENUE
    },
    TagRule {
        osm_value: "water_park",
        category: "water_park",
        ..LEISURE_VENUE
    },
];

const NATURAL_PLAIN: TagRule = TagRule {
    tags: &["parks_and_nature", "nature", "outdoors", "sight"],
    quality: 5.4,
    prominence: 22.0,
    sight: Some(6.4),
    ..DEFAULT_RULE
};
const NATURAL_OFFBEAT: TagRule = TagRule {
    tags: &["parks_and_nature", "nature", "outdoors", "sight", "offbeat"],
    quality: 5.4,
    prominence: 22.0,
    sight: Some(6.4),
    offbeat: Some(6.0),
    ..DEFAULT_RULE
};

const NATURAL_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "peak",
        category: "peak",
        ..NATURAL_PLAIN
    },
    TagRule {
        osm_value: "spring",
        category: "spring",
        ..NATURAL_PLAIN
    },
    TagRule {
        osm_value: "beach",
        category: "beach",
        ..NATURAL_PLAIN
    },
    TagRule {
        osm_value: "cliff",
        category: "cliff",
        ..NATURAL_PLAIN
    },
    TagRule {
        osm_value: "glacier",
        category: "glacier",
        ..NATURAL_PLAIN
    },
    TagRule {
        osm_value: "waterfall",
        category: "waterfall",
        ..NATURAL_OFFBEAT
    },
    TagRule {
        osm_value: "cave_entrance",
        category: "cave",
        ..NATURAL_OFFBEAT
    },
    TagRule {
        osm_value: "arch",
        category: "natural_arch",
        ..NATURAL_OFFBEAT
    },
    TagRule {
        osm_value: "geyser",
        category: "geyser",
        ..NATURAL_OFFBEAT
    },
    TagRule {
        osm_value: "hot_spring",
        category: "hot_spring",
        ..NATURAL_OFFBEAT
    },
];

const SHOP_FOOD: TagRule = TagRule {
    tags: &["shopping", "food_and_drink"],
    quality: 4.7,
    prominence: 11.0,
    commercial: true,
    ..DEFAULT_RULE
};
const SHOP_ARTS: TagRule = TagRule {
    tags: &["shopping", "arts_and_culture", "offbeat"],
    quality: 5.0,
    prominence: 12.0,
    offbeat: Some(5.4),
    commercial: true,
    ..DEFAULT_RULE
};
const SHOP_GENERAL: TagRule = TagRule {
    category: "shop",
    tags: &["shopping"],
    quality: 4.3,
    prominence: 10.0,
    commercial: true,
    ..DEFAULT_RULE
};
const SHOP_EVERYDAY: TagRule = TagRule {
    tags: &["shopping"],
    quality: 4.0,
    prominence: 14.0,
    commercial: true,
    ..DEFAULT_RULE
};

const SHOP_RULES: &[TagRule] = &[
    TagRule {
        osm_value: "bakery",
        category: "bakery",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "pastry",
        category: "pastry",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "chocolate",
        category: "confectionery",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "confectionery",
        category: "confectionery",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "coffee",
        category: "coffee_shop",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "tea",
        category: "tea_shop",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "deli",
        category: "deli",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "cheese",
        category: "deli",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "butcher",
        category: "butcher",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "greengrocer",
        category: "produce_market",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "farm",
        category: "produce_market",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "wine",
        category: "wine_shop",
        ..SHOP_FOOD
    },
    TagRule {
        osm_value: "books",
        category: "bookstore",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "record",
        category: "record_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "music",
        category: "record_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "art",
        category: "art_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "craft",
        category: "craft_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "antiques",
        category: "antiques",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "second_hand",
        category: "vintage_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "vintage",
        category: "vintage_shop",
        ..SHOP_ARTS
    },
    TagRule {
        osm_value: "bicycle",
        category: "bike_shop",
        tags: &["shopping", "cycling"],
        quality: 5.0,
        prominence: 14.0,
        commercial: true,
        ..DEFAULT_RULE
    },
    TagRule {
        osm_value: "florist",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "garden_centre",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "gift",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "stationery",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "toys",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "games",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "outdoor",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "sports",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "clothes",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "shoes",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "hardware",
        ..SHOP_GENERAL
    },
    TagRule {
        osm_value: "supermarket",
        category: "supermarket",
        ..SHOP_EVERYDAY
    },
    TagRule {
        osm_value: "convenience",
        category: "convenience_store",
        ..SHOP_EVERYDAY
    },
    TagRule {
        osm_value: "department_store",
        category: "shopping_centre",
        ..SHOP_EVERYDAY
    },
    TagRule {
        osm_value: "mall",
        category: "shopping_centre",
        ..SHOP_EVERYDAY
    },
    TagRule {
        osm_value: "pharmacy",
        category: "pharmacy",
        ..SHOP_EVERYDAY
    },
    TagRule {
        osm_value: "chemist",
        category: "pharmacy",
        ..SHOP_EVERYDAY
    },
];

fn lookup_rule(rules: &[TagRule], val: &str) -> Option<TagRule> {
    rules.iter().find(|r| r.osm_value == val).copied()
}

fn classify_tourism(t: &RawTags) -> Option<TagRule> {
    let v = t.tourism.as_deref()?;
    match v {
        "artwork" => {
            let category = match t.artwork_type.as_deref() {
                Some("mural" | "graffiti") => "mural",
                Some("sculpture" | "statue" | "bust") => "sculpture",
                _ => "artwork",
            };
            Some(TagRule {
                category,
                tags: &["artwork", "arts_and_culture", "sight", "offbeat"],
                quality: 5.0,
                prominence: 16.0,
                sight: Some(5.6),
                offbeat: Some(6.0),
                ..DEFAULT_RULE
            })
        }
        "information" if matches!(t.information.as_deref(), Some("visitor_centre" | "office")) => Some(TagRule {
            category: "visitor_centre",
            tags: &["sightseeing"],
            quality: 4.8,
            prominence: 14.0,
            ..DEFAULT_RULE
        }),
        _ => lookup_rule(TOURISM_RULES, v),
    }
}

fn classify_historic(t: &RawTags, notable: bool) -> Option<TagRule> {
    let v = t.historic.as_deref()?;
    if let Some(rule) = lookup_rule(HISTORIC_RULES, v) {
        return Some(rule);
    }
    matches!(
        v,
        "building" | "heritage" | "house" | "church" | "bridge" | "fountain" | "plaque" | "milestone" | "wayside_shrine"
    )
    .then(|| {
        let sight = (notable || matches!(v, "fountain" | "bridge" | "church" | "heritage")).then_some(5.5);
        TagRule {
            category: "historic_site",
            tags: &["history", "heritage"],
            quality: 4.8,
            prominence: 14.0,
            sight,
            ..DEFAULT_RULE
        }
    })
}

fn classify_amenity(t: &RawTags, notable: bool, is_heritage: bool) -> Option<TagRule> {
    let v = t.amenity.as_deref()?;
    match v {
        "library" => Some(TagRule {
            category: "library",
            tags: &["arts_and_culture", "civic"],
            quality: 5.2,
            prominence: 20.0,
            sight: notable.then_some(5.6),
            ..DEFAULT_RULE
        }),
        "place_of_worship" if notable || is_heritage => Some(TagRule {
            category: "place_of_worship",
            tags: &["civic", "architecture", "sight"],
            quality: 5.4,
            prominence: 24.0,
            sight: Some(6.0),
            ..DEFAULT_RULE
        }),
        _ => lookup_rule(AMENITY_RULES, v),
    }
}

fn classify_leisure(t: &RawTags, area_m2: Option<f64>, notable: bool, is_heritage: bool) -> Option<TagRule> {
    let v = t.leisure.as_deref()?;
    let mut rule = lookup_rule(LEISURE_RULES, v)?;
    if matches!(v, "park" | "garden" | "nature_reserve") {
        let big = area_m2.is_some_and(|a| a >= 25_000.0);
        if big || notable || is_heritage || v == "garden" {
            rule.sight = Some(if notable || big { 6.2 } else { 5.4 });
        }
    }
    Some(rule)
}

/// Classify a named OSM feature into category, tags, and heuristic scores.
/// Returns `None` for non-place, unnamed, disused, or private features.
fn classify(t: &RawTags, area_m2: Option<f64>) -> Option<Classified> {
    if t.disused || !t.has_name() {
        return None;
    }
    let name = t.name.as_deref()?;
    let private = matches!(t.access.as_deref(), Some("private" | "no"));
    let notable = t.has_wikidata || t.has_wikipedia;
    let is_heritage = t.heritage.is_some() || t.historic.is_some();

    let rule = classify_tourism(t)
        .or_else(|| classify_historic(t, notable))
        .or_else(|| classify_amenity(t, notable, is_heritage))
        .or_else(|| classify_leisure(t, area_m2, notable, is_heritage))
        .or_else(|| t.natural.as_deref().and_then(|v| lookup_rule(NATURAL_RULES, v)))
        .or_else(|| t.shop.as_deref().and_then(|v| lookup_rule(SHOP_RULES, v)))?;

    // Skip private non-landmarks (private shops, private pools, etc.).
    if private && rule.sight.is_none() && !is_heritage && !notable {
        return None;
    }

    let mut tags: BTreeSet<&'static str> = rule.tags.iter().copied().collect();
    if rule.sight.is_some() {
        tags.insert("sight");
    }
    if is_heritage {
        tags.insert("heritage");
    }

    let mut base_quality = rule.quality;
    let is_chain = rule.commercial && (t.has_brand_wikidata || t.brand.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(name)));
    if is_chain {
        tags.insert("chain");
        base_quality -= 0.7;
    }

    // Richness and prominence bonuses from OSM metadata.
    let mut quality = base_quality;
    let mut prominence = rule.prominence;
    if notable {
        quality += 1.5;
        prominence += 40.0;
    }
    if is_heritage {
        quality += 0.8;
        prominence += 15.0;
    }
    if t.has_website {
        quality += 0.4;
        prominence += 5.0;
    }
    if t.has_opening_hours {
        quality += 0.4;
        prominence += 4.0;
    }
    if t.has_description {
        quality += 0.4;
        prominence += 4.0;
    }
    if t.has_address {
        quality += 0.3;
        prominence += 3.0;
    }
    if let Some(a) = area_m2
        && a > 100.0
    {
        quality += 0.3;
        prominence += ((a.log10() - 2.0).clamp(0.0, 4.0)) * 5.0;
    }
    quality = round1(quality.clamp(1.0, 9.5));
    prominence = round1(prominence.clamp(1.0, 100.0));

    let sightseeing = rule.sight.map(|mut s| {
        if notable {
            s += 1.4;
        }
        if is_heritage {
            s += 0.5;
        }
        if let Some(a) = area_m2
            && a >= 50_000.0
        {
            s += 0.5;
        }
        round1(s.clamp(1.0, 9.5))
    });
    let offbeat = rule.offbeat.map(|mut o| {
        if is_chain {
            o -= 1.5;
        }
        if notable || t.has_description {
            o += 0.8;
        }
        round1(o.clamp(1.0, 9.0))
    });

    tags.insert(rule.category);
    let tags: Vec<String> = tags.into_iter().map(str::to_string).collect();

    Some(Classified {
        category: rule.category.to_string(),
        tags,
        quality,
        prominence,
        sightseeing,
        offbeat,
    })
}

fn parse_bbox(raw: &str) -> Result<[f64; 4]> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("invalid --bbox {raw:?}: expected west,south,east,north"))?;
    ensure!(parts.len() == 4, "invalid --bbox {raw:?}: expected west,south,east,north");
    let b = [parts[0], parts[1], parts[2], parts[3]];
    ensure!(
        b.iter().all(|v| v.is_finite())
            && b[0] <= b[2]
            && b[1] <= b[3]
            && (-180.0..=180.0).contains(&b[0])
            && (-180.0..=180.0).contains(&b[2])
            && (-90.0..=90.0).contains(&b[1])
            && (-90.0..=90.0).contains(&b[3]),
        "invalid --bbox {raw:?}: coordinates must satisfy west <= east, south <= north within world bounds"
    );
    Ok(b)
}

fn in_bbox(pt: [f64; 2], bbox: Option<[f64; 4]>) -> bool {
    bbox.is_none_or(|b| pt[0] >= b[0] && pt[0] <= b[2] && pt[1] >= b[1] && pt[1] <= b[3])
}

fn feature_json(id: &str, name: &str, c: &Classified, geom: Value, polygon_point: Option<[f64; 2]>) -> Value {
    let mut props = Map::new();
    props.insert("id".into(), json!(id));
    props.insert("name".into(), json!(name));
    props.insert("category".into(), json!(c.category));
    props.insert("tags".into(), json!(c.tags));
    props.insert("quality".into(), json!(c.quality));
    props.insert("prominence".into(), json!(c.prominence));
    if let Some(s) = c.sightseeing {
        props.insert("sightseeing".into(), json!(s));
    }
    if let Some(o) = c.offbeat {
        props.insert("offbeat".into(), json!(o));
    }
    if let Some(pt) = polygon_point {
        props.insert("point".into(), json!(pt));
    }
    json!({
        "type": "Feature",
        "properties": Value::Object(props),
        "geometry": geom,
    })
}

fn polygons_geometry(polys: &[area::Polygon]) -> Option<(Value, [f64; 2])> {
    let rings_of = |p: &area::Polygon| -> Option<Vec<Vec<[f64; 2]>>> {
        if p.outer.len() < 4 {
            return None;
        }
        let outer: Vec<[f64; 2]> = p.outer.iter().copied().map(valid_deg).collect::<Option<_>>()?;
        let mut rings = Vec::with_capacity(1 + p.inners.len());
        rings.push(outer);
        for inner in &p.inners {
            if inner.len() >= 4
                && let Some(valid_inner) = inner.iter().copied().map(valid_deg).collect::<Option<Vec<_>>>()
            {
                rings.push(valid_inner);
            }
        }
        Some(rings)
    };
    let coords: Vec<Vec<Vec<[f64; 2]>>> = polys.iter().filter_map(rings_of).collect();
    if coords.is_empty() {
        return None;
    }
    let center = polygons_centroid(&coords)?;
    let geom = if coords.len() == 1 {
        json!({"type": "Polygon", "coordinates": coords[0]})
    } else {
        json!({"type": "MultiPolygon", "coordinates": coords})
    };
    Some((geom, center))
}

fn default_region(pbf: &Path) -> String {
    let name = pbf.file_name().and_then(|s| s.to_str()).unwrap_or("osm-places");
    name.trim_end_matches(".osm.pbf")
        .trim_end_matches(".pbf")
        .trim_end_matches("-latest")
        .to_string()
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub struct ExtractSummary {
    pub total: usize,
    pub sights: usize,
    pub offbeat: usize,
    pub polygons: usize,
}

/// Extract named places from `pbf` and write a `PlaceList`-compatible GeoJSON file to `out`.
pub fn extract(pbf_path: &Path, out_path: &Path, region: Option<&str>, bbox: Option<[f64; 4]>, min_quality: Option<f64>) -> Result<ExtractSummary> {
    if let Some(q) = min_quality {
        ensure!(q.is_finite() && (0.0..=10.0).contains(&q), "--min-quality must be between 0 and 10");
    }
    let region_name = region.map(str::to_string).unwrap_or_else(|| default_region(pbf_path));
    if region_name.is_empty() {
        bail!("--region must be a non-empty string");
    }
    let pbf = Pbf::open(pbf_path).with_context(|| format!("opening {}", pbf_path.display()))?;
    let ranges = pbf.ranges()?;
    ranges.cover(pbf.len()).with_context(|| pbf_path.display().to_string())?;

    let read_tags = |block: &sidewinder_osm::Block, t: sidewinder_osm::pbf::TagIdx| -> Result<RawTags> {
        let mut raw = RawTags::default();
        for kv in block.tags(t) {
            let (k, v) = kv?;
            raw.set(k, v);
        }
        Ok(raw)
    };

    // 1. Named multipolygon / boundary relations that classify as places.
    let relations: Vec<(i64, RawTags, Vec<i64>)> = pbf
        .each(ranges.relations.clone(), |seq, block| {
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            let mut out = Vec::new();
            block
                .relations(|r| {
                    let tags = read_tags(block, r.tags).with_context(|| format!("relation {}", r.id))?;
                    if matches!(tags.relation_type.as_deref(), Some("multipolygon" | "boundary")) && classify(&tags, None).is_some() {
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

    let mut member_ways: Vec<i64> = relations.iter().flat_map(|r| r.2.iter().copied()).collect();
    member_ways.sort_unstable();
    member_ways.dedup();

    // 2. Ways that classify as places or belong to a matched relation.
    let ways: Vec<(i64, Option<RawTags>, Vec<i64>)> = pbf
        .each(ranges.ways.clone(), |seq, block| {
            ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
            let mut out = Vec::new();
            block
                .ways(|w| {
                    let is_member = member_ways.binary_search(&w.id).is_ok();
                    let tags = read_tags(block, w.tags).with_context(|| format!("way {}", w.id))?;
                    let keep = classify(&tags, None).is_some();
                    if keep || is_member {
                        out.push((w.id, keep.then_some(tags), sidewinder_osm::pbf::refs(w.refs)?));
                    }
                    Ok(())
                })
                .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
            Ok(out)
        })?
        .into_iter()
        .flatten()
        .collect();

    // 3. Nodes: collect coordinates for way refs + named place nodes.
    let mut wanted: Vec<i64> = ways.iter().flat_map(|w| w.2.iter().copied()).collect();
    wanted.par_sort_unstable();
    wanted.dedup();

    type NodeFound = (Vec<(usize, Location)>, Vec<(i64, RawTags, Location)>);
    let node_chunks: Vec<NodeFound> = pbf.each(ranges.nodes.clone(), |seq, block| {
        ranges.holds(seq, block).with_context(|| pbf_path.display().to_string())?;
        let mut at = Vec::new();
        let mut points = Vec::new();
        let (mut from, mut last) = (0usize, i64::MIN);
        block
            .nodes(|id, lon, lat, node_tags| {
                if id < last {
                    from = 0;
                }
                last = id;
                let i = from + wanted[from..].partition_point(|&x| x < id);
                if wanted.get(i) == Some(&id) {
                    at.push((i, [lon, lat]));
                }
                from = i;
                let mut raw = RawTags::default();
                let mut any = false;
                for kv in block.tags(node_tags) {
                    let (k, v) = kv.with_context(|| format!("node {id}"))?;
                    raw.set(k, v);
                    any = true;
                }
                if any && classify(&raw, None).is_some() {
                    points.push((id, raw, [lon, lat]));
                }
                Ok(())
            })
            .with_context(|| format!("{}: block {seq}", pbf_path.display()))?;
        Ok((at, points))
    })?;

    let mut locations: Vec<Option<Location>> = vec![None; wanted.len()];
    let mut node_places: Vec<(i64, RawTags, Location)> = Vec::new();
    for (at, pts) in node_chunks {
        for (i, loc) in at {
            locations[i] = Some(loc);
        }
        node_places.extend(pts);
    }

    let resolve_line = |refs: &[i64]| -> Option<Vec<Location>> { refs.iter().map(|id| wanted.binary_search(id).ok().and_then(|i| locations[i])).collect() };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let part_path = unique_part_path(out_path, "places.geojson");
    let mut guard = PartGuard::new(part_path.clone());
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&part_path)
        .with_context(|| format!("creating {}", part_path.display()))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let attribution = json!([{
        "source": "osm",
        "credit": "© OpenStreetMap contributors",
        "licence": "ODbL-1.0",
        "url": "https://www.openstreetmap.org/copyright",
    }]);
    writer.write_all(b"{\"type\":\"FeatureCollection\",\"region\":")?;
    serde_json::to_writer(&mut writer, &region_name)?;
    writer.write_all(b",\"builtAt\":")?;
    serde_json::to_writer(&mut writer, &now_rfc3339())?;
    writer.write_all(b",\"attribution\":")?;
    serde_json::to_writer(&mut writer, &attribution)?;
    writer.write_all(b",\"features\":[")?;

    let mut summary = ExtractSummary {
        total: 0,
        sights: 0,
        offbeat: 0,
        polygons: 0,
    };
    let mut write_place = |id: String, name: &str, c: Classified, geom: Value, pt: [f64; 2], poly_pt: Option<[f64; 2]>| -> Result<()> {
        if !valid_coord(pt) || !in_bbox(pt, bbox) {
            return Ok(());
        }
        if min_quality.is_some_and(|min| c.quality < min) {
            return Ok(());
        }
        let feature = feature_json(&id, name, &c, geom, poly_pt);
        if summary.total > 0 {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut writer, &feature)?;
        if c.sightseeing.is_some() {
            summary.sights += 1;
        }
        if c.offbeat.is_some() {
            summary.offbeat += 1;
        }
        if poly_pt.is_some() {
            summary.polygons += 1;
        }
        summary.total += 1;
        Ok(())
    };

    // Emit nodes in deterministic ID order.
    node_places.sort_by_key(|(id, _, _)| *id);
    for (id, tags, loc) in &node_places {
        let Some(pt) = valid_deg(*loc) else { continue };
        if let Some(c) = classify(tags, None)
            && let Some(name) = tags.name.as_deref()
        {
            write_place(format!("osm:node/{id}"), name, c, json!({"type": "Point", "coordinates": pt}), pt, None)?;
        }
    }

    // Build lookup of way lines for multipolygon relations.
    let mut way_by_id: Vec<(i64, Vec<Location>)> = Vec::new();
    for (id, matched, refs) in &ways {
        let Some(line) = resolve_line(refs) else { continue };
        if member_ways.binary_search(id).is_ok() {
            way_by_id.push((*id, line.clone()));
        }
        let Some(tags) = matched else { continue };
        let Some(name) = tags.name.as_deref() else { continue };
        let closed = line.len() >= 4 && line.first() == line.last() && tags.area_flag.as_deref() != Some("no");
        if closed
            && let Ok(polys) = area::assemble([line.as_slice()])
            && let Some((geom, center)) = polygons_geometry(&polys)
        {
            let a = polygons_area_m2(&polys);
            if let Some(c) = classify(tags, Some(a)) {
                write_place(format!("osm:way/{id}"), name, c, geom, center, Some(center))?;
                continue;
            }
        }
        if !line.is_empty()
            && let Some(pt) = line_centroid(&line)
            && let Some(c) = classify(tags, None)
        {
            write_place(format!("osm:way/{id}"), name, c, json!({"type": "Point", "coordinates": pt}), pt, None)?;
        }
    }

    way_by_id.sort_by_key(|(id, _)| *id);
    for (id, tags, member_ids) in &relations {
        let Some(name) = tags.name.as_deref() else { continue };
        let mut lines: Vec<&[Location]> = Vec::with_capacity(member_ids.len());
        let mut complete = true;
        for wid in member_ids {
            match way_by_id.binary_search_by_key(wid, |(id, _)| *id) {
                Ok(idx) => lines.push(&way_by_id[idx].1),
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        if !complete {
            continue;
        }
        if let Ok(polys) = area::assemble(lines)
            && let Some((geom, center)) = polygons_geometry(&polys)
        {
            let a = polygons_area_m2(&polys);
            if let Some(c) = classify(tags, Some(a)) {
                write_place(format!("osm:relation/{id}"), name, c, geom, center, Some(center))?;
            }
        }
    }

    writer.write_all(b"]}\n")?;
    writer.flush().with_context(|| format!("flushing {}", part_path.display()))?;
    let file = writer
        .into_inner()
        .map_err(|e| e.into_error())
        .with_context(|| format!("finishing {}", part_path.display()))?;
    file.sync_all().with_context(|| format!("syncing {}", part_path.display()))?;
    drop(file);
    fs::rename(&part_path, out_path).with_context(|| format!("renaming {} to {}", part_path.display(), out_path.display()))?;
    guard.disarm();
    Ok(summary)
}

pub fn run(args: Args) -> Result<()> {
    let started = Instant::now();
    let bbox = args.bbox.as_deref().map(parse_bbox).transpose()?;
    let summary = extract(&args.pbf, &args.out, args.region.as_deref(), bbox, args.min_quality)?;
    eprintln!(
        "extract-places: wrote {} places ({} sights, {} offbeat, {} polygons) from {} to {} in {:.1?}",
        summary.total,
        summary.sights,
        summary.offbeat,
        summary.polygons,
        args.pbf.display(),
        args.out.display(),
        started.elapsed()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sidewinder_server::place_list::PlaceList;
    use sidewinder_server::place_source::{AlongAsk, PlaceFilter, PlaceSource};

    #[test]
    fn extracts_tower_grove_places_and_loads_into_place_list() {
        let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let out = std::env::temp_dir().join(format!("sidewinder-extract-places-test-{}.geojson", std::process::id()));
        let summary = extract(&pbf, &out, Some("tower-grove"), None, None).unwrap();
        assert!(summary.total > 20, "expected places in tower-grove fixture, got {}", summary.total);
        assert!(summary.sights > 0, "expected at least one sight in tower-grove fixture");
        assert!(summary.polygons > 0, "expected at least one polygon place (e.g. Tower Grove Park)");

        let list = PlaceList::load(&out).expect("extracted GeoJSON must load cleanly into PlaceList");
        assert_eq!(list.len(), summary.total);

        // Route across Tower Grove Park and South Grand finds sights under the default worth_seeing filter.
        let line = [[-90.262, 38.606], [-90.243, 38.606]];
        let filter = PlaceFilter::worth_seeing();
        let ask = AlongAsk {
            corridor: 250.0,
            limit: 10,
            filter: &filter,
            exclude: &[],
            only: None,
            open_at: None,
            open_filter: None,
        };
        let found = list.along(&line, &ask).unwrap().unwrap().found.unwrap();
        assert!(!found.places.is_empty(), "expected worth-seeing places along Tower Grove Park");
        let credits = (found.credits)(1);
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0]["source"], "osm");

        let _ = fs::remove_file(&out);
    }

    #[test]
    fn classify_detects_chains_heritage_and_scores() {
        let mut chain_cafe = RawTags::default();
        chain_cafe.set("name", "Starbucks");
        chain_cafe.set("amenity", "cafe");
        chain_cafe.set("brand:wikidata", "Q37158");
        let c = classify(&chain_cafe, None).unwrap();
        assert_eq!(c.category, "cafe");
        assert!(c.tags.contains(&"chain".to_string()));
        assert!(c.tags.contains(&"food_and_drink".to_string()));
        assert!(c.sightseeing.is_none());

        let mut monument = RawTags::default();
        monument.set("name", "Gateway Arch");
        monument.set("historic", "monument");
        monument.set("wikidata", "Q196452");
        let m = classify(&monument, None).unwrap();
        assert_eq!(m.category, "monument");
        assert!(m.tags.contains(&"heritage".to_string()));
        assert!(m.tags.contains(&"sight".to_string()));
        assert!(m.sightseeing.unwrap() >= 7.5);
        assert!(m.quality >= 7.0);
    }

    #[test]
    fn classify_covers_all_osm_keys_precedence_and_edge_cases() {
        let tags = |pairs: &[(&str, &str)]| {
            let mut raw = RawTags::default();
            for &(k, v) in pairs {
                raw.set(k, v);
            }
            raw
        };

        // Gallery gets offbeat score without adding "offbeat" tag.
        let gallery = classify(&tags(&[("name", "Modern Art"), ("tourism", "gallery")]), None).unwrap();
        assert_eq!(gallery.category, "gallery");
        assert!(!gallery.tags.contains(&"offbeat".to_string()));
        assert_eq!(gallery.offbeat, Some(5.2));
        assert_eq!(gallery.sightseeing, Some(6.0));

        // Artwork subtype selection + visitor centre gating.
        let mural = classify(&tags(&[("name", "Wall"), ("tourism", "artwork"), ("artwork_type", "mural")]), None).unwrap();
        assert_eq!(mural.category, "mural");
        let statue = classify(&tags(&[("name", "Hero"), ("tourism", "artwork"), ("artwork_type", "statue")]), None).unwrap();
        assert_eq!(statue.category, "sculpture");
        assert!(classify(&tags(&[("name", "Board"), ("tourism", "information"), ("information", "board")]), None).is_none());
        let vc = classify(
            &tags(&[("name", "Welcome"), ("tourism", "information"), ("information", "visitor_centre")]),
            None,
        )
        .unwrap();
        assert_eq!(vc.category, "visitor_centre");

        // Precedence: unhandled tourism falls through to amenity, while handled tourism shadows it.
        let hotel_cafe = classify(&tags(&[("name", "Grand"), ("tourism", "hotel"), ("amenity", "restaurant")]), None).unwrap();
        assert_eq!(hotel_cafe.category, "restaurant");
        let museum_cafe = classify(&tags(&[("name", "City"), ("tourism", "museum"), ("amenity", "cafe")]), None).unwrap();
        assert_eq!(museum_cafe.category, "museum");

        // Historic site conditional sight + place_of_worship gating.
        let plain_house = classify(&tags(&[("name", "Old House"), ("historic", "house")]), None).unwrap();
        assert_eq!(plain_house.category, "historic_site");
        assert!(plain_house.sightseeing.is_none());
        let notable_house = classify(&tags(&[("name", "Famous House"), ("historic", "house"), ("wikipedia", "en:House")]), None).unwrap();
        assert_eq!(notable_house.sightseeing, Some(7.4)); // 5.5 base + 1.4 wikipedia + 0.5 heritage
        assert!(classify(&tags(&[("name", "Chapel"), ("amenity", "place_of_worship")]), None).is_none());
        let abbey = classify(&tags(&[("name", "Abbey"), ("amenity", "place_of_worship"), ("heritage", "1")]), None).unwrap();
        assert_eq!(abbey.category, "place_of_worship");
        assert_eq!(abbey.sightseeing, Some(6.5)); // 6.0 base + 0.5 heritage

        // Leisure area threshold (25,000 m^2) and garden always sight.
        let small_park = classify(&tags(&[("name", "Pocket Park"), ("leisure", "park")]), Some(10_000.0)).unwrap();
        assert!(small_park.sightseeing.is_none());
        let big_park = classify(&tags(&[("name", "Forest Park"), ("leisure", "park")]), Some(30_000.0)).unwrap();
        assert_eq!(big_park.sightseeing, Some(6.2));
        let garden = classify(&tags(&[("name", "Rose Garden"), ("leisure", "garden")]), None).unwrap();
        assert_eq!(garden.sightseeing, Some(5.4));

        // Natural landmarks + shops + private filtering.
        let arch = classify(&tags(&[("name", "Stone Arch"), ("natural", "arch")]), None).unwrap();
        assert_eq!(arch.category, "natural_arch");
        assert!(arch.tags.contains(&"offbeat".to_string()));
        let bookstore = classify(&tags(&[("name", "Left Bank"), ("shop", "books"), ("brand", "Left Bank")]), None).unwrap();
        assert_eq!(bookstore.category, "bookstore");
        assert!(bookstore.tags.contains(&"chain".to_string()));
        assert_eq!(bookstore.offbeat, Some(3.9));
        assert!(classify(&tags(&[("name", "Private Shop"), ("shop", "bakery"), ("access", "private")]), None).is_none());
        assert!(classify(&tags(&[("name", "Private Castle"), ("historic", "castle"), ("access", "private")]), None).is_some());
    }

    #[test]
    fn antimeridian_polygon_area_avoids_i32_overflow() {
        // 0.2 deg wide (straddling 180 deg) x 0.1 deg high at equator:
        // ~22,264 m x 11,054 m ≈ 2.46e8 m^2. Note dx = +1.799e9 - (-1.799e9) overflows i32.
        let poly = area::Polygon {
            outer: vec![
                [1_799_000_000, 0],
                [-1_799_000_000, 0],
                [-1_799_000_000, 1_000_000],
                [1_799_000_000, 1_000_000],
                [1_799_000_000, 0],
            ],
            inners: vec![],
        };
        let m2 = polygons_area_m2(&[poly]);
        assert!((m2 - 246_106_000.0).abs() < 1_000_000.0, "unexpected area {m2}");

        // Antimeridian polygon centroid at +179.5 and -179.5 must land near +-180, not 0.
        let anti = area::Polygon {
            outer: vec![
                [1_795_000_000, 10_000_000],
                [-1_795_000_000, 10_000_000],
                [-1_795_000_000, 20_000_000],
                [1_795_000_000, 20_000_000],
                [1_795_000_000, 10_000_000],
            ],
            inners: vec![],
        };
        let (_, center) = polygons_geometry(&[anti]).unwrap();
        assert!(center[0].abs() > 179.0, "antimeridian centroid fell near 0: {center:?}");
        assert_eq!(center, [180.0, 1.5]);

        let asym_east = area::Polygon {
            outer: vec![
                [1_796_000_000, 0],
                [-1_798_000_000, 0],
                [-1_798_000_000, 10_000_000],
                [1_796_000_000, 10_000_000],
                [1_796_000_000, 0],
            ],
            inners: vec![],
        };
        let (_, asym_center) = polygons_geometry(&[asym_east]).unwrap();
        assert_eq!(asym_center, [179.9, 0.5]);

        let asym_west = area::Polygon {
            outer: vec![
                [1_798_000_000, 0],
                [-1_796_000_000, 0],
                [-1_796_000_000, 10_000_000],
                [1_798_000_000, 10_000_000],
                [1_798_000_000, 0],
            ],
            inners: vec![],
        };
        let (_, asym_w_center) = polygons_geometry(&[asym_west]).unwrap();
        assert_eq!(asym_w_center, [-179.9, 0.5]);
    }

    #[test]
    fn rejects_out_of_range_coords_and_computes_centroid_from_validated_polygons() {
        let invalid = area::Polygon {
            outer: vec![[2_000_000_000, 0], [2_001_000_000, 0], [2_001_000_000, 10_000_000], [2_000_000_000, 0]],
            inners: vec![],
        };
        let valid = area::Polygon {
            outer: vec![
                [10_000_000, 20_000_000],
                [30_000_000, 20_000_000],
                [30_000_000, 40_000_000],
                [10_000_000, 20_000_000],
            ],
            inners: vec![],
        };
        let (_, center) = polygons_geometry(&[invalid, valid]).unwrap();
        assert_eq!(center, [2.0, 3.0]);
        assert!(
            polygons_geometry(&[area::Polygon {
                outer: vec![[2_000_000_000, 0], [0, 0], [0, 1], [2_000_000_000, 0]],
                inners: vec![],
            }])
            .is_none()
        );
        assert!(line_centroid(&[[0, 1_000_000_000]]).is_none());
    }

    #[test]
    fn failed_extract_leaves_no_temp_files_or_corrupt_output() {
        let dir = std::env::temp_dir().join(format!("sidewinder-extract-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("places.geojson");
        fs::write(&out, b"existing").unwrap();
        assert!(extract(&dir.join("missing.osm.pbf"), &out, Some("test"), None, None).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"existing");
        assert!(extract(&dir.join("missing.osm.pbf"), &out, Some(""), None, None).is_err());
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".part"))
            .collect();
        assert!(leftover.is_empty(), "leftover part files: {leftover:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
