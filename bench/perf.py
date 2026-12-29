#!/usr/bin/env python3
"""Clean-room build, memory, and HTTP benchmark suite for Sidewinder.

Standard library only. Supports either building a fresh graph stack from any
OpenStreetMap `.osm.pbf` extract (`SWMAP005` + `.areas` + `SWCHAR01` +
`--no-down` + `SWTTCH03`/`SWTTCH02` Turn-Table CCH + `SWDIST01` by default) or
serving an existing `.swmap`.

Continuity: Pass `--tt-format 2 --turn-tables safer,direct,car --no-character`
to reproduce the exact 3.4.0 build configuration, or `--tt-format 0` to
benchmark pure-scalar `SWWGHT04` A* (without Turn-Table CCH sidecars). All
3.4.0 JSON workload keys in `routes` and `workloads_34` are preserved verbatim
so `bench/diff.py` can compare historical and current JSON reports 1:1.

Measures:
  - Exact machine, engine version/commit, and dataset SHA-256 / OSM timestamp
  - Build wall time, per-stage peak RSS, hierarchy phase breakdown, and
    component disk footprint (with on-disk `SW*` sidecar magic inventory)
  - Server startup time and warm serving RSS
  - First-pass (post-start) and warm HTTP/1.1 keep-alive latencies (p50/p95/p99
    + server-side median `meta.ms`) across distance buckets (`short`, `medium`,
    `long`), both default rich and slim (`polyline` + `steps`) responses
  - Built-in profiles (`bike/safer`, `bike/direct`, `car/fastest`, `walk/chill`)
    and custom per-request profiles (`preferences` / `modifiers`)
  - Zero-touch Turn-Table certificate and continuous parametric `SWTTCH03`
    workloads (`avoidTolls`, `avoidFerries`, off-route/on-route `avoid`,
    `newRider`, `car/no-highways`, `bike/safer` continuous `detour=0.65`)
  - 3.4.0 endpoint workloads (alternatives, 1xN and N×M matrices, forward &
    reverse isochrones, `/v1/compare`, `/v1/tradeoffs`, `/v1/annotate`)
  - 3.5.0–3.6.0 endpoint workloads (parallel multi-stop `/v1/route`, regional
    `/v1/tradeoffs`, budgeted `/v1/route`, `/v1/detours`, `/v1/loop`,
    `/v1/snap`, `SWCHAR01` `/v1/corridors` & character routing, optional
    `--gtfs` `/v1/transit` & `/v1/transit/last-departure`)
  - JSON artifact (`--out`) and GitHub-flavored Markdown tables (`--markdown`
    or `--render-md`)
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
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
    get_load_avg,
    haversine_m,
    offset_point_m,
    parse_hierarchy_json,
    pick_port,
    process_rss_mb,
    route_end_headings,
    run_timed_with_rss,
    select_urban_cluster,
    square_polygon_m,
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


def summarize_hierarchy_details(raw: dict[str, Any] | None) -> dict[str, Any] | None:
    """Compact summary of `sidewinder hierarchy`'s structured JSON stdout."""
    if not raw:
        return None
    h = raw.get("hierarchy") or {}
    order = raw.get("order") or {}
    secs = raw.get("seconds") or {}
    depth = h.get("tree_depth") or {}
    pool_entries = raw.get("pool") or []
    tt_entries = raw.get("turn_tables") or []
    dist = raw.get("distance")

    pool_total_s = sum(
        sum(float(v) for v in (e.get("seconds") or {}).values())
        for e in pool_entries
        if isinstance(e, dict)
    )
    tts_out: list[dict[str, Any]] = []
    for t in tt_entries:
        if not isinstance(t, dict):
            continue
        ts = t.get("seconds") or {}
        tts_out.append(
            {
                "profile": t.get("profile"),
                "format": t.get("format"),
                "file_mb": round(float(t.get("file_bytes", 0)) / 1e6, 2),
                "hot_mb": round(float(t.get("hot_bytes", 0)) / 1e6, 2) if t.get("hot_bytes") is not None else None,
                "hot_count": t.get("hot_count"),
                "peak_spill_mb": round(float(t.get("peak_spill_bytes", 0)) / 1e6, 2)
                if t.get("peak_spill_bytes") is not None
                else None,
                "seconds": {k: round(float(v), 3) for k, v in ts.items()},
                "total_s": round(sum(float(v) for v in ts.values()), 3),
            }
        )

    dist_s: float | None = None
    if isinstance(dist, dict):
        dist_s = round(sum(float(v) for v in (dist.get("seconds") or {}).values()), 3)

    return {
        "order_version": order.get("order_version"),
        "leaf": order.get("leaf"),
        "has_down": h.get("has_down"),
        "arcs": h.get("arcs"),
        "arcs_per_junction": round(float(h["arcs_per_junction"]), 3) if h.get("arcs_per_junction") is not None else None,
        "tree_depth_max": depth.get("max"),
        "tree_depth_mean": round(float(depth["mean"]), 1) if depth.get("mean") is not None else None,
        "lower_triangles": h.get("lower_triangles"),
        "order_s": round(float(secs["order"]), 3) if secs.get("order") is not None else None,
        "contract_s": round(float(secs["contract"]), 3) if secs.get("contract") is not None else None,
        "pool_profiles": len(pool_entries),
        "pool_s": round(pool_total_s, 3) if pool_entries else None,
        "distance_s": dist_s,
        "turn_tables": tts_out,
    }


