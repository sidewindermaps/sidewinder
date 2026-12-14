# Benchmarks

How Sidewinder measures build speed, memory footprint, query latency, and route quality, and how to reproduce every number locally on any Geofabrik OpenStreetMap extract.

All tooling in [`bench/`](../bench/README.md) is **100% clean-room**: it uses only open OpenStreetMap extracts, public coordinates, and optional local open-source containers (GraphHopper, Valhalla, OSRM). No paid routing API caches or proprietary trip datasets are required or bundled.

## Reference Scale Measurements

Measured on release builds (`cargo build --release`) from public Geofabrik `.osm.pbf` extracts:

### Hierarchy Build & Customization (10-core Apple Silicon laptop, 24 GB RAM)

| Metric | Missouri (US state) | California (large state) | SW US (multi-state) |
|---|---:|---:|---:|
| Junctions | 2,066,438 | 6,519,155 | 10,051,169 |
| Hierarchy arcs (arcs / junction) | 7.58 M (3.67) | 28.17 M (4.32) | 42.66 M (4.24) |
| Elimination tree depth, max (mean) | 675 (282) | 1,078 (329) | 1,116 (381) |
| Nested dissection order + contraction | 9.7 s + 0.07 s | 42.8 s + 0.24 s | 74.1 s + 0.39 s |
| Query-side `.hier` footprint (`12n + 4A`) | 55 MB | 191 MB | 291 MB |
| 1 profile weights (`.hier.<hash>`, `u16`) | ~30 MB | ~112 MB | ~170 MB |
| Customize `safer` (weights + triangles) | 0.95 s | 3.7 s | 5.8 s |
| Peak RSS during hierarchy build | 1.16 GB | 2.57 GB | 3.35 GB |

Every long-trip CCH-potential search returns the exact same minimum cost (to the last `f32` bit) as unbounded Dijkstra, while keeping 330–560 km California `safer` bike legs under 450 ms.

### Multi-Engine Competitor Benchmark (Missouri, 6-CPU Linux `arm64`, 10 GiB RAM)

Measured in native `linux/arm64` containers (zero emulation) over persistent loopback HTTP/1.1 (`127.0.0.1`, one container running at a time) from the same Geofabrik `missouri-latest.osm.pbf` (`190 MB`, `2.07 M` junctions, no DEM elevation in any engine). Native Rust/C++ servers ran 1 full warm-up pass and GraphHopper (Java 21) ran 3 full JIT warm-up passes, followed by 5 timed passes. Latencies are **p50 (p95) of per-trip HTTP wall medians**.

Sidewinder `3.1.2` was measured in both its **default** rich response (`geometry: "geojson"`, steps, busyness classes, bike infrastructure, and named crossings) and **slim** mode (`geometry: "polyline"`, `crossings: false`, `classes: false`, `infra: false`, keeping full turn-by-turn `steps`) to match GraphHopper (`points_encoded=true, instructions=true`) and OSRM (`overview=full, steps=true`).

#### Build Time, Disk Size, Startup & Warm Memory

