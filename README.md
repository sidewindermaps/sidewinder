# Sidewinder

A routing engine for getting around without a car: by bike, on foot, and by public transit, on OpenStreetMap.

It reads a region's OpenStreetMap extract (and, if you have them, elevation tiles and GTFS feeds) into a map file, then answers trips over HTTP: routes with turn-by-turn steps, the streets' classes and bike facilities, every busy crossing and whether it has a light; round trips, isochrones, matrices, lines snapped to streets, and transit journeys. Bike routes come in profiles (Safer, Direct, Explore, Scofflaw), walks too (Chill, Direct, Explore), and a client can make its own by turning a profile's preferences up or down.

One Rust binary, `sidewinder`, does all of it. A map is one file of flat arrays, memory-mapped: it loads instantly, and the server keeps in memory only the pages its trips touch. A state builds on a laptop in a few minutes.

## Quickstart: one region, from an extract to a route

You need Rust (stable, 2024 edition) and `curl`. The commands below use the small extract in `tests/fixtures/tower-grove.osm.pbf` (a park in St. Louis and the streets around it); swap in any `.osm.pbf`, for example a state or a country from [Geofabrik](https://download.geofabrik.de/).

**1. Build the command.**

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

**2. Build the map.** This reads the extract and writes `maps/region.byway`. (`.byway` is the map's file extension.)

```sh
mkdir -p maps
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --out maps/region.byway
```

**3. Add elevation (optional, but hills matter on a bike).** Ask the map which 1° squares it covers, fetch those [Copernicus DEM](https://registry.opendata.aws/copernicus-dem/) tiles from the public bucket, and build again with `--dem`:

```sh
sidewinder elevation-cells --graph maps/region.byway      # "38 -91 6833": lat, lon, junctions
mkdir -p dem
t=Copernicus_DSM_COG_10_N38_00_W091_00_DEM
curl -fo dem/$t.tif https://copernicus-dem-30m.s3.amazonaws.com/$t/$t.tif
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --dem dem --out maps/region.byway
sidewinder elevation-holes --graph maps/region.byway       # fails if streets were left without heights
```

The tile name is `Copernicus_DSM_COG_10_<N|S><lat:2>_00_<E|W><lon:3>_00_DEM` for the square's south-west corner. The 90 m tiles (`copernicus-dem-90m`, `COG_30`) cover open country more cheaply. The elevation data needs its credit shown; the API's answers carry it in `attribution`.

**4. Work out what sits beside the map.** Each writes a file next to it (see [docs/FILES.md](docs/FILES.md)):

```sh
sidewinder areas --graph maps/region.byway --pbf tests/fixtures/tower-grove.osm.pbf   # parks, busy corridors, vibrant blocks: walks and Explore
sidewinder landmarks --graph maps/region.byway                                           # long trips' estimates, and private streets at a trip's ends
sidewinder hierarchy --graph maps/region.byway --customize safer,direct,explore,walk-direct   # long trips, fast
```

`areas` comes before `landmarks`, since Explore's costs read the areas. On a small region the hierarchy and landmarks take seconds; on a large one they're what makes a 500 km ride answer in seconds rather than give up.

**5. Ask for a route on the command line.**

```sh
sidewinder route --graph maps/region.byway --mode bike --profile safer --from=-90.2432,38.6036 --to=-90.2600,38.6080
```

```
1.17 mi, 7 min, up 14 m, down 15 m; 668 directions settled in 1.9ms ...
      16 m  [  0] Continue
      79 m  [ -2] Turn left
      96 m  [  2] Turn right onto South East Drive
...
```

**6. Serve the API.**

```sh
sidewinder serve --graph maps/region.byway --port 8780 &
curl -s localhost:8780/v1/route -H 'Content-Type: application/json' \
  -d '{"waypoints": [[-90.2432, 38.6036], [-90.2600, 38.6080]], "mode": "bike", "profile": "safer"}'
curl -s localhost:8780/v1/health
```

The answer is a GeoJSON line with its `distance`, `duration`, `ascent`, `steps`, `classes`, `infra`, `crossings`, `profile`, `meta` and `attribution`. Every endpoint is in [docs/API.md](docs/API.md).

Without keys the server answers anyone, and says so loudly when it starts. To require keys, set `SIDEWINDER_API_KEYS` (comma-separated) and send `Authorization: Bearer <key>`; for keys with their own limits (a rate, a daily quota, a concurrency cap), see `sidewinder clients --help` and `serve --clients`. Several regions: repeat `--graph`, one map per region.

**7. Transit (optional).** List your feeds in a ledger (the format is in [`tests/fixtures/transit/feeds.json`](tests/fixtures/transit/feeds.json): an id, a region, the licence and credit, the bike rules), put each feed at `<feed dir>/<id>/gtfs.zip`, then:

```sh
sidewinder transit build --feeds feeds.json --feed-dir feeds --region region --graph maps/region.byway
sidewinder serve --graph maps/region.byway --transit
```

That writes `maps/region.byway.transit`, and `POST /v1/transit` plans trips on it. A timetable covers the days around its build: rebuild it as the feeds change.

## What's here

| Where | What |
|---|---|
| `crates/osm` | `sidewinder-osm`: reading extracts (a parallel PBF reader, a node index, multipolygon assembly) |
| `crates/core` | `sidewinder-core`: the map's format, the profiles and their costs, the searches, the long-trip hierarchy, snapping, turn instructions |
| `crates/build` | `sidewinder-build`: OpenStreetMap and elevation into a map; walks' map areas; country rules |
| `crates/transit` | `sidewinder-transit`: GTFS into a timetable; the RAPTOR search |
| `crates/server` | `sidewinder-server`: the HTTP API, with extension points for more endpoints, admission and places |
| `crates/cli` | `sidewinder`: the command (and `sidewinder-tools`, diagnostics) |
| `tests/fixtures` | OpenStreetMap and GTFS test data |
| `guard/` | The routing guard: fixed trips on the fixture, and their recorded answers |
| `docs/` | [API.md](docs/API.md), [ARCHITECTURE.md](docs/ARCHITECTURE.md), TAGS.md (every tag read), [FILES.md](docs/FILES.md) |

## Checks

```sh
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
cargo test --release
```

The tests include the guard (`crates/cli/tests/guard.rs`): a few dozen trips on the fixture in every built-in profile, compared with the answers in `guard/baseline.json`. A change that alters a route fails it. If the change is meant, record the new answers with `SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard` and bump the version in `Cargo.toml`: clients cache answers by the version and the map's build time, so a route that changes without a new version would go on being served from caches.

## Licence

Not chosen yet. See [NOTICE](NOTICE) for the third-party code and data this carries, and their terms.
