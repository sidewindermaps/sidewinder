# Sidewinder

Sidewinder is a single-binary Rust routing engine for biking, walking, public transit, and driving on OpenStreetMap, Copernicus elevation, and GTFS. It compiles any `.osm.pbf` extract into a Hilbert-ordered, memory-mapped `.swmap` graph, routes from the command line, and serves an HTTP `/v1` API with no external runtime dependencies.

We started Sidewinder for [Streeter](https://streeter.city), our city cycling and walking app. We needed direction-aware bike infrastructure, crossing and traffic-signal pricing, side-of-street walking, and per-request preference tuning at contraction-hierarchy speed, without long build times or multi-gigabyte memory footprints.

[Capabilities](#capabilities) · [Benchmarks](#benchmarks) · [Performance log](docs/PERFORMANCE.md) · [Quick start](#quick-start) · [Self-hosting](#self-hosting) · [Development](#development) · [API docs](docs/API.md) · [Changelog](CHANGELOG.md)

Platform and toolchain: Linux and macOS (uses Unix `pread` and `mmap`), Rust 1.88+ (2024 edition). Windows is not currently supported.

## Hosted API

Running Sidewinder at continental scale means managing regional OSM builds, Copernicus elevation tiles, Turn-Table CCH sidecars, and daily GTFS refreshes across servers. If you'd rather not stand up and maintain that pipeline, we host the same engine worldwide at [sidewinder.city](https://sidewinder.city) in Virginia and France with geo-routing and automatic failover, alongside hosted place search, geocoding, and vector tiles. You can try the router live at [sidewinder.city/explore](https://sidewinder.city/explore) without an account, and there's a free tier for noncommercial projects and evaluation.

## Capabilities

### Street-level routing

For cycling, Sidewinder parses bike infrastructure separately for each direction of travel, distinguishing contraflow lanes, one-side tracks, painted vs. protected lanes, buffers, and surface quality ([`docs/TAGS.md`](docs/TAGS.md)). Climbs and grades come from Copernicus DEM tiles filtered with a 3×3 ground filter. The search prices busy roads and unsignalized crossings, and route responses return per-stretch `classes` (road class and design-based busyness), `infra` spans, and `crossings` entries with signal status, street name, road class, lane count, and speed limit.

On moderate and busy roads, the [walking search](crates/core/src/search/sides.rs) maintains two arrivals at each junction, one on each side of the street, even when OpenStreetMap maps the road and sidewalks as a single centerline. Mid-block side changes require a mapped crossing; returned geometry still follows the road centerline.

Driving supports `fastest`, `no-highways`, and `fewer-turns` with turn restrictions, highway exit signs, private and `access=destination` enclaves at trip ends only, and `avoidTolls` / `avoidFerries` modifiers. Drive times use posted open-road speeds without live traffic.

### Turn-Table CCH and per-request customization

Sidewinder computes one profile-independent nested-dissection hierarchy (`.hier`) per graph and shares it across modes. Built-in profiles compile into port-to-port [Turn-Table CCH](crates/core/src/hierarchy/turn_table/) sidecars (`.tt`) so exact turn-aware queries search the junction hierarchy directly. Format 2 (`SWTTCH02`, opt-in via `--tt-format 2`) groups hot top-separator junctions contiguously with embedded turn tables to cut cold page faults and runs on `--no-down` hierarchies. Multi-edge via-way turn restrictions fall back to exact A\*.

Every request can adjust weights between `0.2` and `5.0` across 23 bike, 21 walk (including 6 street-character channels: `vibrant`, `indie`, `nightlife`, `food`, `culture`, and `waterfront`), and 11 car preferences, add up to 10 custom `.char` channels (`sidewinder character` / `SWCHAR01` sidecars with optional time-of-day `at` modulation), apply one-shot modifiers (`newRider`, `cargo`, `stepFree`, `avoidTolls`, `avoidFerries`), or pass `avoid` circles and polygons without rebuilding the graph. Ad-hoc profiles run exact A\* guided by CCH potentials with certified [lowering bounds](crates/core/src/cost/lowering.rs) and a symmetric physical-distance hierarchy (`.hier.dist`). With `--customize REGION=N` or `--customize-tt REGION=N`, the server caches `.w` or `.tt` sidecars asynchronously for recurring custom profiles, or on demand via [`POST /v1/profiles/prepare`](docs/API.md#post-v1profilesprepare).

### Public transit and HTTP `/v1` API

`sidewinder transit build` compiles GTFS archives into a memory-mapped `.swmap.transit` file linked to the street graph. [`POST /v1/transit`](docs/API.md#post-v1transit) uses the caller's actual bike or walk profile to find reachable stops, searches the timetable with [RAPTOR](crates/transit/) (applying agency bike rules and `stepFree` filters), and routes the final street leg.

Full request and response schemas are in [`docs/API.md`](docs/API.md) and [`docs/openapi.yaml`](docs/openapi.yaml):

| Endpoint | What it does |
|---|---|
| `POST /v1/route` | Bike, walk, or car directions with steps, elevation, busyness, bike infrastructure, crossings, `summary` (including `summary.character` highlights), native `alternatives`, `budget` optimization, `at` time-of-day modulation, pass-by stops, `passPlaces` (with `openAt`), and ordinal or `--place-list` landmark turn cues |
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

### Sidewinder `3.4.0` on Missouri (`SWMAP005` + `SWTTCH02` + `--no-down`)

Measured with `python3 bench/perf.py` on `3.4.0` (`32cf12c`, Apple M5 10-core, 24 GiB RAM, macOS `arm64`) from Geofabrik `missouri-latest.osm.pbf` (`198.78 MB`, `2.07M` junctions, `2.65M` stretches, no DEM) over persistent loopback HTTP/1.1 (`bench/trips-missouri.json`, warm p50 of 5 passes after 1 warmup pass):

- **Full stack build:** **`16.9 s`** total (`build` `2.54 s` / `439 MiB`, `areas` `2.99 s` / `659 MiB`, `hierarchy` + 5 scalar CCH + `SWDIST01` + 3 `SWTTCH02` `.tt` in `11.36 s` / **`911 MiB`** peak RSS).
- **Footprint & serving:** `1,002 MB` total on disk (`425 MB` `.swmap`, `13 MB` `.areas`, `53 MB` `--no-down` `.hier`, `14 MB` `.hier.dist`, `139 MB` 5 scalar weights, `359 MB` 3 `SWTTCH02` `.tt`); server ready in **`0.11 s`**, warm serving RSS **`547 MiB`**.

| Workload | Short (`<15 km`) | Medium (`15–150 km`) | Long (`>=150 km`) |
|---|---:|---:|---:|
| Car `fastest` (`SWTTCH02`, slim / default) | **0.36** / 0.39 ms | **0.56** / 0.62 ms | **0.95** / 1.07 ms |
| Bike `direct` (`SWTTCH02`, slim / default) | **0.50** / 0.51 ms | **1.00** / 1.17 ms | **2.47** / 4.10 ms |
| Bike `safer` (`SWTTCH02`, slim / default) | **0.48** / 0.51 ms | **0.99** / 1.21 ms | 487 ms *(detour cap)* |
| Walk `chill` (`sides: true`, `<=6 km`) | **5.27 ms** | — | — |
| Custom bike (`safer` + 3 prefs + `newRider`) | **3.50 ms** | 116 ms | 924 ms |
| Custom car (`fastest` + `motorways=0.25` + `avoidTolls`) | **1.29 ms** | 32.4 ms | 174 ms |

| `3.4.0` Endpoint Workload (St. Louis urban cluster, warm HTTP p50) | Latency |
|---|---:|
| `POST /v1/compare` (`bike/direct` vs. `bike/safer`) | **0.82 ms** |
| `POST /v1/matrix` `1×20` (`car/fastest` / `bike/safer` / `bike/direct`) | **1.67 / 2.33 / 2.47 ms** |
| `POST /v1/matrix` `10×10` (`car/fastest` / `bike/direct` / `bike/safer`) | **4.36 / 5.29 / 11.78 ms** |
| `POST /v1/annotate` (`plain` / `audit` / `audit + repair`) | **3.23 / 3.20 / 4.35 ms** |
| `POST /v1/route` native alternatives (`bike/safer`, `count: 2`) | **17.8 ms** |
| `POST /v1/tradeoffs` (`bike`, `optimize: "comfort"`, up to 5 options) | **47.9 ms** |
| `POST /v1/isochrone` 5/10/20 min (`car` from/to; `bike/safer` from/to) | **38.9 / 42.6 ms**; **72.0 / 97.1 ms** |

Slim responses return `polyline` + turn `steps` (matching OSRM and GraphHopper); default responses add GeoJSON geometry, street busyness `classes`, bike `infra`, named `crossings`, and `summary`. Long cross-state `bike/safer` queries trigger the 2× detour-cap retry ladder on non-`.tt` rungs.

### Cross-engine baseline (Missouri, 6-CPU Linux `arm64` containers, `2026-12-14`)

Measured in native `linux/arm64` containers over persistent loopback HTTP/1.1 on the same Geofabrik `missouri-latest.osm.pbf` (`190 MB`, `2.07M` junctions, no DEM, median of 5 timed passes after warmup), comparing Sidewinder `3.1.2` (`SWMAP005` + `SWTTCH01`, slim responses), OSRM `v26.11.0` CH, GraphHopper `11.1` (CH fixed / LM flexible), and Valhalla `3.9.1`. Competitor containers were not re-run for `3.4.0`; `3.3.0`/`3.4.0` further cut `.tt` build time (`3–4×`), cold 200 km latency (`3.3–3.7×` via `SWTTCH02`), and warm 200 km engine latency (`1.4×`).

| Workload | Sidewinder `3.1.2` | OSRM CH | GraphHopper | Valhalla |
|---|---:|---:|---:|---:|
| Car, 5 km / 467 km | **0.39** / **1.55 ms** | 0.44 / 2.24 ms | 1.19 / 3.39 ms (CH) | 5.88 / 17.1 ms |
| Bike direct, 8 km / 508 km | 0.71 / **3.29 ms** | **0.62** / 5.75 ms | 1.43 / 6.19 ms (CH) | 10.8 / 424 ms |
| Bike safer, 8.5 km | **0.72 ms** | — | — | 10.4 ms |
| Custom bike, 8 km / 508 km | **1.84** / **146 ms** | — | 7.86 / 403 ms (LM) | 11.0 ms / — |
| Walk, 2.5 km | **0.39 ms** | — | 1.78 ms (LM) | 3.83 ms |
| Bike matrix, 1×20 | **2.36–2.71 ms** | 3.36 ms | — | 27.6 ms |
| 20-min bike isochrone (3 bands) | 48–54 ms | — | 232 ms (LM) | **21.7 ms** |
| Build time / warm RSS (6 CPUs) | **21.7–37.9 s** / **721–905 MiB** | 283–381 s / 1.0–1.2 GiB | 97–338 s / 2.6–3.0 GiB | 61.5 s / 4.55 GiB |

### Cold-disk `SWTTCH02` and continental scale

Opt-in `SWTTCH02` (`--tt-format 2`) packs hot top-separator junctions contiguously at the front of `.tt` and pairs with `--no-down`. On Missouri `SWMAP005` (`200 km`, 15 trips/profile, zero pages pinned for cold runs): cold `bike/direct` dropped from `65.04 ms` (`SWTTCH01`) to **`19.77 ms`** (`3.29×`) and cold `car/fastest` from `67.68 ms` to **`18.51 ms`** (`3.66×`), while warm engine latency improved from `0.75 → 0.52 ms` (`direct`) and `0.42 → 0.30 ms` (`car`).

On a 16-thread Linux NVMe host (64 GB RAM, `54 GiB` memory limit, `0 B` swap):
- **North America** (`106.2M` junctions, `21.6 GB` `SWMAP005`): 12 scalar CCH weights build in `91.7 s`; all 3 `SWTTCH02` sidecars (`safer`, `car`, `direct`, `19.97 GB` total, `4.28 GB` hot prefix) build in **`5m 29s`** at **`31.6 GB`** peak RSS (`3.26×` faster than `SWTTCH01`).
- **Europe** (`166.9M` junctions, `34.8 GB` `SWMAP005`): 12 scalar CCH weights build in `148.4 s`; all 3 `SWTTCH02` sidecars (`30.56 GB` total, `6.85 GB` hot prefix) build in **`8m 57s`** at **`48.8 GB`** peak RSS (`4.19×` faster and `2.0×` lower peak RSS than `3.2.0`).
- **Public transit (RAPTOR):** Full-country Netherlands GTFS (`744k` trips, `75k` stops, `14.6M` stop times) compiles in `~7 s` into a `35.7 MB` `.swmap.transit` file, with 120 km RAPTOR queries taking `~15 ms` median (`~110 ms` HTTP including street access and egress).

### Where other engines win and trade-offs

- **OSRM CH** is faster on static short-distance queries (`~0.1–0.2 ms` engine / `0.62 ms` HTTP on 8 km bike `direct`) and very large square `N×N` many-to-many PHAST matrices.
- **Valhalla** has a smaller disk footprint (`502 MB` vs. `1,002 MB` with 3 `.tt` sidecars on Missouri), faster coarse-grid isochrones (`21.7 ms` vs. `48–72 ms` barrier-aware), and built-in live traffic ingestion, commercial truck costing, and large time-distance matrices.
- **GraphHopper** offers a mature JVM ecosystem, flexible custom-model scripting, and commercial VRP / fleet optimization tooling.
- **Sidewinder's deliberate non-goals and trade-offs:** Sidewinder does not model live traffic, commercial truck restrictions (weight/height/hazmat), or fleet VRP dispatch. Opting into Turn-Table CCH adds per-profile disk space (`~90–152 MB` per profile on Missouri; `~4.7–13.4 GB` on continental graphs), though pairing `SWTTCH02` with `--no-down` recovers ~55% of `.hier`; profiles without `.tt` route on CCH potentials.

Full tables, methodology, and one-command local reproduction scripts are in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) and [`bench/README.md`](bench/README.md). For the full optimization history—preliminary vs. continental benchmarks, evaluated dead ends and reverts, and current benchmark coverage gaps—see [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md).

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
sidewinder hierarchy --graph maps/region.swmap --customize safer,direct,explore,walk-direct,car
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

`build` writes `SWMAP004` by default. Pass `build --format 5` (or run `sidewinder upgrade`) for `SWMAP005`, which separates hot search arrays from cold names and metadata. Add `--turn-tables safer,direct,car` (and optionally `--tt-format 2`) to `sidewinder hierarchy` to build Turn-Table CCH sidecars. Keep all [companion files](docs/FILES.md) next to their `.swmap`. To serve multiple regions in one process, repeat `--graph` and assign region boundaries at build time with `--region <name> --area <poly.geojson>`.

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
