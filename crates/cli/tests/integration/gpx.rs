//! End-to-end GPX export (`sidewinder route --gpx`) and import (`sidewinder annotate --gpx`).
use serde_json::Value;
use std::{path::PathBuf, process::Command};

#[test]
fn route_gpx_export_round_trips_through_annotate_and_rejects_bad_gpx() {
    let dir = std::env::temp_dir().join(format!("sidewinder-cli-gpx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (graph, _) = sidewinder_build::build(extract, None).unwrap();
    let graph_path = dir.join("map.swmap");
    sidewinder_core::graph::save(&graph, &graph_path).unwrap();

    let gpx_path = dir.join("out.gpx");
    let route_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["route", "--graph"])
        .arg(&graph_path)
        .args([
            "--mode",
            "bike",
            "--profile",
            "safer",
            "--from",
            "-90.2590,38.6076",
            "--to",
            "-90.2500,38.6076",
            "--gpx",
        ])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(route_out.status.success(), "{}", String::from_utf8_lossy(&route_out.stderr));

    let xml = std::fs::read_to_string(&gpx_path).unwrap();
    assert!(xml.contains("<gpx version=\"1.1\""), "{xml}");
    assert!(xml.contains("<wpt "), "{xml}");
    assert!(xml.contains("<rtept "), "{xml}");
    assert!(xml.contains("<trkpt lat=\"38.60"), "GPX must use lat/lon order: {xml}");
    assert!(xml.contains("lon=\"-90.25"), "GPX must use lat/lon order: {xml}");

    let ann_text = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--gpx"])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(ann_text.status.success(), "{}", String::from_utf8_lossy(&ann_text.stderr));
    let stdout = String::from_utf8_lossy(&ann_text.stdout);
    assert!(stdout.contains("100.0% matched"), "{stdout}");
    assert!(stdout.contains("busyness:"), "{stdout}");

    let ann_json = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--json", "--gpx"])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(ann_json.status.success(), "{}", String::from_utf8_lossy(&ann_json.stderr));
    let v: Value = serde_json::from_slice(&ann_json.stdout).unwrap();
    assert_eq!(v["matched"], 1.0, "{v}");
    assert!(v["distance"].as_f64().unwrap() > 500.0, "{v}");
    assert!(v["duration"].as_f64().unwrap() > 30.0, "{v}");
    assert!(v["unmatched"].as_array().unwrap().is_empty(), "{v}");
    assert!(v["busyness"].is_object(), "{v}");

    let bad_path = dir.join("bad.gpx");
    std::fs::write(&bad_path, r#"<gpx><trkpt lat="NaN" lon="-90.25"/><trkpt lat="38.6" lon="-90.24"/></gpx>"#).unwrap();
    let bad_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .arg("--gpx")
        .arg(&bad_path)
        .output()
        .unwrap();
    assert!(!bad_out.status.success());

    // Non-UTF-8 file fails cleanly.
    let bin_path = dir.join("non_utf8.gpx");
    std::fs::write(&bin_path, [0xff, 0xfe, 0x00, 0x01]).unwrap();
    let bin_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .arg("--gpx")
        .arg(&bin_path)
        .output()
        .unwrap();
    assert!(!bin_out.status.success());

    // Blank profile works on CLI annotate.
    let blank_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "blank", "--json", "--gpx"])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(blank_out.status.success(), "{}", String::from_utf8_lossy(&blank_out.stderr));
    let blank_v: Value = serde_json::from_slice(&blank_out.stdout).unwrap();
    assert_eq!(blank_v["profile"], "bike-blank");

    // Multi-segment GPX track where both segments match cleanly: no phantom unmatched span
    // across the segment break, `matched == 1.0`, and remapped `infra` / `crossings` indices stay valid.
    let pts = sidewinder_cli::gpx::parse_gpx(&xml).unwrap();
    assert!(pts.len() >= 6, "need at least 6 points to split: {}", pts.len());
    let mid = pts.len() / 2;
    let mut split_gpx = String::from(r#"<?xml version="1.0"?><gpx version="1.1"><trk><trkseg>"#);
    for &[lon, lat] in &pts[..mid] {
        split_gpx.push_str(&format!(r#"<trkpt lat="{lat:.7}" lon="{lon:.7}"/>"#));
    }
    split_gpx.push_str("</trkseg><trkseg>");
    for &[lon, lat] in &pts[mid..] {
        split_gpx.push_str(&format!(r#"<trkpt lat="{lat:.7}" lon="{lon:.7}"/>"#));
    }
    split_gpx.push_str("</trkseg></trk></gpx>");
    let split_path = dir.join("split.gpx");
    std::fs::write(&split_path, split_gpx).unwrap();
    let split_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--json", "--gpx"])
        .arg(&split_path)
        .output()
        .unwrap();
    assert!(split_out.status.success(), "{}", String::from_utf8_lossy(&split_out.stderr));
    let gv: Value = serde_json::from_slice(&split_out.stdout).unwrap();
    let n_pts = gv["points"].as_u64().unwrap();
    assert_eq!(gv["segments"], 2, "{gv}");
    assert_eq!(gv["matched"], 1.0, "{gv}");
    assert!(gv["unmatched"].as_array().unwrap().is_empty(), "{gv}");
    for span in gv["infra"].as_array().unwrap() {
        let a = span[0].as_u64().unwrap();
        let b = span[1].as_u64().unwrap();
        assert!(a <= b && b < n_pts, "infra span out of range: {span} / {n_pts}");
    }
    let mut prev_c = 0u64;
    for c in gv["crossings"].as_array().unwrap() {
        let idx = c["index"].as_u64().unwrap();
        assert!(idx < n_pts && idx >= prev_c, "crossing index out of order/range: {c} / {n_pts}");
        prev_c = idx;
    }

    // Off-map second <trkseg>: real unmatched span stays strictly bounded to that segment.
    let mut off_gpx = String::from(r#"<?xml version="1.0"?><gpx version="1.1"><trk><trkseg>"#);
    for &[lon, lat] in &pts[..mid] {
        off_gpx.push_str(&format!(r#"<trkpt lat="{lat:.7}" lon="{lon:.7}"/>"#));
    }
    off_gpx.push_str(r#"</trkseg><trkseg><trkpt lat="0.0" lon="0.0"/><trkpt lat="0.001" lon="0.001"/></trkseg></trk></gpx>"#);
    let off_path = dir.join("off_seg.gpx");
    std::fs::write(&off_path, off_gpx).unwrap();
    let off_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--json", "--gpx"])
        .arg(&off_path)
        .output()
        .unwrap();
    assert!(off_out.status.success(), "{}", String::from_utf8_lossy(&off_out.stderr));
    let ov: Value = serde_json::from_slice(&off_out.stdout).unwrap();
    assert_eq!(ov["unmatched"], serde_json::json!([[mid, mid + 1]]), "{ov}");
    assert!(ov["matched"].as_f64().unwrap() < 1.0, "{ov}");

    // CLI --audit, --repair, and --gpx-out on a direct bike route.
    let direct_gpx = dir.join("direct.gpx");
    let direct_route = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["route", "--graph"])
        .arg(&graph_path)
        .args([
            "--mode",
            "bike",
            "--profile",
            "direct",
            "--from",
            "-90.2590,38.6076",
            "--to",
            "-90.2470,38.6052",
            "--gpx",
        ])
        .arg(&direct_gpx)
        .output()
        .unwrap();
    assert!(direct_route.status.success(), "{}", String::from_utf8_lossy(&direct_route.stderr));
    let repaired_gpx = dir.join("repaired.gpx");
    let audit_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args([
            "--mode",
            "bike",
            "--profile",
            "direct",
            "--audit",
            "--max-hotspots",
            "5",
            "--repair",
            "--max-fixes",
            "2",
            "--max-extra-duration",
            "300",
            "--json",
            "--gpx",
        ])
        .arg(&direct_gpx)
        .args(["--gpx-out"])
        .arg(&repaired_gpx)
        .output()
        .unwrap();
    assert!(audit_out.status.success(), "{}", String::from_utf8_lossy(&audit_out.stderr));
    let av: Value = serde_json::from_slice(&audit_out.stdout).unwrap();
    assert!(av["hotspots"].is_array() && av["hotspots"].as_array().unwrap().len() <= 5, "{av}");
    assert!(av["repairs"].is_array() && av["repairSummary"].is_object(), "{av}");
    let rep_xml = std::fs::read_to_string(&repaired_gpx).unwrap();
    assert!(rep_xml.contains("<trkseg>"), "{rep_xml}");
    assert!(sidewinder_cli::gpx::parse_gpx_segments(&rep_xml).unwrap().len() == 1);

    // Multi-segment --gpx-out preserves separate <trkseg> blocks across unmatched gaps.
    let seg_a = &pts[..mid / 2];
    let seg_b = &pts[mid..];
    let mut multi_gap_gpx = String::from(r#"<?xml version="1.0"?><gpx version="1.1"><trk><trkseg>"#);
    for &[lon, lat] in seg_a {
        multi_gap_gpx.push_str(&format!(r#"<trkpt lat="{lat:.7}" lon="{lon:.7}"/>"#));
    }
    multi_gap_gpx.push_str("</trkseg><trkseg>");
    for &[lon, lat] in seg_b {
        multi_gap_gpx.push_str(&format!(r#"<trkpt lat="{lat:.7}" lon="{lon:.7}"/>"#));
    }
    multi_gap_gpx.push_str("</trkseg></trk></gpx>");
    let multi_in = dir.join("multi_in.gpx");
    let multi_out = dir.join("multi_out.gpx");
    std::fs::write(&multi_in, multi_gap_gpx).unwrap();
    let multi_res = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--gpx"])
        .arg(&multi_in)
        .args(["--gpx-out"])
        .arg(&multi_out)
        .output()
        .unwrap();
    assert!(multi_res.status.success(), "{}", String::from_utf8_lossy(&multi_res.stderr));
    let multi_xml = std::fs::read_to_string(&multi_out).unwrap();
    assert_eq!(multi_xml.matches("<trkseg>").count(), 2, "expected 2 <trkseg> blocks: {multi_xml}");

    // 0%-matched GPX writes valid GPX without empty <trkseg></trkseg>.
    let zero_in = dir.join("zero_in.gpx");
    let zero_out = dir.join("zero_out.gpx");
    std::fs::write(
        &zero_in,
        r#"<?xml version="1.0"?><gpx version="1.1"><trk><trkseg><trkpt lat="0.0" lon="0.0"/><trkpt lat="0.001" lon="0.001"/></trkseg></trk></gpx>"#,
    )
    .unwrap();
    let zero_res = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--json", "--gpx"])
        .arg(&zero_in)
        .args(["--gpx-out"])
        .arg(&zero_out)
        .output()
        .unwrap();
    assert!(zero_res.status.success(), "{}", String::from_utf8_lossy(&zero_res.stderr));
    let zv: Value = serde_json::from_slice(&zero_res.stdout).unwrap();
    assert_eq!(zv["matched"], 0.0, "{zv}");
    let zero_xml = std::fs::read_to_string(&zero_out).unwrap();
    assert!(zero_xml.contains("<gpx version=\"1.1\""), "{zero_xml}");
    assert!(!zero_xml.contains("<trkseg>"), "0%-matched GPX must not emit empty <trkseg>: {zero_xml}");

    let _ = std::fs::remove_dir_all(&dir);
}
