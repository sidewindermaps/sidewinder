//! Soundness, binary-loader hardening, and v4 format regression tests.
use sidewinder_core::test_support as support;

use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, FerryInfo, Graph},
    hierarchy::{self, Junctions, OrderParams, Pool, weights},
    isochrone,
    preferences::Preferences,
    sections,
    snap::Snapper,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::Network;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sidewinder-v4-soundness-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn small_graph() -> Graph {
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_010_000],
    ]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(1, 3);
    n.build()
}

/// Write a raw section file with a custom table (allowing intentionally
/// misaligned offsets, overflowing lengths, or bad counts).
fn raw_section_file(magic: &[u8; 8], entries: &[(&str, u64, u64)], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(magic);
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for &(name, off, len) in entries {
        let mut n = [0u8; 16];
        n[..name.len().min(16)].copy_from_slice(&name.as_bytes()[..name.len().min(16)]);
        out.extend_from_slice(&n);
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out.extend_from_slice(payload);
    out
}

#[test]
fn corrupt_truncated_and_misaligned_swmap_returns_err() {
    let dir = scratch("corrupt-swmap");
    let g = small_graph();
    let valid_path = dir.join("valid.swmap");
    graph::save(&g, &valid_path).unwrap();
    let valid_bytes = std::fs::read(&valid_path).unwrap();
    assert_eq!(&valid_bytes[..8], graph::MAGIC);

    // Truncations and wrong magics must return Err, never panic.
    for cut in [0usize, 1, 7, 8, 12, 16, 40, valid_bytes.len() / 2, valid_bytes.len() - 1] {
        let p = dir.join(format!("trunc-{cut}.swmap"));
        std::fs::write(&p, &valid_bytes[..cut]).unwrap();
        assert!(graph::load(&p).is_err(), "truncated {cut} bytes must fail");
    }
    for bad_magic in [b"BYWAYG03", b"SWMAP003", b"NOTAMAP!"] {
        let mut mutated = valid_bytes.clone();
        mutated[..8].copy_from_slice(bad_magic);
        let p = dir.join("bad-magic.swmap");
        std::fs::write(&p, &mutated).unwrap();
        assert!(graph::load(&p).is_err());
    }

    // Overflowing section count and offset+length arithmetic in parse_table.
    let mut huge_count = Vec::from(*graph::MAGIC);
    huge_count.extend_from_slice(&(u64::MAX / 32 + 1).to_le_bytes());
    assert!(sections::parse_table(&huge_count, graph::MAGIC).is_err());
    let overflow_off = raw_section_file(graph::MAGIC, &[("meta", u64::MAX - 4, 16)], &[0; 64]);
    assert!(sections::parse_table(&overflow_off, graph::MAGIC).is_err());

    // Section-level corruptions: misaligned offsets, truncated Pod arrays,
    // broken CSR monotonicity, out-of-range way index, unsorted ferries, missing graph_id.
    let secs = sections::read(&valid_path, graph::MAGIC).unwrap();

    // 1. Misaligned `node_coord` at byte offset 16 + 32*n + 1.
    let mut mis = valid_bytes.clone();
    // Bump first section's offset by +1 (breaks 4-byte alignment of node_coord).
    let off0 = u64::from_le_bytes(mis[32..40].try_into().unwrap());
    mis[32..40].copy_from_slice(&(off0 + 1).to_le_bytes());
    let len0 = u64::from_le_bytes(mis[40..48].try_into().unwrap());
    mis[40..48].copy_from_slice(&(len0.saturating_sub(1)).to_le_bytes());
    let p_mis = dir.join("misaligned.swmap");
    std::fs::write(&p_mis, &mis).unwrap();
    assert!(graph::load(&p_mis).is_err(), "misaligned node_coord must fail");

    let write_with = |name: &str, replace_sec: &str, bytes: Option<&[u8]>| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != replace_sec).map(|(k, v)| (k.as_str(), *v)).collect();
        if let Some(b) = bytes {
            out.push((replace_sec, b));
        }
        let p = dir.join(format!("{name}.swmap"));
        sections::write(&p, graph::MAGIC, &out).unwrap();
        p
    };

    // 2. Missing graph_id and bad graph_id length.
    assert!(graph::load(&write_with("no-id", "graph_id", None)).is_err());
    assert!(graph::load(&write_with("short-id", "graph_id", Some(&[1u8; 8]))).is_err());

    // 3. Truncated `ways` section (not a multiple of size_of::<WayInfo>()).
    assert!(graph::load(&write_with("trunc-ways", "ways", Some(&[0u8; 13]))).is_err());

    // 4. Non-monotone `first_out`.
    let bad_first_out: [u32; 5] = [0, 3, 2, 4, 6];
    assert!(graph::load(&write_with("bad-csr", "first_out", Some(bytemuck::cast_slice(&bad_first_out)))).is_err());

    // 5. Out-of-range `edge_way`.
    let bad_edge_way: [u32; 3] = [0, 999, 2];
    assert!(graph::load(&write_with("bad-way", "edge_way", Some(bytemuck::cast_slice(&bad_edge_way)))).is_err());

    // 6. Non-monotone `str_offsets`.
    let bad_str: [u32; 3] = [0, 5, 2];
    assert!(graph::load(&write_with("bad-str", "str_offsets", Some(bytemuck::cast_slice(&bad_str)))).is_err());

    // 7. Unsorted `ferries` and out-of-range `ferries.way`.
    let unsorted_ferries = [
        FerryInfo {
            way: 2,
            duration_s: 60.0,
            length_m: 100.0,
            flags: 0,
        },
        FerryInfo {
            way: 1,
            duration_s: 60.0,
            length_m: 100.0,
            flags: 0,
        },
    ];
    assert!(graph::load(&write_with("unsorted-ferry", "ferries", Some(bytemuck::cast_slice(&unsorted_ferries)))).is_err());
    let oob_ferry = [FerryInfo {
        way: 99,
        duration_s: 60.0,
        length_m: 100.0,
        flags: 0,
    }];
    assert!(graph::load(&write_with("oob-ferry", "ferries", Some(bytemuck::cast_slice(&oob_ferry)))).is_err());

    // 8. Mismatched `node_flags` length (e.g. old u16 size).
    assert!(graph::load(&write_with("short-nflags", "node_flags", Some(&[0u8; 8]))).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_and_mismatched_areas_returns_err() {
    let dir = scratch("corrupt-areas");
    let g = small_graph();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let mut loaded = graph::load(&g_path).unwrap();
    let side = graph::areas_path(&g_path);

    let flags = vec![graph::AREA_PARK; loaded.n_edges()];
    let meta = serde_json::to_vec(&json!({"format": graph::AREAS_FORMAT})).unwrap();

    // Wrong magic.
    sections::write(&side, b"BYWAYA01", &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &flags)]).unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Missing graph_id.
    sections::write(&side, graph::AREAS_MAGIC, &[("meta", &meta), ("edge_area", &flags)]).unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Mismatched graph_id.
    let wrong_id = [0xEEu8; 16];
    sections::write(&side, graph::AREAS_MAGIC, &[("graph_id", &wrong_id), ("meta", &meta), ("edge_area", &flags)]).unwrap();
    let err = loaded.try_load_areas(&side).unwrap_err().to_string();
    assert!(err.contains("graph_id"), "{err}");

    // Wrong format version.
    let bad_meta = serde_json::to_vec(&json!({"format": 2})).unwrap();
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &bad_meta), ("edge_area", &flags)],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Wrong edge_area length.
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &[0u8; 1])],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Truncated path_names and sights.
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[
            ("graph_id", &loaded.graph_id),
            ("meta", &meta),
            ("edge_area", &flags),
            ("path_names", &[1u8; 5]),
        ],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &flags), ("sights", &[1u8; 7])],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Out-of-range path_names.edge.
    let bad_pn = [graph::PathName {
        edge: 999,
        beside: 0,
        crosses: 0,
        beside_dm: 0,
    }];
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[
            ("graph_id", &loaded.graph_id),
            ("meta", &meta),
            ("edge_area", &flags),
            ("path_names", bytemuck::cast_slice(&bad_pn)),
        ],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Valid sidecar succeeds.
    graph::save_areas(&g_path, &flags, &[], &json!({})).unwrap();
    assert!(loaded.try_load_areas(&side).is_ok());
    assert_eq!(loaded.area(0), graph::AREA_PARK);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_hier_and_weights_and_empty_pool_topology() {
    let dir = scratch("corrupt-hier");
    let g = small_graph();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let g = graph::load(&g_path).unwrap();

    let hier_path = hierarchy::path_for(&g_path);
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier_path, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();

    // Empty pool (zero weight files): Pool::load succeeds and topology() NEVER panics!
    let empty_pool = Pool::load(&hier_path, &g).unwrap();
    assert!(empty_pool.profiles.is_empty());
    assert_eq!(empty_pool.topology().n_states(), h.n_states());

    // Mismatched graph_id in .hier is rejected.
    let mut other_g = g.clone();
    other_g.graph_id = [0x42; 16];
    assert!(hierarchy::load(&hier_path, &other_g).is_err());

    // Corrupt invariants in .hier: duplicate rank, non-monotone up_first, cyclic parent, out-of-range down_arc.
    let secs = sections::read(&hier_path, hierarchy::MAGIC).unwrap();
    let write_hier = |name: &str, replace_sec: &str, bytes: &[u8]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != replace_sec).map(|(k, v)| (k.as_str(), *v)).collect();
        out.push((replace_sec, bytes));
        let p = dir.join(format!("{name}.hier"));
        sections::write(&p, hierarchy::MAGIC, &out).unwrap();
        p
    };

    let dup_rank = vec![0u32; h.n_states()];
    assert!(hierarchy::load(&write_hier("dup-rank", "rank", bytemuck::cast_slice(&dup_rank)), &g).is_err());

    let mut bad_up = h.up_first.as_slice().to_vec();
    if bad_up.len() >= 3 {
        bad_up[1] = bad_up.last().copied().unwrap() + 1;
        assert!(hierarchy::load(&write_hier("bad-up", "up_first", bytemuck::cast_slice(&bad_up)), &g).is_err());
    }

    let mut bad_parent = h.parent.as_slice().to_vec();
    if !bad_parent.is_empty() {
        bad_parent[0] = 0; // self-cycle: parent[0] <= 0
        assert!(hierarchy::load(&write_hier("cycle-parent", "parent", bytemuck::cast_slice(&bad_parent)), &g).is_err());
    }

    let mut bad_down = secs["down_arc"].to_vec();
    if bad_down.len() >= 4 {
        bad_down[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(hierarchy::load(&write_hier("bad-down", "down_arc", &bad_down), &g).is_err());
    }

    // Truncated & wrong-magic .hier.
    let trunc = dir.join("trunc.hier");
    std::fs::write(&trunc, b"SWHIER04short").unwrap();
    assert!(hierarchy::load(&trunc, &g).is_err());
    let old_magic = dir.join("old.hier");
    std::fs::write(&old_magic, b"SWHIER01").unwrap();
    assert!(hierarchy::load(&old_magic, &g).is_err());

    // Weight file with wrong graph_id is refused cleanly by Pool::load.
    let loaded = hierarchy::load(&hier_path, &g).unwrap();
    let safer = Params::builtin("safer", None).unwrap();
    let profile = weights::Profile::of(&g, "safer", &safer);
    let c = weights::customize(&g, &loaded.hierarchy, &loaded.down, &profile);
    let w_path = weights::path_for(&hier_path, &profile);
    weights::write(&w_path, &g, loaded.id(), &profile, &c, &json!({})).unwrap();
    assert_eq!(&std::fs::read(&w_path).unwrap()[..8], weights::MAGIC);
    assert_eq!(Pool::load(&hier_path, &g).unwrap().profiles.len(), 1);

    let w_secs = sections::read(&w_path, weights::MAGIC).unwrap();
    let bad_w: Vec<(String, Vec<u8>)> = w_secs
        .iter()
        .filter(|(k, _)| k.as_str() != "graph_id")
        .map(|(k, v)| (k.clone(), v.to_vec()))
        .collect();
    let mut bad_w_refs: Vec<(&str, &[u8])> = bad_w.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
    let wrong_id = [0x99u8; 16];
    bad_w_refs.push(("graph_id", &wrong_id));
    let tmp_w = dir.join("bad_weights.tmp");
    sections::write(&tmp_w, weights::MAGIC, &bad_w_refs).unwrap();
    std::fs::rename(&tmp_w, &w_path).unwrap();
    let pool = Pool::load(&hier_path, &g).unwrap();
    assert!(pool.profiles.is_empty());
    assert_eq!(pool.refused.len(), 1);
    assert!(pool.refused[0].contains("graph_id"), "{:?}", pool.refused);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_and_misaligned_snap_returns_err() {
    let g = small_graph();
    let good = sidewinder_core::snap::build_index(&g);
    let good_bytes: &[u8] = bytemuck::cast_slice(&good);
    assert!(Snapper::validate_bytes(good_bytes, g.n_edges()).is_ok());

    // Truncated / empty / misaligned.
    assert!(Snapper::validate_bytes(&[], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&[0u8; 12], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&good_bytes[1..], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&good_bytes[..good_bytes.len() - 4], g.n_edges()).is_err());

    // Wrong edge count.
    assert!(Snapper::validate_bytes(good_bytes, g.n_edges() + 1).is_err());

    // Overflowing header word counts.
    let huge: [u32; 4] = [u32::MAX, u32::MAX, 0, g.n_edges() as u32];
    assert!(Snapper::validate_bytes(bytemuck::cast_slice(&huge), g.n_edges()).is_err());
}

#[test]
fn params_builtin_overrides_skip_serializing_if_fields_and_drops_lively() {
    let base = Params::builtin("safer", None).unwrap();
    assert_eq!(base.rules, "safer");

    let mut dials = [1.0f32; 21];
    dials[3] = 0.75;
    dials[7] = 1.25;
    let overridden = Params::builtin(
        "safer",
        Some(
            &json!({
                "fast_road_factor": 0.42,
                "class_dials": dials,
                "sidewalk_factor": 0.75,
                "quiet_unmarked_crossings": true,
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(overridden.fast_road_factor, 0.42);
    assert_eq!(overridden.class_dials, dials);
    assert_eq!(overridden.sidewalk_factor, 0.75);
    assert!(overridden.quiet_unmarked_crossings);

    // Deprecated `lively` alias is accepted on input as `vibrant` and never echoed back.
    let prefs = Preferences::from_value(true, &json!({"lively": 0.6})).unwrap();
    let echoed = prefs.echo();
    assert!(echoed.get("vibrant").is_some(), "{echoed}");
    assert!(echoed.get("lively").is_none(), "deprecated lively must not be echoed: {echoed}");
}

#[test]
fn isochrone_handles_nan_band_without_panicking() {
    let shape = isochrone::Shape {
        cell: 50.0,
        buffer: 100.0,
        speed: 4.0,
        tolerance: 10.0,
        min_hole: 500.0,
        max_vertices: 5000,
    };
    let run = 0..2;
    let bands = isochrone::areas(
        &[([0.0, 0.0], 0.0), ([0.001, 0.0], 10.0)],
        std::slice::from_ref(&run),
        &[],
        &[f32::NAN, 60.0, -5.0],
        &shape,
    );
    assert_eq!(bands.len(), 3);
    assert!(bands[0].is_empty());
    assert!(bands[2].is_empty());
}

#[test]
fn v4_spare_flags_and_ferries_section_round_trip() {
    let dir = scratch("v4-fields");
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0]]);
    n.edge(0, 1);
    let f = n.edge(1, 2);
    f.way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT | graph::W_FERRY;
    f.way.bike_speed_fwd = 0.0;
    f.way.bike_speed_bwd = 0.0;
    let mut g = n.build();
    // Set spare high bit in node_flags (u32), spare way_flags (u32), and explicit FerryInfo.
    let mut nf = g.node_flags.to_vec();
    nf[1] |= 1 << 20;
    g.node_flags = nf.leak();
    g.way_flags = Box::leak(vec![0x1234_5678u32, 0xDEAD_BEEFu32].into_boxed_slice());
    g.ferries = Box::leak(
        vec![FerryInfo {
            way: 1,
            duration_s: 900.0,
            length_m: 1500.0,
            flags: 0,
        }]
        .into_boxed_slice(),
    );

    let path = dir.join("fields.swmap");
    graph::save(&g, &path).unwrap();
    let loaded = graph::load(&path).unwrap();

    assert_eq!(loaded.node_flags[1] & (1 << 20), 1 << 20);
    assert_eq!(loaded.way_flags, &[0x1234_5678, 0xDEAD_BEEF]);
    assert_eq!(loaded.ferries.len(), 1);
    assert_eq!(loaded.ferries[0].way, 1);
    assert_eq!(loaded.ferries[0].duration_s, 900.0);
    assert_eq!(loaded.ways[1].bike_speed_fwd, 0.0, "ferry speed fields stay un-overloaded");
    assert_eq!(loaded.ways[1].bike_speed_bwd, 0.0);
    let m = Metric::lazy(&loaded, Params::builtin("safer", None).unwrap());
    // 1500 m / 900 s = 6 km/h -> (6 / 1.4).round() = 4 km/h -> edge_len / (4 / 3.6).
    let expected_s = loaded.edge_len[1] / (4.0 / 3.6);
    assert!(
        (m.seconds(2) - expected_s).abs() < 0.5,
        "ferry duration from ferries table: {} vs {expected_s}",
        m.seconds(2)
    );
    let mut no_ferry = loaded.clone();
    no_ferry.ferries = &[];
    let m_default = Metric::lazy(&no_ferry, Params::builtin("safer", None).unwrap());
    assert!(m_default.seconds(2) > m.seconds(2) * 1.5, "without FerryInfo falls back to slow short ferry");
    std::fs::remove_dir_all(&dir).unwrap();
}
