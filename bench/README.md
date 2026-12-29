# Sidewinder Clean-Room Benchmarks

Reproducible build, memory, cold-disk, A/B, latency, and route-quality benchmarks using Python 3's standard library only (no `pip install` needed), open OpenStreetMap extracts, and optional local open-source containers.

## Files

- `trips.json` — public coordinate pairs within the bundled `tests/fixtures/tower-grove.osm.pbf` fixture (swap in your own `{"trip-name": [[lon1, lat1], [lon2, lat2]]}` JSON for any city or state).
- `trips-missouri.json` — 26 public Missouri coordinate pairs spanning urban (`short`, `<15 km`), regional (`medium`, `15–150 km`), and cross-state (`long`, `>=150 km`) distances for benchmarking Geofabrik's `missouri-latest.osm.pbf`. Kept unchanged across releases for 1:1 continuity.
- `perf.py` — one-command full-stack benchmark runner. By default (`v3.6.0`), builds `SWMAP005` + `.areas` + `SWCHAR01` (`.char`) + `--no-down` `.hier` + `SWDIST01` + 6 scalar weights (`safer,direct,explore,walk-chill,walk-direct,car`) + `SWTTCH03` (`safer-parametric`) and `SWTTCH02` (`direct`, `car`) Turn-Table CCH sidecars (plus optional `--gtfs` `.transit`), starts `sidewinder serve`, and measures machine/dataset provenance (including start/end host load average with contention warnings when 1-min load exceeds `2.0`), per-stage build time & peak RSS, hierarchy phase timings, disk footprint breakdown with on-disk `SW*` magics, warm serving RSS, and persistent HTTP/1.1 latencies across:
  - Core `routes` (built-in default + slim, custom bike/car — exact `3.4.0` keys preserved for continuity)
  - `workloads_toggles` (`3.5.4`–`3.6.0` zero-touch Turn-Table certificates: `avoidTolls`, `avoidFerries`, off-route/on-route soft & hard `avoid`, heading-constrained `bike/safer (heading)`, `newRider`, `car/no-highways`, single-search penalty-only `bike/custom (direct, busy=0.3)`, plus continuous unpinned `SWTTCH03` `bike/safer` `detour=0.65`)
  - `workloads_34` (`3.4.0` continuity workloads: alternatives, 1×N and N×M matrices, forward & reverse isochrones, `/v1/compare`, `/v1/tradeoffs`, `/v1/annotate` plain/`audit`/`audit+repair`)
  - `workloads_36` (`3.5.0`–`3.6.0` extended workloads: 15-minute `matrix NxN (bike/safer, 15m)`, parallel 4-leg multi-stop `/v1/route`, regional `/v1/tradeoffs`, budgeted `/v1/route`, `/v1/detours`, `/v1/loop`, `/v1/snap`, `SWCHAR01` `/v1/corridors` & character routing, optional `--gtfs` `/v1/transit` & `/v1/transit/last-departure`)
- `diff.py` — compares any two `perf.py` JSON reports (schema v2 or v3) into a side-by-side Markdown diff showing build/RSS/disk deltas, latency speedups (`X.XX×` / `±Y.Y%`), settled-work reductions, and dataset/machine comparability checks.
- `cold.py` — measures cold-disk vs. `sidewinder pin --warm --no-lock --once` hot-prefix-warmed vs. warm HTTP latencies on an existing `.swmap` graph, recording `pin --warm` duration/bytes, Linux `/proc/<pid>/io` `read_bytes`, and RSS.
- `ab.py` — alternating `A/B/B/A` comparator for two `sidewinder` binaries or serving configs (`hierarchy` subcommand with SHA-256 parity and phase breakdown; `route` subcommand with distance/duration parity and `[min..max]` spreads). Useful for x86-64 vs. ARM64 SIMD, ordering, or `--workers` comparisons.
- `quality.py` — queries a running Sidewinder server and reports distance-weighted busy-street share, bike-infrastructure share, signaled vs. unsignaled crossings, turns/km, and street-character highlights. Supports single-profile (`--mode`/`--profile`) and multi-profile Markdown tables (`--profiles bike:safer,bike:direct,bike:explore --markdown`).
- `compare.py` — compares Sidewinder against local open-source **GraphHopper**, **Valhalla**, and/or **OSRM** servers over persistent HTTP/1.1 keep-alive across four modes:
  - Default route comparison on identical trip pairs, scoring every engine's geometry through `POST /v1/annotate` (`busy %`, `protected %`, `unsignalized crossings`) with per-distance-bucket (`short`, `medium`, `long`) breakdowns and `--markdown` output
  - `--avoid-on-route` (with `--avoid-radius-m`, `--avoid-soft`, `--avoid-penalty`) — dynamic road-closure avoidance at each trip's baseline midpoint across Sidewinder (`avoid`), Valhalla (`exclude_locations`), and GraphHopper (`ch.disable=true` + `custom_model` GeoJSON `areas`); OSRM is skipped with a note
  - `--matrix` (with `--max-duration`, repeatable/comma-separated `--matrix-durations`, `--matrix-size`) — `1×N` and `N×N` urban cluster matrices across Sidewinder (`/v1/matrix`), OSRM (`/table/v1/...`), and Valhalla (`/sources_to_targets`)
  - `--isochrone` (with `--direction from|to`) — 5/10/20-minute isochrones on 5 urban anchors across Sidewinder (`/v1/isochrone`), Valhalla (`/isochrone`), and GraphHopper (`/isochrone`, requires LM/non-CH profile)
