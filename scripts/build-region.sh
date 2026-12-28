#!/usr/bin/env bash
# Build a complete Sidewinder map bundle for any OpenStreetMap .osm.pbf extract:
#   1. Fetch missing Copernicus DEM elevation tiles (unless --no-dem)
#   2. Build <region>.swmap
#   3. Verify elevation coverage (unless --no-dem)
#   4. Compute walk/Explore areas (<region>.swmap.areas)
#   5. Build contraction hierarchy & customize built-in profiles (<region>.swmap.hier*)
#   6. Extract OSM places GeoJSON (<region>.places.geojson, unless --no-places)
#   7. Optionally compile a GTFS timetable (--gtfs <feed.zip>)
#
# Usage:
#   ./scripts/build-region.sh <extract.osm.pbf> <out-dir> [options]
#
# Options:
#   --region NAME       Region ID recorded in map metadata (default: derived from PBF filename)
#   --dem-dir DIR       Shared Copernicus DEM cache directory (default: <out-dir>/dem)
#   --no-dem            Build a flat map without downloading elevation tiles
#   --no-places         Skip `sidewinder extract-places`
#   --gtfs ZIP          Build and link a GTFS transit timetable alongside the map
#   --profiles LIST     Comma-separated profiles for `hierarchy --customize`
#                       (default: safer,direct,explore,walk-chill,walk-direct,car)
#   --bin PATH          Path to `sidewinder` binary (default: auto-detect)

set -euo pipefail

if [[ $# -lt 2 ]]; then
  sed -n '2,22p' "$0" >&2
  exit 2
fi

PBF="$1"
OUT_DIR="$2"
shift 2

REGION=""
DEM_DIR=""
USE_DEM=1
USE_PLACES=1
GTFS_ZIP=""
PROFILES="safer,direct,explore,walk-chill,walk-direct,car"
BIN=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --region) REGION="$2"; shift 2 ;;
    --dem-dir) DEM_DIR="$2"; shift 2 ;;
    --no-dem) USE_DEM=0; shift ;;
    --no-places) USE_PLACES=0; shift ;;
    --gtfs) GTFS_ZIP="$2"; shift 2 ;;
    --profiles) PROFILES="$2"; shift 2 ;;
    --bin) BIN="$2"; shift 2 ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

if [[ ! -f "$PBF" ]]; then
  echo "error: PBF extract not found: $PBF" >&2
  exit 1
fi

if [[ -z "$REGION" ]]; then
  base="$(basename "$PBF")"
  base="${base%.osm.pbf}"
  base="${base%.pbf}"
  REGION="${base%-latest}"
fi

if [[ -z "$DEM_DIR" ]]; then
  DEM_DIR="$OUT_DIR/dem"
fi

if [[ -z "$BIN" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
  if command -v sidewinder >/dev/null 2>&1; then
    BIN="$(command -v sidewinder)"
  elif [[ -x "$SCRIPT_DIR/target/release/sidewinder" ]]; then
    BIN="$SCRIPT_DIR/target/release/sidewinder"
  else
    echo "error: sidewinder binary not found; run 'cargo build --release' or pass --bin" >&2
    exit 1
  fi
fi

mkdir -p "$OUT_DIR"
MAP="$OUT_DIR/$REGION.swmap"
ORDER="$OUT_DIR/$REGION.order"
PLACES="$OUT_DIR/$REGION.places.geojson"

BUILD_ARGS=(build --pbf "$PBF" --region "$REGION" --out "$MAP")
if [[ "$USE_DEM" -eq 1 ]]; then
  echo "==> [1/6] Fetching Copernicus DEM tiles into $DEM_DIR"
  "$BIN" fetch-dem --pbf "$PBF" --out "$DEM_DIR"
  BUILD_ARGS+=(--dem "$DEM_DIR")
else
  echo "==> [1/6] Skipping DEM fetch (--no-dem)"
fi

echo "==> [2/6] Building $MAP"
"$BIN" "${BUILD_ARGS[@]}"

if [[ "$USE_DEM" -eq 1 ]]; then
  echo "==> [3/6] Checking elevation coverage"
  "$BIN" elevation-holes --graph "$MAP" || echo "warning: some squares lack elevation tiles" >&2
else
  echo "==> [3/6] Skipping elevation-holes (--no-dem)"
fi

echo "==> [4/6] Computing walk and Explore areas"
"$BIN" areas --graph "$MAP" --pbf "$PBF"

echo "==> [5/6] Building contraction hierarchy ($PROFILES)"
"$BIN" hierarchy --graph "$MAP" --order-file "$ORDER" --customize "$PROFILES"

if [[ "$USE_PLACES" -eq 1 ]]; then
  echo "==> [6/6] Extracting OSM places to $PLACES"
  "$BIN" extract-places --pbf "$PBF" --region "$REGION" --out "$PLACES"
else
  echo "==> [6/6] Skipping extract-places (--no-places)"
fi

if [[ -n "$GTFS_ZIP" ]]; then
  echo "==> Building GTFS timetable from $GTFS_ZIP"
  "$BIN" transit build --gtfs "$GTFS_ZIP" --graph "$MAP"
fi

echo ""
echo "Ready. Start serving with:"
if [[ "$USE_PLACES" -eq 1 ]]; then
  echo "  $BIN serve --graph $MAP --place-list $PLACES --port 8780"
else
  echo "  $BIN serve --graph $MAP --port 8780"
fi
