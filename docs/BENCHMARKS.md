# Benchmarks

How Sidewinder measures build speed, memory footprint, disk usage, cold-disk page faults, query latency, and route quality, and how to run the benchmarks locally on a Geofabrik OpenStreetMap extract.

For the engineering record behind these numbers—implemented optimizations with preliminary vs. continental gains, evaluated dead ends and reverts (so they are not re-tested), and remaining benchmark coverage gaps—see [`PERFORMANCE.md`](PERFORMANCE.md).

All tooling in [`bench/`](../bench/README.md) is **100% clean-room** (Python 3 standard library only): it uses open OpenStreetMap extracts, public coordinates, and optional local open-source containers (GraphHopper, Valhalla, OSRM). No paid routing API caches or proprietary trip datasets are required or bundled.

## 1. Sidewinder `3.6.1` Full-Stack Benchmark (Missouri)

Measured on `2026-12-29` using `python3 bench/perf.py` with Sidewinder `3.6.1` (`a37d4bd`, including `SWTTCH03` endpoint/RPHAST fast-paths, `walk-chill` in the default 6-profile `--customize` list, `n_origs`-aware RPHAST matrix dispatch + exact tiebreak + detour-cap skip, certified `SWTTCH03` dual-bound retry elimination, and port-level `TT-Potential A*`, release build):

