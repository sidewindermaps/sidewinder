#!/usr/bin/env python3
"""Unit tests for Sidewinder's clean-room benchmark harness."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import _common
import compare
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

    def test_parse_peak_rss_mb(self) -> None:
        mac_stderr = "  123456789  maximum resident set size\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(mac_stderr) or 0.0, 123456789 / (1024 * 1024), places=4)
        linux_stderr = "\tMaximum resident set size (kbytes): 524288\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(linux_stderr) or 0.0, 512.0, places=4)
        fallback_stderr = "graph: built in 1.2s; peak memory 412 MB\n"
        self.assertAlmostEqual(_common.parse_peak_rss_mb(fallback_stderr) or 0.0, 412.0, places=4)

    def test_classify_disk_footprint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            g = root / "region.swmap"
            g.write_bytes(b"a" * 1000)
            (root / "region.swmap.areas").write_bytes(b"b" * 200)
            (root / "region.swmap.hier").write_bytes(b"c" * 300)
            (root / "region.swmap.hier.dist").write_bytes(b"d" * 100)
            (root / "region.swmap.hier.0123456789abcdef").write_bytes(b"e" * 400)
            (root / "region.swmap.hier.0123456789abcdef.tt").write_bytes(b"f" * 500)
            fp = _common.classify_disk_footprint(g)
            self.assertEqual(fp["total_bytes"], 2500)
            self.assertEqual(fp["components_bytes"]["graph_swmap"], 1000)
            self.assertEqual(fp["components_bytes"]["areas"], 200)
            self.assertEqual(fp["components_bytes"]["hierarchy"], 300)
            self.assertEqual(fp["components_bytes"]["distance"], 100)
            self.assertEqual(fp["components_bytes"]["weights"], 400)
            self.assertEqual(fp["components_bytes"]["turn_tables"], 500)


class QualityAndCompareTest(unittest.TestCase):
    def test_decode_polyline(self) -> None:
        # Standard Google polyline example: (38.5, -120.2), (40.7, -120.95), (43.252, -126.453)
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
            },
        }
        m = quality.summarize_route(route)
        self.assertEqual(m["busy_m"], 120.0)
        self.assertEqual(m["protected_or_path_m"], 450.0)
        self.assertEqual(m["lit_crossings"], 2)
        self.assertEqual(m["unlit_crossings"], 1)
        self.assertEqual(m["turns"], 4)


class PerfMarkdownTest(unittest.TestCase):
    def test_render_markdown(self) -> None:
        sample = {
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
                "total_mb": 850.0,
                "components_mb": {
                    "graph_swmap": 450.0,
                    "areas": 12.0,
                    "hierarchy": 53.0,
                    "distance": 14.0,
                    "weights": 140.0,
                    "turn_tables": 181.0,
                },
            },
            "server": {"startup_s": 0.4, "warm_rss_mb": 720.0},
            "routes": {
                "bike/safer": {
                    "trips": 2,
                    "ok": 10,
                    "failed": 0,
                    "first_pass": {"p50_ms": 1.2},
                    "warm": {"p50_ms": 0.6, "p95_ms": 0.9, "p99_ms": 1.0, "p50_work": 120},
                    "buckets": {
                        "short": {
                            "trips": 2,
                            "first_pass": {"p50_ms": 1.2},
                            "warm": {"p50_ms": 0.6, "p95_ms": 0.9, "p99_ms": 1.0, "p50_work": 120},
                        }
                    },
                }
            },
            "workloads_34": {
                "compare (bike direct vs safer)": {
                    "cases": 2,
                    "ok": 10,
                    "failed": 0,
                    "first_pass": {"p50_ms": 2.0},
                    "warm": {"p50_ms": 1.4, "p95_ms": 1.8, "p99_ms": 1.9, "p50_work": 250},
                }
            },
        }
        md = perf.render_markdown(sample)
        self.assertIn("Sidewinder 3.4.0 Benchmark Report", md)
        self.assertIn("`bike/safer`", md)
        self.assertIn("`compare (bike direct vs safer)`", md)
        self.assertIn("Turn-Table CCH (`.tt`)", md)


if __name__ == "__main__":
    unittest.main()
