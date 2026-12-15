//! Adversarial PBF parsing tests and multi-thread determinism checks for `sidewinder-osm`.

use anyhow::Result;
use flate2::{Compression, write::ZlibEncoder};
use rayon::ThreadPoolBuilder;
use sidewinder_osm::nodes::MAX_NODE_ID;
use sidewinder_osm::pbf::{self, Pb};
use sidewinder_osm::{Block, Nodes, Pbf, Ty};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_pbf(bytes: &[u8]) -> TempFile {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "sidewinder-adv-pbf-{}-{}.osm.pbf",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    TempFile(path)
}

fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
    out
}

fn field(num: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = varint((u64::from(num) << 3) | 2);
    out.extend(varint(bytes.len() as u64));
    out.extend_from_slice(bytes);
    out
}

fn number(num: u32, v: u64) -> Vec<u8> {
    let mut out = varint(u64::from(num) << 3);
    out.extend(varint(v));
    out
}

fn zig(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn header_payload(features: &[&str]) -> Vec<u8> {
    features.iter().flat_map(|f| field(4, f.as_bytes())).collect()
}

fn wrap_blob(kind: &str, blob: &[u8]) -> Vec<u8> {
    let mut header = field(1, kind.as_bytes());
    header.extend(number(3, blob.len() as u64));
    let mut out = Vec::new();
    out.extend_from_slice(&(header.len() as u32).to_be_bytes());
    out.extend(header);
    out.extend_from_slice(blob);
    out
}

fn raw_pbf(blobs: &[(&str, Vec<u8>)]) -> TempFile {
    let mut bytes = Vec::new();
    for (kind, data) in blobs {
        let blob = field(1, data);
        bytes.extend(wrap_blob(kind, &blob));
    }
    temp_pbf(&bytes)
}

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn way_block(refs: &[u8], keys: &[u8], vals: &[u8]) -> Vec<u8> {
    let strings: Vec<u8> = ["", "highway", "cycleway"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
    let mut way = number(1, 1);
    way.extend(field(2, keys));
    way.extend(field(3, vals));
    way.extend(field(8, refs));
    let mut block = field(1, &strings);
    block.extend(field(2, &field(3, &way)));
    block
}

fn dense_block(ids: &[u8], lats: &[u8], lons: &[u8], keys_vals: &[u8]) -> Vec<u8> {
    let strings: Vec<u8> = ["", "highway", "crossing"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
    let mut dense = field(1, ids);
    dense.extend(field(8, lats));
    dense.extend(field(9, lons));
    if !keys_vals.is_empty() {
        dense.extend(field(10, keys_vals));
    }
    let mut block = field(1, &strings);
    block.extend(field(2, &field(2, &dense)));
    block
}

fn relation_block(roles: &[u8], memids: &[u8], types: &[u8], keys: &[u8], vals: &[u8]) -> Vec<u8> {
    let strings: Vec<u8> = ["", "type", "route", "outer"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
    let mut rel = number(1, 42);
    rel.extend(field(2, keys));
    rel.extend(field(3, vals));
    rel.extend(field(8, roles));
    rel.extend(field(9, memids));
    rel.extend(field(10, types));
    let mut block = field(1, &strings);
    block.extend(field(2, &field(4, &rel)));
    block
}

#[test]
fn truncated_and_corrupt_pbf_headers_return_err() {
    // Empty and truncated 4-byte blob header lengths.
    for prefix in [&[][..], &[0x00][..], &[0x00, 0x00][..], &[0x00, 0x00, 0x10][..]] {
        let f = temp_pbf(prefix);
        assert!(Pbf::open(&f.0).is_err(), "expected Err for prefix len {}", prefix.len());
    }

    // Oversized BlobHeader length (> 64 KiB) rejected before allocation.
    for len in [64 * 1024 + 1, u32::MAX] {
        let f = temp_pbf(&len.to_be_bytes());
        assert!(Pbf::open(&f.0).is_err(), "expected Err for header len {len}");
    }

    // Declared header length past EOF.
    let mut short_hdr = 20u32.to_be_bytes().to_vec();
    short_hdr.extend_from_slice(b"1234");
    assert!(Pbf::open(&temp_pbf(&short_hdr).0).is_err());

    // Truncated varint inside BlobHeader (field 3 datasize cut mid-varint).
    let mut bad_varint_hdr = field(1, b"OSMHeader");
    bad_varint_hdr.push(3 << 3);
    bad_varint_hdr.push(0x80);
    let mut bytes = (bad_varint_hdr.len() as u32).to_be_bytes().to_vec();
    bytes.extend(&bad_varint_hdr);
    assert!(Pbf::open(&temp_pbf(&bytes).0).is_err());

    // Overlong varint (> 64 bits) inside BlobHeader.
    let mut overlong_hdr = field(1, b"OSMHeader");
    overlong_hdr.push(3 << 3);
    overlong_hdr.extend([0x80u8; 11]);
    let mut bytes = (overlong_hdr.len() as u32).to_be_bytes().to_vec();
    bytes.extend(&overlong_hdr);
    assert!(Pbf::open(&temp_pbf(&bytes).0).is_err());

    // Unsupported wire type inside BlobHeader (wire type 7).
    let bad_wire_hdr = vec![(1 << 3) | 7, 0x00];
    let mut bytes = (bad_wire_hdr.len() as u32).to_be_bytes().to_vec();
    bytes.extend(&bad_wire_hdr);
    assert!(Pbf::open(&temp_pbf(&bytes).0).is_err());

    // BlobHeader datasize past EOF and > 64 MiB.
    for size in [10_000u64, (65u64 << 20)] {
        let mut hdr = field(1, b"OSMHeader");
        hdr.extend(number(3, size));
        let mut bytes = (hdr.len() as u32).to_be_bytes().to_vec();
        bytes.extend(&hdr);
        bytes.extend_from_slice(b"tiny");
        assert!(Pbf::open(&temp_pbf(&bytes).0).is_err(), "expected Err for datasize {size}");
    }

    // Missing OSMHeader, duplicate OSMHeader, unknown blob type, and non-UTF8 feature.
    let data_first = raw_pbf(&[("OSMData", way_block(&[2], &[1], &[2]))]);
    assert!(Pbf::open(&data_first.0).is_err());

    let dup_header = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6"])),
        ("OSMHeader", header_payload(&["OsmSchema-V0.6"])),
    ]);
    assert!(Pbf::open(&dup_header.0).is_err());

    let unknown_blob = raw_pbf(&[("OSMHeader", header_payload(&["OsmSchema-V0.6"])), ("OSMCustom", vec![1, 2, 3])]);
    assert!(Pbf::open(&unknown_blob.0).is_err());

    let non_utf8_feature = raw_pbf(&[("OSMHeader", field(4, &[0xff, 0xfe]))]);
    assert!(Pbf::open(&non_utf8_feature.0).is_err());
}

#[test]
fn corrupt_primitive_block_varints_and_fields_return_err() {
    // Low-level Pb checks: truncated varint, overlong varint, truncated bytes, bad wire type.
    assert!(Pb::new(&[0x80]).varint().is_err());
    assert!(Pb::new(&[0x80; 11]).varint().is_err());
    assert!(Pb::new(&[0x05, 0x01, 0x02]).bytes().is_err());
    assert!(Pb::new(&[(1 << 3) | 7]).key().is_ok_and(|k| k == Some((1, 7))));
    assert!(Pb::new(&[]).skip(7).is_err());
    assert!(Pb::new(&[]).skip(1).is_err());
    assert!(Pb::new(&[]).skip(5).is_err());

    // Corrupt varint inside PrimitiveBlock's string table.
    let bad_block_file = raw_pbf(&[("OSMHeader", header_payload(&["OsmSchema-V0.6"])), ("OSMData", vec![(1 << 3) | 2, 0x80])]);
    let pbf = Pbf::open(&bad_block_file.0).unwrap();
    assert!(pbf.with_block(0, |_| Ok(())).is_err());

    // Way with truncated refs varint and mismatched tag keys/vals.
    let bad_way_refs = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6"])),
        ("OSMData", way_block(&[2, 2, 0x80], &[1], &[2])),
    ]);
    let pbf = Pbf::open(&bad_way_refs.0).unwrap();
    let res = pbf.with_block(0, |b| b.ways(|w| pbf::refs(w.refs).map(|_| ())));
    assert!(res.is_err());

    let bad_way_tags = raw_pbf(&[("OSMHeader", header_payload(&["OsmSchema-V0.6"])), ("OSMData", way_block(&[2], &[1, 1], &[2]))]);
    let pbf = Pbf::open(&bad_way_tags.0).unwrap();
    let res = pbf.with_block(0, |b| {
        b.ways(|w| {
            for kv in b.tags(w.tags) {
                kv?;
            }
            Ok(())
        })
    });
    assert!(res.is_err());

    // Out-of-bounds string index and invalid UTF-8 in string table.
    let bad_str_idx = raw_pbf(&[("OSMHeader", header_payload(&["OsmSchema-V0.6"])), ("OSMData", way_block(&[2], &[99], &[1]))]);
    let pbf = Pbf::open(&bad_str_idx.0).unwrap();
    let res = pbf.with_block(0, |b| {
        b.ways(|w| {
            for kv in b.tags(w.tags) {
                kv?;
            }
            Ok(())
        })
    });
    assert!(res.is_err());

    let bad_utf8_strings: Vec<u8> = [&b""[..], &[0xff, 0xfe][..], b"val"].iter().flat_map(|s| field(1, s)).collect();
    let mut bad_utf8_way = number(1, 1);
    bad_utf8_way.extend(field(2, &[1]));
    bad_utf8_way.extend(field(3, &[2]));
    bad_utf8_way.extend(field(8, &[2]));
    let mut bad_utf8_block = field(1, &bad_utf8_strings);
    bad_utf8_block.extend(field(2, &field(3, &bad_utf8_way)));
    let bad_utf8_pbf = raw_pbf(&[("OSMHeader", header_payload(&["OsmSchema-V0.6"])), ("OSMData", bad_utf8_block)]);
    let pbf = Pbf::open(&bad_utf8_pbf.0).unwrap();
    let res = pbf.with_block(0, |b| {
        b.ways(|w| {
            for kv in b.tags(w.tags) {
                kv?;
            }
            Ok(())
        })
    });
    assert!(res.is_err());

    // Dense nodes: mismatched coordinate lengths and truncated dense tags.
    let mismatched_dense = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6", "DenseNodes"])),
        ("OSMData", dense_block(&[2, 2], &[0], &[0, 0], &[])),
    ]);
    let pbf = Pbf::open(&mismatched_dense.0).unwrap();
    assert!(pbf.with_block(0, |b| b.nodes(|_, _, _, _| Ok(()))).is_err());

    let truncated_dense_kv = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6", "DenseNodes"])),
        ("OSMData", dense_block(&[2, 2], &[0, 0], &[0, 0], &[1, 2, 0, 0x80])),
    ]);
    let pbf = Pbf::open(&truncated_dense_kv.0).unwrap();
    assert!(pbf.with_block(0, |b| b.nodes(|_, _, _, _| Ok(()))).is_err());

    // Relation: mismatched member arrays and unknown member type.
    let mismatched_rel = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6"])),
        ("OSMData", relation_block(&[3, 3], &[2], &[1], &[1], &[2])),
    ]);
    let pbf = Pbf::open(&mismatched_rel.0).unwrap();
    let res = pbf.with_block(0, |b| {
        b.relations(|r| {
            for m in r.members() {
                m?;
            }
            Ok(())
        })
    });
    assert!(res.is_err());

    let bad_rel_type = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6"])),
        ("OSMData", relation_block(&[3], &[2], &[9], &[1], &[2])),
    ]);
    let pbf = Pbf::open(&bad_rel_type.0).unwrap();
    let res = pbf.with_block(0, |b| {
        b.relations(|r| {
            for m in r.members() {
                m?;
            }
            Ok(())
        })
    });
    assert!(res.is_err());

    // Node index ceiling guard against malformed node ids.
    assert!(Nodes::try_new(MAX_NODE_ID + 1).is_err());
}