- **Machine:** Apple M5 (10 physical / 10 logical cores, 24.0 GiB RAM), macOS 27.2.1 (`arm64`)
- **Dataset:** Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, SHA-256 `d72e00feed2fa35546c94a509c2449bc406f0185a74f2cb1136989867b8fc7a9`, OSM `2026-10-12T20:21:35Z`, `2,066,438` junctions, `2,653,650` stretches, no DEM) — identical input to the `3.4.0` baseline
- **Default `bench/perf.py` stack (`3.6.1`):** `SWMAP005` (`--format 5`) + `.areas` (`SWAREA04`) + `.char` (`SWCHAR01`) + `--no-down` `.hier` (`SWHIER04`, folded order `v2`, `6,890,022` arcs, max depth `593`) + `SWDIST01` (`--distance`) + 6 split-turn scalar CCH weights (`SWWGHT04`: `safer,direct,explore,walk-chill,walk-direct,car`) + `SWTTCH03` `safer-parametric` (`--tt-format 3 --tt-hot-min 512`) + 2 `SWTTCH02` Turn-Table CCH sidecars (`direct,car`)
- **Methodology:** Persistent HTTP/1.1 keep-alive loopback (`127.0.0.1`), [`bench/trips-missouri.json`](../bench/trips-missouri.json) (`12` urban `<15 km`, `8` regional `15–150 km`, `6` cross-state `>=150 km`; `10` short trips `<=6 km` for walking), `1` warmup pass followed by `5` timed passes. Because `perf.py --pbf` starts `sidewinder serve` right after building, OS page caches are warm; see [Section 3](#3-cold-disk-vs-warm-turn-table-cch-swttch02-and-swttch03) for true Linux `--drop-caches` cold-disk measurements.

Distances are straight-line distances between endpoints. “Slim” route responses include an encoded polyline and directions with `classes`, `infra`, `crossings`, and `summary` disabled. Default responses include the additional fields and GeoJSON geometry.

### Build Time, Peak RSS, and Disk Footprint Across Configurations

| Stage / Metric | `3.6.1` Default (`SWTTCH03` + `.char`) | `3.6.1` Continuity (`3× SWTTCH02`, no `.char`) | `3.6.1` Pure-Scalar (`--tt-format 0` + `.char`) | `3.4.0` Baseline (`3× SWTTCH02`) |
|---|---:|---:|---:|---:|
| `sidewinder build --format 5` | `2.46 s` (`432.3 MiB`) | `2.40 s` (`435.3 MiB`) | `2.38 s` (`428.6 MiB`) | `2.54 s` (`438.7 MiB`) |
| `sidewinder areas` | `2.97 s` (`673.5 MiB`) | `2.99 s` (`669.4 MiB`) | `2.97 s` (`672.2 MiB`) | `2.99 s` (`659.1 MiB`) |
| `sidewinder character` (`SWCHAR01`) | `2.04 s` (`517.4 MiB`) | — | `2.12 s` (`514.0 MiB`) | — |
| `sidewinder hierarchy` (`--no-down`, `--distance`, 6 scalars) | `18.50 s` (`1,209.1 MiB`) | **`6.97 s`** (`979.9 MiB`) | **`3.13 s`** (`800.7 MiB`) | `11.36 s` (`911.2 MiB`) |
| — Order + contraction (`v2` folded vs. `3.4.0` `v1`) | `2.31 s` (`593` max depth) | `2.46 s` (`593` max depth) | `2.37 s` (`593` max depth) | `v1` (`665` max depth) |
| — Turn-table build (`safer` / `direct` / `car`) | `12.96` (`TT3`) / `1.53` / `0.86 s` | `1.39` / `1.44` / `0.87 s` | none | 3× `SWTTCH02` |
| **Total build time** *(core without `.char`)* | **`25.98 s`** *(`23.94 s`)* | **`12.37 s`** (`1.37×` vs. `3.4.0`) | **`10.60 s`** *(`8.48 s`)* | `16.90 s` |
| **Total disk footprint** | **`1,134.75 MB`** (`465.0 MB` `.tt`) | **`1,026.45 MB`** (`357.3 MB` `.tt`) | **`669.78 MB`** (`0 MB` `.tt`) | `1,002.13 MB` |
| Server startup (`GET /v1/health` ready) | **`0.12 s`** | **`0.11 s`** | **`0.11 s`** | `0.11 s` |
| Warm serving RSS (after full workload suite) | `989.4 MiB` | `896.8 MiB` | **`820.3 MiB`** | `547.0 MiB` *(3.4 suite)* |

- **Disk breakdown (`3.6.1` default):** `.swmap` `424.94 MB`, `.areas` `12.72 MB`, `.char` `0.60 MB`, `--no-down` `.hier` `52.36 MB`, `.hier.dist` `13.78 MB`, 6 scalar `SWWGHT04` `165.38 MB` (`0.56 s` build), `safer-parametric` (`SWTTCH03`) `229.45 MB` (`69.39 MB` hot prefix), `direct` (`SWTTCH02`) `147.07 MB` (`35.23 MB` hot), `car` (`SWTTCH02`) `88.46 MB` (`15.43 MB` hot).

### Routing Latency (Built-In and Custom Profiles, Warm HTTP/1.1 Loopback)

Slim mode sets `geometry: "polyline", classes: false, infra: false, crossings: false, summary: false` while keeping full turn-by-turn `steps`, matching OSRM and GraphHopper payload scope. Default responses include GeoJSON geometry, road busyness `classes`, bike `infra`, named `crossings`, and `summary`.

| Workload | Bucket | Trips | `3.6.1` Default (`SWTTCH03`) p50 *(p95)* | `3.6.1` Continuity (`SWTTCH02`) p50 *(p95)* | `3.6.1` Pure-Scalar (`--tt-format 0`) p50 | Median Work (`3.6.1` Default) |
|---|---|---:|---:|---:|---:|---:|
| `car/fastest` *(slim / default)* | Short (`<15 km`) | 12 | **`0.40`** / `0.41 ms` *(`0.55` / `0.56`)* | **`0.40`** / `0.41 ms` | `0.73` / `0.74 ms` | `259` |
| `car/fastest` *(slim / default)* | Medium (`15–150 km`) | 8 | **`0.66`** / `0.68 ms` *(`0.91` / `0.97`)* | `0.65` / `0.68 ms` | `1.10` / `1.14 ms` | `448` |
| `car/fastest` *(slim / default)* | Long (`>=150 km`) | 6 | **`1.07`** / `1.13 ms` *(`1.35` / `1.41`)* | `1.07` / `1.10 ms` | `1.59` / `1.66 ms` | `658` |
| `bike/direct` *(slim / default)* | Short (`<15 km`) | 12 | **`0.49`** / `0.54 ms` *(`0.67` / `0.80`)* | `0.48` / `0.54 ms` | `0.49` / `0.53 ms` | `355` |
| `bike/direct` *(slim / default)* | Medium (`15–150 km`) | 8 | **`1.00`** / `1.29 ms` *(`1.39` / `1.88`)* | `0.97` / `1.28 ms` | `2.22` / `2.47 ms` | `611` |
| `bike/direct` *(slim / default)* | Long (`>=150 km`) | 6 | **`2.44`** / `4.25 ms` *(`3.27` / `5.28`)* | `2.41` / `4.02 ms` | `11.07` / `13.76 ms` | `786` |
| `bike/safer` *(slim / default)* | Short (`<15 km`) | 12 | **`0.61`** / **`0.64 ms`** *(`0.83` / `0.97`)* | **`0.49`** / `0.52 ms` | `0.66` / `0.71 ms` | `354` |
| `bike/safer` *(slim / default)* | Medium (`15–150 km`) | 8 | **`1.28`** / **`1.53 ms`** *(**`3.45`** / **`3.93`**)* | `1.07` / `1.33 ms` *(`69.3` / `69.7`)* | `6.11` / `6.39 ms` | `657` |
| `bike/safer` *(slim / default)* | Long (`>=150 km`) | 6 | **`7.64`** / **`9.22 ms`** *(`10.15` / `12.35`)* | `475.9` / `476.9 ms` | `510.9` / `512.2 ms` | `4,354` *(was `2.65M`)* |
| `walk/chill` (`sides: true`) | Short (`<=6 km`) | 10 | **`0.72 ms`** *(`3.58`)* | `0.79 ms` *(no `.char`)* | `0.72 ms` | **`1,150`** *(was `30,978`)* |
| `bike/custom` (`parks=1.8, busy=0.3, hills=0.45, newRider`) | Short / Med / Long | 12 / 8 / 6 | **`3.47`** / `117.3` / `914.4 ms` | `3.50` / `116.2` / `918.8 ms` | `3.47` / `119.1` / `926.5 ms` | `16.6k` / `615k` / `5.45M` |
| `car/custom` (`motorways=0.25, avoidTolls`) | Short / Med / Long | 12 / 8 / 6 | **`0.65`** / **`24.13`** / **`165.6 ms`** | `0.64` / `24.63` / `165.8 ms` | `0.87` / `24.14` / `165.9 ms` | `357` / `180k` / `1.29M` |

- **`SWTTCH03` headline win:** Replacing static `safer` (`SWTTCH02`) with parametric `safer-parametric` (`SWTTCH03`) accelerates cross-state `bike/safer` **`51.7×`** default (`476.9 → 9.22 ms`, **`52.9×`** vs. `3.4.0`'s `487.4 ms`) and **`62.3×`** slim (`475.9 → 7.64 ms`), cuts settled work **`610×`** (`2,654,241 → 4,354`), and collapses regional `bike/safer` p95 **`17.7×–20.1×`** (`69.7 → 3.93 ms` default, `69.3 → 3.45 ms` slim), while keeping short `bike/safer` within `0.12 ms` (`0.61` vs. `0.49 ms` slim).
- **`walk/chill` default customization:** Including `walk-chill` in the default `--customize` profile list adds `+27.57 MB` disk and `~0.1 s` build time on Missouri while accelerating `walk/chill` (`sides: true`) **`7.8×`** (`5.59 → 0.72 ms`, p95 `15.62 → 3.58 ms`) and cutting settled work **`26.9×`** (`30,978 → 1,150`). Graphs built without `walk-chill` fall back to a certified `shared` `walk-direct` bound instead of straight-line haversine.
- **Pure-scalar split-turn CCH (`--tt-format 0`):** With zero `.tt` files (`670 MB` total disk, `10.60 s` build), split-turn `SWWGHT04` routes `car/fastest` across Missouri in **`0.73 / 1.10 / 1.59 ms`**, `walk/chill` in **`0.72 ms`**, and `bike/direct` in `0.49 / 2.22 / 11.07 ms`.

### Zero-Touch Certificates, `TT-Potential A*`, & Continuous Parametric `SWTTCH03` (`3.5.4–3.6.1`)

| Workload | Bucket | Trips | `3.6.1` (`SWTTCH03`) Warm p50 *(p95)* | `3.6.1` (`SWTTCH02`) Warm p50 | Speedup (`TT2 → TT3`) | Median Work (`TT3`) |
|---|---|---:|---:|---:|---:|---:|
| `bike/safer (detour=0.65, continuous d)` | Short / Med / Long | 12 / 8 / 6 | **`0.82`** / **`1.89`** / **`9.35 ms`** *(`1.24` / `2.86` / `12.2`)* | `1.25` / `19.88` / `623.1 ms` | **`1.52× / 10.5× / 66.6×`** | `354` / `1,077` / `4,354` |
| `car/fastest + avoidTolls` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.43`** / **`0.72`** / **`1.19 ms`** *(`0.63` / `1.02` / `1.54`)* | `0.42` / `0.73` / `1.18 ms` | `0.99×` *(100% TT hit)* | `259` / `448` / `658` |
| `car/fastest + avoidFerries` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.43`** / **`0.74`** / **`1.19 ms`** *(`0.66` / `1.03` / `1.53`)* | `0.42` / `0.71` / `1.15 ms` | `0.97×` *(100% TT hit)* | `259` / `448` / `658` |
| `bike/safer + newRider` | Short / Med / Long | 12 / 8 / 6 | **`0.79`** / **`47.9`** / **`446.0 ms`** *(`1.70` / `173` / `784`)* | `0.70` / `47.4` / `650.4 ms` | `0.89×` / `0.99×` / **`1.46×`** | `410` / `254k` / **`1.92M`** |
| `car/no-highways` *(scalar only in default build)* | Short / Med / Long | 12 / 8 / 6 | `0.64` / `23.8` / `163.0 ms` | `0.64` / `24.3` / `164.1 ms` | `1.00–1.02×` | `357` / `177k` / `1.28M` |
| `bike/custom (direct, busy=0.3)` *(single-search penalty-only)* | Short / Med / Long | 12 / 8 / 6 | **`2.00`** / **`41.8`** / **`200.8 ms`** | *(scalar A\*, `3.8%` busy / `55.0%` prot)* | — | `9.6k` / `293k` / `1.39M` |
| `bike/safer + off-route avoid` *(zero-touch)* | Short / Med / Long | 12 / 8 / 6 | **`0.63`** / **`1.51`** / **`8.88 ms`** *(`0.95` / `5.07` / `13.8`)* | `0.53` / `1.38` / `476.2 ms` | `0.84×` / `0.91×` / **`53.6×`** | `354` / `657` / `4,454` |
| `bike/safer + on-route avoid` *(soft, TT-Potential A\*)* | Short / Med / Long | 12 / 8 / 6 | **`1.56`** / **`5.25`** / **`41.58 ms`** *(`3.00` / `27.9` / `102.3`)* | `1.33` / `4.20` / `524.6 ms` | `0.85×` / `0.80×` / **`12.6×`** | `1.8k` / **`8.1k`** / **`143k`** |
| `bike/safer + on-route avoid (hard)` *(TT-Potential A\*)* | Short / Med / Long | 12 / 8 / 6 | **`1.52`** / **`6.51`** / **`66.51 ms`** *(`3.01` / `53.7` / `439.4`)* | `1.36` / `4.97` / `618.0 ms` | `0.89×` / `0.76×` / **`9.29×`** | `1.8k` / **`15.6k`** / **`223k`** |
| `bike/safer (heading)` *(TT-Potential A\*)* | Short / Med / Long | 12 / 8 / 6 | **`0.72`** / **`3.05`** / **`34.24 ms`** *(`2.01` / `10.8` / `40.3`)* | `0.74` / `2.45` / `495.4 ms` | `1.03×` / `0.80×` / **`14.5×`** | `307` / **`2.2k`** / **`85.6k`** |

*(The separate Linux container run used an optional fourth table, `car-no-highways.tt`, for the **`0.42 / 1.06 / 3.22 ms`** slim results; see Section 2.)*

### Endpoint Workloads (`3.4.0` Continuity and `3.5.0–3.6.1` Features, St. Louis Urban Cluster)

| Workload | Cases | `3.6.1` (`SWTTCH03`) Warm p50 *(p95)* | `3.6.1` (`SWTTCH02`) Warm p50 | `3.4.0` Baseline | Median Work |
|---|---:|---:|---:|---:|---:|
| `POST /v1/compare` (`bike/direct` vs. `bike/safer`) | 12 | **`1.01 ms`** *(`1.54`)* | `0.90 ms` | `0.82 ms` | `709` |
| `POST /v1/matrix` `1×20` (`car/fastest`) | 1 | **`1.87 ms`** *(`2.00`)* | `1.82 ms` | `1.67 ms` | `7,772` |
| `POST /v1/matrix` `1×20` (`bike/direct`) | 1 | **`2.56 ms`** *(`2.88`)* | `2.57 ms` | `2.47 ms` | `9,963` |
| `POST /v1/matrix` `1×20` (`bike/safer`) | 1 | **`3.15 ms`** *(`3.27`)* | **`2.40 ms`** | `2.33 ms` | `10,251` |
| `POST /v1/matrix` `10×10` (`car/fastest`, 100 pairs) | 1 | **`4.03 ms`** *(`4.22`)* | `3.96 ms` | `4.36 ms` | `19,596` |
| `POST /v1/matrix` `10×10` (`bike/direct`, 100 pairs) | 1 | **`3.54 ms`** *(`3.69`)* | `3.32 ms` | `5.29 ms` | `23,832` |
| `POST /v1/matrix` `10×10` (`bike/safer`, 30m / 15m) | 1 | **`4.00`** / **`3.87 ms`** *(`4.12` / `4.09`)* | **`2.93`** / **`3.16 ms`** | `11.78 ms` *(30m)* | **`24,096`** *(was `38,019`)* |
| `POST /v1/annotate` (`plain` / `audit` / `audit+repair`) | 12 | **`3.39`** / **`3.36`** / **`4.72 ms`** | `3.31` / `3.37` / `4.63 ms` | `3.23` / `3.20` / `4.35 ms` | `5.3k–6.7k` |
| `POST /v1/route` alternatives (`bike/safer`, `count: 2`) | 12 | **`17.38 ms`** *(`43.3`)* | `17.17 ms` | `17.78 ms` | `72,902` |
| `POST /v1/tradeoffs` (`bike`, `optimize: "comfort"`, `<=5`) | 12 | **`21.51 ms`** *(`62.8`)* | `21.48 ms` | `47.85 ms` *(**`2.22×`**)* | **`222,435`** *(was `276,215`)* |
| `POST /v1/isochrone` `from` / `to` 5/10/20m (`car/fastest`) | 5 | **`39.48`** / **`43.26 ms`** | `39.46` / `43.84 ms` | `38.94` / `42.58 ms` | `224k–229k` |
| `POST /v1/isochrone` `from` / `to` 5/10/20m (`bike/safer`) | 5 | **`71.69`** / **`96.00 ms`** | `72.24` / `96.12 ms` | `72.00` / `97.14 ms` | `818k–824k` |
| `POST /v1/route` multi-stop 4-leg (`bike/custom`, parallel) | 4 | **`13.73 ms`** *(`17.5`)* | `14.22 ms` | — | `151,137` |
| `POST /v1/route` budget (`bike` comfort `+300 s`) | 6 | **`33.27 ms`** *(`56.0`)* | `32.85 ms` | — | **`324,983`** *(was `460,211`)* |
| `POST /v1/tradeoffs` regional (`15–150 km`, comfort frontier) | 8 | **`352.7 ms`** *(`615`)* | `342.0 ms` | — | `2,604,211` |
| `POST /v1/detours` 20-stop (`car/fastest` / `bike/safer`) | 1 | **`2.68`** / **`4.77 ms`** | `2.62` / **`3.50 ms`** | — | `7.8k` / `9.5k` |
| `POST /v1/loop` 5 km (`bike/safer`) | 5 | **`6.74 ms`** *(`9.60`)* | `6.61 ms` | — | `13,640` |
| `POST /v1/snap` heading (`bike/safer`, 9/10 matched) | 10 | **`0.15 ms`** *(`0.17`)* | `0.16 ms` | — | `0` |
| `POST /v1/corridors` 20m (`bike/safer`; `walk/chill + at`) | 5 | **`20.81`** / **`3.21 ms`** | — | — | `121k` / `16.5k` |
| `POST /v1/route` budget character (`vibrant +300 s`) | 6 | **`16.73 ms`** *(`36.5`)* | — | — | `263,976` |
| `POST /v1/tradeoffs` character (`vibrant` frontier) | 6 | **`16.65 ms`** *(`42.4`)* | — | — | `275,127` |

*Honest `SWTTCH03` trade-off & final-pass wins:* With `SWTTCH03` endpoint fast-paths, `HotClimbFastV3`, inline `RelaxSink`, per-request flat `f32` hot-node caching in `SharedForwardQuery`, and `n_origs`-aware RPHAST dispatch + exact tiebreak + detour-cap skip (`3.6.1`), `10×10` `bike/safer` matrices dropped **`4.30×`** to **`4.00 ms`** over HTTP (`3.87 ms` at 15 min, vs. `134.1 ms` pure-scalar, eliminating the `130.6 ms` tiebreak inversion), matching `bike/direct` (`3.54 ms`) and `car/fastest` (`4.03 ms`). Short `bike/safer` (`0.61` vs. `0.49 ms` slim), `1×20` matrices (`3.15` vs. `2.40 ms`), and 20-stop detours (`4.77` vs. `3.50 ms`) stay within `1.24×–1.36×` of scalar `SWTTCH02`—proportional to `SWTTCH03`'s `+37%` higher parametric hot-entry density—while delivering **`52×–67×`** faster cross-state and continuous-detour `bike/safer` queries. On modified-route A\* fallbacks (`on-route avoid`, `heading`, `newRider`), port-level `TT-Potential A*` + certified `SWTTCH03` dual-bound retry elimination cut Long `bike/safer + on-route avoid` **`12.6×`** soft (`524.6 → 41.58 ms`) and **`9.29×`** hard (`618.0 → 66.51 ms`), Long `bike/safer (heading)` **`14.5×`** (`495.4 → 34.24 ms`), and Long `bike/safer + newRider` **`1.46×`** (`650.4 → 446.0 ms`) with zero route diffs.

### Multi-Profile Route Quality (`bench/quality.py`, 26 bike trips and 10 walks)

The crossing columns use `summary.crossings.signalized` and `summary.crossings.unsignalized`, which include both moderate and busy streets.

| Profile | Trips | Total km | Busy % | Moderate % | Protected / Path % | Paint % | Crossings (signalized / unsignalized) | Turns/km |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `bike/safer` | 26/26 | `3,208.2 km` | **`8.0%`** | `28.1%` | `31.9%` | `0.8%` | `300 / 335` | `0.55` |
| `bike/direct` | 26/26 | `3,105.1 km` | `28.8%` | `27.6%` | `27.5%` | `1.7%` | `401 / 376` | `0.41` |
| `bike/explore` | 26/26 | `3,516.9 km` | **`4.9%`** | `5.6%` | **`58.2%`** | `1.0%` | `235 / 322` | `0.52` |
| `walk/chill` (`<=6 km`) | 10/10 | `48.1 km` | **`3.1%`** | `5.4%` | `64.2%` | `0.0%` | `30 / 10` | `7.94` |
| `walk/direct` (`<=6 km`) | 10/10 | `43.4 km` | `52.6%` | `3.3%` | `69.7%` | `0.0%` | `37 / 12` | `6.02` |

## 2. Multi-Engine Container Benchmark (Missouri, `2026-12-29`, `v3.6.1`)

Measured on `2026-12-29` in native `linux/arm64` Docker containers (**6 CPUs, 10 GiB RAM, native VM `ext4` storage, zero emulation**) over persistent loopback HTTP/1.1 (`127.0.0.1`, `--network host`) from the identical Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, `2.07M` junctions, no DEM in any engine), using the public clean-room [`bench/trips-missouri.json`](../bench/trips-missouri.json) suite (`26` pairs; `10` short pairs `<=6 km` for walking; St. Louis urban cluster for matrices and `5/10/20m` isochrones; dynamic 25 m on-route road-closure avoids via `compare.py --avoid-on-route`). All four engines—**Sidewinder `3.6.1`**, **OSRM `v26.11.0`** (CH & MLD), **GraphHopper `11.1`** (CH & LM), and **Valhalla `3.9.1`**—were freshly rebuilt and timed in the same session. Native Rust/C++ servers ran `1` warmup pass and GraphHopper (Java 21) ran `3` JIT warmup passes, followed by `5` timed passes. Every engine's build time, startup time, idle RSS, and warm RSS were measured standalone with no other routing server running; bike geometries were scored on the same `22/26` trips (`<=300 km`, `100.0%` matched across all engines) via `bench/compare.py` and `POST /v1/annotate`.

### Build Time, Disk Size, Startup, and Warm Memory (6 CPUs, `linux/arm64`)

| Engine | Profiles Built | Build Time | Disk Size | Cold Startup | Idle RSS | Warm RSS |
|---|---|---:|---:|---:|---:|---:|
| **Sidewinder `3.6.1` Pure-Scalar** (`--tt-format 0` + `.char`) | All modes + `.areas` + `.char` + 6 CCH + `SWDIST01` | **`14.48 s`** | `669.8 MB` | **`0.16 s`** | — | **`953.4 MiB`** |
| **Sidewinder `3.6.1` Continuity** (`3× SWTTCH02`, no `.char`) | All modes + `.areas` + 6 CCH + `safer,direct,car` `.tt` | **`16.30 s`** | `1,026.5 MB` | **`0.16 s`** | — | `1,092.6 MiB` |
| **Sidewinder `3.6.1` Benchmark default** (`SWTTCH03` + `2× SWTTCH02` + `.char`) | All modes + `.areas` + `.char` + 6 CCH + `safer-parametric,direct,car` `.tt` | **`31.21 s`** *(`28.43 s` no `.char`)* | `1,134.8 MB` | **`0.16 s`** | **`131.9 MiB`*** | `1,167.9 MiB` *(full suite)* |
| **Valhalla `3.9.1`** | All modes (dynamic costing) | `33.69 s` | `501.7 MB` | `0.20 s` | `157.9 MiB` | `6,282.9 MiB` *(6.14 GiB)* |
| **OSRM `v26.11.0` MLD** (`bicycle` / `car`) | **1 fixed profile** each | `77.8` / `106.8 s` | `1,883.5` / `1,832.4 MB` | — | `1,161` / `1,199 MiB` | `1,236` / `1,244 MiB` |
| **GraphHopper `11.1`** (`bike+foot` / `car` turn costs) | `bike` CH+LM + `foot` LM / `car` CH+LM | `79.45` / `242.60 s` | `565.2` / **`441.5 MB`** | `1.13` / `1.06 s` | `932` / `823 MiB` | `2,964` / `2,376 MiB` |
| **OSRM `v26.11.0` CH** (`bicycle` / `car`) | **1 fixed profile** each | `319.0` / `342.9 s` | `1,882.6` / `1,610.2 MB` | — | `1,155` / `985 MiB` | `1,190` / `998 MiB` |

*\*Adding the optional fourth table `car-no-highways.tt` (`+1.23 s`, `+88.8 MB`, `1,223.5 MB` total disk) measured `131.9 MiB` idle container memory (`docker stats`, excluding unused mmap pages) and `134.1 MiB` after the `car/no-highways` suite (`1,167.9 MiB` `VmRSS` after exercising all 15+ endpoints in `bench/perf.py`).*

### Bike Routing Latency & Unified `/v1/annotate` Route Quality (`26` Trips)

The crossing count covers busy streets without a mapped traffic signal. It measures signal status independently of street lighting. GraphHopper CH reports its faster `GET /route` timings from `bench/compare.py`; quality columns score the exact same `22/26` trips (`<=300 km`) through Sidewinder's `/v1/annotate`.

| Engine & Profile | Flexible? | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) | Overall p50 *(p95)* | Busy % | Prot/Path % | Unsignalized crossings |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **Sidewinder `3.6.1` `bike/direct` (slim)** | **Yes** | `0.46 ms` | **`1.00 ms`** | **`2.56 ms`** | **`0.77`** *(`3.04`)* ms | `28.4%` | `40.0%` | `151` |
| **Sidewinder `3.6.1` `bike/direct` (default)** | **Yes** | `0.51 ms` | `1.19 ms` | `3.78 ms` | `0.82` *(`4.24`)* ms | `28.4%` | `40.0%` | `151` |
| **OSRM `v26.11.0` CH** (`bicycle.lua`) | No | **`0.39 ms`** | `1.16 ms` | `4.00 ms` | `0.79` *(`4.25`)* ms | `64.2%` | `6.1%` | `161` |
| **OSRM `v26.11.0` MLD** (`bicycle.lua`) | No | `0.72 ms` | `2.03 ms` | `7.71 ms` | `1.54` *(`8.19`)* ms | `64.2%` | `6.1%` | `162` |
| **GraphHopper `11.1` CH** (`bike`, `GET`) | No | `1.61 ms` | `2.42 ms` | `6.35 ms` | `2.14` *(`6.53`)* ms | `45.2%` | `7.6%` | `221` |
| **Sidewinder `3.6.1` `bike/safer` (`SWTTCH03`, slim / def)** | **Yes** | **`0.53`** / `0.57 ms` | **`1.17`** / `1.34 ms` | **`7.31`** / `9.18 ms` | **`0.87`** *(`9.29`)* ms | **`4.4%`** | **`46.5%`** | **`146`** |
| **GraphHopper `11.1` LM** (`bike`) | **Yes** | `3.64 ms` | `7.88 ms` | `10.72 ms` | `5.67` *(`30.6`)* ms | `45.2%` | `7.6%` | `221` |
| **Valhalla `3.9.1`** (`bicycle` default) | **Yes** | `6.35 ms` | `61.87 ms` | `349.33 ms` | `29.73` *(`409.9`)* ms | `20.9%` | `30.6%` | `189` |
| **Valhalla `3.9.1` safe** (`use_roads=0.1`) | **Yes** | `6.34 ms` | `48.02 ms` | `344.18 ms` | `22.89` *(`367.9`)* ms | `18.4%` | `31.5%` | `194` |
| **Sidewinder `3.6.1` `bike/custom` (`direct`, `busy=0.3`, penalty-only)** | **Yes** | **`1.90 ms`** | `43.02 ms` | **`213.19 ms`** | **`19.91`** *(**`262.7`**)* ms | **`3.8%`** | **`55.0%`** | `174` |
| **GraphHopper `11.1` LM custom** (`PRIMARY/SEC/TERT <= 1.0`, penalty-only) | **Yes** | `2.96 ms` | **`33.49 ms`** | `460.49 ms` | `21.83` *(`511.9`)* ms | `8.4%` | `18.8%` | `292` |
| **Valhalla `3.9.1` custom** (`use_roads=0.25, use_hills=0.3`) | **Yes** | `6.23 ms` | `50.81 ms` | `369.52 ms` | `21.57` *(`460.8`)* ms | `20.9%` | `30.6%` | `187` |
| **Sidewinder `3.6.1` `bike/custom` (`safer` + `parks=1.8, busy=0.3, hills=0.45`)*** | **Yes** | `3.40 ms` | `116.23 ms` | `970.87 ms` | `33.09` *(`1,049`)* ms | **`2.6%`** | `53.6%` | **`134`** |

