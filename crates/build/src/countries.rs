//! Which country a place is in, and the rules that come with it: which side
//! traffic drives on, and national access defaults (`tags::Rules`;
//! historical notes, "Country rules").
//!
//! The borders are GraphHopper 11.1's countries.geojson (OpenStreetMap data,
//! ODbL; borders/README.md), compiled in, so every region of a world build looks
//! up the same ones. A lookup takes the countries whose outline's box holds
//! the point (from a 1° grid), then casts a ray east through just the border
//! edges in the point's 0.1° band of latitude. Nothing is cached or written,
//! so any number of threads can look up at once.

use crate::tags::{Defaults, Rules, TrackHabit};
use anyhow::{Context, Result, bail};

const BORDERS: &str = include_str!("../borders/countries.geojson");

/// What the build looked countries up in, for the graph's meta.
pub const SOURCE: &str = "GraphHopper 11.1 countries.geojson";

/// Countries and territories that drive on the left. GraphHopper 11.1's list
/// misses Bangladesh, Bermuda, Brunei, the Cook Islands, the British Indian
/// Ocean Territory, Montserrat, Niue, St Helena, Tokelau, Hong Kong, Macau,
/// the US Virgin Islands, Norfolk Island, Christmas Island and the Cocos
/// Islands; they're here.
const LEFT_HAND: &[&str] = &[
    "AG", "AI", "AU", "BB", "BD", "BM", "BN", "BS", "BT", "BW", "CC", "CK", "CX", "CY", "DM", "FJ", "FK", "GB", "GD", "GG", "GY", "HK", "ID", "IE", "IM", "IN",
    "IO", "JE", "JM", "JP", "KE", "KI", "KN", "KY", "LC", "LK", "LS", "MO", "MS", "MT", "MU", "MV", "MW", "MY", "MZ", "NA", "NF", "NP", "NR", "NU", "NZ", "PG",
    "PK", "PN", "SB", "SC", "SG", "SH", "SR", "SZ", "TC", "TH", "TK", "TL", "TO", "TT", "TV", "TZ", "UG", "VC", "VG", "VI", "WS", "ZA", "ZM", "ZW",
];

/// Direction-tagged lone tracks on one-way streets overwhelmingly run both
/// ways in Latin America; these are two-way ciclovías (#48; MEASUREMENTS).
const TWO_WAY_TRACKS: &[&str] = &[
    "AR", "BO", "BR", "CL", "CO", "CR", "CU", "DO", "EC", "GT", "HN", "MX", "NI", "PA", "PE", "PY", "SV", "UY", "VE",
];

/// Where a trunk is an expressway, closed to bikes and walkers unless tagged
/// (the OSM wiki's access tables; Valhalla agrees but for Croatia).
const TRUNK_CLOSED: &[&str] = &["AT", "BE", "CH", "DK", "FR", "HR", "HU", "SK"];

/// Subdivisions with rules of their own: England and Wales's rights of way,
/// and the Australian states and territories where anyone may ride on a
/// footpath (Queensland, the ACT, the Northern Territory, Tasmania, South
/// Australia, Western Australia; in New South Wales and Victoria only
/// children may).
const REGIONS: &[&str] = &["GB-ENG", "GB-WLS", "AU-QLD", "AU-ACT", "AU-NT", "AU-TAS", "AU-SA", "AU-WA"];
const FOOTPATH_RIDING: &[&str] = &["AU-QLD", "AU-ACT", "AU-NT", "AU-TAS", "AU-SA", "AU-WA"];

/// The rules for a country, or for one of the `REGIONS`.
pub fn rules_for(id: &str) -> Rules {
    let country = id.split('-').next().unwrap_or(id);
    let defaults = match id {
        "GB-ENG" | "GB-WLS" => Defaults::EnglandWales,
        _ if FOOTPATH_RIDING.contains(&id) => Defaults::FootpathRiding,
        "JP" => Defaults::Japan,
        _ if TRUNK_CLOSED.contains(&country) => Defaults::TrunkClosed,
        _ => Defaults::Standard,
    };
    Rules {
        left_hand: LEFT_HAND.contains(&country),
        defaults,
        one_way_tracks: if TWO_WAY_TRACKS.contains(&country) {
            TrackHabit::TwoWay
        } else {
            TrackHabit::BySide
        },
    }
}

/// Degrees of latitude in a band of border edges.
const BAND: f64 = 0.1;

