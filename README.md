# Sidewinder

Sidewinder is a single-binary Rust routing engine for biking, walking, public transit, and driving on OpenStreetMap, Copernicus elevation, and GTFS. It compiles any `.osm.pbf` extract into a Hilbert-ordered, memory-mapped `.swmap` graph, routes from the command line, and serves an HTTP `/v1` API with no external runtime dependencies.

We started Sidewinder for [Streeter](https://streeter.city), our city cycling and walking app. We needed direction-aware bike infrastructure, crossing and traffic-signal pricing, side-of-street walking, and per-request preference tuning at contraction-hierarchy speed, without long build times or multi-gigabyte memory footprints.

[Capabilities](#capabilities) · [Benchmarks](#benchmarks) · [Quick start](#quick-start) · [Self-hosting](#self-hosting) · [Development](#development) · [API docs](docs/API.md) · [Changelog](CHANGELOG.md)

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

Every request can adjust weights between `0.2` and `5.0` across 18 bike, 16 walk, and 11 car preferences, apply one-shot modifiers (`newRider`, `cargo`, `stepFree`, `avoidTolls`, `avoidFerries`), or pass `avoid` circles without rebuilding the graph. Ad-hoc profiles run exact A\* guided by CCH potentials with certified [lowering bounds](crates/core/src/cost/lowering.rs) and a symmetric physical-distance hierarchy (`.hier.dist`). With `--customize REGION=N` or `--customize-tt REGION=N`, the server caches `.w` or `.tt` sidecars asynchronously for recurring custom profiles, or on demand via [`POST /v1/profiles/prepare`](docs/API.md#post-v1profilesprepare).

### Public transit and HTTP `/v1` API

`sidewinder transit build` compiles GTFS archives into a memory-mapped `.swmap.transit` file linked to the street graph. [`POST /v1/transit`](docs/API.md#post-v1transit) uses the caller's actual bike or walk profile to find reachable stops, searches the timetable with [RAPTOR](crates/transit/) (applying agency bike rules and `stepFree` filters), and routes the final street leg.

Full request and response schemas are in [`docs/API.md`](docs/API.md) and [`docs/openapi.yaml`](docs/openapi.yaml):

| Endpoint | What it does |
|---|---|
| `POST /v1/route` | Bike, walk, or car directions with steps, elevation, busyness, bike infrastructure, crossings, pass-by stops, `passPlaces`, and ordinal or `--place-list` landmark turn cues |
| `POST /v1/detours` | Extra time and distance for up to 200 candidate stops using shared forward and backward `.tt` searches |
| `POST /v1/matrix` | One-to-many travel times and distances, RPHAST-accelerated when `.tt` is loaded |
| `POST /v1/isochrone` | Multi-band reachable-area polygons with water, rail yards, and pathless parks cut out |
| `POST /v1/loop`, `/v1/sketch`, `/v1/annotate` | Round-trip generation, hand-drawn route fitting, and GPS track matching returning `infra` and `crossings` |
| `POST /v1/transit`, `/v1/journey` | Scheduled transit trips and docked bike-share journeys (standalone or combined with transit), plus `/v1/transit/board`, `/v1/transit/last-departure`, and `/v1/transit/sources` |
| `POST /v1/snap`, `/v1/profiles/prepare` | Nearest usable street within a radius; profile status and background customization queueing |
| `GET /v1/coverage`, `/v1/health` | Point or region coverage checks and loaded graph/timetable metadata |

## Benchmarks

### Query latency (Missouri, 6-CPU Linux `arm64`, warm HTTP p50)

Measured in native `linux/arm64` containers over persistent loopback HTTP/1.1 on the same Geofabrik `missouri-latest.osm.pbf` (190 MB, 2.07M junctions, no elevation, median of 5 timed passes after warmup), comparing Sidewinder 3.1.2 (current release 3.3.0), OSRM v26.11 CH, GraphHopper 11.1 (CH for fixed profiles, LM for flexible), and Valhalla 3.9.1. Sidewinder numbers are slim responses (`polyline` + turn `steps`, matching OSRM and GraphHopper).

| Workload | Sidewinder | OSRM CH | GraphHopper | Valhalla |
|---|---:|---:|---:|---:|
| Car, 5 km | **0.39 ms** | 0.44 ms | 1.19 ms (CH) | 5.88 ms |
| Car, 467 km | **1.55 ms** | 2.24 ms | 3.39 ms (CH) | 17.1 ms |
| Bike direct, 8 km | 0.71 ms | **0.62 ms** | 1.43 ms (CH) | 10.8 ms |
| Bike direct, 508 km | **3.29 ms** | 5.75 ms | 6.19 ms (CH) | 424 ms |
| Bike safer, 8.5 km | **0.72 ms** | — | — | 10.4 ms |
| Custom bike, 8 km | **1.84 ms** | — | 7.86 ms (LM) | 11.0 ms |
| Custom bike, 508 km | **146 ms** | — | 403 ms (LM) | — |
| Walk, 2.5 km | **0.39 ms** | — | 1.78 ms (LM) | 3.83 ms |
| Bike matrix, 1×20 | **2.36–2.71 ms** | 3.36 ms | — | 27.6 ms |
| 20-min bike isochrone | 48–54 ms | — | 232 ms (LM) | **21.7 ms** |

Default Sidewinder responses (GeoJSON, street busyness classes, bike infrastructure, and named crossings) add 0.01–2.3 ms (for example, 1.75 ms on 467 km car and 5.63 ms on 508 km bike direct). Full intermediate distances and OSRM MLD numbers are in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

### Build time and memory (Missouri, 6 CPUs)

| Engine | Profiles | Build time | Warm RSS |
|---|---|---:|---:|
| Sidewinder (standard) | All modes + 8 CCH | **21.7 s** | **721 MiB** |
| Sidewinder (+ 2 bike `.tt`) | All modes + 8 CCH + 2 `.tt` | 37.9 s | 905 MiB |
| Valhalla | All modes (dynamic) | 61.5 s | 4,661 MiB |
| OSRM MLD | 1 profile (bike / car) | 93.7 / 130 s | 1,244 / 1,251 MiB |
| OSRM CH | 1 profile (bike / car) | 283 / 381 s | 1,202 / 1,018 MiB |
| GraphHopper | Bike+foot / car (CH+LM) | 97.4 / 338 s | 3,032 / 2,661 MiB |

### Format 2 turn tables and streaming builds (`3.3.0`)

Opt-in `SWTTCH02` (`--tt-format 2`) packs top-separator junctions at the front of the file with embedded turn tables. On Missouri `SWMAP005` (15 trips per profile at 200 km, engine query plus route unpack, zero pages pinned for cold runs):

| Profile | Cold, format 1 | Cold, format 2 | Warm, format 1 | Warm, format 2 |
|---|---:|---:|---:|---:|
| Bike `direct` (200 km) | 65.04 ms | 19.77 ms | 0.75 ms | 0.52 ms |
| Car `fastest` (200 km) | 67.68 ms | 18.51 ms | 0.42 ms | 0.30 ms |

Across `direct`, `safer`, and `car` on Missouri, format 2 increases total `.tt` disk size from 308 MB to 367 MB, offset by 66 MB saved when pairing with `--no-down`.

The [streaming multifrontal customizer](crates/core/src/hierarchy/turn_table/customize/) spills intermediate state to unlinked temp files to bound RAM. On Missouri (10 threads), building `direct.tt` (format 1) takes 1.72 s at 526 MB peak RSS, down from 6.51 s and 1,274 MB. On an existing European hierarchy (166.8M junctions, 643M arcs), a format 2 `direct.tt` dry run took 4 min 11 s on 8 threads at 22.7 GiB peak RSS and 36.5 GB temporary spill disk.

### Continental and transit scale

North America (~20.5 GB `.osm.pbf`, ~105M junctions) builds in ~43 min at ~32 GB peak RSS on a 12-thread NVMe Linux host (64 GB RAM) into a ~20.1 GiB `SWMAP005` graph served memory-mapped. Full-country Netherlands GTFS (744k trips, 75k stops, 14.6M stop times) compiles in ~7 s into a 35.7 MB `.swmap.transit` file, with 120 km RAPTOR queries taking ~15 ms median (~110 ms HTTP including street access and egress).

### Trade-offs and reproduction

OSRM CH is faster on 8 km city bike `direct` (0.62 vs. 0.71 ms) and large `N×N` many-to-many matrices. Valhalla's coarser grid is faster for isochrones. Turn-Table CCH adds per-profile disk space (~76–152 MB per profile on Missouri); profiles without `.tt` route on CCH potentials. Sidewinder does not model live traffic or commercial truck/VRP dispatch. Full methodology and local comparison scripts are in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) and [`bench/README.md`](bench/README.md).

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

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the build pipeline and search algorithms, [`docs/API.md`](docs/API.md) for the HTTP interface, and [`docs/FILES.md`](docs/FILES.md) for binary container formats.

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

Businesses can self-host Sidewinder under [AGPL-3.0-only](LICENSE), including for paid services. If you modify the engine and serve it over a network, offer its corresponding source to everyone interacting with it remotely. See [`LICENSE-COMMERCIAL.md`](LICENSE-COMMERCIAL.md) for proprietary embedding or private hosted modifications.

We commit to keeping the complete routing and transit engine under AGPL-3.0-only and developing it here in public, including performance work, with routing changes documented in [`CHANGELOG.md`](CHANGELOG.md). Hosted subscriptions and commercial licenses fund that work; the hosted Places index, geocoder, and vector tiles are separate products.

The standalone viewer and quickstart scripts in [`examples/`](examples/) are licensed under [MIT](examples/LICENSE). Engine crates and their Rust examples remain under AGPL-3.0-only; third-party code and data keep their [own terms](NOTICE).
