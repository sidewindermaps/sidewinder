# Sidewinder

Sidewinder is a single-binary Rust routing engine for biking, walking, public transit, and driving on OpenStreetMap, Copernicus elevation, and GTFS. It compiles any `.osm.pbf` extract into a Hilbert-ordered, memory-mapped `.swmap` graph, routes from the command line, and serves an HTTP `/v1` API.

We started Sidewinder for [Streeter](https://streeter.city), our city cycling and walking app. We needed direction-aware bike infrastructure, crossing and traffic-signal pricing, side-of-street walking, and per-request routing preferences.

[Capabilities](#capabilities) · [Benchmarks](#benchmarks) · [Performance log](docs/PERFORMANCE.md) · [Quick start](#quick-start) · [Self-hosting](#self-hosting) · [Development](#development) · [API docs](docs/API.md) · [Changelog](CHANGELOG.md)

Platform and toolchain: Linux and macOS (uses Unix `pread` and `mmap`), Rust 1.88+ (2024 edition). Windows is not currently supported.

## Hosted API

Running Sidewinder at continental scale means managing regional OSM builds, Copernicus elevation tiles, Turn-Table CCH sidecars, and daily GTFS refreshes across servers. If you'd rather not stand up and maintain that pipeline, we host the same engine worldwide at [sidewinder.city](https://sidewinder.city) in Virginia and France with geo-routing and automatic failover, alongside hosted place search, geocoding, and vector tiles. You can try the router live at [sidewinder.city/explore](https://sidewinder.city/explore) without an account, and there's a free tier for noncommercial projects and evaluation.

## Capabilities

### Street-level routing

For cycling, Sidewinder parses bike infrastructure separately for each direction of travel, distinguishing contraflow lanes, one-side tracks, painted vs. protected lanes, buffers, and surface quality ([`docs/TAGS.md`](docs/TAGS.md)). Climbs and grades come from Copernicus DEM tiles filtered with a 3×3 ground filter. The search prices busy roads and unsignalized crossings, and route responses return per-stretch `classes` (road class and design-based busyness), `infra` spans, and `crossings` entries with signal status, street name, road class, lane count, and speed limit.

With `sides: true` (the default for walks), the [walking search](crates/core/src/search/sides.rs) maintains two arrivals at each junction, one on each side of a moderate or busy road, even when OpenStreetMap maps the road and sidewalks as a single centerline. Mid-block side changes require a mapped crossing; returned geometry still follows the road centerline. Set `sides: false` to disable side tracking.

Driving supports `fastest`, `no-highways`, and `fewer-turns` with turn restrictions, highway exit signs, private and `access=destination` enclaves at trip ends only, and `avoidTolls` / `avoidFerries` modifiers. Drive times use posted open-road speeds without live traffic.

### Turn-Table CCH and per-request customization

Sidewinder computes one profile-independent folded nested-dissection hierarchy (`.hier`) per graph and shares it across modes. You can compile built-in profiles into optional port-to-port [Turn-Table CCH](crates/core/src/hierarchy/turn_table/) sidecars (`.tt`) so exact turn-aware queries search the junction hierarchy directly. Format 2 (`SWTTCH02`, `--tt-format 2`) groups hot top-separator junctions contiguously with embedded turn tables to cut cold page faults and runs on `--no-down` hierarchies. Format 3 (`SWTTCH03`, `--tt-format 3` with `safer-parametric`) stores 1D piecewise-linear concave lower envelopes over `distance_influence ∈ [200, 6400]`, supporting all six `bike/safer` detour settings and continuous values in that range from one file. When the optimal route already avoids the specified tolls, ferries or regions, the engine can reuse the turn-table result. Multi-edge via-way turn restrictions fall back to exact A\*.

Every request can adjust weights between `0.2` and `5.0` across 23 bike, 21 walk (including 6 street-character channels: `vibrant`, `indie`, `nightlife`, `food`, `culture`, and `waterfront`), and 11 car preferences, add up to 10 custom `.char` channels (`sidewinder character` / `SWCHAR01` sidecars with optional time-of-day `at` modulation), apply one-shot modifiers (`newRider`, `cargo`, `stepFree`, `avoidTolls`, `avoidFerries`), or pass `avoid` circles and polygons without rebuilding the graph. Ad-hoc profiles run exact A\* guided by CCH potentials with certified [lowering bounds](crates/core/src/cost/lowering.rs) and a symmetric physical-distance hierarchy (`.hier.dist`). With `--customize REGION=N` or `--customize-tt REGION=N`, the server caches `.w` or `.tt` sidecars asynchronously for recurring custom profiles, or on demand via [`POST /v1/profiles/prepare`](docs/API.md#post-v1profilesprepare).

### Public transit and HTTP `/v1` API

`sidewinder transit build` compiles GTFS archives into a memory-mapped `.swmap.transit` file linked to the street graph. [`POST /v1/transit`](docs/API.md#post-v1transit) uses the caller's actual bike or walk profile to find reachable stops, searches the timetable with [RAPTOR](crates/transit/) (applying agency bike rules and `stepFree` filters), and routes the final street leg.

Full request and response schemas are in [`docs/API.md`](docs/API.md) and [`docs/openapi.yaml`](docs/openapi.yaml):

| Endpoint | What it does |
|---|---|
| `POST /v1/route` | Bike, walk, or car directions with steps, elevation, busyness, bike infrastructure, crossings, `summary` (including `summary.character` highlights), native `alternatives`, `budget` optimization, `at` time-of-day modulation, pass-by stops, `passPlaces` (opening hours depend on the place source), and ordinal or `--place-list` landmark turn cues |
| `POST /v1/compare`, `/v1/tradeoffs` | Structured route comparison with named divergences and deltas; Pareto time-vs-objective curves (`comfort`, `scenic`, `vibrant`, `indie`, `nightlife`, `food`, `culture`, `green`, `waterfront`, `quiet`, `flat`, `no-highways`, `fewer-turns`, or custom `character` weights) |
| `POST /v1/corridors` | Discover and rank reachable street-character corridors within a travel-time budget by bike or on foot, with optional `at` activity scoring and `includePlaces` |
| `POST /v1/detours` | Extra time and distance for up to 200 candidate stops using shared forward and backward `.tt` searches |
| `POST /v1/matrix` | One-to-many (`from`/`to`) and rectangular N×M (`origins`/`destinations`) travel times and distances, RPHAST-accelerated when `.tt` is loaded |
| `POST /v1/isochrone` | Multi-band outward (`from`) and reverse (`to`) reachable-area polygons with water, rail yards, and pathless parks cut out |
| `POST /v1/loop`, `/v1/sketch`, `/v1/annotate` | Corridor-anchored round-trip loops, hand-drawn route fitting, and GPS track matching with hotspot auditing and local calm-bypass repair |
| `POST /v1/transit`, `/v1/journey` | Scheduled transit trips and docked bike-share journeys (standalone or combined with transit), plus `/v1/transit/board`, `/v1/transit/last-departure`, and `/v1/transit/sources` |
| `POST /v1/snap`, `/v1/profiles/prepare` | Heading-aware nearest usable street within a radius; profile status and background customization queueing |
| `GET /v1/coverage`, `/v1/health` | Point or region coverage checks and loaded graph/timetable metadata |

## Benchmarks

### Sidewinder `3.6.1` on Missouri (`SWMAP005` + `SWCHAR01` + `SWTTCH03`/`SWTTCH02` + `--no-down`)

Measured with `python3 bench/perf.py` on `3.6.1` (Apple M5 10-core, 24 GiB RAM, macOS `arm64`, `2026-12-28`, 6 default scalar weights including `walk-chill`) from Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, `2.07M` junctions, `2.65M` stretches, no DEM) over persistent loopback HTTP/1.1 (`bench/trips-missouri.json`, warm p50 of 5 passes after 1 warmup pass):

- **Build speed & footprint:**
  - **Pure-scalar (`--tt-format 0`, zero `.tt`):** **`10.7 s`** total (`8.6 s` without `.char`), `799 MiB` peak build RSS, **`670 MB`** disk, `0.12 s` startup, `839 MiB` warm RSS.
  - **Static `SWTTCH02` (`safer,direct,car`, no `.char`):** **`13.2 s`** total (down from `16.9 s` in `3.4.0`), `974 MiB` peak build RSS, **`1,026 MB`** disk.
  - **Benchmark default (`SWTTCH03` `safer-parametric` + `SWTTCH02` `direct,car` + `.char`):** **`25.5 s`** total (`23.5 s` without `.char`), `1,150 MiB` peak build RSS, `1,135 MB` disk (`465 MB` `.tt`), **`0.12 s`** startup, `921 MiB` warm RSS.

| Workload | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) |
|---|---:|---:|---:|
| Car `fastest` (`SWTTCH02`, slim / default) | **0.40** / 0.41 ms | **0.66** / 0.68 ms | **1.05** / 1.10 ms |
| Car `fastest` (pure-scalar `--tt-format 0`, slim) | **0.74 ms** | **1.11 ms** | **1.59 ms** |
| Car `fastest` + `avoidTolls` / `avoidFerries` *(zero-touch)* | **0.39–0.43 ms** | **0.67–0.73 ms** | **1.10–1.17 ms** |
| Bike `direct` (`SWTTCH02`, slim / default) | **0.47** / 0.52 ms | **0.96** / 1.24 ms | **2.39** / 3.83 ms |
| Bike `safer` (`SWTTCH03`, slim / default) | **0.55** / **0.63 ms** | **1.17** / **1.48 ms** *(p95 **3.98**)* | **7.25** / **9.25 ms** *(**51×–65×** vs. `TT2`)* |
| Bike `safer` continuous `detour=0.65` (`SWTTCH03`) | **0.91 ms** | **2.09 ms** *(**9.3×**)* | **10.39 ms** *(**60.5×**)* |
| Bike `safer` + off-route `avoid` *(zero-touch)* | **0.64 ms** | **1.49 ms** | **8.96 ms** *(**53.7×**)* |
| Bike `safer` + on-route `avoid` *(TT-Potential A\*)* | **1.59 ms** | **5.48 ms** | **47.1 ms** *(**11.8×** vs. `TT2`)* |
| Walk `chill` (`sides: true`, `<=6 km`) | **0.70 ms** | — | — |
| Custom bike (`direct`, `busy=0.3`, penalty-only) | **1.96 ms** | **41.1 ms** | **195 ms** *(3.8% busy)* |
| Custom bike (`safer` + 3 prefs + `newRider`, capped) | **3.51 ms** | 116 ms | 907 ms *(2.6% busy)* |
| Custom car (`fastest` + `motorways=0.25` + `avoidTolls`) | **0.65 ms** | **24.4 ms** | **168 ms** |

| `3.6.1` Endpoint Workload (St. Louis urban cluster, warm HTTP p50) | Latency |
|---|---:|
| `POST /v1/snap` heading / `POST /v1/compare` (`direct` vs. `safer`) | **0.14 ms** / **0.95 ms** |
| `POST /v1/matrix` `1×20` (`car/fastest` / `bike/direct` / `bike/safer`) | **2.05 / 2.81 / 3.31 ms** *(2.42 ms `safer` `TT2`)* |
| `POST /v1/matrix` `10×10` (`car/fastest` / `bike/direct` / `bike/safer`) | **4.39 / 4.47 / 4.40 ms** *(**3.9×** faster `safer`)* |
| `POST /v1/detours` 20-stop (`car/fastest` / `bike/safer`) | **2.71 / 4.77 ms** *(3.55 ms `safer` `TT2`)* |
| `POST /v1/annotate` (`plain` / `audit` / `audit + repair`) | **3.34 / 3.36 / 4.64 ms** |
| `POST /v1/loop` 5 km / `POST /v1/route` 4-leg custom (parallel) | **6.81 ms** / **13.6 ms** |
| `POST /v1/route` native alternatives (`bike/safer`, `count: 2`) | **17.2 ms** |
| `POST /v1/corridors` 20m (`walk/chill + at` / `bike/safer`, `SWCHAR01`) | **3.10 ms** / **19.7 ms** |
| `POST /v1/tradeoffs` (`character vibrant` / `bike comfort` frontier) | **17.2 ms** / **25.5 ms** *(**1.87×** vs. `3.4.0`)* |
| `POST /v1/isochrone` 5/10/20 min (`car` from/to; `bike/safer` from/to) | **39.8 / 43.4 ms**; **71.4 / 94.8 ms** |

Slim responses return `polyline` + turn `steps` (matching OSRM and GraphHopper); default responses add GeoJSON geometry, street busyness `classes`, bike `infra`, named `crossings`, and `summary`.

### Cross-engine benchmark (Missouri, 6-CPU Linux `arm64` containers, `2026-12-27`–`28`)

Measured in native `linux/arm64` containers (6 CPUs, 10 GiB RAM, native VM `ext4`) over persistent loopback HTTP/1.1 on the same Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, no DEM) and clean-room `bench/trips-missouri.json` (`26` pairs; `10` pairs `<=6 km` for walking; median of 5 timed passes after warmup, with bike routes scored through `POST /v1/annotate`; Sidewinder's 6-scalar build, `bike/safer` `SWTTCH03`, walk, matrix, and isochrone rows refreshed on `3.6.1`):

| Workload | Sidewinder `3.6.0`–`3.6.1` | OSRM `v26.11` CH / MLD | GraphHopper `11.1` (CH / LM) | Valhalla `3.9.1` |
|---|---:|---:|---:|---:|
| Car `fastest` (Short / Med / Long) | 0.39 / **0.63** / **1.05 ms** | **0.36** / 0.66 / 1.35 (CH); **0.34** / 0.84 / 2.26 (MLD) | 1.06 / 2.10 / 2.96 ms (CH) | 5.94 / 13.0 / 23.5 ms |
| Car `no-highways` (optional `car-no-highways.tt`) | **0.44** / **1.10** / **3.32 ms** | — | 2.71 / 59.1 / 767 ms (LM) | 6.34 / 15.0 / 27.8 ms |
| Bike `direct` (Short / Med / Long; Busy %) | 0.43 / **0.92** / **2.40 ms** (`28.4%`) | **0.41** / 0.99 / 4.38 (`64.2%`, CH) | 0.86 / 1.67 / 4.33 (`45.2%`, CH) | 6.02 / 58.7 / 336 ms (`21.3%`) |
| Bike `safer` (Short / Med / Long; Busy %) | **0.59** / **1.35** / **8.35 ms** (**`4.4%`**, `46.5%` prot) | — | — | 5.93 / 46.5 / 311 ms (`18.7%`, safe) |
| Custom bike, penalty-only (`direct`, `busy=0.3`; Busy %) | **1.55** / 42.2 / **212 ms** (**`3.8%`**, `55.0%` prot) | — | 3.37 / **28.9** / 409 (LM, `8.1%`) | 5.62 / 49.6 / 301 ms (`21.3%`) |
| Walk `<=6 km` (latency; Busy %) | `direct` **0.69 ms** (`52.6%`) / `chill` **0.76 ms** (**`3.1%`**) | — | 1.53 ms (LM, `31.0%`) | 4.41 ms (`62.8%`) |
| Matrix `1×20` (bike / car) | **2.64** (`2.32` scalar) / **1.80 ms** | 2.90 / 3.95 (CH); 5.66 / 3.33 (MLD) | — | 48.7 / 110 ms |
| Matrix `10×10` (bike / car) | 5.68 / 5.22 ms (`direct`/`car`; `safer` 16.8 ms) | **2.40** / **3.51 ms** (CH); 27.3 / 15.4 (MLD) | — | 295 / 122 ms |
| 20-min isochrone (bike / car, 3 bands) | 75.7 / **41.2 ms** | — | 299–306 ms / — | **23.4–24.7** / 159 ms |
| Build time / warm RSS (6 CPUs) | **14.0–35.1 s** / **837–1,127 MiB** | 59–314 s / 1.0–1.25 GiB | 80–263 s / 3.2–3.7 GiB | 34.5 s / 6.10 GiB |

The built-in bike and car route timings use slim responses (encoded polyline and directions). The `no-highways` row requires a fourth turn table, which adds 88.8 MB and 1.27 s to the three-table build. Bike exposure percentages cover the 22 pairs within 300 km. See [the container benchmark](docs/BENCHMARKS.md#2-multi-engine-container-benchmark-missouri-2026-12-27-v360361) for response formats, profile differences, and memory measurements by workload.

### Cold-disk (`--drop-caches`) and continental scale

On native Linux `ext4` with OS page caches explicitly dropped (`python3 bench/cold.py --drop-caches`, 6 cross-state Missouri trips `>=150 km`): `SWTTCH03` cut full-cold `bike/safer` from `605.1 ms` (`SWTTCH02`) to **`76.9 ms`** (`7.9×`) and hot-prefix-warmed (`sidewinder pin --warm --no-lock --once`, `121.4 MB` `.tt` hot in `0.119 s`) from `540.4 ms` to **`19.8 ms`** (`27.3×`); `bike/direct` ran `14.7 → 10.3 → 4.6 ms` and `car/fastest` `10.9 → 4.5 → 1.2 ms` (cold → hot-warmed → warm).

On a 16-thread Linux NVMe host (64 GB RAM, `54 GiB` memory limit, `0 B` swap):
- **North America** (`106.2M` junctions, `21.6 GB` `SWMAP005`, `2.84 GB` `--no-down` `.hier`): 12 scalar CCH weights build in `91.7 s`; all 3 `SWTTCH02` sidecars (`19.97 GB`) build in **`5m 29s`** (`31.6 GB` peak RSS); `3.6.0` `SWTTCH03` `safer-parametric` (`13.30 GB`, `4.19 GB` hot) builds in **`35m 19s`** at **`24.5 GiB`** peak RSS (`42m 04s` for the whole NA hierarchy + `SWTTCH03` + `car`/`direct` `SWTTCH02`), with `7,301 km` cross-continent climbs in `2.25 ms` (1-`d`) / `13.5 ms` (6-rung).
- **Europe** (`167.0M` junctions, `34.8 GB` `SWMAP005`): 12 scalar CCH weights build in `148.4 s`; all 3 `SWTTCH02` sidecars (`30.56 GB`) build in **`8m 57s`** (`48.8 GB` peak RSS); `3.6.0` `SWTTCH03` `safer-parametric` (`22.97 GB`, `8.74 GB` hot, replacing `~64 GB` of 6 static tables) builds in **`2h 08m`** at **`36.8 GiB`** peak RSS (`0 B` swap), cutting live `Berlin → Munich` (`645 km`) `bike/safer` **`18.5×`** (`2,561 → 138.5 ms`).
- **Public transit (RAPTOR):** Full-country Netherlands GTFS (`744k` trips, `75k` stops, `14.6M` stop times) compiles in `~7 s` into a `35.7 MB` `.swmap.transit` file, with 120 km RAPTOR queries taking `~15 ms` median (`~110 ms` HTTP including street access and egress).

### Where other engines win and trade-offs

- **OSRM CH / MLD** edge Sidewinder by `0.02–0.05 ms` on static `<15 km` fixed routes (`0.34–0.41 ms` vs. `0.39–0.43 ms`), and OSRM CH leads on square `N×N` many-to-many PHAST matrices (`2.40 / 3.51 ms` for `10×10` vs. `5.68 / 5.22 ms`).
- **Valhalla** has a smaller disk footprint (`502 MB` vs. `1,135 MB` with 6 scalars + 3 `.tt` sidecars on Missouri), faster coarse-grid bike isochrones (`23–25 ms` vs. `75.7 ms` barrier-aware; Sidewinder is `3.87×` faster on car isochrones), and built-in live traffic ingestion, commercial truck costing, and large time-distance matrices.
- **GraphHopper** offers a mature JVM ecosystem, penalty-based custom-model scripting (edging Sidewinder's uncached penalty-only custom bike on Medium trips: `28.9` vs. `42.2 ms`, though Sidewinder wins Short `1.55` vs. `3.37 ms`, Long `212` vs. `409 ms`, and uncached custom car `175` vs. `767 ms`; GraphHopper LM rejects `multiply_by > 1.0` boosts and runs uncapped single searches), and commercial VRP / fleet optimization tooling.
- **Sidewinder's deliberate non-goals and trade-offs:** Sidewinder does not model live traffic, commercial truck restrictions (weight/height/hazmat), or fleet VRP dispatch. Opting into Turn-Table CCH adds per-profile disk space (`~88–229 MB` per profile on Missouri; `~4.7–23.0 GB` on continental graphs), though pairing `--no-down` recovers ~55% of `.hier` and pure-scalar `--tt-format 0` still routes Missouri `car/fastest` in `0.74–1.59 ms` and `walk/chill` in `0.71 ms`. Parametric `SWTTCH03` trades `+0.08 ms` on short `bike/safer` routes (`0.55` vs. `0.47 ms` slim) and `~1.34×–1.37×` on `1×20` matrices/20-stop detours vs. scalar `SWTTCH02` (matching its `+37%` parametric hot-core density; `10×10` `bike/safer` now runs in `4.40 ms` via RPHAST + exact detour-cap skip) for its `51×–65×` cross-state/continuous-detour win.

Full tables, methodology, and one-command local reproduction scripts are in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) and [`bench/README.md`](bench/README.md). For the full optimization history—preliminary vs. continental benchmarks, evaluated dead ends and reverts, and remaining coverage gaps—see [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md).

## Quick start

### Install and run the 15-second local demo

Install with Homebrew (macOS and Linux):

```sh
brew install sidewindermaps/tap/sidewinder
sidewinder demo
```

`sidewinder demo` compiles the bundled Tower Grove Park OpenStreetMap extract in under a second into a local cache, starts the HTTP `/v1` API on `http://127.0.0.1:8780/`, and opens an embedded zero-credential viewer (route, compare, Pareto trade-offs, GPX audit and repair, and an API inspector). Pass `--no-open` in headless environments or `--port <PORT>` to change the port.

Other install options:

- **Prebuilt release tarballs**: download `sidewinder-v<version>-<target>.tar.gz` (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`) and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/sidewindermaps/sidewinder/releases).
- **From source with Cargo**:

```sh
cargo install --git https://github.com/sidewindermaps/sidewinder sidewinder
```

### Build and explore any region

Download any Geofabrik extract by slug or HTTPS URL, compile the graph, areas, contraction hierarchy, and OSM places, and launch the local viewer:

```sh
sidewinder build-region missouri --out ./maps
sidewinder serve ./maps/missouri.swmap --place-list ./maps/missouri.places.geojson --explore
```

Pass `--dem` to download Copernicus GLO-30 elevation tiles and include climbs and grades. Supported slugs include US states (`missouri`, `rhode-island`, `california`), countries (`netherlands`, `monaco`, `japan`), Geofabrik paths (`europe/germany/berlin`), and direct HTTPS `.osm.pbf` URLs.

From a source checkout, [`examples/quickstart.sh`](examples/quickstart.sh) also runs a scripted CLI and HTTP smoke check on the bundled extract:

```sh
./examples/quickstart.sh
```

<details>
<summary>Build step by step, add Copernicus elevation, and keep the server running</summary>

### Build the binary

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
sidewinder --version
```

### Fetch elevation (optional)

`fetch-dem` downloads missing 1° [Copernicus DEM](https://registry.opendata.aws/copernicus-dem/) GeoTIFF tiles over HTTPS and skips existing files. Omit `--dem data/dem` below for a flat graph.

```sh
sidewinder fetch-dem --pbf tests/fixtures/tower-grove.osm.pbf --out data/dem
```

You can also pass `--bbox -90.35,38.55,-90.15,38.72` or `--graph maps/region.swmap`.

### Build the graph and sidecars

```sh
mkdir -p maps
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --dem data/dem --region demo --out maps/region.swmap
sidewinder areas --graph maps/region.swmap --pbf tests/fixtures/tower-grove.osm.pbf
sidewinder hierarchy --graph maps/region.swmap --customize safer,direct,explore,walk-chill,walk-direct,car
sidewinder extract-places --pbf tests/fixtures/tower-grove.osm.pbf --region demo --out maps/places.geojson
```

### Route on the CLI

Coordinates are `[lng, lat]` (longitude first):

```sh
sidewinder route --graph maps/region.swmap --mode bike --profile safer \
  --from -90.2432,38.6036 --to -90.2600,38.6080
```

```text
1.88 km, 7 min, up 14 m, down 15 m; 668 directions settled in 1.2ms ...
      16 m  [  0] Continue
      79 m  [ -2] Turn left
      96 m  [  2] Turn right onto South East Drive
```

### Serve the HTTP API

The optional [GeoJSON places file](docs/API.md#a-places-file-serve---place-list) supplies route stops and landmarks. Place search is a separate hosted service. The local file treats all hours as unknown. With `passPlaces.openAt`, the default `openFilter: "openOrUnknown"` allows these places and `openFilter: "open"` excludes them.

```sh
sidewinder serve --graph maps/region.swmap --place-list maps/places.geojson --port 8780
```

```sh
curl -s http://127.0.0.1:8780/v1/route \
  -H 'Content-Type: application/json' \
  -d '{
    "waypoints": [[-90.2432, 38.6036], [-90.2600, 38.6080]],
    "mode": "bike",
    "profile": "safer",
    "cues": ["ordinal", "landmark"]
  }' | jq '{distance, duration, ascent, infra, crossings: .crossings[:1], steps: .steps[:2]}'
```

<details>
<summary>Example JSON response</summary>

```json
{
  "distance": 1883,
  "duration": 417,
  "ascent": 14,
  "infra": [
    [6, 28, "path", "Tower Grove Park Path"]
  ],
  "crossings": [
    {
      "index": 12,
      "coord": [-90.24321, 38.60612],
      "street": "Arsenal Street",
      "class": "secondary",
      "kind": "cross",
      "light": true,
      "lanes": 4,
      "maxspeed": 56
    }
  ],
  "steps": [
    {
      "from": 0,
      "to": 2,
      "maneuver": "continue",
      "street": "",
      "roadClass": "residential",
      "traffic": "quiet",
      "distance": 16,
      "duration": 4,
      "text": "Continue"
    },
    {
      "from": 2,
      "to": 6,
      "maneuver": "left",
      "street": "",
      "roadClass": "residential",
      "traffic": "quiet",
      "distance": 79,
      "duration": 18,
      "ordinal": { "n": 1, "counts": "streets" },
      "text": "Take the next left"
    }
  ]
}
```

</details>

To inspect routes, bike infrastructure, and crossings in the [MapLibre viewer](examples/maplibre.html), run `python3 -m http.server 8080 --bind 127.0.0.1` from the repo root and open `http://127.0.0.1:8080/examples/maplibre.html`.

</details>

To call the planner directly from Rust, see [`crates/core/examples/basic_route.rs`](crates/core/examples/basic_route.rs).

## Self-hosting

Download any regional `.osm.pbf` extract from [Geofabrik](https://download.geofabrik.de/) and run [`scripts/build-region.sh`](scripts/build-region.sh). Pass `--no-dem` to skip elevation or `--gtfs feed.zip` to include transit.

### Graph formats and multiple regions

`build` writes `SWMAP004` by default. Pass `build --format 5` (or run `sidewinder upgrade`) for `SWMAP005`, which separates hot search arrays from cold names and metadata. Add `--turn-tables safer-parametric,direct,car --tt-format 3` (or `--turn-tables safer,direct,car --tt-format 2` for static tables) to `sidewinder hierarchy` to build Turn-Table CCH sidecars. Keep all [companion files](docs/FILES.md) next to their `.swmap`. To serve multiple regions in one process, repeat `--graph` and assign region boundaries at build time with `--region <name> --area <poly.geojson>`.

### Adding GTFS transit

Pass a local GTFS archive or a [feed ledger](tests/fixtures/transit/feeds.json), then start the server with `--transit`:

```sh
sidewinder transit build --gtfs feed.zip --graph maps/region.swmap
sidewinder serve --graph maps/region.swmap --transit --port 8780
```

### Authentication

Without key flags, the server accepts unauthenticated requests and logs a startup warning. Set `SIDEWINDER_API_KEYS="key1,key2"` for static `Authorization: Bearer <key>` auth. For per-client plans, rate limits, and browser CORS origins, manage a hashed key store with `sidewinder clients` and start the server with `--clients clients.json` (hot-reloaded every 5 s; see [`docs/API.md`](docs/API.md)).

### Docker and systemd

`docker compose up --build` builds the bundled fixture and publishes port `8780`. See [`Dockerfile`](Dockerfile), [`docker-compose.yml`](docker-compose.yml), and [`contrib/sidewinder.service`](contrib/sidewinder.service) for container and systemd setups.

## Development

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the build pipeline and search algorithms, [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md) for performance engineering history and evaluated approaches, [`docs/API.md`](docs/API.md) for the HTTP interface, and [`docs/FILES.md`](docs/FILES.md) for binary container formats.

| Crate | Responsibility |
|---|---|
| [`sidewinder-osm`](crates/osm/) | Parallel PBF reader (`pread` + `zlib-rs`), node index, exact `i128` multipolygon assembler |
| [`sidewinder-build`](crates/build/) | OSM tag parser, country rules, Copernicus DEM filter, walk/Explore areas, Hilbert graph writer |
| [`sidewinder-core`](crates/core/) | `.swmap` v4/v5 format, profiles, turn-expanded A\*, CCH & Turn-Table CCH, snapping, turn instructions |
| [`sidewinder-transit`](crates/transit/) | GTFS import, `.swmap.transit` format, street-to-stop linker, RAPTOR search |
| [`sidewinder-server`](crates/server/) | Axum HTTP `/v1` API, key/rate admission, `PlaceList` GeoJSON source, background customizer |
| [`sidewinder`](crates/cli/) | CLI binary and optional `sidewinder-tools` diagnostics (`--features tools`) |

```sh
cargo fmt --all --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
# Optional diagnostics binary and tests:
cargo test --locked --release -p sidewinder --features tools
```

The [routing guard](crates/cli/tests/guard.rs) checks fixed trips across built-in bike and walk profiles plus six custom profiles against [`guard/baseline.json`](guard/baseline.json). For intentional routing changes, update the baseline with `SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard` and bump `version` in `Cargo.toml` so downstream route caches invalidate.

See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`SECURITY.md`](SECURITY.md).

## License

Copyright (c) 2026 Sidewinder Maps LLC.

Businesses can self-host Sidewinder under [AGPL-3.0-only](LICENSE), including for paid services. If you modify the engine and serve it over a network, offer its corresponding source to everyone interacting with it remotely. See [`LICENSE-COMMERCIAL.md`](LICENSE-COMMERCIAL.md) for proprietary embedding or private hosted modifications.

We commit to keeping the complete routing and transit engine available under an OSI-approved open source license and developing it here in public, including performance work, with routing changes documented in [`CHANGELOG.md`](CHANGELOG.md). Hosted subscriptions and commercial licenses fund that work; the hosted Places index, geocoder, and vector tiles are separate products.

The standalone viewer and quickstart scripts in [`examples/`](examples/) are licensed under [MIT](examples/LICENSE). Engine crates and their Rust examples remain under AGPL-3.0-only. Initial OSM bike/foot tag rules and turn-instruction conventions were adapted from GraphHopper (Apache-2.0) and car access/turn-penalty rules from OSRM (BSD-2-Clause); third-party code and data keep their [own terms](NOTICE). The Sidewinder name and logo are trademarks of Sidewinder Maps LLC; the open-source license covers the code, not the brand.
