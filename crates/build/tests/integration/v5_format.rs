//! End-to-end streaming `SWMAP005` build, `upgrade_v5`, and v4 vs v5 parity tests.
use serde_json::json;
use sidewinder_build::build::{build_file_with_area, build_file_with_format};
use sidewinder_build::conditional::Date;
use sidewinder_build::osm::Extract;
use sidewinder_core::{
    cost::{Metric, Params},
    crossings::Index as CrossingIndex,
    graph::{self, FORMAT, FORMAT_V5, Graph},
    instructions, route,
    search::Search,
    snap::Snapper,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sidewinder-build-v5-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_pbf() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf")
}

#[test]
fn streaming_v5_build_matches_v4_upgrade_byte_for_byte_and_keeps_routing_parity() {
    let dir = scratch("parity");
    let pbf = fixture_pbf();
    let date = Date::parse("2026-10-18").unwrap();
    let meta = || {
        json!({
            "source": "tower-grove.osm.pbf",
            "built_at_unix": 1_760_745_600u64,
            "access_date": "2026-10-18",
        })
    };

    let v4_path = dir.join("tg-v4.swmap");
    let ex4 = Extract::read_on(&pbf, &dir, date).unwrap();
    let (g4, _) = build_file_with_area(ex4, None, meta(), &[], &[], &v4_path).unwrap();
    assert_eq!(g4.format(), FORMAT);

    let v5_built_path = dir.join("tg-v5-built.swmap");
    let ex5 = Extract::read_on(&pbf, &dir, date).unwrap();
    let (g5, _) = build_file_with_format(ex5, None, meta(), &[], &[], &v5_built_path, FORMAT_V5).unwrap();
    assert_eq!(g5.format(), FORMAT_V5);

    // Upgrading the v4 file must produce the exact same bytes as streaming v5 build.
    let v5_upgraded_path = dir.join("tg-v5-upgraded.swmap");
    let up = graph::upgrade_v5(&v4_path, &v5_upgraded_path).unwrap();
    assert_eq!(up.old_graph_id, g4.graph_id);
    assert_eq!(up.new_graph_id, g5.graph_id);
    assert_eq!(up.n_edges, g5.n_edges());
    assert_eq!(up.n_strings, g5.str_offsets.len() - 1);

    let built_bytes = std::fs::read(&v5_built_path).unwrap();
    let upgraded_bytes = std::fs::read(&v5_upgraded_path).unwrap();
    assert_eq!(
        built_bytes, upgraded_bytes,
        "streaming SWMAP005 build must match v4 build + upgrade_v5 byte for byte"
    );

    // Size check: v5 must be strictly smaller than v4 on disk and in pinned sections.
    let v4_len = std::fs::metadata(&v4_path).unwrap().len();
    assert!(
        (built_bytes.len() as u64) < v4_len,
        "v5 ({}) should be smaller than v4 ({v4_len})",
        built_bytes.len()
    );
    let v4_pinned: usize = g4.pinned_sections().iter().map(|s| s.len()).sum();
    let v5_pinned: usize = g5.pinned_sections().iter().map(|s| s.len()).sum();
    assert!(v5_pinned < v4_pinned, "v5 pinned ({v5_pinned}) must be smaller than v4 pinned ({v4_pinned})");

    // Every edge and way accessor matches identically across v4 and v5 (zero DEM).
    assert_eq!(g4.n_nodes(), g5.n_nodes());
    assert_eq!(g4.n_edges(), g5.n_edges());
    assert_eq!(g4.n_ways(), g5.n_ways());
    for e in 0..g4.n_edges() {
        assert_eq!(g4.hot_edge(e), g5.hot_edge(e));
        assert_eq!(g4.edge_climb(e), g5.edge_climb(e));
    }
    for w in 0..g4.n_ways() as u32 {
        let wi4 = g4.way_info(w);
        let wi5 = g5.way_info(w);
        assert_eq!(bytemuck::bytes_of(&wi4), bytemuck::bytes_of(&wi5), "way {w} WayInfo bit-exact");
        assert_eq!(g4.way_cold(w), g5.way_cold(w));
        let expected_rough = sidewinder_core::kinds::is_rough(g4.name(wi4.surface));
        assert_eq!(g4.way_is_rough_baked(w), None);
        assert_eq!(g5.way_is_rough_baked(w), Some(expected_rough));
        assert_eq!(g5.way_hot(w).has_name(), !g4.name(wi4.name).is_empty());
    }
    for e in 0..g4.n_edges().min(500) {
        let wa = g4.edge_way(e);
        let wb = g4.edge_way((e + 1) % g4.n_edges());
        assert_eq!(g4.same_nonempty_name(wa, wb), g5.same_nonempty_name(wa, wb));
        assert_eq!(g4.same_nonempty_name(wa, wa), g5.same_nonempty_name(wa, wa));
    }

    // Full routing, instructions, and crossing parity across profiles and modifiers.
    let pairs: [([f64; 2], [f64; 2]); 4] = [
        ([-90.2430, 38.6010], [-90.2640, 38.6095]),
        ([-90.2640, 38.6095], [-90.2430, 38.6010]),
        ([-90.2560, 38.6040], [-90.2465, 38.6130]),
        ([-90.2620, 38.6020], [-90.2440, 38.6120]),
    ];
    let snap4 = Snapper::new(&g4);
    let snap5 = Snapper::new(&g5);
    let cx4 = CrossingIndex::from_graph(&g4);
    let cx5 = CrossingIndex::from_graph(&g5);
    let mut s4 = Search::new(&g4);
    let mut s5 = Search::new(&g5);

    for (model, overrides) in [
        ("safer", None),
        ("direct", None),
        ("explore", None),
        ("scofflaw", None),
        ("walk-chill", None),
        ("walk-direct", None),
        ("walk-explore", None),
        ("car", None),
        ("safer", Some(r#"{"cargo":true,"hills":"avoid","new_rider":true}"#)),
        ("walk-chill", Some(r#"{"step_free":true,"hills":"seek"}"#)),
    ] {
        let p = Params::builtin(model, overrides).unwrap();
        let m4 = Metric::lazy(&g4, p.clone());
        let m5 = Metric::lazy(&g5, p);
        for &(a, b) in &pairs {
            let src4 = snap4.snap(&g4, &m4, a, 500.0).unwrap();
            let dst4 = snap4.snap(&g4, &m4, b, 500.0).unwrap();
            let src5 = snap5.snap(&g5, &m5, a, 500.0).unwrap();
            let dst5 = snap5.snap(&g5, &m5, b, 500.0).unwrap();
            assert_eq!((src4.edge, src4.seg), (src5.edge, src5.seg));
            assert_eq!((dst4.edge, dst4.seg), (dst5.edge, dst5.seg));

            let f4 = s4.route(&g4, &m4, &src4, &dst4);
            let f5 = s5.route(&g5, &m5, &src5, &dst5);
            assert_eq!(f4.is_some(), f5.is_some(), "{model} {overrides:?}");
            if let (Some(f4), Some(f5)) = (f4, f5) {
                assert_eq!(f4.des, f5.des, "exact route parity for {model} {overrides:?}");
                assert_eq!(f4.weight.to_bits(), f5.weight.to_bits(), "exact weight parity for {model} {overrides:?}");
                let r4 = route::assemble(&g4, &m4, &f4, &src4, &dst4);
                let r5 = route::assemble(&g5, &m5, &f5, &src5, &dst5);
                assert_eq!(r4.coords, r5.coords);
                assert_eq!(
                    instructions::instructions(&g4, &m4, &r4).iter().map(|s| s.text()).collect::<Vec<_>>(),
                    instructions::instructions(&g5, &m5, &r5).iter().map(|s| s.text()).collect::<Vec<_>>(),
                    "exact instructions parity for {model}"
                );
                assert_eq!(cx4.crossings(&g4, &r4.coords), cx5.crossings(&g5, &r5.coords));
            }
        }
    }

    // Verify `save` on a loaded v5 Graph preserves SWMAP005 format and graph_id.
    let v5_resaved = dir.join("tg-v5-resaved.swmap");
    graph::save(&g5, &v5_resaved).unwrap();
    let g5_reloaded = graph::load_verified(&v5_resaved).unwrap();
    assert_eq!(g5_reloaded.format(), FORMAT_V5);
    assert_eq!(g5_reloaded.graph_id, g5.graph_id);

    // Confirm invalid format is rejected cleanly.
    let ex_bad = Extract::read_on(&pbf, &dir, date).unwrap();
    let bad_path = dir.join("bad.swmap");
    assert!(build_file_with_format(ex_bad, None, meta(), &[], &[], &bad_path, 6).is_err());

    let _: &Graph = &g5_reloaded;
    std::fs::remove_dir_all(&dir).unwrap();
}
