#!/usr/bin/env bash
# Package the official native console build; never publishes or uploads.
set -euo pipefail
export LC_ALL=C COPYFILE_DISABLE=1

if [[ $# != 5 ]]; then
    echo "Usage: $0 EDITION TARGET BINARY CARGO_JSONL NEW_OUTPUT_DIRECTORY" >&2
    exit 2
fi
edition=$1
target=$2
exe=$3
cargo_log=$4
output=$5
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
python=${PYTHON_BIN:-python3}
cd -- "$repo"

case "$edition" in
    darkmode|lightweight) ;;
    *) echo "Unsupported Rust edition" >&2; exit 2 ;;
esac
case "$target:$(uname -s):$(uname -m)" in
    aarch64-apple-darwin:Darwin:arm64|x86_64-unknown-linux-gnu:Linux:x86_64) ;;
    *) echo "This gate must run on its native CPU and OS" >&2; exit 2 ;;
esac
[[ "$exe" = /* && "$cargo_log" = /* && "$output" = /* ]]
[[ -f "$exe" && ! -L "$exe" && -f "$cargo_log" && ! -L "$cargo_log" ]]
[[ ! -e "$output" && ! -L "$output" ]]

version=$("$python" -I -B -c "import tomllib; print(tomllib.load(open('rust/Cargo.toml','rb'))['workspace']['package']['version'])")
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ || "${RELEASE_VERSION:-$version}" != "$version" ]]; then
    echo "The actual Cargo version does not match the requested release version" >&2
    exit 2
fi
toolchain=${RUSTUP_TOOLCHAIN:-1.98.1}
std_notice="$(rustc "+$toolchain" --print sysroot)/share/doc/rust/COPYRIGHT-library.html"
[[ -s "$std_notice" ]]

name="$edition-rust-v$version-$target"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
package="$scratch/$name"
mkdir -p -- "$package" "$scratch/unpack"
install -m 755 -- "$exe" "$package/$edition"
cp -- LICENSE "$package/LICENSE"
cp -- licenses/third-party.md "$package/THIRD_PARTY_NOTICES.md"
cp -- "$std_notice" "$package/RUST-STANDARD-LIBRARY-COPYRIGHT.html"
"$python" -I -B scripts/collect-rust-notices.py --without-nsis \
    --cargo-log "$cargo_log" --binary "$exe" --workspace "$repo/rust" \
    --out "$package/RUST-THIRD-PARTY-NOTICES.txt"

platform_note=''
case "$target" in
    aarch64-apple-darwin)
        # Re-sign the archived copy locally so Apple Silicon can load it.
        # This is ad-hoc, not a Developer ID signature or notarization.
        /usr/bin/codesign --force --sign - "$package/$edition"
        /usr/bin/codesign --verify --strict "$package/$edition"
        file -b "$package/$edition" | grep -E '^Mach-O 64-bit executable arm64'
        minimum=$(/usr/bin/vtool -show-build "$package/$edition" | awk '$1=="minos" {print $2}')
        [[ "$minimum" = 11.0 ]]
        /usr/bin/otool -L "$package/$edition" | awk '
            NR > 1 && $1 !~ "^/usr/lib/" && $1 !~ "^/System/Library/" { exit 1 }
        '
        platform_note="Apple Silicon; binary deployment target macOS $minimum. Ad-hoc signed, not notarized."
        ;;
    x86_64-unknown-linux-gnu)
        readelf -h "$package/$edition" | grep -E 'Machine: +Advanced Micro Devices X86-64'
        readelf -l --wide "$package/$edition" | grep -E '/[^ ]*ld-linux-x86-64\.so\.2'
        readelf -d --wide "$package/$edition" | awk '
            /NEEDED/ && $0 !~ /\[(libgcc_s\.so\.1|libc\.so\.6|libm\.so\.6|libpthread\.so\.0|libdl\.so\.2|librt\.so\.1|ld-linux-x86-64\.so\.2)\]/ { exit 1 }
        '
        minimum=$(readelf --version-info --wide "$package/$edition" | \
            grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/^GLIBC_//' | sort -V | tail -n 1)
        [[ -n "$minimum" ]]
        platform_note="Linux x86_64; requires glibc >= $minimum (not an Alpine/musl binary)."
        ;;
esac

revision=$(git -C "$repo" rev-parse --verify HEAD)
if [[ "${GITHUB_SHA:-$revision}" != "$revision" ]] || ! git -C "$repo" diff --quiet HEAD --; then
    echo "Package only a clean checkout of the selected source commit" >&2
    exit 2
fi
printf '%s\n' \
    "Application: $edition $version" "Source commit: $revision" "Target: $target" \
    "Rust: $(rustc "+$toolchain" --version)" "Platform: $platform_note" \
    > "$package/BUILD.txt"
cat > "$package/README.txt" <<INFO
$edition $version, native Rust console app
$platform_note

Open a terminal here and run ./$edition --version, then ./$edition.
Shell tools need Bash and run with your permissions; use trusted workspaces.
A live provider is optional until you start a model call; configure it with /connect.

LICENSE, THIRD_PARTY_NOTICES.md, RUST-THIRD-PARTY-NOTICES.txt and
RUST-STANDARD-LIBRARY-COPYRIGHT.html are part of this archive.
INFO
archive="$scratch/$name.tar.gz"
tar -C "$scratch" -czf "$archive" "$name"

# Verify the archive's exact file set and byte preservation before extraction.
"$python" -I -B - "$archive" "$package" "$edition" <<'PY'
from pathlib import Path, PurePosixPath
import sys
import tarfile

archive, package = map(Path, sys.argv[1:3])
edition = sys.argv[3]
expected = {edition, "LICENSE", "THIRD_PARTY_NOTICES.md", "RUST-THIRD-PARTY-NOTICES.txt",
            "RUST-STANDARD-LIBRARY-COPYRIGHT.html", "README.txt", "BUILD.txt"}
seen = set()
with tarfile.open(archive, "r:gz") as source:
    for member in source.getmembers():
        name = PurePosixPath(member.name)
        if name.parts == (package.name,) and member.isdir():
            continue
        if not (len(name.parts) == 2 and name.parts[0] == package.name and member.isfile()
                and name.name in expected and name.name not in seen):
            sys.exit("Unexpected native archive member")
        stream = source.extractfile(member)
        if stream is None or stream.read() != (package / name.name).read_bytes():
            sys.exit("Packed bytes changed")
        if name.name == edition and not (member.mode & 0o111):
            sys.exit("The packed app lost its executable mode")
        seen.add(name.name)
if seen != expected:
    sys.exit("Native archive is incomplete")
PY
tar -C "$scratch/unpack" -xzf "$archive"
checked="$scratch/unpack/$name/$edition"
"$python" -I -B scripts/smoke-cli.py --edition "$edition" --exe "$checked" --bash /bin/bash

mkdir -- "$output"
cp -- "$archive" "$output/"
"$python" -I -B - "$output/$name.tar.gz" "$output/SHA256SUMS" <<'PY'
import hashlib
from pathlib import Path
import sys

archive, checksum = map(Path, sys.argv[1:])
with archive.open("rb") as stream:
    digest = hashlib.file_digest(stream, "sha256").hexdigest()
checksum.write_text(f"{digest}  {archive.name}\n", encoding="ascii")
PY