*\*Why `bike/direct + {busy: 0.3}` and `bike/safer + {parks: 1.8, busy: 0.3, hills: 0.45}` differ:* GraphHopper LM rejects `multiply_by > 1.0` with `HTTP 400` to preserve landmark admissibility and runs a single uncapped search. On that same penalty-only single-search workload (`bike/direct + {busy: 0.3}`), Sidewinder beats both GraphHopper LM (`2.16×` faster Long, `1.56×` faster Short, `1.95×` lower p95) and Valhalla (`1.73×` faster Long, `3.28×` faster Short) while cutting busy-street exposure to `3.8%`. Adding `parks: 1.8` lowers park edge costs below the base profile, so Sidewinder's admissible `lowering.rs` divides the global CCH heuristic by `λ >= 1.8`, and starting from `safer` (or `blank`) enforces the 2×/`+25 km` detour cap via 3–5 sequential A\* retry searches. These custom requests were timed without preparing a profile. The table does not measure `POST /v1/profiles/prepare` or subsequent cached queries: static `SWTTCH02` preparation brings single-search custom profiles and base `d = 200` lookups to `<10 ms`, whereas detour-capped custom `Safer` retries on higher `distance_influence` rungs still run A\* unless retry scalar brackets are also cached.

### Dynamic On-Route Road-Closure Avoidance (`compare.py --avoid-on-route`, `26` Bike Trips)

