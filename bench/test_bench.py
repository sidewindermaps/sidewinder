#!/usr/bin/env python3
"""Unit tests for Sidewinder's clean-room benchmark harness."""

from __future__ import annotations

import http.server
import io
import json
import os
import socketserver
import stat
import struct
import sys
import tempfile
import threading
import unittest
import urllib.parse
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import _common
import ab
import cold
import compare
import diff as bench_diff
import perf
import quality


class CommonHelpersTest(unittest.TestCase):
    def test_percentile_interpolation(self) -> None:
        self.assertEqual(_common.percentile([], 0.5), 0.0)
        self.assertEqual(_common.percentile([4.2], 0.95), 4.2)
        self.assertAlmostEqual(_common.percentile([1.0, 2.0, 3.0, 4.0], 0.5), 2.5)
        self.assertAlmostEqual(_common.percentile([10.0, 20.0, 30.0, 40.0, 50.0], 0.95), 48.0)

    def test_distance_bucket(self) -> None:
        self.assertEqual(_common.distance_bucket(2_500.0), "short")
        self.assertEqual(_common.distance_bucket(14_999.0), "short")
        self.assertEqual(_common.distance_bucket(15_000.0), "medium")
        self.assertEqual(_common.distance_bucket(149_999.0), "medium")
        self.assertEqual(_common.distance_bucket(150_000.0), "long")

    def test_offset_and_square_polygon(self) -> None:
        pt = _common.offset_point_m(-90.25, 38.60, 0.0, 1113.2)
        self.assertAlmostEqual(pt[0], -90.25, places=4)
        self.assertAlmostEqual(pt[1], 38.61, places=3)
        ring = _common.square_polygon_m(-90.25, 38.60, 120.0)
        self.assertEqual(len(ring), 5)
        self.assertEqual(ring[0], ring[-1])

    def test_parse_peak_rss_mb(self) -> None:
        mac_stderr = "  123456789  maximum resident set size\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(mac_stderr) or 0.0, 123456789 / (1024 * 1024), places=4)
        linux_stderr = "\tMaximum resident set size (kbytes): 524288\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(linux_stderr) or 0.0, 512.0, places=4)
        fallback_stderr = "graph: built in 1.2s; peak memory 412 MB\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(fallback_stderr) or 0.0, 412.0, places=4)

    def test_parse_hierarchy_json_and_pin_warm(self) -> None:
        sample_stdout = 'noise line\n{"hierarchy":{"arcs":44147,"has_down":false},"turn_tables":[]}\n'
        parsed = _common.parse_hierarchy_json(sample_stdout)
        self.assertIsNotNone(parsed)
        assert parsed is not None
        self.assertEqual(parsed["hierarchy"]["arcs"], 44147)

        pin_out = (
            "warm /tmp/region.swmap: 1184664 bytes (SWHIER04+SWTTCH02+SWTTCH03, "
            "3 turn-table hot prefixes = 749428 bytes / 0.00 GiB, hier = 258648 bytes), 0.00 GiB read in 4.5ms\n"
        )
        pin_info = _common.parse_pin_warm_output(pin_out)
        self.assertEqual(pin_info["warm_bytes"], 1184664)
        self.assertEqual(pin_info["tt_hot_count"], 3)
        self.assertEqual(pin_info["tt_hot_bytes"], 749428)
        self.assertEqual(pin_info["formats"], "SWHIER04+SWTTCH02+SWTTCH03")

    def test_section_sha256s_ignores_meta_section(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            def _write_container(path: Path, meta_bytes: bytes, payload: bytes) -> None:
                # 8B magic + 8B count(2) + 2*32B entries = 80B header
                off_meta = 80
                off_data = off_meta + len(meta_bytes)
                hdr = bytearray(b"SWTTCH02")
                hdr += struct.pack("<Q", 2)
                hdr += b"meta".ljust(16, b"\x00") + struct.pack("<QQ", off_meta, len(meta_bytes))
                hdr += b"records".ljust(16, b"\x00") + struct.pack("<QQ", off_data, len(payload))
                path.write_bytes(bytes(hdr) + meta_bytes + payload)

            p1 = Path(tmp) / "a.tt"
            p2 = Path(tmp) / "b.tt"
            p3 = Path(tmp) / "c.tt"
            _write_container(p1, b'{"builtAt":1}', b"\x01\x02\x03\x04")
            _write_container(p2, b'{"builtAt":999999}', b"\x01\x02\x03\x04")
            _write_container(p3, b'{"builtAt":1}', b"\x01\x02\x03\x05")

            d1 = _common.section_sha256s(p1)
            d2 = _common.section_sha256s(p2)
            d3 = _common.section_sha256s(p3)
            self.assertEqual(d1, d2)
            self.assertNotEqual(d1, d3)
            assert d1 is not None
            self.assertNotIn("meta", d1)
            self.assertIn("records", d1)

    def test_classify_disk_footprint_magics_and_prefix_guard(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            g = root / "region.swmap"
            g.write_bytes(b"SWMAP005" + b"a" * 992)
            (root / "region.swmap.areas").write_bytes(b"SWAREA04" + b"b" * 192)
            (root / "region.swmap.char").write_bytes(b"SWCHAR01" + b"k" * 72)
            (root / "region.swmap.hier").write_bytes(b"SWHIER04" + b"c" * 292)
            (root / "region.swmap.hier.dist").write_bytes(b"SWDIST01" + b"d" * 92)
            (root / "region.swmap.hier.0123456789abcdef").write_bytes(b"SWWGHT04" + b"e" * 392)
            (root / "region.swmap.hier.0123456789abcdef.tt").write_bytes(b"SWTTCH03" + b"f" * 492)
            (root / "region.swmap.transit").write_bytes(b"SWTRNS04" + b"g" * 142)
            (root / "region.swmap.order").write_bytes(b"SWORD004" + b"h" * 52)
            # Sibling files sharing prefix without a dot must be ignored.
            (root / "region.swmap2").write_bytes(b"x" * 9999)
            (root / "region.swmap_bak").write_bytes(b"y" * 9999)

            fp = _common.classify_disk_footprint(g)
            self.assertEqual(fp["total_bytes"], 2790)
            self.assertEqual(fp["components_bytes"]["graph_swmap"], 1000)
            self.assertEqual(fp["components_bytes"]["areas"], 200)
            self.assertEqual(fp["components_bytes"]["character"], 80)
            self.assertEqual(fp["components_bytes"]["hierarchy"], 300)
            self.assertEqual(fp["components_bytes"]["distance"], 100)
            self.assertEqual(fp["components_bytes"]["weights"], 400)
            self.assertEqual(fp["components_bytes"]["turn_tables"], 500)
            self.assertEqual(fp["components_bytes"]["transit"], 150)
            self.assertEqual(fp["components_bytes"]["other"], 60)
            self.assertEqual(fp["magic_counts"]["SWTTCH03"], 1)
            self.assertEqual(fp["magic_counts"]["SWCHAR01"], 1)
            self.assertNotIn("region.swmap2", fp["files"])
            self.assertNotIn("region.swmap_bak", fp["files"])

    def test_get_load_avg_and_machine_metadata(self) -> None:
        with mock.patch("os.getloadavg", return_value=(1.234, 0.567, 0.123)):
            self.assertEqual(_common.get_load_avg(), [1.23, 0.57, 0.12])
            meta = _common.collect_machine_metadata()
            self.assertEqual(meta["load_avg"], [1.23, 0.57, 0.12])
        with mock.patch("os.getloadavg", side_effect=OSError("unsupported")):
            self.assertIsNone(_common.get_load_avg())

    def test_initial_bearing_deg_cardinals(self) -> None:
        self.assertAlmostEqual(_common.initial_bearing_deg([0.0, 0.0], [0.0, 1.0]), 0.0, places=4)
        self.assertAlmostEqual(_common.initial_bearing_deg([0.0, 0.0], [1.0, 0.0]), 90.0, places=4)
        self.assertAlmostEqual(_common.initial_bearing_deg([0.0, 1.0], [0.0, 0.0]), 180.0, places=4)
        self.assertAlmostEqual(_common.initial_bearing_deg([0.0, 0.0], [-1.0, 0.0]), 270.0, places=4)
        self.assertEqual(_common.initial_bearing_deg([-90.25, 38.60], [-90.25, 38.60]), 0.0)

    def test_route_end_headings(self) -> None:
        # Initial sub-segment < 5m is skipped; first point >= 5m is due East, final approach is due North.
        coords = [
            [0.0, 0.0],
            [0.00001, 0.0],  # ~1.1m
            [0.001, 0.0],    # ~111m East
            [0.001, 0.001],  # ~111m North
            [0.001, 0.00101],  # ~1.1m further North
        ]
        headings = _common.route_end_headings(coords, min_span_m=5.0)
        self.assertIsNotNone(headings)
        assert headings is not None
        self.assertAlmostEqual(headings[0], 90.0, places=1)
        self.assertAlmostEqual(headings[1], 0.0, places=1)

        # Short 2-point polyline (<5m, >0m) falls back to coords[1] / coords[-2].
        short_h = _common.route_end_headings([[0.0, 0.0], [0.0, 0.00002]], min_span_m=5.0)
        self.assertEqual(short_h, (0.0, 0.0))

        # Degenerate inputs return None.
        self.assertIsNone(_common.route_end_headings([]))
        self.assertIsNone(_common.route_end_headings([[0.0, 0.0]]))
        self.assertIsNone(_common.route_end_headings([[0.0, 0.0], [0.0, 0.0]]))

    def test_select_urban_cluster_shared(self) -> None:
        trips = {
            "short_a": [[-90.250, 38.600], [-90.240, 38.610]],
            "short_dup": [[-90.250, 38.600], [-90.230, 38.615]],
            "short_far": [[-94.570, 39.090], [-94.560, 39.095]],
            "long_trip": [[-90.250, 38.600], [-94.570, 39.090]],
        }
        cluster = _common.select_urban_cluster(trips)
        self.assertIs(perf.select_urban_cluster, _common.select_urban_cluster)
        self.assertIs(compare.select_urban_cluster, _common.select_urban_cluster)
        self.assertEqual(len(cluster), 3)
        self.assertEqual(cluster[0], [-90.25, 38.6])
        self.assertEqual(cluster[1], [-90.24, 38.61])
        self.assertEqual(cluster[2], [-90.23, 38.615])


class QualityAndCompareTest(unittest.TestCase):
    def test_decode_polyline(self) -> None:
        coords = compare.decode_polyline("_p~iF~ps|U_ulLnnqC_mqNvxq`@", precision=5)
        self.assertEqual(len(coords), 3)
        self.assertAlmostEqual(coords[0][0], -120.2, places=4)
        self.assertAlmostEqual(coords[0][1], 38.5, places=4)

    def test_summarize_route_prefers_34_summary(self) -> None:
        route = {
            "distance": 1000,
            "duration": 200,
            "ascent": 12,
            "summary": {
                "distance": 1000,
                "duration": 200,
                "ascent": 12,
                "turns": 4,
                "traffic": {
                    "busy": {"meters": 120.0, "share": 0.12},
                    "moderate": {"meters": 80.0, "share": 0.08},
                    "quiet": {"meters": 800.0, "share": 0.80},
                },
                "infra": {
                    "path": {"meters": 300.0, "share": 0.30},
                    "protected": {"meters": 150.0, "share": 0.15},
                    "painted": {"meters": 100.0, "share": 0.10},
                },
                "crossings": {"signalized": 2, "unsignalized": 1},
                "character": {"highlights": [{"channel": "vibrant"}]},
            },
        }
        m = quality.summarize_route(route)
        self.assertEqual(m["busy_m"], 120.0)
        self.assertEqual(m["protected_or_path_m"], 450.0)
        self.assertEqual(m["lit_crossings"], 2)
        self.assertEqual(m["unlit_crossings"], 1)
        self.assertEqual(m["turns"], 4)
        self.assertEqual(m["character_highlights"], 1)

    def test_render_quality_markdown(self) -> None:
        totals = {
            "distance_m": 10_000.0,
            "duration_s": 2400.0,
            "busy_m": 500.0,
            "moderate_m": 1500.0,
            "protected_or_path_m": 4000.0,
            "paint_m": 1000.0,
            "lit_crossings": 6,
            "unlit_crossings": 2,
            "turns": 25,
        }
        md = quality.render_quality_markdown([("bike/safer", totals, 10, 10)], engine_version="3.6.0")
        self.assertIn("`bike/safer`", md)
        self.assertIn("5.0%", md)
        self.assertIn("40.0%", md)
        self.assertIn("6 / 2", md)
        self.assertIn("Crossings (signalized / unsignalized)", md)
        self.assertIn("Unsignalized crossings", compare.render_compare_markdown({"engines": {}}))


class _StubClient:
    def __init__(self, responses: list[Any]) -> None:
        self.responses = list(responses)
        self.calls: list[tuple[str, dict[str, Any]]] = []

    def post_json(self, path: str, payload: dict[str, Any]) -> tuple[dict[str, Any], float]:
        self.calls.append((path, payload))
        item = self.responses.pop(0)
        if isinstance(item, Exception):
            raise item
        return item


class PerfDiffColdAbLogicTest(unittest.TestCase):
    def test_warmup_zero_does_not_run_extra_pass(self) -> None:
        trips = [("t1", [[-90.25, 38.60], [-90.24, 38.61]], 1400.0)]
        stub = _StubClient(
            [
                ({"meta": {"work": 100, "ms": 1.1}}, 2.0),
                ({"meta": {"work": 100, "ms": 0.7}}, 1.0),
            ]
        )
        res = perf.benchmark_route_workload(stub, trips, {"mode": "bike", "profile": "safer"}, warmup=0, repeat=2)
        self.assertEqual(len(stub.calls), 2)
        self.assertEqual(res["ok"], 2)
        self.assertEqual(res["failed"], 0)
        self.assertEqual(res["first_pass_failed"], 0)
        self.assertAlmostEqual(res["first_pass"]["p50_ms"], 2.0)
        self.assertAlmostEqual(res["warm"]["p50_ms"], 1.5)
        self.assertAlmostEqual(res["warm"]["p50_engine_ms"], 0.9)

    def test_warmup_failure_separated_from_timed_failure(self) -> None:
        stub = _StubClient(
            [
                _common.HttpError(422, "no_route"),
                ({"meta": {"work": 42}}, 1.25),
            ]
        )
        err_buf = io.StringIO()
        with redirect_stderr(err_buf):
            res = perf.benchmark_endpoint_batch(stub, "/v1/compare", [{"a": 1}], warmup=1, repeat=1)
        self.assertEqual(res["first_pass_failed"], 1)
        self.assertEqual(res["failed"], 0)
        self.assertEqual(res["ok"], 1)
        self.assertIn("warn: /v1/compare", err_buf.getvalue())

    def test_build_off_route_polygon_and_multi_stop_chains(self) -> None:
        ring = perf.build_off_route_avoid_polygon([[-90.25, 38.60], [-90.21, 38.61]])
        self.assertEqual(len(ring), 5)
        self.assertEqual(ring[0], ring[-1])
        pts = [[-90.25 + i * 0.002, 38.60 + i * 0.001] for i in range(10)]
        chains = perf.build_multi_stop_chains(pts, legs=4, max_chains=3)
        self.assertEqual(len(chains), 3)
        self.assertTrue(all(len(c) == 5 for c in chains))

    def test_parse_args_accepts_tt_format_3_and_defaults(self) -> None:
        args = perf.parse_args(["--pbf", "a.osm.pbf"])
        self.assertEqual(args.tt_format, 3)
        self.assertEqual(args.turn_tables, "safer-parametric,direct,car")
        self.assertFalse(args.no_character)
        # Continuity 3.4.0 flags still parse cleanly.
        legacy = perf.parse_args(
            ["--pbf", "a.osm.pbf", "--tt-format", "2", "--turn-tables", "safer,direct,car", "--no-character"]
        )
        self.assertEqual(legacy.tt_format, 2)
        self.assertEqual(legacy.turn_tables, "safer,direct,car")
        self.assertTrue(legacy.no_character)

    def test_render_markdown_v2_and_v3_and_diff(self) -> None:
        v2_sample = {
            "schema_version": 2,
            "timestamp_utc": "2026-12-23T00:00:00Z",
            "machine": {
                "os": "macOS 27.2",
                "arch": "arm64",
                "cpu_model": "Apple Silicon",
                "logical_cores": 10,
                "physical_cores": 10,
                "ram_gib": 24.0,
            },
            "engine": {"version": "3.4.0", "git_commit": "abc1234"},
            "dataset": {"filename": "region.osm.pbf", "size_mb": 190.0, "sha256": "deadbeef" * 8},
            "graph_info": {"junctions": 1000, "stretches": 1500, "format": 5},
            "build_config": {
                "format": 5,
                "no_down": True,
                "tt_format": 2,
                "tt_hot_min": 512,
                "turn_tables": ["safer", "direct", "car"],
                "distance": True,
            },
            "trips_count": 2,
            "warmup": 1,
            "repeat": 5,
            "build": {
                "build": {"seconds": 5.0, "peak_rss_mb": 500.0},
                "areas": {"seconds": 3.0, "peak_rss_mb": 600.0},
                "hierarchy": {"seconds": 10.0, "peak_rss_mb": 900.0},
                "total_s": 18.0,
                "peak_rss_mb": 900.0,
            },
            "disk": {
                "total_mb": 875.0,
                "components_mb": {
                    "graph_swmap": 450.0,
                    "areas": 12.0,
                    "hierarchy": 53.0,
                    "distance": 14.0,
                    "weights": 140.0,
                    "turn_tables": 181.0,
                    "other": 25.0,
                },
            },
            "server": {"startup_s": 0.4, "warm_rss_mb": 720.0},
            "routes": {
                "bike/safer": {
                    "trips": 2,
                    "ok": 10,
                    "failed": 0,
                    "first_pass_failed": 0,
                    "first_pass": {"count": 2, "p50_ms": 1.2},
                    "warm": {"count": 10, "p50_ms": 480.0, "p95_ms": 800.0, "p99_ms": 820.0, "p50_work": 2700000},
                    "buckets": {
                        "short": {
                            "trips": 1,
                            "ok": 5,
                            "failed": 0,
                            "first_pass": {"count": 1, "p50_ms": 1.0},
                            "warm": {"count": 5, "p50_ms": 0.50, "p95_ms": 0.70, "p99_ms": 0.75, "p50_work": 350},
                        },
                        "long": {
                            "trips": 1,
                            "ok": 5,
                            "failed": 0,
                            "first_pass": {"count": 1, "p50_ms": 500.0},
                            "warm": {"count": 5, "p50_ms": 480.0, "p95_ms": 800.0, "p99_ms": 820.0, "p50_work": 2700000},
                        },
                    },
                },
                "walk/chill": {
                    "trips": 1,
                    "ok": 0,
                    "failed": 5,
                    "first_pass_failed": 1,
                    "first_pass": {"count": 0, "p50_ms": 0.0},
                    "warm": {"count": 0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "p50_work": 0},
                    "buckets": {},
                },
            },
            "workloads_34": {
                "compare (bike direct vs safer)": {
                    "cases": 2,
                    "ok": 10,
                    "failed": 0,
                    "first_pass_failed": 0,
                    "first_pass": {"count": 2, "p50_ms": 2.0},
                    "warm": {"count": 10, "p50_ms": 1.4, "p95_ms": 1.8, "p99_ms": 1.9, "p50_work": 250},
                }
            },
        }
        md = perf.render_markdown(v2_sample)
        self.assertIn("Sidewinder 3.4.0 Benchmark Report", md)
        self.assertIn("Other sidecars", md)
        self.assertIn("`bike/safer`", md)
        self.assertIn("5 failed", md)
        self.assertIn("| `walk/chill` *(⚠ 5 failed, 1 first-pass failed)* | All | 1 | — | — | — | — | — |", md)

        v3_sample = json.loads(json.dumps(v2_sample))
        v3_sample["schema_version"] = 3
        v3_sample["engine"] = {"version": "3.6.0", "git_commit": "def5678"}
        v3_sample["build"]["character"] = {"seconds": 1.5, "peak_rss_mb": 250.0}
        v3_sample["build"]["total_core_s"] = 18.0
        v3_sample["build"]["total_s"] = 19.5
        v3_sample["routes"]["bike/safer"]["buckets"]["long"]["warm"]["p50_ms"] = 5.5
        v3_sample["routes"]["bike/safer"]["buckets"]["long"]["warm"]["p50_work"] = 700
        v3_sample["workloads_toggles"] = {
            "car/fastest + avoidTolls": {
                "trips": 2,
                "ok": 10,
                "failed": 0,
                "first_pass_failed": 0,
                "first_pass": {"count": 2, "p50_ms": 0.8},
                "warm": {"count": 10, "p50_ms": 0.4, "p95_ms": 0.6, "p99_ms": 0.7, "p50_work": 300},
                "buckets": {},
            },
            "bike/safer + on-route avoid (hard)": {
                "trips": 2,
                "ok": 10,
                "failed": 0,
                "first_pass_failed": 0,
                "first_pass": {"count": 2, "p50_ms": 1.1},
                "warm": {"count": 10, "p50_ms": 0.7, "p95_ms": 0.9, "p99_ms": 1.0, "p50_work": 450},
                "buckets": {},
            },
            "bike/safer (heading)": {
                "trips": 2,
                "ok": 10,
                "failed": 0,
                "first_pass_failed": 0,
                "first_pass": {"count": 2, "p50_ms": 1.0},
                "warm": {"count": 10, "p50_ms": 0.6, "p95_ms": 0.8, "p99_ms": 0.9, "p50_work": 400},
                "buckets": {},
            },
        }
        v3_sample["workloads_36"] = {
            "matrix 10x10 (bike/safer, 15m)": {
                "cases": 1,
                "ok": 5,
                "failed": 0,
                "first_pass_failed": 0,
                "first_pass": {"count": 1, "p50_ms": 2.2},
                "warm": {"count": 5, "p50_ms": 1.8, "p95_ms": 2.0, "p99_ms": 2.1, "p50_work": 3200},
            },
            "detours 10-stop (bike/safer)": {
                "cases": 1,
                "ok": 5,
                "failed": 0,
                "first_pass_failed": 0,
                "first_pass": {"count": 1, "p50_ms": 3.0},
                "warm": {"count": 5, "p50_ms": 2.1, "p95_ms": 2.5, "p99_ms": 2.6, "p50_work": 4500},
            },
        }
        v3_sample["load_avg_start"] = [0.42, 0.50, 0.55]
        v3_sample["load_avg_end"] = [0.68, 0.54, 0.56]
        md_v3 = perf.render_markdown(v3_sample)
        self.assertIn("Zero-Touch Certificates", md_v3)
        self.assertIn("3.5.0–3.6.0 Extended Workloads", md_v3)
        self.assertIn("`character`", md_v3)
        self.assertIn("Host load average (1m/5m/15m)", md_v3)
        self.assertIn("start `0.42, 0.50, 0.55`", md_v3)
        self.assertIn("end `0.68, 0.54, 0.56`", md_v3)
        self.assertIn("`bike/safer + on-route avoid (hard)`", md_v3)
        self.assertIn("`bike/safer (heading)`", md_v3)
        self.assertIn("`matrix 10x10 (bike/safer, 15m)`", md_v3)

        diff_md = bench_diff.render_diff_markdown(v2_sample, v3_sample)
        self.assertIn("Benchmark Diff", diff_md)
        self.assertIn("87.27×", diff_md)
        self.assertIn("2,700,000 → 700", diff_md)
        self.assertIn("compare (bike direct vs safer)", diff_md)

    def test_baseline_derived_toggle_cases_and_load_warning(self) -> None:
        parsed_trips = [
            ("via_trip", [[-90.25, 38.60], [-90.245, 38.60], [-90.24, 38.61]], 1400.0),
            ("two_pt", [[-90.25, 38.60], [-90.24, 38.60]], 900.0),
        ]
        stub = _StubClient(
            [
                (
                    {
                        "geometry": {
                            "type": "LineString",
                            "coordinates": [
                                [-90.25, 38.60],
                                [-90.245, 38.60],
                                [-90.24, 38.60],
                                [-90.24, 38.61],
                            ],
                        }
                    },
                    1.0,
                ),
                (
                    {
                        "geometry": {
                            "type": "LineString",
                            "coordinates": [[-90.25, 38.60], [-90.24, 38.60]],
                        }
                    },
                    1.0,
                ),
            ]
        )
        soft_cases, hard_cases, heading_cases = perf.build_baseline_derived_toggle_cases(stub, parsed_trips)
        # Only via_trip has >= 3 coords for on-route avoids; both trips have valid headings.
        self.assertEqual(len(soft_cases), 1)
        self.assertEqual(len(hard_cases), 1)
        self.assertEqual(len(heading_cases), 2)

        self.assertEqual(
            soft_cases[0][1]["avoid"],
            [{"id": "on-route", "point": [-90.24, 38.6], "radius": 25.0, "penalty": 600.0}],
        )
        self.assertEqual(
            hard_cases[0][1]["avoid"],
            [{"id": "on-route-hard", "point": [-90.24, 38.6], "radius": 25.0, "hard": True}],
        )
        # Intermediate waypoint preserved for 3-waypoint trip.
        via_wps = heading_cases[0][1]["waypoints"]
        self.assertEqual(len(via_wps), 3)
        self.assertEqual(via_wps[0]["point"], [-90.25, 38.60])
        self.assertEqual(via_wps[0]["headingTolerance"], 45.0)
        self.assertAlmostEqual(via_wps[0]["heading"], 90.0, delta=0.5)
        self.assertEqual(via_wps[1], [-90.245, 38.60])
        self.assertEqual(via_wps[2]["point"], [-90.24, 38.61])
        self.assertEqual(via_wps[2]["headingTolerance"], 45.0)
        self.assertAlmostEqual(via_wps[2]["heading"], 0.0, delta=0.5)

        err_low = io.StringIO()
        with redirect_stderr(err_low):
            self.assertFalse(perf.warn_high_load([0.5, 0.4, 0.3], [1.9, 1.0, 0.8]))
        self.assertEqual(err_low.getvalue(), "")

        err_high = io.StringIO()
        with redirect_stderr(err_high):
            self.assertTrue(perf.warn_high_load([2.5, 1.2, 0.9], [0.8, 1.0, 0.9]))
        self.assertIn("WARN: host 1-min load average", err_high.getvalue())
        self.assertIn("start=2.50", err_high.getvalue())
        self.assertIn("> 2.0", err_high.getvalue())

    def test_perf_main_end_to_end_new_rows_and_load_avg(self) -> None:
        fake_bin_src = """#!{python}
import http.server, json, socketserver, sys

args = sys.argv[1:]
if args and args[0] == "--version":
    print("sidewinder 3.6.1")
    sys.exit(0)
if args and args[0] == "info":
    print("100 junctions, 150 stretches, 300 line points, 40 ways (format v5)")
    print("graph_id: deadbeef12345678")
    sys.exit(0)
if args and args[0] == "serve":
    port = int(args[args.index("--port") + 1])
    log_path = args[args.index("--graph") + 1] + ".reqlog"

    class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True
        allow_reuse_address = True

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        def log_message(self, fmt, *a):
            pass
        def _send(self, obj):
            data = json.dumps(obj).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        def do_GET(self):
            if self.path == "/v1/health":
                self._send({{"ok": True, "maps": [{{"osmAsOf": "2026-12-01"}}]}})
            else:
                self._send({{"ok": True}})
        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(n).decode()) if n else {{}}
            with open(log_path, "a") as f:
                f.write(json.dumps({{"path": self.path, "body": body}}) + "\\n")
            if self.path == "/v1/route":
                self._send({{
                    "distance": 1200.0,
                    "duration": 300.0,
                    "geometry": {{
                        "type": "LineString",
                        "coordinates": [[-90.25, 38.60], [-90.245, 38.60], [-90.24, 38.60], [-90.24, 38.61]],
                    }},
                    "meta": {{"work": 50, "ms": 0.4}},
                }})
            else:
                self._send({{"ok": True, "meta": {{"work": 25, "ms": 0.3}}}})

    Server(("127.0.0.1", port), Handler).serve_forever()
""".format(python=sys.executable)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "sidewinder"
            fake_bin.write_text(fake_bin_src)
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)
            fake_graph = root / "region.swmap"
            fake_graph.write_bytes(b"SWMAP005" + b"\x00" * 64)
            trips_path = root / "trips.json"
            trips_path.write_text(
                json.dumps(
                    {
                        "t1": [[-90.250, 38.600], [-90.240, 38.610]],
                        "t2": [[-90.235, 38.605], [-90.225, 38.615]],
                    }
                )
            )
            out_path = root / "perf.json"
            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with mock.patch("os.getloadavg", return_value=(0.75, 0.50, 0.40)):
                with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                    rc = perf.main(
                        [
                            "--bin",
                            str(fake_bin),
                            "--graph",
                            str(fake_graph),
                            "--trips",
                            str(trips_path),
                            "--profiles",
                            "bike:safer",
                            "--warmup",
                            "0",
                            "--repeat",
                            "1",
                            "--out",
                            str(out_path),
                        ]
                    )
            self.assertEqual(rc, 0, stderr_buf.getvalue())
            rep = json.loads(out_path.read_text())
            self.assertEqual(rep["load_avg_start"], [0.75, 0.5, 0.4])
            self.assertEqual(rep["load_avg_end"], [0.75, 0.5, 0.4])
            self.assertIn("bike/safer + on-route avoid", rep["workloads_toggles"])
            self.assertIn("bike/safer + on-route avoid (hard)", rep["workloads_toggles"])
            self.assertIn("bike/safer (heading)", rep["workloads_toggles"])
            self.assertIn("matrix 4x4 (bike/safer)", rep["workloads_34"])
            self.assertIn("matrix 4x4 (bike/safer, 15m)", rep["workloads_36"])

            # Verify exact HTTP payloads sent for hard avoid, heading, and 15m matrix.
            req_log = [json.loads(line) for line in Path(f"{fake_graph}.reqlog").read_text().splitlines()]
            self.assertTrue(
                any(
                    r["path"] == "/v1/route"
                    and r["body"].get("avoid") == [{"id": "on-route-hard", "point": [-90.24, 38.6], "radius": 25.0, "hard": True}]
                    for r in req_log
                )
            )
            self.assertTrue(
                any(
                    r["path"] == "/v1/route"
                    and isinstance(r["body"].get("waypoints", [None])[0], dict)
                    and r["body"]["waypoints"][0].get("headingTolerance") == 45.0
                    for r in req_log
                )
            )
            self.assertTrue(
                any(
                    r["path"] == "/v1/matrix"
                    and r["body"].get("maxDuration") == 900
                    and r["body"].get("profile") == "safer"
                    and len(r["body"].get("origins", [])) == 4
                    for r in req_log
                )
            )

    def test_ab_balanced_schedule_and_cold_markdown(self) -> None:
        self.assertEqual(ab.balanced_schedule(4), [(0, "a"), (0, "b"), (1, "b"), (1, "a"), (2, "a"), (2, "b"), (3, "b"), (3, "a")])
        cold_rep = {
            "engine": {"version": "3.6.0"},
            "graph": "region.swmap",
            "trips_count": 6,
            "min_km": 150.0,
            "max_km": None,
            "caches_dropped": True,
            "pin_warm": {"seconds": 0.123, "warm_bytes": 100_000_000, "tt_hot_bytes": 75_000_000, "formats": "SWHIER04+SWTTCH02+SWTTCH03"},
            "profiles": {
                "bike/safer": {
                    "cold": {"stats": {"count": 6, "p50_ms": 18.0, "p95_ms": 24.0}, "read_bytes": 12 * 1024 * 1024},
                    "hot_warmed": {"stats": {"count": 6, "p50_ms": 12.0, "p95_ms": 16.0}, "read_bytes": 6 * 1024 * 1024},
                    "warm": {"stats": {"count": 30, "p50_ms": 1.5, "p95_ms": 2.0}, "read_bytes": 0},
                }
            },
        }
        md = cold.render_cold_markdown(cold_rep)
        self.assertIn("12.0×", md)
        self.assertIn("12.0 MiB", md)
        self.assertIn("SWHIER04+SWTTCH02+SWTTCH03", md)


class _KeepAliveTestServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class KeepAliveClientTest(unittest.TestCase):
    def setUp(self) -> None:
        self.peer_ports: set[int] = set()
        self.request_counts: dict[str, int] = {}
        test_case = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _read_body(self) -> bytes:
                length = int(self.headers.get("Content-Length", "0"))
                return self.rfile.read(length) if length > 0 else b""

            def do_GET(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

            def _handle(self) -> None:
                self._last_post_body = self._read_body()
                test_case.peer_ports.add(self.client_address[1])
                test_case.request_counts[self.path] = test_case.request_counts.get(self.path, 0) + 1

                if self.path == "/ok":
                    body = json.dumps({"ok": True, "n": test_case.request_counts[self.path]}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/chunked":
                    part1 = b'{"chunked":'
                    part2 = b" true}"
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    for part in (part1, part2):
                        self.wfile.write(f"{len(part):x}\r\n".encode() + part + b"\r\n")
                    self.wfile.write(b"0\r\n\r\n")
                elif self.path == "/bad":
                    body = json.dumps({"code": "bad_request", "message": "nope"}).encode()
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/drop-once":
                    if test_case.request_counts[self.path] == 1:
                        self.close_connection = True
                        return
                    body = json.dumps({"recovered": True}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/truncated":
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "100")
                    self.end_headers()
                    self.wfile.write(b'{"partial":')
                    self.close_connection = True
                elif self.path == "/v1/route":
                    body = json.dumps(
                        {
                            "distance": 400_000.0,
                            "geometry": {"type": "LineString", "coordinates": [[-90.25, 38.60], [-94.57, 39.09]]},
                        }
                    ).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/v1/annotate":
                    body = json.dumps({"code": "too_far", "message": "over 300 km"}).encode()
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/route":
                    raw = getattr(self, "_last_post_body", b"{}")
                    req = json.loads(raw.decode())
                    test_case.last_gh_post = req
                    body = json.dumps(
                        {
                            "paths": [
                                {
                                    "distance": 1200.0,
                                    "points": "_p~iF~ps|U_ulLnnqC",
                                }
                            ]
                        }
                    ).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

        self.server = _KeepAliveTestServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def test_keep_alive_reuse_chunked_and_4xx_drain(self) -> None:
        base = f"http://127.0.0.1:{self.port}"
        with _common.KeepAliveClient(base, timeout=5.0) as client:
            b1, _ = client.get_json("/ok")
            b2, _ = client.get_json("/chunked")
            with self.assertRaises(_common.HttpError) as ctx:
                client.post_json("/bad", {"x": 1})
            self.assertEqual(ctx.exception.status, 400)
            b3, _ = client.get_json("/ok")

        self.assertTrue(b1["ok"])
        self.assertTrue(b2["chunked"])
        self.assertEqual(b3["n"], 2)
        self.assertEqual(len(self.peer_ports), 1)

    def test_reconnect_on_eof_and_close_on_unexpected_error(self) -> None:
        base = f"http://127.0.0.1:{self.port}"
        with _common.KeepAliveClient(base, timeout=5.0) as client:
            b1, _ = client.get_json("/ok")
            self.assertTrue(b1["ok"])
            b2, _ = client.get_json("/drop-once")
            self.assertTrue(b2["recovered"])
            with self.assertRaises(Exception):
                client.get_json("/truncated")
            self.assertIsNone(client._conn)
            b3, _ = client.get_json("/ok")
            self.assertTrue(b3["ok"])

    def test_compare_preserves_long_route_timing_without_annotate(self) -> None:
        base = f"http://127.0.0.1:{self.port}"
        with tempfile.TemporaryDirectory() as tmp:
            trips_path = Path(tmp) / "trips.json"
            out_path = Path(tmp) / "out.json"
            trips_path.write_text(json.dumps({"long_trip": [[-90.25, 38.60], [-94.57, 39.09]]}))
            stdout_buf = io.StringIO()
            with redirect_stdout(stdout_buf):
                rc = compare.main(
                    [
                        "--sidewinder",
                        base,
                        "--trips",
                        str(trips_path),
                        "--mode",
                        "bike",
                        "--profile",
                        "direct",
                        "--warmup",
                        "0",
                        "--repeat",
                        "2",
                        "--out",
                        str(out_path),
                    ]
                )
            self.assertEqual(rc, 0)
            report = json.loads(out_path.read_text())
            eng = report["engines"]["sidewinder/direct"]
            self.assertEqual(eng["ok"], 1)
            self.assertEqual(eng["annotated_ok"], 0)
            self.assertAlmostEqual(eng["total_km"], 400.0)
            self.assertIsNone(eng["matched_pct"])
            self.assertIsNone(eng["busy_pct"])
            self.assertIsNone(eng["protected_pct"])
            self.assertIn("long", eng["buckets"])
            self.assertEqual(self.request_counts.get("/v1/annotate", 0), 0)

    def test_compare_graphhopper_lm_and_custom_model_uses_post(self) -> None:
        base = f"http://127.0.0.1:{self.port}"
        self.last_gh_post = None
        with tempfile.TemporaryDirectory() as tmp:
            trips_path = Path(tmp) / "trips.json"
            out_path = Path(tmp) / "out.json"
            trips_path.write_text(json.dumps({"short_trip": [[-90.25, 38.60], [-90.24, 38.61]]}))
            cm = {"priority": [{"if": "road_class == PRIMARY", "multiply_by": "0.3"}]}
            stdout_buf = io.StringIO()
            with redirect_stdout(stdout_buf):
                rc = compare.main(
                    [
                        "--sidewinder",
                        base,
                        "--graphhopper",
                        base,
                        "--gh-profile",
                        "bike",
                        "--gh-custom-model",
                        json.dumps(cm),
                        "--no-annotate",
                        "--trips",
                        str(trips_path),
                        "--mode",
                        "bike",
                        "--profile",
                        "direct",
                        "--warmup",
                        "0",
                        "--repeat",
                        "1",
                        "--out",
                        str(out_path),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertIsNotNone(self.last_gh_post)
            self.assertTrue(self.last_gh_post["ch.disable"])
            self.assertEqual(self.last_gh_post["profile"], "bike")
            self.assertEqual(self.last_gh_post["custom_model"], cm)
            self.assertEqual(self.last_gh_post["points"], [[-90.25, 38.60], [-90.24, 38.61]])
            report = json.loads(out_path.read_text())
            self.assertTrue(report["gh_ch_disable"])
            self.assertEqual(report["gh_custom_model"], cm)
            self.assertEqual(report["engines"]["graphhopper"]["ok"], 1)


class CompareExtendedModesTest(unittest.TestCase):
    def _start_mock_server(self, kind: str) -> tuple[_KeepAliveTestServer, threading.Thread, str, list[dict[str, Any]]]:
        recorded: list[dict[str, Any]] = []

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _send(self, obj: dict[str, Any], status: int = 200) -> None:
                raw = json.dumps(obj).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _record_and_dispatch(self, method: str) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length) if length > 0 else b""
                payload = json.loads(raw_body.decode()) if raw_body else None
                recorded.append({"method": method, "path": self.path, "body": payload})

                if kind == "sidewinder":
                    if self.path == "/v1/route":
                        self._send(
                            {
                                "distance": 1500.0,
                                "geometry": {
                                    "type": "LineString",
                                    "coordinates": [
                                        [-90.250, 38.600],
                                        [-90.248, 38.602],
                                        [-90.245, 38.605],
                                        [-90.242, 38.608],
                                        [-90.240, 38.610],
                                    ],
                                },
                            }
                        )
                    elif self.path == "/v1/matrix":
                        self._send({"durations": [[0, 120]], "distances": [[0, 800]]})
                    elif self.path == "/v1/isochrone":
                        self._send({"type": "FeatureCollection", "features": []})
                    else:
                        self._send({"ok": True})
                elif kind == "valhalla":
                    if self.path == "/route":
                        self._send(
                            {
                                "trip": {
                                    "legs": [{"shape": "_p~iF~ps|U_ulLnnqC"}],
                                    "summary": {"length": 1.6},
                                }
                            }
                        )
                    elif self.path == "/sources_to_targets":
                        self._send({"sources_to_targets": [[{"time": 100, "distance": 0.9}]]})
                    elif self.path == "/isochrone":
                        self._send({"type": "FeatureCollection", "features": []})
                    else:
                        self._send({"ok": True})
                elif kind == "graphhopper":
                    if self.path == "/route" or self.path.startswith("/route?"):
                        self._send({"paths": [{"distance": 1550.0, "points": "_p~iF~ps|U_ulLnnqC"}]})
                    elif self.path.startswith("/isochrone?"):
                        self._send({"polygons": []})
                    else:
                        self._send({"ok": True})
                elif kind == "osrm":
                    if self.path.startswith("/table/v1/"):
                        self._send({"code": "Ok", "durations": [[0, 110]], "distances": [[0, 750]]})
                    else:
                        self._send({"code": "Ok", "routes": [{"distance": 1400.0, "geometry": "_p~iF~ps|U_ulLnnqC"}]})

            def do_GET(self) -> None:
                self._record_and_dispatch("GET")

            def do_POST(self) -> None:
                self._record_and_dispatch("POST")

        srv = _KeepAliveTestServer(("127.0.0.1", 0), Handler)
        th = threading.Thread(target=srv.serve_forever, daemon=True)
        th.start()
        return srv, th, f"http://127.0.0.1:{srv.server_address[1]}", recorded

    def setUp(self) -> None:
        self._servers: list[tuple[_KeepAliveTestServer, threading.Thread]] = []
        s1, t1, self.sw_url, self.sw_reqs = self._start_mock_server("sidewinder")
        s2, t2, self.vh_url, self.vh_reqs = self._start_mock_server("valhalla")
        s3, t3, self.gh_url, self.gh_reqs = self._start_mock_server("graphhopper")
        s4, t4, self.osrm_url, self.osrm_reqs = self._start_mock_server("osrm")
        self._servers = [(s1, t1), (s2, t2), (s3, t3), (s4, t4)]

    def tearDown(self) -> None:
        for srv, th in self._servers:
            srv.shutdown()
            srv.server_close()
            th.join(timeout=2)

    def test_compare_avoid_on_route_hard_and_soft(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            trips_path = root / "trips.json"
            out_path = root / "avoid.json"
            md_path = root / "avoid.md"
            trips_path.write_text(json.dumps({"t1": [[-90.250, 38.600], [-90.240, 38.610]]}))
            user_cm = {"priority": [{"if": "road_class == PRIMARY", "multiply_by": "0.3"}]}

            stdout_buf, stderr_buf = io.StringIO(), io.StringIO()
            with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = compare.main(
                    [
                        "--sidewinder",
                        self.sw_url,
                        "--valhalla",
                        self.vh_url,
                        "--graphhopper",
                        self.gh_url,
                        "--gh-custom-model",
                        json.dumps(user_cm),
                        "--osrm",
                        self.osrm_url,
                        "--avoid-on-route",
                        "--no-annotate",
                        "--trips",
                        str(trips_path),
                        "--mode",
                        "bike",
                        "--profile",
                        "safer",
                        "--warmup",
                        "0",
                        "--repeat",
                        "1",
                        "--markdown",
                        str(md_path),
                        "--out",
                        str(out_path),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertIn("skipping OSRM under --avoid-on-route", stderr_buf.getvalue())
            self.assertEqual(len(self.osrm_reqs), 0)

            # Sidewinder: 1 baseline fetch + 1 timed request with hard avoid at midpoint [-90.245, 38.605].
            self.assertEqual(len(self.sw_reqs), 2)
            self.assertNotIn("avoid", self.sw_reqs[0]["body"])
            self.assertEqual(
                self.sw_reqs[1]["body"]["avoid"],
                [{"id": "on-route", "point": [-90.245, 38.605], "radius": 25.0, "hard": True}],
            )

            # Valhalla: exclude_locations at midpoint.
            self.assertEqual(len(self.vh_reqs), 1)
            self.assertEqual(
                self.vh_reqs[0]["body"]["exclude_locations"],
                [{"lon": -90.245, "lat": 38.605}],
            )

            # GraphHopper: POST /route with ch.disable=True, merged custom_model + GeoJSON FeatureCollection areas.
            self.assertEqual(len(self.gh_reqs), 1)
            gh_body = self.gh_reqs[0]["body"]
            self.assertTrue(gh_body["ch.disable"])
            cm = gh_body["custom_model"]
            self.assertEqual(cm["areas"]["type"], "FeatureCollection")
            self.assertEqual(len(cm["areas"]["features"]), 1)
            feat = cm["areas"]["features"][0]
            self.assertEqual(feat["id"], "avoid_zone")
            self.assertEqual(feat["geometry"]["type"], "Polygon")
            ring = feat["geometry"]["coordinates"][0]
            self.assertEqual(len(ring), 5)
            self.assertEqual(ring[0], ring[-1])
            self.assertEqual(
                cm["priority"],
                [
                    {"if": "road_class == PRIMARY", "multiply_by": "0.3"},
                    {"if": "in_avoid_zone", "multiply_by": "0"},
                ],
            )

            rep = json.loads(out_path.read_text())
            self.assertTrue(rep["avoid_on_route"])
            self.assertTrue(rep["avoid_hard"])
            self.assertIn("sidewinder/safer (avoid)", rep["engines"])
            self.assertIn("valhalla", rep["engines"])
            self.assertIn("graphhopper", rep["engines"])
            self.assertNotIn("osrm", rep["engines"])
            self.assertIn("on-route avoid (hard, r=25m)", md_path.read_text())

            # Soft avoid mode check on Sidewinder.
            self.sw_reqs.clear()
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                rc_soft = compare.main(
                    [
                        "--sidewinder",
                        self.sw_url,
                        "--avoid-on-route",
                        "--avoid-soft",
                        "--avoid-radius-m",
                        "40",
                        "--avoid-penalty",
                        "420",
                        "--no-annotate",
                        "--trips",
                        str(trips_path),
                        "--warmup",
                        "0",
                        "--repeat",
                        "1",
                    ]
                )
            self.assertEqual(rc_soft, 0)
            self.assertEqual(
                self.sw_reqs[1]["body"]["avoid"],
                [{"id": "on-route", "point": [-90.245, 38.605], "radius": 40.0, "penalty": 420.0}],
            )

    def test_compare_matrix_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            trips_path = root / "trips.json"
            out_path = root / "matrix.json"
            md_path = root / "matrix.md"
            trips_path.write_text(
                json.dumps(
                    {
                        "t1": [[-90.250, 38.600], [-90.245, 38.605]],
                        "t2": [[-90.240, 38.610], [-90.235, 38.615]],
                        "t3": [[-90.230, 38.620], [-90.225, 38.625]],
                    }
                )
            )
            stdout_buf, stderr_buf = io.StringIO(), io.StringIO()
            with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = compare.main(
                    [
                        "--sidewinder",
                        self.sw_url,
                        "--valhalla",
                        self.vh_url,
                        "--osrm",
                        self.osrm_url,
                        "--graphhopper",
                        self.gh_url,
                        "--matrix",
                        "--matrix-durations",
                        "1800,900",
                        "--matrix-size",
                        "4",
                        "--trips",
                        str(trips_path),
                        "--mode",
                        "bike",
                        "--profile",
                        "safer",
                        "--warmup",
                        "0",
                        "--repeat",
                        "2",
                        "--markdown",
                        str(md_path),
                        "--out",
                        str(out_path),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertIn("skipping GraphHopper under --matrix", stderr_buf.getvalue())
            self.assertEqual(len(self.gh_reqs), 0)

            # 2 durations × 2 shapes (1x5 and 4x4) × 2 repeats = 8 requests per engine.
            self.assertEqual(len(self.sw_reqs), 8)
            self.assertEqual(len(self.vh_reqs), 8)
            self.assertEqual(len(self.osrm_reqs), 8)

            # Check Sidewinder 1x5 (`from`/`to`) and 4x4 (`origins`/`destinations`) payloads.
            self.assertIn("from", self.sw_reqs[0]["body"])
            self.assertEqual(len(self.sw_reqs[0]["body"]["to"]), 5)
            self.assertEqual(self.sw_reqs[0]["body"]["maxDuration"], 1800)
            self.assertEqual(len(self.sw_reqs[2]["body"]["origins"]), 4)
            self.assertEqual(len(self.sw_reqs[2]["body"]["destinations"]), 4)
            self.assertEqual(self.sw_reqs[2]["body"]["maxDuration"], 1800)
            self.assertEqual(self.sw_reqs[4]["body"]["maxDuration"], 900)
            self.assertEqual(self.sw_reqs[6]["body"]["maxDuration"], 900)

            # Check OSRM /table URLs for 1x5 and 4x4.
            self.assertTrue(self.osrm_reqs[0]["path"].startswith("/table/v1/bike/"))
            self.assertIn("sources=0&destinations=1;2;3;4;5&annotations=duration,distance", self.osrm_reqs[0]["path"])
            self.assertIn("sources=0;1;2;3&destinations=0;1;2;3&annotations=duration,distance", self.osrm_reqs[2]["path"])

            # Check Valhalla /sources_to_targets payloads.
            self.assertEqual(self.vh_reqs[0]["path"], "/sources_to_targets")
            self.assertEqual(len(self.vh_reqs[0]["body"]["sources"]), 1)
            self.assertEqual(len(self.vh_reqs[0]["body"]["targets"]), 5)
            self.assertEqual(self.vh_reqs[0]["body"]["costing"], "bicycle")
            self.assertEqual(len(self.vh_reqs[2]["body"]["sources"]), 4)
            self.assertEqual(len(self.vh_reqs[2]["body"]["targets"]), 4)

            rep = json.loads(out_path.read_text())
            self.assertEqual(rep["benchmark"], "matrix")
            self.assertEqual(rep["matrix_durations"], [1800, 900])
            for w_name in ("matrix 1x5 (1800s)", "matrix 4x4 (1800s)", "matrix 1x5 (900s)", "matrix 4x4 (900s)"):
                self.assertIn(w_name, rep["workloads"])
                for eng in ("sidewinder/safer", "valhalla", "osrm"):
                    self.assertEqual(rep["workloads"][w_name]["engines"][eng]["ok"], 2)
                    self.assertEqual(rep["workloads"][w_name]["engines"][eng]["failed"], 0)
            md = md_path.read_text()
            self.assertIn("Multi-Engine Matrix Comparison", md)
            self.assertIn("`matrix 4x4 (900s)`", md)

    def test_compare_isochrone_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            trips_path = root / "trips.json"
            out_path = root / "iso.json"
            md_path = root / "iso.md"
            trips_path.write_text(
                json.dumps(
                    {
                        "t1": [[-90.250, 38.600], [-90.245, 38.605]],
                        "t2": [[-90.240, 38.610], [-90.235, 38.615]],
                        "t3": [[-90.230, 38.620], [-90.225, 38.625]],
                    }
                )
            )
            stdout_buf, stderr_buf = io.StringIO(), io.StringIO()
            with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = compare.main(
                    [
                        "--sidewinder",
                        self.sw_url,
                        "--valhalla",
                        self.vh_url,
                        "--graphhopper",
                        self.gh_url,
                        "--osrm",
                        self.osrm_url,
                        "--isochrone",
                        "--direction",
                        "to",
                        "--trips",
                        str(trips_path),
                        "--mode",
                        "bike",
                        "--profile",
                        "safer",
                        "--warmup",
                        "0",
                        "--repeat",
                        "1",
                        "--markdown",
                        str(md_path),
                        "--out",
                        str(out_path),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertIn("skipping OSRM under --isochrone", stderr_buf.getvalue())
            self.assertEqual(len(self.osrm_reqs), 0)

            # 5 anchors × 1 repeat per engine.
            self.assertEqual(len(self.sw_reqs), 5)
            self.assertEqual(len(self.vh_reqs), 5)
            self.assertEqual(len(self.gh_reqs), 5)

            self.assertEqual(self.sw_reqs[0]["path"], "/v1/isochrone")
            self.assertEqual(self.sw_reqs[0]["body"]["direction"], "to")
            self.assertEqual(self.sw_reqs[0]["body"]["bands"], [300, 600, 1200])
            self.assertEqual(self.sw_reqs[0]["body"]["from"], [-90.25, 38.6])

            self.assertEqual(self.vh_reqs[0]["path"], "/isochrone")
            self.assertEqual(self.vh_reqs[0]["body"]["locations"], [{"lon": -90.25, "lat": 38.6}])
            self.assertEqual(self.vh_reqs[0]["body"]["costing"], "bicycle")
            self.assertEqual(self.vh_reqs[0]["body"]["contours"], [{"time": 5}, {"time": 10}, {"time": 20}])
            self.assertTrue(self.vh_reqs[0]["body"]["polygons"])
            self.assertTrue(self.vh_reqs[0]["body"]["reverse"])

            parsed_gh = urllib.parse.urlsplit(self.gh_reqs[0]["path"])
            self.assertEqual(parsed_gh.path, "/isochrone")
            qs = urllib.parse.parse_qs(parsed_gh.query)
            self.assertEqual(qs["point"], ["38.6,-90.25"])
            self.assertEqual(qs["profile"], ["bike"])
            self.assertEqual(qs["time_limit"], ["1200"])
            self.assertEqual(qs["buckets"], ["3"])
            self.assertEqual(qs["reverse_flow"], ["true"])

            rep = json.loads(out_path.read_text())
            self.assertEqual(rep["benchmark"], "isochrone")
            self.assertEqual(rep["direction"], "to")
            self.assertEqual(rep["bands"], [300, 600, 1200])
            for eng in ("sidewinder/safer", "valhalla", "graphhopper"):
                self.assertEqual(rep["engines"][eng]["anchors"], 5)
                self.assertEqual(rep["engines"][eng]["ok"], 5)
                self.assertEqual(rep["engines"][eng]["failed"], 0)
            md = md_path.read_text()
            self.assertIn("Multi-Engine Isochrone Comparison", md)
            self.assertIn("direction=to", md)


if __name__ == "__main__":
    unittest.main()
