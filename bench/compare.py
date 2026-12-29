#!/usr/bin/env python3
"""Clean-room multi-engine routing, matrix, and isochrone comparator.

Queries a local Sidewinder server alongside optional local OSS GraphHopper 11.1,
Valhalla, and/or OSRM servers on identical trip pairs, dynamic on-route avoids,
urban travel-time matrices, or multi-band isochrones over persistent HTTP/1.1
keep-alive connections. In route mode, evaluates every engine's returned
polyline through Sidewinder's `POST /v1/annotate` endpoint so all engines are
measured by the exact same street busyness, bike-infra, and unsignaled-crossing
ruler.

Reports both aggregate and distance-bucketed (`short`, `medium`, `long`) latency
and quality summaries, with optional Markdown (`--markdown`) and JSON (`--out`)
output. Standard library only.
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.parse
from pathlib import Path
from typing import Any, Callable

from _common import (
    KeepAliveClient,
    collect_machine_metadata,
    distance_bucket,
    haversine_m,
    percentile,
    select_urban_cluster,
    span_distance_m,
    square_polygon_m,
    utc_now_iso,
)

BUCKET_ORDER = ("short", "medium", "long")
BUCKET_LABELS = {
    "short": "Short (<15 km)",
    "medium": "Medium (15-150 km)",
    "long": "Long (>=150 km)",
}


def decode_polyline(encoded: str, precision: int = 6) -> list[list[float]]:
    scale = 10.0 ** precision
    coords: list[list[float]] = []
    idx = lat = lon = 0
    while idx < len(encoded):
        for axis in range(2):
            shift = result = 0
            while True:
                b = ord(encoded[idx]) - 63
                idx += 1
                result |= (b & 0x1F) << shift
                shift += 5
                if b < 0x20:
                    break
            delta = ~(result >> 1) if (result & 1) else (result >> 1)
            if axis == 0:
                lat += delta
            else:
                lon += delta
        coords.append([lon / scale, lat / scale])
    return coords


def parse_int_list(values: list[str] | None, default: list[int]) -> list[int]:
    if not values:
        return list(default)
    out: list[int] = []
    for item in values:
        for part in item.split(","):
            part = part.strip()
            if part:
                out.append(int(part))
    return out or list(default)


def merge_gh_avoid_custom_model(
    base_model: dict[str, Any] | None,
    lon: float,
    lat: float,
    radius_m: float,
) -> dict[str, Any]:
    """Merge an on-route `avoid_zone` polygon exclusion into a GraphHopper `custom_model`."""
    model: dict[str, Any] = json.loads(json.dumps(base_model)) if base_model is not None else {}
    ring = square_polygon_m(lon, lat, radius_m)
    avoid_feature = {
        "type": "Feature",
        "id": "avoid_zone",
        "geometry": {
            "type": "Polygon",
            "coordinates": [ring],
        },
        "properties": {},
    }
    areas = model.get("areas")
    if isinstance(areas, dict) and isinstance(areas.get("features"), list):
        areas["features"] = [f for f in areas["features"] if f.get("id") != "avoid_zone"] + [avoid_feature]
        areas.setdefault("type", "FeatureCollection")
    else:
        model["areas"] = {
            "type": "FeatureCollection",
            "features": [avoid_feature],
        }
    priority = list(model.get("priority") or [])
    priority.append({"if": "in_avoid_zone", "multiply_by": "0"})
    model["priority"] = priority
    return model


def query_sidewinder(
    client: KeepAliveClient,
    pts: list[list[float]],
    mode: str,
    profile: str,
    slim: bool,
    preferences: dict[str, Any] | None = None,
    modifiers: dict[str, Any] | None = None,
    avoid: list[dict[str, Any]] | None = None,
) -> tuple[list[list[float]], float, float]:
    payload: dict[str, Any] = {"waypoints": pts, "mode": mode, "profile": profile}
    if preferences:
        payload["preferences"] = preferences
    if modifiers:
        payload["modifiers"] = modifiers
    if avoid:
        payload["avoid"] = avoid
    if slim:
        payload.update(
            {
                "geometry": "polyline",
                "classes": False,
                "infra": False,
                "crossings": False,
                "summary": False,
            }
        )
    body, ms = client.post_json("/v1/route", payload)
    geom = body["geometry"]
    if isinstance(geom, str):
        coords = decode_polyline(geom, precision=5)
    else:
        coords = [[c[0], c[1]] for c in geom["coordinates"]]
    return coords, float(body["distance"]), ms


def query_graphhopper(
    client: KeepAliveClient,
    pts: list[list[float]],
    mode: str,
    gh_profile: str | None,
    ch_disable: bool = False,
    custom_model: dict[str, Any] | None = None,
) -> tuple[list[list[float]], float, float]:
    profile = gh_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "car")
    if ch_disable or custom_model is not None:
        payload: dict[str, Any] = {
            "points": [[lon, lat] for lon, lat in pts],
            "profile": profile,
            "points_encoded": True,
            "instructions": True,
            "ch.disable": True,
        }
        if custom_model is not None:
            payload["custom_model"] = custom_model
        body, ms = client.post_json("/route", payload)
    else:
        params = [("profile", profile), ("points_encoded", "true"), ("instructions", "true")]
        for lon, lat in pts:
            params.append(("point", f"{lat},{lon}"))
        body, ms = client.get_json(f"/route?{urllib.parse.urlencode(params)}")
    path = body["paths"][0]
    coords = decode_polyline(path["points"], precision=5)
    return coords, float(path["distance"]), ms


def query_valhalla(
    client: KeepAliveClient,
    pts: list[list[float]],
    mode: str,
    costing_options: dict[str, Any] | None = None,
    exclude_locations: list[dict[str, float]] | None = None,
) -> tuple[list[list[float]], float, float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    payload: dict[str, Any] = {
        "locations": [{"lon": lon, "lat": lat} for lon, lat in pts],
        "costing": costing,
        "units": "kilometers",
    }
    if costing_options:
        payload["costing_options"] = {costing: costing_options}
    if exclude_locations:
        payload["exclude_locations"] = exclude_locations
    body, ms = client.post_json("/route", payload)
    coords: list[list[float]] = []
    for leg in body["trip"]["legs"]:
        pts_leg = decode_polyline(leg["shape"], precision=6)
        coords.extend(pts_leg[1:] if coords else pts_leg)
    dist_m = float(body["trip"]["summary"]["length"]) * 1000.0
    return coords, dist_m, ms


def query_osrm(
    client: KeepAliveClient,
    pts: list[list[float]],
    mode: str,
    osrm_profile: str | None = None,
) -> tuple[list[list[float]], float, float]:
    profile = osrm_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "driving")
    coord_str = ";".join(f"{lon},{lat}" for lon, lat in pts)
    body, ms = client.get_json(f"/route/v1/{profile}/{coord_str}?overview=full&steps=true")
    route = body["routes"][0]
    coords = decode_polyline(route["geometry"], precision=5)
    return coords, float(route["distance"]), ms


def query_sidewinder_matrix(
    client: KeepAliveClient,
    origins: list[list[float]],
    destinations: list[list[float]],
    mode: str,
    profile: str,
    max_duration: int,
    *,
    one_to_many: bool = False,
    preferences: dict[str, Any] | None = None,
    modifiers: dict[str, Any] | None = None,
) -> tuple[dict[str, Any], float]:
    if one_to_many and len(origins) == 1:
        payload: dict[str, Any] = {
            "from": origins[0],
            "to": destinations,
            "mode": mode,
            "profile": profile,
            "maxDuration": max_duration,
        }
    else:
        payload = {
            "origins": origins,
            "destinations": destinations,
            "mode": mode,
            "profile": profile,
            "maxDuration": max_duration,
        }
    if preferences:
        payload["preferences"] = preferences
    if modifiers:
        payload["modifiers"] = modifiers
    return client.post_json("/v1/matrix", payload)


def query_osrm_matrix(
    client: KeepAliveClient,
    origins: list[list[float]],
    destinations: list[list[float]],
    mode: str,
    osrm_profile: str | None = None,
) -> tuple[dict[str, Any], float]:
    profile = osrm_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "driving")
    if origins == destinations:
        all_pts = origins
        src_idx = ";".join(str(i) for i in range(len(origins)))
        dst_idx = src_idx
    else:
        all_pts = [*origins, *destinations]
        src_idx = ";".join(str(i) for i in range(len(origins)))
        dst_idx = ";".join(str(len(origins) + i) for i in range(len(destinations)))
    coord_str = ";".join(f"{lon},{lat}" for lon, lat in all_pts)
    return client.get_json(
        f"/table/v1/{profile}/{coord_str}?sources={src_idx}&destinations={dst_idx}&annotations=duration,distance"
    )


def query_valhalla_matrix(
    client: KeepAliveClient,
    origins: list[list[float]],
    destinations: list[list[float]],
    mode: str,
    costing_options: dict[str, Any] | None = None,
) -> tuple[dict[str, Any], float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    payload: dict[str, Any] = {
        "sources": [{"lon": lon, "lat": lat} for lon, lat in origins],
        "targets": [{"lon": lon, "lat": lat} for lon, lat in destinations],
        "costing": costing,
    }
    if costing_options:
        payload["costing_options"] = {costing: costing_options}
    return client.post_json("/sources_to_targets", payload)


def query_sidewinder_isochrone(
    client: KeepAliveClient,
    anchor: list[float],
    mode: str,
    profile: str,
    bands: list[int],
    direction: str = "from",
    preferences: dict[str, Any] | None = None,
    modifiers: dict[str, Any] | None = None,
) -> tuple[dict[str, Any], float]:
    payload: dict[str, Any] = {
        "from": anchor,
        "direction": direction,
        "mode": mode,
        "profile": profile,
        "bands": bands,
    }
    if preferences:
        payload["preferences"] = preferences
    if modifiers:
        payload["modifiers"] = modifiers
    return client.post_json("/v1/isochrone", payload)


def query_valhalla_isochrone(
    client: KeepAliveClient,
    anchor: list[float],
    mode: str,
    bands: list[int],
    direction: str = "from",
    costing_options: dict[str, Any] | None = None,
) -> tuple[dict[str, Any], float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    contours = [{"time": round(b / 60.0, 2) if (b % 60) else b // 60} for b in bands]
    payload: dict[str, Any] = {
        "locations": [{"lon": anchor[0], "lat": anchor[1]}],
        "costing": costing,
        "contours": contours,
        "polygons": True,
        "reverse": direction == "to",
    }
    if costing_options:
        payload["costing_options"] = {costing: costing_options}
    return client.post_json("/isochrone", payload)


def query_graphhopper_isochrone(
    client: KeepAliveClient,
    anchor: list[float],
    mode: str,
    gh_profile: str | None,
    bands: list[int],
    direction: str = "from",
) -> tuple[dict[str, Any], float]:
    profile = gh_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "car")
    params = [
        ("point", f"{anchor[1]},{anchor[0]}"),
        ("profile", profile),
        ("time_limit", str(max(bands))),
        ("buckets", str(len(bands))),
        ("reverse_flow", "true" if direction == "to" else "false"),
    ]
    return client.get_json(f"/isochrone?{urllib.parse.urlencode(params)}")


def score_line_via_annotate(
    sw_client: KeepAliveClient,
    coords: list[list[float]],
    mode: str,
) -> dict[str, Any]:
    ann, _ = sw_client.post_json("/v1/annotate", {"line": coords, "mode": mode})
    total = sum(haversine_m(coords[i], coords[i + 1]) for i in range(len(coords) - 1))
    busy_m = 0.0
    moderate_m = 0.0
    prot = 0.0

    summary = ann.get("summary")
    if isinstance(summary, dict) and isinstance(summary.get("traffic"), dict):
        tr = summary["traffic"]
        busy_val = tr.get("busy")
        mod_val = tr.get("moderate")
        busy_m = float(busy_val.get("meters", 0.0)) if isinstance(busy_val, dict) else float(busy_val or 0.0)
        moderate_m = float(mod_val.get("meters", 0.0)) if isinstance(mod_val, dict) else float(mod_val or 0.0)
    else:
        for span in ann.get("classes", []):
            if isinstance(span, list) and len(span) >= 4:
                lvl = span[3]
                if lvl == "busy":
                    busy_m += span_distance_m(coords, int(span[0]), int(span[1]))
                elif lvl == "moderate":
                    moderate_m += span_distance_m(coords, int(span[0]), int(span[1]))

    for span in ann.get("infra", []):
        if isinstance(span, list) and len(span) >= 3 and span[2] in ("path", "protected"):
            prot += span_distance_m(coords, int(span[0]), int(span[1]))
    crossings = ann.get("crossings", [])
    unlit = sum(1 for c in crossings if not c.get("light"))
    return {
        "line_m": total,
        "busy_m": busy_m,
        "moderate_m": moderate_m,
        "protected_m": prot,
        "crossings": len(crossings),
        "unlit_crossings": unlit,
        "matched": float(ann.get("matched", 0.0)),
    }


def render_compare_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    mode = report.get("mode", "bike")
    profile = report.get("profile", "safer")
    extra = ""
    if report.get("avoid_on_route"):
        kind = "hard" if report.get("avoid_hard", True) else f"soft penalty={report.get('avoid_penalty')}s"
        extra = f", on-route avoid ({kind}, r={report.get('avoid_radius_m', 25.0):g}m)"
    lines.append(f"### Multi-Engine Comparison (`{mode}/{profile}`{extra}, `repeat={report.get('repeat')}`)")
    lines.append("")
    lines.append(
        "| Engine | OK | Dist km | Match % | Busy % | Prot % | Unsignalized crossings | p50 ms | p95 ms |"
    )
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    engines = report.get("engines", {})
    for label, d in engines.items():
        m_str = f"{d['matched_pct']:.1f}%" if d.get("matched_pct") is not None else "—"
        b_str = f"{d['busy_pct']:.1f}%" if d.get("busy_pct") is not None else "—"
        p_str = f"{d['protected_pct']:.1f}%" if d.get("protected_pct") is not None else "—"
        u_str = str(d["unlit_crossings"]) if d.get("unlit_crossings") is not None else "—"
        lines.append(
            f"| `{label}` | {d['ok']} | {d['total_km']:.1f} | {m_str} | {b_str} | {p_str} | "
            f"{u_str} | **{d['p50_ms']:.2f} ms** | {d['p95_ms']:.2f} ms |"
        )
    lines.append("")

    # Per-bucket latency table when multiple distance buckets are present
    present_buckets = [
        b for b in BUCKET_ORDER if any(b in (d.get("buckets") or {}) for d in engines.values())
    ]
    if len(present_buckets) > 1:
        lines.append("#### Latency by Distance Bucket (p50 / p95 ms)")
        lines.append("")
        hdr = "| Engine | " + " | ".join(BUCKET_LABELS[b] for b in present_buckets) + " |"
        sep = "|---|" + "|".join("---:" for _ in present_buckets) + "|"
        lines.append(hdr)
        lines.append(sep)
        for label, d in engines.items():
            cells: list[str] = []
            bmap = d.get("buckets") or {}
            for b in present_buckets:
                bd = bmap.get(b)
                if bd and bd.get("ok", 0) > 0:
                    cells.append(f"**{bd['p50_ms']:.2f}** / {bd['p95_ms']:.2f} ms")
                else:
                    cells.append("—")
            lines.append(f"| `{label}` | " + " | ".join(cells) + " |")
        lines.append("")

    return "\n".join(lines)


def render_matrix_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    mode = report.get("mode", "bike")
    profile = report.get("profile", "safer")
    lines.append(f"### Multi-Engine Matrix Comparison (`{mode}/{profile}`, `repeat={report.get('repeat')}`)")
    lines.append("")
    lines.append("| Workload | Engine | OK | Fail | p50 ms | p95 ms |")
    lines.append("|---|---|---:|---:|---:|---:|")
    for w_name, w_data in (report.get("workloads") or {}).items():
        for label, d in (w_data.get("engines") or {}).items():
            p50_s = f"**{d['p50_ms']:.2f} ms**" if d.get("ok", 0) > 0 else "—"
            p95_s = f"{d['p95_ms']:.2f} ms" if d.get("ok", 0) > 0 else "—"
            lines.append(
                f"| `{w_name}` | `{label}` | {d.get('ok', 0)} | {d.get('failed', 0)} | {p50_s} | {p95_s} |"
            )
    lines.append("")
    return "\n".join(lines)


def render_isochrone_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    mode = report.get("mode", "bike")
    profile = report.get("profile", "safer")
    direction = report.get("direction", "from")
    bands = report.get("bands") or [300, 600, 1200]
    band_str = "/".join(f"{b // 60}m" if b % 60 == 0 else f"{b}s" for b in bands)
    lines.append(
        f"### Multi-Engine Isochrone Comparison (`{mode}/{profile}`, `direction={direction}`, "
        f"bands `{band_str}`, `repeat={report.get('repeat')}`)"
    )
    lines.append("")
    lines.append("| Engine | Anchors | OK | Fail | p50 ms | p95 ms |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for label, d in (report.get("engines") or {}).items():
        p50_s = f"**{d['p50_ms']:.2f} ms**" if d.get("ok", 0) > 0 else "—"
        p95_s = f"{d['p95_ms']:.2f} ms" if d.get("ok", 0) > 0 else "—"
        lines.append(
            f"| `{label}` | {d.get('anchors', 0)} | {d.get('ok', 0)} | {d.get('failed', 0)} | {p50_s} | {p95_s} |"
        )
    lines.append("")
    return "\n".join(lines)


def _emit_outputs(
    report: dict[str, Any],
    md_renderer: Callable[[dict[str, Any]], str],
    markdown_path: str | None,
    out_path: str | None,
) -> None:
    if markdown_path:
        md = md_renderer(report)
        if markdown_path == "-":
            print("\n" + md)
        else:
            p = Path(markdown_path)
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(md)
            print(f"Wrote Markdown report to {markdown_path}")
    if out_path:
        p = Path(out_path)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(json.dumps(report, indent=2) + "\n")


def _run_matrix_mode(
    args: argparse.Namespace,
    trips: dict[str, list[list[float]]],
    sw_client: KeepAliveClient,
    clients: list[KeepAliveClient],
    sw_prefs: dict[str, Any] | None,
    sw_mods: dict[str, Any] | None,
    vh_opts: dict[str, Any] | None,
) -> int:
    durations = parse_int_list(args.matrix_durations, [args.max_duration])
    if any(d <= 0 for d in durations):
        sys.stderr.write("error: matrix durations must be positive integers\n")
        return 2
    if args.matrix_size < 1:
        sys.stderr.write("error: --matrix-size must be >= 1\n")
        return 2

    urban_pts = select_urban_cluster(trips)
    if len(urban_pts) < 2:
        sys.stderr.write("error: need at least 2 unique urban coordinates for --matrix mode\n")
        return 1

    sw_label = f"sidewinder/{args.profile}"
    engines: list[
        tuple[str, Callable[[list[list[float]], list[list[float]], int, bool], tuple[dict[str, Any], float]]]
    ] = [
        (
            sw_label,
            lambda origs, dests, max_dur, one_to_many: query_sidewinder_matrix(
                sw_client,
                origs,
                dests,
                args.mode,
                args.profile,
                max_dur,
                one_to_many=one_to_many,
                preferences=sw_prefs,
                modifiers=sw_mods,
            ),
        ),
    ]
    if args.graphhopper:
        sys.stderr.write(
            "note: skipping GraphHopper under --matrix (OSS GraphHopper does not provide a matrix endpoint)\n"
        )
    if args.valhalla:
        vh_client = KeepAliveClient(args.valhalla, timeout=60.0)
        clients.append(vh_client)
        engines.append(
            (
                "valhalla",
                lambda origs, dests, _max_dur, _one_to_many, c=vh_client: query_valhalla_matrix(
                    c, origs, dests, args.mode, vh_opts
                ),
            )
        )
    if args.osrm:
        osrm_client = KeepAliveClient(args.osrm, timeout=60.0)
        clients.append(osrm_client)
        engines.append(
            (
                "osrm",
                lambda origs, dests, _max_dur, _one_to_many, c=osrm_client: query_osrm_matrix(
                    c, origs, dests, args.mode, args.osrm_profile
                ),
            )
        )

    n_1xn = min(20, len(urban_pts) - 1)
    side = min(args.matrix_size, len(urban_pts))
    workloads: list[tuple[str, int, list[list[float]], list[list[float]], bool]] = []
    for dur in durations:
        workloads.append(
            (f"matrix 1x{n_1xn} ({dur}s)", dur, [urban_pts[0]], urban_pts[1 : 1 + n_1xn], True)
        )
        workloads.append(
            (f"matrix {side}x{side} ({dur}s)", dur, urban_pts[:side], urban_pts[:side], False)
        )

    print(f"{'Workload':<26} {'Engine':<22} {'OK':>4} {'Fail':>5} {'p50 ms':>9} {'p95 ms':>9}")
    print("-" * 80)
    workloads_out: dict[str, Any] = {}
    for w_name, max_dur, origs, dests, is_one_to_many in workloads:
        w_engines: dict[str, Any] = {}
        for label, fn in engines:
            for _ in range(max(0, args.warmup)):
                try:
                    fn(origs, dests, max_dur, is_one_to_many)
                except Exception:
                    pass
            samples: list[float] = []
            ok = failed = 0
            for _ in range(max(1, args.repeat)):
                try:
                    _, ms = fn(origs, dests, max_dur, is_one_to_many)
                    samples.append(ms)
                    ok += 1
                except Exception as exc:
                    failed += 1
                    sys.stderr.write(f"{label} {w_name}: {exc}\n")
            p50 = percentile(samples, 0.50)
            p95 = percentile(samples, 0.95)
            p50_s = f"{p50:>9.2f}" if ok > 0 else f"{'n/a':>9}"
            p95_s = f"{p95:>9.2f}" if ok > 0 else f"{'n/a':>9}"
            print(f"{w_name:<26} {label:<22} {ok:>4} {failed:>5} {p50_s} {p95_s}")
            w_engines[label] = {
                "ok": ok,
                "failed": failed,
                "p50_ms": round(p50, 3),
                "p95_ms": round(p95, 3),
                "samples_ms": [round(s, 3) for s in samples],
            }
        workloads_out[w_name] = {
            "max_duration": max_dur,
            "origins": len(origs),
            "destinations": len(dests),
            "engines": w_engines,
        }

    report: dict[str, Any] = {
        "timestamp_utc": utc_now_iso(),
        "machine": collect_machine_metadata(),
        "trips_file": str(args.trips),
        "benchmark": "matrix",
        "mode": args.mode,
        "profile": args.profile,
        "preferences": sw_prefs,
        "modifiers": sw_mods,
        "valhalla_options": vh_opts,
        "matrix_durations": durations,
        "matrix_size": side,
        "urban_points": len(urban_pts),
        "warmup": args.warmup,
        "repeat": args.repeat,
        "workloads": workloads_out,
    }
    _emit_outputs(report, render_matrix_markdown, args.markdown, args.out)
    return 0


def _run_isochrone_mode(
    args: argparse.Namespace,
    trips: dict[str, list[list[float]]],
    sw_client: KeepAliveClient,
    clients: list[KeepAliveClient],
    sw_prefs: dict[str, Any] | None,
    sw_mods: dict[str, Any] | None,
    vh_opts: dict[str, Any] | None,
) -> int:
    anchors = select_urban_cluster(trips)[:5]
    if not anchors:
        sys.stderr.write("error: need at least 1 urban coordinate for --isochrone mode\n")
        return 1
    bands = [300, 600, 1200]

    sw_label = f"sidewinder/{args.profile}"
    engines: list[tuple[str, Callable[[list[float]], tuple[dict[str, Any], float]]]] = [
        (
            sw_label,
            lambda pt: query_sidewinder_isochrone(
                sw_client,
                pt,
                args.mode,
                args.profile,
                bands,
                args.direction,
                sw_prefs,
                sw_mods,
            ),
        ),
    ]
    if args.valhalla:
        vh_client = KeepAliveClient(args.valhalla, timeout=60.0)
        clients.append(vh_client)
        engines.append(
            (
                "valhalla",
                lambda pt, c=vh_client: query_valhalla_isochrone(
                    c, pt, args.mode, bands, args.direction, vh_opts
                ),
            )
        )
    if args.graphhopper:
        gh_client = KeepAliveClient(args.graphhopper, timeout=60.0)
        clients.append(gh_client)
        engines.append(
            (
                "graphhopper",
                lambda pt, c=gh_client: query_graphhopper_isochrone(
                    c, pt, args.mode, args.gh_profile, bands, args.direction
                ),
            )
        )
    if args.osrm:
        sys.stderr.write(
            "note: skipping OSRM under --isochrone (OSRM does not provide an isochrone endpoint)\n"
        )

    print(f"{'Engine':<28} {'Anchors':>7} {'OK':>4} {'Fail':>5} {'p50 ms':>9} {'p95 ms':>9}")
    print("-" * 67)
    engines_out: dict[str, Any] = {}
    for label, fn in engines:
        for _ in range(max(0, args.warmup)):
            for pt in anchors:
                try:
                    fn(pt)
                except Exception:
                    pass
        samples: list[float] = []
        ok = failed = 0
        for _ in range(max(1, args.repeat)):
            for idx, pt in enumerate(anchors):
                try:
                    _, ms = fn(pt)
                    samples.append(ms)
                    ok += 1
                except Exception as exc:
                    failed += 1
                    sys.stderr.write(f"{label} anchor[{idx}]: {exc}\n")
        p50 = percentile(samples, 0.50)
        p95 = percentile(samples, 0.95)
        p50_s = f"{p50:>9.2f}" if ok > 0 else f"{'n/a':>9}"
        p95_s = f"{p95:>9.2f}" if ok > 0 else f"{'n/a':>9}"
        print(f"{label:<28} {len(anchors):>7} {ok:>4} {failed:>5} {p50_s} {p95_s}")
        engines_out[label] = {
            "anchors": len(anchors),
            "ok": ok,
            "failed": failed,
            "p50_ms": round(p50, 3),
            "p95_ms": round(p95, 3),
            "samples_ms": [round(s, 3) for s in samples],
        }

    report: dict[str, Any] = {
        "timestamp_utc": utc_now_iso(),
        "machine": collect_machine_metadata(),
        "trips_file": str(args.trips),
        "benchmark": "isochrone",
        "mode": args.mode,
        "profile": args.profile,
        "direction": args.direction,
        "bands": bands,
        "anchors": anchors,
        "preferences": sw_prefs,
        "modifiers": sw_mods,
        "valhalla_options": vh_opts,
        "warmup": args.warmup,
        "repeat": args.repeat,
        "engines": engines_out,
    }
    _emit_outputs(report, render_isochrone_markdown, args.markdown, args.out)
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--sidewinder", required=True, help="Sidewinder server URL (also used for /v1/annotate ruler)")
    ap.add_argument("--key", help="Optional Sidewinder Bearer API key")
    ap.add_argument("--graphhopper", help="Optional local GraphHopper URL (e.g. http://127.0.0.1:8989)")
    ap.add_argument("--gh-profile", help="GraphHopper profile name override")
    ap.add_argument(
        "--gh-ch-disable",
        action="store_true",
        help="Send ch.disable=true via POST /route to GraphHopper (required for LM-only profiles or custom models)",
    )
    ap.add_argument(
        "--gh-custom-model",
        help="Optional JSON custom_model object for GraphHopper (implies --gh-ch-disable)",
    )
    ap.add_argument("--valhalla", help="Optional local Valhalla URL (e.g. http://127.0.0.1:8002)")
    ap.add_argument("--valhalla-options", help="Optional JSON costing_options object for Valhalla's active costing")
    ap.add_argument("--osrm", help="Optional local OSRM URL (e.g. http://127.0.0.1:5000)")
    ap.add_argument("--osrm-profile", help="Optional OSRM profile path segment override")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--mode", default="bike", choices=["bike", "walk", "car"])
    ap.add_argument("--profile", default="safer", help="Sidewinder profile")
    ap.add_argument("--preferences", help="Optional JSON preferences object for Sidewinder")
    ap.add_argument("--modifiers", help="Optional JSON modifiers object for Sidewinder")
    ap.add_argument("--slim", action="store_true", help="Request slim polyline+steps responses from Sidewinder")
    ap.add_argument("--no-annotate", action="store_true", help="Skip /v1/annotate quality scoring and report routing timings only")
    ap.add_argument(
        "--avoid-on-route",
        action="store_true",
        help="Benchmark dynamic on-route midpoint avoidance across engines",
    )
    ap.add_argument("--avoid-radius-m", type=float, default=25.0, help="Avoidance radius in meters for --avoid-on-route (default: 25.0)")
    ap.add_argument("--avoid-soft", action="store_true", help="Use soft penalty avoid on Sidewinder instead of hard closure")
    ap.add_argument("--avoid-penalty", type=float, default=600.0, help="Soft avoid penalty in seconds when --avoid-soft is set (default: 600.0)")
    ap.add_argument("--matrix", action="store_true", help="Benchmark travel-time matrices (1xN and NxN) across engines")
    ap.add_argument("--max-duration", type=int, default=1800, help="Default max duration in seconds for --matrix (default: 1800)")
    ap.add_argument(
        "--matrix-durations",
        action="append",
        help="Repeatable or comma-separated maxDuration values in seconds for --matrix (e.g. 1800,900)",
    )
    ap.add_argument("--matrix-size", type=int, default=10, help="Square matrix side length for --matrix (default: 10)")
    ap.add_argument("--isochrone", action="store_true", help="Benchmark 5/10/20m isochrones on 5 urban anchors across engines")
    ap.add_argument("--direction", default="from", choices=["from", "to"], help="Isochrone direction for --isochrone (default: from)")
    ap.add_argument("--warmup", type=int, default=1, help="Warmup passes per engine before timing")
    ap.add_argument("--repeat", type=int, default=5, help="Timed passes per trip/case per engine")
    ap.add_argument("--markdown", help="Optional path to write Markdown summary (use '-' for stdout)")
    ap.add_argument("--out", help="Optional JSON report path")
    args = ap.parse_args(argv)

    mode_flags = sum(bool(x) for x in (args.avoid_on_route, args.matrix, args.isochrone))
    if mode_flags > 1:
        sys.stderr.write("error: --avoid-on-route, --matrix, and --isochrone are mutually exclusive\n")
        return 2

    sw_prefs = json.loads(args.preferences) if args.preferences else None
    sw_mods = json.loads(args.modifiers) if args.modifiers else None
    gh_custom = json.loads(args.gh_custom_model) if args.gh_custom_model else None
    gh_ch_disable = bool(args.gh_ch_disable or gh_custom is not None or args.avoid_on_route)
    vh_opts = json.loads(args.valhalla_options) if args.valhalla_options else None
    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())

    sw_client = KeepAliveClient(args.sidewinder, key=args.key, timeout=60.0)
    clients: list[KeepAliveClient] = [sw_client]
    try:
        if args.matrix:
            return _run_matrix_mode(args, trips, sw_client, clients, sw_prefs, sw_mods, vh_opts)
        if args.isochrone:
            return _run_isochrone_mode(args, trips, sw_client, clients, sw_prefs, sw_mods, vh_opts)

        sw_label = f"sidewinder/{args.profile}" + (" (slim)" if args.slim else "")
        if args.avoid_on_route:
            sw_label += " (avoid)"

        def _call_sidewinder(
            pts: list[list[float]],
            avoid_pt: list[float] | None,
        ) -> tuple[list[list[float]], float, float]:
            avoid_list: list[dict[str, Any]] | None = None
            if avoid_pt is not None:
                entry: dict[str, Any] = {
                    "id": "on-route",
                    "point": avoid_pt,
                    "radius": args.avoid_radius_m,
                }
                if args.avoid_soft:
                    entry["penalty"] = args.avoid_penalty
                else:
                    entry["hard"] = True
                avoid_list = [entry]
            return query_sidewinder(
                sw_client, pts, args.mode, args.profile, args.slim, sw_prefs, sw_mods, avoid_list
            )

        engines: list[
            tuple[str, Callable[[list[list[float]], list[float] | None], tuple[list[list[float]], float, float]]]
        ] = [(sw_label, _call_sidewinder)]

        if args.graphhopper:
            gh_client = KeepAliveClient(args.graphhopper, timeout=60.0)
            clients.append(gh_client)

            def _call_gh(
                pts: list[list[float]],
                avoid_pt: list[float] | None,
                c: KeepAliveClient = gh_client,
            ) -> tuple[list[list[float]], float, float]:
                cm = gh_custom
                ch_dis = gh_ch_disable
                if avoid_pt is not None:
                    cm = merge_gh_avoid_custom_model(gh_custom, avoid_pt[0], avoid_pt[1], args.avoid_radius_m)
                    ch_dis = True
                return query_graphhopper(c, pts, args.mode, args.gh_profile, ch_dis, cm)

            engines.append(("graphhopper", _call_gh))

        if args.valhalla:
            vh_client = KeepAliveClient(args.valhalla, timeout=60.0)
            clients.append(vh_client)

            def _call_vh(
                pts: list[list[float]],
                avoid_pt: list[float] | None,
                c: KeepAliveClient = vh_client,
            ) -> tuple[list[list[float]], float, float]:
                excl = [{"lon": avoid_pt[0], "lat": avoid_pt[1]}] if avoid_pt is not None else None
                return query_valhalla(c, pts, args.mode, vh_opts, excl)

            engines.append(("valhalla", _call_vh))

        if args.osrm:
            if args.avoid_on_route:
                sys.stderr.write(
                    "note: skipping OSRM under --avoid-on-route (OSRM does not support per-request dynamic avoids)\n"
                )
            else:
                osrm_client = KeepAliveClient(args.osrm, timeout=60.0)
                clients.append(osrm_client)
                engines.append(
                    (
                        "osrm",
                        lambda pts, _avoid, c=osrm_client: query_osrm(c, pts, args.mode, args.osrm_profile),
                    )
                )

        active_trips: list[tuple[str, list[list[float]], list[float] | None]] = []
        if args.avoid_on_route:
            for name, pts in trips.items():
                try:
                    base_coords, _, _ = query_sidewinder(
                        sw_client, pts, args.mode, args.profile, False, sw_prefs, sw_mods
                    )
                except Exception as exc:
                    sys.stderr.write(f"warn: baseline route failed for {name}: {exc}\n")
                    continue
                if len(base_coords) < 3:
                    sys.stderr.write(f"warn: skipping {name} under --avoid-on-route (<3 baseline coords)\n")
                    continue
                mid = base_coords[len(base_coords) // 2]
                active_trips.append((name, pts, [float(mid[0]), float(mid[1])]))
        else:
            active_trips = [(name, pts, None) for name, pts in trips.items()]

        engines_out: dict[str, Any] = {}
        print(
            f"{'Engine':<28} {'OK':>4} {'Dist km':>9} {'Match %':>8} "
            f"{'Busy %':>8} {'Prot %':>8} {'Unsignalized':>12} {'p50 ms':>8} {'p95 ms':>8}"
        )
        print("-" * 102)
        for label, fn in engines:
            # Warmup passes
            for _ in range(max(0, args.warmup)):
                for _name, pts, avoid_pt in active_trips:
                    try:
                        fn(pts, avoid_pt)
                    except Exception:
                        pass

            dist_m = 0.0
            annotated_dist_m = annotated_line_m = matched_m = busy_m = prot_m = 0.0
            unlit = ok = annotated_ok = 0
            trip_medians: list[float] = []
            bucket_medians: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
            per_trip: dict[str, Any] = {}

            for name, pts, avoid_pt in active_trips:
                straight_m = haversine_m(pts[0], pts[-1]) if len(pts) >= 2 else 0.0
                bucket = distance_bucket(straight_m)
                samples: list[float] = []
                coords: list[list[float]] = []
                d = 0.0
                for _ in range(max(1, args.repeat)):
                    try:
                        coords, d, ms = fn(pts, avoid_pt)
                        samples.append(ms)
                    except Exception as exc:
                        sys.stderr.write(f"{label} {name}: {exc}\n")
                        samples = []
                        break
                if not samples:
                    continue

                ok += 1
                dist_m += d
                med_ms = percentile(samples, 0.50)
                trip_medians.append(med_ms)
                bucket_medians[bucket].append(med_ms)
                trip_entry: dict[str, Any] = {
                    "bucket": bucket,
                    "straight_m": round(straight_m, 1),
                    "distance_m": round(d, 1),
                    "p50_ms": round(med_ms, 3),
                    "samples_ms": [round(s, 3) for s in samples],
                }
                if avoid_pt is not None:
                    trip_entry["avoid_point"] = avoid_pt

                can_annotate = (
                    not args.no_annotate
                    and args.mode != "car"
                    and d <= 300_000.0
                    and 2 <= len(coords) <= 10_000
                )
                if can_annotate:
                    try:
                        scored = score_line_via_annotate(sw_client, coords, args.mode)
                        annotated_ok += 1
                        annotated_dist_m += d
                        annotated_line_m += scored["line_m"]
                        matched_m += scored["matched"] * scored["line_m"]
                        busy_m += scored["busy_m"]
                        prot_m += scored["protected_m"]
                        unlit += scored["unlit_crossings"]
                        trip_entry.update(scored)
                    except Exception as exc:
                        sys.stderr.write(f"{label} {name} annotate: {exc}\n")
                        trip_entry["annotate_error"] = str(exc)

                per_trip[name] = trip_entry

            matched_pct = (matched_m / annotated_line_m * 100.0) if annotated_line_m > 0.0 else None
            busy_pct = (busy_m / annotated_dist_m * 100.0) if annotated_dist_m > 0.0 else None
            prot_pct = (prot_m / annotated_dist_m * 100.0) if annotated_dist_m > 0.0 else None
            p50 = percentile(trip_medians, 0.50)
            p95 = percentile(trip_medians, 0.95)
            matched_str = f"{matched_pct:>7.1f}%" if matched_pct is not None else f"{'n/a':>8}"
            busy_str = f"{busy_pct:>7.1f}%" if busy_pct is not None else f"{'n/a':>8}"
            prot_str = f"{prot_pct:>7.1f}%" if prot_pct is not None else f"{'n/a':>8}"
            unlit_str = f"{unlit:>12}" if annotated_ok > 0 else f"{'n/a':>12}"
            print(
                f"{label:<28} {ok:>4} {dist_m / 1000.0:>9.2f} "
                f"{matched_str} {busy_str} {prot_str} "
                f"{unlit_str} {p50:>8.2f} {p95:>8.2f}"
            )

            buckets_out: dict[str, Any] = {}
            for b in BUCKET_ORDER:
                vals = bucket_medians[b]
                if vals:
                    buckets_out[b] = {
                        "ok": len(vals),
                        "p50_ms": round(percentile(vals, 0.50), 3),
                        "p95_ms": round(percentile(vals, 0.95), 3),
                    }

            engines_out[label] = {
                "ok": ok,
                "annotated_ok": annotated_ok,
                "total_km": round(dist_m / 1000.0, 3),
                "matched_pct": round(matched_pct, 2) if matched_pct is not None else None,
                "busy_pct": round(busy_pct, 2) if busy_pct is not None else None,
                "protected_pct": round(prot_pct, 2) if prot_pct is not None else None,
                "unlit_crossings": unlit if annotated_ok > 0 else None,
                "p50_ms": round(p50, 3),
                "p95_ms": round(p95, 3),
                "buckets": buckets_out,
                "trips": per_trip,
            }

        report: dict[str, Any] = {
            "timestamp_utc": utc_now_iso(),
            "machine": collect_machine_metadata(),
            "trips_file": str(args.trips),
            "mode": args.mode,
            "profile": args.profile,
            "preferences": sw_prefs,
            "modifiers": sw_mods,
            "gh_ch_disable": gh_ch_disable,
            "gh_custom_model": gh_custom,
            "valhalla_options": vh_opts,
            "slim": args.slim,
            "avoid_on_route": args.avoid_on_route,
            "avoid_radius_m": args.avoid_radius_m if args.avoid_on_route else None,
            "avoid_hard": (not args.avoid_soft) if args.avoid_on_route else None,
            "avoid_penalty": args.avoid_penalty if (args.avoid_on_route and args.avoid_soft) else None,
            "warmup": args.warmup,
            "repeat": args.repeat,
            "engines": engines_out,
        }

        _emit_outputs(report, render_compare_markdown, args.markdown, args.out)
        return 0
    finally:
        for c in clients:
            c.close()


if __name__ == "__main__":
    raise SystemExit(main())
