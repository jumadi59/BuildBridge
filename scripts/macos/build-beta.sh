#!/bin/bash
# Local packaging only. No GitHub Actions, installation, Apple account or live worker.
set -euo pipefail
umask 077

fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }
if [[ ${1:-} == --help ]]; then
  echo "Usage: bash scripts/macos/build-beta.sh"
  echo "Build committed sources on Apple Silicon, smoke-test the worker ZIP and write it to dist/."
  exit 0
fi
[[ $# == 0 ]] || fail "Unexpected argument. Use --help."
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] ||
  fail "Use an Apple Silicon Mac with a native ARM64 terminal (no Rosetta)."
[[ $EUID != 0 ]] || fail "Run as your own user without sudo."
for tool in git xcrun rustc cargo node shasum zip unzip lipo cmake; do
  command -v "$tool" >/dev/null || fail "Missing $tool. See docs/LOCAL-BETA.md."
done
xcrun --find clang >/dev/null || fail "Install the Apple command line developer tools."
node -e 'process.exit(process.platform==="darwin" && process.arch==="arm64" && parseInt(process.versions.node)>=22 ? 0 : 1)' ||
  fail "Use native ARM64 Node.js 22 or newer."
cd "$(dirname "$0")/../.."
root=$(pwd -P)
commit=$(git rev-parse --verify HEAD)
git diff --quiet HEAD -- || fail "Commit or set aside tracked changes before packaging. No files were changed."
echo "Preparing macOS ARM64 beta from $commit"
work=$(mktemp -d /tmp/jbb-beta.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' INT TERM HUP

# Archive exactly one revision. Local profiles, untracked files and target caches stay out.
mkdir "$work/source" "$work/cargo" "$work/tmp"
git archive --format=tar "$commit" | tar -xf - -C "$work/source"
cd "$work/source"
source_dir=$(pwd -P)
export CARGO_HOME="$work/cargo" TMPDIR="$work/tmp" CARGO_TARGET_DIR="$source_dir/target"
unset CARGO_BUILD_TARGET RUSTFLAGS RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER ZIPOPT UNZIP UNZIPOPT
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=/build/home"$'\x1f'"--remap-path-prefix=$work=/build/temp"$'\x1f'"--remap-path-prefix=/private$work=/build/temp"
export CFLAGS="-ffile-prefix-map=$work=/build/temp -ffile-prefix-map=/private$work=/build/temp"
export CXXFLAGS="$CFLAGS"
# Let the Apple linker remove debug and local symbols before its ARM64 signature.
# This avoids a separate rust-objcopy pass that may not find libLLVM on macOS.
export CARGO_PROFILE_RELEASE_STRIP=none
export CARGO_ENCODED_RUSTFLAGS+=$'\x1f-C\x1flink-arg=-Wl,-S,-x'
export CARGO_ENCODED_RUSTFLAGS+=$'\x1f'"--remap-path-prefix=$(rustc --print sysroot)=/build/rust"
rust_info=$(rustc -vV)
grep -Fxq 'host: aarch64-apple-darwin' <<< "$rust_info" ||
  fail "Use the native Rust toolchain pinned in rust-toolchain.toml."
echo "1/3 Building the worker and companion CLI for the local check..."
cargo build --quiet --locked --release --target aarch64-apple-darwin -p jbb-agent -p jbb-cli
[[ $(lipo -archs "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/jbb") == arm64 ]] ||
  fail "Expected an ARM64 companion CLI."
echo "2/3 Testing the extracted worker and isolated HTTPS pairing..."
node scripts/beta.mjs --mac-target
echo "3/3 Verifying SHA-256 and copying only the tested outputs..."
cd dist
archives=(jbb-v*-macos-arm64-worker.zip)
[[ ${#archives[@]} == 1 && -f ${archives[0]} ]] || fail "Expected exactly one new Mac ZIP."
file=${archives[0]}
shasum -a 256 -c "$file.sha256"
dest="$root/dist"
[[ ! -L "$dest" ]] || fail "Refusing a symlinked destination."
mkdir -p "$dest"
for f in "$file" "$file.sha256"; do
  [[ ! -L "$dest/$f" && ! -d "$dest/$f" ]] || fail "Invalid destination for $f"
done
cp "$file" "$file.sha256" "$dest/"
cd "$dest"
shasum -a 256 -c "$file.sha256"
printf 'Ready for private review: dist/%s and dist/%s.sha256\n' "$file" "$file"
echo "No Developer ID signing, notarization, installation, tag, release or upload was performed."
