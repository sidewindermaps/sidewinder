# Benchmarks

How Sidewinder measures build speed, memory footprint, disk usage, query latency, and route quality, and how to reproduce every number locally on any Geofabrik OpenStreetMap extract.

For the engineering record behind these numbers—implemented optimizations with preliminary vs. continental gains, evaluated dead ends and reverts (so they are not re-tested), and known benchmark coverage gaps—see [`PERFORMANCE.md`](PERFORMANCE.md).

All tooling in [`bench/`](../bench/README.md) is **100% clean-room** (Python 3 standard library only): it uses open OpenStreetMap extracts, public coordinates, and optional local open-source containers (GraphHopper, Valhalla, OSRM). No paid routing API caches or proprietary trip datasets are required or bundled.

## 1. Sidewinder `3.4.0` Full-Stack Benchmark (Missouri)

Measured on `2026-12-23` using `python3 bench/perf.py` with Sidewinder `3.4.0` (`32cf12c`, release build):

- **Machine:** Apple M5 (10 physical / 10 logical cores, 24.0 GiB RAM), macOS 27.2.1 (`arm64`)
- **Dataset:** Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, SHA-256 `d72e00feed2fa35546c94a509c2449bc406f0185a74f2cb1136989867b8fc7a9`, OSM `2026-10-12T20:21:35Z`, `2,066,438` junctions, `2,653,650` stretches, no DEM)
- **Stack:** `SWMAP005` (`--format 5`) + `.areas` + `--no-down` `.hier` + `SWDIST01` (`--distance`) + 5 scalar CCH weights (`safer,direct,explore,walk-direct,car`) + 3 `SWTTCH02` Turn-Table CCH sidecars (`--tt-format 2 --tt-hot-min 512`: `safer,direct,car`)
- **Methodology:** Persistent HTTP/1.1 keep-alive loopback (`127.0.0.1`), `bench/trips-missouri.json` (12 urban `<15 km`, 8 regional `15–150 km`, 6 cross-state `>=150 km`; 10 short trips `<=6 km` for walking), 1 warmup pass followed by 5 timed passes. Because `perf.py --pbf` starts `sidewinder serve` right after building, OS page caches are warm; see [Section 3](#3-cold-disk-vs-warm-turn-table-cch-swttch02) for true cold-disk page-fault measurements.

### Build Time, Peak RSS, and Disk Footprint

| Stage / Metric | Wall Time | Peak RSS / Size |
|---|---:|---:|
| `sidewinder build --format 5` | `2.54 s` | `438.7 MiB` peak RSS (`424.94 MB` `.swmap`) |
| `sidewinder areas` | `2.99 s` | `659.1 MiB` peak RSS (`12.72 MB` `.areas`) |
| `sidewinder hierarchy --no-down --tt-format 2 --distance` | `11.36 s` | `911.2 MiB` peak RSS (`52.59 MB` `.hier` + `13.90 MB` `.hier.dist` + `138.99 MB` 5 scalar weights + `358.98 MB` 3 `.tt`) |
| **Total build / disk footprint** | **`16.90 s`** | **`911.2 MiB`** peak build RSS / **`1,002.13 MB`** total disk |
| Server startup (`GET /v1/health` ready) | `0.11 s` | — |
| Warm serving RSS (after full workload suite) | — | **`547.0 MiB`** |

### Routing Latency (Built-In and Custom Profiles, Warm HTTP/1.1 Loopback)

Slim mode sets `geometry: "polyline", classes: false, infra: false, crossings: false, summary: false` while keeping full turn-by-turn `steps`, matching OSRM and GraphHopper payload scope. Default responses include GeoJSON geometry, road busyness `classes`, bike `infra`, named `crossings`, and `3.4.0` `summary`.

| Workload | Bucket | Trips | Warm p50 | Warm p95 | Warm p99 | Median Work |
|---|---|---:|---:|---:|---:|---:|
| `car/fastest` *(slim / default)* | Short (`<15 km`) | 12 | **`0.36`** / `0.39 ms` | `0.44` / `0.48 ms` | `0.45` / `0.51 ms` | `243` |
| `car/fastest` *(slim / default)* | Medium (`15–150 km`) | 8 | **`0.56`** / `0.62 ms` | `0.78` / `0.88 ms` | `0.79` / `0.91 ms` | `433` |
| `car/fastest` *(slim / default)* | Long (`>=150 km`) | 6 | **`0.95`** / `1.07 ms` | `1.28` / `1.43 ms` | `1.36` / `1.43 ms` | `584` |
| `bike/direct` *(slim / default)* | Short (`<15 km`) | 12 | **`0.50`** / `0.51 ms` | `0.72` / `0.73 ms` | `0.74` / `0.75 ms` | `353` |
| `bike/direct` *(slim / default)* | Medium (`15–150 km`) | 8 | **`1.00`** / `1.17 ms` | `1.39` / `1.66 ms` | `1.51` / `1.66 ms` | `528` |
| `bike/direct` *(slim / default)* | Long (`>=150 km`) | 6 | **`2.47`** / `4.10 ms` | `3.33` / `4.88 ms` | `3.47` / `5.22 ms` | `766` |
| `bike/safer` *(slim / default)* | Short (`<15 km`) | 12 | **`0.48`** / `0.51 ms` | `0.68` / `0.75 ms` | `0.71` / `0.76 ms` | `351` |
| `bike/safer` *(slim / default)* | Medium (`15–150 km`) | 8 | **`0.99`** / `1.21 ms` | `79.1` / `78.7 ms` | `80.9` / `88.9 ms` | `578` |
| `bike/safer` *(default)* | Long (`>=150 km`) | 6 | `487.4 ms` | `820.8 ms` | `827.3 ms` | `2,734,930` |
| `walk/chill` (`sides: true`) | Short (`<=6 km`) | 10 | **`5.27 ms`** | `15.68 ms` | `16.03 ms` | `29,574` |
| `bike/custom` (`parks=1.8, busy=0.3, hills=0.45, newRider`) | Short (`<15 km`) | 12 | **`3.50 ms`** | `11.29 ms` | `11.44 ms` | `17,280` |
| `bike/custom` (`parks=1.8, busy=0.3, hills=0.45, newRider`) | Medium (`15–150 km`) | 8 | `116.1 ms` | `869.7 ms` | `915.4 ms` | `620,014` |
| `bike/custom` (`parks=1.8, busy=0.3, hills=0.45, newRider`) | Long (`>=150 km`) | 6 | `924.5 ms` | `2,302 ms` | `2,399 ms` | `5,456,662` |
| `car/custom` (`motorways=0.25, avoidTolls`) | Short (`<15 km`) | 12 | **`1.29 ms`** | `5.07 ms` | `5.35 ms` | `3,363` |
| `car/custom` (`motorways=0.25, avoidTolls`) | Medium (`15–150 km`) | 8 | `32.4 ms` | `83.9 ms` | `130.9 ms` | `193,559` |
| `car/custom` (`motorways=0.25, avoidTolls`) | Long (`>=150 km`) | 6 | `173.9 ms` | `276.4 ms` | `279.3 ms` | `1,320,793` |

*Note on long `bike/safer` latency:* Cross-state `bike/safer` trips frequently exceed twice `direct`'s distance and therefore trigger Safer's detour-cap retry ladder (`safer-at-*` rungs). Adding `safer-at-1600,safer-at-6400` to `--customize` accelerates those retry searches on regional and continental deployments.

### `3.4.0` Endpoint Workloads (St. Louis Urban Cluster, Warm HTTP/1.1 Loopback)

| Workload | Cases | Warm p50 | Warm p95 | Warm p99 | Median Work |
|---|---:|---:|---:|---:|---:|
| `POST /v1/compare` (`bike/direct` vs. `bike/safer`) | 12 | **`0.82 ms`** | `1.15 ms` | `1.20 ms` | `701` |
| `POST /v1/matrix` `1×20` (`car/fastest`, `maxDuration=1800`) | 1 | **`1.67 ms`** | `1.83 ms` | `1.85 ms` | `7,444` |
| `POST /v1/matrix` `1×20` (`bike/safer`, `maxDuration=1800`) | 1 | **`2.33 ms`** | `2.43 ms` | `2.44 ms` | `9,696` |
| `POST /v1/matrix` `1×20` (`bike/direct`, `maxDuration=1800`) | 1 | **`2.47 ms`** | `2.67 ms` | `2.67 ms` | `10,166` |
| `POST /v1/matrix` `10×10` (`car/fastest`, 100 pairs) | 1 | **`4.36 ms`** | `4.60 ms` | `4.60 ms` | `18,246` |
| `POST /v1/matrix` `10×10` (`bike/direct`, 100 pairs) | 1 | **`5.29 ms`** | `5.59 ms` | `5.60 ms` | `24,284` |
| `POST /v1/matrix` `10×10` (`bike/safer`, 100 pairs) | 1 | **`11.78 ms`** | `11.91 ms` | `11.92 ms` | `35,590` |
| `POST /v1/annotate` (`plain`, 12 `bike/direct` lines) | 12 | **`3.23 ms`** | `7.67 ms` | `7.94 ms` | `5,275` |
| `POST /v1/annotate` (`audit: true`) | 12 | **`3.20 ms`** | `7.71 ms` | `7.76 ms` | `5,275` |
| `POST /v1/annotate` (`audit: true, repair: true`) | 12 | **`4.35 ms`** | `8.98 ms` | `9.11 ms` | `7,421` |
| `POST /v1/route` alternatives (`bike/safer`, `count: 2`) | 12 | **`17.78 ms`** | `39.84 ms` | `40.75 ms` | `77,757` |
| `POST /v1/tradeoffs` (`bike`, `optimize: "comfort"`, `<=5` options) | 12 | **`47.85 ms`** | `160.11 ms` | `176.82 ms` | `281,701` |
| `POST /v1/isochrone` forward `from` 5/10/20m (`car/fastest`) | 5 | **`38.94 ms`** | `48.84 ms` | `49.41 ms` | `228,641` |
| `POST /v1/isochrone` reverse `to` 5/10/20m (`car/fastest`) | 5 | **`42.58 ms`** | `52.78 ms` | `53.15 ms` | `223,856` |
| `POST /v1/isochrone` forward `from` 5/10/20m (`bike/safer`) | 5 | **`72.00 ms`** | `75.00 ms` | `75.49 ms` | `818,140` |
| `POST /v1/isochrone` reverse `to` 5/10/20m (`bike/safer`) | 5 | **`97.14 ms`** | `104.10 ms` | `105.96 ms` | `823,968` |

## 2. Multi-Engine Container Baseline (Missouri, `2026-12-14`)

Measured on `2026-12-14` in native `linux/arm64` containers (6 CPUs, 10 GiB RAM, zero emulation) over persistent loopback HTTP/1.1 (`127.0.0.1`, one container running at a time) from the same Geofabrik `missouri-latest.osm.pbf` (`190 MB`, `2.07M` junctions, no DEM elevation in any engine). Native Rust/C++ servers ran 1 full warmup pass and GraphHopper (Java 21) ran 3 full JIT warmup passes, followed by 5 timed passes. Latencies are **p50 of per-trip HTTP wall medians**.

*Provenance note:* Competitor Docker containers were not re-run for `3.4.0`. The tables below preserve the exact verified `2026-12-14` container run comparing Sidewinder `3.1.2` (`SWMAP005` + `SWTTCH01`), OSRM `v26.11.0`, GraphHopper `11.1`, and Valhalla `3.9.1`. Since `3.1.2`, Sidewinder `3.2.1`–`3.4.0` added the streaming multifrontal customizer (`3–4×` faster `.tt` builds, `~2×` lower peak build RSS) and `SWTTCH02` (`1.4×` faster warm 200 km `.tt` queries, `3.3–3.7×` faster cold-disk 200 km queries).

### Build Time, Disk Size, Startup, and Warm Memory (6 CPUs, `linux/arm64`)

| Engine | Profiles Built | Build Time | Disk Size | Startup | Warm RSS |
|---|---|---:|---:|---:|---:|
| **Sidewinder `3.1.2` Standard** (`SWMAP005 + --no-down + --distance`) | All modes + areas + 8 CCH + `SWDIST01` | **`21.7 s`** | `735 MB` | `0.45 s` | **`721 MiB`** |
| **Sidewinder `3.1.2` + Bike TT** (`safer.tt` + `direct.tt`) | Same + full `.hier` + 2 Turn-Table CCH | `37.9 s` | `1,033 MB` | `0.80 s` | `905 MiB` |
| **Sidewinder `3.1.2` + Car TT** (`car.tt` + `car-no-highways.tt`) | All modes + 6 CCH + 2 Car Turn-Table CCH | `23.8 s` | `882 MB` | `0.77 s` | **`590 MiB`** |
| **Valhalla `3.9.1`** | All modes (dynamic costing) | `61.5 s` | `502 MB` | `0.31 s` | `4,661 MiB` |
| **GraphHopper `11.1`** (bike+foot / car) | 2 prof (`bike` CH+LM, `foot` LM) / 1 prof (`car` CH+LM) | `97.4 s` / `338.4 s` | `568` / `453 MB` | `1.5–1.9 s` | `3,032` / `2,661 MiB` |
| **OSRM `v26.11.0` MLD** | 1 profile (`bicycle.lua` / `car.lua`) | `93.7 s` / `130.1 s` | `1,884` / `1,833 MB` | `1.4–1.5 s` | `1,244` / `1,251 MiB` |
| **OSRM `v26.11.0` CH** | 1 profile (`bicycle.lua` / `car.lua`) | `282.6 s` / `380.7 s` | `1,883` / `1,610 MB` | `1.3–1.4 s` | `1,202` / `1,018 MiB` |

### Driving Latency (`n = 113` trips, 5 km to 467 km, full turn-by-turn)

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

On `no-highways` driving (`30 km` / `496 km`), Sidewinder `car-no-highways.tt` answered in **`0.73` / `2.96 ms`** (`4.79` / `67.1 ms` without `.tt`), vs. Valhalla `10.2` / `24.0 ms` and GraphHopper LM `28.5` / `958 ms`.

### Bike, Walk, Custom Profiles, Matrices, and Isochrones (`2026-12-14` baseline)

| Workload | Sidewinder `3.1.2` *(slim / default)* | OSRM CH | OSRM MLD | GraphHopper CH | GraphHopper LM | Valhalla |
|---|---:|---:|---:|---:|---:|---:|
| **City bike direct (`8 km`, `n=38`)** | `0.71` / `0.76 ms` *(`direct.tt`)* | **`0.62 ms`** | `1.35 ms` | `1.43 ms` | `4.72 ms` | `10.77 ms` |
| **Regional bike direct (`124 km`, `n=11`)** | **`1.46`** / `2.00 ms` *(`direct.tt`)* | `2.29 ms` | `3.60 ms` | `2.88 ms` | `6.22 ms` | `112.8 ms` |
| **Cross-state bike direct (`508 km`, `n=6`)** | **`3.29`** / `5.63 ms` *(`2.65 ms` no steps)* | `5.75 ms` | `7.85 ms` | `6.19 ms` | `53.6 ms` | `423.8 ms` |
| **City bike safety (`8.5 km`, `n=38`)** | **`0.72 ms`** *(`safer.tt`; `1.40 ms` no `.tt`)* | — | — | — | — | `10.43 ms` |
| **Custom dynamic bike (`8` / `124` / `508 km`)** | **`1.84`** / **`66.0`** / **`145.8 ms`** | — | — | — | `7.86` / `96.8` / `402.9 ms` | `11.0` / `102.8 ms` / — |
| **City walk (`2.5 km`, `n=12`)** | **`0.39`** / `0.41 ms` | — | — | — | `1.78 ms` | `3.83 ms` |
| **Bike matrix `1×8` / `1×20`** (`direct`, no `.tt`) | **`1.16–1.34`** / **`2.36–2.71 ms`** | `1.43` / `3.36 ms` | `3.65` / `6.34 ms` | — | — | `21.3` / `27.6 ms` |
| **20-min bike isochrone (3 bands, `n=10`)** | `48–54 ms` *(barrier-aware)* | — | — | — | `232.2 ms` | **`21.7 ms`** *(coarse grid)* |

## 3. Cold-Disk vs. Warm Turn-Table CCH (`SWTTCH02`)

Measured on `2026-12-23` (`3.3.0` `2413878`; unchanged query engine in `3.4.0`) on Missouri `SWMAP005` (`--tt-format 2 --tt-hot-min 512`, `36,515` hot junctions = `1.77%`, 15 trips per profile at `200 km`, engine search + route unpack, `0 MB` pinned for full-cold runs):

| Profile (200 km) | Cold `SWTTCH01` | Cold `SWTTCH02` | Hot-prefix pinned (`.swmap` cold) | Warm `SWTTCH01` | Warm `SWTTCH02` |
|---|---:|---:|---:|---:|---:|
| Bike `direct` | `65.04 ms` | **`19.77 ms`** (`3.29×`) | `16.13 ms` (`35.7 MB` pinned) | `0.75 ms` | **`0.52 ms`** (`1.44×`) |
| Car `fastest` | `67.68 ms` | **`18.51 ms`** (`3.66×`) | `14.37 ms` (`15.8 MB` pinned) | `0.42 ms` | **`0.30 ms`** (`1.40×`) |

- Across `direct`, `safer`, and `car` on Missouri, `SWTTCH02` adds `59.2 MB` (`308.1 → 367.3 MB`, `1.192×`, of which `76.5 MB` is the contiguous hot prefix warmed by `sidewinder pin --warm`), offset by `-65.7 MB` saved when pairing with `--no-down` (`0.985×` net size).
- Full-cold `.hier` bytes faulted drop from `~5.5 MiB` to `32 KiB` (`0 KiB` with hot-prefix warming).
- Streaming multifrontal customization (`3.2.1`+) cut Missouri 10-thread `direct.tt` build time from `6.51 s` (`1,274 MB` peak RSS) to **`1.72 s`** (`526 MB` peak RSS).

## 4. Continental and Transit Scale

Measured on `2026-12-23` (`3.3.0`, identical graph/hierarchy/TT formats in `3.4.0`) on a 16-thread Linux NVMe server (64 GB RAM, `54 GiB` cgroup memory limit, `0 B` swap):

| Metric | North America (`SWMAP005`) | Europe (`SWMAP005`) |
|---|---:|---:|
| Junctions / stretches / hierarchy arcs | `106.2M` / `138.7M` / `396.5M` | `166.9M` / `212.9M` / `627.6M` |
| Base graph `.swmap` size | `21.64 GB` | `34.85 GB` |
| 12 scalar `SWWGHT04` customization time | `91.7 s` (`2.42×` vs. `3.1.2`) | `148.4 s` (`2.60×` vs. `3.2.0`) |
| `SWDIST01` (`distance:rider`) customization time | `2.9 s` (`793 MB`) | `4.6 s` (`1.26 GB`) |
| `safer.tt` (`SWTTCH02`, time / size / hot prefix) | `120.6 s` / `6.90 GB` / `1.42 GB` | `201.1 s` / `10.90 GB` / `2.31 GB` |
| `car.tt` (`SWTTCH02`, time / size / hot prefix) | `79.7 s` / `4.70 GB` / `0.82 GB` | `114.9 s` / `6.26 GB` / `1.01 GB` |
| `direct.tt` (`SWTTCH02`, time / size / hot prefix) | `128.5 s` / `8.36 GB` / `2.04 GB` | `220.7 s` / `13.39 GB` / `3.53 GB` |
| **All 3 `.tt` total build time / size** | **`5m 29s`** / `19.97 GB` | **`8m 57s`** / `30.56 GB` |
| Peak hierarchy + `.tt` build RSS | **`31.6 GB`** (down from `57.4 GB`) | **`48.8 GB`** (down from `97.6 GB`) |
| `sidewinder pin --warm` (3 hot prefixes) | `4.28 GB` in `7.5–11.2 s` | `6.85 GB` in `14.6 s` |

- **Public transit (RAPTOR):** Full-country Netherlands GTFS (`744,075` trips, `74,910` stops, `14.6M` stop times) compiles in `~7 s` into a `35.7 MB` `.swmap.transit` file; 120 km cross-country RAPTOR searches run in `~15 ms` median (`~110 ms` full HTTP round-trip including street access/egress routing).

## 5. Where Other Engines Win and Deliberate Trade-Offs

Every routing engine optimizes for a different point in the build-time / memory / flexibility / query-speed triangle:

- **OSRM CH:** Faster on static short-distance queries (`~0.1–0.2 ms` engine / `0.62 ms` HTTP on 8 km bike `direct` vs. `0.71 ms` in the `2026-12-14` container run) and very large square (`N×N`) many-to-many PHAST tables. Trade-off: single profile per build, much slower preprocessing (`283–381 s` on Missouri), and no per-request custom profiles.
- **Valhalla:** Smaller disk footprint (`502 MB` vs. `1,002 MB` with 3 `.tt` sidecars on Missouri), faster coarse-grid isochrones (`21.7 ms` vs. `48–72 ms` for Sidewinder's barrier-aware contour grid), and built-in live traffic ingestion, commercial truck costing, and large time-distance matrices. Trade-off: slower single-pair route latency on long distances (`17–424 ms`) and higher warm serving RSS (`4.55 GiB` on Missouri).
- **GraphHopper:** Mature JVM ecosystem, expressive custom-model rules, and commercial vehicle routing / fleet optimization (VRP/jsprit) tooling. Trade-off: longer CH build times (`97–338 s` on Missouri) and higher JVM serving RSS (`2.6–3.0 GiB`).
- **Sidewinder's deliberate non-goals and trade-offs:**
  - **No live traffic, no truck routing, no fleet VRP:** Driving models posted open-road speeds, turn delays, and private-enclave access rather than real-time traffic feeds, axle/hazmat restrictions, or multi-vehicle dispatch.
  - **Per-profile `.tt` disk footprint:** Opting into Turn-Table CCH (`--turn-tables`) adds `~90–152 MB`/profile on Missouri and `~4.7–13.4 GB`/profile on continental extracts. Profiles without a `.tt` sidecar route on scalar CCH potentials (`1–22 ms` on Missouri `direct`/`car`), and custom per-request profiles run exact CCH-guided A\* (or can be promoted to cached `.w`/`.tt` sidecars via `POST /v1/profiles/prepare`).
  - **Complex via-way turn restrictions:** Routes traversing multi-edge via-way turn bans automatically fall back from `.tt` to exact CCH-guided A\* to preserve 100% legal-route parity.

## 6. Reproducing Locally

See [`bench/README.md`](../bench/README.md) for all flags and Docker container commands:

```sh
# 1. One-command build + serve + 3.4.0 workload benchmark on the bundled fixture
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --trips bench/trips.json \
  --out /tmp/sidewinder-fixture.json \
  --markdown /tmp/sidewinder-fixture.md

# 2. Full regional extract run (e.g., Geofabrik missouri-latest.osm.pbf)
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json \
  --repeat 5 \
  --out /tmp/sidewinder-missouri.json \
  --markdown /tmp/sidewinder-missouri.md

# 3. Route quality scoring against a running server
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips.json --mode bike --profile safer

# 4. Cross-engine comparison against local GraphHopper / Valhalla / OSRM containers
python3 bench/compare.py --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips-missouri.json --mode bike --profile direct --slim --repeat 5
```

`bench/perf.py` automatically records CPU model, core count, RAM, OS/kernel, `sidewinder --version`, git commit, PBF filename, SHA-256, and `osmAsOf` in both the JSON report and generated Markdown tables.
