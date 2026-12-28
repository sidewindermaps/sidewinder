#!/usr/bin/env bash
# End-to-end quickstart on the bundled Tower Grove Park OSM fixture:
#   1. Build the graph
#   2. Compute walk/Explore areas, contraction hierarchy, and OSM places GeoJSON
#   3. Compute a route on the CLI
#   4. Start `sidewinder serve`, query /v1/health and /v1/route, then stop cleanly
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PBF="${1:-$ROOT/tests/fixtures/tower-grove.osm.pbf}"
WORK="${WORK:-$(mktemp -d "${TMPDIR:-/tmp}/sidewinder-quickstart.XXXXXX")}"
PORT="${PORT:-8780}"
SERVER_PID=""

cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

if command -v sidewinder >/dev/null 2>&1; then
  BIN="sidewinder"
elif [[ -x "$ROOT/target/release/sidewinder" ]]; then
  BIN="$ROOT/target/release/sidewinder"
else
  echo "Building sidewinder (release)..."
  cargo build --release --manifest-path "$ROOT/Cargo.toml" -p sidewinder
  BIN="$ROOT/target/release/sidewinder"
fi

MAP="$WORK/region.swmap"
PLACES="$WORK/places.geojson"

echo "==> 1. Building graph from $PBF"
"$BIN" build --pbf "$PBF" --region demo --out "$MAP"

echo "==> 2. Computing walk/Explore areas"
"$BIN" areas --graph "$MAP" --pbf "$PBF"

echo "==> 3. Building contraction hierarchy"
"$BIN" hierarchy --graph "$MAP" --customize safer,direct,explore,walk-chill,walk-direct,car

echo "==> 4. Extracting OSM places for --place-list"
"$BIN" extract-places --pbf "$PBF" --region demo --out "$PLACES"

echo "==> 5. Planning a bike route on the CLI"
"$BIN" route --graph "$MAP" --mode bike --profile safer \
  --from -90.2432,38.6036 --to -90.2600,38.6080

echo "==> 6. Starting sidewinder serve on 127.0.0.1:$PORT"
"$BIN" serve --graph "$MAP" --place-list "$PLACES" --host 127.0.0.1 --port "$PORT" \
  >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 40); do
  if curl -fsS "http://127.0.0.1:$PORT/v1/health" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done

echo "==> 7. GET /v1/health"
curl -fsS "http://127.0.0.1:$PORT/v1/health" | python3 -c '
import json, sys
lines = json.dumps(json.load(sys.stdin), indent=2).splitlines()
print("\n".join(lines[:25]))
'

echo "==> 8. POST /v1/route (bike / safer with cues)"
curl -fsS "http://127.0.0.1:$PORT/v1/route" \
  -H 'Content-Type: application/json' \
  -d '{"waypoints": [[-90.2432, 38.6036], [-90.2600, 38.6080]], "mode": "bike", "profile": "safer", "cues": ["ordinal", "landmark"]}' \
  | python3 -c '
import json, sys
r = json.load(sys.stdin)
dist = r["distance"]
dur = r["duration"]
ascent = r["ascent"]
crossings = len(r["crossings"])
steps = len(r["steps"])
ms = r["meta"]["ms"]
print(f"distance={dist:.0f} m  duration={dur:.0f} s  ascent={ascent:.0f} m  crossings={crossings}  steps={steps}  ms={ms:.2f}")
for s in r["steps"][:5]:
    step_dist = s["distance"]
    print("  -", s["text"], f"({step_dist:.0f} m)")
'

echo "Done. Artifacts kept in $WORK"
