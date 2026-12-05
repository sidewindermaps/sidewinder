#!/usr/bin/env python3
"""Clean-room multi-engine routing comparator.

Queries a local Sidewinder server alongside optional local OSS GraphHopper 11.1,
Valhalla, and/or OSRM servers on identical trip pairs, then evaluates every
engine's returned polyline through Sidewinder's `POST /v1/annotate` endpoint so
all engines are measured by the exact same busy-street, bike-infra, and
unsignaled-crossing ruler. Standard library only.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from quality import haversine, span_distance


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


def post_json(url: str, payload: dict, key: str | None = None) -> tuple[dict, float]:
    headers = {"Content-Type": "application/json"}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    req = urllib.request.Request(url, data=json.dumps(payload).encode(), headers=headers)
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode()), (time.perf_counter() - t0) * 1000.0


def get_json(url: str) -> tuple[dict, float]:
    t0 = time.perf_counter()
    with urllib.request.urlopen(url, timeout=30) as resp:
        return json.loads(resp.read().decode()), (time.perf_counter() - t0) * 1000.0


def query_sidewinder(base: str, pts: list[list[float]], mode: str, profile: str, key: str | None) -> tuple[list[list[float]], float, float]:
    body, ms = post_json(f"{base}/v1/route", {"waypoints": pts, "mode": mode, "profile": profile}, key=key)
    coords = [[c[0], c[1]] for c in body["geometry"]["coordinates"]]
    return coords, float(body["distance"]), ms


def query_graphhopper(base: str, pts: list[list[float]], mode: str, gh_profile: str | None) -> tuple[list[list[float]], float, float]:
    profile = gh_profile or ("bike" if mode == "bike" else "foot" if mode == "walk" else "car")
    params = [("profile", profile), ("points_encoded", "false")]
    for lon, lat in pts:
        params.append(("point", f"{lat},{lon}"))
    url = f"{base}/route?{urllib.parse.urlencode(params)}"
    body, ms = get_json(url)
    path = body["paths"][0]
    coords = [[c[0], c[1]] for c in path["points"]["coordinates"]]
    return coords, float(path["distance"]), ms


def query_valhalla(base: str, pts: list[list[float]], mode: str) -> tuple[list[list[float]], float, float]:
    costing = "bicycle" if mode == "bike" else "pedestrian" if mode == "walk" else "auto"
    payload = {
        "locations": [{"lon": lon, "lat": lat} for lon, lat in pts],
        "costing": costing,
        "units": "kilometers",
    }
    body, ms = post_json(f"{base}/route", payload)
    coords: list[list[float]] = []
    for leg in body["trip"]["legs"]:
        pts_leg = decode_polyline(leg["shape"], precision=6)
        coords.extend(pts_leg[1:] if coords else pts_leg)
    dist_m = float(body["trip"]["summary"]["length"]) * 1000.0
    return coords, dist_m, ms


def query_osrm(base: str, pts: list[list[float]], mode: str) -> tuple[list[list[float]], float, float]:
    profile = "bike" if mode == "bike" else "foot" if mode == "walk" else "driving"
    coord_str = ";".join(f"{lon},{lat}" for lon, lat in pts)
    url = f"{base}/route/v1/{profile}/{coord_str}?overview=full&geometries=geojson"
    body, ms = get_json(url)
    route = body["routes"][0]
    coords = [[c[0], c[1]] for c in route["geometry"]["coordinates"]]
    return coords, float(route["distance"]), ms


def score_line_via_annotate(sw_base: str, coords: list[list[float]], mode: str, key: str | None) -> dict:
    ann, _ = post_json(f"{sw_base}/v1/annotate", {"line": coords, "mode": mode}, key=key)
    total = sum(haversine(coords[i], coords[i + 1]) for i in range(len(coords) - 1))
    busy = 0.0
    for span in ann.get("classes", []):
        if isinstance(span, list) and len(span) >= 4 and span[3] == "busy":
            busy += span_distance(coords, int(span[0]), int(span[1]))
    prot = 0.0
    for span in ann.get("infra", []):
        if isinstance(span, list) and len(span) >= 3 and span[2] in ("path", "protected"):
            prot += span_distance(coords, int(span[0]), int(span[1]))
    crossings = ann.get("crossings", [])
    unlit = sum(1 for c in crossings if not (c.get("light") or c.get("signal")))
    return {
        "line_m": total,
        "busy_m": busy,
        "protected_m": prot,
        "crossings": len(crossings),
        "unlit_crossings": unlit,
        "matched": float(ann.get("matched", 0.0)),
    }


def main() -> int:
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
    ap.add_argument("--out", help="Optional JSON report path")
    args = ap.parse_args()

    sw = args.sidewinder.rstrip("/")
    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())

    engines: list[tuple[str, object]] = [
        (f"sidewinder/{args.profile}", lambda pts: query_sidewinder(sw, pts, args.mode, args.profile, args.key)),
    ]
    if args.graphhopper:
        gh = args.graphhopper.rstrip("/")
        engines.append(("graphhopper", lambda pts, u=gh: query_graphhopper(u, pts, args.mode, args.gh_profile)))
    if args.valhalla:
        vh = args.valhalla.rstrip("/")
        engines.append(("valhalla", lambda pts, u=vh: query_valhalla(u, pts, args.mode)))
    if args.osrm:
        osrm = args.osrm.rstrip("/")
        engines.append(("osrm", lambda pts, u=osrm: query_osrm(u, pts, args.mode)))

    summary = {}
    print(f"{'Engine':<22} {'OK':>4} {'Dist km':>9} {'Busy %':>8} {'Prot %':>8} {'Unlit X':>8} {'p50 ms':>8}")
    print("-" * 74)
    for label, fn in engines:
        dist_m = busy_m = prot_m = 0.0
        unlit = ok = 0
        latencies: list[float] = []
        per_trip = {}
        for name, pts in trips.items():
            try:
                coords, d, ms = fn(pts)
                scored = score_line_via_annotate(sw, coords, args.mode, args.key)
            except Exception as exc:
                sys.stderr.write(f"{label} {name}: {exc}\n")
                continue
            ok += 1
            dist_m += d
            busy_m += scored["busy_m"]
            prot_m += scored["protected_m"]
            unlit += scored["unlit_crossings"]
            latencies.append(ms)
            per_trip[name] = {"distance_m": round(d, 1), "ms": round(ms, 2), **scored}

        denom = max(1.0, dist_m)
        p50 = statistics.median(latencies) if latencies else 0.0
        print(
            f"{label:<22} {ok:>4} {dist_m / 1000.0:>9.2f} "
            f"{busy_m / denom * 100.0:>7.1f}% {prot_m / denom * 100.0:>7.1f}% "
            f"{unlit:>8} {p50:>8.1f}"
        )
        summary[label] = {
            "ok": ok,
            "total_km": round(dist_m / 1000.0, 3),
            "busy_pct": round(busy_m / denom * 100.0, 2),
            "protected_pct": round(prot_m / denom * 100.0, 2),
            "unlit_crossings": unlit,
            "p50_ms": round(p50, 2),
            "trips": per_trip,
        }

    if args.out:
        Path(args.out).write_text(json.dumps(summary, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