- `_common.py` — shared HTTP/1.1 keep-alive client, provenance/RSS/IO collectors, sidecar magic inspector, hierarchy JSON parser, and statistics helpers.
- `test_bench.py` — standard-library unit tests (`python3 -m unittest discover -s bench`).

## Quick Run on the Bundled Fixture

```sh
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --gtfs tests/fixtures/transit/synthetic-metro \
  --trips bench/trips.json \
  --out /tmp/sidewinder-fixture.json \
  --markdown /tmp/sidewinder-fixture.md
```

Re-render any saved JSON report (v2 or v3) to Markdown without re-running benchmarks:

```sh
python3 bench/perf.py --render-md /tmp/sidewinder-fixture.json
```

## Full Regional Extract Runs & Continuity (Example: Missouri)

### 1. Default `v3.6.0` stack (`SWMAP005` + `SWCHAR01` + `--no-down` + `SWTTCH03` `safer-parametric` + `SWTTCH02` `direct,car` + `SWDIST01`)

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json \
  --repeat 5 \
  --out /tmp/sidewinder-missouri-360.json \
  --markdown /tmp/sidewinder-missouri-360.md
```

### 2. Exact `3.4.0` stack continuity (`SWTTCH02` `safer,direct,car`, no `.char`)

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json \
  --tt-format 2 --turn-tables safer,direct,car --no-character \
  --repeat 5 \
  --out /tmp/sidewinder-missouri-tt2.json
```

### 3. Pure-scalar `SWWGHT04` A\* (`--tt-format 0`, zero `.tt` disk footprint)

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json \
  --tt-format 0 \
  --repeat 5 \
  --out /tmp/sidewinder-missouri-nott.json
```

### 4. Side-by-side continuity diff

```sh
python3 bench/diff.py /tmp/sidewinder-missouri-tt2.json /tmp/sidewinder-missouri-360.json \
  --base-label "3.6.0 (SWTTCH02)" --cand-label "3.6.0 (SWTTCH03)"
```

To benchmark an already-built `.swmap` (with its companion sidecars beside it) without rebuilding:

```sh
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --graph /path/to/region.swmap \
  --trips bench/trips-missouri.json \
  --out /tmp/sidewinder-serve.json
```

## Cold-Disk & `pin --warm` Benchmarking

Measure cold-disk vs. hot-prefix-warmed (`sidewinder pin --warm --no-lock --once`) vs. warm latencies on an existing built graph (pass `--drop-caches` on Linux with root/passwordless sudo to flush `/proc/sys/vm/drop_caches` before cold passes):

```sh
python3 bench/cold.py \
  --bin ./target/release/sidewinder \
  --graph /path/to/missouri.swmap \
  --trips bench/trips-missouri.json \
  --min-km 150 \
  --drop-caches \
  --out /tmp/sidewinder-cold.json \
  --markdown /tmp/sidewinder-cold.md
