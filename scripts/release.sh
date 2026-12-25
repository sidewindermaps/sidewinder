#!/usr/bin/env bash
# Build (and optionally publish) release tarballs, SHA256SUMS.txt, and
# Homebrew formula for all 4 release targets:
#   - aarch64-apple-darwin
#   - x86_64-apple-darwin
#   - aarch64-unknown-linux-gnu   (Debian 11 bullseye / glibc <= 2.31)
#   - x86_64-unknown-linux-gnu    (Debian 11 bullseye / glibc <= 2.31)
#
# Usage:
#   scripts/release.sh [options]
#
# Options:
#   --version X.Y.Z     Release version (default: workspace version in Cargo.toml; must match)
#   --skip-checks       Skip cargo fmt, clippy, and test before building
#   --publish           Create/push tag v<VERSION> and publish GitHub Release via gh
#   --tap-dir PATH      With --publish (non-prerelease), update PATH/Formula/sidewinder.rb,
#                       commit as Sidewinder Maps, and push origin HEAD
#   --repo OWNER/REPO   GitHub repository for release URLs and gh (default: sidewindermaps/sidewinder)
#   --out DIR           Output directory (default: dist/v<VERSION>)
#   -h, --help          Show this help text

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ORIG_PWD="$(pwd)"

VERSION=""
SKIP_CHECKS=0
PUBLISH=0
TAP_DIR=""
REPO="sidewindermaps/sidewinder"
OUT_DIR=""

LINUX_IMAGE="sidewinder-linux-release:bullseye"
CARGO_REGISTRY_VOL="sidewinder-linux-release-cargo-registry"
CARGO_GIT_VOL="sidewinder-linux-release-cargo-git"
LINUX_TARGET_VOL="sidewinder-linux-release-target"
MAX_GLIBC="2.31"

GIT_AUTHOR_NAME="Sidewinder Maps"
GIT_AUTHOR_EMAIL="355212598+sidewindercode@users.noreply.github.com"

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "error: $*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