def warn_high_load(load_avg_start: list[float] | None, load_avg_end: list[float] | None) -> bool:
    high_parts: list[str] = []
    if load_avg_start and load_avg_start[0] > 2.0:
        high_parts.append(f"start={load_avg_start[0]:.2f}")
    if load_avg_end and load_avg_end[0] > 2.0:
        high_parts.append(f"end={load_avg_end[0]:.2f}")
    if high_parts:
        sys.stderr.write(
            f"WARN: host 1-min load average ({', '.join(high_parts)}) > 2.0; "
            "timings may reflect background contention\n"
        )
        return True
    return False


def build_baseline_derived_toggle_cases(
    client: KeepAliveClient,
    parsed_trips: list[tuple[str, list[list[float]], float]],
) -> tuple[
    list[tuple[str, dict[str, Any], float]],
    list[tuple[str, dict[str, Any], float]],
    list[tuple[str, dict[str, Any], float]],
]:
    """Derive on-route soft/hard avoid and heading-constrained route cases from baseline routes."""
    on_avoid_cases: list[tuple[str, dict[str, Any], float]] = []
    on_avoid_hard_cases: list[tuple[str, dict[str, Any], float]] = []
    heading_cases: list[tuple[str, dict[str, Any], float]] = []
    for name, pts, dist_m in parsed_trips:
        try:
            base_r, _ = client.post_json("/v1/route", {"waypoints": pts, "mode": "bike", "profile": "safer"})
            coords = base_r.get("geometry", {}).get("coordinates", [])
            if len(coords) >= 3:
                mid = coords[len(coords) // 2]
                mid_pt = [float(mid[0]), float(mid[1])]
                on_avoid_cases.append(
                    (
                        name,
                        {
                            "waypoints": pts,
                            "mode": "bike",
                            "profile": "safer",
                            "avoid": [
                                {
                                    "id": "on-route",
                                    "point": mid_pt,
                                    "radius": 25.0,
                                    "penalty": 600.0,
                                }
                            ],
                        },
                        dist_m,
                    )
                )
                on_avoid_hard_cases.append(
                    (
                        name,
                        {
                            "waypoints": pts,
                            "mode": "bike",
                            "profile": "safer",
                            "avoid": [
                                {
                                    "id": "on-route-hard",
                                    "point": mid_pt,
                                    "radius": 25.0,
                                    "hard": True,
                                }
                            ],
                        },
                        dist_m,
                    )
                )
            headings = route_end_headings(coords)
            if headings is not None:
                h0, h1 = headings
                heading_waypoints: list[Any] = [
                    {"point": pts[0], "heading": h0, "headingTolerance": 45.0},
                    *pts[1:-1],
                    {"point": pts[-1], "heading": h1, "headingTolerance": 45.0},
                ]
                heading_cases.append(
                    (
                        name,
                        {
                            "waypoints": heading_waypoints,
                            "mode": "bike",
                            "profile": "safer",
                        },
                        dist_m,
                    )
                )
        except HttpError:
            pass
    return on_avoid_cases, on_avoid_hard_cases, heading_cases


def build_off_route_avoid_polygon(pts: list[list[float]]) -> list[list[float]]:
    """Construct a small square polygon offset perpendicularly away from a trip's midpoint."""
    a, b = pts[0], pts[-1]
    mid_lon = (a[0] + b[0]) / 2.0
    mid_lat = (a[1] + b[1]) / 2.0
    straight_m = haversine_m(a, b)
    # Compute approximate forward bearing from a -> b and shift 90 degrees off-axis.
    dlon = (b[0] - a[0]) * max(0.01, math.cos(math.radians(mid_lat)))
    dlat = b[1] - a[1]
    fwd_deg = math.degrees(math.atan2(dlon, dlat)) if (dlon != 0.0 or dlat != 0.0) else 0.0
    offset_m = min(20_000.0, max(800.0, straight_m * 0.25))
    center = offset_point_m(mid_lon, mid_lat, (fwd_deg + 90.0) % 360.0, offset_m)
    return square_polygon_m(center[0], center[1], 120.0)


def build_multi_stop_chains(
    urban_pts: list[list[float]],
    legs: int = 4,
    max_chains: int = 4,
    max_leg_m: float | None = None,
) -> list[list[list[float]]]:
    """Build deterministic multi-stop waypoint chains from unique urban coordinates."""
    needed = legs + 1
    if len(urban_pts) < needed:
        return []
    chains: list[list[list[float]]] = []
    step = max(1, len(urban_pts) // max(1, max_chains))
    for start in range(0, len(urban_pts), step):
        if len(chains) >= max_chains:
            break
        chain = [urban_pts[(start + i) % len(urban_pts)] for i in range(needed)]
        if max_leg_m is not None:
            if any(haversine_m(chain[i], chain[i + 1]) > max_leg_m for i in range(legs)):
                continue
        chains.append(chain)
    return chains


def benchmark_route_payloads(
    client: KeepAliveClient,
    cases: list[tuple[str, dict[str, Any], float]],
    *,
    warmup: int,
    repeat: int,
) -> dict[str, Any]:
    """Measure first-pass (post-start) and warm `/v1/route` latencies by distance bucket."""
    cold_all: list[float] = []
    cold_works: list[int] = []
    cold_eng: list[float] = []
    cold_by_bucket: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
    warm_all: list[float] = []
    warm_works: list[int] = []
    warm_eng: list[float] = []
    warm_by_bucket: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
    warm_works_by_bucket: dict[str, list[int]] = {b: [] for b in BUCKET_ORDER}
    warm_eng_by_bucket: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
    first_pass_failed = 0
    failed = 0
    failed_by_bucket: dict[str, int] = {b: 0 for b in BUCKET_ORDER}

    if warmup > 0:
        for name, payload, dist_m in cases:
            try:
                body, ms = client.post_json("/v1/route", payload)
                meta = body.get("meta") or {}
                cold_all.append(ms)
                cold_works.append(int(meta.get("work", 0)))
                if isinstance(meta.get("ms"), (int, float)):
                    cold_eng.append(float(meta["ms"]))
                cold_by_bucket[distance_bucket(dist_m)].append(ms)
            except HttpError as exc:
                first_pass_failed += 1
                sys.stderr.write(f"warn: /v1/route (warmup) {name}: {exc}\n")

        for _ in range(warmup - 1):
            for name, payload, _dist_m in cases:
                try:
                    client.post_json("/v1/route", payload)
                except HttpError as exc:
                    sys.stderr.write(f"warn: /v1/route (warmup) {name}: {exc}\n")

    ok = 0
    for pass_idx in range(max(1, repeat)):
        for name, payload, dist_m in cases:
            b = distance_bucket(dist_m)
            try:
                body, ms = client.post_json("/v1/route", payload)
                meta = body.get("meta") or {}
                w = int(meta.get("work", 0))
                eng = float(meta["ms"]) if isinstance(meta.get("ms"), (int, float)) else None
                if warmup == 0 and pass_idx == 0:
                    cold_all.append(ms)
                    cold_works.append(w)
                    if eng is not None:
                        cold_eng.append(eng)
                    cold_by_bucket[b].append(ms)
                warm_all.append(ms)
                warm_works.append(w)
                if eng is not None:
                    warm_eng.append(eng)
                    warm_eng_by_bucket[b].append(eng)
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
        n_trips = sum(1 for _, _, d in cases if distance_bucket(d) == b)
        if n_trips > 0 and (warm_by_bucket[b] or failed_by_bucket[b] > 0):
            buckets_out[b] = {
                "trips": n_trips,
                "ok": len(warm_by_bucket[b]),
                "failed": failed_by_bucket[b],
                "first_pass": summarize_latencies(cold_by_bucket[b]),
                "warm": summarize_latencies(
                    warm_by_bucket[b],
                    warm_works_by_bucket[b],
                    warm_eng_by_bucket[b] or None,
                ),
            }

    return {
        "trips": len(cases),
        "ok": ok,
        "failed": failed,
        "first_pass_failed": first_pass_failed,
        "first_pass": summarize_latencies(cold_all, cold_works, cold_eng or None),
        "warm": summarize_latencies(warm_all, warm_works, warm_eng or None),
        "buckets": buckets_out,
    }


def benchmark_route_workload(
    client: KeepAliveClient,
    trips: list[tuple[str, list[list[float]], float]],
    base_payload: dict[str, Any],
    *,
    warmup: int,
    repeat: int,
) -> dict[str, Any]:
    """Measure first-pass (post-start) and warm latencies by distance bucket."""
    cases = [(name, {"waypoints": pts, **base_payload}, dist_m) for name, pts, dist_m in trips]
    return benchmark_route_payloads(client, cases, warmup=warmup, repeat=repeat)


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
    cold_eng: list[float] = []
    warm_ms: list[float] = []
    warm_w: list[int] = []
    warm_eng: list[float] = []
    ok = 0
    failed = 0
    first_pass_failed = 0

    if warmup > 0:
        for idx, p in enumerate(payloads):
            try:
                body, ms = client.post_json(endpoint, p)
                meta = body.get("meta") or {}
                cold_ms.append(ms)
                cold_w.append(int(meta.get("work", 0)))
                if isinstance(meta.get("ms"), (int, float)):
                    cold_eng.append(float(meta["ms"]))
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
                meta = body.get("meta") or {}
                w = int(meta.get("work", 0))
                eng = float(meta["ms"]) if isinstance(meta.get("ms"), (int, float)) else None
                if warmup == 0 and pass_idx == 0:
                    cold_ms.append(ms)
                    cold_w.append(w)
                    if eng is not None:
                        cold_eng.append(eng)
                warm_ms.append(ms)
                warm_w.append(w)
                if eng is not None:
                    warm_eng.append(eng)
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
        "first_pass": summarize_latencies(cold_ms, cold_w, cold_eng or None),
        "warm": summarize_latencies(warm_ms, warm_w, warm_eng or None),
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
    la_start = report.get("load_avg_start")
    la_end = report.get("load_avg_end")
    if la_start or la_end:
        la_bits: list[str] = []
        if la_start:
            la_bits.append(f"start `{', '.join(f'{x:.2f}' for x in la_start)}`")
        if la_end:
            la_bits.append(f"end `{', '.join(f'{x:.2f}' for x in la_end)}`")
        lines.append(f"- **Host load average (1m/5m/15m):** {', '.join(la_bits)}")
    elif mach.get("load_avg"):
        la = mach["load_avg"]
        lines.append(f"- **Host load average (1m/5m/15m):** `{', '.join(f'{x:.2f}' for x in la)}`")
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
        cfg_bits = [
            f"format `v{cfg.get('format')}`",
            f"`--no-down={cfg.get('no_down')}`",
            f"`--tt-format {cfg.get('tt_format')}` (`hot_min={cfg.get('tt_hot_min')}`)",
            f"turn-tables `{','.join(cfg.get('turn_tables', [])) or 'none'}`",
            f"`--distance={cfg.get('distance')}`",
        ]
        if cfg.get("character") is not None:
            cfg_bits.append(f"`character={cfg.get('character')}`")
        if cfg.get("gtfs"):
            cfg_bits.append("`transit=True`")
        if cfg.get("lazy_weights"):
            cfg_bits.append("`--lazy-weights`")
        if cfg.get("workers") is not None:
            cfg_bits.append(f"`--workers {cfg.get('workers')}`")
        cfg_bits.append(f"repeat `{report.get('repeat')}` (after `{report.get('warmup')}` warmup)")
        lines.append(f"- **Configuration:** {', '.join(cfg_bits)}")
    disk = report.get("disk", {})
    magics = disk.get("magic_counts") or {}
    if magics:
        magic_str = ", ".join(f"`{k}` ×{v}" for k, v in sorted(magics.items()))
        lines.append(f"- **On-disk formats:** {magic_str}")
    lines.append("")

    # Build & footprint section
    build = report.get("build")
    lines.append("### Build, Memory, and Disk Footprint")
    lines.append("")
    if build:
        lines.append("| Stage | Wall Time | Peak RSS |")
        lines.append("|---|---:|---:|")
        for stage in ("build", "areas", "character", "hierarchy", "transit"):
            st = build.get(stage)
            if st:
                rss = f"{st['peak_rss_mb']:.1f} MiB" if st.get("peak_rss_mb") is not None else "—"
                lines.append(f"| `{stage}` | {st['seconds']:.2f} s | {rss} |")
        if build.get("total_core_s") is not None and build.get("total_core_s") != build.get("total_s"):
            lines.append(f"| *Core subtotal (`build + areas + hierarchy`)* | *{build['total_core_s']:.2f} s* | — |")
        tot_rss = f"{build['peak_rss_mb']:.1f} MiB" if build.get("peak_rss_mb") is not None else "—"
        lines.append(f"| **Total** | **{build['total_s']:.2f} s** | **{tot_rss}** |")
        lines.append("")

        hd = build.get("hierarchy_details")
        if isinstance(hd, dict):
            hb: list[str] = []
            if hd.get("order_version") is not None:
                hb.append(f"order `v{hd['order_version']}` in `{hd.get('order_s', 0.0):.2f} s`")
            if hd.get("arcs") is not None:
                hb.append(f"`{hd['arcs']:,}` arcs (`{hd.get('arcs_per_junction')}`/jct)")
            if hd.get("tree_depth_max") is not None:
                hb.append(f"depth max `{hd['tree_depth_max']}` (mean `{hd.get('tree_depth_mean')}`)")
            if hd.get("pool_s") is not None:
                hb.append(f"`{hd.get('pool_profiles')}` scalars in `{hd['pool_s']:.2f} s`")
            if hd.get("distance_s") is not None:
                hb.append(f"`SWDIST01` in `{hd['distance_s']:.2f} s`")
            if hb:
                lines.append(f"- **Hierarchy breakdown:** {', '.join(hb)}")
            for tt in hd.get("turn_tables") or []:
                ts = tt.get("seconds") or {}
                hot_s = f", hot `{tt['hot_mb']:.2f} MB`" if tt.get("hot_mb") is not None else ""
                lines.append(
                    f"  - `.tt` `{tt.get('profile')}` (`SWTTCH0{tt.get('format')}`): `{tt.get('total_s', 0.0):.2f} s` "
                    f"(BU `{ts.get('bottom_up', 0.0):.2f} s`, perfect `{ts.get('perfect', 0.0):.2f} s`, "
                    f"pack `{ts.get('pack', 0.0):.2f} s`), `{tt.get('file_mb', 0.0):.2f} MB`{hot_s}"
                )
            lines.append("")

    srv = report.get("server", {})
    if disk or srv:
        lines.append("| Footprint / Runtime Metric | Value |")
        lines.append("|---|---:|")
        comps = disk.get("components_mb", {})
        for label, key in (
            ("Base graph (`.swmap`)", "graph_swmap"),
            ("Areas (`.areas`)", "areas"),
            ("Street character (`.char`)", "character"),
            ("Hierarchy (`.hier`)", "hierarchy"),
            ("Distance sidecar (`.hier.dist`)", "distance"),
            ("Scalar weights (`.hier.<hash>`)", "weights"),
            ("Turn-Table CCH (`.tt`)", "turn_tables"),
            ("Transit timetable (`.transit`)", "transit"),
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

    def _render_bucketed_table(title: str, data_map: dict[str, Any]) -> None:
        if not data_map:
            return
        lines.append(f"### {title}")
        lines.append("")
        lines.append(
            "| Workload | Bucket | Trips | First-Pass p50 | Warm p50 | Warm p95 | Warm p99 | Median Work |"
        )
        lines.append("|---|---|---:|---:|---:|---:|---:|---:|")
        for name, data in data_map.items():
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

    def _render_batch_table(title: str, data_map: dict[str, Any]) -> None:
        if not data_map:
            return
        rows_added = False
        buf: list[str] = [
            f"### {title}",
            "",
            "| Workload | Cases | First-Pass p50 | Warm p50 | Warm p95 | Warm p99 | Median Work |",
            "|---|---:|---:|---:|---:|---:|---:|",
        ]
        for name, data in data_map.items():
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
            buf.append(
                f"| `{name}`{note} | {cases} | {_fmt_ms(fp, 'p50_ms')} | "
                f"{_fmt_ms(w, 'p50_ms', bold=True)} | {_fmt_ms(w, 'p95_ms')} | "
                f"{_fmt_ms(w, 'p99_ms')} | {_fmt_work(w)} |"
            )
            rows_added = True
        if rows_added:
            lines.extend(buf)
            lines.append("")

    _render_bucketed_table("Routing Latency (Persistent HTTP/1.1 Loopback)", report.get("routes", {}))
    _render_bucketed_table(
        "Zero-Touch Certificates & Continuous Parametric Workloads (3.5.4–3.6.0)",
        report.get("workloads_toggles", {}),
    )
    _render_batch_table("3.4.0 Endpoint Workloads (Warm HTTP/1.1 Loopback)", report.get("workloads_34", {}))
    _render_batch_table("3.5.0–3.6.0 Extended Workloads (Warm HTTP/1.1 Loopback)", report.get("workloads_36", {}))

    return "\n".join(lines).rstrip() + "\n"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default="target/release/sidewinder", help="Path to sidewinder binary")
    ap.add_argument("--pbf", help="Input .osm.pbf extract to build and benchmark")
    ap.add_argument("--graph", help="Existing .swmap graph to serve and benchmark (skips build)")
    ap.add_argument("--dem", help="Optional Copernicus DEM directory (with --pbf)")
    ap.add_argument("--gtfs", help="Optional GTFS .zip or directory (builds .transit with --pbf and runs /v1/transit workloads)")
    ap.add_argument("--transit-date", help="Optional YYYY-MM-DD service date for GTFS build and /v1/transit queries (default: today UTC)")
    ap.add_argument("--transit-depart", help="Optional ISO-8601 departAt timestamp with offset for /v1/transit (default: <transit-date>T15:00:00Z)")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--warmup", type=int, default=1, help="Warmup passes per workload before timed passes")
    ap.add_argument("--repeat", type=int, default=5, help="Timed HTTP runs per trip/case per workload")
    ap.add_argument(
        "--profiles",
        default="bike:safer,bike:direct,car:fastest,walk:chill",
        help="Comma-separated mode:profile list",
    )
    ap.add_argument("--format", type=int, choices=[4, 5], default=5, help="Graph format version (default: 5 = SWMAP005)")
    ap.add_argument("--customize", default="safer,direct,explore,walk-chill,walk-direct,car", help="Comma-separated scalar CCH profiles")
    ap.add_argument(
        "--turn-tables",
        default="safer-parametric,direct,car",
        help="Comma-separated Turn-Table CCH profiles (empty to disable; use safer,direct,car for 3.4.0 continuity)",
    )
    ap.add_argument(
        "--tt-format",
        type=int,
        choices=[0, 1, 2, 3],
        default=3,
        help="Turn-table format: 0=off (pure-scalar A*), 1=SWTTCH01, 2=SWTTCH02, 3=SWTTCH03 parametric + SWTTCH02 scalar",
    )
    ap.add_argument("--tt-hot-min", type=int, default=512, help="SWTTCH02/SWTTCH03 hot-prefix subtree threshold")
    ap.add_argument("--keep-down", action="store_true", help="Keep downward topology in .hier (default omits it with --no-down)")
    ap.add_argument("--no-distance", action="store_true", help="Skip building SWDIST01 physical-distance sidecar")
    ap.add_argument("--no-character", action="store_true", help="Skip building SWCHAR01 street-character sidecar (.char)")
    ap.add_argument("--threads", type=int, help="Optional thread count for hierarchy build")
    ap.add_argument("--workers", type=int, help="Optional search worker thread count for `sidewinder serve`")
    ap.add_argument("--lazy-weights", action="store_true", help="Pass --lazy-weights to `sidewinder serve`")
    ap.add_argument("--skip-toggles", action="store_true", help="Skip 3.5.4–3.6.0 zero-touch toggle & continuous SWTTCH03 workloads")
    ap.add_argument("--skip-extended", action="store_true", help="Skip 3.4.0 and 3.5.0–3.6.0 extended endpoint workloads")
    ap.add_argument("--skip-36", action="store_true", help="Skip 3.5.0–3.6.0 extended endpoint workloads (keeps 3.4.0 workloads)")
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
    medium_trips = [t for t in parsed_trips if 15_000.0 <= t[2] < 150_000.0]
    walk_trips = [t for t in parsed_trips if t[2] <= 6_000.0]
    transit_date = args.transit_date or datetime.now(timezone.utc).strftime("%Y-%m-%d")
    transit_depart = args.transit_depart or f"{transit_date}T15:00:00Z"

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
            use_character = not args.no_character

            build_config = {
                "format": args.format,
                "no_down": use_no_down,
                "customize": cust_list,
                "turn_tables": tt_list,
                "tt_format": args.tt_format if tt_list else 0,
                "tt_hot_min": args.tt_hot_min if (tt_list and args.tt_format in (2, 3)) else None,
                "distance": use_distance,
                "character": use_character,
                "gtfs": bool(args.gtfs),
                "dem": bool(args.dem),
                "threads": args.threads,
                "workers": args.workers,
                "lazy_weights": args.lazy_weights,
            }

            total_stages = 3 + (1 if use_character else 0) + (1 if args.gtfs else 0)
            stage_idx = 0

            build_cmd = [
                bin_path, "build",
                "--pbf", str(pbf_path),
                "--region", "bench",
                "--format", str(args.format),
                "--out", str(map_path),
            ]
            if args.dem:
                build_cmd.extend(["--dem", args.dem])

            stage_idx += 1
            print(f"==> [{stage_idx}/{total_stages}] Building SWMAP00{args.format} graph from {pbf_path.name} ...")
            t_build, rss_build, _, _ = run_timed_with_rss(build_cmd)

            stage_idx += 1
            print(f"==> [{stage_idx}/{total_stages}] Computing areas ...")
            t_areas, rss_areas, _, _ = run_timed_with_rss(
                [bin_path, "areas", "--graph", str(map_path), "--pbf", str(pbf_path)]
            )

            t_char: float | None = None
            rss_char: float | None = None
            if use_character:
                stage_idx += 1
                print(f"==> [{stage_idx}/{total_stages}] Computing street character (SWCHAR01) ...")
                t_char, rss_char, _, _ = run_timed_with_rss(
                    [bin_path, "character", "--graph", str(map_path), "--pbf", str(pbf_path)]
                )

            hier_cmd = [bin_path, "hierarchy", "--graph", str(map_path)]
            if use_no_down:
                hier_cmd.append("--no-down")
            if cust_list:
                hier_cmd.extend(["--customize", ",".join(cust_list)])
            if tt_list:
                hier_cmd.extend(["--turn-tables", ",".join(tt_list), "--tt-format", str(args.tt_format)])
                if args.tt_format in (2, 3):
                    hier_cmd.extend(["--tt-hot-min", str(args.tt_hot_min)])
            if use_distance:
                hier_cmd.append("--distance")
            if args.threads:
                hier_cmd.extend(["--threads", str(args.threads)])

            stage_idx += 1
            print(f"==> [{stage_idx}/{total_stages}] Building hierarchy and sidecars ...")
            t_hier, rss_hier, hier_stdout, _ = run_timed_with_rss(hier_cmd)
            hier_details = summarize_hierarchy_details(parse_hierarchy_json(hier_stdout))

            t_transit: float | None = None
            rss_transit: float | None = None
            if args.gtfs:
                gtfs_path = Path(args.gtfs).resolve()
                if not gtfs_path.exists():
                    sys.stderr.write(f"error: GTFS path not found: {gtfs_path}\n")
                    return 1
                stage_idx += 1
                print(f"==> [{stage_idx}/{total_stages}] Building transit timetable from {gtfs_path.name} ...")
                t_transit, rss_transit, _, _ = run_timed_with_rss(
                    [
                        bin_path,
                        "transit",
                        "build",
                        "--gtfs",
                        str(gtfs_path),
                        "--graph",
                        str(map_path),
                        "--date",
                        transit_date,
                    ]
                )

            rss_vals = [r for r in (rss_build, rss_areas, rss_char, rss_hier, rss_transit) if r is not None]
            core_s = t_build + t_areas + t_hier
            total_s = core_s + (t_char or 0.0) + (t_transit or 0.0)
            build_report = {
                "build": {"seconds": round(t_build, 3), "peak_rss_mb": rss_build},
                "areas": {"seconds": round(t_areas, 3), "peak_rss_mb": rss_areas},
                "hierarchy": {"seconds": round(t_hier, 3), "peak_rss_mb": rss_hier},
                "total_core_s": round(core_s, 3),
                "total_s": round(total_s, 3),
                "peak_rss_mb": round(max(rss_vals), 1) if rss_vals else None,
            }
            if t_char is not None:
                build_report["character"] = {"seconds": round(t_char, 3), "peak_rss_mb": rss_char}
            if t_transit is not None:
                build_report["transit"] = {"seconds": round(t_transit, 3), "peak_rss_mb": rss_transit}
            if hier_details is not None:
                build_report["hierarchy_details"] = hier_details
            dataset_path = pbf_path
        else:
            map_path = Path(args.graph).resolve()
            if not map_path.is_file():
                sys.stderr.write(f"error: graph file not found: {map_path}\n")
                return 1
            dataset_path = map_path
            if args.workers is not None or args.lazy_weights:
                build_config = {
                    "workers": args.workers,
                    "lazy_weights": args.lazy_weights,
                }

        has_char = Path(f"{map_path}.char").is_file()
        has_transit = Path(f"{map_path}.transit").is_file()

        info_proc = subprocess.run([bin_path, "info", "--graph", str(map_path)], capture_output=True, text=True)
        graph_info = parse_graph_info(info_proc.stdout) if info_proc.returncode == 0 else {}
        disk_report = classify_disk_footprint(map_path)

        port = pick_port()
        env = dict(os.environ)
        env.pop("SIDEWINDER_API_KEYS", None)
        serve_cmd = [bin_path, "serve", "--graph", str(map_path), "--host", "127.0.0.1", "--port", str(port)]
        if has_transit:
            serve_cmd.append("--transit")
        if args.lazy_weights:
            serve_cmd.append("--lazy-weights")
        if args.workers is not None:
            serve_cmd.extend(["--workers", str(args.workers)])

        t_start = time.perf_counter()
        server = subprocess.Popen(
            serve_cmd,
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

            load_avg_start = get_load_avg()

            # 1. Built-in profiles (default + slim) & custom profiles (3.4.0 continuity keys)
            profile_specs = [tuple(p.split(":", 1)) for p in args.profiles.split(",") if ":" in p]
            route_results: dict[str, Any] = {}
            slim_opts = {
                "geometry": "polyline",
                "classes": False,
                "infra": False,
                "crossings": False,
                "summary": False,
            }

            print("\n==> Benchmarking core routing workloads ...")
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

            # Custom per-request profiles (exact 3.4.0 continuity keys)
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

            # 2. Zero-touch Turn-Table certificates & continuous SWTTCH03 workloads (3.5.4–3.6.0)
            workloads_toggles: dict[str, Any] = {}
            if not args.skip_toggles:
                print("==> Benchmarking zero-touch certificates & continuous parametric SWTTCH03 ...")
                workloads_toggles["bike/safer (detour=0.65, continuous d)"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "bike", "profile": "safer", "preferences": {"detour": 0.65}},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                workloads_toggles["car/fastest + avoidTolls"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "car", "profile": "fastest", "modifiers": {"avoidTolls": True}},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                workloads_toggles["car/fastest + avoidFerries"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "car", "profile": "fastest", "modifiers": {"avoidFerries": True}},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                workloads_toggles["bike/safer + newRider"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "bike", "profile": "safer", "modifiers": {"newRider": True}},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                workloads_toggles["car/no-highways"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "car", "profile": "no-highways"},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                workloads_toggles["bike/custom (direct, busy=0.3)"] = benchmark_route_workload(
                    client,
                    parsed_trips,
                    {"mode": "bike", "profile": "direct", "preferences": {"busy": 0.3}},
                    warmup=args.warmup,
                    repeat=args.repeat,
                )

                off_avoid_cases: list[tuple[str, dict[str, Any], float]] = []
                for name, pts, dist_m in parsed_trips:
                    ring = build_off_route_avoid_polygon(pts)
                    off_avoid_cases.append(
                        (
                            name,
                            {
                                "waypoints": pts,
                                "mode": "bike",
                                "profile": "safer",
                                "avoid": [{"id": "off-route", "polygon": ring, "hard": True}],
                            },
                            dist_m,
                        )
                    )
                on_avoid_cases, on_avoid_hard_cases, heading_cases = build_baseline_derived_toggle_cases(
                    client, parsed_trips
                )

                workloads_toggles["bike/safer + off-route avoid"] = benchmark_route_payloads(
                    client,
                    off_avoid_cases,
                    warmup=args.warmup,
                    repeat=args.repeat,
                )
                if on_avoid_cases:
                    workloads_toggles["bike/safer + on-route avoid"] = benchmark_route_payloads(
                        client,
                        on_avoid_cases,
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )
                if on_avoid_hard_cases:
                    workloads_toggles["bike/safer + on-route avoid (hard)"] = benchmark_route_payloads(
                        client,
                        on_avoid_hard_cases,
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )
                if heading_cases:
                    workloads_toggles["bike/safer (heading)"] = benchmark_route_payloads(
                        client,
                        heading_cases,
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )

            # 3. 3.4.0 endpoint workloads (exact continuity keys)
            workloads_34: dict[str, Any] = {}
            workloads_36: dict[str, Any] = {}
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

                # 4. 3.5.0–3.6.0 extended workloads
                if not args.skip_36:
                    print("==> Benchmarking 3.5.0–3.6.0 workloads (multi-stop, detours, budget, loop, snap, character, transit) ...")
                    if len(urban_pts) >= 4:
                        side = min(10, len(urban_pts))
                        origs = urban_pts[:side]
                        dests = urban_pts[:side]
                        workloads_36[f"matrix {side}x{side} (bike/safer, 15m)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/matrix",
                            [
                                {
                                    "origins": origs,
                                    "destinations": dests,
                                    "mode": "bike",
                                    "profile": "safer",
                                    "maxDuration": 900,
                                }
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                    bike_chains = build_multi_stop_chains(urban_pts, legs=4, max_chains=4)
                    if bike_chains:
                        workloads_36["route multi-stop 4-leg (bike/custom)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/route",
                            [
                                {
                                    "waypoints": ch,
                                    "mode": "bike",
                                    "profile": "safer",
                                    "preferences": {"parks": 1.8, "busy": 0.3, "hills": 0.45},
                                }
                                for ch in bike_chains
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                    walk_chains = build_multi_stop_chains(urban_pts, legs=4, max_chains=4, max_leg_m=5_000.0)
                    if walk_chains:
                        workloads_36["route multi-stop 4-leg (walk/chill)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/route",
                            [{"waypoints": ch, "mode": "walk", "profile": "chill"} for ch in walk_chains],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                    # Budgeted /v1/route (parallel ladder waves)
                    workloads_36["route budget (bike comfort +300s)"] = benchmark_endpoint_batch(
                        client,
                        "/v1/route",
                        [
                            {
                                "waypoints": pts,
                                "mode": "bike",
                                "optimize": "comfort",
                                "budget": {"extraDuration": 300},
                            }
                            for _, pts, _ in short_trips[:6]
                        ],
                        warmup=args.warmup,
                        repeat=args.repeat,
                    )

                    # Regional /v1/tradeoffs (medium 15-150 km trips when present)
                    if medium_trips:
                        workloads_36["tradeoffs regional (bike comfort frontier)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/tradeoffs",
                            [
                                {
                                    "waypoints": pts,
                                    "mode": "bike",
                                    "optimize": "comfort",
                                    "maxExtraDuration": 1800,
                                    "maxOptions": 5,
                                }
                                for _, pts, _ in medium_trips
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                    # /v1/detours (up to 20 candidate stops)
                    if len(urban_pts) >= 4:
                        detour_from = urban_pts[0]
                        detour_to = urban_pts[-1]
                        detour_stops = urban_pts[1 : min(len(urban_pts) - 1, 21)]
                        if not detour_stops:
                            detour_stops = urban_pts[1:2]
                        for mode, prof in (("bike", "safer"), ("car", "fastest")):
                            workloads_36[f"detours {len(detour_stops)}-stop ({mode}/{prof})"] = benchmark_endpoint_batch(
                                client,
                                "/v1/detours",
                                [
                                    {
                                        "from": detour_from,
                                        "to": detour_to,
                                        "stops": detour_stops,
                                        "mode": mode,
                                        "profile": prof,
                                        "maxExtraDuration": 600,
                                    }
                                ],
                                warmup=args.warmup,
                                repeat=args.repeat,
                            )

                    # /v1/loop (scale target distance sensibly for small fixtures vs cities)
                    if iso_anchors:
                        cluster_span = max(
                            (haversine_m(iso_anchors[0], p) for p in urban_pts),
                            default=1500.0,
                        )
                        loop_dist = 5000 if cluster_span >= 4000.0 else 1500
                        workloads_36[f"loop {loop_dist // 1000 if loop_dist >= 2000 else loop_dist}{'km' if loop_dist >= 2000 else 'm'} (bike/safer)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/loop",
                            [
                                {"from": pt, "mode": "bike", "profile": "safer", "distance": loop_dist}
                                for pt in iso_anchors
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                    # /v1/snap (heading-aware: pick up to 10 snappable urban points so plaza/park centers don't spuriously 422)
                    snap_payloads: list[dict[str, Any]] = []
                    for pt in urban_pts:
                        cand = {
                            "point": pt,
                            "mode": "bike",
                            "profile": "safer",
                            "maxDistance": 50.0,
                            "heading": 45.0,
                            "headingTolerance": 50.0,
                        }
                        try:
                            client.post_json("/v1/snap", cand)
                            snap_payloads.append(cand)
                            if len(snap_payloads) >= 10:
                                break
                        except HttpError:
                            continue
                    if snap_payloads:
                        workloads_36["snap heading (bike/safer)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/snap",
                            snap_payloads,
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                    # Street-character (SWCHAR01) workloads when .char is loaded
                    if has_char and iso_anchors:
                        workloads_36["corridors 20m (bike/safer)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/corridors",
                            [
                                {"from": pt, "mode": "bike", "profile": "safer", "maxDuration": 1200, "limit": 8}
                                for pt in iso_anchors
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                        workloads_36["corridors 20m + at (walk/chill)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/corridors",
                            [
                                {
                                    "from": pt,
                                    "mode": "walk",
                                    "profile": "chill",
                                    "maxDuration": 1200,
                                    "at": f"{transit_date}T19:30",
                                    "limit": 8,
                                }
                                for pt in iso_anchors
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                        workloads_36["route budget character (bike vibrant +300s)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/route",
                            [
                                {
                                    "waypoints": pts,
                                    "mode": "bike",
                                    "optimize": "vibrant",
                                    "budget": {"extraDuration": 300},
                                }
                                for _, pts, _ in short_trips[:6]
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )
                        workloads_36["tradeoffs character (bike vibrant frontier)"] = benchmark_endpoint_batch(
                            client,
                            "/v1/tradeoffs",
                            [
                                {
                                    "waypoints": pts,
                                    "mode": "bike",
                                    "optimize": "vibrant",
                                    "maxExtraDuration": 600,
                                    "maxOptions": 5,
                                }
                                for _, pts, _ in short_trips[:6]
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

                    # Public transit (SWTRNS04) workloads when .transit is loaded
                    if has_transit and short_trips:
                        tr_trips = short_trips[:6]
                        for mode in ("walk", "bike"):
                            workloads_36[f"transit ({mode})"] = benchmark_endpoint_batch(
                                client,
                                "/v1/transit",
                                [
                                    {
                                        "from": pts[0],
                                        "to": pts[-1],
                                        "mode": mode,
                                        "departAt": transit_depart,
                                    }
                                    for _, pts, _ in tr_trips
                                ],
                                warmup=args.warmup,
                                repeat=args.repeat,
                            )
                        workloads_36["transit last-departure"] = benchmark_endpoint_batch(
                            client,
                            "/v1/transit/last-departure",
                            [
                                {
                                    "from": pts[0],
                                    "to": pts[-1],
                                    "serviceDay": transit_date,
                                }
                                for _, pts, _ in tr_trips
                            ],
                            warmup=args.warmup,
                            repeat=args.repeat,
                        )

            load_avg_end = get_load_avg()
            warn_high_load(load_avg_start, load_avg_end)
            warm_rss = process_rss_mb(server.pid)

        report: dict[str, Any] = {
            "schema_version": 3,
            "timestamp_utc": utc_now_iso(),
            "machine": machine_meta,
            "load_avg_start": load_avg_start,
            "load_avg_end": load_avg_end,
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
            "workloads_toggles": workloads_toggles,
            "workloads_34": workloads_34,
            "workloads_36": workloads_36,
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