/// One country's (or region's) outline.
struct Area {
    id: String,
    rules: Rules,
    /// West, south, east, north.
    bbox: [f64; 4],
    first_band: i64,
    /// For each band of latitude from `first_band`, the border edges that
    /// cross it, as [x1, y1, x2, y2].
    bands: Vec<Vec<[f64; 4]>>,
}

impl Area {
    fn new(id: String, rings: &[Vec<[f64; 2]>]) -> Area {
        let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for p in rings.iter().flatten() {
            bbox = [bbox[0].min(p[0]), bbox[1].min(p[1]), bbox[2].max(p[0]), bbox[3].max(p[1])];
        }
        let first_band = band(bbox[1]);
        let mut bands = vec![Vec::new(); (band(bbox[3]) - first_band + 1) as usize];
        for ring in rings {
            for e in ring.windows(2) {
                let ([x1, y1], [x2, y2]) = (e[0], e[1]);
                if y1 == y2 {
                    continue; // a level edge never crosses a ray east
                }
                for b in band(y1.min(y2))..=band(y1.max(y2)) {
                    bands[(b - first_band) as usize].push([x1, y1, x2, y2]);
                }
            }
        }
        Area {
            rules: rules_for(&id),
            id,
            bbox,
            first_band,
            bands,
        }
    }

    /// The outline's box, in square degrees: enough to tell an enclave from
    /// the country around it.
    fn size(&self) -> f64 {
        (self.bbox[2] - self.bbox[0]) * (self.bbox[3] - self.bbox[1])
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        let [w, s, e, n] = self.bbox;
        if x < w || x > e || y < s || y > n {
            return false;
        }
        let Some(edges) = self.bands.get((band(y) - self.first_band) as usize) else {
            return false;
        };
        // Even-odd over every ring: holes (Lesotho in South Africa) come out.
        let mut inside = false;
        for &[x1, y1, x2, y2] in edges {
            if (y1 > y) != (y2 > y) && x < x1 + (y - y1) * (x2 - x1) / (y2 - y1) {
                inside = !inside;
            }
        }
        inside
    }
}

fn band(y: f64) -> i64 {
    (y / BAND).floor() as i64
}

/// The borders, ready for lookups.
pub struct Countries {
    countries: Vec<Area>,
    regions: Vec<Area>,
    /// For each 1° cell, 360 across from 180°W and 180 up from 90°S, the
    /// countries an outline's box overlaps.
    cells: Vec<Vec<u16>>,
}

impl Countries {
    /// The borders built into Sidewinder.
    pub fn load() -> Result<Countries> {
        Self::parse(BORDERS)
    }

