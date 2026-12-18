## Summary

- What changed for riders, API callers, or self-hosters?
- Related issue (if any):

## Routing Guard & Versioning

- [ ] No changes to routing answers on existing graphs
- [ ] Intentional routing change — regenerated `guard/baseline.json` (`SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard`), bumped `version` in `Cargo.toml` (and updated `docs/openapi.yaml` / `docs/API.md`), and explained why below

## AI-Assisted Contributions

- [ ] No AI tools used, or AI assistance is disclosed below and every line in the diff was read, understood, and verified by me

## Checklist

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --locked --release --all-targets -- -D warnings`
- [ ] `cargo test --locked --release`
- [ ] `cargo test --locked --release -p sidewinder --features tools`
- [ ] Terminology follows [CONTRIBUTING.md](../CONTRIBUTING.md) (`graph`/`graphs` for `.swmap` & sidecars, `tiles` for visual vector tiles)
- [ ] Any `unsafe` block includes a `// SAFETY:` comment and malformed binary inputs return `Err` without panicking
- [ ] Maintainers before merge — verify signed [CLA](../CLA.md) coverage for all external contributors. External merges are on hold while the agreement is a draft.
