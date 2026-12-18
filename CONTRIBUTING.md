# Contributing to Sidewinder

Thank you for your interest in contributing to Sidewinder!

## Before Opening a Feature Pull Request

- **Open an issue first** for any new feature, cost-model change, API addition, or architectural refactor. Describe the user problem, proposed design, and trade-offs so we can align before you invest time writing code.
- **Small bug fixes, documentation fixes, and test additions** are welcome directly as pull requests.
- **Self-hosting support is best-effort.** Please check [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/FILES.md](docs/FILES.md), and existing issues before filing operational questions.

## Contributor License Agreement (CLA)

Read the [draft agreement](CLA.md) and [licensing guide](LICENSE-COMMERCIAL.md)
before starting work. You keep your copyright. Sidewinder Maps LLC needs
permission to include contributions in the AGPL engine, our hosted service,
MIT integration examples and commercial releases. We will keep engine
development here, including improvements funded by customers.

We welcome discussion and review now. External contributions cannot merge
until the agreement is finalized and we verify a signed version covering the
work. Please wait for signing instructions and keep personal details out of
issues and pull requests.

## AI-Assisted Contributions

If you used an AI coding assistant or LLM to generate or substantially edit your pull request:

1. **Disclose it clearly** in the PR description (which parts were generated and how you verified them).
2. **You are responsible for every line** in the diff: read, understand, and test it yourself. Unreviewed drive-by PRs will be closed without review.
3. **Never introduce unattributed or license-incompatible code or data.** Third-party ports must be compatible with the project's license and documented in [NOTICE](NOTICE).

## Terminology

To avoid confusion across routing data and rendering products, use:
- **`graph` / `graphs`**: compiled routing network files (`*.swmap`) and their sidecars (`.areas`, `.hier*`, `.transit`).
- **`tiles`**: visual vector map tiles (e.g. PMTiles / MVT layers).

Avoid bare "map" in new docs, issues, and code comments where it could mean either (keep `maps` only when naming an existing API field such as `/v1/health`'s `maps[]`).

## Development Setup

Sidewinder targets **Linux and macOS** on **Rust 1.88+ (2024 edition)**.

Optional dependency: `osmium-tool` lets two `sidewinder-build` tests cross-check our pure-Rust area assembler against libosmium. All core checks pass without it, and CI installs it on Ubuntu.

Run the full check suite locally before opening a PR:

```sh
cargo fmt --all --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
cargo test --locked --release -p sidewinder --features tools
```

## Routing Guard & Versioning

`crates/cli/tests/guard.rs` verifies a fixed suite of trips on the bundled `tests/fixtures/tower-grove.osm.pbf` fixture against `guard/baseline.json`.

- If your change is **not** meant to alter routes, a guard failure indicates an unintended regression.
- If your change **intentionally** alters routes on the same graph, regenerate the baseline and explain why in your PR:

  ```sh
  SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard
  ```

  Any merged change that alters routing answers on an existing graph must also bump `version` in the workspace `Cargo.toml` so downstream caches invalidate cleanly.

## Code Hygiene Guidelines

- Keep `unsafe` blocks minimal, justified, and preceded by an explicit `// SAFETY:` comment explaining the invariants.
- Keep binary loaders panic-free on malformed or truncated input (return `anyhow::Error` instead of slicing or casting unchecked).
- Never include private credentials, API keys, hostnames, or non-redistributable third-party datasets (such as paid routing API responses or revocable GTFS feeds) in commits or test fixtures.
- Keep commit messages concise and descriptive, focused on what changed for riders or self-hosters.