Places a `25 m` exclusion at the midpoint of each trip's baseline `bike/safer` route—forcing Sidewinder off its `.tt` fast-path onto `TT-Potential A*` with detour-cap retries on `26/26` trips—and sends the identical per-request closure coordinate to Valhalla (`exclude_locations`) and GraphHopper LM (`ch.disable=true` + GeoJSON `custom_model.areas` `multiply_by: "0"`). OSRM does not support per-request dynamic avoids.

| Engine & Dynamic Avoid Mode | Rerouted | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) | Overall p50 *(p95)* | Busy % | Prot/Path % | Unsignalized crossings |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Sidewinder `3.6.1` `bike/safer` soft avoid** (`penalty=600 s`, `TT-Potential A*`) | `26/26` | **`1.38 ms`** | **`5.23 ms`** | `42.76 ms` | **`3.32`** *(`74.2`)* ms | **`3.7%`** | **`47.1%`** | `140` |
| **Sidewinder `3.6.1` `bike/safer` hard avoid** (`hard=true`, `TT-Potential A*`) | `26/26` | **`1.39 ms`** | **`5.82 ms`** | `69.67 ms` | **`4.10`** *(`317.8`)* ms | **`4.0%`** | `45.3%` | **`139`** |
| **GraphHopper `11.1` LM** (`bike`, `custom_model` polygon `areas`) | `5/26`* | `1.79 ms` | `12.71 ms` | **`11.84 ms`** | `5.88` *(**`38.1`**)* ms | `45.7%` | `7.2%` | `224` |
| **Valhalla `3.9.1` safe** (`use_roads=0.1`, `exclude_locations`) | `7/26`* | `7.61 ms` | `56.71 ms` | `354.39 ms` | `21.91` *(`370.2`)* ms | `19.8%` | `31.4%` | `194` |
| **Valhalla `3.9.1` default** (`bicycle`, `exclude_locations`) | `6/26`* | `7.34 ms` | `54.67 ms` | `399.81 ms` | `25.02` *(`480.1`)* ms | `22.1%` | `29.5%` | `193` |