```

## Alternating A/B Binary or Config Benchmarks

Compare two binaries (or two `--workers` settings) in balanced `A/B/B/A` rounds with SHA-256 or route parity checks:

```sh
# Hierarchy customization A/B (e.g. x86-64 AVX2 or ordering comparison)
python3 bench/ab.py hierarchy \
  --bin-a /path/to/sidewinder-base \
  --bin-b /path/to/sidewinder-opt \
  --graph /path/to/missouri.swmap \
  --from-hier /path/to/missouri.swmap.hier \
  --turn-tables safer,direct,car --tt-format 2 --tt-hot-min 512 \
  --rounds 5

# HTTP routing A/B (e.g. 1 worker vs 8 workers on multi-stop/custom routes)
python3 bench/ab.py route \
  --bin-a ./target/release/sidewinder --workers-a 1 --label-a "1w" \
  --bin-b ./target/release/sidewinder --workers-b 8 --label-b "8w" \
  --graph /path/to/missouri.swmap \
  --trips bench/trips-missouri.json \
  --rounds 5
```

## Multi-Profile Route Quality Tables

```sh
python3 bench/quality.py \
  --url http://127.0.0.1:8780 \
  --trips bench/trips-missouri.json \
  --profiles bike:safer,bike:direct,bike:explore \
  --markdown -
```

## Comparing Against Local OSS Engines (Docker)

To compare Sidewinder against open-source GraphHopper 11.1, Valhalla, and OSRM on any Geofabrik extract (for example `region.osm.pbf` in `./data`):

### 1. Sidewinder (port `8780`)

```sh
./target/release/sidewinder build --pbf ./data/region.osm.pbf --region bench --format 5 --out ./data/out/bench.swmap
./target/release/sidewinder areas --graph ./data/out/bench.swmap --pbf ./data/region.osm.pbf
./target/release/sidewinder character --graph ./data/out/bench.swmap --pbf ./data/region.osm.pbf
./target/release/sidewinder hierarchy --graph ./data/out/bench.swmap --no-down \
  --customize safer,direct,explore,walk-chill,walk-direct,car \
  --turn-tables safer-parametric,direct,car --tt-format 3 --distance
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
  --markdown /tmp/compare-report.md \
  --out /tmp/compare-report.json
```

The report keys `lit_crossings` and `unlit_crossings` refer to traffic signals, independently of street lighting. `quality.py` uses route summary totals for moderate and busy roads when available. `compare.py` counts busy crossings without a mapped signal in `/v1/annotate`.

Pass any subset of `--graphhopper`, `--valhalla`, `--osrm` alongside `--sidewinder`. Omit `--slim` to benchmark Sidewinder's default rich response (`geojson` + `classes` + `infra` + `crossings` + `summary`). For GraphHopper LM-only profiles (such as `foot`) or dynamic `custom_model` comparisons, pass `--gh-ch-disable` and optionally `--gh-custom-model '<json>'` (note GraphHopper LM requires `multiply_by <= 1.0`).

Additional `compare.py` modes (all support `--markdown` and `--out`):

```sh
# Dynamic on-route midpoint road closure (hard by default; pass --avoid-soft for soft penalty)
python3 bench/compare.py \
  --sidewinder http://127.0.0.1:8780 --valhalla http://127.0.0.1:8002 --graphhopper http://127.0.0.1:8989 \
  --trips bench/trips-missouri.json --mode bike --profile safer --avoid-on-route --avoid-radius-m 25

# Urban 1xN and NxN matrices at 30m and 15m horizons (Sidewinder, Valhalla, OSRM)
python3 bench/compare.py \
  --sidewinder http://127.0.0.1:8780 --valhalla http://127.0.0.1:8002 --osrm http://127.0.0.1:5000 \
  --trips bench/trips-missouri.json --mode bike --profile safer --matrix --matrix-durations 1800,900 --matrix-size 10

# 5/10/20m isochrones on 5 urban anchors (Sidewinder, Valhalla, GraphHopper LM)
python3 bench/compare.py \
  --sidewinder http://127.0.0.1:8780 --valhalla http://127.0.0.1:8002 --graphhopper http://127.0.0.1:8989 \
  --trips bench/trips-missouri.json --mode bike --profile safer --isochrone --direction from
```

## Running Benchmark Harness Tests

```sh
python3 -m py_compile bench/_common.py bench/perf.py bench/compare.py bench/quality.py bench/diff.py bench/cold.py bench/ab.py bench/test_bench.py
python3 -m unittest discover -s bench -v
```
