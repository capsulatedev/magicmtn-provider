#!/bin/sh
# Builds a MagicMtn provider package: dist/capsulate-<version>-<os>-<arch>.tar.gz holding package.json,
# the provider executable and LICENSE (the layout `magic provider install --file` takes).
set -eu
cd "$(dirname "$0")"
test -f LICENSE || { echo "LICENSE is missing: the package needs the provider's license" >&2; exit 1; }
cargo build --release --locked
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
case "$(uname -s)" in Linux) os=linux ;; Darwin) os=macos ;; *) echo "unsupported OS" >&2; exit 1 ;; esac
case "$(uname -m)" in x86_64|amd64) arch=x86_64 ;; arm64|aarch64) arch=aarch64 ;; *) echo "unsupported arch" >&2; exit 1 ;; esac
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp target/release/magicmtn-provider-capsulate "$stage/provider"
cp LICENSE "$stage/LICENSE"
if command -v sha256sum >/dev/null 2>&1; then sum=$(sha256sum "$stage/provider" | cut -d' ' -f1)
else sum=$(shasum -a 256 "$stage/provider" | cut -d' ' -f1); fi
printf '{"name":"capsulate","version":"%s","protocol_version":4,"os":"%s","arch":"%s","sha256":"%s"}' \
  "$version" "$os" "$arch" "$sum" > "$stage/package.json"
mkdir -p dist
out="dist/capsulate-$version-$os-$arch.tar.gz"
COPYFILE_DISABLE=1 tar --format=ustar -czf "$out" -C "$stage" package.json provider LICENSE
echo "$out"
