#!/usr/bin/env python3
"""Alternating A/B/B/A benchmark harness for two Sidewinder binaries or configs.

Standard library only. Eliminates thermal drift and OS background noise by
interleaving rounds in balanced A/B/B/A order while verifying exact parity
(distance/duration parity on HTTP routes, and SHA-256 parity on written
hierarchy sidecars).

Subcommands:
  - `hierarchy`: compare `sidewinder hierarchy` (fresh order or `--from-hier`
                 scalar/distance/turn-table customization) across `--bin-a` and
                 `--bin-b`, reporting wall time, per-phase JSON timings
                 (`order`, `bottom_up`, `perfect`, `pack`), peak RSS, and file
                 SHA-256 parity. Ideal for x86-64 vs ARM64 SIMD/ordering checks.
  - `route`:     compare `sidewinder serve` HTTP/1.1 keep-alive workloads across
                 `--bin-a` and `--bin-b` (or identical binary with differing
                 `--workers-a` / `--workers-b`, `--lazy-weights`, etc.),
                 verifying route parity and reporting median `[min..max]` sums
                 and speedups.
"""

from __future__ import annotations

import argparse
import json
import os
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
    collect_engine_metadata,
    collect_machine_metadata,
    file_sha256,
    parse_hierarchy_json,
    percentile,
    pick_port,
    run_timed_with_rss,
    section_sha256s,
    utc_now_iso,
)


def balanced_schedule(rounds: int) -> list[tuple[int, str]]:
    """Return balanced A/B/B/A round schedule: [(round_idx, 'a'|'b'), ...]."""
    out: list[tuple[int, str]] = []
    for r in range(max(1, rounds)):
        pair = ("a", "b") if (r % 2 == 0) else ("b", "a")
        for side in pair:
            out.append((r, side))
    return out


def summarize_samples(vals: list[float]) -> dict[str, float]:
    if not vals:
        return {"median": 0.0, "min": 0.0, "max": 0.0}
    return {
        "median": round(percentile(vals, 0.50), 4),
        "min": round(min(vals), 4),
        "max": round(max(vals), 4),
    }


def _fmt_speedup(a: float, b: float) -> str:
    if a <= 0.0 or b <= 0.0:
        return "—"
    ratio = a / b
    delta = (b / a - 1.0) * 100.0
    sign = "+" if delta > 0 else ""
    return f"**{ratio:.2f}×** ({sign}{delta:.1f}%)"


def render_hierarchy_ab_markdown(report: dict[str, Any]) -> str:
    la = report["label_a"]
    lb = report["label_b"]
    lines = [
        f"## Hierarchy A/B Benchmark: `{la}` vs `{lb}` (`{report['rounds']}` balanced rounds)",
        "",
        f"- **Graph:** `{report['graph']}` (`dry_run={report['dry_run']}`)",
        f"- **Parity:** `{report['parity_summary']}`",
        "",
        f"| Metric | {la} med `[min..max]` | {lb} med `[min..max]` | Speedup / Δ |",
        "|---|---:|---:|---:|",
    ]
    for metric, pair in report["metrics"].items():
        sa, sb = pair["a"], pair["b"]
        lines.append(
            f"| `{metric}` | {sa['median']:.3f} s `[{sa['min']:.3f}..{sa['max']:.3f}]` | "
            f"{sb['median']:.3f} s `[{sb['min']:.3f}..{sb['max']:.3f}]` | "
            f"{_fmt_speedup(sa['median'], sb['median'])} |"
        )
    lines.append("")
    return "\n".join(lines)


def render_route_ab_markdown(report: dict[str, Any]) -> str:
    la = report["label_a"]
    lb = report["label_b"]
    lines = [
        f"## Route A/B Benchmark: `{la}` vs `{lb}` (`{report['rounds']}` balanced rounds)",
        "",
        f"- **Graph:** `{report['graph']}` (`{report['trips_count']}` trips)",
        f"- **Route parity:** `{report['parity']['mismatches']}` mismatches across `{report['parity']['checked']}` checks "
        f"(max rel distance Δ `{report['parity']['max_rel_dist_diff']:.2e}`)",
        "",
        f"| Profile | {la} sum ms `[min..max]` | {lb} sum ms `[min..max]` | Speedup / Δ | Work ({la} → {lb}) |",
        "|---|---:|---:|---:|---:|",
    ]
    for prof, pair in report["profiles"].items():
        sa, sb = pair["a"]["sum_ms"], pair["b"]["sum_ms"]
        wa, wb = pair["a"]["median_work"], pair["b"]["median_work"]
        lines.append(
            f"| `{prof}` | {sa['median']:.2f} `[{sa['min']:.2f}..{sa['max']:.2f}]` | "
            f"{sb['median']:.2f} `[{sb['min']:.2f}..{sb['max']:.2f}]` | "
            f"{_fmt_speedup(sa['median'], sb['median'])} | {wa:,} → {wb:,} |"
        )
    lines.append("")
    return "\n".join(lines)