*\*Fairness note:* Because the shared closure point is placed on Sidewinder `bike/safer`'s baseline route, `26/26` Sidewinder requests are forced into `TT-Potential A*` with detour-cap retries, whereas only `5/26` GraphHopper and `6–7/26` Valhalla baseline paths intersected that point (both still disable CH and run full dynamic LM / bidirectional A\* on all 26 trips). Sidewinder beats Valhalla **`5.3×–6.1×`** overall (**`5.1×–5.7×`** on Long) with `5×` lower busy-road exposure, and beats GraphHopper LM on Short, Medium (`2.18×`), and overall p50 (`4.10` vs. `5.88 ms`) with `11×` lower busy-road exposure, while GraphHopper LM's single uncapped search leads on Long (`11.84` vs. `69.67 ms`) and p95 (`38.1` vs. `317.8 ms`).

### Driving Latency (`26` Trips: Fastest and Avoid-Highways)

The `no-highways` timings below use an optional fourth `SWTTCH02` table (`car-no-highways` in `--turn-tables`, `+1.23 s`, `+88.8 MB`). The default three-table build routes `car/no-highways` via scalar CCH A\* (`0.64 / 23.8 / 163.0 ms` native).

| Engine & Mode | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) | Overall p50 *(p95)* |
|---|---:|---:|---:|---:|
| **Sidewinder `3.6.1` `car/fastest` (slim)** | `0.38 ms` | **`0.60 ms`** | **`1.02 ms`** | `0.55` *(**`1.08`**)* ms |
| **Sidewinder `3.6.1` `car/fastest` (default)** | `0.38 ms` | `0.64 ms` | `1.09 ms` | **`0.54`** *(`1.16`)* ms |
| **OSRM `v26.11.0` CH** (`car.lua`, fixed) | **`0.33 ms`** | `0.65 ms` | `1.45 ms` | **`0.54`** *(`1.49`)* ms |
| **OSRM `v26.11.0` MLD** (`car.lua`, fixed) | `0.36 ms` | `0.80 ms` | `2.20 ms` | `0.66` *(`2.32`)* ms |
| **Sidewinder `3.6.1` Pure-Scalar** (`car`, zero `.tt`, slim) | `0.73 ms` | `1.10 ms` | `1.59 ms` | — |
| **GraphHopper `11.1` CH** (`car` turn costs, `GET`, fixed) | `1.54 ms` | `2.49 ms` | `3.63 ms` | `2.16` *(`3.84`)* ms |
| **GraphHopper `11.1` LM** (`car`, flexible) | `3.08 ms` | `6.90 ms` | `30.57 ms` | `3.98` *(`55.3`)* ms |
| **Valhalla `3.9.1`** (`auto`, flexible) | `6.18 ms` | `12.97 ms` | `23.34 ms` | `11.30` *(`24.6`)* ms |
| **Sidewinder `3.6.1` `car/custom` (`fastest`, `motorways=0.25`, uncached A\*)** | **`0.54 ms`** | `25.17 ms` | `175.55 ms` | **`5.08`** *(`214.4`)* ms |
| **Sidewinder `3.6.1` `car/no-highways` (optional `car-no-highways.tt`, slim / def)** | **`0.42`** / `0.42 ms` | **`1.06`** / `1.08 ms` | **`3.22`** / `3.40 ms` | **`0.67`** *(**`3.62`**)* ms |
| **Valhalla `3.9.1` avoid-highways** (`use_highways=0.0`) | `6.64 ms` | `14.91 ms` | `28.00 ms` | `11.71` *(`30.7`)* ms |
| **GraphHopper `11.1` LM avoid-highways** (`MOTORWAY -> 0.05`) | `2.10 ms` | `44.19 ms` | `589.09 ms` | `16.30` *(`798.9`)* ms |