resolve_path() {
  local raw="$1"
  if [[ "${raw}" = /* ]]; then
    printf '%s\n' "${raw}"
  else
    printf '%s\n' "${ORIG_PWD}/${raw}"
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      [[ $# -ge 2 ]] || die "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --skip-checks)
      SKIP_CHECKS=1
      shift
      ;;
    --publish)
      PUBLISH=1
      shift
      ;;
    --tap-dir)
      [[ $# -ge 2 ]] || die "--tap-dir requires a path"
      TAP_DIR="$(resolve_path "$2")"
      shift 2
      ;;
    --repo)
      [[ $# -ge 2 ]] || die "--repo requires OWNER/REPO"
      REPO="$2"
      shift 2
      ;;
    --out)
      [[ $# -ge 2 ]] || die "--out requires a directory"
      OUT_DIR="$(resolve_path "$2")"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1 (see --help)"
      ;;
  esac
done

cd "${ROOT}"

CARGO_VERSION="$(awk '
  /^\[workspace\.package\][[:space:]]*$/ { in_pkg = 1; next }
  /^\[/ { in_pkg = 0 }
  in_pkg && /^version[[:space:]]*=/ {
    if (match($0, /"[^"]+"/)) {
      print substr($0, RSTART + 1, RLENGTH - 2)
      exit
    }
  }
' Cargo.toml)"

[[ -n "${CARGO_VERSION}" ]] || die "failed to read [workspace.package].version from Cargo.toml"

if [[ -z "${VERSION}" ]]; then
  VERSION="${CARGO_VERSION}"
else
  VERSION="${VERSION#v}"
  if [[ ! "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    die "invalid semver version: ${VERSION}"
  fi
  if [[ "${VERSION}" != "${CARGO_VERSION}" ]]; then
    die "--version (${VERSION}) does not match Cargo.toml workspace.package.version (${CARGO_VERSION})"
  fi
fi

TAG="v${VERSION}"
if [[ -z "${OUT_DIR}" ]]; then
  OUT_DIR="${ROOT}/dist/${TAG}"
fi

[[ "$(uname -s)" == "Darwin" ]] || die "scripts/release.sh must run on macOS to build Darwin targets"

for cmd in cargo rustup python3 docker strip file otool ruby tar; do
  need_cmd "${cmd}"
done

if command -v shasum >/dev/null 2>&1; then
  SHA_MODE="shasum"
elif command -v sha256sum >/dev/null 2>&1; then
  SHA_MODE="sha256sum"
else
  die "required command not found: shasum or sha256sum"
fi

docker info >/dev/null 2>&1 || die "Docker daemon is not reachable (start Docker / Colima first)"

HOST_ARCH="$(uname -m)"
case "${HOST_ARCH}" in
  arm64|aarch64)
    HOST_DARWIN_TARGET="aarch64-apple-darwin"
    ;;
  x86_64)
    HOST_DARWIN_TARGET="x86_64-apple-darwin"
    ;;
  *)
    die "unsupported macOS architecture: ${HOST_ARCH}"
    ;;
esac

DOCKER_ARCH_RAW="$(docker info --format '{{.Architecture}}')"
case "${DOCKER_ARCH_RAW}" in
  aarch64|arm64)
    DOCKER_ARCH="arm64"
    CROSS_DOCKER_ARCH="amd64"
    CROSS_LINUX_TARGET="x86_64-unknown-linux-gnu"
    ;;
  x86_64|amd64)
    DOCKER_ARCH="amd64"
    CROSS_DOCKER_ARCH="arm64"
    CROSS_LINUX_TARGET="aarch64-unknown-linux-gnu"
    ;;
  *)
    die "unsupported Docker architecture: ${DOCKER_ARCH_RAW}"
    ;;
esac

verify_publish_prereqs() {
  need_cmd git
  need_cmd gh

  if [[ -n "$(git status --porcelain)" ]]; then
    die "--publish requires a clean git working tree"
  fi

  git fetch origin --quiet
  if [[ -z "$(git for-each-ref --contains HEAD refs/remotes/origin/)" ]]; then
    die "--publish requires HEAD ($(git rev-parse --short HEAD)) to be pushed to origin"
  fi

  if git rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
    local tag_commit head_commit
    tag_commit="$(git rev-parse "${TAG}^{commit}")"
    head_commit="$(git rev-parse HEAD)"
    if [[ "${tag_commit}" != "${head_commit}" ]]; then
      die "local tag ${TAG} points to ${tag_commit}, not HEAD (${head_commit})"
    fi
  fi

  local remote_tag_line
  remote_tag_line="$(git ls-remote --tags origin "refs/tags/${TAG}^{}" "refs/tags/${TAG}" | tail -n 1 || true)"
  if [[ -n "${remote_tag_line}" ]]; then
    local remote_sha head_commit
    remote_sha="${remote_tag_line%%[[:space:]]*}"
    head_commit="$(git rev-parse HEAD)"
    if [[ "${remote_sha}" != "${head_commit}" ]]; then
      die "remote tag ${TAG} on origin points to ${remote_sha}, not HEAD (${head_commit})"
    fi
  fi

  gh auth status >/dev/null 2>&1 || die "gh CLI is not authenticated (run 'gh auth login')"

  if [[ -n "${TAP_DIR}" && "${VERSION}" != *-* ]]; then
    git -C "${TAP_DIR}" rev-parse --git-dir >/dev/null 2>&1 || die "--tap-dir is not a git repository: ${TAP_DIR}"
    if [[ -n "$(git -C "${TAP_DIR}" status --porcelain)" ]]; then
      die "--tap-dir has uncommitted changes: ${TAP_DIR}"
    fi
  fi
}

if [[ "${PUBLISH}" -eq 1 ]]; then
  echo "==> Checking publish prerequisites"
  verify_publish_prereqs
fi

if [[ "${SKIP_CHECKS}" -eq 0 ]]; then
  echo "==> Running cargo fmt, clippy, and tests"
  cargo fmt --all --check
  cargo clippy --locked --release --all-targets -- -D warnings
  cargo clippy --locked --release --all-targets --features sidewinder/tools -- -D warnings
  cargo test --locked --release
  cargo test --locked --release -p sidewinder --features tools
else
  echo "==> Skipping fmt/clippy/test (--skip-checks)"
fi

INSTALLED_TARGETS="$(rustup target list --installed)"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  if ! printf '%s\n' "${INSTALLED_TARGETS}" | grep -qx "${target}"; then
    echo "==> Installing missing Rust target ${target}"
    rustup target add "${target}"
  fi
done

mkdir -p "${OUT_DIR}"
STAGE_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/sidewinder-release.XXXXXX")"
trap 'rm -rf "${STAGE_ROOT}"' EXIT

build_macos_target() {
  local target="$1"
  local expected_arch="$2"
  local pkg="sidewinder-${TAG}-${target}"
  local stage_dir="${STAGE_ROOT}/${pkg}"

  echo "==> Building ${target}"
  cargo build --release --locked --target "${target}" -p sidewinder --bin sidewinder

  rm -rf "${stage_dir}"
  mkdir -p "${stage_dir}"
  cp "target/${target}/release/sidewinder" "${stage_dir}/sidewinder"
  strip "${stage_dir}/sidewinder"

  local file_out
  file_out="$(file "${stage_dir}/sidewinder")"
  echo "    file: ${file_out}"
  if ! printf '%s\n' "${file_out}" | grep -Eq "Mach-O 64-bit executable ${expected_arch}"; then
    die "unexpected file output for ${target}: ${file_out}"
  fi

  local otool_out
  otool_out="$(otool -L "${stage_dir}/sidewinder")"
  printf '%s\n' "${otool_out}" | sed 's/^/    /'
  local bad_libs
  bad_libs="$(printf '%s\n' "${otool_out}" | tail -n +2 | awk '{print $1}' | grep -Ev '^(/usr/lib/|/System/Library/)' || true)"
  if [[ -n "${bad_libs}" ]]; then
    die "unexpected non-system dylibs in ${target}: ${bad_libs}"
  fi

  if [[ "${target}" == "${HOST_DARWIN_TARGET}" ]]; then
    local ver_out
    ver_out="$("${stage_dir}/sidewinder" --version)"
    echo "    --version: ${ver_out}"
    [[ "${ver_out}" == *"${VERSION}"* ]] || die "${target} --version output did not contain ${VERSION}: ${ver_out}"
    "${stage_dir}/sidewinder" demo --help >/dev/null
    "${stage_dir}/sidewinder" build-region --help >/dev/null
  fi

  cp README.md CHANGELOG.md "${stage_dir}/"
  python3 scripts/package-licenses.py "${stage_dir}" "${target}"

  local tarball="${OUT_DIR}/${pkg}.tar.gz"
  rm -f "${tarball}"
  local tar_args=()
  if tar --version 2>&1 | grep -qi bsdtar; then
    tar_args+=(--no-xattrs --no-mac-metadata)
  fi
  COPYFILE_DISABLE=1 tar ${tar_args[@]+"${tar_args[@]}"} -C "${STAGE_ROOT}" -czf "${tarball}" "${pkg}"
  echo "    packaged: ${tarball}"
}

build_macos_target "aarch64-apple-darwin" "arm64"
build_macos_target "x86_64-apple-darwin" "x86_64"

echo "==> Building Linux release Docker image (${LINUX_IMAGE} on linux/${DOCKER_ARCH})"
docker build \
  --platform "linux/${DOCKER_ARCH}" \
  -f "${ROOT}/scripts/Dockerfile.linux-release" \
  -t "${LINUX_IMAGE}" \
  "${ROOT}/scripts"

echo "==> Building Linux targets inside ${LINUX_IMAGE}"
docker run --rm -i \
  --platform "linux/${DOCKER_ARCH}" \
  -v "${ROOT}:/src:ro" \
  -v "${OUT_DIR}:/out" \
  -v "${CARGO_REGISTRY_VOL}:/usr/local/cargo/registry" \
  -v "${CARGO_GIT_VOL}:/usr/local/cargo/git" \
  -v "${LINUX_TARGET_VOL}:/var/cache/sidewinder-target" \
  -e CARGO_TARGET_DIR=/var/cache/sidewinder-target \
  -e VERSION="${VERSION}" \
  -e TAG="${TAG}" \
  -e MAX_GLIBC="${MAX_GLIBC}" \
  "${LINUX_IMAGE}" \
  bash -s <<'EOF'
set -euo pipefail

cd /src
stage_root="$(mktemp -d /tmp/sidewinder-linux-release.XXXXXX)"
trap 'rm -rf "${stage_root}"' EXIT

host_machine="$(uname -m)"

build_linux_target() {
  local target="$1"
  local strip_bin="$2"
  local file_regex="$3"
  local native_machine="$4"
  local pkg="sidewinder-${TAG}-${target}"
  local stage_dir="${stage_root}/${pkg}"

  echo "==> [linux] Building ${target}"
  cargo build --release --locked --target "${target}" -p sidewinder --bin sidewinder

  rm -rf "${stage_dir}"
  mkdir -p "${stage_dir}"
  cp "${CARGO_TARGET_DIR}/${target}/release/sidewinder" "${stage_dir}/sidewinder"
  "${strip_bin}" "${stage_dir}/sidewinder"

  local file_out
  file_out="$(file "${stage_dir}/sidewinder")"
  echo "    file: ${file_out}"
  if ! printf '%s\n' "${file_out}" | grep -Eq "${file_regex}"; then
    echo "error: unexpected file output for ${target}: ${file_out}" >&2
    exit 1
  fi

  python3 - "${stage_dir}/sidewinder" "${MAX_GLIBC}" <<'PY'
import re
import subprocess
import sys

bin_path, max_glibc = sys.argv[1], sys.argv[2]
max_tuple = tuple(int(x) for x in max_glibc.split("."))

ver_out = subprocess.check_output(["readelf", "-V", bin_path], text=True)
glibc_versions = sorted({
    tuple(int(x) for x in m.group(1).split("."))
    for m in re.finditer(r"\bGLIBC_(\d+(?:\.\d+)+)\b", ver_out)
})
if not glibc_versions:
    raise SystemExit(f"error: no GLIBC symbol versions found in {bin_path}")
highest = glibc_versions[-1]
highest_str = ".".join(str(x) for x in highest)
print(f"    max GLIBC: GLIBC_{highest_str} (limit <= GLIBC_{max_glibc})")
if highest > max_tuple:
    raise SystemExit(f"error: {bin_path} requires GLIBC_{highest_str} > GLIBC_{max_glibc}")

dyn_out = subprocess.check_output(["readelf", "-d", bin_path], text=True)
needed = re.findall(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]", dyn_out)
print(f"    NEEDED: {', '.join(needed)}")
allowed = re.compile(
    r"^(libc|libm|libdl|libpthread|librt|libgcc_s|ld-linux|ld-linux-aarch64|ld-linux-x86-64)\.so(\.[0-9]+)*$"
)
unexpected = [lib for lib in needed if not allowed.match(lib)]
if unexpected:
    raise SystemExit(f"error: unexpected dynamic libraries in {bin_path}: {', '.join(unexpected)}")
PY

  if [[ "${host_machine}" == "${native_machine}" ]]; then
    local ldd_out
    ldd_out="$(ldd "${stage_dir}/sidewinder")"
    printf '%s\n' "${ldd_out}" | sed 's/^/    ldd: /'
    if printf '%s\n' "${ldd_out}" | grep -q "not found"; then
      echo "error: missing shared library in ${target}" >&2
      exit 1
    fi
    local ver_out
    ver_out="$("${stage_dir}/sidewinder" --version)"
    echo "    --version: ${ver_out}"
    if [[ "${ver_out}" != *"${VERSION}"* ]]; then
      echo "error: ${target} --version did not contain ${VERSION}: ${ver_out}" >&2
      exit 1
    fi
    "${stage_dir}/sidewinder" demo --help >/dev/null
    "${stage_dir}/sidewinder" build-region --help >/dev/null
  fi

  cp README.md CHANGELOG.md "${stage_dir}/"
  python3 scripts/package-licenses.py "${stage_dir}" "${target}"

  rm -f "/out/${pkg}.tar.gz"
  tar -C "${stage_root}" -czf "/out/${pkg}.tar.gz" "${pkg}"
  echo "    packaged: /out/${pkg}.tar.gz"
}

build_linux_target "aarch64-unknown-linux-gnu" "aarch64-linux-gnu-strip" "ELF 64-bit LSB.*ARM aarch64" "aarch64"
build_linux_target "x86_64-unknown-linux-gnu" "x86_64-linux-gnu-strip" "ELF 64-bit LSB.*x86-64" "x86_64"
EOF

echo "==> Smoke-testing ${CROSS_LINUX_TARGET} under linux/${CROSS_DOCKER_ARCH}"
if docker run --rm --platform "linux/${CROSS_DOCKER_ARCH}" debian:bullseye-slim true >/dev/null 2>&1; then
  docker run --rm \
    --platform "linux/${CROSS_DOCKER_ARCH}" \
    -v "${OUT_DIR}:/out:ro" \
    -e VERSION="${VERSION}" \
    -e TAG="${TAG}" \
    -e CROSS_TARGET="${CROSS_LINUX_TARGET}" \
    debian:bullseye-slim \
    sh -eu -c '
      pkg="sidewinder-${TAG}-${CROSS_TARGET}"
      tar -C /tmp -xzf "/out/${pkg}.tar.gz" "${pkg}/sidewinder"
      bin="/tmp/${pkg}/sidewinder"
      ldd "${bin}"
      if ldd "${bin}" | grep -q "not found"; then
        echo "error: missing shared library in ${CROSS_TARGET}" >&2
        exit 1
      fi
      ver="$("${bin}" --version)"
      echo "--version: ${ver}"
      case "${ver}" in
        *"${VERSION}"*) ;;
        *) echo "error: unexpected --version output: ${ver}" >&2; exit 1 ;;
      esac
      "${bin}" demo --help >/dev/null
      "${bin}" build-region --help >/dev/null
    '
else
  echo "warning: binfmt emulation for linux/${CROSS_DOCKER_ARCH} is unavailable; skipping cross execution check" >&2
fi

TARBALL_NAMES=(
  "sidewinder-${TAG}-aarch64-apple-darwin.tar.gz"
  "sidewinder-${TAG}-aarch64-unknown-linux-gnu.tar.gz"
  "sidewinder-${TAG}-x86_64-apple-darwin.tar.gz"
  "sidewinder-${TAG}-x86_64-unknown-linux-gnu.tar.gz"
)

echo "==> Verifying packaged tarballs"
TARBALL_PATHS=()
for name in "${TARBALL_NAMES[@]}"; do
  tb="${OUT_DIR}/${name}"
  [[ -f "${tb}" ]] || die "missing expected tarball: ${tb}"
  TARBALL_PATHS+=("${tb}")

  listing="$(tar -tzf "${tb}")"
  if printf '%s\n' "${listing}" | grep -Eq '(^|/)\._'; then
    die "AppleDouble metadata entry found in ${name}"
  fi
  pkg="${name%.tar.gz}"
  for req in sidewinder README.md CHANGELOG.md LICENSE NOTICE LICENSE-COMMERCIAL.md; do
    if ! printf '%s\n' "${listing}" | grep -qx "${pkg}/${req}"; then
      die "missing ${pkg}/${req} in ${name}"
    fi
  done
  if ! printf '%s\n' "${listing}" | grep -Eq "^${pkg}/LICENSES/"; then
    die "missing ${pkg}/LICENSES/ directory in ${name}"
  fi
done

echo "==> Generating SHA256SUMS.txt"
(
  cd "${OUT_DIR}"
  rm -f SHA256SUMS.txt
  for name in "${TARBALL_NAMES[@]}"; do
    if [[ "${SHA_MODE}" == "shasum" ]]; then
      shasum -a 256 "${name}" >> SHA256SUMS.txt
    else
      sha256sum "${name}" >> SHA256SUMS.txt
    fi
  done
)
cat "${OUT_DIR}/SHA256SUMS.txt"

echo "==> Rendering and validating Homebrew formula"
python3 "${ROOT}/scripts/update-homebrew-formula.py" \
  --version "${VERSION}" \
  --checksums "${OUT_DIR}/SHA256SUMS.txt" \
  --formula "${OUT_DIR}/sidewinder.rb" \
  --repo "${REPO}"
ruby -c "${OUT_DIR}/sidewinder.rb"

if [[ "${PUBLISH}" -eq 1 ]]; then
  echo "==> Re-verifying git state before publish"
  verify_publish_prereqs

  if ! git rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
    if [[ -n "$(git ls-remote --tags origin "refs/tags/${TAG}")" ]]; then
      echo "==> Fetching existing tag ${TAG} from origin"
      git fetch origin "refs/tags/${TAG}:refs/tags/${TAG}" --quiet
    else
      echo "==> Creating annotated tag ${TAG}"
      git -c user.name="${GIT_AUTHOR_NAME}" -c user.email="${GIT_AUTHOR_EMAIL}" \
        tag -a "${TAG}" -m "Sidewinder ${TAG}"
    fi
  fi

  if [[ -z "$(git ls-remote --tags origin "refs/tags/${TAG}")" ]]; then
    echo "==> Pushing tag ${TAG} to origin"
    git push origin "refs/tags/${TAG}"
  fi

  RELEASE_ARGS=()
  if [[ "${VERSION}" == *-* ]]; then
    RELEASE_ARGS+=(--prerelease)
  fi

  echo "==> Creating GitHub Release ${TAG} on ${REPO}"
  gh release create "${TAG}" \
    --repo "${REPO}" \
    --title "Sidewinder ${TAG}" \
    --generate-notes \
    ${RELEASE_ARGS[@]+"${RELEASE_ARGS[@]}"} \
    "${TARBALL_PATHS[@]}" \
    "${OUT_DIR}/SHA256SUMS.txt"

  if [[ -n "${TAP_DIR}" ]]; then
    if [[ "${VERSION}" == *-* ]]; then
      echo "==> Skipping Homebrew tap update for prerelease ${TAG}"
    else
      echo "==> Updating Homebrew tap in ${TAP_DIR}"
      mkdir -p "${TAP_DIR}/Formula"
      cp "${OUT_DIR}/sidewinder.rb" "${TAP_DIR}/Formula/sidewinder.rb"
      ruby -c "${TAP_DIR}/Formula/sidewinder.rb"
      if [[ -z "$(git -C "${TAP_DIR}" status --porcelain Formula/sidewinder.rb)" ]]; then
        echo "    Formula/sidewinder.rb already up to date"
      else
        git -C "${TAP_DIR}" add Formula/sidewinder.rb
        git -C "${TAP_DIR}" \
          -c user.name="${GIT_AUTHOR_NAME}" \
          -c user.email="${GIT_AUTHOR_EMAIL}" \
          commit -m "sidewinder ${VERSION}"
        git -C "${TAP_DIR}" push origin HEAD
      fi
    fi
  fi
fi

echo ""
echo "Release artifacts ready in ${OUT_DIR}"
ls -lh "${OUT_DIR}"