def run_hierarchy_ab(args: argparse.Namespace) -> int:
    bin_a = shutil.which(args.bin_a) or str(Path(args.bin_a).resolve())
    bin_b = shutil.which(args.bin_b) or str(Path(args.bin_b).resolve())
    graph_path = Path(args.graph).resolve()
    from_hier = Path(args.from_hier).resolve() if args.from_hier else None

    for p, desc in ((bin_a, "--bin-a"), (bin_b, "--bin-b"), (str(graph_path), "--graph")):
        if not Path(p).is_file():
            sys.stderr.write(f"error: {desc} not found: {p}\n")
            return 1

    samples: dict[str, dict[str, list[float]]] = {"a": {"wall": []}, "b": {"wall": []}}
    hashes: dict[str, dict[str, Any]] = {"a": {}, "b": {}}

    with tempfile.TemporaryDirectory(prefix="sidewinder-ab-hier-") as tmp:
        tmp_root = Path(tmp)
        for rnd, side in balanced_schedule(args.rounds):
            bin_p = bin_a if side == "a" else bin_b
            out_dir = tmp_root / f"r{rnd}_{side}"
            out_dir.mkdir(parents=True, exist_ok=True)
            out_hier = out_dir / "bench.hier"

            cmd = [bin_p, "hierarchy", "--graph", str(graph_path)]
            if from_hier is not None:
                cmd.extend(["--from-hier", str(from_hier)])
            if args.no_down:
                cmd.append("--no-down")
            if args.customize:
                cmd.extend(["--customize", args.customize])
            if args.turn_tables:
                cmd.extend(["--turn-tables", args.turn_tables])
                if args.tt_format is not None:
                    cmd.extend(["--tt-format", str(args.tt_format)])
                if args.tt_hot_min is not None:
                    cmd.extend(["--tt-hot-min", str(args.tt_hot_min)])
            if args.distance:
                cmd.append("--distance")
            if args.threads is not None:
                cmd.extend(["--threads", str(args.threads)])
            if args.dry_run:
                cmd.append("--dry-run")
            else:
                cmd.extend(["--out", str(out_hier)])

            wall_s, _rss, stdout, _stderr = run_timed_with_rss(cmd)
            samples[side]["wall"].append(wall_s)

            parsed = parse_hierarchy_json(stdout)
            if parsed:
                secs = parsed.get("seconds") or {}
                if secs.get("order") is not None and from_hier is None:
                    samples[side].setdefault("order", []).append(float(secs["order"]))
                for tt in parsed.get("turn_tables") or []:
                    prof = tt.get("profile", "tt")
                    ts = tt.get("seconds") or {}
                    tot = sum(float(v) for v in ts.values())
                    samples[side].setdefault(f"tt:{prof}:total", []).append(tot)
                    if ts.get("bottom_up") is not None:
                        samples[side].setdefault(f"tt:{prof}:bottom_up", []).append(float(ts["bottom_up"]))
                    if ts.get("perfect") is not None:
                        samples[side].setdefault(f"tt:{prof}:perfect", []).append(float(ts["perfect"]))

            if not args.dry_run and rnd == 0:
                for f in sorted(out_dir.glob("bench.hier*")):
                    if f.is_file():
                        sec = section_sha256s(f)
                        hashes[side][f.name] = sec if sec is not None else file_sha256(f)
            shutil.rmtree(out_dir, ignore_errors=True)

    if args.dry_run:
        parity_summary = "dry-run (no files written)"
    else:
        a_files, b_files = hashes["a"], hashes["b"]
        if a_files == b_files and a_files:
            parity_summary = f"section-level SHA-256 bit-identical across {len(a_files)} files (excluding meta)"
        else:
            diffs = [k for k in sorted(set(a_files) | set(b_files)) if a_files.get(k) != b_files.get(k)]
            parity_summary = f"DIFF in {len(diffs)} files: {', '.join(diffs[:5])}"

    metrics_out: dict[str, Any] = {}
    for k in samples["a"]:
        if k in samples["b"]:
            metrics_out[k] = {
                "a": summarize_samples(samples["a"][k]),
                "b": summarize_samples(samples["b"][k]),
            }

    report: dict[str, Any] = {
        "kind": "hierarchy_ab",
        "timestamp_utc": utc_now_iso(),
        "machine": collect_machine_metadata(),
        "engine_a": collect_engine_metadata(bin_a),
        "engine_b": collect_engine_metadata(bin_b),
        "label_a": args.label_a,
        "label_b": args.label_b,
        "graph": graph_path.name,
        "dry_run": args.dry_run,
        "rounds": args.rounds,
        "parity_summary": parity_summary,
        "metrics": metrics_out,
    }
    md = render_hierarchy_ab_markdown(report)
    print("\n" + md)
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    if args.markdown:
        Path(args.markdown).write_text(md)
    return 0


