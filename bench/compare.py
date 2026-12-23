#!/usr/bin/env python3
"""Clean-room multi-engine routing comparator.

Queries a local Sidewinder server alongside optional local OSS GraphHopper 11.1,
Valhalla, and/or OSRM servers on identical trip pairs over persistent HTTP/1.1
keep-alive connections, then evaluates every engine's returned polyline through
Sidewinder's `POST /v1/annotate` endpoint so all engines are measured by the
exact same street, bike-infra, and unsignaled-crossing ruler. Standard library only.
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
    haversine_m,
    percentile,
    span_distance_m,
    utc_now_iso,
)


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
) -> tuple[list[list[float]], float, float]:
    payload: dict[str, Any] = {"waypoints": pts, "mode": mode, "profile": profile}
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
) -> tuple[list[list[float]], float, float]:
    profile = gh_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "car")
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
) -> tuple[list[list[float]], float, float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    payload = {
        "locations": [{"lon": lon, "lat": lat} for lon, lat in pts],
        "costing": costing,
        "units": "kilometers",
    }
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
) -> tuple[list[list[float]], float, float]:
    profile = "bike" if mode == "bike" else "foot" if mode == "walk" else "driving"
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
    prot = 0.0
    for span in ann.get("infra", []):
        if isinstance(span, list) and len(span) >= 3 and span[2] in ("path", "protected"):
            prot += span_distance_m(coords, int(span[0]), int(span[1]))
    crossings = ann.get("crossings", [])
    unlit = sum(1 for c in crossings if not c.get("light"))
    return {
        "line_m": total,
        "protected_m": prot,
        "crossings": len(crossings),
        "unlit_crossings": unlit,
        "matched": float(ann.get("matched", 0.0)),
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--sidewinder", required=True, help="Sidewinder server URL (also used for /v1/annotate ruler)")
    ap.add_argument("--key", help="Optional Sidewinder Bearer API key")
    ap.add_argument("--graphhopper", help="Optional local GraphHopper URL (e.g. http://127.0.0.1:8989)")
    ap.add_argument("--gh-profile", help="GraphHopper profile name override")
    ap.add_argument("--valhalla", help="Optional local Valhalla URL (e.g. http://127.0.0.1:8002)")
    ap.add_argument("--osrm", help="Optional local OSRM URL (e.g. http://127.0.0.1:5000)")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--mode", default="bike", choices=["bike", "walk", "car"])
    ap.add_argument("--profile", default="safer", help="Sidewinder profile")
    ap.add_argument("--slim", action="store_true", help="Request slim polyline+steps responses from Sidewinder")
    ap.add_argument("--no-annotate", action="store_true", help="Skip /v1/annotate quality scoring and report routing timings only")
    ap.add_argument("--warmup", type=int, default=1, help="Warmup passes per engine before timing")
    ap.add_argument("--repeat", type=int, default=5, help="Timed passes per trip per engine")
    ap.add_argument("--out", help="Optional JSON report path")
    args = ap.parse_args(argv)

    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())

    sw_client = KeepAliveClient(args.sidewinder, key=args.key, timeout=60.0)
    clients: list[KeepAliveClient] = [sw_client]
    engines: list[tuple[str, Callable[[list[list[float]]], tuple[list[list[float]], float, float]]]] = [
        (
            f"sidewinder/{args.profile}" + (" (slim)" if args.slim else ""),
            lambda pts: query_sidewinder(sw_client, pts, args.mode, args.profile, args.slim),
        ),
    ]
    if args.graphhopper:
        gh_client = KeepAliveClient(args.graphhopper, timeout=60.0)
        clients.append(gh_client)
        engines.append(("graphhopper", lambda pts, c=gh_client: query_graphhopper(c, pts, args.mode, args.gh_profile)))
    if args.valhalla:
        vh_client = KeepAliveClient(args.valhalla, timeout=60.0)
        clients.append(vh_client)
        engines.append(("valhalla", lambda pts, c=vh_client: query_valhalla(c, pts, args.mode)))
    if args.osrm:
        osrm_client = KeepAliveClient(args.osrm, timeout=60.0)
        clients.append(osrm_client)
        engines.append(("osrm", lambda pts, c=osrm_client: query_osrm(c, pts, args.mode)))

    try:
        engines_out: dict[str, Any] = {}
        print(
            f"{'Engine':<28} {'OK':>4} {'Dist km':>9} {'Match %':>8} "
            f"{'Prot %':>8} {'Unlit X':>8} {'p50 ms':>8} {'p95 ms':>8}"
        )
        print("-" * 89)
        for label, fn in engines:
            # Warmup passes
            for _ in range(max(0, args.warmup)):
                for pts in trips.values():
                    try:
                        fn(pts)
                    except Exception:
                        pass

            dist_m = 0.0
            annotated_dist_m = annotated_line_m = matched_m = prot_m = 0.0
            unlit = ok = annotated_ok = 0
            trip_medians: list[float] = []
            per_trip: dict[str, Any] = {}

            for name, pts in trips.items():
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
                trip_entry: dict[str, Any] = {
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
                        prot_m += scored["protected_m"]
                        unlit += scored["unlit_crossings"]
                        trip_entry.update(scored)
                    except Exception as exc:
                        sys.stderr.write(f"{label} {name} annotate: {exc}\n")
                        trip_entry["annotate_error"] = str(exc)

                per_trip[name] = trip_entry

            matched_pct = (matched_m / annotated_line_m * 100.0) if annotated_line_m > 0.0 else None
            prot_pct = (prot_m / annotated_dist_m * 100.0) if annotated_dist_m > 0.0 else None
            p50 = percentile(trip_medians, 0.50)
            p95 = percentile(trip_medians, 0.95)
            matched_str = f"{matched_pct:>7.1f}%" if matched_pct is not None else f"{'n/a':>8}"
            prot_str = f"{prot_pct:>7.1f}%" if prot_pct is not None else f"{'n/a':>8}"
            unlit_str = f"{unlit:>8}" if annotated_ok > 0 else f"{'n/a':>8}"
            print(
                f"{label:<28} {ok:>4} {dist_m / 1000.0:>9.2f} "
                f"{matched_str} {prot_str} "
                f"{unlit_str} {p50:>8.2f} {p95:>8.2f}"
            )
            engines_out[label] = {
                "ok": ok,
                "annotated_ok": annotated_ok,
                "total_km": round(dist_m / 1000.0, 3),
                "matched_pct": round(matched_pct, 2) if matched_pct is not None else None,
                "protected_pct": round(prot_pct, 2) if prot_pct is not None else None,
                "unlit_crossings": unlit if annotated_ok > 0 else None,
                "p50_ms": round(p50, 3),
                "p95_ms": round(p95, 3),
                "trips": per_trip,
            }

        if args.out:
            report = {
                "timestamp_utc": utc_now_iso(),
                "machine": collect_machine_metadata(),
                "trips_file": str(args.trips),
                "mode": args.mode,
                "profile": args.profile,
                "slim": args.slim,
                "warmup": args.warmup,
                "repeat": args.repeat,
                "engines": engines_out,
            }
            Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
        return 0
    finally:
        for c in clients:
            c.close()


if __name__ == "__main__":
    raise SystemExit(main())
