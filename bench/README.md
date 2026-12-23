# Sidewinder Clean-Room Benchmarks

Reproducible build, memory, latency, and route-quality benchmarks using Python 3's standard library only (no `pip install` needed), open OpenStreetMap extracts, and optional local open-source containers.

## Files

- `trips.json` — public coordinate pairs within the bundled `tests/fixtures/tower-grove.osm.pbf` fixture (swap in your own `{"trip-name": [[lon1, lat1], [lon2, lat2]]}` JSON for any city or state).
- `trips-missouri.json` — 26 public Missouri coordinate pairs spanning urban (`short`, `<15 km`), regional (`medium`, `15–150 km`), and cross-state (`long`, `>=150 km`) distances for benchmarking Geofabrik's `missouri-latest.osm.pbf`.
- `perf.py` — one-command benchmark runner. Builds a `SWMAP005` graph, `.areas`, `--no-down` hierarchy, `SWDIST01`, scalar weights, and `SWTTCH02` Turn-Table CCH sidecars (or serves an existing `.swmap`), starts `sidewinder serve`, and measures machine/dataset provenance, per-stage build wall time and peak RSS, disk footprint breakdown, warm serving RSS, first-pass and warm persistent HTTP/1.1 query latencies across built-in (default + slim) and custom profiles, plus `3.4.0` workloads (alternatives, 1×N and N×M matrices, forward & reverse isochrones, `/v1/compare`, `/v1/tradeoffs`, and `/v1/annotate` plain / `audit` / `audit+repair`). Emits JSON (`--out`) and GitHub-flavored Markdown tables (`--markdown` / `--render-md`).
- `quality.py` — queries a running Sidewinder server and reports busy-street share, bike-infrastructure share, signaled vs. unsignaled busy crossings, distance, and turns/km.
- `compare.py` — compares Sidewinder against local open-source **GraphHopper**, **Valhalla**, and/or **OSRM** servers on identical trip pairs over persistent HTTP/1.1 keep-alive with warmup and repeated passes, scoring every engine's returned geometry through Sidewinder's `POST /v1/annotate` endpoint so all engines are measured with the exact same street/crossing ruler.
- `_common.py` — shared HTTP/1.1 keep-alive client, machine/engine/dataset metadata collectors, RSS parsers, and statistics helpers.
- `test_bench.py` — standard-library unit tests (`python3 -m unittest discover -s bench`).

## Quick Run on the Bundled Fixture

```sh
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --trips bench/trips.json \
  --out /tmp/sidewinder-fixture.json \
  --markdown /tmp/sidewinder-fixture.md
```

Re-render any saved JSON report to Markdown without re-running benchmarks:

```sh
python3 bench/perf.py --render-md /tmp/sidewinder-fixture.json
```

## Full Regional Extract Run (Example: Missouri)

Download Geofabrik's `missouri-latest.osm.pbf` and run the full `3.4.0` build + serve suite (`SWMAP005` + `--no-down` + `SWTTCH02` + `SWDIST01`):

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json \
  --repeat 5 \
  --out /tmp/sidewinder-missouri.json \
  --markdown /tmp/sidewinder-missouri.md
```

To benchmark an already-built `.swmap` (with its companion sidecars beside it) without rebuilding:

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --graph /path/to/region.swmap \
  --trips bench/trips-missouri.json \
  --out /tmp/sidewinder-serve.json
```

**Note on cold vs. warm timings:** When `perf.py --pbf` builds a graph and immediately starts `sidewinder serve`, the OS page cache is already populated with the newly written files; `First-Pass p50` therefore measures first-touch process initialization rather than cold-disk NVMe page faults. To measure true cold-disk page faults on Linux, flush OS page caches (`sync && echo 3 | sudo tee /proc/sys/vm/drop_caches`) before starting `perf.py --graph ... --warmup 1 --repeat 1`.

## Comparing Against Local OSS Engines (Docker)

To compare Sidewinder against open-source GraphHopper 11.1, Valhalla, and OSRM on any Geofabrik extract (for example `region.osm.pbf` in `./data`):

### 1. Sidewinder (port `8780`)

```sh
./target/release/sidewinder build --pbf ./data/region.osm.pbf --region bench --format 5 --out ./data/out/bench.swmap
./target/release/sidewinder areas --graph ./data/out/bench.swmap --pbf ./data/region.osm.pbf
./target/release/sidewinder hierarchy --graph ./data/out/bench.swmap --no-down \
  --customize safer,direct,explore,walk-direct,car \
  --turn-tables safer,direct,car --tt-format 2 --distance
./target/release/sidewinder serve --graph ./data/out/bench.swmap --port 8780
```

### 2. GraphHopper 11.1 (port `8989`)

```sh
docker run --rm -p 8989:8989 \
  -v "$PWD/data:/data" \
  israelhikingmap/graphhopper:11.1 \
  --input /data/region.osm.pbf --host 0.0.0.0 --port 8989
```

### 3. Valhalla (port `8002`)

```sh
docker run --rm -p 8002:8002 \
  -v "$PWD/data:/custom_files" \
  ghcr.io/gis-ops/docker-valhalla/valhalla:latest
```

### 4. OSRM (bicycle or car profile, CH or MLD, port `5000`)

```sh
docker run --rm -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-extract -p /opt/bicycle.lua /data/region.osm.pbf
# For CH:
docker run --rm -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-contract /data/region.osrm
docker run --rm -p 5000:5000 -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-routed --algorithm ch /data/region.osrm
```

### 5. Run the comparison

```sh
python3 bench/compare.py \
  --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips-missouri.json \
  --mode bike \
  --profile direct \
  --slim \
  --warmup 2 \
  --repeat 5 \
  --out /tmp/compare-report.json
```

Pass any subset of `--graphhopper`, `--valhalla`, `--osrm` alongside `--sidewinder`. Omit `--slim` to benchmark Sidewinder's default rich response (`geojson` + `classes` + `infra` + `crossings` + `summary`).

## Running Benchmark Harness Tests

```sh
python3 -m py_compile bench/_common.py bench/perf.py bench/compare.py bench/quality.py bench/test_bench.py
python3 -m unittest discover -s bench -v
```
