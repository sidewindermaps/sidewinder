#!/usr/bin/env python3
"""Unit tests for Sidewinder's clean-room benchmark harness."""

from __future__ import annotations

import http.server
import io
import json
import socketserver
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any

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

    def test_classify_disk_footprint_and_prefix_guard(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            g = root / "region.swmap"
            g.write_bytes(b"a" * 1000)
            (root / "region.swmap.areas").write_bytes(b"b" * 200)
            (root / "region.swmap.hier").write_bytes(b"c" * 300)
            (root / "region.swmap.hier.dist").write_bytes(b"d" * 100)
            (root / "region.swmap.hier.0123456789abcdef").write_bytes(b"e" * 400)
            (root / "region.swmap.hier.0123456789abcdef.tt").write_bytes(b"f" * 500)
            (root / "region.swmap.transit").write_bytes(b"g" * 150)
            # Sibling files sharing prefix without a dot must be ignored.
            (root / "region.swmap2").write_bytes(b"x" * 9999)
            (root / "region.swmap_bak").write_bytes(b"y" * 9999)

            fp = _common.classify_disk_footprint(g)
            self.assertEqual(fp["total_bytes"], 2650)
            self.assertEqual(fp["components_bytes"]["graph_swmap"], 1000)
            self.assertEqual(fp["components_bytes"]["areas"], 200)
            self.assertEqual(fp["components_bytes"]["hierarchy"], 300)
            self.assertEqual(fp["components_bytes"]["distance"], 100)
            self.assertEqual(fp["components_bytes"]["weights"], 400)
            self.assertEqual(fp["components_bytes"]["turn_tables"], 500)
            self.assertEqual(fp["components_bytes"]["other"], 150)
            self.assertNotIn("region.swmap2", fp["files"])
            self.assertNotIn("region.swmap_bak", fp["files"])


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


class PerfLogicAndMarkdownTest(unittest.TestCase):
    def test_warmup_zero_does_not_run_extra_pass(self) -> None:
        trips = [("t1", [[-90.25, 38.60], [-90.24, 38.61]], 1400.0)]
        stub = _StubClient(
            [
                ({"meta": {"work": 100}}, 2.0),
                ({"meta": {"work": 100}}, 1.0),
            ]
        )
        res = perf.benchmark_route_workload(stub, trips, {"mode": "bike", "profile": "safer"}, warmup=0, repeat=2)
        self.assertEqual(len(stub.calls), 2)
        self.assertEqual(res["ok"], 2)
        self.assertEqual(res["failed"], 0)
        self.assertEqual(res["first_pass_failed"], 0)
        self.assertAlmostEqual(res["first_pass"]["p50_ms"], 2.0)
        self.assertAlmostEqual(res["warm"]["p50_ms"], 1.5)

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

    def test_render_markdown_other_sidecars_and_failures(self) -> None:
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
                    "warm": {"count": 10, "p50_ms": 0.6, "p95_ms": 0.9, "p99_ms": 1.0, "p50_work": 120},
                    "buckets": {
                        "short": {
                            "trips": 2,
                            "ok": 10,
                            "failed": 0,
                            "first_pass": {"count": 2, "p50_ms": 1.2},
                            "warm": {"count": 10, "p50_ms": 0.6, "p95_ms": 0.9, "p99_ms": 1.0, "p50_work": 120},
                        }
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
        md = perf.render_markdown(sample)
        self.assertIn("Sidewinder 3.4.0 Benchmark Report", md)
        self.assertIn("Other sidecars", md)
        self.assertIn("`bike/safer`", md)
        self.assertIn("5 failed", md)
        self.assertNotIn("| `walk/chill` *(⚠ 5 failed, 1 first-pass failed)* | All | 1 | 0.00 ms", md)
        self.assertIn("| `walk/chill` *(⚠ 5 failed, 1 first-pass failed)* | All | 1 | — | — | — | — | — |", md)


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
                _ = self._read_body()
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
                        # Close socket immediately without sending a response to trigger RemoteDisconnected.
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
        # All four requests (including chunked and drained 400) reused one TCP socket.
        self.assertEqual(len(self.peer_ports), 1)

    def test_reconnect_on_eof_and_close_on_unexpected_error(self) -> None:
        base = f"http://127.0.0.1:{self.port}"
        with _common.KeepAliveClient(base, timeout=5.0) as client:
            b1, _ = client.get_json("/ok")
            self.assertTrue(b1["ok"])
            b2, _ = client.get_json("/drop-once")
            self.assertTrue(b2["recovered"])
            # Unexpected IncompleteRead must close _conn before re-raising so next call works.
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
            self.assertIsNone(eng["protected_pct"])
            self.assertEqual(self.request_counts.get("/v1/annotate", 0), 0)


if __name__ == "__main__":
    unittest.main()