### Walking, Matrices, and 20-Minute Isochrones (`2026-12-29` Container Run)

| Workload | Sidewinder `3.6.1` *(default / alt)* | OSRM `v26.11` CH | OSRM `v26.11` MLD | GraphHopper `11.1` | Valhalla `3.9.1` |
|---|---:|---:|---:|---:|---:|
| **Walk (`<=6 km`, `n=10`)** — latency & busy % | `walk/direct` **`0.64 ms`** (`52.6%`) / `walk/chill` **`0.72 ms`** (**`3.1%` busy**) | — | — | `1.46 ms` (`31.0%` busy) | `4.47 ms` (`62.8%` busy) |
| **Matrix `1×20` bike** (`direct` / `safer`) | **`2.70`** (`2.07` scalar) / **`3.21 ms`** (`2.46` `TT2`) | `2.92 ms` | `5.54 ms` | — | `57.5` / `46.9 ms` *(safe)* |
| **Matrix `1×20` car** | **`1.84 ms`** (`1.90` `TT2`) | `3.77 ms` | `3.08 ms` | — | `74.0 ms` |
| **Matrix `10×10` bike** (`direct` / `safer`, 30m) | **`3.58`** / **`4.11 ms`** (`3.18` `TT2`; `15m` **`4.10 ms`**) | **`2.53 ms`** | `26.77 ms` | — | `344.0` / `238.4 ms` *(safe)* |
| **Matrix `10×10` car** (30m) | **`4.08 ms`** (`4.03` `TT2`) | **`3.57 ms`** | `14.85 ms` | — | `119.6 ms` |
| **Isochrone `20m` bike** (3 bands `5/10/20m`, `n=5`) | `75.34 ms` *(barrier-aware)* | — | — | `290.3 ms` | **`26.16 ms`** *(coarse grid)* |
| **Isochrone `20m` car** (3 bands `5/10/20m`, `n=5`) | **`40.51 ms`** | — | — | — | `163.2 ms` |

