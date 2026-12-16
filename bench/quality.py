#!/usr/bin/env python3
"""Clean-room route quality scorer for a running Sidewinder server.

Standard library only. Sends every trip in `trips.json` to `POST /v1/route`
and summarizes distance-weighted busy-street share, bike infrastructure share
(path/protected/paint), signaled vs. unsignaled busy crossings, and turns/km.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
import urllib.error
import urllib.request
from pathlib import Path


def haversine(a: list[float], b: list[float]) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(a[1]), math.radians(b[1])
    dp = p2 - p1
    dl = math.radians(b[0] - a[0])
    h = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2 * r * math.asin(min(1.0, math.sqrt(h)))


def span_distance(coords: list[list[float]], start: int, end: int) -> float:
    hi = min(end, len(coords) - 1)
    lo = max(0, start)
    return sum(haversine(coords[i], coords[i + 1]) for i in range(lo, hi))


def summarize_route(route: dict) -> dict:
    coords = route.get("geometry", {}).get("coordinates", [])
    total = float(route.get("distance", 0.0))
    traffic = {"busy": 0.0, "moderate": 0.0, "quiet": 0.0}
    for span in route.get("classes", []):
        if isinstance(span, list) and len(span) >= 4:
            level = span[3]
            if level in traffic:
                traffic[level] += span_distance(coords, int(span[0]), int(span[1]))

    infra = {"path": 0.0, "protected": 0.0, "paint": 0.0, "sharrow": 0.0}
    for span in route.get("infra", []):
        if isinstance(span, list) and len(span) >= 3:
            kind = span[2]
            if kind in infra:
                infra[kind] += span_distance(coords, int(span[0]), int(span[1]))
        elif isinstance(span, dict):
            kind = span.get("kind")
            if kind in infra:
                infra[kind] += span_distance(coords, int(span["from"]), int(span["to"]))

    crossings = route.get("crossings", [])
    lit = sum(1 for c in crossings if c.get("light") or c.get("signal"))
    unlit = len(crossings) - lit
    turns = sum(
        1
        for s in route.get("steps", [])
        if s.get("maneuver")
        in ("left", "right", "sharpLeft", "sharpRight", "slightLeft", "slightRight", "uTurn", "uTurnLeft", "uTurnRight")
    )
    return {
        "distance_m": total,
        "duration_s": float(route.get("duration", 0.0)),
        "ascent_m": float(route.get("ascent", 0.0)),
        "busy_m": traffic["busy"],
        "moderate_m": traffic["moderate"],
        "protected_or_path_m": infra["path"] + infra["protected"],
        "paint_m": infra["paint"],
        "lit_crossings": lit,
        "unlit_crossings": unlit,
        "turns": turns,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--url", default="http://127.0.0.1:8780", help="Sidewinder server base URL")
    ap.add_argument("--key", help="Optional Bearer API key")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--mode", default="bike", choices=["bike", "walk", "car"])
    ap.add_argument("--profile", default="safer")
    ap.add_argument("--out", help="Optional JSON output path")
    args = ap.parse_args()

    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    base = args.url.rstrip("/")
    headers = {"Content-Type": "application/json"}
    if args.key:
        headers["Authorization"] = f"Bearer {args.key}"

    rows = {}
    totals = {
        "distance_m": 0.0,
        "duration_s": 0.0,
        "busy_m": 0.0,
        "moderate_m": 0.0,
        "protected_or_path_m": 0.0,
        "paint_m": 0.0,
        "lit_crossings": 0,
        "unlit_crossings": 0,
        "turns": 0,
    }

    for name, pts in trips.items():
        req = urllib.request.Request(
            f"{base}/v1/route",
            data=json.dumps({"waypoints": pts, "mode": args.mode, "profile": args.profile}).encode(),
            headers=headers,
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                route = json.loads(resp.read().decode())
        except urllib.error.HTTPError as e:
            sys.stderr.write(f"{name}: HTTP {e.code} {e.read().decode()}\n")
            continue
        m = summarize_route(route)
        rows[name] = m
        for k in totals:
            totals[k] += m[k]

    dist = max(1.0, totals["distance_m"])
    km = dist / 1000.0
    print(f"Quality summary for {args.mode}/{args.profile} across {len(rows)}/{len(trips)} trips:")
    print(f"  Total distance:       {km:.2f} km ({totals['duration_s'] / 60.0:.1f} min)")
    print(f"  Busy streets:         {totals['busy_m'] / dist * 100:.1f}%  (moderate: {totals['moderate_m'] / dist * 100:.1f}%)")
    print(f"  Protected / paths:    {totals['protected_or_path_m'] / dist * 100:.1f}%  (paint: {totals['paint_m'] / dist * 100:.1f}%)")
    print(f"  Busy crossings:       {totals['lit_crossings']} signaled, {totals['unlit_crossings']} unsignaled")
    print(f"  Turns per km:         {totals['turns'] / km:.2f}")

    if args.out:
        Path(args.out).write_text(json.dumps({"mode": args.mode, "profile": args.profile, "totals": totals, "trips": rows}, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
