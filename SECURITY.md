# Security Policy

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Use **GitHub Private Vulnerability Reporting** on the `sidewindermaps/sidewinder` repository (*Security → Advisories → Report a vulnerability*).

Include as much of the following as you can:

- A clear description of the vulnerability and its impact (e.g., crash/panic on crafted input, denial of service, authentication bypass, memory safety / UB).
- Minimal reproduction steps, request payloads, or crafted binary/PBF/GeoJSON inputs.
- The `sidewinder --version` (or commit SHA) and operating system.

We aim to acknowledge reports within **5 business days** and coordinate a fix and disclosure timeline with you.

## Bug Bounty

**Sidewinder does not offer a paid bug bounty program.** Reports are appreciated on a voluntary, good-faith basis, and reporters will be credited in the security advisory if they wish.

## Scope

In scope for `sidewindermaps/sidewinder`:

- **Memory safety & soundness** in `sidewinder-osm`, `sidewinder-core`, `sidewinder-build`, `sidewinder-transit`, `sidewinder-server`, and `sidewinder` (including handling of untrusted `.osm.pbf`, `.swmap`, GTFS `.zip`, and GeoJSON `--place-list` inputs).
- **HTTP server security** in `sidewinder-server`: authentication (`SIDEWINDER_API_KEYS`, `--clients`), CORS / browser-key origin enforcement, rate limiting / daily quota / concurrency admission bypasses, request-size / timeout bypasses, or remote panics / DoS from malformed HTTP requests.
- **CLI file handling** (path traversal, symlink attacks, or TLS/integrity verification flaws in `fetch-dem`).

Out of scope / non-goals:

- Running `sidewinder serve` without `SIDEWINDER_API_KEYS` or `--clients` configured (keyless mode is explicitly documented as open to anyone for local development).
- Spoofing the `Origin` header from a non-browser client against a browser key (documented as a rate-limited anti-hotlinking measure, not a replacement for server-side keys).
- Denial of service requiring already-trusted local file write access to the server's own configuration or map directory.
- Automated scanner output without a concrete, reproducible exploit or impact.
