# Borders built into sidewinder-build

## countries.geojson

Country borders, for the rules that depend on where a way is: which side traffic drives on, and national access defaults (`src/countries.rs`).

- **From:** JOSM `boundaries.osm` (`https://josm.openstreetmap.de/export/head/josm/trunk/resources/data/boundaries.osm`, SVN r19486, 2026-02-04; GitHub mirror `JOSM/josm` commit `603b7843650cbb2b7830cf8107f8fbab399180a3`), converted directly to GeoJSON (excluding the supranational `EU` grouping and `FX`, which subsets `FR`). SHA-256 `248ced8b0822b49d74d1112e71b8ecef1c95bd5f070742b39d6e73d2f9082c49`.
- **What it is:** 517 GeoJSON features (256 countries/territories and 261 subdivisions), 57,412 vertices. Land borders are drawn at about 1-10 km a segment; at sea the outlines are loose boxes.
- **Licence:** OpenStreetMap data, © OpenStreetMap contributors, under the Open Database License (ODbL) 1.0, https://www.openstreetmap.org/copyright. Sidewinder's graphs are already ODbL, being built from OpenStreetMap.

It is compiled into the binary, so every region of a world build looks up the same borders.
