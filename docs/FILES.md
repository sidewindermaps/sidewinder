# Files

What the engine reads and writes. The binary files are versioned: one built by another version is refused with a reason ("rebuild it with this version"), never misread. Their byte layouts are the code's (named below), not a promise: rebuild them with the binary that serves them.

## What it reads

| File | Read by | What it is |
|---|---|---|
| `*.osm.pbf` | `build`, `areas` | An OpenStreetMap extract: a region, a country, a city. [Geofabrik](https://download.geofabrik.de/) and others publish them daily; `osmium extract` cuts your own |
| A directory of `*.tif` | `build --dem` | Copernicus DEM elevation tiles, one per 1° square: `Copernicus_DSM_COG_10_<N\|S><lat>_00_<E\|W><lon>_00_DEM.tif` (GLO-30) or `COG_30` (GLO-90), named for the square's south-west corner (`sidewinder elevation-cells` lists the ones a map needs). Read as they're needed; a square without one reads as flat |
| GeoJSON polygons | `build --area`, `build --within` | A region's own area (which map a trip in it goes on, with several maps), and the polygons its coverage is kept to |
| A feed ledger (JSON) and `<feed dir>/<id>/gtfs.zip` | `transit build` | The GTFS feeds for a region, each with its licence, credit, bike rules and fixes. The format, with two feeds, is [`tests/fixtures/transit/feeds.json`](../tests/fixtures/transit/feeds.json) |
| An "areas places" file | `areas --places` | Places to count for Explore's vibrant blocks and sights worth a detour, from a places source of your own (below) |
| A places file (GeoJSON) | `serve --place-list` | Places a route can pass with `passPlaces`, and a pass-by point's `place` ([API.md](API.md), "A places file") |
| Share docks (JSON) | `serve --share` | A region's bike-share docks, from GBFS `station_information` |
| `clients.json` | `serve --clients` | Hashed client keys and their plans, made and changed by `sidewinder clients` (`init`, `add`, `add-key`, `revoke`, `set-plan`) and reloaded every five seconds |
| Walking parameters (JSON) | `serve --walk-params` | Fixed walking parameters by model, for experiments; loopback servers only |

## What it writes

A map is `<name>.byway`; everything built for it sits beside it, named after it.

| File | Written by | What it is |
|---|---|---|
| `<map>.byway` | `build` | The map: junctions, stretches, ways and their facts, the snapping index, crossings, turn restrictions, coverage, and a JSON `meta` (the build's time, source and settings; `sidewinder info` prints it) |
| `<map>.byway.areas` | `areas` | Walks' map areas: busy corridors, parks, vibrant blocks, sights, names for unnamed paths |
| `<map>.byway.alt` | `landmarks` | Landmark sets for long trips, a set a model, stamped with the map and its areas |
| `<map>.byway.hier` | `hierarchy` | The junctions' order and the shortcuts over it, shared by every profile |
| `<map>.byway.hier.<16 hex>` | `hierarchy --customize` | One profile's weights on the hierarchy, named by a hash of the profile's parameters |
| `<map>.byway.transit` | `transit build`, `transit link` | A timetable, linked to the map (`transit link` re-links it to a newer build of the map) |

## The sections format

The map and the files beside it share one layout (`crates/core/src/sections.rs`, `graph::save`): an 8-byte magic; the number of sections (u64, little-endian); a table of 32-byte entries, each a section's name (16 bytes, NUL-padded), offset and length (u64 each); then each section at a 64-byte boundary. The server memory-maps a file and reads its sections in place, as arrays of little-endian numbers, so a file is only read where a trip goes.

| Magic | File |
|---|---|
| `BYWAYG03` | the map (format 3) |
| `BYWAYA01` | `.areas` |
| `BYWAYL02`, `BYWAYL03` | `.alt`: continental sets; with regional tiles |
| `BYWAYH01` | `.hier` |
| `BYWAYW01` | `.hier.<hash>` |
| `BYWAYO01` | a saved junction order (`hierarchy --order-file`) |
| `BYWAYT01` | `.transit` |
| `SWAREAP1` | an areas places file |

A newer section an older binary doesn't know is skipped; a section that changes shape changes the format, and the old file is refused.

## An areas places file

What `areas --places` reads (`crates/build/src/map_areas.rs`, `PlacesAreas`), in the sections format with magic `SWAREAP1`:

| Section | What it holds |
|---|---|
| `meta` | JSON: `format` (1), `sights` (how many) and `lively` (how many vibrant places), and anything else you want to record |
| `sights` | 12-byte records: longitude and latitude in degrees × 10⁷ (i32 each), how worth a detour it is × 10 (u8, 40 to 100), its kind (u8: 0 other, 1 art, 2 history, 3 nature, 4 view, 5 water, 6 odd), two bytes of padding |
| `lively` | The vibrant places: longitude and latitude in degrees × 10⁷ (i32 each), one pair a place |

The vibrant places' section is called `lively`, an older word, so files stay readable across versions. A file that can't be read is logged and left out: the areas are then the extract's alone.