#[test]
fn invalid_zlib_and_oversized_uncompressed_lengths_return_err() {
    let hdr_blob = field(1, &header_payload(&["OsmSchema-V0.6"]));

    // 1. Corrupt zlib stream in OSMData with plausible raw_size.
    let mut bad_zlib_blob = number(2, 64);
    bad_zlib_blob.extend(field(3, b"not-a-valid-zlib-stream"));
    let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
    file_bytes.extend(wrap_blob("OSMData", &bad_zlib_blob));
    let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
    assert!(pbf.with_block(0, |_| Ok(())).is_err());

    // 2. Corrupt zlib stream in OSMHeader.
    let bad_hdr_bytes = wrap_blob("OSMHeader", &bad_zlib_blob);
    assert!(Pbf::open(&temp_pbf(&bad_hdr_bytes).0).is_err());

    // 3. Zlib data without raw_size field.
    let valid_block = way_block(&[2, 2], &[1], &[2]);
    let valid_zlib = zlib_compress(&valid_block);
    let no_size_blob = field(3, &valid_zlib);
    let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
    file_bytes.extend(wrap_blob("OSMData", &no_size_blob));
    let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
    assert!(pbf.with_block(0, |_| Ok(())).is_err());

    // 4. Oversized raw_size (> 32 MiB OSM limit) rejected cleanly before allocation.
    for oversized in [(32u64 << 20) + 1, 64u64 << 20, u64::MAX] {
        let mut oversized_blob = number(2, oversized);
        oversized_blob.extend(field(3, &valid_zlib));
        let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
        file_bytes.extend(wrap_blob("OSMData", &oversized_blob));
        let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
        assert!(pbf.with_block(0, |_| Ok(())).is_err(), "expected Err for raw_size {oversized}");
    }

    // 5. Zlib bomb: compressed zeros inflate past declared raw_size.
    let bomb_zlib = zlib_compress(&vec![0u8; 256 * 1024]);
    let mut bomb_blob = number(2, 512);
    bomb_blob.extend(field(3, &bomb_zlib));
    let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
    file_bytes.extend(wrap_blob("OSMData", &bomb_blob));
    let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
    assert!(pbf.with_block(0, |_| Ok(())).is_err());

    // 6. Inflated length shorter than declared raw_size.
    let mut short_blob = number(2, valid_block.len() as u64 + 16);
    short_blob.extend(field(3, &valid_zlib));
    let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
    file_bytes.extend(wrap_blob("OSMData", &short_blob));
    let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
    assert!(pbf.with_block(0, |_| Ok(())).is_err());

    // 7. Unsupported compression (field 4 = lzma, field 7 = zstd).
    for comp_field in [4u32, 7u32] {
        let mut comp_blob = number(2, 64);
        comp_blob.extend(field(comp_field, b"compressed"));
        let mut file_bytes = wrap_blob("OSMHeader", &hdr_blob);
        file_bytes.extend(wrap_blob("OSMData", &comp_blob));
        let pbf = Pbf::open(&temp_pbf(&file_bytes).0).unwrap();
        assert!(pbf.with_block(0, |_| Ok(())).is_err());
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ScanSummary {
    nodes: usize,
    node_tags: usize,
    node_id_hash: u64,
    ways: usize,
    way_refs: usize,
    way_tags: usize,
    way_id_hash: u64,
    relations: usize,
    rel_members: usize,
    rel_tags: usize,
    rel_id_hash: u64,
}

fn scan_block(b: &Block) -> Result<ScanSummary> {
    let mut s = ScanSummary::default();
    b.nodes(|id, _, _, tags| {
        s.nodes += 1;
        s.node_id_hash = s.node_id_hash.wrapping_add(id as u64);
        for kv in b.tags(tags) {
            kv?;
            s.node_tags += 1;
        }
        Ok(())
    })?;
    b.ways(|w| {
        s.ways += 1;
        s.way_id_hash = s.way_id_hash.wrapping_add(w.id as u64);
        for kv in b.tags(w.tags) {
            kv?;
            s.way_tags += 1;
        }
        s.way_refs += pbf::refs(w.refs)?.len();
        Ok(())
    })?;
    b.relations(|r| {
        s.relations += 1;
        s.rel_id_hash = s.rel_id_hash.wrapping_add(r.id as u64);
        for kv in b.tags(r.tags) {
            kv?;
            s.rel_tags += 1;
        }
        for m in r.members() {
            m?;
            s.rel_members += 1;
        }
        Ok(())
    })?;
    Ok(s)
}

fn scan_fixture_with_threads(path: &Path, threads: usize) -> Result<ScanSummary> {
    let pool = ThreadPoolBuilder::new().num_threads(threads).build()?;
    pool.install(|| {
        let pbf = Pbf::open(path)?;
        let per_block = pbf.each(0..pbf.len(), |_, b| scan_block(b))?;
        let mut full = ScanSummary::default();
        for part in per_block {
            full.nodes += part.nodes;
            full.node_tags += part.node_tags;
            full.node_id_hash = full.node_id_hash.wrapping_add(part.node_id_hash);
            full.ways += part.ways;
            full.way_refs += part.way_refs;
            full.way_tags += part.way_tags;
            full.way_id_hash = full.way_id_hash.wrapping_add(part.way_id_hash);
            full.relations += part.relations;
            full.rel_members += part.rel_members;
            full.rel_tags += part.rel_tags;
            full.rel_id_hash = full.rel_id_hash.wrapping_add(part.rel_id_hash);
        }

        // Also verify `Pbf::ranges()` + `Ranges::cover` / `Ranges::holds` + `check_order`.
        let ranges = pbf.ranges()?;
        ranges.cover(pbf.len())?;

        let node_blocks = pbf.each(ranges.nodes.clone(), |i, b| {
            ranges.holds(i, b)?;
            let mut count = 0usize;
            let mut span: Option<(i64, i64)> = None;
            b.nodes(|id, _, _, _| {
                count += 1;
                span = Some((span.map_or(id, |x| x.0), id));
                Ok(())
            })?;
            Ok((count, span))
        })?;
        let node_spans: Vec<Option<(i64, i64)>> = node_blocks.iter().map(|x| x.1).collect();
        pbf::check_order(&node_spans, "nodes")?;

        let way_blocks = pbf.each(ranges.ways.clone(), |i, b| {
            ranges.holds(i, b)?;
            let mut count = 0usize;
            let mut span: Option<(i64, i64)> = None;
            b.ways(|w| {
                count += 1;
                span = Some((span.map_or(w.id, |x| x.0), w.id));
                Ok(())
            })?;
            Ok((count, span))
        })?;
        let way_spans: Vec<Option<(i64, i64)>> = way_blocks.iter().map(|x| x.1).collect();
        pbf::check_order(&way_spans, "ways")?;

        let rel_blocks = pbf.each(ranges.relations.clone(), |i, b| {
            ranges.holds(i, b)?;
            let mut count = 0usize;
            let mut span: Option<(i64, i64)> = None;
            b.relations(|r| {
                count += 1;
                span = Some((span.map_or(r.id, |x| x.0), r.id));
                Ok(())
            })?;
            Ok((count, span))
        })?;
        let rel_spans: Vec<Option<(i64, i64)>> = rel_blocks.iter().map(|x| x.1).collect();
        pbf::check_order(&rel_spans, "relations")?;

        let range_nodes: usize = node_blocks.into_iter().map(|x| x.0).sum();
        let range_ways: usize = way_blocks.into_iter().map(|x| x.0).sum();
        let range_rels: usize = rel_blocks.into_iter().map(|x| x.0).sum();
        assert_eq!(range_nodes, full.nodes);
        assert_eq!(range_ways, full.ways);
        assert_eq!(range_rels, full.relations);

        Ok(full)
    })
}

#[test]
fn fixture_pbf_counts_are_deterministic_across_one_and_four_rayon_threads() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    assert!(fixture.exists(), "missing fixture {}", fixture.display());

    let one = scan_fixture_with_threads(&fixture, 1).unwrap();
    let four = scan_fixture_with_threads(&fixture, 4).unwrap();
    assert_eq!(one, four);
    assert!(one.nodes > 0 && one.ways > 0 && one.relations > 0, "{one:?}");

    // Also verify `Nodes` bitset population across 1 vs 4 Rayon threads on a multi-block synthetic PBF.
    let mut n_ids_b1 = Vec::new();
    let mut n_lats_b1 = Vec::new();
    let mut n_lons_b1 = Vec::new();
    for _ in 0..50 {
        n_ids_b1.extend(varint(zig(1)));
        n_lats_b1.extend(varint(zig(100)));
        n_lons_b1.extend(varint(zig(-100)));
    }
    let mut n_ids_b2 = varint(zig(51));
    let mut n_lats_b2 = varint(zig(5100));
    let mut n_lons_b2 = varint(zig(-5100));
    for _ in 1..50 {
        n_ids_b2.extend(varint(zig(1)));
        n_lats_b2.extend(varint(zig(100)));
        n_lons_b2.extend(varint(zig(-100)));
    }
    let syn = raw_pbf(&[
        ("OSMHeader", header_payload(&["OsmSchema-V0.6", "DenseNodes"])),
        ("OSMData", dense_block(&n_ids_b1, &n_lats_b1, &n_lons_b1, &[])),
        ("OSMData", dense_block(&n_ids_b2, &n_lats_b2, &n_lons_b2, &[])),
        ("OSMData", way_block(&[zig(1) as u8, zig(50) as u8, zig(49) as u8], &[1], &[2])),
        ("OSMData", relation_block(&[3], &[zig(1) as u8], &[Ty::Way as u8], &[1], &[2])),
    ]);

    type NodeSnapshot = (usize, usize, Vec<Option<[i32; 2]>>);
    let run_nodes = |threads: usize| -> Result<NodeSnapshot> {
        let pool = ThreadPoolBuilder::new().num_threads(threads).build()?;
        pool.install(|| {
            let pbf = Pbf::open(&syn.0)?;
            let ranges = pbf.ranges()?;
            let mut idx = Nodes::try_new(100)?;
            pbf.each(ranges.ways, |_, b| {
                b.ways(|w| {
                    for nid in pbf::refs(w.refs)? {
                        idx.want(nid);
                    }
                    Ok(())
                })
            })?;
            idx.seal();
            pbf.each(ranges.nodes, |_, b| {
                b.nodes(|id, lon, lat, _| {
                    idx.put(id, lon, lat);
                    Ok(())
                })
            })?;
            let coords = [1, 51, 100, 101].into_iter().map(|id| idx.get(id)).collect();
            Ok((idx.wanted(), idx.found(), coords))
        })
    };

    let res1 = run_nodes(1).unwrap();
    let res4 = run_nodes(4).unwrap();
    assert_eq!(res1, res4);
    assert_eq!((res1.0, res1.1), (3, 3));
}