| Engine | Profiles Built | Build Time (6 CPUs) | Disk Size | Startup | Warm RSS |
|---|---|---:|---:|---:|---:|
| **Sidewinder `3.1.2` Standard** (`SWMAP005 + --no-down + --distance`) | All modes + areas + 8 CCH + `SWDIST01` | **`21.7 s`** | `735 MB` | `0.45 s` | **`721 MiB`** |
| **Sidewinder `3.1.2` + Bike TT** (`safer.tt` + `direct.tt`) | Same + full `.hier` + 2 Turn-Table CCH | `37.9 s` | `1,033 MB` | `0.80 s` | `905 MiB` |
| **Sidewinder `3.1.2` + Car TT** (`car.tt` + `car-no-highways.tt`) | All modes + 6 CCH + 2 Car Turn-Table CCH | `23.8 s` | `882 MB` | `0.77 s` | **`590 MiB`** |
| **Valhalla `3.9.1`** | All modes (dynamic costing) | `61.5 s` | `502 MB` | `0.31 s` | `4,661 MiB` |
| **GraphHopper `11.1`** (bike+foot / car) | 2 prof (`bike` CH+LM, `foot` LM) / 1 prof (`car` CH+LM) | `97.4 s` / `338.4 s` | `568` / `453 MB` | `1.5–1.9 s` | `3,032` / `2,661 MiB` |
| **OSRM `v26.11.0` MLD** | 1 profile (`bicycle.lua` / `car.lua`) | `93.7 s` / `130.1 s` | `1,884` / `1,833 MB` | `1.4–1.5 s` | `1,244` / `1,251 MiB` |
| **OSRM `v26.11.0` CH** | 1 profile (`bicycle.lua` / `car.lua`) | `282.6 s` / `380.7 s` | `1,883` / `1,610 MB` | `1.3–1.4 s` | `1,202` / `1,018 MiB` |

#### Driving Latency (`n = 113` trips, 5 km to 467 km, full turn-by-turn)

| Engine & Mode | `5 km` | `15 km` | `30 km` | `60 km` | Regional `113 km` | Cross-state `467 km` |
|---|---:|---:|---:|---:|---:|---:|
| **Sidewinder `3.1.2` `car.tt` (slim)** | **`0.39 ms`** | **`0.50 ms`** | **`0.58 ms`** | **`0.65 ms`** | **`0.74 ms`** | **`1.55 ms`** |
| **Sidewinder `3.1.2` `car.tt` (default)** | `0.40 ms` | `0.53 ms` | `0.62 ms` | `0.72 ms` | `0.84 ms` | `1.75 ms` |
| **OSRM CH** (`car.lua`, fixed) | `0.44 ms` | `0.65 ms` | `0.77 ms` | `1.01 ms` | `1.06 ms` | `2.24 ms` |
| **OSRM MLD** (`car.lua`, fixed) | `0.40 ms` | `0.67 ms` | `0.78 ms` | `1.04 ms` | `1.18 ms` | `2.85 ms` |
| **GraphHopper `11.1` CH** (`car` turn costs, fixed) | `1.19 ms` | `1.42 ms` | `1.72 ms` | `2.23 ms` | `2.07 ms` | `3.39 ms` |
| **Sidewinder `3.1.2` Standard** (`car`, no `.tt`) | `1.18 ms` | `1.49 ms` | `1.45 ms` | `1.45 ms` | `2.31 ms` | `8.62 ms` |
| **Valhalla `3.9.1`** (`auto`, flexible) | `5.88 ms` | `7.45 ms` | `7.19 ms` | `10.36 ms` | `16.85 ms` | `17.08 ms` |
| **GraphHopper `11.1` LM** (`car`, flexible) | `1.97 ms` | `5.74 ms` | `11.19 ms` | `23.37 ms` | `12.95 ms` | `24.51 ms` |

On `no-highways` driving (`30 km` / `496 km`), Sidewinder `car-no-highways.tt` answers in **`0.73` / `2.96 ms`** (`4.79` / `67.1 ms` without `.tt`), vs. Valhalla `10.2` / `24.0 ms` and GraphHopper LM `28.5` / `958 ms`.

#### Bike, Walk, Custom Profiles, Matrices & Isochrones

