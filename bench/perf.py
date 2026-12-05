#!/usr/bin/env python3
"""Clean-room build, memory, and HTTP query latency benchmark for Sidewinder.

Standard library only. Builds a temporary map from a PBF extract, computes
areas and contraction hierarchy, starts `sidewinder serve`, measures warm RSS
and p50/p95/p99 HTTP latency over `trips.json`, and prints a summary table
(plus optional JSON report via `--out`).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path


def pick_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def run_step(cmd: list[str]) -> float:
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    dt = time.perf_counter() - t0
    if proc.returncode != 0:
        sys.stderr.write(f"command failed ({proc.returncode}): {' '.join(cmd)}\n")
        sys.stderr.write(proc.stderr)
        sys.exit(proc.returncode)
    return dt


def rss_mb(pid: int) -> float | None:
    proc = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    if proc.returncode != 0:
        return None
    try:
        return int(proc.stdout.strip()) / 1024.0
    except ValueError:
        return None


def http_json(url: str, payload: dict | None = None) -> tuple[dict, float]:
    data = json.dumps(payload).encode() if payload is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers)
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=30) as resp:
        body = json.loads(resp.read().decode())
    return body, (time.perf_counter() - t0) * 1000.0


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return s[idx]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bin", default="target/release/sidewinder", help="Path to sidewinder binary")
    ap.add_argument("--pbf", required=True, help="Input .osm.pbf extract")
    ap.add_argument("--dem", help="Optional Copernicus DEM directory")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--repeat", type=int, default=5, help="Timed HTTP runs per trip per profile")
    ap.add_argument("--profiles", default="bike:safer,bike:direct,walk:chill", help="Comma-separated mode:profile list")
    ap.add_argument("--out", help="Optional path to write JSON benchmark report")
    ap.add_argument("--keep-work", action="store_true", help="Keep temporary build artifacts")
    args = ap.parse_args()

    bin_path = shutil.which(args.bin) or str(Path(args.bin).resolve())
    if not Path(bin_path).is_file():
        sys.stderr.write(f"error: sidewinder binary not found at {args.bin}; run `cargo build --release` first\n")
        return 1

    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    work = Path(tempfile.mkdtemp(prefix="sidewinder-perf-"))
    server = None
    try:
        map_path = work / "region.swmap"
        build_cmd = [bin_path, "build", "--pbf", args.pbf, "--region", "bench", "--out", str(map_path)]
        if args.dem:
            build_cmd.extend(["--dem", args.dem])

        print(f"==> Building map from {args.pbf} ...")
        t_build = run_step(build_cmd)
        t_areas = run_step([bin_path, "areas", "--graph", str(map_path), "--pbf", args.pbf])
        t_hier = run_step([
            bin_path, "hierarchy", "--graph", str(map_path),
            "--customize", "safer,direct,explore,walk-direct",
        ])

        file_sizes = {p.name: p.stat().st_size for p in sorted(work.glob("region.swmap*"))}
        total_mb = sum(file_sizes.values()) / 1e6

        port = pick_port()
        env = dict(os.environ)
        env.pop("SIDEWINDER_API_KEYS", None)
        t_start = time.perf_counter()
        server = subprocess.Popen(
            [bin_path, "serve", "--graph", str(map_path), "--host", "127.0.0.1", "--port", str(port)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        base = f"http://127.0.0.1:{port}"
        for _ in range(100):
            try:
                health, _ = http_json(f"{base}/v1/health")
                if health.get("ok"):
                    break
            except Exception:
                time.sleep(0.05)
        else:
            sys.stderr.write("error: server failed to become ready\n")
            return 1
        t_ready = time.perf_counter() - t_start

        profile_specs = [tuple(p.split(":", 1)) for p in args.profiles.split(",") if ":" in p]
        results = {}
        print(f"\nBuild: {t_build:.2f}s | Areas: {t_areas:.2f}s | Hierarchy: {t_hier:.2f}s | Ready: {t_ready:.2f}s | Disk: {total_mb:.2f} MB")
        print(f"\n{'Profile':<16} {'OK':>5} {'p50 ms':>9} {'p95 ms':>9} {'p99 ms':>9} {'mean ms':>9} {'p50 work':>10}")
        print("-" * 74)

        for mode, profile in profile_specs:
            # Warmup pass
            for pts in trips.values():
                try:
                    http_json(f"{base}/v1/route", {"waypoints": pts, "mode": mode, "profile": profile})
                except urllib.error.HTTPError:
                    pass

            latencies: list[float] = []
            works: list[int] = []
            ok = 0
            failed = 0
            for _ in range(max(1, args.repeat)):
                for pts in trips.values():
                    try:
                        body, ms = http_json(f"{base}/v1/route", {"waypoints": pts, "mode": mode, "profile": profile})
                        latencies.append(ms)
                        works.append(int(body.get("meta", {}).get("work", 0)))
                        ok += 1
                    except urllib.error.HTTPError:
                        failed += 1

            p50 = percentile(latencies, 0.50)
            p95 = percentile(latencies, 0.95)
            p99 = percentile(latencies, 0.99)
            mean = statistics.fmean(latencies) if latencies else 0.0
            med_work = int(statistics.median(works)) if works else 0
            key = f"{mode}/{profile}"
            results[key] = {
                "ok": ok,
                "failed": failed,
                "p50_ms": round(p50, 3),
                "p95_ms": round(p95, 3),
                "p99_ms": round(p99, 3),
                "mean_ms": round(mean, 3),
                "p50_settled": med_work,
            }
            print(f"{key:<16} {ok:>5} {p50:>9.2f} {p95:>9.2f} {p99:>9.2f} {mean:>9.2f} {med_work:>10,}")

        warm_rss = rss_mb(server.pid)
        if warm_rss is not None:
            print(f"\nWarm server RSS: {warm_rss:.1f} MB")

        report = {
            "pbf": args.pbf,
            "trips": len(trips),
            "repeat": args.repeat,
            "build_s": round(t_build, 3),
            "areas_s": round(t_areas, 3),
            "hierarchy_s": round(t_hier, 3),
            "startup_s": round(t_ready, 3),
            "disk_bytes": file_sizes,
            "warm_rss_mb": round(warm_rss, 1) if warm_rss is not None else None,
            "profiles": results,
        }
        if args.out:
            Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
            print(f"Wrote report to {args.out}")
        return 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        if not args.keep_work:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