## 3. Cold-Disk vs. Warm Turn-Table CCH (`SWTTCH02` and `SWTTCH03`)

### True Linux `--drop-caches` Benchmark (`3.6.1`, `2026-12-29`)

Measured with `python3 bench/cold.py --drop-caches` on native `linux/arm64` (`ext4`, 6 CPUs), explicitly flushing OS page caches via `sync && echo 3 > /proc/sys/vm/drop_caches` once per profile before running the trip sequence in both the `cold` and `hot-warmed` (`sidewinder pin --warm --no-lock --once`) stages (measuring a cold-start sequence, not per-trip flushes):

| Dataset Slice & Profile | `pin --warm` (`--no-lock --once`) | Cold p50 *(p95)* | Hot-Warmed p50 *(p95)* | Warm p50 *(p95)* | Cold / Warm | Cold Disk Read (`/proc/io`) |
|---|---|---:|---:|---:|---:|---:|
| **Cross-state (`>=150 km`, `n=6`) — `SWTTCH03` `bike/safer`** | `0.153 s` (`201.3 MB` total, `121.4 MB` `.tt` hot) | **`79.31`** *(`109.09`)* ms | **`21.29`** *(`31.30`)* ms | **`9.88`** *(`13.21`)* ms | `8.0×` | `240.0 MiB` |
| *Cross-state (`>=150 km`, `n=6`) — `SWTTCH02` `bike/safer`* | *`0.109 s` (`156.2 MB` total, `76.3 MB` `.tt` hot)* | *`590.87` (`904.90`) ms* | *`534.24` (`847.08`) ms* | *`530.71` (`901.64`) ms* | *`1.1×`* | *`259.7 MiB`* |
| **Cross-state (`>=150 km`, `n=6`) — `bike/direct` (`SWTTCH02`)** | *(same `SWTTCH03` stack)* | **`18.06`** *(`26.05`)* ms | **`8.93`** *(`11.73`)* ms | **`4.38`** *(`5.63`)* ms | `4.1×` | `137.1 MiB` |
| **Cross-state (`>=150 km`, `n=6`) — `car/fastest` (`SWTTCH02`)** | *(same `SWTTCH03` stack)* | **`11.21`** *(`21.83`)* ms | **`6.23`** *(`7.15`)* ms | **`1.13`** *(`1.50`)* ms | `9.9×` | `71.5 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `bike/safer` (`SWTTCH03`)** | `0.110 s` (`201.3 MB` total) | **`13.52`** *(`27.51`)* ms | **`9.37`** *(`25.43`)* ms | **`3.32`** *(`12.56`)* ms | `4.1×` | `261.8 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `bike/direct` (`SWTTCH02`)** | *(same run)* | **`7.70`** *(`18.32`)* ms | **`4.58`** *(`9.44`)* ms | **`1.87`** *(`5.38`)* ms | `4.1×` | `172.2 MiB` |
| **Regional + Cross-state (`>=15 km`, `n=14`) — `car/fastest` (`SWTTCH02`)** | *(same run)* | **`4.32`** *(`8.32`)* ms | **`3.19`** *(`5.76`)* ms | **`0.88`** *(`1.35`)* ms | `4.9×` | `96.6 MiB` |

- `SWTTCH03` delivers a **`7.45×` full-cold speedup** (`590.9 → 79.3 ms`), **`25.1×` hot-prefix-warmed speedup** (`534.2 → 21.3 ms`), and **`53.7×` warm speedup** (`530.7 → 9.88 ms`) on cross-state `bike/safer`.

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