| Workload | Sidewinder `3.1.2` *(slim / default)* | OSRM CH | OSRM MLD | GraphHopper CH | GraphHopper LM | Valhalla |
|---|---:|---:|---:|---:|---:|---:|
| **City bike direct (`8 km`, `n=38`)** | **`0.71` / `0.76 ms`** *(`direct.tt`)* | **`0.62 ms`** | `1.35 ms` | `1.43 ms` | `4.72 ms` | `10.77 ms` |
| **Regional bike direct (`124 km`, `n=11`)** | **`1.46` / `2.00 ms`** *(`direct.tt`)* | `2.29 ms` | `3.60 ms` | `2.88 ms` | `6.22 ms` | `112.8 ms` |
| **Cross-state bike direct (`508 km`, `n=6`)** | **`3.29` / `5.63 ms`** *(`2.65 ms` no steps)* | `5.75 ms` | `7.85 ms` | `6.19 ms` | `53.6 ms` | `423.8 ms` |
| **City bike safety (`8.5 km`, `n=38`)** | **`0.72 ms`** *(`safer.tt`; `1.40 ms` no `.tt`)* | — | — | — | — | `10.43 ms` |
| **Custom dynamic bike (`8` / `124` / `508 km`)** | **`1.84` / `66.0` / `145.8 ms`** | — | — | — | `7.86` / `96.8` / `402.9 ms` | `11.0` / `102.8 ms` / — |
| **City walk (`2.5 km`, `n=12`)** | **`0.39` / `0.41 ms`** | — | — | — | `1.78 ms` | `3.83 ms` |
| **Bike matrix `1×8` / `1×20`** (`direct`, no `.tt`) | **`1.16–1.34` / `2.36–2.71 ms`** | `1.43` / `3.36 ms` | `3.65` / `6.34 ms` | — | — | `21.3` / `27.6 ms` |
| **20-min bike isochrone (3 bands, `n=10`)** | `48–54 ms` *(barrier-aware)* | — | — | — | `232.2 ms` | **`21.7 ms`** *(coarse grid)* |

**Honest scope & limitations:**
- Turn-Table CCH (`.tt`) accelerates whichever built-in profiles you opt into at build time (`sidewinder hierarchy --turn-tables ...`). Profiles without a `.tt` sidecar run on CCH potentials (`0.8–22 ms` on Missouri bike/car direct).
- Routes hitting complex multi-edge via-way turn restrictions fall back automatically to exact CCH-guided A\* to preserve 100% legal-route parity.
- OSRM CH's many-to-many PHAST remains faster on large square (`N×N`) matrices; Valhalla's coarser grid is faster for isochrones; and Sidewinder models mapped open-road character rather than live traffic feeds or truck/VRP fleet dispatch.

### Continental & Transit Scale (12-thread NVMe Linux server, 64 GB RAM)

- **North America** (~20.5 GB `.osm.pbf`, ~105 M junctions): builds in ~43 min at ~32 GB peak RSS into a ~20.1 GiB `SWMAP005` graph (`safer.tt` `5.39 GiB` in `6m 39s`, `car.tt` `3.74 GiB` in `3m 53s`, `direct.tt` `6.71 GiB` in `6m 23s`, peak `<= 41 GiB` RSS). Served memory-mapped with Hilbert spatial layout; typical urban routes across 30 US metros answer in `13–16 ms` engine median even before `.tt` activation.
- **Public transit (RAPTOR):** Full-country Netherlands GTFS (744,075 trips, 74,910 stops, 14.6 M stop times) builds in ~7 s into a 35.7 MB `.swmap.transit` file; 120 km cross-country RAPTOR searches run in ~15 ms median (~110 ms full HTTP round-trip including street access/egress routing).

## Reproducing Locally

See [`bench/README.md`](../bench/README.md) for full options:

```sh
# 1. Measure build, areas, hierarchy, warm RSS, and HTTP p50/p95/p99 latency on the bundled fixture
python3 bench/perf.py --pbf tests/fixtures/tower-grove.osm.pbf --trips bench/trips.json

# 2. Score route quality (busy-street share, bike-infra share, unlit busy crossings, turns)
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips.json --mode bike --profile safer

# 3. Compare Sidewinder against local OSS GraphHopper 11.1 / Valhalla / OSRM containers
python3 bench/compare.py --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips.json
```

When benchmarking on your own state or country `.osm.pbf`, record your CPU model, core count, RAM, NVMe/SSD model, `sidewinder --version`, and Geofabrik extract date alongside the JSON report produced by `bench/perf.py`.
