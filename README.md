# Sidewinder

Sidewinder is a Rust routing engine for cycling, walking, public transit and
driving. One binary builds a memory-mapped graph from OpenStreetMap, plans
routes on the command line and serves an [HTTP API](docs/API.md).

Two bike routes through a neighborhood might differ only in where they
cross a four-lane road. We wanted the router to account for that choice.
Sidewinder's `safer` profile may take a rider an extra block to cross at a
light. The API reports each busy crossing along the route, including
whether a signal is mapped and, where available, the lane count and speed
limit.

[Quick start](#quick-start) · [Routing](#routing) · [Performance](#performance) · [Self-hosting](#self-hosting) · [API reference](docs/API.md) · [Changelog](CHANGELOG.md)

## Quick start

The [quick start script](examples/quickstart.sh) plans a bike ride through
Tower Grove Park in St. Louis using the included OpenStreetMap extract.
Run it from the repository root on Linux or macOS with Rust 1.88 or later.

```sh
./examples/quickstart.sh
```

The script builds the graph, requests the same ride on the command line
and over HTTP, then stops the server. It uses port 8780 by default.
The engine relies on Unix `pread` and `mmap`. Windows is currently unsupported.

<details>
<summary>Build the graph step by step, add elevation and leave the server running</summary>

### Build the engine

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
sidewinder --version
```

### Add elevation (optional)

`fetch-dem` downloads the [Copernicus DEM](https://registry.opendata.aws/copernicus-dem/)
tiles that cover the extract. It skips tiles you already have. For a flat
graph, skip this step and omit `--dem data/dem` from the next command.

```sh
sidewinder fetch-dem --pbf tests/fixtures/tower-grove.osm.pbf --out data/dem
```

You can also select tiles with `--bbox -90.35,38.55,-90.15,38.72` or
`--graph maps/region.swmap`.

### Build the graph

The `.swmap` file contains the street graph. The other commands add area
data for walking and cycling, build indexes for long trips and extract
landmarks for turn instructions.

```sh
mkdir -p maps
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --dem data/dem --region demo --out maps/region.swmap
sidewinder areas --graph maps/region.swmap --pbf tests/fixtures/tower-grove.osm.pbf
sidewinder hierarchy --graph maps/region.swmap --customize safer,direct,explore,walk-direct,car
sidewinder extract-places --pbf tests/fixtures/tower-grove.osm.pbf --region demo --out maps/places.geojson
```

### Plan a bike ride

Coordinates are in longitude, latitude order.

```sh
sidewinder route --graph maps/region.swmap --mode bike --profile safer \
  --from -90.2432,38.6036 --to -90.2600,38.6080
```

With elevation, the first few lines of output look like this.

```text
1.88 km, 7 min, up 14 m, down 15 m; 668 directions settled in 1.2ms ...
      16 m  [  0] Continue
      79 m  [ -2] Turn left
      96 m  [  2] Turn right onto South East Drive
```

### Serve the graph

```sh
sidewinder serve --graph maps/region.swmap --place-list maps/places.geojson --port 8780
```

In another terminal, request the same route with turn numbers and landmarks
enabled. This example uses `jq` to select a few fields.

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

The indexes in `steps`, `infra` and `crossings` refer to points on the same
route geometry. For example, `[6, 28, "path", "Tower Grove Park Path"]`
in `infra` tells a client which part of the line to draw as a bike path.

<details>
<summary>Example response fields</summary>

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

To view routes and crossings in the [MapLibre example](examples/maplibre.html),
run `python3 -m http.server 8080 --bind 127.0.0.1` from the repository root
and open [the local viewer](http://127.0.0.1:8080/examples/maplibre.html).
The browser needs an HTTP origin for requests to the routing server.

</details>

For Rust applications, [`basic_route.rs`](crates/core/examples/basic_route.rs)
shows how to load the graph and call the planner directly.

## Routing

### Streets and crossings

Sidewinder reads bike lanes and tracks separately for each direction of
travel. A protected track on one side of a street may serve one direction
or both. The [OpenStreetMap tag reference](docs/TAGS.md) covers contraflow
lanes, physical separation, surface quality and the defaults for missing tags.

OpenStreetMap often represents a road and both sidewalks with a single
line. On busier streets the [walking search](crates/core/src/search/sides.rs)
keeps two possible arrivals at a corner, one on each side. The shorter
approach may leave a pedestrian across the road from the next turn.
Between junctions, the search can change sides only at a mapped crossing.
The geometry returned to the client still follows the road centerline.

### Public transit

The street router finds the stops a passenger can reach using their walking
or cycling profile. [RAPTOR](crates/transit/) searches the GTFS timetable,
and the street router handles the trip from the last stop to the destination.

If the planner needs to search farther for a connection, it resumes the
street search. In 3.2.2 we measured how much work this saved on the park
extract. Widening the search from 5 to 20 minutes in three stages settled
18–23% fewer states across four walking configurations than restarting at
each stage. The routes were identical.

### Custom profiles and turn costs

A rider can change the cost of hills or busy crossings on each request.
The street graph stays the same. Sidewinder uses a customizable contraction
hierarchy (CCH) to estimate the remaining cost for A\*. If a preference
makes some streets cheaper, the engine [adjusts the lower bound](crates/core/src/cost/lowering.rs)
so the search can still use the index.

For frequently used profiles, adding `--turn-tables safer,direct` to
`sidewinder hierarchy` builds a [turn table](crates/core/src/hierarchy/turn_table/)
for each profile in a separate `.tt` file. Each shortcut records how a path
leaves the first junction and enters the last. The engine can then compute
turn costs where shortcuts meet and search the junction hierarchy directly.
If a turn restriction spanning several streets rules out the result, the
engine falls back to A\*.

Since 3.2.1 the server can build turn tables for eligible custom profiles
in the background. With `--customize-tt REGION=N`, the server caches up to
`N` tables for that region. Authorized clients can request one with
`"turnTable": true` on [`POST /v1/profiles/prepare`](docs/API.md#post-v1profilesprepare).
Walking profiles that track sidewalk sides still use the street search.

### Detours and travel times

[`/v1/detours`](docs/API.md#post-v1detours) estimates the extra time and
distance for each of up to 200 possible stops. The stops share a forward
search from the origin and a backward search from the destination. In
3.2.1 we added turn tables to both searches. On a 25 km Missouri bike
route using `safer` with a 15-minute detour limit, the request went from
220 ms to 8.7 ms. Results matched across all 640 stop evaluations in the
test suite.

The [API](docs/API.md) also supports travel time matrices, isochrones,
round trips and map matching.

## Performance

### Turn tables in 3.3.0

Long routes tend to visit the same junctions near the top of the hierarchy.
The [format 2 layout](crates/core/src/hierarchy/turn_table/v2.rs) groups
those junctions at the start of the file and stores each junction's turn
costs alongside it. This reduces the number of pages the router has to
read when the graph is cold.

We compared both formats on the same Missouri graph (`SWMAP005`), with
15 trips per profile in the 200 km distance group. These are engine query
times, including unpacking the route. The cold runs had no pages pinned.

| Profile | Cold, format 1 | Cold, format 2 | Warm, format 1 | Warm, format 2 |
|---|---:|---:|---:|---:|
| Bike, `direct` | 65.04 ms | 19.77 ms | 0.75 ms | 0.52 ms |
| Car | 67.68 ms | 18.51 ms | 0.42 ms | 0.30 ms |

Format 1 remains the default. To use format 2, add `--tt-format 2` to
the hierarchy build. The Missouri turn tables for `direct`, `safer` and
`car` grew from 308 MB to 367 MB in total. Format 2 also works with
`--no-down`, which saved 66 MB in the shared hierarchy on this graph.
Both formats agreed with A\* on 1,500 routes and another 100 drives
with an endpoint on a private road.

### Building a profile

The [streaming multifrontal builder](crates/core/src/hierarchy/turn_table/customize/)
introduced in 3.2.1 writes intermediate results to temporary files to
limit peak memory use. On Missouri with 10 threads, building the `direct`
turn table in format 1 went from 6.51 s to 1.72 s. Peak resident memory
fell from 1,274 MB to 526 MB.

On an existing European hierarchy with 166.8 million junctions, a 3.3.0
dry run for the same profile in format 2 took 4 min 11 s on eight threads.
It used 22.7 GiB of peak resident memory and 36.5 GB of temporary disk space.
That timing excludes building the graph and writing the final file.

### HTTP benchmarks

Our [comparison with OSRM, GraphHopper and Valhalla](docs/BENCHMARKS.md)
used Sidewinder 3.1.2. Each engine used the same Missouri extract without
elevation on a six-CPU Linux arm64 host. We ran one engine at a time over
a persistent loopback connection and took the median of each trip's five
timed requests after warmup.

| Route | Distance | Median HTTP time |
|---|---:|---:|
| Walk | 2.5 km | 0.41 ms |
| Bike, `safer` | 8.5 km | 0.72 ms |
| Bike, custom preferences | 8 km | 1.84 ms |
| Bike, `direct` | 124 km | 2.00 ms |
| Car | 467 km | 1.75 ms |

The built-in bike and car profiles used turn tables. For the 124 km bike
routes, returning an encoded polyline and directions without street classes,
bike infrastructure or crossings reduced the median from 2.00 ms to 1.46 ms.

The [benchmark scripts](bench/README.md) also measure build time, memory
use and route quality on your own extracts.

## Self-hosting

For a regional build, download an `.osm.pbf` extract from
[Geofabrik](https://download.geofabrik.de/) and run
[`scripts/build-region.sh`](scripts/build-region.sh). It automates the
steps above. Use `--no-dem` to skip elevation or `--gtfs feed.zip` to
include transit.

By default, `build` writes `SWMAP004`. Use `build --format 5` or
`sidewinder upgrade` for `SWMAP005`, which stores frequently accessed
routing data separately from names and other metadata. Keep the
[companion files](docs/FILES.md) beside each `.swmap`. To serve several
regions in one process, repeat `--graph` and assign each region its
boundary at build time with `--region <name> --area <poly.geojson>`.

### Adding transit to an existing graph

Stop the demo server before reusing port 8780. The timetable builder takes
a local GTFS archive or a [list of feeds](tests/fixtures/transit/feeds.json).

```sh
sidewinder transit build --gtfs feed.zip --graph maps/region.swmap
sidewinder serve --graph maps/region.swmap --transit --port 8780
```

### Authentication

By default, the server accepts requests without a key and logs a warning.
For a fixed set of keys, set `SIDEWINDER_API_KEYS="key1,key2"`. Clients
send `Authorization: Bearer <key>`.

For per-client rate limits and browser keys, use `sidewinder clients` to
manage a hashed key store. Start the server with `--clients clients.json`.
It reloads the file every five seconds. See the [API reference](docs/API.md)
for client plans and allowed origins.

### Docker and systemd

The [Compose example](docker-compose.yml) builds the park graph and
publishes port 8780 on all interfaces by default.

```sh
docker compose up --build
```

See the [Dockerfile](Dockerfile) and [systemd unit](contrib/sidewinder.service)
for deployment examples.

We run the engine worldwide at [sidewinder.city](https://sidewinder.city).
Place search, geocoding and vector tiles are separate hosted services.

## Development

The [architecture overview](docs/ARCHITECTURE.md) covers the build pipeline
and search algorithms. The [API reference](docs/API.md) and
[OpenAPI schema](docs/openapi.yaml) describe the HTTP interface.

| Crate | Responsibility |
|---|---|
| [`sidewinder-osm`](crates/osm/) | Parallel PBF reader, node index and multipolygon assembly |
| [`sidewinder-build`](crates/build/) | OSM tags, country rules, elevation and graph construction |
| [`sidewinder-core`](crates/core/) | Graph format, profiles, search, hierarchies and turn instructions |
| [`sidewinder-transit`](crates/transit/) | GTFS import, stop connections and RAPTOR |
| [`sidewinder-server`](crates/server/) | HTTP handlers, request limits and profile preparation |
| [`sidewinder`](crates/cli/) | Command-line tools and optional `sidewinder-tools` diagnostics |

```sh
cargo fmt --all --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
# Optional diagnostics binary and tests:
cargo test --locked --release -p sidewinder --features tools
```

The [routing guard](crates/cli/tests/guard.rs) compares fixed trips across
built-in bike and walk profiles and six custom profiles against
[`guard/baseline.json`](guard/baseline.json). For an intentional change
to route results, update the baseline with
`SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard`
and bump `version` in `Cargo.toml` so clients invalidate cached routes.

See [Contributing](CONTRIBUTING.md) and the [security policy](SECURITY.md).

## License

Businesses can self-host Sidewinder under [AGPL-3.0-only](LICENSE), including
for paid services. If you modify the engine and serve it over a network,
offer its corresponding source to everyone interacting with it remotely.
See [licensing options](LICENSE-COMMERCIAL.md) for details and for proprietary
embedding or private hosted modifications.

We commit to keeping the complete routing and transit engine available under
AGPL-3.0-only. We will develop it here in public, including performance work,
with routing changes documented in the [changelog](CHANGELOG.md). Hosted
subscriptions and commercial licenses help fund that work. The hosted Places
index, geocoder and vector tiles are separate products.

You can reuse the standalone viewer and quickstart in [examples/](examples/)
under [MIT](examples/LICENSE). This covers those scripts and HTML only.
Engine crates and their Rust examples retain the engine terms. Third-party
code and data keep their [own terms](NOTICE).