    fn parse(geojson: &str) -> Result<Countries> {
        let doc: serde_json::Value = serde_json::from_str(geojson).context("reading the country borders")?;
        let mut countries = Vec::new();
        let mut regions = Vec::new();
        let mut cells = vec![Vec::new(); 360 * 180];
        for f in doc["features"].as_array().context("country borders: no features")? {
            let id = f["properties"]["id"].as_str().context("country borders: a feature without an id")?;
            let is_region = REGIONS.contains(&id);
            if id.contains('-') && !is_region {
                continue;
            }
            let geometry = &f["geometry"];
            let polygons: Vec<&serde_json::Value> = match geometry["type"].as_str() {
                Some("Polygon") => vec![&geometry["coordinates"]],
                Some("MultiPolygon") => geometry["coordinates"].as_array().map(|a| a.iter().collect()).unwrap_or_default(),
                other => bail!("country borders: {id} is a {other:?}"),
            };
            let mut rings = Vec::new();
            let mut boxes = Vec::new();
            for polygon in polygons {
                let first = rings.len();
                for ring in polygon.as_array().into_iter().flatten() {
                    let points: Vec<[f64; 2]> = ring
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| Some([p[0].as_f64()?, p[1].as_f64()?]))
                        .collect();
                    rings.push(points);
                }
                // Each polygon's own box, so a country across the date line
                // or with far islands only claims the cells it's near.
                let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for p in rings[first..].iter().flatten() {
                    b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
                }
                boxes.push(b);
            }
            let area = Area::new(id.to_string(), &rings);
            if is_region {
                regions.push(area);
                continue;
            }
            let ix = countries.len() as u16;
            for [w, s, e, n] in boxes {
                for cy in cell_y(s)..=cell_y(n) {
                    for cx in cell_x(w)..=cell_x(e) {
                        let c: &mut Vec<u16> = &mut cells[cy * 360 + cx];
                        if c.last() != Some(&ix) {
                            c.push(ix);
                        }
                    }
                }
            }
            countries.push(area);
        }
        Ok(Countries { countries, regions, cells })
    }

    /// The country at a point, or the region within it that has rules of its
    /// own (`GB-ENG`); None at sea, or where the borders leave a gap. Where
    /// outlines overlap (China's takes in Hong Kong and Macau), the smallest wins.
    pub fn at(&self, lon: f64, lat: f64) -> Option<&str> {
        self.find(lon, lat).map(|i| self.id(i))
    }

    /// The rules at a point: the default ones at sea.
    pub fn rules(&self, lon: f64, lat: f64) -> Rules {
        self.find(lon, lat).map_or(Rules::default(), |i| self.rules_of(i))
    }

    /// As `at`, as a number from 0 to `len()`: for counting, or for looking
    /// up rules without comparing names.
    pub fn find(&self, lon: f64, lat: f64) -> Option<usize> {
        let country = self.cells[cell_y(lat) * 360 + cell_x(lon)]
            .iter()
            .map(|&i| i as usize)
            .filter(|&i| self.countries[i].contains(lon, lat))
            .min_by(|&a, &b| self.countries[a].size().total_cmp(&self.countries[b].size()))?;
        let id = self.countries[country].id.as_str();
        let region = self
            .regions
            .iter()
            .position(|r| r.id.strip_prefix(id).is_some_and(|rest| rest.starts_with('-')) && r.contains(lon, lat));
        Some(region.map_or(country, |r| self.countries.len() + r))
    }

    /// How many countries and regions `find` can answer.
    pub fn len(&self) -> usize {
        self.countries.len() + self.regions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn area(&self, i: usize) -> &Area {
        self.countries.get(i).unwrap_or_else(|| &self.regions[i - self.countries.len()])
    }

    pub fn id(&self, i: usize) -> &str {
        &self.area(i).id
    }

    pub fn rules_of(&self, i: usize) -> Rules {
        self.area(i).rules
    }
}

fn cell_x(lon: f64) -> usize {
    ((lon + 180.0).floor() as i64).clamp(0, 359) as usize
}

