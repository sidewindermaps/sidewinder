# Fixture data

`tower-grove.osm.pbf`, `carondelet.osm.pbf`, and `london.osm.pbf` are OpenStreetMap extracts.
Map data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright),
[ODbL 1.0](https://opendatacommons.org/licenses/odbl/1-0/), separately from the
engine's code. Preserve this attribution when redistributing them.
Publicly shared adapted databases must remain available under ODbL; a map
or other Produced Work needs attribution and, where applicable, access to
the underlying adapted database. These source fixtures are provided here.

- `tower-grove.osm.pbf`: Tower Grove Park and surrounding streets in St. Louis, Missouri; used by API, CLI, and guard tests.
- `carondelet.osm.pbf`: South St. Louis (Tower Grove South to Carondelet, thinned to streets, parks, land use, places, and street furniture); used by `crates/cli/tests/integration/explore_turns.rs`.
- `london.osm.pbf`: Small central London extract for left-hand traffic and UK access/tag tests.
- `antimeridian.osm` and `antimeridian.osm.pbf`: Combine OpenStreetMap seam coordinates/IDs near 180° longitude with synthetic approach nodes and tags. Retain the same OSM attribution and ODbL 1.0 terms for those source facts and adapted fixture.

`areas.osm`, `bridge-names.osm`, `closures.osm`, `lanes.osm`, `via-ways.osm`,
and their `.osm.pbf` encodings are synthetic regression fixtures authored for
this repository's test suite. An OSM file format alone does not make synthetic
data ODbL. Each `.osm` XML file is the editable source for its `.osm.pbf`.

`transit/synthetic-metro` and `transit/quirks` are project-owned synthetic GTFS
fixtures under CC0 1.0 overlapping `tower-grove.osm.pbf`, alongside `transit/feeds.json`
as an example feed ledger for `sidewinder transit build --feeds`. See
[NOTICE](../../NOTICE) for third-party fixture terms.
