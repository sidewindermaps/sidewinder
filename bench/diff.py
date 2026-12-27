#!/usr/bin/env python3
"""Compare two `bench/perf.py` JSON reports (schema v2 or v3) side-by-side.

Standard library only. Designed for continuity across engine releases, graph
formats (`SWTTCH02` vs `SWTTCH03` vs `--tt-format 0` pure-scalar A*), and
worker configurations. Reports speedup ratios (`base / cand`, >1.00x = faster),
signed deltas (`(cand / base - 1) * 100%`, negative = faster/smaller), and
settled-work changes, while warning clearly if machine or dataset SHA-256
differ between reports.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

BUCKET_ORDER = ("short", "medium", "long")
BUCKET_LABELS = {
    "short": "Short (<15 km)",
    "medium": "Medium (15-150 km)",
    "long": "Long (>=150 km)",
}


def _fmt_ratio(base: float, cand: float) -> str:
    if base <= 0.0 or cand <= 0.0:
        return "—"
    ratio = base / cand
    delta_pct = (cand / base - 1.0) * 100.0
    sign = "+" if delta_pct > 0 else ""
    bold = "**" if (ratio >= 1.15 or ratio <= 0.87) else ""
    return f"{bold}{ratio:.2f}×{bold} ({sign}{delta_pct:.1f}%)"


def _fmt_size_delta(base: float, cand: float) -> str:
    if base <= 0.0:
        return "—"
    delta = cand - base
    pct = (cand / base - 1.0) * 100.0
    sign = "+" if delta > 0 else ""
    return f"{sign}{delta:.2f} ({sign}{pct:.1f}%)"


def _report_label(rep: dict[str, Any], fallback: str) -> str:
    eng = rep.get("engine") or {}
    ver = eng.get("version")
    commit = eng.get("git_commit")
    if ver and commit:
        return f"{ver} ({commit})"
    if ver:
        return str(ver)
    return fallback


def render_diff_markdown(
    base: dict[str, Any],
    cand: dict[str, Any],
    *,
    base_label: str | None = None,
    cand_label: str | None = None,
) -> str:
    lbl_a = base_label or _report_label(base, "Baseline")
    lbl_b = cand_label or _report_label(cand, "Candidate")
    lines: list[str] = [f"## Benchmark Diff: `{lbl_a}` → `{lbl_b}`", ""]

    # Provenance & comparability checks
    warnings: list[str] = []
    ma, mb = base.get("machine") or {}, cand.get("machine") or {}
    if ma.get("cpu_model") != mb.get("cpu_model") or ma.get("arch") != mb.get("arch"):
        warnings.append(
            f"Machine differs: `{ma.get('cpu_model')} ({ma.get('arch')})` vs `{mb.get('cpu_model')} ({mb.get('arch')})`"
        )
    da, db = base.get("dataset") or {}, cand.get("dataset") or {}
    if da.get("sha256") and db.get("sha256") and da.get("sha256") != db.get("sha256"):
        warnings.append(
            f"Dataset SHA-256 differs: `{da.get('filename')}` (`{da['sha256'][:12]}`) vs `{db.get('filename')}` (`{db['sha256'][:12]}`)"
        )
    if base.get("trips_count") != cand.get("trips_count"):
        warnings.append(f"Trip count differs: `{base.get('trips_count')}` vs `{cand.get('trips_count')}`")

    lines.append(f"- **Baseline:** `{lbl_a}` (`{base.get('timestamp_utc', 'unknown')}`)")
    lines.append(f"- **Candidate:** `{lbl_b}` (`{cand.get('timestamp_utc', 'unknown')}`)")
    for w in warnings:
        lines.append(f"- **Note:** {w}")
    lines.append("")

    # Build comparison
    ba, bb = base.get("build"), cand.get("build")
    if isinstance(ba, dict) and isinstance(bb, dict):
        lines.append("### Build & Memory Comparison")
        lines.append("")
        lines.append(f"| Stage | {lbl_a} | {lbl_b} | Speedup / Δ | Peak RSS ({lbl_a} → {lbl_b}) |")
        lines.append("|---|---:|---:|---:|---:|")
        for stage in ("build", "areas", "character", "hierarchy", "transit"):
            sa, sb = ba.get(stage), bb.get(stage)
            if not sa and not sb:
                continue
            a_s = f"{sa['seconds']:.2f} s" if sa else "—"
            b_s = f"{sb['seconds']:.2f} s" if sb else "—"
            spd = _fmt_ratio(sa["seconds"], sb["seconds"]) if (sa and sb) else "—"
            ra = f"{sa['peak_rss_mb']:.1f} MiB" if (sa and sa.get("peak_rss_mb") is not None) else "—"
            rb = f"{sb['peak_rss_mb']:.1f} MiB" if (sb and sb.get("peak_rss_mb") is not None) else "—"
            lines.append(f"| `{stage}` | {a_s} | {b_s} | {spd} | {ra} → {rb} |")
        core_a = ba.get("total_core_s", ba.get("total_s"))
        core_b = bb.get("total_core_s", bb.get("total_s"))
        if core_a is not None and core_b is not None and (core_a != ba.get("total_s") or core_b != bb.get("total_s")):
            lines.append(
                f"| *Core (`build+areas+hierarchy`)* | *{core_a:.2f} s* | *{core_b:.2f} s* | "
                f"{_fmt_ratio(core_a, core_b)} | — |"
            )
        if ba.get("total_s") is not None and bb.get("total_s") is not None:
            ra = f"{ba['peak_rss_mb']:.1f} MiB" if ba.get("peak_rss_mb") is not None else "—"
            rb = f"{bb['peak_rss_mb']:.1f} MiB" if bb.get("peak_rss_mb") is not None else "—"
            lines.append(
                f"| **Total** | **{ba['total_s']:.2f} s** | **{bb['total_s']:.2f} s** | "
                f"{_fmt_ratio(ba['total_s'], bb['total_s'])} | **{ra} → {rb}** |"
            )
        lines.append("")

    # Disk & serving RSS comparison
    dka, dkb = base.get("disk") or {}, cand.get("disk") or {}
    sva, svb = base.get("server") or {}, cand.get("server") or {}
    if dka or dkb or sva or svb:
        lines.append("### Footprint & Runtime Comparison")
        lines.append("")
        lines.append(f"| Metric | {lbl_a} | {lbl_b} | Δ |")
        lines.append("|---|---:|---:|---:|")
        ca, cb = dka.get("components_mb") or {}, dkb.get("components_mb") or {}
        for label, key in (
            ("Base graph (`.swmap`)", "graph_swmap"),
            ("Areas (`.areas`)", "areas"),
            ("Street character (`.char`)", "character"),
            ("Hierarchy (`.hier`)", "hierarchy"),
            ("Distance (`.hier.dist`)", "distance"),
            ("Scalar weights", "weights"),
            ("Turn-Table CCH (`.tt`)", "turn_tables"),
            ("Transit (`.transit`)", "transit"),
            ("Other sidecars", "other"),
        ):
            va, vb = float(ca.get(key, 0.0)), float(cb.get(key, 0.0))
            if va > 0.0 or vb > 0.0:
                lines.append(f"| {label} | {va:.2f} MB | {vb:.2f} MB | {_fmt_size_delta(va, vb)} MB |")
        if dka.get("total_mb") is not None and dkb.get("total_mb") is not None:
            lines.append(
                f"| **Total disk** | **{dka['total_mb']:.2f} MB** | **{dkb['total_mb']:.2f} MB** | "
                f"**{_fmt_size_delta(dka['total_mb'], dkb['total_mb'])} MB** |"
            )
        if sva.get("startup_s") is not None and svb.get("startup_s") is not None:
            lines.append(
                f"| Server startup | {sva['startup_s']:.2f} s | {svb['startup_s']:.2f} s | "
                f"{_fmt_ratio(sva['startup_s'], svb['startup_s'])} |"
            )
        if sva.get("warm_rss_mb") is not None and svb.get("warm_rss_mb") is not None:
            lines.append(
                f"| Warm serving RSS | {sva['warm_rss_mb']:.1f} MiB | {svb['warm_rss_mb']:.1f} MiB | "
                f"{_fmt_size_delta(sva['warm_rss_mb'], svb['warm_rss_mb'])} MiB |"
            )
        lines.append("")

    def _diff_bucketed(title: str, section_key: str) -> None:
        sa, sb = base.get(section_key) or {}, cand.get(section_key) or {}
        shared = [k for k in sa if k in sb]
        if not shared:
            return
        lines.append(f"### {title}")
        lines.append("")
        lines.append(f"| Workload | Bucket | {lbl_a} p50 | {lbl_b} p50 | Speedup / Δ | Work ({lbl_a} → {lbl_b}) |")
        lines.append("|---|---|---:|---:|---:|---:|")
        for name in shared:
            da_w, db_w = sa[name], sb[name]
            ba_map, bb_map = da_w.get("buckets") or {}, db_w.get("buckets") or {}
            shared_buckets = [b for b in BUCKET_ORDER if b in ba_map and b in bb_map]
            if len(shared_buckets) > 1:
                for b in shared_buckets:
                    wa, wb = ba_map[b]["warm"], bb_map[b]["warm"]
                    if wa.get("count", 0) == 0 or wb.get("count", 0) == 0:
                        continue
                    lines.append(
                        f"| `{name}` | {BUCKET_LABELS[b]} | {wa['p50_ms']:.2f} ms | **{wb['p50_ms']:.2f} ms** | "
                        f"{_fmt_ratio(wa['p50_ms'], wb['p50_ms'])} | {wa['p50_work']:,} → {wb['p50_work']:,} |"
                    )
            else:
                wa, wb = da_w["warm"], db_w["warm"]
                if wa.get("count", 0) == 0 or wb.get("count", 0) == 0:
                    continue
                b_lbl = BUCKET_LABELS[shared_buckets[0]] if shared_buckets else "All"
                lines.append(
                    f"| `{name}` | {b_lbl} | {wa['p50_ms']:.2f} ms | **{wb['p50_ms']:.2f} ms** | "
                    f"{_fmt_ratio(wa['p50_ms'], wb['p50_ms'])} | {wa['p50_work']:,} → {wb['p50_work']:,} |"
                )
        lines.append("")

    def _diff_batches(title: str, section_key: str) -> None:
        sa, sb = base.get(section_key) or {}, cand.get(section_key) or {}
        shared = [k for k in sa if k in sb]
        if not shared:
            return
        rows: list[str] = []
        for name in shared:
            wa, wb = sa[name].get("warm") or {}, sb[name].get("warm") or {}
            if wa.get("count", 0) == 0 or wb.get("count", 0) == 0:
                continue
            rows.append(
                f"| `{name}` | {wa['p50_ms']:.2f} ms | **{wb['p50_ms']:.2f} ms** | "
                f"{_fmt_ratio(wa['p50_ms'], wb['p50_ms'])} | {wa['p50_work']:,} → {wb['p50_work']:,} |"
            )
        if rows:
            lines.append(f"### {title}")
            lines.append("")
            lines.append(f"| Workload | {lbl_a} p50 | {lbl_b} p50 | Speedup / Δ | Work ({lbl_a} → {lbl_b}) |")
            lines.append("|---|---:|---:|---:|---:|")
            lines.extend(rows)
            lines.append("")

    _diff_bucketed("Routing Latency Diff", "routes")
    _diff_bucketed("Zero-Touch & Continuous Parametric Diff", "workloads_toggles")
    _diff_batches("3.4.0 Endpoint Workloads Diff", "workloads_34")
    _diff_batches("3.5.0–3.6.0 Extended Workloads Diff", "workloads_36")

    return "\n".join(lines).rstrip() + "\n"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("baseline", help="Path to baseline `perf.py` JSON report")
    ap.add_argument("candidate", help="Path to candidate `perf.py` JSON report")
    ap.add_argument("--base-label", help="Optional display label for baseline")
    ap.add_argument("--cand-label", help="Optional display label for candidate")
    ap.add_argument("--markdown", help="Optional path to write Markdown diff (default: stdout)")
    args = ap.parse_args(argv)

    base = json.loads(Path(args.baseline).read_text())
    cand = json.loads(Path(args.candidate).read_text())
    md = render_diff_markdown(base, cand, base_label=args.base_label, cand_label=args.cand_label)

    if args.markdown:
        Path(args.markdown).write_text(md)
        print(f"Wrote benchmark diff to {args.markdown}")
    else:
        sys.stdout.write(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