fn cell_y(lat: f64) -> usize {
    ((lat + 90.0).floor() as i64).clamp(0, 179) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_countries_and_their_rules() {
        let c = Countries::load().unwrap();
        let cases = [
            ("St. Louis", -90.2, 38.63, Some("US")),
            ("Miami", -80.19, 25.76, Some("US")),
            ("Key West", -81.78, 24.56, Some("US")),
            ("Bimini", -79.27, 25.73, Some("BS")),
            ("Toronto", -79.38, 43.65, Some("CA")),
            ("London", -0.1276, 51.5072, Some("GB-ENG")),
            ("Cardiff", -3.18, 51.48, Some("GB-WLS")),
            ("Edinburgh", -3.19, 55.95, Some("GB")),
            ("Belfast", -5.93, 54.6, Some("GB")),
            ("Dublin", -6.26, 53.35, Some("IE")),
            ("Paris", 2.35, 48.86, Some("FR")),
            ("Berlin", 13.4, 52.52, Some("DE")),
            ("Tokyo", 139.69, 35.69, Some("JP")),
            ("Hong Kong", 114.17, 22.32, Some("HK")),
            ("Shenzhen", 114.06, 22.55, Some("CN")),
            ("Macau", 113.54, 22.19, Some("MO")),
            ("Maseru", 27.48, -29.31, Some("LS")),
            ("Johannesburg", 28.05, -26.2, Some("ZA")),
            ("Suva", 178.44, -18.14, Some("FJ")),
            ("Brisbane", 153.03, -27.47, Some("AU-QLD")),
            ("Perth", 115.86, -31.95, Some("AU-WA")),
            ("Adelaide", 138.6, -34.93, Some("AU-SA")),
            ("Hobart", 147.33, -42.88, Some("AU-TAS")),
            ("Darwin", 130.84, -12.46, Some("AU-NT")),
            ("Canberra", 149.13, -35.28, Some("AU-ACT")),
            ("Sydney", 151.21, -33.87, Some("AU")),
            ("Melbourne", 144.96, -37.81, Some("AU")),
            ("Wellington", 174.78, -41.29, Some("NZ")),
            ("Mid-Atlantic", -30.0, 40.0, None),
        ];
        for (name, lon, lat, want) in cases {
            assert_eq!(c.at(lon, lat), want, "{name}");
        }
        let at = |lon, lat| c.rules(lon, lat);
        assert_eq!(at(-90.2, 38.63), Rules::default());
        assert_eq!(
            at(-0.1276, 51.5072),
            Rules {
                left_hand: true,
                defaults: Defaults::EnglandWales,
                one_way_tracks: TrackHabit::BySide
            }
        );
        assert_eq!(
            at(-3.19, 55.95),
            Rules {
                left_hand: true,
                defaults: Defaults::Standard,
                one_way_tracks: TrackHabit::BySide
            }
        );
        assert_eq!(
            at(139.69, 35.69),
            Rules {
                left_hand: true,
                defaults: Defaults::Japan,
                one_way_tracks: TrackHabit::BySide
            }
        );
        assert_eq!(
            at(2.35, 48.86),
            Rules {
                left_hand: false,
                defaults: Defaults::TrunkClosed,
                one_way_tracks: TrackHabit::BySide
            }
        );
        assert_eq!(
            at(-79.27, 25.73),
            Rules {
                left_hand: true,
                defaults: Defaults::Standard,
                one_way_tracks: TrackHabit::BySide
            }
        );
        for (lon, lat) in [
            (153.03, -27.47),
            (115.86, -31.95),
            (138.6, -34.93),
            (147.33, -42.88),
            (130.84, -12.46),
            (149.13, -35.28),
        ] {
            assert_eq!(
                at(lon, lat),
                Rules {
                    left_hand: true,
                    defaults: Defaults::FootpathRiding,
                    one_way_tracks: TrackHabit::BySide
                },
                "{lon},{lat}"
            );
        }
        for (lon, lat) in [(151.21, -33.87), (144.96, -37.81), (174.78, -41.29)] {
            assert_eq!(
                at(lon, lat),
                Rules {
                    left_hand: true,
                    defaults: Defaults::Standard,
                    one_way_tracks: TrackHabit::BySide
                },
                "{lon},{lat}"
            );
        }
        assert_eq!(at(-30.0, 40.0), Rules::default());
    }

    #[test]
    fn lone_track_habits_at_cities() {
        let c = Countries::load().unwrap();
        for (name, lon, lat, want) in [
            ("Buenos Aires", -58.38, -34.60, TrackHabit::TwoWay),
            ("Mexico City", -99.13, 19.43, TrackHabit::TwoWay),
            ("São Paulo", -46.63, -23.55, TrackHabit::TwoWay),
            ("Santiago", -70.65, -33.45, TrackHabit::TwoWay),
            ("Lima", -77.04, -12.05, TrackHabit::TwoWay),
            ("Bogotá", -74.07, 4.71, TrackHabit::TwoWay),
            ("St. Louis", -90.2, 38.63, TrackHabit::BySide),
            ("Montréal", -73.57, 45.50, TrackHabit::BySide),
            ("Paris", 2.35, 48.86, TrackHabit::BySide),
            ("Berlin", 13.4, 52.52, TrackHabit::BySide),
            ("London", -0.1276, 51.5072, TrackHabit::BySide),
            ("Tokyo", 139.69, 35.69, TrackHabit::BySide),
        ] {
            assert_eq!(c.rules(lon, lat).one_way_tracks, want, "{name}");
        }
        for id in TWO_WAY_TRACKS {
            assert_eq!(rules_for(id).one_way_tracks, TrackHabit::TwoWay, "{id}");
        }
        assert!(rules_for("US").is_default());
    }

    #[test]
    #[ignore]
    fn timing() {
        let t = std::time::Instant::now();
        let c = Countries::load().unwrap();
        eprintln!("load {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let mut n = 0;
        for i in 0..1_000_000 {
            let (lon, lat) = (-95.0 + (i % 1000) as f64 * 0.01, 30.0 + (i / 1000) as f64 * 0.01);
            n += c.at(lon, lat).is_some() as usize;
        }
        eprintln!("1M lookups {:?} ({n} found)", t.elapsed());
    }

    #[test]
    fn every_country_with_rules_has_a_border() {
        let c = Countries::load().unwrap();
        for id in LEFT_HAND.iter().chain(TRUNK_CLOSED).chain(REGIONS).chain(TWO_WAY_TRACKS) {
            assert!(c.countries.iter().chain(&c.regions).any(|a| a.id == *id), "{id} has no border");
        }
    }
}
