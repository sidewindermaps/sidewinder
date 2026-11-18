# Fixture data

`tower-grove.osm.pbf` and `london.osm.pbf` are OpenStreetMap extracts.
Map data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright),
[ODbL 1.0](https://opendatacommons.org/licenses/odbl/1-0/), separately from the
engine's code. Preserve this attribution when redistributing them.
Publicly shared adapted databases must remain available under ODbL; a map
or other Produced Work needs attribution and, where applicable, access to
the underlying adapted database. These source fixtures are provided here.

`antimeridian.osm` and its PBF combine reported OSM seam coordinates/ids with
synthetic approach nodes and tags. Retain the same OSM attribution/ODbL terms
for those source facts and adapted fixture.

`areas.osm`, `bridge-names.osm`, `closures.osm`, `lanes.osm`, `via-ways.osm`,
`map-tiles.osm`, `map-places.osm`, `map-parknames.osm` and `map-venues.osm`,
and their PBF encodings, are synthetic regression fixtures, the project's own
work under the project's licence. An OSM file format alone does not make data
ODbL. The XML is the editable source for its PBF; regeneration commands are in
fixture comments and tests.

`transit/stl-tower-grove` is a cut of Metro St. Louis's GTFS feed around Tower
Grove Park, under Metro's terms for its data (the engine's NOTICE);
`transit/quirks` is a synthetic feed.

`map-tiles.osm` is converted to a temporary PBF by `tests/test_map_tiles.py`;
no checked-in binary encoding is required. The `map-*.osm` files, `places/`,
`places-golden/` and `geocode/` are fixtures for the parts of Sidewinder
beyond the engine, and aren't in the engine's export.

`carondelet.osm.pbf` is an OpenStreetMap extract too (south St. Louis, from
Tower Grove South to Carondelet, cut 2026-11-17 and thinned to streets, parks,
land use, places and street furniture), under the same attribution and ODbL
terms as `tower-grove.osm.pbf`. `crates/cli/tests/explore_turns.rs` routes on it.
