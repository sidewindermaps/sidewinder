# Borders built into sidewinder-build

## countries.geojson

Country borders, for the rules that depend on where a way is: which side traffic drives on, and national access defaults (`src/countries.rs`).

- **From:** GraphHopper 11.1, `core/src/main/resources/com/graphhopper/countries/countries.geojson`, last changed in GraphHopper's commit 1544b12 (2025-02-26). Unchanged here; SHA-256 `9b522fa32a199ec36e18e5faef038f6386a4cda4dd9a427c160d3b81704dde32`.
- **What it is:** a GeoJSON export of JOSM's `boundaries.osm` (GraphHopper pull request 2658): 255 countries and some of their subdivisions, 55,710 vertices. Land borders are drawn at about 1-10 km a segment; at sea the outlines are loose boxes.
- **Licence:** OpenStreetMap data, © OpenStreetMap contributors, under the Open Database License (ODbL) 1.0, https://www.openstreetmap.org/copyright. Sidewinder's graphs are already ODbL, being built from OpenStreetMap.

It is compiled into the binary, so every region of a world build looks up the same borders.