def _start_route_server(
    bin_path: str,
    graph_path: Path,
    *,
    workers: int | None,
    lazy_weights: bool,
) -> tuple[subprocess.Popen[bytes], str]:
    port = pick_port()
    env = dict(os.environ)
    env.pop("SIDEWINDER_API_KEYS", None)
    cmd = [bin_path, "serve", "--graph", str(graph_path), "--host", "127.0.0.1", "--port", str(port)]
    if lazy_weights:
        cmd.append("--lazy-weights")
    if workers is not None:
        cmd.extend(["--workers", str(workers)])
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    base = f"http://127.0.0.1:{port}"
    with KeepAliveClient(base, timeout=60.0) as client:
        for _ in range(400):
            try:
                h, _ = client.get_json("/v1/health")
                if h.get("ok"):
                    return proc, base
            except Exception:
                client.close()
                time.sleep(0.05)
    proc.terminate()
    raise RuntimeError(f"server failed to start: {bin_path}")


def run_route_ab(args: argparse.Namespace) -> int:
    bin_a = shutil.which(args.bin_a) or str(Path(args.bin_a).resolve())
    bin_b = shutil.which(args.bin_b) or str(Path(args.bin_b).resolve())
    graph_path = Path(args.graph).resolve()
    raw_trips: dict[str, list[list[float]]] = json.loads(Path(args.trips).read_text())
    trips = [(name, pts) for name, pts in raw_trips.items() if isinstance(pts, list) and len(pts) >= 2]
    profile_specs = [tuple(p.split(":", 1)) for p in args.profiles.split(",") if ":" in p]
    prefs = json.loads(args.preferences) if args.preferences else None
    mods = json.loads(args.modifiers) if args.modifiers else None

    proc_a, base_a = _start_route_server(bin_a, graph_path, workers=args.workers_a, lazy_weights=args.lazy_weights)
    proc_b, base_b = _start_route_server(bin_b, graph_path, workers=args.workers_b, lazy_weights=args.lazy_weights)

    sum_ms: dict[str, dict[str, list[float]]] = {f"{m}/{p}": {"a": [], "b": []} for m, p in profile_specs}
    works: dict[str, dict[str, list[int]]] = {f"{m}/{p}": {"a": [], "b": []} for m, p in profile_specs}
    sig_ref: dict[tuple[str, str], tuple[float, float]] = {}
    checked = 0
    mismatches = 0
    max_rel_dist = 0.0

    try:
        with KeepAliveClient(base_a, timeout=60.0) as ca, KeepAliveClient(base_b, timeout=60.0) as cb:
            # 1 warmup pass on both servers
            for client in (ca, cb):
                for mode, prof in profile_specs:
                    for _name, pts in trips:
                        payload: dict[str, Any] = {"waypoints": pts, "mode": mode, "profile": prof}
                        if prefs:
                            payload["preferences"] = prefs
                        if mods:
                            payload["modifiers"] = mods
                        try:
                            client.post_json("/v1/route", payload)
                        except HttpError:
                            pass

            for _rnd, side in balanced_schedule(args.rounds):
                client = ca if side == "a" else cb
                for mode, prof in profile_specs:
                    label = f"{mode}/{prof}"
                    tot_ms = 0.0
                    tot_work = 0
                    for name, pts in trips:
                        payload = {"waypoints": pts, "mode": mode, "profile": prof}
                        if prefs:
                            payload["preferences"] = prefs
                        if mods:
                            payload["modifiers"] = mods
                        if args.slim:
                            payload.update(
                                {
                                    "geometry": "polyline",
                                    "classes": False,
                                    "infra": False,
                                    "crossings": False,
                                    "summary": False,
                                }
                            )
                        try:
                            body, ms = client.post_json("/v1/route", payload)
                        except HttpError as exc:
                            sys.stderr.write(f"warn: {side} {label} {name}: {exc}\n")
                            continue
                        tot_ms += ms
                        tot_work += int((body.get("meta") or {}).get("work", 0))
                        dist = float(body.get("distance", 0.0))
                        dur = float(body.get("duration", 0.0))
                        key = (label, name)
                        if side == "a" and key not in sig_ref:
                            sig_ref[key] = (dist, dur)
                        elif side == "b" and key in sig_ref:
                            ref_d, ref_t = sig_ref[key]
                            checked += 1
                            rel_d = abs(dist - ref_d) / max(1.0, ref_d)
                            rel_t = abs(dur - ref_t) / max(1.0, ref_t)
                            max_rel_dist = max(max_rel_dist, rel_d)
                            if rel_d > 1e-3 or rel_t > 1e-3:
                                mismatches += 1
                    sum_ms[label][side].append(tot_ms)
                    works[label][side].append(tot_work)
    finally:
        for p in (proc_a, proc_b):
            p.terminate()
            try:
                p.wait(timeout=5)
            except subprocess.TimeoutExpired:
                p.kill()

    profiles_out: dict[str, Any] = {}
    for mode, prof in profile_specs:
        label = f"{mode}/{prof}"
        profiles_out[label] = {
            "a": {
                "sum_ms": summarize_samples(sum_ms[label]["a"]),
                "median_work": int(percentile([float(x) for x in works[label]["a"]], 0.50)),
            },
            "b": {
                "sum_ms": summarize_samples(sum_ms[label]["b"]),
                "median_work": int(percentile([float(x) for x in works[label]["b"]], 0.50)),
            },
        }

    report: dict[str, Any] = {
        "kind": "route_ab",
        "timestamp_utc": utc_now_iso(),
        "machine": collect_machine_metadata(),
        "engine_a": collect_engine_metadata(bin_a),
        "engine_b": collect_engine_metadata(bin_b),
        "label_a": args.label_a,
        "label_b": args.label_b,
        "graph": graph_path.name,
        "trips_file": str(args.trips),
        "trips_count": len(trips),
        "rounds": args.rounds,
        "parity": {
            "checked": checked,
            "mismatches": mismatches,
            "max_rel_dist_diff": max_rel_dist,
        },
        "profiles": profiles_out,
    }
    md = render_route_ab_markdown(report)
    print("\n" + md)
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    if args.markdown:
        Path(args.markdown).write_text(md)
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    def _add_common(p: argparse.ArgumentParser) -> None:
        p.add_argument("--bin-a", required=True, help="Baseline sidewinder binary")
        p.add_argument("--bin-b", required=True, help="Candidate sidewinder binary")
        p.add_argument("--label-a", default="A (base)", help="Display label for A")
        p.add_argument("--label-b", default="B (cand)", help="Display label for B")
        p.add_argument("--graph", required=True, help="Input .swmap graph")
        p.add_argument("--rounds", type=int, default=5, help="Number of balanced A/B/B/A rounds")
        p.add_argument("--out", help="Optional JSON output path")
        p.add_argument("--markdown", help="Optional Markdown output path")

    p_h = sub.add_parser("hierarchy", help="Alternating A/B hierarchy build/customization benchmark")
    _add_common(p_h)
    p_h.add_argument("--from-hier", help="Optional existing .hier to benchmark customization only")
    p_h.add_argument("--customize", help="Comma-separated scalar profiles")
    p_h.add_argument("--turn-tables", help="Comma-separated turn-table profiles")
    p_h.add_argument("--tt-format", type=int, choices=[1, 2, 3], help="Turn-table format")
    p_h.add_argument("--tt-hot-min", type=int, help="SWTTCH02/SWTTCH03 hot_min threshold")
    p_h.add_argument("--no-down", action="store_true", help="Pass --no-down to sidewinder hierarchy")
    p_h.add_argument("--distance", action="store_true", help="Pass --distance to sidewinder hierarchy")
    p_h.add_argument("--threads", type=int, help="Optional thread count")
    p_h.add_argument("--dry-run", action="store_true", help="Pass --dry-run (skip writing files)")

    p_r = sub.add_parser("route", help="Alternating A/B HTTP routing benchmark")
    _add_common(p_r)
    p_r.add_argument("--trips", default="bench/trips.json", help="Trips JSON file")
    p_r.add_argument("--profiles", default="bike:safer,bike:direct,car:fastest", help="Comma-separated mode:profile list")
    p_r.add_argument("--preferences", help="Optional JSON preferences object")
    p_r.add_argument("--modifiers", help="Optional JSON modifiers object")
    p_r.add_argument("--slim", action="store_true", help="Request slim polyline+steps responses")
    p_r.add_argument("--lazy-weights", action="store_true", help="Pass --lazy-weights to serve")
    p_r.add_argument("--workers-a", type=int, help="Optional --workers for A")
    p_r.add_argument("--workers-b", type=int, help="Optional --workers for B")

    args = ap.parse_args(argv)
    if args.cmd == "hierarchy":
        return run_hierarchy_ab(args)
    return run_route_ab(args)


if __name__ == "__main__":
    raise SystemExit(main())
