#!/usr/bin/env python3
"""Clean-room build, memory, and HTTP benchmark suite for Sidewinder.

Standard library only. Supports either building a fresh graph stack from any
OpenStreetMap `.osm.pbf` extract (`SWMAP005` + `--no-down` + `SWTTCH02`
Turn-Table CCH + `SWDIST01` by default) or serving an existing `.swmap`.

Measures:
  - Exact machine, engine version/commit, and dataset SHA-256 / OSM timestamp
  - Build wall time, per-stage peak RSS, and component disk footprint
  - Server startup time and warm serving RSS
  - First-pass (post-start) and warm HTTP/1.1 keep-alive latencies (p50/p95/p99)
    across distance buckets (`short`, `medium`, `long`), both default rich and
    slim (`polyline` + `steps`) responses
  - Built-in profiles (`bike/safer`, `bike/direct`, `car/fastest`, `walk/chill`)
    and custom per-request profiles (`preferences` / `modifiers`)
  - 3.4.0 workloads: native alternatives, 1×N and rectangular N×M matrices,
    forward & reverse isochrones, `/v1/compare`, `/v1/tradeoffs`, and
    `/v1/annotate` (plain, `audit`, and `audit` + `repair`)
  - JSON artifact (`--out`) and GitHub-flavored Markdown tables (`--markdown`
    or `--render-md`)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

from _common import (
    HttpError,
    KeepAliveClient,
    classify_disk_footprint,
    collect_dataset_metadata,
    collect_engine_metadata,
    collect_machine_metadata,
    distance_bucket,
    haversine_m,
    pick_port,
    process_rss_mb,
    run_timed_with_rss,
    summarize_latencies,
    utc_now_iso,
)

BUCKET_ORDER = ("short", "medium", "long")
BUCKET_LABELS = {
    "short": "Short (<15 km)",
    "medium": "Medium (15-150 km)",
    "long": "Long (>=150 km)",
}


def parse_graph_info(info_stdout: str) -> dict[str, Any]:
    out: dict[str, Any] = {}
    m = re.search(
        r"(\d+)\s+junctions,\s+(\d+)\s+stretches,\s+(\d+)\s+line points,\s+(\d+)\s+ways\s+\(format v(\d+)\)",
        info_stdout,
    )
    if m:
        out["junctions"] = int(m.group(1))
        out["stretches"] = int(m.group(2))
        out["line_points"] = int(m.group(3))
        out["ways"] = int(m.group(4))
        out["format"] = int(m.group(5))
    m_id = re.search(r"graph_id:\s*([0-9a-f]+)", info_stdout)
    if m_id:
        out["graph_id"] = m_id.group(1)
    return out


def select_urban_cluster(trips: dict[str, list[list[float]]], max_radius_m: float = 20_000.0) -> list[list[float]]:
    """Pick a cluster of unique urban coordinates suitable for matrix and isochrone tests."""
    # Prefer endpoints from short trips (<15 km) near the first short trip's start.
    short_pts: list[list[float]] = []
    all_pts: list[list[float]] = []
    for pts in trips.values():
        if len(pts) < 2:
            continue
        all_pts.extend(pts)
        if haversine_m(pts[0], pts[-1]) < 15_000.0:
            short_pts.extend(pts)
    pool = short_pts or all_pts
    if not pool:
        return []

    anchor = pool[0]
    unique: list[list[float]] = []
    seen: set[tuple[int, int]] = set()
    for pt in pool:
        if haversine_m(anchor, pt) > max_radius_m:
            continue
        key = (round(pt[0] * 100_000), round(pt[1] * 100_000))
        if key not in seen:
            seen.add(key)
            unique.append([float(pt[0]), float(pt[1])])
    return unique


def benchmark_route_workload(
    client: KeepAliveClient,
    trips: list[tuple[str, list[list[float]], float]],
    base_payload: dict[str, Any],
    *,
    warmup: int,
    repeat: int,
) -> dict[str, Any]:
    """Measure first-pass (post-start) and warm latencies by distance bucket."""
    cold_all: list[float] = []
    cold_works: list[int] = []
    cold_by_bucket: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
    warm_all: list[float] = []
    warm_works: list[int] = []
    warm_by_bucket: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
    warm_works_by_bucket: dict[str, list[int]] = {b: [] for b in BUCKET_ORDER}
    first_pass_failed = 0
    failed = 0
    failed_by_bucket: dict[str, int] = {b: 0 for b in BUCKET_ORDER}

    if warmup > 0:
        # Warmup pass 0 serves as the first-pass measurement.
        for name, pts, dist_m in trips:
            try:
                body, ms = client.post_json("/v1/route", {"waypoints": pts, **base_payload})
                cold_all.append(ms)
                cold_works.append(int(body.get("meta", {}).get("work", 0)))
                cold_by_bucket[distance_bucket(dist_m)].append(ms)
            except HttpError as exc:
                first_pass_failed += 1
                sys.stderr.write(f"warn: /v1/route (warmup) {name}: {exc}\n")

        for _ in range(warmup - 1):
            for name, pts, _dist_m in trips:
                try:
                    client.post_json("/v1/route", {"waypoints": pts, **base_payload})
                except HttpError as exc:
                    sys.stderr.write(f"warn: /v1/route (warmup) {name}: {exc}\n")

    ok = 0
    for pass_idx in range(max(1, repeat)):
        for name, pts, dist_m in trips:
            b = distance_bucket(dist_m)
            try:
                body, ms = client.post_json("/v1/route", {"waypoints": pts, **base_payload})
                w = int(body.get("meta", {}).get("work", 0))
                if warmup == 0 and pass_idx == 0:
                    cold_all.append(ms)
                    cold_works.append(w)
                    cold_by_bucket[b].append(ms)
                warm_all.append(ms)
                warm_works.append(w)
                warm_by_bucket[b].append(ms)
                warm_works_by_bucket[b].append(w)
                ok += 1
            except HttpError as exc:
                if warmup == 0 and pass_idx == 0:
                    first_pass_failed += 1
                failed += 1
                failed_by_bucket[b] += 1
                sys.stderr.write(f"warn: /v1/route {name}: {exc}\n")

    buckets_out: dict[str, Any] = {}
    for b in BUCKET_ORDER:
        n_trips = sum(1 for _, _, d in trips if distance_bucket(d) == b)
        if n_trips > 0 and (warm_by_bucket[b] or failed_by_bucket[b] > 0):
            buckets_out[b] = {
                "trips": n_trips,
                "ok": len(warm_by_bucket[b]),
                "failed": failed_by_bucket[b],
                "first_pass": summarize_latencies(cold_by_bucket[b]),
                "warm": summarize_latencies(warm_by_bucket[b], warm_works_by_bucket[b]),
            }

    return {
        "trips": len(trips),
        "ok": ok,
        "failed": failed,
        "first_pass_failed": first_pass_failed,
        "first_pass": summarize_latencies(cold_all, cold_works),
        "warm": summarize_latencies(warm_all, warm_works),
        "buckets": buckets_out,
    }


def benchmark_endpoint_batch(
    client: KeepAliveClient,
    endpoint: str,
    payloads: list[dict[str, Any]],
    *,
    warmup: int,
    repeat: int,
) -> dict[str, Any]:
    if not payloads:
        return {
            "cases": 0,
            "ok": 0,
            "failed": 0,
            "first_pass_failed": 0,
            "first_pass": summarize_latencies([]),
            "warm": summarize_latencies([]),
        }

    cold_ms: list[float] = []
    cold_w: list[int] = []
    warm_ms: list[float] = []
    warm_w: list[int] = []
    ok = 0
    failed = 0
    first_pass_failed = 0

    if warmup > 0:
        for idx, p in enumerate(payloads):
            try:
                body, ms = client.post_json(endpoint, p)
                cold_ms.append(ms)
                cold_w.append(int(body.get("meta", {}).get("work", 0)))
            except HttpError as exc:
                first_pass_failed += 1
                sys.stderr.write(f"warn: {endpoint} (warmup) case {idx}: {exc}\n")

        for _ in range(warmup - 1):
            for idx, p in enumerate(payloads):
                try:
                    client.post_json(endpoint, p)
                except HttpError as exc:
                    sys.stderr.write(f"warn: {endpoint} (warmup) case {idx}: {exc}\n")

    for pass_idx in range(max(1, repeat)):
        for idx, p in enumerate(payloads):
            try:
                body, ms = client.post_json(endpoint, p)
                w = int(body.get("meta", {}).get("work", 0))
                if warmup == 0 and pass_idx == 0:
                    cold_ms.append(ms)
                    cold_w.append(w)
                warm_ms.append(ms)
                warm_w.append(w)
                ok += 1
            except HttpError as exc:
                if warmup == 0 and pass_idx == 0:
                    first_pass_failed += 1
                failed += 1
                sys.stderr.write(f"warn: {endpoint} case {idx}: {exc}\n")

    return {
        "cases": len(payloads),
        "ok": ok,
        "failed": failed,
        "first_pass_failed": first_pass_failed,
        "first_pass": summarize_latencies(cold_ms, cold_w),
        "warm": summarize_latencies(warm_ms, warm_w),
    }


def render_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    eng = report.get("engine", {})
    mach = report.get("machine", {})
    ds = report.get("dataset", {})
    gi = report.get("graph_info", {})
    cfg = report.get("build_config", {})

    ver = eng.get("version", "unknown")
    commit = eng.get("git_commit")
    ver_str = f"`{ver}`" + (f" (`{commit}`)" if commit else "")

    lines.append(f"## Sidewinder {ver} Benchmark Report")
    lines.append("")
    lines.append(f"- **Date (UTC):** `{report.get('timestamp_utc', 'unknown')}`")
    lines.append(f"- **Engine:** Sidewinder {ver_str}")
    cores = mach.get("logical_cores", "?")
    phys = mach.get("physical_cores")
    core_str = f"{cores} logical" + (f" / {phys} physical" if phys else "")
    ram = f"{mach['ram_gib']} GiB RAM" if mach.get("ram_gib") else "unknown RAM"
    lines.append(
        f"- **Machine:** {mach.get('cpu_model', 'unknown')} ({core_str}, {ram}), "
        f"{mach.get('os', 'unknown')} (`{mach.get('arch', 'unknown')}`)"
    )
    ds_bits = [f"`{ds.get('filename', 'unknown')}`"]
    if ds.get("size_mb") is not None:
        ds_bits.append(f"{ds['size_mb']:.2f} MB")
    if ds.get("sha256"):
        ds_bits.append(f"SHA-256 `{ds['sha256'][:12]}...`")
    if ds.get("osm_as_of"):
        ds_bits.append(f"OSM `{ds['osm_as_of']}`")
    if gi.get("junctions"):
        ds_bits.append(f"{gi['junctions']:,} junctions, {gi['stretches']:,} stretches (v{gi.get('format', '?')})")
    lines.append(f"- **Dataset:** {', '.join(ds_bits)}")
    if cfg:
        lines.append(
            f"- **Configuration:** format `v{cfg.get('format')}`, "
            f"`--no-down={cfg.get('no_down')}`, "
            f"`--tt-format {cfg.get('tt_format')}` (`hot_min={cfg.get('tt_hot_min')}`), "
            f"turn-tables `{','.join(cfg.get('turn_tables', [])) or 'none'}`, "
            f"`--distance={cfg.get('distance')}`, "
            f"repeat `{report.get('repeat')}` (after `{report.get('warmup')}` warmup)"
        )
    lines.append("")

    # Build & footprint section
    build = report.get("build")
    disk = report.get("disk", {})
    lines.append("### Build, Memory, and Disk Footprint")
    lines.append("")
    if build:
        lines.append("| Stage | Wall Time | Peak RSS |")
        lines.append("|---|---:|---:|")
        for stage in ("build", "areas", "hierarchy"):
            st = build.get(stage)
            if st:
                rss = f"{st['peak_rss_mb']:.1f} MiB" if st.get("peak_rss_mb") is not None else "—"
                lines.append(f"| `{stage}` | {st['seconds']:.2f} s | {rss} |")
        tot_rss = f"{build['peak_rss_mb']:.1f} MiB" if build.get("peak_rss_mb") is not None else "—"
        lines.append(f"| **Total** | **{build['total_s']:.2f} s** | **{tot_rss}** |")
        lines.append("")

    srv = report.get("server", {})
    if disk or srv:
        lines.append("| Footprint / Runtime Metric | Value |")
        lines.append("|---|---:|")
        comps = disk.get("components_mb", {})
        for label, key in (
            ("Base graph (`.swmap`)", "graph_swmap"),
            ("Areas (`.areas`)", "areas"),
            ("Hierarchy (`.hier`)", "hierarchy"),
            ("Distance sidecar (`.hier.dist`)", "distance"),
            ("Scalar weights (`.hier.<hash>`)", "weights"),
            ("Turn-Table CCH (`.tt`)", "turn_tables"),
            ("Other sidecars", "other"),
        ):
            if comps.get(key, 0.0) > 0:
                lines.append(f"| {label} | {comps[key]:.2f} MB |")
        if disk.get("total_mb") is not None:
            lines.append(f"| **Total disk footprint** | **{disk['total_mb']:.2f} MB** |")
        if srv.get("startup_s") is not None:
            lines.append(f"| Server startup (`ready`) | {srv['startup_s']:.2f} s |")
        if srv.get("warm_rss_mb") is not None:
            lines.append(f"| Warm serving RSS | {srv['warm_rss_mb']:.1f} MiB |")
        lines.append("")

    def _fmt_ms(stats: dict[str, Any], key: str, bold: bool = False) -> str:
        if stats.get("count", 1) == 0:
            return "—"
        val = f"{stats[key]:.2f} ms"
        return f"**{val}**" if bold else val

    def _fmt_work(stats: dict[str, Any]) -> str:
        if stats.get("count", 1) == 0:
            return "—"
        return f"{stats['p50_work']:,}"

    def _fail_note(failed_n: int, fp_failed_n: int = 0) -> str:
        parts: list[str] = []
        if failed_n > 0:
            parts.append(f"{failed_n} failed")
        if fp_failed_n > 0:
            parts.append(f"{fp_failed_n} first-pass failed")
        return f" *(⚠ {', '.join(parts)})*" if parts else ""

    # Routing latency table
    routes = report.get("routes", {})
    if routes:
        lines.append("### Routing Latency (Persistent HTTP/1.1 Loopback)")
        lines.append("")
        lines.append(
            "| Workload | Bucket | Trips | First-Pass p50 | Warm p50 | Warm p95 | Warm p99 | Median Work |"
        )
        lines.append("|---|---|---:|---:|---:|---:|---:|---:|")
        for name, data in routes.items():
            buckets = data.get("buckets", {})
            active_buckets = [b for b in BUCKET_ORDER if b in buckets]
            if len(active_buckets) > 1:
                for b in active_buckets:
                    bd = buckets[b]
                    fp = bd["first_pass"]
                    w = bd["warm"]
                    note = _fail_note(bd.get("failed", 0))
                    lines.append(
                        f"| `{name}`{note} | {BUCKET_LABELS[b]} | {bd['trips']} | "
                        f"{_fmt_ms(fp, 'p50_ms')} | {_fmt_ms(w, 'p50_ms', bold=True)} | "
                        f"{_fmt_ms(w, 'p95_ms')} | {_fmt_ms(w, 'p99_ms')} | {_fmt_work(w)} |"
                    )
            else:
                b_label = BUCKET_LABELS[active_buckets[0]] if active_buckets else "All"
                fp = data["first_pass"]
                w = data["warm"]
                note = _fail_note(data.get("failed", 0), data.get("first_pass_failed", 0))
                if data.get("ok", 0) == 0 and data.get("failed", 0) == 0:
                    continue
                lines.append(
                    f"| `{name}`{note} | {b_label} | {data['trips']} | "
                    f"{_fmt_ms(fp, 'p50_ms')} | {_fmt_ms(w, 'p50_ms', bold=True)} | "
                    f"{_fmt_ms(w, 'p95_ms')} | {_fmt_ms(w, 'p99_ms')} | {_fmt_work(w)} |"
                )
        lines.append("")

    # 3.4.0 extended endpoints table
    ext = report.get("workloads_34", {})
    if ext:
        lines.append("### 3.4.0 Endpoint Workloads (Warm HTTP/1.1 Loopback)")
        lines.append("")
        lines.append("| Workload | Cases | First-Pass p50 | Warm p50 | Warm p95 | Warm p99 | Median Work |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        for name, data in ext.items():
            if not data:
                continue
            ok_n = data.get("ok", 0)
            fail_n = data.get("failed", 0)
            fp_fail_n = data.get("first_pass_failed", 0)
            if ok_n == 0 and fail_n == 0 and fp_fail_n == 0:
                continue
            fp = data["first_pass"]
            w = data["warm"]
            cases = data.get("cases", data.get("trips", 0))
            note = _fail_note(fail_n, fp_fail_n)
            lines.append(
                f"| `{name}`{note} | {cases} | {_fmt_ms(fp, 'p50_ms')} | "
                f"{_fmt_ms(w, 'p50_ms', bold=True)} | {_fmt_ms(w, 'p95_ms')} | "
                f"{_fmt_ms(w, 'p99_ms')} | {_fmt_work(w)} |"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default="target/release/sidewinder", help="Path to sidewinder binary")
    ap.add_argument("--pbf", help="Input .osm.pbf extract to build and benchmark")
    ap.add_argument("--graph", help="Existing .swmap graph to serve and benchmark (skips build)")
    ap.add_argument("--dem", help="Optional Copernicus DEM directory (with --pbf)")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--warmup", type=int, default=1, help="Warmup passes per workload before timed passes")
    ap.add_argument("--repeat", type=int, default=5, help="Timed HTTP runs per trip/case per workload")
    ap.add_argument(
        "--profiles",
        default="bike:safer,bike:direct,car:fastest,walk:chill",
        help="Comma-separated mode:profile list",
    )
    ap.add_argument("--format", type=int, choices=[4, 5], default=5, help="Graph format version (default: 5 = SWMAP005)")
    ap.add_argument("--customize", default="safer,direct,explore,walk-direct,car", help="Comma-separated scalar CCH profiles")
    ap.add_argument("--turn-tables", default="safer,direct,car", help="Comma-separated Turn-Table CCH profiles (empty to disable)")
    ap.add_argument("--tt-format", type=int, choices=[0, 1, 2], default=2, help="Turn-table format: 0=off, 1=SWTTCH01, 2=SWTTCH02")
    ap.add_argument("--tt-hot-min", type=int, default=512, help="SWTTCH02 hot-prefix subtree threshold")
    ap.add_argument("--keep-down", action="store_true", help="Keep downward topology in .hier (default omits it with --no-down)")
    ap.add_argument("--no-distance", action="store_true", help="Skip building SWDIST01 physical-distance sidecar")
    ap.add_argument("--threads", type=int, help="Optional thread count for hierarchy build")
    ap.add_argument("--skip-extended", action="store_true", help="Skip 3.4.0 matrix/isochrone/compare/tradeoffs/annotate workloads")
    ap.add_argument("--work-dir", help="Optional directory for temporary build artifacts")
    ap.add_argument("--keep-work", action="store_true", help="Keep temporary build artifacts")
    ap.add_argument("--out", help="Optional path to write JSON benchmark report")
    ap.add_argument("--markdown", help="Optional path to write Markdown summary report")
    ap.add_argument("--render-md", help="Render an existing JSON report to Markdown and exit")
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.render_md:
        report = json.loads(Path(args.render_md).read_text())
        md = render_markdown(report)
        if args.markdown:
            Path(args.markdown).write_text(md)
            print(f"Wrote Markdown report to {args.markdown}")
        else:
            sys.stdout.write(md)
        return 0

    if bool(args.pbf) == bool(args.graph):
        sys.stderr.write("error: specify exactly one of --pbf or --graph (or --render-md)\n")
        return 2

    bin_path = shutil.which(args.bin) or str(Path(args.bin).resolve())
    if not Path(bin_path).is_file():
        sys.stderr.write(f"error: sidewinder binary not found at {args.bin}; run `cargo build --release` first\n")
        return 1

    raw_trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    parsed_trips: list[tuple[str, list[list[float]], float]] = [
        (name, pts, haversine_m(pts[0], pts[-1]))
        for name, pts in raw_trips.items()
        if isinstance(pts, list) and len(pts) >= 2
    ]
    short_trips = [t for t in parsed_trips if t[2] < 15_000.0] or parsed_trips
    walk_trips = [t for t in parsed_trips if t[2] <= 6_000.0]

    machine_meta = collect_machine_metadata()
    engine_meta = collect_engine_metadata(bin_path)

    work: Path | None = None
    build_report: dict[str, Any] | None = None
    build_config: dict[str, Any] | None = None
    server: subprocess.Popen[bytes] | None = None

    try:
        if args.pbf:
            pbf_path = Path(args.pbf).resolve()
            if not pbf_path.is_file():
                sys.stderr.write(f"error: PBF extract not found: {pbf_path}\n")
                return 1
            if args.work_dir:
                work = Path(args.work_dir).resolve()
                work.mkdir(parents=True, exist_ok=True)
            else:
                work = Path(tempfile.mkdtemp(prefix="sidewinder-perf-"))
            map_path = work / "region.swmap"

            tt_list = [p.strip() for p in args.turn_tables.split(",") if p.strip()] if args.tt_format > 0 else []
            cust_list = [p.strip() for p in args.customize.split(",") if p.strip()]
            use_no_down = (not args.keep_down) and not (tt_list and args.tt_format == 1)
            use_distance = not args.no_distance

            build_config = {
                "format": args.format,
                "no_down": use_no_down,
                "customize": cust_list,
                "turn_tables": tt_list,
                "tt_format": args.tt_format if tt_list else 0,
                "tt_hot_min": args.tt_hot_min if (tt_list and args.tt_format == 2) else None,
                "distance": use_distance,
                "dem": bool(args.dem),
                "threads": args.threads,
            }

            build_cmd = [
                bin_path, "build",
                "--pbf", str(pbf_path),
                "--region", "bench",
                "--format", str(args.format),
                "--out", str(map_path),
            ]
            if args.dem:
                build_cmd.extend(["--dem", args.dem])

            print(f"==> [1/3] Building SWMAP00{args.format} graph from {pbf_path.name} ...")
            t_build, rss_build, _, _ = run_timed_with_rss(build_cmd)

            print("==> [2/3] Computing areas ...")
            t_areas, rss_areas, _, _ = run_timed_with_rss(
                [bin_path, "areas", "--graph", str(map_path), "--pbf", str(pbf_path)]
            )

            hier_cmd = [bin_path, "hierarchy", "--graph", str(map_path)]
            if use_no_down:
                hier_cmd.append("--no-down")
            if cust_list:
                hier_cmd.extend(["--customize", ",".join(cust_list)])
            if tt_list:
                hier_cmd.extend(["--turn-tables", ",".join(tt_list), "--tt-format", str(args.tt_format)])
                if args.tt_format == 2:
                    hier_cmd.extend(["--tt-hot-min", str(args.tt_hot_min)])
            if use_distance:
                hier_cmd.append("--distance")
            if args.threads:
                hier_cmd.extend(["--threads", str(args.threads)])

            print("==> [3/3] Building hierarchy and sidecars ...")
            t_hier, rss_hier, _, _ = run_timed_with_rss(hier_cmd)

            rss_vals = [r for r in (rss_build, rss_areas, rss_hier) if r is not None]
            build_report = {
                "build": {"seconds": round(t_build, 3), "peak_rss_mb": rss_build},
                "areas": {"seconds": round(t_areas, 3), "peak_rss_mb": rss_areas},
                "hierarchy": {"seconds": round(t_hier, 3), "peak_rss_mb": rss_hier},
                "total_s": round(t_build + t_areas + t_hier, 3),
                "peak_rss_mb": round(max(rss_vals), 1) if rss_vals else None,
            }
            dataset_path = pbf_path
        else:
            map_path = Path(args.graph).resolve()
            if not map_path.is_file():
                sys.stderr.write(f"error: graph file not found: {map_path}\n")
                return 1
            dataset_path = map_path

        info_proc = subprocess.run([bin_path, "info", "--graph", str(map_path)], capture_output=True, text=True)
        graph_info = parse_graph_info(info_proc.stdout) if info_proc.returncode == 0 else {}
        disk_report = classify_disk_footprint(map_path)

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
        health: dict[str, Any] = {}
        with KeepAliveClient(base, timeout=60.0) as client:
            for _ in range(400):
                try:
                    health, _ = client.get_json("/v1/health")
                    if health.get("ok"):
                        break
                except Exception:
                    client.close()
                    time.sleep(0.05)
            else:
                sys.stderr.write("error: server failed to become ready\n")
                return 1
            t_ready = time.perf_counter() - t_start

            maps = health.get("maps") or []
            osm_as_of = maps[0].get("osmAsOf") if maps else None
            dataset_meta = collect_dataset_metadata(dataset_path, osm_as_of=osm_as_of)

            # 1. Built-in profiles (default + slim) & custom profiles
            profile_specs = [tuple(p.split(":", 1)) for p in args.profiles.split(",") if ":" in p]
            route_results: dict[str, Any] = {}
            slim_opts = {
                "geometry": "polyline",
                "classes": False,
                "infra": False,
                "crossings": False,
                "summary": False,
            }

            print("\n==> Benchmarking routing workloads ...")
            for mode, profile in profile_specs:
                use_trips = walk_trips if mode == "walk" else parsed_trips
                if not use_trips:
                    continue
                route_results[f"{mode}/{profile}"] = benchmark_route_workload(
                    client,
                    use_trips,
                    {"mode": mode, "profile": profile},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                if mode in ("bike", "car"):
                    route_results[f"{mode}/{profile} (slim)"] = benchmark_route_workload(
                        client,
                        use_trips,
                        {"mode": mode, "profile": profile, **slim_opts},
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )

            # Custom per-request profiles (preferences + modifiers)
            route_results["bike/custom (prefs+mod)"] = benchmark_route_workload(
                client,
                parsed_trips,
                {
                    "mode": "bike",
                    "profile": "safer",
                    "preferences": {"parks": 1.8, "busy": 0.3, "hills": 0.45},
                    "modifiers": {"newRider": True},
                },
                warmup=args.warmup,
                repeat=args.repeat,
            )
            route_results["car/custom (prefs+mod)"] = benchmark_route_workload(
                client,
                parsed_trips,
                {
                    "mode": "car",
                    "profile": "fastest",
                    "preferences": {"motorways": 0.25},
                    "modifiers": {"avoidTolls": True},
                },
                warmup=args.warmup,
                repeat=args.repeat,
            )

            # 2. 3.4.0 endpoint workloads
            workloads_34: dict[str, Any] = {}
            if not args.skip_extended:
                print("==> Benchmarking 3.4.0 workloads (alternatives, matrix, isochrone, compare, tradeoffs, annotate) ...")
                urban_pts = select_urban_cluster(raw_trips)

                # Native alternatives
                alt_payloads = [
                    {"waypoints": pts, "mode": "bike", "profile": "safer", "alternatives": {"count": 2}}
                    for _, pts, _ in short_trips
                ]
                workloads_34["route alternatives (bike/safer, count=2)"] = benchmark_endpoint_batch(
                    client,
                    "/v1/route",
                    alt_payloads,
                    warmup=args.warmup,
                    repeat=args.repeat,
                )

                # Matrices: 1×N and rectangular N×M
                if len(urban_pts) >= 4:
                    origin = urban_pts[0]
                    dests_1xn = urban_pts[1:21]
                    n_1xn = len(dests_1xn)
                    for mode, prof in (("bike", "direct"), ("bike", "safer"), ("car", "fastest")):
                        workloads_34[f"matrix 1x{n_1xn} ({mode}/{prof})"] = benchmark_endpoint_batch(
                            client,
                            "/v1/matrix",
                            [{"from": origin, "to": dests_1xn, "mode": mode, "profile": prof, "maxDuration": 1800}],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                    side = min(10, len(urban_pts))
                    origs = urban_pts[:side]
                    dests = urban_pts[:side]
                    for mode, prof in (("bike", "direct"), ("bike", "safer"), ("car", "fastest")):
                        workloads_34[f"matrix {side}x{side} ({mode}/{prof})"] = benchmark_endpoint_batch(
                            client,
                            "/v1/matrix",
                            [
                                {
                                    "origins": origs,
                                    "destinations": dests,
                                    "mode": mode,
                                    "profile": prof,
                                    "maxDuration": 1800,
                                }
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                # Forward & reverse isochrones (5/10/20 min, 3 bands)
                iso_anchors = urban_pts[:5]
                if iso_anchors:
                    for direction in ("from", "to"):
                        for mode, prof in (("bike", "safer"), ("car", "fastest")):
                            payloads = [
                                {
                                    "from": pt,
                                    "direction": direction,
                                    "mode": mode,
                                    "profile": prof,
                                    "bands": [300, 600, 1200],
                                }
                                for pt in iso_anchors
                            ]
                            workloads_34[f"isochrone {direction} 20m ({mode}/{prof})"] = benchmark_endpoint_batch(
                                client,
                                "/v1/isochrone",
                                payloads,
                                warmup=args.warmup,
                                repeat=args.repeat,
                            )

                # /v1/compare (direct vs safer)
                compare_payloads = [
                    {
                        "waypoints": pts,
                        "baseline": {"mode": "bike", "profile": "direct"},
                        "candidate": {"mode": "bike", "profile": "safer"},
                    }
                    for _, pts, _ in short_trips
                ]
                workloads_34["compare (bike direct vs safer)"] = benchmark_endpoint_batch(
                    client,
                    "/v1/compare",
                    compare_payloads,
                    warmup=args.warmup,
                    repeat=args.repeat,
                )

                # /v1/tradeoffs (comfort Pareto frontier)
                tradeoff_payloads = [
                    {
                        "waypoints": pts,
                        "mode": "bike",
                        "optimize": "comfort",
                        "maxExtraDuration": 600,
                        "maxOptions": 5,
                    }
                    for _, pts, _ in short_trips
                ]
                workloads_34["tradeoffs (bike comfort frontier)"] = benchmark_endpoint_batch(
                    client,
                    "/v1/tradeoffs",
                    tradeoff_payloads,
                    warmup=args.warmup,
                    repeat=args.repeat,
                )

                # /v1/annotate (plain, audit, audit+repair) on real bike/direct route lines
                direct_lines: list[list[list[float]]] = []
                for _, pts, _ in short_trips:
                    try:
                        r, _ = client.post_json("/v1/route", {"waypoints": pts, "mode": "bike", "profile": "direct"})
                        coords = r.get("geometry", {}).get("coordinates", [])
                        if len(coords) >= 2:
                            direct_lines.append([[c[0], c[1]] for c in coords])
                    except HttpError:
                        pass

                if direct_lines:
                    workloads_34["annotate (plain)"] = benchmark_endpoint_batch(
                        client,
                        "/v1/annotate",
                        [{"line": ln, "mode": "bike", "profile": "safer"} for ln in direct_lines],
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )
                    workloads_34["annotate (audit)"] = benchmark_endpoint_batch(
                        client,
                        "/v1/annotate",
                        [{"line": ln, "mode": "bike", "profile": "safer", "audit": True} for ln in direct_lines],
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )
                    workloads_34["annotate (audit+repair)"] = benchmark_endpoint_batch(
                        client,
                        "/v1/annotate",
                        [
                            {"line": ln, "mode": "bike", "profile": "safer", "audit": True, "repair": True}
                            for ln in direct_lines
                        ],
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )

            warm_rss = process_rss_mb(server.pid)

        report: dict[str, Any] = {
            "schema_version": 2,
            "timestamp_utc": utc_now_iso(),
            "machine": machine_meta,
            "engine": engine_meta,
            "dataset": dataset_meta,
            "graph_info": graph_info,
            "build_config": build_config,
            "trips_file": str(args.trips),
            "trips_count": len(parsed_trips),
            "warmup": args.warmup,
            "repeat": args.repeat,
            "build": build_report,
            "disk": disk_report,
            "server": {
                "startup_s": round(t_ready, 3),
                "warm_rss_mb": round(warm_rss, 1) if warm_rss is not None else None,
            },
            "routes": route_results,
            "workloads_34": workloads_34,
        }

        md = render_markdown(report)
        print("\n" + md)

        if args.out:
            out_path = Path(args.out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(json.dumps(report, indent=2) + "\n")
            print(f"Wrote JSON report to {args.out}")
        if args.markdown:
            md_path = Path(args.markdown)
            md_path.parent.mkdir(parents=True, exist_ok=True)
            md_path.write_text(md)
            print(f"Wrote Markdown report to {args.markdown}")
        return 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        if work is not None and not args.keep_work and not args.work_dir:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
