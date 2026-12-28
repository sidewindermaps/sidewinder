#!/usr/bin/env python3
"""Clean-room multi-engine routing comparator.

Queries a local Sidewinder server alongside optional local OSS GraphHopper 11.1,
Valhalla, and/or OSRM servers on identical trip pairs over persistent HTTP/1.1
keep-alive connections, then evaluates every engine's returned polyline through
Sidewinder's `POST /v1/annotate` endpoint so all engines are measured by the
exact same street busyness, bike-infra, and unsignaled-crossing ruler.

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
    span_distance_m,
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


def query_sidewinder(
    client: KeepAliveClient,
    pts: list[list[float]],
    mode: str,
    profile: str,
    slim: bool,
    preferences: dict[str, Any] | None = None,
    modifiers: dict[str, Any] | None = None,
) -> tuple[list[list[float]], float, float]:
    payload: dict[str, Any] = {"waypoints": pts, "mode": mode, "profile": profile}
    if preferences:
        payload["preferences"] = preferences
    if modifiers:
        payload["modifiers"] = modifiers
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
) -> tuple[list[list[float]], float, float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    payload: dict[str, Any] = {
        "locations": [{"lon": lon, "lat": lat} for lon, lat in pts],
        "costing": costing,
        "units": "kilometers",
    }
    if costing_options:
        payload["costing_options"] = {costing: costing_options}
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
    lines.append(f"### Multi-Engine Comparison (`{mode}/{profile}`, `repeat={report.get('repeat')}`)")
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
    ap.add_argument("--warmup", type=int, default=1, help="Warmup passes per engine before timing")
    ap.add_argument("--repeat", type=int, default=5, help="Timed passes per trip per engine")
    ap.add_argument("--markdown", help="Optional path to write Markdown summary (use '-' for stdout)")
    ap.add_argument("--out", help="Optional JSON report path")
    args = ap.parse_args(argv)

    sw_prefs = json.loads(args.preferences) if args.preferences else None
    sw_mods = json.loads(args.modifiers) if args.modifiers else None
    gh_custom = json.loads(args.gh_custom_model) if args.gh_custom_model else None
    gh_ch_disable = bool(args.gh_ch_disable or gh_custom is not None)
    vh_opts = json.loads(args.valhalla_options) if args.valhalla_options else None
    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())

    sw_client = KeepAliveClient(args.sidewinder, key=args.key, timeout=60.0)
    clients: list[KeepAliveClient] = [sw_client]
    sw_label = f"sidewinder/{args.profile}" + (" (slim)" if args.slim else "")
    engines: list[tuple[str, Callable[[list[list[float]]], tuple[list[list[float]], float, float]]]] = [
        (
            sw_label,
            lambda pts: query_sidewinder(sw_client, pts, args.mode, args.profile, args.slim, sw_prefs, sw_mods),
        ),
    ]
    if args.graphhopper:
        gh_client = KeepAliveClient(args.graphhopper, timeout=60.0)
        clients.append(gh_client)
        engines.append(
            (
                "graphhopper",
                lambda pts, c=gh_client: query_graphhopper(
                    c, pts, args.mode, args.gh_profile, gh_ch_disable, gh_custom
                ),
            )
        )
    if args.valhalla:
        vh_client = KeepAliveClient(args.valhalla, timeout=60.0)
        clients.append(vh_client)
        engines.append(("valhalla", lambda pts, c=vh_client: query_valhalla(c, pts, args.mode, vh_opts)))
    if args.osrm:
        osrm_client = KeepAliveClient(args.osrm, timeout=60.0)
        clients.append(osrm_client)
        engines.append(("osrm", lambda pts, c=osrm_client: query_osrm(c, pts, args.mode, args.osrm_profile)))

    try:
        engines_out: dict[str, Any] = {}
        print(
            f"{'Engine':<28} {'OK':>4} {'Dist km':>9} {'Match %':>8} "
            f"{'Busy %':>8} {'Prot %':>8} {'Unsignalized':>12} {'p50 ms':>8} {'p95 ms':>8}"
        )
        print("-" * 102)
        for label, fn in engines:
            # Warmup passes
            for _ in range(max(0, args.warmup)):
                for pts in trips.values():
                    try:
                        fn(pts)
                    except Exception:
                        pass

            dist_m = 0.0
            annotated_dist_m = annotated_line_m = matched_m = busy_m = prot_m = 0.0
            unlit = ok = annotated_ok = 0
            trip_medians: list[float] = []
            bucket_medians: dict[str, list[float]] = {b: [] for b in BUCKET_ORDER}
            per_trip: dict[str, Any] = {}

            for name, pts in trips.items():
                straight_m = haversine_m(pts[0], pts[-1]) if len(pts) >= 2 else 0.0
                bucket = distance_bucket(straight_m)
                samples: list[float] = []
                coords: list[list[float]] = []
                d = 0.0
                for _ in range(max(1, args.repeat)):
                    try:
                        coords, d, ms = fn(pts)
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
            "warmup": args.warmup,
            "repeat": args.repeat,
            "engines": engines_out,
        }

        if args.markdown:
            md = render_compare_markdown(report)
            if args.markdown == "-":
                print("\n" + md)
            else:
                Path(args.markdown).write_text(md)
                print(f"Wrote Markdown report to {args.markdown}")

        if args.out:
            Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
        return 0
    finally:
        for c in clients:
            c.close()


if __name__ == "__main__":
    raise SystemExit(main())
