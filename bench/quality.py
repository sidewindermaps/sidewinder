#!/usr/bin/env python3
"""Clean-room route quality scorer for a running Sidewinder server.

Standard library only. Sends every trip in `trips.json` to `POST /v1/route`
over persistent HTTP/1.1 keep-alive and summarizes distance-weighted busy-street
share, bike infrastructure share (path/protected/paint), signaled vs. unsignaled
busy crossings, and turns/km. Uses 3.4.0's standardized `summary` field when
present and falls back cleanly to span scanning on older servers.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

from _common import (
    HttpError,
    KeepAliveClient,
    collect_machine_metadata,
    haversine_m,
    span_distance_m,
    utc_now_iso,
)

# Backwards-compatible exports for callers importing from `quality`.
haversine = haversine_m
span_distance = span_distance_m


def _meters(val: Any) -> float:
    if isinstance(val, dict):
        return float(val.get("meters", 0.0))
    if isinstance(val, (int, float)):
        return float(val)
    return 0.0


def summarize_route(route: dict[str, Any]) -> dict[str, Any]:
    summary = route.get("summary")
    if isinstance(summary, dict) and "traffic" in summary and "infra" in summary and "crossings" in summary:
        traffic = summary["traffic"]
        infra = summary["infra"]
        crossings = summary["crossings"]
        return {
            "distance_m": float(summary.get("distance", route.get("distance", 0.0))),
            "duration_s": float(summary.get("duration", route.get("duration", 0.0))),
            "ascent_m": float(summary.get("ascent", route.get("ascent", 0.0))),
            "busy_m": _meters(traffic.get("busy")),
            "moderate_m": _meters(traffic.get("moderate")),
            "protected_or_path_m": _meters(infra.get("path")) + _meters(infra.get("protected")),
            "paint_m": _meters(infra.get("painted", infra.get("paint"))),
            "lit_crossings": int(crossings.get("signalized", 0)),
            "unlit_crossings": int(crossings.get("unsignalized", 0)),
            "turns": int(summary.get("turns", 0)),
        }

    coords = route.get("geometry", {}).get("coordinates", [])
    total = float(route.get("distance", 0.0))
    traffic = {"busy": 0.0, "moderate": 0.0, "quiet": 0.0}
    for span in route.get("classes", []):
        if isinstance(span, list) and len(span) >= 4:
            level = span[3]
            if level in traffic:
                traffic[level] += span_distance_m(coords, int(span[0]), int(span[1]))

    infra = {"path": 0.0, "protected": 0.0, "paint": 0.0, "sharrow": 0.0}
    for span in route.get("infra", []):
        if isinstance(span, list) and len(span) >= 3:
            kind = span[2]
            if kind in infra:
                infra[kind] += span_distance_m(coords, int(span[0]), int(span[1]))
        elif isinstance(span, dict):
            kind = span.get("kind")
            if kind in infra:
                infra[kind] += span_distance_m(coords, int(span["from"]), int(span["to"]))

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


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--url", default="http://127.0.0.1:8780", help="Sidewinder server base URL")
    ap.add_argument("--key", help="Optional Bearer API key")
    ap.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    ap.add_argument("--mode", default="bike", choices=["bike", "walk", "car"])
    ap.add_argument("--profile", default="safer")
    ap.add_argument("--out", help="Optional JSON output path")
    args = ap.parse_args(argv)

    trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    rows: dict[str, Any] = {}
    totals: dict[str, float] = {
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

    engine_version: str | None = None
    with KeepAliveClient(args.url, key=args.key, timeout=60.0) as client:
        for name, pts in trips.items():
            try:
                route, _ = client.post_json(
                    "/v1/route",
                    {"waypoints": pts, "mode": args.mode, "profile": args.profile},
                )
            except HttpError as e:
                sys.stderr.write(f"{name}: {e}\n")
                continue
            if engine_version is None:
                engine_version = route.get("meta", {}).get("version")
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
    print(f"  Busy crossings:       {int(totals['lit_crossings'])} signaled, {int(totals['unlit_crossings'])} unsignaled")
    print(f"  Turns per km:         {totals['turns'] / km:.2f}")

    if args.out:
        payload = {
            "timestamp_utc": utc_now_iso(),
            "engine_version": engine_version,
            "machine": collect_machine_metadata(),
            "mode": args.mode,
            "profile": args.profile,
            "totals": totals,
            "trips": rows,
        }
        Path(args.out).write_text(json.dumps(payload, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
