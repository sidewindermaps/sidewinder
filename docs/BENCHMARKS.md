# Benchmarks

How Sidewinder measures build speed, memory footprint, disk usage, cold-disk page faults, query latency, and route quality, and how to run the benchmarks locally on a Geofabrik OpenStreetMap extract.

For the engineering record behind these numbers—implemented optimizations with preliminary vs. continental gains, evaluated dead ends and reverts (so they are not re-tested), and remaining benchmark coverage gaps—see [`PERFORMANCE.md`](PERFORMANCE.md).

All tooling in [`bench/`](../bench/README.md) is **100% clean-room** (Python 3 standard library only): it uses open OpenStreetMap extracts, public coordinates, and optional local open-source containers (GraphHopper, Valhalla, OSRM). No paid routing API caches or proprietary trip datasets are required or bundled.

## 1. Sidewinder `3.6.1` Full-Stack Benchmark (Missouri)

Measured on `2026-12-28` using `python3 bench/perf.py` with Sidewinder `3.6.1` (including `SWTTCH03` endpoint/RPHAST fast-paths and `walk-chill` in the default 6-profile `--customize` list, release build):

- **Machine:** Apple M5 (10 physical / 10 logical cores, 24.0 GiB RAM), macOS 27.2.1 (`arm64`), idle host
- **Dataset:** Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, SHA-256 `d72e00feed2fa35546c94a509c2449bc406f0185a74f2cb1136989867b8fc7a9`, OSM `2026-10-12T20:21:35Z`, `2,066,438` junctions, `2,653,650` stretches, no DEM) — identical input to the `3.4.0` baseline
- **Default `bench/perf.py` stack (`3.6.1`):** `SWMAP005` (`--format 5`) + `.areas` (`SWAREA04`) + `.char` (`SWCHAR01`) + `--no-down` `.hier` (`SWHIER04`, folded order `v2`, `6,890,022` arcs, max depth `593`) + `SWDIST01` (`--distance`) + 6 split-turn scalar CCH weights (`SWWGHT04`: `safer,direct,explore,walk-chill,walk-direct,car`) + `SWTTCH03` `safer-parametric` (`--tt-format 3 --tt-hot-min 512`) + 2 `SWTTCH02` Turn-Table CCH sidecars (`direct,car`)
- **Methodology:** Persistent HTTP/1.1 keep-alive loopback (`127.0.0.1`), [`bench/trips-missouri.json`](../bench/trips-missouri.json) (`12` urban `<15 km`, `8` regional `15–150 km`, `6` cross-state `>=150 km`; `10` short trips `<=6 km` for walking), `1` warmup pass followed by `5` timed passes. Because `perf.py --pbf` starts `sidewinder serve` right after building, OS page caches are warm; see [Section 3](#3-cold-disk-vs-warm-turn-table-cch-swttch02-and-swttch03) for true Linux `--drop-caches` cold-disk measurements.

Distances are straight-line distances between endpoints. “Slim” route responses include an encoded polyline and directions with `classes`, `infra`, `crossings`, and `summary` disabled. Default responses include the additional fields and GeoJSON geometry.

### Build Time, Peak RSS, and Disk Footprint Across Configurations

| Stage / Metric | `3.6.1` Default (`SWTTCH03` + `.char`) | `3.6.1` Continuity (`3× SWTTCH02`, no `.char`) | `3.6.1` Pure-Scalar (`--tt-format 0` + `.char`) | `3.4.0` Baseline (`3× SWTTCH02`) |
|---|---:|---:|---:|---:|
| `sidewinder build --format 5` | `2.51 s` (`431.0 MiB`) | `2.58 s` (`437.5 MiB`) | `2.50 s` (`431.4 MiB`) | `2.54 s` (`438.7 MiB`) |
| `sidewinder areas` | `3.00 s` (`670.7 MiB`) | `2.99 s` (`668.7 MiB`) | `2.97 s` (`673.1 MiB`) | `2.99 s` (`659.1 MiB`) |
| `sidewinder character` (`SWCHAR01`) | `2.07 s` (`516.9 MiB`) | — | `2.07 s` (`517.4 MiB`) | — |
| `sidewinder hierarchy` (`--no-down`, `--distance`, 6 scalars) | `17.95 s` (`1,150.1 MiB`) | **`7.65 s`** (`974.4 MiB`) | **`3.16 s`** (`799.2 MiB`) | `11.36 s` (`911.2 MiB`) |
| — Order + contraction (`v2` folded vs. `3.4.0` `v1`) | `2.37 s` (`593` max depth) | `2.36 s` (`593` max depth) | `2.40 s` (`593` max depth) | `v1` (`665` max depth) |
| — Turn-table build (`safer` / `direct` / `car`) | `12.14` (`TT3`) / `1.56` / `1.04 s` | `1.71` / `1.76` / `0.92 s` | none | 3× `SWTTCH02` |
| **Total build time** *(core without `.char`)* | **`25.53 s`** *(`23.46 s`)* | **`13.21 s`** (`1.28×` vs. `3.4.0`) | **`10.71 s`** *(`8.63 s`)* | `16.90 s` |
| **Total disk footprint** | **`1,134.75 MB`** (`465.0 MB` `.tt`) | **`1,026.45 MB`** (`357.3 MB` `.tt`) | **`669.78 MB`** (`0 MB` `.tt`) | `1,002.13 MB` |
| Server startup (`GET /v1/health` ready) | **`0.12 s`** | `0.13 s` | **`0.12 s`** | `0.11 s` |
| Warm serving RSS (after full workload suite) | `921.1 MiB` | `866.3 MiB` | **`839.3 MiB`** | `547.0 MiB` *(3.4 suite)* |

- **Disk breakdown (`3.6.1` default):** `.swmap` `424.94 MB`, `.areas` `12.72 MB`, `.char` `0.60 MB`, `--no-down` `.hier` `52.36 MB`, `.hier.dist` `13.78 MB`, 6 scalar `SWWGHT04` `165.38 MB` (`0.52 s` build), `safer-parametric` (`SWTTCH03`) `229.45 MB` (`69.39 MB` hot prefix), `direct` (`SWTTCH02`) `147.07 MB` (`35.23 MB` hot), `car` (`SWTTCH02`) `88.46 MB` (`15.43 MB` hot).

### Routing Latency (Built-In and Custom Profiles, Warm HTTP/1.1 Loopback)

Slim mode sets `geometry: "polyline", classes: false, infra: false, crossings: false, summary: false` while keeping full turn-by-turn `steps`, matching OSRM and GraphHopper payload scope. Default responses include GeoJSON geometry, road busyness `classes`, bike `infra`, named `crossings`, and `summary`.

| Workload | Bucket | Trips | `3.6.1` Default (`SWTTCH03`) p50 *(p95)* | `3.6.1` Continuity (`SWTTCH02`) p50 *(p95)* | `3.6.1` Pure-Scalar (`--tt-format 0`) p50 | Median Work (`3.6.1` Default) |
|---|---|---:|---:|---:|---:|---:|
| `car/fastest` *(slim / default)* | Short (`<15 km`) | 12 | **`0.40`** / `0.41 ms` *(`0.54` / `0.54`)* | **`0.39`** / `0.42 ms` | `0.74` / `0.72 ms` | `259` |
| `car/fastest` *(slim / default)* | Medium (`15–150 km`) | 8 | **`0.66`** / `0.68 ms` *(`0.90` / `0.94`)* | `0.67` / `0.69 ms` | `1.11` / `1.10 ms` | `448` |
| `car/fastest` *(slim / default)* | Long (`>=150 km`) | 6 | **`1.05`** / `1.10 ms` *(`1.36` / `1.40`)* | `1.10` / `1.14 ms` | `1.59` / `1.64 ms` | `658` |
| `bike/direct` *(slim / default)* | Short (`<15 km`) | 12 | **`0.47`** / `0.52 ms` *(`0.64` / `0.74`)* | `0.48` / `0.54 ms` | `0.48` / `0.53 ms` | `355` |
| `bike/direct` *(slim / default)* | Medium (`15–150 km`) | 8 | **`0.96`** / `1.24 ms` *(`1.33` / `1.80`)* | `1.00` / `1.26 ms` | `2.10` / `2.39 ms` | `611` |
| `bike/direct` *(slim / default)* | Long (`>=150 km`) | 6 | **`2.39`** / `3.83 ms` *(`3.17` / `4.93`)* | `2.54` / `4.17 ms` | `10.31` / `12.05 ms` | `786` |
| `bike/safer` *(slim / default)* | Short (`<15 km`) | 12 | **`0.55`** / **`0.63 ms`** *(`0.78` / `0.92`)* | **`0.47`** / `0.50 ms` | `0.66` / `0.69 ms` | `354` |
| `bike/safer` *(slim / default)* | Medium (`15–150 km`) | 8 | **`1.17`** / **`1.48 ms`** *(**`3.32`** / **`3.98`**)* | `1.09` / `1.33 ms` *(`69.5` / `70.1`)* | `6.31` / `6.33 ms` | `657` |
| `bike/safer` *(slim / default)* | Long (`>=150 km`) | 6 | **`7.25`** / **`9.25 ms`** *(`9.76` / `12.4`)* | `471.0` / `471.3 ms` | `511.3` / `506.5 ms` | `4,354` *(was `2.65M`)* |
| `walk/chill` (`sides: true`) | Short (`<=6 km`) | 10 | **`0.70 ms`** *(`3.71`)* | `0.83 ms` *(no `.char`)* | `0.71 ms` | **`1,150`** *(was `30,978`)* |
| `bike/custom` (`parks=1.8, busy=0.3, hills=0.45, newRider`) | Short / Med / Long | 12 / 8 / 6 | **`3.51`** / `116.4` / `907.3 ms` | `3.45` / `113.4` / `925.8 ms` | `3.47` / `117.0` / `942.3 ms` | `16.6k` / `615k` / `5.45M` |
| `car/custom` (`motorways=0.25, avoidTolls`) | Short / Med / Long | 12 / 8 / 6 | **`0.65`** / **`24.36`** / **`168.4 ms`** | `0.65` / `24.20` / `164.6 ms` | `0.88` / `23.58` / `162.4 ms` | `357` / `180k` / `1.29M` |

- **`SWTTCH03` headline win:** Replacing static `safer` (`SWTTCH02`) with parametric `safer-parametric` (`SWTTCH03`) accelerates cross-state `bike/safer` **`50.9×`** default (`471.3 → 9.25 ms`, **`52.7×`** vs. `3.4.0`'s `487.4 ms`) and **`65.0×`** slim (`471.0 → 7.25 ms`), cuts settled work **`610×`** (`2,654,241 → 4,354`), and collapses regional `bike/safer` p95 **`17.6×–20.9×`** (`70.1 → 3.98 ms` default, `69.5 → 3.32 ms` slim), while keeping short `bike/safer` within `0.08–0.13 ms` (`0.55` vs. `0.47 ms` slim).
- **`walk/chill` default customization:** Including `walk-chill` in the default `--customize` profile list adds `+27.57 MB` disk and `~0.1 s` build time on Missouri while accelerating `walk/chill` (`sides: true`) **`8.0×`** (`5.59 → 0.70 ms`, p95 `15.62 → 3.71 ms`) and cutting settled work **`26.9×`** (`30,978 → 1,150`). Graphs built without `walk-chill` now fall back to a certified `shared` `walk-direct` bound instead of straight-line haversine.
- **Pure-scalar split-turn CCH (`--tt-format 0`):** With zero `.tt` files (`670 MB` total disk, `10.71 s` build), `3.5.0`'s split-turn `SWWGHT04` routes `car/fastest` across Missouri in **`0.74 / 1.11 / 1.59 ms`** (`159 / 572 / 803` settled work), `walk/chill` in **`0.71 ms`**, and `bike/direct` in `0.48 / 2.10 / 10.31 ms`.

### Zero-Touch Certificates & Continuous Parametric `SWTTCH03` (`3.5.4–3.6.1`)

| Workload | Bucket | Trips | `3.6.1` (`SWTTCH03`) Warm p50 *(p95)* | `3.6.1` (`SWTTCH02`) Warm p50 | Speedup (`TT2 → TT3`) | Median Work (`TT3`) |
|---|---|---:|---:|---:|---:|---:|
| `bike/safer (detour=0.65, continuous d)` | Short / Med / Long | 12 / 8 / 6 | **`0.91`** / **`2.09`** / **`10.39 ms`** *(`1.41` / `3.11` / `13.4`)* | `1.22` / `19.41` / `628.3 ms` | **`1.34× / 9.29× / 60.5×`** | `354` / `1,077` / `4,354` |
| `car/fastest + avoidTolls` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.43`** / **`0.73`** / **`1.17 ms`** *(`0.65` / `1.01` / `1.50`)* | `0.43` / `0.73` / `1.18 ms` | `1.01×` *(100% TT hit)* | `259` / `448` / `658` |
| `car/fastest + avoidFerries` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.39`** / **`0.67`** / **`1.10 ms`** *(`0.60` / `0.95` / `1.38`)* | `0.44` / `0.75` / `1.18 ms` | `1.07×` *(100% TT hit)* | `259` / `448` / `658` |
| `bike/safer + newRider` | Short / Med / Long | 12 / 8 / 6 | **`0.81`** / **`49.2`** / **`466.1 ms`** *(`1.69` / `172` / `791`)* | `0.71` / `50.5` / `682.7 ms` | `0.88×` / `1.03×` / **`1.46×`** | `410` / `254k` / **`1.92M`** |
| `car/no-highways` *(scalar only in default build)* | Short / Med / Long | 12 / 8 / 6 | `0.64` / `23.9` / `166.0 ms` | `0.63` / `23.6` / `165.4 ms` | `0.98–1.01×` | `357` / `177k` / `1.28M` |
| `bike/custom (direct, busy=0.3)` *(single-search penalty-only)* | Short / Med / Long | 12 / 8 / 6 | **`2.02`** / **`40.7`** / **`200.4 ms`** | *(scalar A\*, `3.8%` busy / `55.0%` prot)* | — | `9.6k` / `293k` / `1.39M` |
| `bike/safer + off-route avoid` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.64`** / **`1.49`** / **`8.96 ms`** *(`0.96` / `5.11` / `13.6`)* | `0.55` / `1.38` / `480.8 ms` | `0.86×` / `0.93×` / **`53.7×`** | `354` / `657` / `4,454` |
| `bike/safer + on-route avoid` *(TT-Potential A\*)* | Short / Med / Long | 12 / 8 / 6 | **`1.59`** / **`5.48`** / **`47.11 ms`** *(`3.14` / `29.8` / `107.5`)* | `1.31` / `8.02` / `557.9 ms` | `0.82×` / **`1.46×`** / **`11.8×`** | `1.8k` / **`8.1k`** / **`143k`** |

*(The separate Linux container run used an optional fourth table, `car-no-highways.tt`, for the **`0.44 / 1.10 / 3.32 ms`** slim results; see Section 2.)*

### Endpoint Workloads (`3.4.0` Continuity and `3.5.0–3.6.1` Features, St. Louis Urban Cluster)

| Workload | Cases | `3.6.1` (`SWTTCH03`) Warm p50 *(p95)* | `3.6.1` (`SWTTCH02`) Warm p50 | `3.4.0` Baseline | Median Work |
|---|---:|---:|---:|---:|---:|
| `POST /v1/compare` (`bike/direct` vs. `bike/safer`) | 12 | **`0.95 ms`** *(`1.48`)* | `0.96 ms` | `0.82 ms` | `709` |
| `POST /v1/matrix` `1×20` (`car/fastest`) | 1 | **`2.05 ms`** *(`2.13`)* | `1.87 ms` | `1.67 ms` | `7,772` |
| `POST /v1/matrix` `1×20` (`bike/direct`) | 1 | **`2.81 ms`** *(`2.90`)* | `2.57 ms` | `2.47 ms` | `9,963` |
| `POST /v1/matrix` `1×20` (`bike/safer`) | 1 | **`3.31 ms`** *(`3.49`)* | **`2.42 ms`** | `2.33 ms` | `10,251` |
| `POST /v1/matrix` `10×10` (`car/fastest`, 100 pairs) | 1 | **`4.39 ms`** *(`4.94`)* | `4.89 ms` | `4.36 ms` | `19,596` |
| `POST /v1/matrix` `10×10` (`bike/direct`, 100 pairs) | 1 | **`4.47 ms`** *(`5.21`)* | `5.46 ms` | `5.29 ms` | `23,832` |
| `POST /v1/matrix` `10×10` (`bike/safer`, 100 pairs) | 1 | **`4.40 ms`** *(`5.41`)* | `11.91 ms` | `11.78 ms` | **`24,096`** *(was `38,019`)* |
| `POST /v1/annotate` (`plain` / `audit` / `audit+repair`) | 12 | **`3.34`** / **`3.36`** / **`4.64 ms`** | `3.49` / `3.77` / `4.91 ms` | `3.23` / `3.20` / `4.35 ms` | `5.3k–6.7k` |
| `POST /v1/route` alternatives (`bike/safer`, `count: 2`) | 12 | **`18.94 ms`** *(`47.3`)* | `17.27 ms` | `17.78 ms` | `72,902` |
| `POST /v1/tradeoffs` (`bike`, `optimize: "comfort"`, `<=5`) | 12 | **`25.50 ms`** *(`73.9`)* | `25.98 ms` | `47.85 ms` *(**`1.88×`**)* | **`222,435`** *(was `276,215`)* |
| `POST /v1/isochrone` `from` / `to` 5/10/20m (`car/fastest`) | 5 | **`39.78`** / **`43.36 ms`** | `38.94` / `48.73 ms` | `38.94` / `42.58 ms` | `224k–229k` |
| `POST /v1/isochrone` `from` / `to` 5/10/20m (`bike/safer`) | 5 | **`71.41`** / **`94.82 ms`** | `72.98` / `95.49 ms` | `72.00` / `97.14 ms` | `818k–824k` |
| `POST /v1/route` multi-stop 4-leg (`bike/custom`, parallel) | 4 | **`13.56 ms`** *(`16.9`)* | `13.69 ms` | — | `151,137` |
| `POST /v1/route` budget (`bike` comfort `+300 s`) | 6 | **`37.50 ms`** *(`62.0`)* | `48.22 ms` | — | **`324,983`** *(was `460,211`)* |
| `POST /v1/tradeoffs` regional (`15–150 km`, comfort frontier) | 8 | **`378.8 ms`** *(`622`)* | `404.5 ms` | — | `2,604,211` |
| `POST /v1/detours` 20-stop (`car/fastest` / `bike/safer`) | 1 | **`2.71`** / **`4.77 ms`** | `2.67` / **`3.55 ms`** | — | `7.8k` / `9.5k` |
| `POST /v1/loop` 5 km (`bike/safer`) | 5 | **`6.81 ms`** *(`9.66`)* | `6.75 ms` | — | `13,640` |
| `POST /v1/snap` heading (`bike/safer`, 9/10 matched) | 10 | **`0.14 ms`** *(`0.17`)* | `0.16 ms` | — | `0` |
| `POST /v1/corridors` 20m (`bike/safer`; `walk/chill + at`) | 5 | **`19.74`** / **`3.10 ms`** | — | — | `121k` / `16.5k` |
| `POST /v1/route` budget character (`vibrant +300 s`) | 6 | **`16.41 ms`** *(`36.1`)* | — | — | `263,976` |
| `POST /v1/tradeoffs` character (`vibrant` frontier) | 6 | **`17.23 ms`** *(`43.9`)* | — | — | `275,127` |

*Honest `SWTTCH03` trade-off & final-pass wins:* With `SWTTCH03` endpoint fast-paths, `HotClimbFastV3`, inline `RelaxSink`, per-request flat `f32` hot-node caching in `SharedForwardQuery`, and `n_origs`-aware RPHAST dispatch + exact detour-cap skip (`3.6.1`), `10×10` `bike/safer` matrices dropped **`3.91×`** to **`4.40 ms`** over HTTP (matching `bike/direct` `4.47 ms` and `car/fastest` `4.39 ms`, and eliminating a `130.6 → 4.12 ms` 15-minute tiebreak inversion), while short `bike/safer` (`0.55` vs. `0.47 ms` slim), `1×20` matrices (`3.31` vs. `2.42 ms`), and 20-stop detours (`4.77` vs. `3.55 ms`) stay within `1.17×–1.37×` of scalar `SWTTCH02`—proportional to `SWTTCH03`'s `+37%` higher parametric hot-entry density—while delivering **`51×–65×`** faster cross-state and continuous-detour `bike/safer` queries. On modified-route A\* fallbacks (`on-route avoid`, `newRider`, headings, river-bridge closures), port-level `TT-Potential A*` + certified `SWTTCH03` dual-bound retry elimination cut Long `bike/safer + on-route avoid` **`7.34×`** (`345.7 → 47.11 ms`, `13.1×` less work) and Long `bike/safer + newRider` **`1.41×`** (`659.4 → 466.1 ms`, `2.05×` less work) with zero route diffs.

### Multi-Profile Route Quality (`bench/quality.py`, 26 bike trips and 10 walks)

The crossing columns use `summary.crossings.signalized` and `summary.crossings.unsignalized`, which include both moderate and busy streets.

| Profile | Trips | Total km | Busy % | Moderate % | Protected / Path % | Paint % | Crossings (signalized / unsignalized) | Turns/km |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `bike/safer` | 26/26 | `3,208.2 km` | **`8.0%`** | `28.1%` | `31.9%` | `0.8%` | `300 / 335` | `0.55` |
| `bike/direct` | 26/26 | `3,105.1 km` | `28.8%` | `27.6%` | `27.5%` | `1.7%` | `401 / 376` | `0.41` |
| `bike/explore` | 26/26 | `3,516.9 km` | **`4.9%`** | `5.6%` | **`58.2%`** | `1.0%` | `235 / 322` | `0.52` |
| `walk/chill` (`<=6 km`) | 10/10 | `48.1 km` | **`3.1%`** | `5.4%` | `64.2%` | `0.0%` | `30 / 10` | `7.94` |
| `walk/direct` (`<=6 km`) | 10/10 | `43.4 km` | `52.6%` | `3.3%` | `69.7%` | `0.0%` | `37 / 12` | `6.02` |

## 2. Multi-Engine Container Benchmark (Missouri, `2026-12-27`, `v3.6.0`–`3.6.1`)

Measured on `2026-12-27` in native `linux/arm64` Docker containers (**6 CPUs, 10 GiB RAM, native VM `ext4` storage, zero emulation**) over persistent loopback HTTP/1.1 (`127.0.0.1`, `--network host`) from the identical Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, `2.07M` junctions, no DEM in any engine), using the public clean-room [`bench/trips-missouri.json`](../bench/trips-missouri.json) suite (`26` pairs; `10` short pairs `<=6 km` for walking; St. Louis urban cluster for matrices and `5/10/20m` isochrones). Sidewinder's 6-scalar builds (`walk-chill` added to `--customize`), `SWTTCH03` (`bike/safer`, `safer` matrices), and walk/matrix/isochrone rows were refreshed on `2026-12-28` (`v3.6.1`) on the same 6-CPU container VM; competitor rows and matched `2026-12-27` `bike/direct` / `car/fastest` / custom comparisons are unchanged. Native Rust/C++ servers ran `1` warmup pass and GraphHopper (Java 21) ran `3` JIT warmup passes, followed by `5` timed passes. Every engine's build time, startup time, idle RSS, and warm RSS were measured standalone with no other routing server running; bike geometries were scored on the same `22/26` trips (`<=300 km`, `100.0%` matched across all engines) via `bench/compare.py` and `POST /v1/annotate`.

*(Continuity note: Compared to the earlier `2026-12-14` `v3.1.2` container baseline on virtiofs, running all builds on native VM `ext4` sped up every engine's build — e.g., Valhalla `61.5 → 34.5 s`, GraphHopper car `338 → 263 s`, OSRM car CH `381 → 314 s` — while Sidewinder `3.6.1`'s folded ordering + streaming multifrontal + SIMD cut `3× SWTTCH02` builds from `37.9 s` for 2 `.tt` down to **`16.9 s`** for 3 `.tt` + 6 scalars.)*

### Build Time, Disk Size, Startup, and Warm Memory (6 CPUs, `linux/arm64`)

| Engine | Profiles Built | Build Time | Disk Size | Cold Startup | Idle RSS | Warm RSS |
|---|---|---:|---:|---:|---:|---:|
| **Sidewinder `3.6.1` Pure-Scalar** (`--tt-format 0` + `.char`) | All modes + `.areas` + `.char` + 6 CCH + `SWDIST01` | **`13.95 s`** | `669.8 MB` | **`0.16 s`** | — | **`936.7 MiB`** |
| **Sidewinder `3.6.1` Continuity** (`3× SWTTCH02`, no `.char`) | All modes + `.areas` + 6 CCH + `safer,direct,car` `.tt` | **`16.92 s`** | `1,026.5 MB` | **`0.15 s`** | — | `1,096.7 MiB` |
| **Sidewinder `3.6.1` Benchmark default** (`SWTTCH03` + `2× SWTTCH02` + `.char`) | All modes + `.areas` + `.char` + 6 CCH + `safer-parametric,direct,car` `.tt` | **`35.09 s`** | `1,134.8 MB` | **`0.23 s`** | `362.5 MiB`* | **`836.9 MiB`** *(4 `.tt`)* / `1,126.5 MiB` *(full suite)* |
| **Valhalla `3.9.1`** | All modes (dynamic costing) | `34.53 s` | `501.6 MB` | `0.18 s` | **`159.5 MiB`** | `6,247.2 MiB` *(6.1 GiB)* |
| **OSRM `v26.11.0` MLD** (`bicycle` / `car`) | **1 fixed profile** each | `59.01` / `70.01 s` | `1,883.7` / `1,833.2 MB` | `0.46` / `0.54 s` | `1,161` / `1,202 MiB` | `1,243` / `1,252 MiB` |
| **GraphHopper `11.1`** (`bike+foot` / `car` turn costs) | `bike` CH+LM + `foot` LM / `car` CH+LM | `80.40` / `263.25 s` | `568.4` / **`453.0 MB`** | `0.99` / `1.02 s` | `937` / `904 MiB` | `3,672` / `3,237 MiB` |
| **OSRM `v26.11.0` CH** (`bicycle` / `car`) | **1 fixed profile** each | `237.03` / `313.90 s` | `1,882.6` / `1,610.3 MB` | `0.59` / `0.48 s` | `1,160` / `989 MiB` | `1,198` / `1,005 MiB` |

*\*Adding `car-no-highways.tt` (`+1.27 s`, `+88.8 MB`, `1,223.5 MB` total disk on the 5-scalar `3.6.0` build) measured `362.5 MiB` idle and `836.9 MiB` warm `VmRSS` across all standalone route suites (`187.5 MiB` non-cache cgroup memory).*

### Bike Routing Latency & Unified `/v1/annotate` Route Quality (`26` Trips)

The crossing count covers busy streets without a mapped traffic signal. It measures signal status independently of street lighting. GraphHopper CH reports its faster `GET /route` timings from `bench/compare.py`; quality columns score the exact same `22/26` trips (`<=300 km`) through Sidewinder's `/v1/annotate`.

| Engine & Profile | Flexible? | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) | Overall p50 *(p95)* | Busy % | Prot/Path % | Unsignalized crossings |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **Sidewinder `3.6.0` `bike/direct` (slim)** | **Yes** | `0.43 ms` | **`0.92 ms`** | **`2.40 ms`** | **`0.68`** *(`2.73`)* ms | `28.4%` | `40.0%` | `151` |
| **Sidewinder `3.6.0` `bike/direct` (default)** | **Yes** | `0.49 ms` | `1.08 ms` | `4.13 ms` | `0.79` *(`4.23`)* ms | `28.4%` | `40.0%` | `151` |
| **OSRM `v26.11.0` CH** (`bicycle.lua`) | No | **`0.41 ms`** | `0.99 ms` | `4.38 ms` | `0.70` *(`4.58`)* ms | `64.2%` | `6.1%` | `161` |
| **GraphHopper `11.1` CH** (`bike`, `GET`) | No | `0.86 ms` | `1.67 ms` | `4.33 ms` | `1.49` *(`5.61`)* ms | `45.2%` | `7.6%` | `221` |
| **OSRM `v26.11.0` MLD** (`bicycle.lua`) | No | `0.65 ms` | `1.74 ms` | `6.52 ms` | `1.35` *(`6.76`)* ms | `64.2%` | `6.1%` | `162` |
| **Sidewinder `3.6.1` `bike/safer` (`SWTTCH03`, slim / def)** | **Yes** | **`0.59`** / `0.61 ms` | **`1.35`** / `1.51 ms` | **`8.35`** / `9.42 ms` | **`1.00`** *(`10.6`)* ms | **`4.4%`** | **`46.5%`** | **`146`** |
| **GraphHopper `11.1` LM** (`bike`) | **Yes** | `2.35 ms` | `6.74 ms` | `15.40 ms` | `5.58` *(`31.8`)* ms | `45.2%` | `7.6%` | `221` |
| **Valhalla `3.9.1`** (`bicycle` default) | **Yes** | `6.02 ms` | `58.67 ms` | `335.72 ms` | `25.70` *(`414.8`)* ms | `21.3%` | `29.5%` | `198` |
| **Valhalla `3.9.1` safe** (`use_roads=0.1`) | **Yes** | `5.93 ms` | `46.47 ms` | `311.46 ms` | `20.00` *(`352.0`)* ms | `18.7%` | `31.6%` | `201` |
| **Sidewinder `3.6.0` `bike/custom` (`direct`, `busy=0.3`, penalty-only)** | **Yes** | **`1.55 ms`** | `42.22 ms` | **`212.17 ms`** | **`19.50`** *(**`258.9`**)* ms | **`3.8%`** | **`55.0%`** | `174` |
| **Sidewinder `3.6.0` `bike/custom` (`direct` + `parks=1.8, busy=0.3, hills=0.45`)*** | **Yes** | `3.03 ms` | `67.25 ms` | `329.74 ms` | `28.69` *(`360.4`)* ms | `4.3%` | **`58.3%`** | `194` |
| **GraphHopper `11.1` LM custom** (`PRIMARY/SEC/TERT <= 1.0`, penalty-only) | **Yes** | `3.37 ms` | **`28.89 ms`** | `409.31 ms` | `21.34` *(`454.1`)* ms | `8.1%` | `21.4%` | `246` |
| **Valhalla `3.9.1` custom** (`use_roads=0.25, use_hills=0.3`) | **Yes** | `5.62 ms` | `49.63 ms` | `300.85 ms` | `20.85` *(`347.4`)* ms | `21.3%` | `29.5%` | `198` |
| **Sidewinder `3.6.0` `bike/custom` (`safer` + `parks=1.8, busy=0.3, hills=0.45`)*** | **Yes** | `3.43 ms` | `117.09 ms` | `984.61 ms` | `34.11` *(`1,060`)* ms | **`2.6%`** | `53.6%` | **`134`** |

*\*Why `bike/direct + {busy: 0.3}` and `bike/safer + {parks: 1.8, busy: 0.3, hills: 0.45}` differ:* GraphHopper LM rejects `multiply_by > 1.0` with `HTTP 400` to preserve landmark admissibility and runs a single uncapped search. On that same penalty-only single-search workload (`bike/direct + {busy: 0.3}`), Sidewinder beats both GraphHopper LM (`1.93×` faster Long, `2.17×` faster Short) and Valhalla (`1.42×` faster Long, `3.63×` faster Short) while cutting busy-street exposure to `3.8%`. Adding `parks: 1.8` lowers park edge costs below the base profile, so Sidewinder's admissible `lowering.rs` divides the global CCH heuristic by `λ >= 1.8` (`212 → 330 ms`), and starting from `safer` (or `blank`) enforces the 2×/`+25 km` detour cap via 3–5 sequential A\* retry searches (`330 → 985 ms`, vs. GraphHopper adding `+239 km` of detour). These custom requests were timed without preparing a profile. The table does not measure `POST /v1/profiles/prepare` or subsequent cached queries: static `SWTTCH02` preparation brings single-search custom profiles and base `d = 200` lookups to `<10 ms`, whereas detour-capped custom `Safer` retries on higher `distance_influence` rungs still run A\* unless retry scalar brackets are also cached.

### Driving Latency (`26` Trips: Fastest and Avoid-Highways)

The `no-highways` timings below use an additional `SWTTCH02` table. Include `car-no-highways` in `--turn-tables` to build it. The default benchmark build has three tables and routes this profile without a dedicated turn table.

| Engine & Mode | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) | Overall p50 *(p95)* |
|---|---:|---:|---:|---:|
| **Sidewinder `3.6.0` `car/fastest` (slim)** | `0.39 ms` | **`0.63 ms`** | **`1.05 ms`** | **`0.52`** *(`1.08`)* ms |
| **Sidewinder `3.6.0` `car/fastest` (default)** | `0.43 ms` | `0.67 ms` | `1.11 ms` | `0.55` *(`1.12`)* ms |
| **OSRM `v26.11.0` CH** (`car.lua`, fixed) | `0.36 ms` | `0.66 ms` | `1.35 ms` | `0.56` *(`1.41`)* ms |
| **OSRM `v26.11.0` MLD** (`car.lua`, fixed) | **`0.34 ms`** | `0.84 ms` | `2.26 ms` | `0.68` *(`2.49`)* ms |
| **Sidewinder `3.6.0` Pure-Scalar** (`car`, zero `.tt`, slim) | `0.76 ms` | `1.16 ms` | `1.74 ms` | — |
| **GraphHopper `11.1` CH** (`car` turn costs, `GET`, fixed) | `1.06 ms` | `2.10 ms` | `2.96 ms` | `1.59` *(`3.56`)* ms |
| **GraphHopper `11.1` LM** (`car`, flexible) | `2.61 ms` | `7.06 ms` | `31.72 ms` | `3.93` *(`77.2`)* ms |
| **Valhalla `3.9.1`** (`auto`, flexible) | `5.94 ms` | `13.02 ms` | `23.49 ms` | `11.69` *(`24.6`)* ms |
| **Sidewinder `3.6.0` `car/custom` (`fastest`, `motorways=0.25`, uncached A\*)** | **`0.80 ms`** | **`24.91 ms`** | **`175.00 ms`** | **`4.75`** *(`214.6`)* ms |
| **Sidewinder `3.6.0` `car/no-highways` (optional `car-no-highways.tt`, slim / def)** | **`0.44`** / `0.43 ms` | **`1.10`** / `1.11 ms` | **`3.32`** / `3.55 ms` | **`0.67`** *(`3.60`)* ms |
| **Valhalla `3.9.1` avoid-highways** (`use_highways=0.0`) | `6.34 ms` | `15.02 ms` | `27.84 ms` | `11.46` *(`29.9`)* ms |
| **GraphHopper `11.1` LM avoid-highways** (`MOTORWAY -> 0.05`) | `2.71 ms` | `59.14 ms` | `767.37 ms` | `20.65` *(`1,055.6`)* ms |

### Walking, Matrices, and 20-Minute Isochrones (`2026-12-27`–`28` Container Run)

| Workload | Sidewinder `3.6.1` *(default / alt)* | OSRM CH | OSRM MLD | GraphHopper `11.1` | Valhalla `3.9.1` |
|---|---:|---:|---:|---:|---:|
| **Walk (`<=6 km`, `n=10`)** — latency & busy % | `walk/direct` **`0.69 ms`** (`52.6%`) / `walk/chill` **`0.76 ms`** (**`3.1%` busy**) | — | — | `1.53 ms` (`31.0%` busy) | `4.41 ms` (`62.8%` busy) |
| **Matrix `1×20` bike** (`direct` / `safer`) | **`2.64`** (`2.32` scalar) / **`3.30 ms`** (`2.48` `TT2`) | `2.90 ms` | `5.66 ms` | — | `48.7` / `45.5 ms` |
| **Matrix `1×20` car** | **`1.80 ms`** (`1.84` `TT2`) | `3.95 ms` | `3.33 ms` | — | `110.2 ms` |
| **Matrix `10×10` bike** (`direct` / `safer`) | `5.68` / **`16.80 ms`** (`12.06` `TT2`) | **`2.40 ms`** | `27.31 ms` | — | `295.3 ms` |
| **Matrix `10×10` car** | `5.22 ms` (`5.03` `TT2`) | **`3.51 ms`** | `15.43 ms` | — | `121.7 ms` |
| **Isochrone `20m` bike** (3 bands `5/10/20m`, `n=5`) | `75.70 ms` *(barrier-aware)* | — | — | `298.6–305.6 ms` | **`23.4–24.7 ms`** *(coarse grid)* |
| **Isochrone `20m` car** (3 bands `5/10/20m`, `n=5`) | **`41.21 ms`** | — | — | — | `159.3 ms` |

## 3. Cold-Disk vs. Warm Turn-Table CCH (`SWTTCH02` and `SWTTCH03`)

### True Linux `--drop-caches` Benchmark (`3.6.0`, `2026-12-27`)

Measured with `python3 bench/cold.py --drop-caches` on native `linux/arm64` (`ext4`, 6 CPUs), explicitly flushing OS page caches via `sync && echo 3 > /proc/sys/vm/drop_caches` once per profile before running the trip sequence in both the `cold` and `hot-warmed` (`sidewinder pin --warm --no-lock --once`) stages (measuring a cold-start sequence, not per-trip flushes):

| Dataset Slice & Profile | `pin --warm` (`--no-lock --once`) | Cold p50 *(p95)* | Hot-Warmed p50 *(p95)* | Warm p50 *(p95)* | Cold / Warm | Cold Disk Read (`/proc/io`) |
|---|---|---:|---:|---:|---:|---:|
| **Cross-state (`>=150 km`, `n=6`) — `SWTTCH03` `bike/safer`** | `0.119 s` (`201.3 MB` total, `121.4 MB` `.tt` hot) | **`76.93`** *(`97.67`)* ms | **`19.83`** *(`31.20`)* ms | **`11.46`** *(`14.84`)* ms | `6.7×` | `239.9 MiB` |
| *Cross-state (`>=150 km`, `n=6`) — `SWTTCH02` `bike/safer`* | *`0.105 s` (`156.2 MB` total, `76.3 MB` `.tt` hot)* | *`605.07` (`936.36`) ms* | *`540.41` (`863.34`) ms* | *`532.06` (`930.37`) ms* | *`1.1×`* | *`259.7 MiB`* |
| **Cross-state (`>=150 km`, `n=6`) — `bike/direct` (`SWTTCH02`)** | *(same `SWTTCH03` stack)* | **`14.73`** *(`23.58`)* ms | **`10.28`** *(`12.72`)* ms | **`4.57`** *(`6.02`)* ms | `3.2×` | `136.8 MiB` |
| **Cross-state (`>=150 km`, `n=6`) — `car/fastest` (`SWTTCH02`)** | *(same `SWTTCH03` stack)* | **`10.86`** *(`18.58`)* ms | **`4.46`** *(`7.95`)* ms | **`1.24`** *(`1.53`)* ms | `8.7×` | `71.2 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `bike/safer` (`SWTTCH03`)** | `0.111 s` (`201.3 MB` total) | **`13.14`** *(`26.77`)* ms | **`10.32`** *(`26.77`)* ms | **`3.76`** *(`13.57`)* ms | `3.5×` | `261.7 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `bike/direct` (`SWTTCH02`)** | *(same run)* | **`6.79`** *(`17.81`)* ms | **`4.32`** *(`8.80`)* ms | **`1.75`** *(`5.07`)* ms | `3.9×` | `171.9 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `car/fastest` (`SWTTCH02`)** | *(same run)* | **`4.39`** *(`8.32`)* ms | **`2.54`** *(`3.90`)* ms | **`0.90`** *(`1.43`)* ms | `4.9×` | `96.4 MiB` |

- `SWTTCH03` delivers a **`7.9×` full-cold speedup** (`605.1 → 76.9 ms`) and **`27.3×` hot-prefix-warmed speedup** (`540.4 → 19.8 ms`) on cross-state `bike/safer`.

### Historical `SWTTCH01 → SWTTCH02` Engine-Level Cold Comparison (`3.3.0`)

Measured on `2026-12-23` (`3.3.0` `2413878`) on Missouri `SWMAP005` (`--tt-format 2 --tt-hot-min 512`, `36,515` hot junctions = `1.77%`, `15` trips/profile at `200 km`, engine search + unpack, `0 MB` pinned for full-cold runs):

| Profile (200 km) | Cold `SWTTCH01` | Cold `SWTTCH02` | Hot-prefix pinned (`.swmap` cold) | Warm `SWTTCH01` | Warm `SWTTCH02` |
|---|---:|---:|---:|---:|---:|
| Bike `direct` | `65.04 ms` | **`19.77 ms`** (`3.29×`) | `16.13 ms` (`35.7 MB` pinned) | `0.75 ms` | **`0.52 ms`** (`1.44×`) |
| Car `fastest` | `67.68 ms` | **`18.51 ms`** (`3.66×`) | `14.37 ms` (`15.8 MB` pinned) | `0.42 ms` | **`0.30 ms`** (`1.40×`) |

- Full-cold `.hier` bytes faulted drop from `~5.5 MiB` (`SWTTCH01`) to `32 KiB` (`0 KiB` with hot-prefix warming), and pairing `SWTTCH02` with `--no-down` yields `0.985×` net disk footprint.

## 4. Continental and Transit Scale

Measured on a 16-thread Linux NVMe server (64 GB RAM, `54 GiB` cgroup memory limit, `0 B` swap):

| Metric | North America (`SWMAP005`) | Europe (`SWMAP005`) |
|---|---:|---:|
| Junctions / stretches / hierarchy arcs (`v3.6.0` folded `v2`) | `106.2M` / `138.7M` / `392.3M` | `167.0M` / `212.9M` / `621.5M` |
| Base graph `.swmap` / `--no-down` `.hier` size | `21.64 GB` / `2.84 GB` | `34.85 GB` / `~4.51 GB` |
| 12 scalar `SWWGHT04` customization time (`3.3.0`) | `91.7 s` (`2.42×` vs. `3.1.2`) | `148.4 s` (`2.60×` vs. `3.2.0`) |
| `SWDIST01` (`distance:rider`) customization time (`3.3.0`) | `2.9 s` (`793 MB`) | `4.6 s` (`1.26 GB`) |
| **`safer-parametric` (`SWTTCH03`, `3.6.0`: time / size / hot / peak RSS)** | **`35m 19s`** / **`13.30 GB`** / `4.19 GB` / **`24.5 GiB`** | **`2h 08m`** / **`22.97 GB`** / `8.74 GB` / **`36.8 GiB`** |
| `safer.tt` (`SWTTCH02`, `3.3.0`: time / size / hot prefix) | `120.6 s` / `6.90 GB` / `1.42 GB` | `201.1 s` / `10.90 GB` / `2.31 GB` |
| `car.tt` (`SWTTCH02`, `3.3.0`: time / size / hot prefix) | `79.7 s` / `4.70 GB` / `0.82 GB` | `114.9 s` / `6.26 GB` / `1.01 GB` |
| `direct.tt` (`SWTTCH02`, `3.3.0`: time / size / hot prefix) | `128.5 s` / `8.36 GB` / `2.04 GB` | `220.7 s` / `13.39 GB` / `3.53 GB` |
| **All 3 `SWTTCH02` total build time / size / peak RSS (`3.3.0`)** | **`5m 29s`** / `19.97 GB` / **`31.6 GB`** | **`8m 57s`** / `30.56 GB` / **`48.8 GB`** |
| **Whole NA hierarchy + `SWTTCH03` + `car`/`direct` `SWTTCH02` (`3.6.0`)** | **`42m 04s`** / `26.3 GB` peak RSS (`0 B` swap) | — |
| Cross-continent `bike/safer` (`SWTTCH03`, `3.6.0`) | `7,300.8 km` climb `2.25 ms` (1-`d`) / `13.5 ms` (6-rung) | `Berlin → Munich` (`645 km`) **`2,561 → 138.5 ms` (`18.5×`)** |
| `sidewinder pin --warm` (hot prefixes) | `4.28 GB` (`TT2`) in `7.5–11.2 s` | `11.45 GiB` (`TT2+TT3`) in **`4.8 s`** |

- **Public transit (RAPTOR):** Full-country Netherlands GTFS (`744,075` trips, `74,910` stops, `14.6M` stop times) compiles in `~7 s` into a `35.7 MB` `.swmap.transit` file; 120 km cross-country RAPTOR searches run in `~15 ms` median (`~110 ms` full HTTP round-trip including street access/egress routing).

## 5. Where Other Engines Win and Deliberate Trade-Offs

Every routing engine optimizes for a different point in the build-time / memory / flexibility / query-speed triangle:

- **OSRM CH / MLD:** Slightly faster on static short-distance routes (`0.34–0.41 ms` vs. `0.39–0.43 ms` on `<15 km` Missouri trips), and OSRM CH leads on square `N×N` many-to-many PHAST matrices (`2.40 ms` bike / `3.51 ms` car for `10×10` vs. Sidewinder `5.68 / 5.22 ms`). Trade-off: single fixed profile per build, much slower preprocessing (`59–314 s` on Missouri), larger disk (`1.6–1.9 GB`), no per-request custom profiles, and `64.2%` busy-street exposure on `bicycle.lua`.
- **Valhalla:** Smaller disk footprint (`502 MB` vs. `1,135 MB` with 6 scalars + 3 `.tt` sidecars on Missouri), faster coarse-grid bike isochrones (`23–25 ms` vs. `75.7 ms` for Sidewinder's barrier-aware contour grid; Sidewinder is `3.87×` faster on car isochrones), and built-in live traffic ingestion, commercial truck costing, and large time-distance matrices. Trade-off: slower route latency (`11.7–336 ms` p50), much slower matrices (`49–295 ms`), higher warm serving RSS (`6.1 GiB` on Missouri), and higher busy-street exposure (`18.7%` safe bike, `62.8%` walk).
- **GraphHopper:** Mature JVM ecosystem, expressive penalty-based custom-model rules (edging Sidewinder's uncached penalty-only custom bike on Medium trips: `28.9` vs. `42.2 ms`, though Sidewinder beats it on Short `1.55` vs. `3.37 ms`, Long `212` vs. `409 ms`, and uncached custom car `175` vs. `767 ms`; GraphHopper LM also beats uncached detour-capped `safer+prefs` because it runs a single search and rejects `multiply_by > 1.0`), and commercial VRP / fleet optimization (jsprit) tooling. Trade-off: longer CH builds (`80–263 s`), higher JVM serving RSS (`3.2–3.7 GiB`), `45.2%` busy-street exposure on default `bike`, and `299–306 ms` bike isochrones.
- **Sidewinder's deliberate non-goals and trade-offs:**
  - **No live traffic, no truck routing, no fleet VRP:** Driving models posted open-road speeds, turn delays, and private-enclave access rather than real-time traffic feeds, axle/hazmat restrictions, or multi-vehicle dispatch.
  - **Per-profile `.tt` disk footprint & `SWTTCH03` inner-loop scan:** Opting into Turn-Table CCH (`--turn-tables`) adds `~88–229 MB`/profile on Missouri (`~4.7–23.0 GB` on continental extracts). Profiles without `.tt` route on split-turn scalar CCH potentials (`0.74–1.59 ms` `car/fastest`, `0.71 ms` `walk/chill`, `0.48–10.3 ms` `bike/direct` on Missouri), and recurring custom profiles can be promoted to cached `.w`/`.tt` sidecars via `POST /v1/profiles/prepare`. Parametric `SWTTCH03` trades `+0.08 ms` on short `bike/safer` routes (`0.55` vs. `0.47 ms` slim) and `~1.34×–1.37×` on `1×20` matrices/20-stop detours vs. scalar `SWTTCH02` (matching its `+37%` richer parametric hot-core density; `10×10` `bike/safer` now runs in `4.40 ms` native HTTP via RPHAST + exact detour-cap skip) in exchange for `51×–65×` faster cross-state/continuous-detour `bike/safer` queries.
  - **Complex via-way turn restrictions:** Routes traversing multi-edge via-way turn bans automatically fall back from `.tt` to exact CCH-guided A\* to preserve 100% legal-route parity.

## 6. Reproducing Locally

See [`bench/README.md`](../bench/README.md) for all flags and Docker container commands:

```sh
# 1. One-command build + serve + full 3.6.0 workload benchmark on the bundled fixture (+ synthetic GTFS)
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --gtfs tests/fixtures/transit/synthetic-metro \
  --trips bench/trips.json \
  --out /tmp/sidewinder-fixture.json \
  --markdown /tmp/sidewinder-fixture.md

# 2. Full regional extract run (default 3.6.0 stack, 3.4.0 continuity, pure-scalar, and side-by-side diff)
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --repeat 5 --out /tmp/sw-360.json --markdown /tmp/sw-360.md
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --tt-format 2 --turn-tables safer,direct,car --no-character \
  --repeat 5 --out /tmp/sw-tt2.json
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --tt-format 0 --repeat 5 --out /tmp/sw-nott.json
python3 bench/diff.py /tmp/sw-tt2.json /tmp/sw-360.json --base-label "SWTTCH02" --cand-label "SWTTCH03"

# 3. Cold-disk vs. pin --warm vs. warm benchmark (pass --drop-caches on Linux as root/sudo)
python3 bench/cold.py --bin ./target/release/sidewinder --graph /path/to/region.swmap \
  --trips bench/trips-missouri.json --min-km 150 --drop-caches --markdown /tmp/sw-cold.md

# 4. Multi-profile route quality table against a running server
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips-missouri.json \
  --profiles bike:safer,bike:direct,bike:explore,walk:chill,walk:direct --markdown -

# 5. Cross-engine comparison against local GraphHopper / Valhalla / OSRM containers
python3 bench/compare.py --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips-missouri.json --mode bike --profile direct --slim --repeat 5 --markdown -
```

`bench/perf.py` automatically records CPU model, core count, RAM, OS/kernel, `sidewinder --version`, git commit, PBF filename, SHA-256, `osmAsOf`, and on-disk `SW*` sidecar magics in both the JSON report and generated Markdown tables.
