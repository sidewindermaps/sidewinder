"""Shared helpers for Sidewinder's clean-room benchmark suite.

Standard library only. Provides persistent HTTP/1.1 keep-alive requests,
machine/engine/dataset provenance collection, peak RSS measurement,
distance bucketing, and percentile statistics.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import math
import os
import platform
import re
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import time
import urllib.parse
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def pick_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def haversine_m(a: list[float], b: list[float]) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(a[1]), math.radians(b[1])
    dp = p2 - p1
    dl = math.radians(b[0] - a[0])
    h = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(h)))


def initial_bearing_deg(a: list[float], b: list[float]) -> float:
    """Spherical initial compass bearing from `a` to `b` (`[lon, lat]`) in `[0.0, 360.0)`."""
    lat1, lat2 = math.radians(a[1]), math.radians(b[1])
    dlon = math.radians(b[0] - a[0])
    y = math.sin(dlon) * math.cos(lat2)
    x = math.cos(lat1) * math.sin(lat2) - math.sin(lat1) * math.cos(lat2) * math.cos(dlon)
    if x == 0.0 and y == 0.0:
        return 0.0
    return (math.degrees(math.atan2(y, x)) + 360.0) % 360.0


def route_end_headings(
    coords: list[list[float]],
    min_span_m: float = 5.0,
) -> tuple[float, float] | None:
    """Compute `(start_heading_deg, end_heading_deg)` from a route polyline."""
    if len(coords) < 2:
        return None
    start_pt = coords[0]
    start_next = next(
        (c for c in coords[1:] if haversine_m(start_pt, c) >= min_span_m),
        coords[1],
    )
    end_pt = coords[-1]
    end_prev = next(
        (c for c in reversed(coords[:-1]) if haversine_m(c, end_pt) >= min_span_m),
        coords[-2],
    )
    if haversine_m(start_pt, start_next) <= 0.0 or haversine_m(end_prev, end_pt) <= 0.0:
        return None
    start_deg = round(initial_bearing_deg(start_pt, start_next), 1) % 360.0
    end_deg = round(initial_bearing_deg(end_prev, end_pt), 1) % 360.0
    return (start_deg, end_deg)


def span_distance_m(coords: list[list[float]], start: int, end: int) -> float:
    hi = min(end, len(coords) - 1)
    lo = max(0, start)
    return sum(haversine_m(coords[i], coords[i + 1]) for i in range(lo, hi))


def offset_point_m(lon: float, lat: float, bearing_deg: float, dist_m: float) -> list[float]:
    """Offset `[lon, lat]` by `dist_m` meters along `bearing_deg` (0 = north, 90 = east)."""
    brng = math.radians(bearing_deg)
    dlat = (dist_m * math.cos(brng)) / 111_320.0
    cos_lat = max(0.01, math.cos(math.radians(lat)))
    dlon = (dist_m * math.sin(brng)) / (111_320.0 * cos_lat)
    return [round(lon + dlon, 6), round(max(-89.9, min(89.9, lat + dlat)), 6)]


def square_polygon_m(lon: float, lat: float, half_side_m: float) -> list[list[float]]:
    """Build a closed CCW square ring centered at `[lon, lat]` with side `2 * half_side_m`."""
    dlat = half_side_m / 111_320.0
    cos_lat = max(0.01, math.cos(math.radians(lat)))
    dlon = half_side_m / (111_320.0 * cos_lat)
    sw = [round(lon - dlon, 6), round(lat - dlat, 6)]
    se = [round(lon + dlon, 6), round(lat - dlat, 6)]
    ne = [round(lon + dlon, 6), round(lat + dlat, 6)]
    nw = [round(lon - dlon, 6), round(lat + dlat, 6)]
    return [sw, se, ne, nw, sw]


def select_urban_cluster(
    trips: dict[str, list[list[float]]],
    max_radius_m: float = 20_000.0,
) -> list[list[float]]:
    """Pick a cluster of unique urban coordinates suitable for matrix and isochrone tests."""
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


def distance_bucket(straight_m: float) -> str:
    if straight_m < 15_000.0:
        return "short"
    if straight_m < 150_000.0:
        return "medium"
    return "long"


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    if len(s) == 1:
        return float(s[0])
    pos = (len(s) - 1) * max(0.0, min(1.0, p))
    lo = int(math.floor(pos))
    hi = min(len(s) - 1, lo + 1)
    frac = pos - lo
    return float(s[lo] + (s[hi] - s[lo]) * frac)


def summarize_latencies(
    latencies_ms: list[float],
    works: list[int] | None = None,
    engine_ms: list[float] | None = None,
) -> dict[str, Any]:
    if not latencies_ms:
        out: dict[str, Any] = {
            "count": 0,
            "p50_ms": 0.0,
            "p95_ms": 0.0,
            "p99_ms": 0.0,
            "mean_ms": 0.0,
            "min_ms": 0.0,
            "max_ms": 0.0,
            "p50_work": 0,
        }
        if engine_ms is not None:
            out["p50_engine_ms"] = 0.0
        return out
    out = {
        "count": len(latencies_ms),
        "p50_ms": round(percentile(latencies_ms, 0.50), 3),
        "p95_ms": round(percentile(latencies_ms, 0.95), 3),
        "p99_ms": round(percentile(latencies_ms, 0.99), 3),
        "mean_ms": round(statistics.fmean(latencies_ms), 3),
        "min_ms": round(min(latencies_ms), 3),
        "max_ms": round(max(latencies_ms), 3),
        "p50_work": int(statistics.median(works)) if works else 0,
    }
    if engine_ms:
        out["p50_engine_ms"] = round(percentile(engine_ms, 0.50), 3)
    return out


def _cmd_out(cmd: list[str], cwd: str | None = None) -> str | None:
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, cwd=cwd, timeout=5)
        if proc.returncode == 0:
            val = proc.stdout.strip()
            return val or None
    except Exception:
        pass
    return None


def get_load_avg() -> list[float] | None:
    if not hasattr(os, "getloadavg"):
        return None
    try:
        return [round(float(x), 2) for x in os.getloadavg()]
    except OSError:
        return None


def collect_machine_metadata() -> dict[str, Any]:
    system = platform.system()
    cpu_model = platform.processor() or None
    physical_cores: int | None = None
    ram_gib: float | None = None
    os_name = f"{system} {platform.release()}"

    if system == "Darwin":
        cpu_model = _cmd_out(["sysctl", "-n", "machdep.cpu.brand_string"]) or cpu_model
        phys = _cmd_out(["sysctl", "-n", "hw.physicalcpu"])
        if phys and phys.isdigit():
            physical_cores = int(phys)
        mem = _cmd_out(["sysctl", "-n", "hw.memsize"])
        if mem and mem.isdigit():
            ram_gib = round(int(mem) / (1024 ** 3), 2)
        prod = _cmd_out(["sw_vers", "-productName"])
        ver = _cmd_out(["sw_vers", "-productVersion"])
        if prod and ver:
            os_name = f"{prod} {ver}"
    elif system == "Linux":
        try:
            cpuinfo = Path("/proc/cpuinfo").read_text(errors="replace")
            for line in cpuinfo.splitlines():
                if line.lower().startswith(("model name", "hardware", "model\t")):
                    _, _, val = line.partition(":")
                    if val.strip():
                        cpu_model = val.strip()
                        break
            pairs: set[tuple[str, str]] = set()
            phys_id = core_id = None
            for line in cpuinfo.splitlines():
                if line.startswith("physical id"):
                    phys_id = line.partition(":")[2].strip()
                elif line.startswith("core id"):
                    core_id = line.partition(":")[2].strip()
                elif not line.strip():
                    if phys_id is not None and core_id is not None:
                        pairs.add((phys_id, core_id))
                    phys_id = core_id = None
            if pairs:
                physical_cores = len(pairs)
        except OSError:
            pass
        try:
            for line in Path("/proc/meminfo").read_text(errors="replace").splitlines():
                if line.startswith("MemTotal:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        ram_gib = round(int(parts[1]) / (1024 ** 2), 2)
                    break
        except OSError:
            pass
        try:
            for line in Path("/etc/os-release").read_text(errors="replace").splitlines():
                if line.startswith("PRETTY_NAME="):
                    os_name = line.split("=", 1)[1].strip().strip('"')
                    break
        except OSError:
            pass

    return {
        "os": os_name,
        "kernel": f"{system} {platform.release()}",
        "arch": platform.machine(),
        "cpu_model": cpu_model or "unknown",
        "logical_cores": os.cpu_count() or 1,
        "physical_cores": physical_cores,
        "ram_gib": ram_gib,
        "python": platform.python_version(),
        "load_avg": get_load_avg(),
    }


def collect_engine_metadata(bin_path: str | Path | None = None, repo_root: Path | None = None) -> dict[str, Any]:
    meta: dict[str, Any] = {}
    if bin_path is not None:
        ver = _cmd_out([str(bin_path), "--version"])
        if ver:
            meta["version_output"] = ver
            parts = ver.split()
            meta["version"] = parts[-1] if len(parts) >= 2 else ver
    root = repo_root or Path(__file__).resolve().parents[1]
    commit = _cmd_out(["git", "rev-parse", "--short", "HEAD"], cwd=str(root))
    if commit:
        meta["git_commit"] = commit
        status = _cmd_out(["git", "status", "--porcelain"], cwd=str(root))
        meta["git_dirty"] = bool(status)
    return meta


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def collect_dataset_metadata(path: Path, osm_as_of: str | None = None) -> dict[str, Any]:
    st = path.stat()
    meta: dict[str, Any] = {
        "filename": path.name,
        "size_bytes": st.st_size,
        "size_mb": round(st.st_size / 1e6, 2),
        "sha256": file_sha256(path),
    }
    if osm_as_of:
        meta["osm_as_of"] = osm_as_of
    return meta


def process_rss_mb(pid: int) -> float | None:
    status_path = Path(f"/proc/{pid}/status")
    if status_path.is_file():
        try:
            for line in status_path.read_text(errors="replace").splitlines():
                if line.startswith("VmRSS:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        return int(parts[1]) / 1024.0
        except OSError:
            pass
    proc = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    if proc.returncode != 0:
        return None
    try:
        return int(proc.stdout.strip()) / 1024.0
    except ValueError:
        return None


def parse_peak_rss_mb(stderr: str, stdout: str = "") -> float | None:
    # macOS `/usr/bin/time -l`: "<bytes>  maximum resident set size"
    m = re.search(r"^\s*(\d+)\s+maximum resident set size\b", stderr, re.MULTILINE)
    if m:
        return int(m.group(1)) / (1024.0 * 1024.0)
    # Linux `/usr/bin/time -v`: "Maximum resident set size (kbytes): <kb>"
    m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr)
    if m:
        return int(m.group(1)) / 1024.0
    # Fallback: Sidewinder's own stderr / JSON report
    m = re.search(r"peak memory\s+(\d+(?:\.\d+)?)\s*MB", stderr, re.IGNORECASE)
    if m:
        return float(m.group(1))
    m = re.search(r'"peak_rss_bytes"\s*:\s*(\d+)', stdout)
    if m:
        return int(m.group(1)) / (1024.0 * 1024.0)
    return None


def run_timed_with_rss(
    cmd: list[str],
    *,
    env: dict[str, str] | None = None,
    cwd: str | None = None,
) -> tuple[float, float | None, str, str]:
    wrapped = list(cmd)
    time_bin = "/usr/bin/time" if Path("/usr/bin/time").is_file() else shutil.which("time")
    if time_bin:
        sys_name = platform.system()
        if sys_name == "Darwin":
            wrapped = [time_bin, "-l", *cmd]
        elif sys_name == "Linux":
            wrapped = [time_bin, "-v", *cmd]
    t0 = time.perf_counter()
    proc = subprocess.run(wrapped, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env, cwd=cwd)
    dt = time.perf_counter() - t0
    if proc.returncode != 0:
        sys.stderr.write(f"command failed ({proc.returncode}): {' '.join(cmd)}\n")
        sys.stderr.write(proc.stderr)
        sys.exit(proc.returncode)
    peak_mib = parse_peak_rss_mb(proc.stderr, proc.stdout)
    return dt, (round(peak_mib, 1) if peak_mib is not None else None), proc.stdout, proc.stderr


def process_io_bytes(pid: int) -> dict[str, int] | None:
    """Read Linux `/proc/<pid>/io` read/write byte counters when available."""
    io_path = Path(f"/proc/{pid}/io")
    if not io_path.is_file():
        return None
    out: dict[str, int] = {}
    try:
        for line in io_path.read_text(errors="replace").splitlines():
            k, sep, v = line.partition(":")
            if not sep:
                continue
            v_str = v.strip()
            if k in ("rchar", "wchar", "read_bytes", "write_bytes") and v_str.isdigit():
                out[k] = int(v_str)
    except OSError:
        return None
    return out or None


def read_file_magic(path: Path) -> str | None:
    try:
        with path.open("rb") as f:
            raw = f.read(8)
        if len(raw) == 8 and all(32 <= b < 127 for b in raw):
            return raw.decode("ascii")
    except OSError:
        pass
    return None


def section_sha256s(path: Path, *, skip: tuple[str, ...] = ("meta",)) -> dict[str, str] | None:
    """Hash every binary section in a Sidewinder sections container (`SW*`), skipping metadata."""
    try:
        size = path.stat().st_size
        if size < 16:
            return None
        with path.open("rb") as f:
            hdr = f.read(16)
            magic = hdr[:8]
            if not magic.startswith(b"SW") or not all(32 <= b < 127 for b in magic):
                return None
            (count,) = struct.unpack("<Q", hdr[8:16])
            if count > 4096 or 16 + count * 32 > size:
                return None
            table = f.read(count * 32)
            entries: list[tuple[str, int, int]] = []
            for i in range(count):
                rec = table[i * 32 : (i + 1) * 32]
                name = rec[:16].split(b"\x00", 1)[0].decode("ascii", errors="replace")
                off, length = struct.unpack("<QQ", rec[16:32])
                if off + length > size:
                    return None
                entries.append((name, off, length))
            digests: dict[str, str] = {"__magic__": magic.decode("ascii")}
            for name, off, length in entries:
                if name in skip:
                    continue
                f.seek(off)
                h = hashlib.sha256()
                rem = length
                while rem > 0:
                    chunk = f.read(min(rem, 1024 * 1024))
                    if not chunk:
                        break
                    h.update(chunk)
                    rem -= len(chunk)
                digests[name] = h.hexdigest()
            return digests
    except OSError:
        return None


def parse_hierarchy_json(stdout: str) -> dict[str, Any] | None:
    """Extract the structured JSON summary emitted by `sidewinder hierarchy`."""
    for line in reversed(stdout.splitlines()):
        s = line.strip()
        if s.startswith("{") and s.endswith("}"):
            try:
                obj = json.loads(s)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and ("hierarchy" in obj or "turn_tables" in obj or "pool" in obj):
                return obj
    return None


def parse_pin_warm_output(stdout: str, stderr: str = "") -> dict[str, Any]:
    """Parse bytes and format summary printed by `sidewinder pin --warm --no-lock --once`."""
    combined = f"{stdout}\n{stderr}"
    out: dict[str, Any] = {}
    m = re.search(
        r"warm\s+\S+:\s+(\d+)\s+bytes\s+\(([^,]+),\s+(\d+)\s+turn-table hot prefixes\s+=\s+(\d+)\s+bytes",
        combined,
    )
    if m:
        out["warm_bytes"] = int(m.group(1))
        out["formats"] = m.group(2).strip()
        out["tt_hot_count"] = int(m.group(3))
        out["tt_hot_bytes"] = int(m.group(4))
    else:
        m2 = re.search(r"warm\s+\S+:\s+(\d+)\s+bytes\s+\(([^)]+)\)", combined)
        if m2:
            out["warm_bytes"] = int(m2.group(1))
            out["formats"] = m2.group(2).strip()
    return out


def classify_disk_footprint(graph_path: Path) -> dict[str, Any]:
    prefix = graph_path.name
    parent = graph_path.parent
    files: dict[str, int] = {}
    sidecar_magics: dict[str, str] = {}
    magic_counts: dict[str, int] = {}
    categories = {
        "graph_swmap": 0,
        "areas": 0,
        "character": 0,
        "hierarchy": 0,
        "distance": 0,
        "weights": 0,
        "turn_tables": 0,
        "transit": 0,
        "other": 0,
    }
    for p in sorted(parent.glob(f"{prefix}*")):
        if not p.is_file():
            continue
        suffix = p.name[len(prefix):]
        if suffix != "" and not suffix.startswith("."):
            continue
        sz = p.stat().st_size
        files[p.name] = sz
        magic = read_file_magic(p)
        if magic and magic.startswith("SW"):
            sidecar_magics[p.name] = magic
            magic_counts[magic] = magic_counts.get(magic, 0) + 1
        if suffix == "":
            categories["graph_swmap"] += sz
        elif suffix == ".areas":
            categories["areas"] += sz
        elif suffix == ".char":
            categories["character"] += sz
        elif suffix == ".hier":
            categories["hierarchy"] += sz
        elif suffix == ".hier.dist":
            categories["distance"] += sz
        elif suffix.startswith(".hier.") and suffix.endswith(".tt"):
            categories["turn_tables"] += sz
        elif re.fullmatch(r"\.hier\.[0-9a-f]{16}", suffix):
            categories["weights"] += sz
        elif suffix == ".transit":
            categories["transit"] += sz
        else:
            categories["other"] += sz

    total = sum(files.values())
    return {
        "total_bytes": total,
        "total_mb": round(total / 1e6, 2),
        "components_bytes": categories,
        "components_mb": {k: round(v / 1e6, 2) for k, v in categories.items()},
        "files": files,
        "sidecar_magics": sidecar_magics,
        "magic_counts": magic_counts,
    }


class HttpError(RuntimeError):
    def __init__(self, status: int, body: str) -> None:
        super().__init__(f"HTTP {status}: {body[:200]}")
        self.status = status
        self.body = body


class KeepAliveClient:
    """Persistent HTTP/1.1 client for low-overhead loopback benchmarking."""

    def __init__(self, base_url: str, key: str | None = None, timeout: float = 60.0) -> None:
        parsed = urllib.parse.urlsplit(base_url.rstrip("/"))
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError(f"unsupported URL: {base_url}")
        self.scheme = parsed.scheme
        self.host = parsed.hostname
        self.port = parsed.port or (443 if self.scheme == "https" else 80)
        self.base_path = parsed.path.rstrip("/")
        self.key = key
        self.timeout = timeout
        self._conn: http.client.HTTPConnection | None = None

    def _connect(self) -> http.client.HTTPConnection:
        if self._conn is None:
            if self.scheme == "https":
                self._conn = http.client.HTTPSConnection(self.host, self.port, timeout=self.timeout)
            else:
                self._conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        return self._conn

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except Exception:
                pass
            self._conn = None

    def __enter__(self) -> KeepAliveClient:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def request_json(self, method: str, path: str, payload: dict[str, Any] | None = None) -> tuple[dict[str, Any], float]:
        full_path = f"{self.base_path}{path}" if path.startswith("/") else f"{self.base_path}/{path}"
        body_bytes = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = {"Connection": "keep-alive"}
        if body_bytes is not None:
            headers["Content-Type"] = "application/json"
            headers["Content-Length"] = str(len(body_bytes))
        if self.key:
            headers["Authorization"] = f"Bearer {self.key}"

        for attempt in range(2):
            conn = self._connect()
            t0 = time.perf_counter()
            try:
                conn.request(method, full_path, body=body_bytes, headers=headers)
                resp = conn.getresponse()
                raw = resp.read()
                dt_ms = (time.perf_counter() - t0) * 1000.0
                if resp.status >= 400:
                    raise HttpError(resp.status, raw.decode("utf-8", errors="replace"))
                return json.loads(raw.decode("utf-8")), dt_ms
            except (http.client.RemoteDisconnected, http.client.CannotSendRequest, BrokenPipeError, ConnectionResetError):
                self.close()
                if attempt == 1:
                    raise
            except HttpError:
                raise
            except Exception:
                self.close()
                raise
        raise RuntimeError("unreachable")

    def get_json(self, path: str) -> tuple[dict[str, Any], float]:
        return self.request_json("GET", path, None)

    def post_json(self, path: str, payload: dict[str, Any]) -> tuple[dict[str, Any], float]:
        return self.request_json("POST", path, payload)
