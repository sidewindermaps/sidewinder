//! End-to-end CLI integration tests for `sidewinder character` and `.char`
//! restamping during `sidewinder upgrade`.

use sidewinder_core::{graph, sections};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sidewinder-char-cli-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cli_character_and_upgrade_restamp_roundtrip() {
    let dir = tmp_dir("roundtrip");
    let bin = env!("CARGO_BIN_EXE_sidewinder");
    let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let v4_path = dir.join("tower-grove.swmap");
    let v5_path = dir.join("tower-grove-v5.swmap");
    let v5_no_char = dir.join("tower-grove-v5-nochar.swmap");

    // 1. Build v4 graph from fixture PBF.
    let out = Command::new(bin)
        .args(["build", "--pbf"])
        .arg(&pbf)
        .arg("--out")
        .arg(&v4_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "build failed: {}", String::from_utf8_lossy(&out.stderr));
    let g_base = graph::load(&v4_path).unwrap();
    assert!(!g_base.has_character());

    // Pick a real named street coordinate from the fixture graph for custom GeoJSON murals.
    let target_edge = (0..g_base.n_edges())
        .find(|&e| {
            let name = g_base.name(g_base.way_cold_of((e * 2) as u32).name);
            !name.is_empty() && g_base.edge_len(e) >= 40.0
        })
        .expect("fixture has at least one named street");
    let target_name = g_base.name(g_base.way_cold_of((target_edge * 2) as u32).name);
    let pts = g_base.edge_points(target_edge);
    let mid = [
        (graph::to_deg(pts[0][0]) + graph::to_deg(pts[pts.len() - 1][0])) * 0.5,
        (graph::to_deg(pts[0][1]) + graph::to_deg(pts[pts.len() - 1][1])) * 0.5,
    ];
    let murals_path = dir.join("murals.geojson");
    let murals_json = serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [mid[0], mid[1]] },
                "properties": { "weight": 3.0, "street": target_name, "tier": "hallmark" }
            },
            {
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [mid[0], mid[1]] },
                "properties": { "weight": 3.0, "street": target_name, "tier": "hallmark" }
            }
        ]
    });
    std::fs::write(&murals_path, serde_json::to_vec(&murals_json).unwrap()).unwrap();

    // 2. Run `sidewinder character --graph ... --pbf ... --from murals.geojson:murals`.
    let from_arg = format!("{}:murals", murals_path.display());
    let out = Command::new(bin)
        .args(["character", "--graph"])
        .arg(&v4_path)
        .arg("--pbf")
        .arg(&pbf)
        .args(["--from", &from_arg])
        .output()
        .unwrap();
    assert!(out.status.success(), "character failed: {}", String::from_utf8_lossy(&out.stderr));

    let v4_char_path = graph::char_path(&v4_path);
    assert_eq!(&std::fs::read(&v4_char_path).unwrap()[..8], graph::CHAR_MAGIC);
    let secs = sections::read(&v4_char_path, graph::CHAR_MAGIC).unwrap();
    assert_eq!(secs["graph_id"], &g_base.graph_id[..]);

    let g4 = graph::load(&v4_path).unwrap();
    assert!(g4.has_character());
    assert_eq!(g4.char_channel_slot("murals"), Some(6));
    for (i, name) in graph::CHAR_CHANNEL_NAMES.iter().enumerate() {
        assert_eq!(g4.char_channel_slot(name), Some(i));
        assert_eq!(g4.char_builtin_slot(i), Some(i));
    }
    let mural_nibble = g4.char_raw_nibble(target_edge, 6);
    assert!(mural_nibble > 0, "target street should score in custom murals channel");

    // 3. Upgrade v4 -> v5 and verify `.char` is automatically restamped and identical.
    let out = Command::new(bin)
        .args(["upgrade", "--graph"])
        .arg(&v4_path)
        .arg("--out")
        .arg(&v5_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "upgrade failed: {}", String::from_utf8_lossy(&out.stderr));

    let v5_char_path = graph::char_path(&v5_path);
    assert!(v5_char_path.exists(), "upgrade should restamp sibling .char");
    let g5 = graph::load(&v5_path).unwrap();
    assert!(g5.is_v5());
    assert!(g5.has_character());
    assert_ne!(g4.graph_id, g5.graph_id);
    assert_eq!(g4.char_id_hex(), g5.char_id_hex(), "restamp preserves char_id");
    assert_eq!(g5.char_raw_nibble(target_edge, 6), mural_nibble);
    for e in 0..g4.n_edges() {
        assert_eq!(g4.char_scores_packed(e), g5.char_scores_packed(e), "edge {e} mismatch after upgrade");
    }

    // 4. Upgrade with `--no-character` skips `.char`.
    let out = Command::new(bin)
        .args(["upgrade", "--graph"])
        .arg(&v4_path)
        .arg("--out")
        .arg(&v5_no_char)
        .arg("--no-character")
        .output()
        .unwrap();
    assert!(out.status.success(), "upgrade --no-character failed: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!graph::char_path(&v5_no_char).exists());

    // 5. Custom-only mode (`--from` without `--pbf`) writes to explicit `--out`.
    let custom_out = dir.join("custom-only.char");
    let out = Command::new(bin)
        .args(["character", "--graph"])
        .arg(&v4_path)
        .args(["--from", &from_arg])
        .arg("--out")
        .arg(&custom_out)
        .output()
        .unwrap();
    assert!(out.status.success(), "custom-only character failed: {}", String::from_utf8_lossy(&out.stderr));
    let mut g_custom = g_base.clone();
    g_custom.try_load_character(&custom_out).unwrap();
    assert_eq!(g_custom.char_channel_slot("murals"), Some(0));
    assert_eq!(g_custom.char_builtin_slot(graph::CH_VIBRANT), None);
    assert!(g_custom.char_raw_nibble(target_edge, 0) > 0);

    // 6. Error paths: missing inputs and reserved channel name rejected.
    let err_empty = Command::new(bin).args(["character", "--graph"]).arg(&v4_path).output().unwrap();
    assert!(!err_empty.status.success());

    let bad_from = format!("{}:parks", murals_path.display());
    let err_reserved = Command::new(bin)
        .args(["character", "--graph"])
        .arg(&v4_path)
        .args(["--from", &bad_from])
        .output()
        .unwrap();
    assert!(!err_reserved.status.success());

    // 7. Fail-fast >16 channels rejected before loading graph (even with nonexistent graph!).
    let mut cmd_17 = Command::new(bin);
    cmd_17.args(["character", "--graph", "/nonexistent-graph-should-not-be-read.swmap"]);
    for i in 0..17 {
        cmd_17.args(["--from", &format!("{}:ch_{i}", murals_path.display())]);
    }
    let err_17 = cmd_17.output().unwrap();
    assert!(!err_17.status.success());
    let err_17_msg = String::from_utf8_lossy(&err_17.stderr);
    assert!(
        err_17_msg.contains("too many character channels"),
        "expected fail-fast channel limit error, got: {err_17_msg}"
    );

    // 8. `upgrade` fails cleanly on a corrupt sibling `.char` without leaving a corrupt dst `.char`.
    let corrupt_src = dir.join("corrupt-src.swmap");
    std::fs::copy(&v4_path, &corrupt_src).unwrap();
    let corrupt_src_char = graph::char_path(&corrupt_src);
    let mut raw_char = std::fs::read(&v4_char_path).unwrap();
    *raw_char.last_mut().unwrap() ^= 0xff; // corrupt values byte -> char_id mismatch
    std::fs::write(&corrupt_src_char, &raw_char).unwrap();

    let corrupt_dst = dir.join("corrupt-dst.swmap");
    let err_upgrade = Command::new(bin)
        .args(["upgrade", "--graph"])
        .arg(&corrupt_src)
        .arg("--out")
        .arg(&corrupt_dst)
        .output()
        .unwrap();
    assert!(!err_upgrade.status.success(), "upgrade must fail on corrupt sibling .char");
    assert!(
        !graph::char_path(&corrupt_dst).exists(),
        "corrupt restamp must not leave a destination .char file"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
