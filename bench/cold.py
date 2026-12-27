#!/usr/bin/env python3
"""Clean-room cold-disk, hot-prefix-warmed, and warm HTTP latency benchmark.

Standard library only. Measures how an existing `.swmap` graph and its
`SWTTCH02`/`SWTTCH03` sidecars behave under three page-cache states:

  - `cold`:       fresh `sidewinder serve` process right after dropping OS page
                  caches (requires `--drop-caches` on Linux/macOS; otherwise
                  runs a fresh process without flushing OS caches and notes
                  that OS caches were not dropped).
  - `hot-warmed`: after running `sidewinder pin --warm --no-lock --once` to
                  fault contiguous `SWTTCH02`/`SWTTCH03` hot prefixes into OS
                  page cache (while leaving `.swmap` and cold tails on disk).
  - `warm`:       repeated keep-alive passes after warmup on the running server.

Records `sidewinder pin --warm --no-lock --once` wall time and warmed bytes,
Linux `/proc/<pid>/io` `read_bytes` deltas when available, server RSS, and
per-profile HTTP + server-side `meta.ms` latencies.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

from _common import (
    HttpError,
    KeepAliveClient,
    classify_disk_footprint,
    collect_engine_metadata,
    collect_machine_metadata,
    haversine_m,
    parse_pin_warm_output,
    pick_port,
    process_io_bytes,
    process_rss_mb,
    run_timed_with_rss,
    summarize_latencies,
    utc_now_iso,
)


def drop_os_caches() -> bool:
    """Attempt to drop OS page caches cleanly. Returns True on success."""
    system = platform.system()
    subprocess.run(["sync"], check=False)
    if system == "Linux":
        drop_path = Path("/proc/sys/vm/drop_caches")
        try:
            drop_path.write_text("3\n")
            return True
        except PermissionError:
            proc = subprocess.run(
                ["sudo", "-n", "tee", "/proc/sys/vm/drop_caches"],
                input="3\n",
                text=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            if proc.returncode == 0:
                return True
            sys.stderr.write(
                "warn: could not write /proc/sys/vm/drop_caches (run as root or with passwordless sudo)\n"
            )
            return False
    if system == "Darwin":
        proc = subprocess.run(["sudo", "-n", "purge"], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        if proc.returncode == 0:
            return True
        sys.stderr.write("warn: could not run `sudo -n purge` on macOS; OS page caches not flushed\n")
        return False
    sys.stderr.write(f"warn: --drop-caches is unsupported on {system}\n")
    return False


def _start_server(
    bin_path: str,
    graph_path: Path,
    *,
    lazy_weights: bool,
    workers: int | None,
) -> tuple[subprocess.Popen[bytes], str, float]:
    port = pick_port()
    env = dict(os.environ)
    env.pop("SIDEWINDER_API_KEYS", None)
    cmd = [bin_path, "serve", "--graph", str(graph_path), "--host", "127.0.0.1", "--port", str(port)]
    if lazy_weights:
        cmd.append("--lazy-weights")
    if workers is not None:
        cmd.extend(["--workers", str(workers)])
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    base = f"http://127.0.0.1:{port}"
    with KeepAliveClient(base, timeout=60.0) as client:
        for _ in range(400):
            try:
                h, _ = client.get_json("/v1/health")
                if h.get("ok"):
                    return proc, base, time.perf_counter() - t0
            except Exception:
                client.close()
                time.sleep(0.05)
    proc.terminate()
    raise RuntimeError("sidewinder serve failed to become ready")


def _stop_server(proc: subprocess.Popen[bytes]) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def _run_pass(
    base: str,
    pid: int,
    trips: list[tuple[str, list[list[float]], float]],
    mode: str,
    profile: str,
    slim: bool,
    repeat: int,
) -> dict[str, Any]:
    payload_base: dict[str, Any] = {"mode": mode, "profile": profile}
    if slim:
        payload_base.update(
            {"geometry": "polyline", "classes": False, "infra": False, "crossings": False, "summary": False}
        )
    io_before = process_io_bytes(pid)
    lat_ms: list[float] = []
    eng_ms: list[float] = []
    works: list[int] = []
    failed = 0
    with KeepAliveClient(base, timeout=120.0) as client:
        for _ in range(max(1, repeat)):
            for name, pts, _d in trips:
                try:
                    body, ms = client.post_json("/v1/route", {"waypoints": pts, **payload_base})
                    meta = body.get("meta") or {}
                    lat_ms.append(ms)
                    works.append(int(meta.get("work", 0)))
                    if isinstance(meta.get("ms"), (int, float)):
                        eng_ms.append(float(meta["ms"]))
                except HttpError as exc:
                    failed += 1
                    sys.stderr.write(f"warn: {mode}/{profile} {name}: {exc}\n")
    io_after = process_io_bytes(pid)
    read_bytes_delta: int | None = None
    if io_before and io_after and "read_bytes" in io_before and "read_bytes" in io_after:
        read_bytes_delta = max(0, io_after["read_bytes"] - io_before["read_bytes"])
    rss = process_rss_mb(pid)
    return {
        "trips": len(trips),
        "ok": len(lat_ms),
        "failed": failed,
        "stats": summarize_latencies(lat_ms, works, eng_ms or None),
        "read_bytes": read_bytes_delta,
        "rss_mb": round(rss, 1) if rss is not None else None,
    }


def render_cold_markdown(report: dict[str, Any]) -> str:
    eng = report.get("engine") or {}
    lines: list[str] = [
        f"## Cold-Disk & Hot-Prefix Benchmark (Sidewinder `{eng.get('version', 'unknown')}`)",
        "",
        f"- **Graph:** `{report.get('graph')}` (`{report.get('trips_count')}` trips, "
        f"min `{report.get('min_km')}` km, max `{report.get('max_km')}` km)",
        f"- **OS caches flushed:** `{report.get('caches_dropped')}`",
    ]
    pin = report.get("pin_warm")
    if isinstance(pin, dict):
        wb_mb = pin.get("warm_bytes", 0) / 1e6
        hb_mb = pin.get("tt_hot_bytes", 0) / 1e6
        lines.append(
            f"- **`sidewinder pin --warm --no-lock --once`:** `{pin.get('seconds', 0.0):.3f} s` "
            f"(`{wb_mb:.2f} MB` total warmed, `{hb_mb:.2f} MB` `.tt` hot prefixes, `{pin.get('formats', 'unknown')}`)"
        )
    lines.append("")
    lines.append("| Profile | Cold p50 (p95) | Hot-Warmed p50 (p95) | Warm p50 (p95) | Cold/Warm | Cold Disk Read |")
    lines.append("|---|---:|---:|---:|---:|---:|")

    for label, entry in (report.get("profiles") or {}).items():
        def _cell(key: str) -> str:
            d = entry.get(key)
            if not d or d["stats"].get("count", 0) == 0:
                return "—"
            s = d["stats"]
            return f"**{s['p50_ms']:.2f}** ({s['p95_ms']:.2f}) ms"

        c_d = entry.get("cold")
        w_d = entry.get("warm")
        ratio = "—"
        if c_d and w_d and c_d["stats"].get("p50_ms", 0.0) > 0 and w_d["stats"].get("p50_ms", 0.0) > 0:
            ratio = f"{c_d['stats']['p50_ms'] / w_d['stats']['p50_ms']:.1f}×"
        read_str = "—"
        if c_d and c_d.get("read_bytes") is not None:
            read_str = f"{c_d['read_bytes'] / (1024 * 1024):.1f} MiB"
        lines.append(
            f"| `{label}` | {_cell('cold')} | {_cell('hot_warmed')} | {_cell('warm')} | {ratio} | {read_str} |"
        )
    lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default="target/release/sidewinder", help="Path to sidewinder binary")
    ap.add_argument("--graph", required=True, help="Existing .swmap graph with companion sidecars")
    ap.add_argument("--trips", default="bench/trips-missouri.json", help="Trips JSON file")
    ap.add_argument("--profiles", default="bike:safer,bike:direct,car:fastest", help="Comma-separated mode:profile list")
    ap.add_argument("--min-km", type=float, default=0.0, help="Filter to trips with straight-line distance >= min-km")
    ap.add_argument("--max-km", type=float, default=1e9, help="Filter to trips with straight-line distance <= max-km")
    ap.add_argument("--slim", action="store_true", help="Request slim polyline+steps responses")
    ap.add_argument("--lazy-weights", action="store_true", help="Pass --lazy-weights to sidewinder serve")
    ap.add_argument("--workers", type=int, help="Optional worker thread count for sidewinder serve")
    ap.add_argument("--warm-repeat", type=int, default=5, help="Timed passes for the warm stage")
    ap.add_argument(
        "--drop-caches",
        action="store_true",
        help="Explicitly flush OS page caches before `cold` and `hot-warmed` stages (requires root / sudo)",
    )
    ap.add_argument("--out", help="Optional JSON output path")
    ap.add_argument("--markdown", help="Optional Markdown output path")
    args = ap.parse_args(argv)

    bin_path = shutil.which(args.bin) or str(Path(args.bin).resolve())
    graph_path = Path(args.graph).resolve()
    if not Path(bin_path).is_file():
        sys.stderr.write(f"error: sidewinder binary not found at {args.bin}\n")
        return 1
    if not graph_path.is_file():
        sys.stderr.write(f"error: graph not found: {graph_path}\n")
        return 1

    raw_trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    trips: list[tuple[str, list[list[float]], float]] = []
    for name, pts in raw_trips.items():
        if not isinstance(pts, list) or len(pts) < 2:
            continue
        km = haversine_m(pts[0], pts[-1]) / 1000.0
        if args.min_km <= km <= args.max_km:
            trips.append((name, pts, km * 1000.0))
    if not trips:
        sys.stderr.write("error: no trips matched the distance filter\n")
        return 1

    profile_specs = [tuple(p.split(":", 1)) for p in args.profiles.split(",") if ":" in p]
    profiles_out: dict[str, dict[str, Any]] = {f"{m}/{p}": {} for m, p in profile_specs}
    caches_dropped = False

    # Stage 1: Cold pass (fresh server per profile so profiles don't warm shared .swmap/.hier pages)
    print("==> [1/3] Running cold pass ...")
    for mode, prof in profile_specs:
        if args.drop_caches:
            caches_dropped = drop_os_caches() or caches_dropped
        proc, base, startup_s = _start_server(bin_path, graph_path, lazy_weights=args.lazy_weights, workers=args.workers)
        try:
            res = _run_pass(base, proc.pid, trips, mode, prof, args.slim, repeat=1)
            res["startup_s"] = round(startup_s, 3)
            profiles_out[f"{mode}/{prof}"]["cold"] = res
        finally:
            _stop_server(proc)

    # Stage 2: Hot-prefix warmed via `sidewinder pin --warm --no-lock --once`
    print("==> [2/3] Running pin --warm --no-lock --once + hot-warmed pass ...")
    if args.drop_caches:
        drop_os_caches()
    t_pin, rss_pin, pin_out, pin_err = run_timed_with_rss(
        [bin_path, "pin", "--graph", str(graph_path), "--warm", "--no-lock", "--once"]
    )
    pin_info = parse_pin_warm_output(pin_out, pin_err)
    pin_info["seconds"] = round(t_pin, 4)
    pin_info["peak_rss_mb"] = rss_pin

    for mode, prof in profile_specs:
        if args.drop_caches:
            drop_os_caches()
            subprocess.run(
                [bin_path, "pin", "--graph", str(graph_path), "--warm", "--no-lock", "--once"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=True,
            )
        proc, base, startup_s = _start_server(bin_path, graph_path, lazy_weights=args.lazy_weights, workers=args.workers)
        try:
            res = _run_pass(base, proc.pid, trips, mode, prof, args.slim, repeat=1)
            res["startup_s"] = round(startup_s, 3)
            profiles_out[f"{mode}/{prof}"]["hot_warmed"] = res
        finally:
            _stop_server(proc)

    # Stage 3: Fully warm keep-alive passes
    print("==> [3/3] Running warm passes ...")
    proc, base, startup_s = _start_server(bin_path, graph_path, lazy_weights=args.lazy_weights, workers=args.workers)
    try:
        for mode, prof in profile_specs:
            # 1 warmup pass
            _run_pass(base, proc.pid, trips, mode, prof, args.slim, repeat=1)
            res = _run_pass(base, proc.pid, trips, mode, prof, args.slim, repeat=args.warm_repeat)
            res["startup_s"] = round(startup_s, 3)
            profiles_out[f"{mode}/{prof}"]["warm"] = res
    finally:
        _stop_server(proc)

    report: dict[str, Any] = {
        "timestamp_utc": utc_now_iso(),
        "machine": collect_machine_metadata(),
        "engine": collect_engine_metadata(bin_path),
        "graph": graph_path.name,
        "disk": classify_disk_footprint(graph_path),
        "trips_file": str(args.trips),
        "trips_count": len(trips),
        "min_km": args.min_km,
        "max_km": args.max_km if args.max_km < 1e8 else None,
        "slim": args.slim,
        "caches_dropped": caches_dropped,
        "pin_warm": pin_info,
        "profiles": profiles_out,
    }

    md = render_cold_markdown(report)
    print("\n" + md)
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
        print(f"Wrote JSON report to {args.out}")
    if args.markdown:
        Path(args.markdown).write_text(md)
        print(f"Wrote Markdown report to {args.markdown}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