- **OSRM CH / MLD:** Slightly faster on static short-distance routes (`0.33–0.39 ms` vs. `0.38–0.46 ms` on `<15 km` Missouri trips), and OSRM CH still edges Sidewinder on square `10×10` many-to-many PHAST matrices (`2.53 ms` bike / `3.57 ms` car vs. Sidewinder `3.58 ms` `bike/direct` / `4.11 ms` `bike/safer` / `4.08 ms` `car/fastest`; Sidewinder now beats OSRM MLD `3.6×–7.5×` on `10×10` matrices and beats OSRM CH on `1×20` matrices). Trade-off: single fixed profile per build, much slower preprocessing (`78–343 s` on Missouri), larger disk (`1.6–1.9 GB`), no per-request custom profiles or dynamic avoids, and `64.2%` busy-street exposure on `bicycle.lua`.
- **Valhalla:** Smaller disk footprint (`502 MB` vs. `1,135 MB` with 6 scalars + 3 `.tt` sidecars on Missouri), faster coarse-grid bike isochrones (`26.2 ms` vs. `75.3 ms` for Sidewinder's barrier-aware contour grid; Sidewinder is `4.03×` faster on car isochrones), and built-in live traffic ingestion, commercial truck costing, and large time-distance matrices. Trade-off: slower route latency (`11.3–349 ms` p50), slower dynamic avoids (`21.9–25.0 ms` vs. `3.32–4.10 ms`), much slower matrices (`47–344 ms`), higher warm serving RSS (`6.14 GiB` on Missouri), and higher busy-street exposure (`18.4%` safe bike, `62.8%` walk).
- **GraphHopper:** Mature JVM ecosystem, expressive penalty-based custom-model rules (edging Sidewinder's uncached penalty-only custom bike on Medium trips: `33.5` vs. `43.0 ms`, and leading on Long dynamic polygon-avoid single searches `11.8` vs. `69.7 ms`—though Sidewinder beats GraphHopper LM on Short/Med/overall dynamic avoids `4.10` vs. `5.88 ms`, Short/Long penalty-only custom bike `1.90` vs. `2.96 ms` and `213` vs. `460 ms`, uncached custom car `176` vs. `589 ms`, and busy-street share `4.0%` vs. `45.7%`; GraphHopper LM rejects `multiply_by > 1.0` boosts and runs uncapped single searches), and commercial VRP / fleet optimization (jsprit) tooling. Trade-off: longer CH builds (`79–243 s`), higher JVM serving RSS (`2.3–2.9 GiB`), `45.2%` busy-street exposure on default `bike`, and `290 ms` bike isochrones.
- **Sidewinder's deliberate non-goals and trade-offs:**
  - **No live traffic, no truck routing, no fleet VRP:** Driving models posted open-road speeds, turn delays, and private-enclave access rather than real-time traffic feeds, axle/hazmat restrictions, or multi-vehicle dispatch.
  - **Per-profile `.tt` disk footprint & `SWTTCH03` inner-loop scan:** Opting into Turn-Table CCH (`--turn-tables`) adds `~88–229 MB`/profile on Missouri (`~4.7–23.0 GB` on continental extracts). Profiles without `.tt` route on split-turn scalar CCH potentials (`0.73–1.59 ms` `car/fastest`, `0.72 ms` `walk/chill`, `0.49–11.1 ms` `bike/direct` on Missouri), and recurring custom profiles can be promoted to cached `.w`/`.tt` sidecars via `POST /v1/profiles/prepare`. Parametric `SWTTCH03` trades `+0.12 ms` on short `bike/safer` routes (`0.61` vs. `0.49 ms` slim) and `~1.31×–1.36×` on `1×20` matrices/20-stop detours vs. scalar `SWTTCH02` (matching its `+37%` richer parametric hot-core density; `10×10` `bike/safer` runs in `4.00 ms` native / `4.11 ms` container via RPHAST + exact detour-cap skip) in exchange for `52×–67×` faster cross-state/continuous-detour `bike/safer` queries.
  - **Complex via-way turn restrictions:** Routes traversing multi-edge via-way turn bans automatically fall back from `.tt` to exact CCH-guided A\* to preserve 100% legal-route parity.

## 6. Reproducing Locally

See [`bench/README.md`](../bench/README.md) for all flags and Docker container commands:

```sh
# 1. One-command build + serve + full 3.6.1 workload benchmark on the bundled fixture (+ synthetic GTFS)
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --gtfs tests/fixtures/transit/synthetic-metro \
  --trips bench/trips.json \
  --out /tmp/sidewinder-fixture.json \
  --markdown /tmp/sidewinder-fixture.md

# 2. Full regional extract run (default 3.6.1 stack, 3.4.0 continuity, pure-scalar, and side-by-side diff)
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --repeat 5 --out /tmp/sw-361.json --markdown /tmp/sw-361.md
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --tt-format 2 --turn-tables safer,direct,car --no-character \
  --repeat 5 --out /tmp/sw-tt2.json
python3 bench/perf.py --bin ./target/release/sidewinder --pbf /path/to/missouri-latest.osm.pbf \
  --trips bench/trips-missouri.json --tt-format 0 --repeat 5 --out /tmp/sw-nott.json
python3 bench/diff.py /tmp/sw-tt2.json /tmp/sw-361.json --base-label "SWTTCH02" --cand-label "SWTTCH03"

# 3. Cold-disk vs. pin --warm vs. warm benchmark (pass --drop-caches on Linux as root/sudo)
python3 bench/cold.py --bin ./target/release/sidewinder --graph /path/to/region.swmap \
  --trips bench/trips-missouri.json --min-km 150 --drop-caches --markdown /tmp/sw-cold.md

# 4. Multi-profile route quality table against a running server
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips-missouri.json \
  --profiles bike:safer,bike:direct,bike:explore,walk:chill,walk:direct --markdown -

# 5. Cross-engine comparison (routes, dynamic avoids, matrices, and isochrones)
python3 bench/compare.py --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips-missouri.json --mode bike --profile direct --slim --repeat 5 --markdown -
```

`bench/perf.py` automatically records CPU model, core count, RAM, host load averages, OS/kernel, `sidewinder --version`, git commit, PBF filename, SHA-256, `osmAsOf`, and on-disk `SW*` sidecar magics in both the JSON report and generated Markdown tables.
