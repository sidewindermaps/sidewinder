#!/usr/bin/env python3
"""Render or update a Homebrew formula (Formula/sidewinder.rb) from SHA256SUMS.txt.

Usage:
    python3 scripts/update-homebrew-formula.py \
        --version 3.4.0 \
        --checksums dist/SHA256SUMS.txt \
        --formula Formula/sidewinder.rb
"""
import argparse
import re
import sys
from pathlib import Path

TARGETS = {
    "darwin_arm64": "aarch64-apple-darwin",
    "darwin_amd64": "x86_64-apple-darwin",
    "linux_arm64": "aarch64-unknown-linux-gnu",
    "linux_amd64": "x86_64-unknown-linux-gnu",
}

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$")


def parse_checksums(path: Path, version: str) -> dict[str, str]:
    found: dict[str, str] = {}
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) < 2:
            raise ValueError(f"{path}:{lineno}: malformed checksum line: {raw!r}")
        digest = parts[0].lower()
        filename = Path(parts[-1].lstrip("*")).name
        if not SHA256_RE.match(digest):
            raise ValueError(f"{path}:{lineno}: invalid sha256 digest: {digest!r}")
        for key, target in TARGETS.items():
            expected = f"sidewinder-v{version}-{target}.tar.gz"
            if filename == expected:
                found[key] = digest
    missing = [f"sidewinder-v{version}-{TARGETS[k]}.tar.gz" for k in TARGETS if k not in found]
    if missing:
        raise ValueError(f"missing checksums in {path}: {', '.join(missing)}")
    return found


def render_formula(version: str, checksums: dict[str, str], repo: str) -> str:
    base = f"https://github.com/{repo}/releases/download/v{version}"
    return f'''class Sidewinder < Formula
  desc "Single-binary routing engine for biking, walking, transit, and driving on OpenStreetMap"
  homepage "https://sidewinder.city"
  version "{version}"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "{base}/sidewinder-v{version}-aarch64-apple-darwin.tar.gz"
      sha256 "{checksums["darwin_arm64"]}"
    end

    on_intel do
      url "{base}/sidewinder-v{version}-x86_64-apple-darwin.tar.gz"
      sha256 "{checksums["darwin_amd64"]}"
    end
  end

  on_linux do
    on_arm do
      url "{base}/sidewinder-v{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "{checksums["linux_arm64"]}"
    end

    on_intel do
      url "{base}/sidewinder-v{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "{checksums["linux_amd64"]}"
    end
  end

  def install
    bin.install "sidewinder"
    doc.install "README.md", "CHANGELOG.md", "LICENSE", "NOTICE", "LICENSE-COMMERCIAL.md"
    doc.install "LICENSES" if Dir.exist?("LICENSES")
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/sidewinder --version")
    assert_match "tower", shell_output("#{{bin}}/sidewinder demo --help").downcase
    assert_match "region", shell_output("#{{bin}}/sidewinder build-region --help").downcase
  end
end
'''


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version (e.g. 3.4.0 or v3.4.0)")
    parser.add_argument("--checksums", required=True, type=Path, help="Path to SHA256SUMS.txt")
    parser.add_argument("--formula", required=True, type=Path, help="Output path for Formula/sidewinder.rb")
    parser.add_argument("--repo", default="sidewindermaps/sidewinder", help="GitHub owner/repo hosting release archives")
    args = parser.parse_args(argv)

    version = args.version.lstrip("v")
    if not VERSION_RE.match(version):
        print(f"error: invalid version {args.version!r}", file=sys.stderr)
        return 2

    checksums = parse_checksums(args.checksums, version)
    content = render_formula(version, checksums, args.repo)
    args.formula.parent.mkdir(parents=True, exist_ok=True)
    args.formula.write_text(content, encoding="utf-8")
    print(f"Updated {args.formula} for v{version}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
