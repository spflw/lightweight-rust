#!/bin/sh
# Install one local, already downloaded Rust CLI. Never fetch or run a payload.
set -eu

case "$#" in
  2) ;;
  *) echo "Usage: sh rust/install-local.sh lightweight ASSET_DIRECTORY" >&2; exit 2 ;;
esac
case "$1" in
  lightweight) name=$1 ;;
  *) echo "Unknown edition: $1" >&2; exit 2 ;;
esac
case "$(uname -s)" in
  Darwin) os=macos ;;
  Linux) os=linux ;;
  *) echo 'Unsupported operating system' >&2; exit 2 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) arch=arm64 ;;
  x86_64|amd64) arch=x64 ;;
  *) echo 'Unsupported architecture' >&2; exit 2 ;;
esac
asset="$name-$os-$arch"
src=$2
dest=${BIN_DIR:-"$HOME/.local/bin"}
case "$dest" in
  /*) ;;
  *) dest="$PWD/$dest" ;;
esac
expected=$(awk -v file="$asset" '$2 == file && NF == 2 { print $1; matches++ }
  END { if (matches != 1) exit 1 }' < "$src/SHA256SUMS.txt") || {
  echo "Expected exactly one checksum for $asset" >&2
  exit 1
}
[ ! -d "$dest/$name" ] || { echo "Destination is a directory: $dest/$name" >&2; exit 1; }
mkdir -p "$dest"
stage=$(mktemp "$dest/.$name.XXXXXXXX")
trap 'rm -f "$stage"' EXIT
trap 'exit 1' HUP INT TERM
cat < "$src/$asset" > "$stage"
if command -v sha256sum >/dev/null 2>&1; then
  sum=$(sha256sum < "$stage")
else
  sum=$(shasum -a 256 < "$stage")
fi
[ "${sum%% *}" = "$expected" ] || { echo "SHA-256 mismatch: $asset" >&2; exit 1; }
chmod 755 "$stage"
mv -f "$stage" "$dest/$name"
printf 'Installed %s\n' "$dest/$name"
