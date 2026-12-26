//! Real OSM fixture (`tests/fixtures/tower-grove.osm.pbf`) end-to-end validation
//! for `SWTTCH03` Parametric Turn-Table CCH on a `--no-down` hierarchy.

use serde_json::json;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::hierarchy::customize::TopologyPrep;
use sidewinder_core::hierarchy::turn_table::v3::format::assert_v2_v3_weight_parity;
use sidewinder_core::hierarchy::turn_table::v3::{ColdClimbBufV3, DEFAULT_SAFER_PIN_RUNGS, ParametricSpec, customize_parametric_to_file_with_prep};
use sidewinder_core::hierarchy::turn_table::{self, Profile, StreamOptions, TtFormat, customize_to_file_with_prep_format};
use sidewinder_core::hierarchy::{self, Junctions, OrderParams, junction_hierarchy, junction_order};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

fn pbf() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf")
}

#[test]
fn tower_grove_no_down_swttch03_round_trip_and_v2_parity() {
    let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).expect("read tower-grove fixture");
    let (g, _) = sidewinder_build::build(ex, None).expect("build tower-grove fixture");

    let dir = std::env::temp_dir().join(format!("sw-tower-grove-tt3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Build and write a `--no-down` hierarchy (`has_down = false`) and reload it from disk.
    let j = Junctions::of(&g);
    let ord = junction_order(&j, &OrderParams::default());
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("tower-grove.swmap.hier");
    h_built.write_serving(&hier_path, &json!({ "graph": hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = hierarchy::load(&hier_path, &g).unwrap();
    assert!(loaded_hier.down.is_none(), "hierarchy must be --no-down (has_down = false)");
    let h = Arc::new(loaded_hier.hierarchy);
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer", &safer_base, spec.clone()).unwrap();
    let hot_min = 16u32;

    let tt3_path = turn_table::path_for(&hier_path, &prof_v3);
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 { hot_min, spec: spec.clone() },
        ..StreamOptions::default()
    };
    let rep = customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();
    assert_eq!(rep.format, 3);
    assert!(rep.file_bytes > 0);
    assert!(rep.hot_count > 0 && (rep.hot_count as usize) < h.n_states());
    assert!((rep.hot_bytes & 4095) == 0 && rep.hot_bytes >= rep.hot_raw_bytes);
    assert!(rep.counts.up_segments >= rep.counts.up_entries);
    assert!(rep.counts.down_segments >= rep.counts.down_entries);

    // `load_verified` on `--no-down` hierarchy must pass deep verification, leave `order`
    // unpopulated, and expose a non-empty page-aligned `hot_pin_ranges()`.
    let order_lock = Arc::new(OnceLock::new());
    let loaded_v3 = turn_table::load_verified(&tt3_path, &g, &id, Arc::clone(&h), None, Arc::clone(&order_lock)).unwrap();
    assert!(order_lock.get().is_none(), "V3 load_verified must not populate order");
    assert_eq!(loaded_v3.table.format_version(), 3);
    assert_eq!(loaded_v3.table.parametric_spec(), Some(&spec));
    let pin = loaded_v3.table.hot_pin_ranges().expect("V3 must expose hot_pin_ranges");
    assert!(!pin.records.is_empty());
    assert_eq!(pin.records.as_ptr() as usize & 4095, 0, "hot records slice must be page-aligned");

    let v3 = loaded_v3.table.v3().unwrap();
    assert_eq!(v3.hot_count(), rep.hot_count as usize);
    let mut cbuf = ColdClimbBufV3::default();
    for pos in 0..v3.n_nodes() as u32 {
        let nid = v3.record_node_id(pos).unwrap();
        assert_eq!(v3.record_deg(pos).unwrap(), g.out_arcs(nid).len());
        if v3.is_hot(pos) {
            assert!(v3.hot_climb(pos).is_some(), "hot record {pos} must decode cleanly");
        } else {
            assert!(v3.cold_climb(pos, &mut cbuf).is_some(), "cold record {pos} must decode cleanly");
        }
    }

    // Verify exact parity (< 1e-5 relative error) against scalar `SWTTCH02` across all 6 pinned rungs.
    for &d in &DEFAULT_SAFER_PIN_RUNGS {
        let mut p_d = safer_base.clone();
        p_d.distance_influence = d;
        let prof_v2 = Profile::of(&g, "safer", &p_d).unwrap();
        let v2_path = dir.join(format!("tower-grove-v2-d{d}.tt"));
        customize_to_file_with_prep_format(
            &v2_path,
            &g,
            &h,
            &id,
            &prof_v2,
            true,
            TtFormat::V2 { hot_min },
            &prep,
            &json!({}),
            Some(&dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let loaded_v2 = turn_table::load_verified(&v2_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let m_d = Metric::lazy(&g, p_d);
        let (checked_entries, checked_turns) = assert_v2_v3_weight_parity(&loaded_v2.table, &loaded_v3.table, &g, &m_d, d, 1e-5).unwrap();
        assert!(checked_entries > 0 && checked_turns > 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
