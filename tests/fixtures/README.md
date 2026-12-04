# Fixture data

`tower-grove.osm.pbf` and `london.osm.pbf` are OpenStreetMap extracts.
Map data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright),
[ODbL 1.0](https://opendatacommons.org/licenses/odbl/1-0/), separately from the
engine's code. Preserve this attribution when redistributing them.
Publicly shared adapted databases must remain available under ODbL; a map
or other Produced Work needs attribution and, where applicable, access to
the underlying adapted database. These source fixtures are provided here.

`carondelet.osm.pbf` is an OpenStreetMap extract too (south St. Louis, from
Tower Grove South to Carondelet, cut 2026-11-17 and thinned to streets, parks,
land use, places and street furniture), under the same attribution and ODbL
terms as `tower-grove.osm.pbf`. `crates/cli/tests/explore_turns.rs` routes on it.

`antimeridian.osm` and its PBF combine reported OSM seam coordinates/ids with
synthetic approach nodes and tags. Retain the same OSM attribution/ODbL terms
for those source facts and adapted fixture.

`areas.osm`, `bridge-names.osm`, `closures.osm`, `lanes.osm` and `via-ways.osm`,
and their PBF encodings, are synthetic regression fixtures, the project's own
work under the project's licence. An OSM file format alone does not make data
ODbL. The XML is the editable source for its PBF; regeneration commands are in
fixture comments and tests.

`transit/synthetic-metro` and `transit/quirks` are project-owned synthetic GTFS
fixtures under CC0 1.0, overlapping `tower-grove.osm.pbf`.
