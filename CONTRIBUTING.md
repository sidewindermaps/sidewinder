# Contributing to Sidewinder

We are not accepting external pull requests at launch. External PRs will be closed without review for now while the project settles into public development.

If you want to help, open a GitHub issue with:

- **Bug reports** and reproducible test cases (ideally against `tests/fixtures/tower-grove.osm.pbf` or a small `.osm.pbf` extract).
- **Bad routes**, with start/end coordinates (`[lng, lat]`), `mode`, `profile` (or custom weights), and what the engine returned versus what you expected.
- **Feature proposals** describing the user problem, use case, and trade-offs.

Self-hosting support is best-effort. Check [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/FILES.md](docs/FILES.md), and existing issues before filing operational questions.

## Terminology

To avoid confusion across routing data and rendering products, use:
- **`graph` / `graphs`**: compiled routing network files (`*.swmap`) and their sidecars (`.areas`, `.hier*`, `.transit`).
- **`tiles`**: visual vector map tiles (e.g. PMTiles / MVT layers).

Avoid bare "map" in docs, issues, and code comments where it could mean either (keep `maps` only when naming an existing API field such as `/v1/health`'s `maps[]`).

## Development Setup

Sidewinder targets **Linux and macOS** on **Rust 1.88+ (2024 edition)**.

Optional dependency: `osmium-tool` lets two `sidewinder-build` tests cross-check our pure-Rust area assembler against libosmium. All core checks pass without it, and CI installs it on Ubuntu.

Run the full check suite locally to verify builds and tests:

```sh
cargo fmt --all --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
cargo test --locked --release -p sidewinder --features tools
```

## Routing Guard & Versioning

`crates/cli/tests/guard.rs` verifies a fixed suite of trips on the bundled `tests/fixtures/tower-grove.osm.pbf` fixture against `guard/baseline.json`.

- If a local change is **not** meant to alter routes, a guard failure indicates an unintended regression.
- If a change **intentionally** alters routes on the same graph, regenerate the baseline locally:

  ```sh
  SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard
  ```

  Any change that alters routing answers on an existing graph must also bump `version` in the workspace `Cargo.toml` so downstream caches invalidate cleanly.

## Code Hygiene Guidelines

These are the conventions used across the codebase (useful context when reading or working on local forks):

- Keep `unsafe` blocks minimal, justified, and preceded by an explicit `// SAFETY:` comment explaining the invariants.
- Keep binary loaders panic-free on malformed or truncated input (return `anyhow::Error` instead of slicing or casting unchecked).
- Never include private credentials, API keys, hostnames, or non-redistributable third-party datasets (such as paid routing API responses or revocable GTFS feeds) in commits or test fixtures.
- Keep commit messages concise and descriptive, focused on what changed for riders or self-hosters.
