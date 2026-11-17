//! Country rules, end to end: two small pieces of Greater London, cut from
//! Geofabrik's extract of 2026-10-13 (tests/fixtures/london.osm.pbf;
//! OpenStreetMap data, ODbL). Lonsdale Road in Barnes has painted lanes on
//! one side of a two-way street; Sunnyside Passage in Wimbledon is a public
//! footpath.

use sidewinder_core::graph::{W_BIKE, W_FOOT, W3_LEFT_HAND, WayInfo};
use sidewinder_core::kinds::{INFRA_NONE, INFRA_PAINT};
use std::path::PathBuf;

fn pbf() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/london.osm.pbf")
}

#[test]
fn london_is_read_under_its_own_rules() {
    let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).expect("read the fixture");
    let kept = ex.ways.len();
    // Every way is in Britain, so every way is read again under Britain's rules.
    assert_eq!(ex.countries.ways, vec![("GB".to_string(), kept)]);
    assert_eq!(ex.countries.reread, kept);
    assert!(ex.countries.blobs >= 1);
    let (g, _) = sidewinder_build::build(ex, None).expect("build the fixture");
    let way = |id: i64| -> &WayInfo { g.ways.iter().find(|w| w.osm_id == id).unwrap_or_else(|| panic!("way {id}")) };
    assert!(g.ways.iter().all(|w| w.has3(W3_LEFT_HAND)), "all left-hand");
    // Lonsdale Road: cycleway:left=lane carries traffic along the way, and
    // cycleway:right=lane against it.
    let left = way(3991911);
    assert_eq!((left.infra_for(false), left.infra_for(true)), (INFRA_PAINT, INFRA_NONE));
    let right = way(3991912);
    assert_eq!((right.infra_for(false), right.infra_for(true)), (INFRA_NONE, INFRA_PAINT));
    // Sunnyside Passage: walkers only.
    let passage = way(4326555);
    assert!(!passage.has(W_BIKE) && passage.has(W_FOOT));
}
