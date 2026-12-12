#!/usr/bin/env python3
"""Collect upstream notice text for the Cargo artifacts of one binary build."""
import argparse
from collections import defaultdict
import json
import re
import sys
import tomllib
from pathlib import Path

NOTICE = re.compile(
    r"^(?:licen[cs]e|copying|copyright|notice|unlicense|patents)(?:[-_.].*)?$",
    re.IGNORECASE,
)
SOURCE_AND_ATTRIBUTION = {
    ".rs", ".h", ".hpp", ".c", ".cc", ".cpp", ".s", ".asm", ".inc", ".m",
    ".mm", ".go", ".pl", ".py", ".cmake",
}
COPYRIGHT_LINE = re.compile(
    r"^[ \t]*(?:(?://+|/\*+|\*+|#+|;|--)[ \t]*)?"
    r"(?:Copyright\b|SPDX-FileCopyrightText:)",
    re.IGNORECASE,
)
DOC_DIRECTORY = {"licenses", "licences", "copying", "notices"}
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index#"
MAX_NOTICE_BYTES = 8 * 1024 * 1024
WINAPI_IMPORT_NAMES = {"winapi-x86_64-pc-windows-gnu", "winapi-i686-pc-windows-gnu"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def parse_build(build, binary, workspace):
    packages = {}
    seen_binary = completed = False
    with build.open(encoding="utf-8-sig") as file:
        for line in file:
            if not line.strip():
                continue
            record = json.loads(line)
            if record.get("reason") == "build-finished":
                completed = record.get("success") is True
            if record.get("reason") != "compiler-artifact":
                continue
            source = record["package_id"]
            manifest = Path(record["manifest_path"]).resolve(strict=True)
            executable = record.get("executable")
            if executable and Path(executable).resolve() == binary:
                seen_binary = True
                require(source.startswith("path+") and manifest.is_relative_to(workspace),
                        "Target binary is not a package in this checkout.")
            if source.startswith("path+") and manifest.is_relative_to(workspace):
                # The project's own license and embedded-asset notices are shipped separately.
                continue
            require(source.startswith(CRATES_IO), f"Unreviewed source for compiled crate: {manifest.parent.name}")
            package = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
            key = package["name"], package["version"]
            require(source == f"{CRATES_IO}{key[0]}@{key[1]}", f"Artifact identity changed: {key}")
            previous = packages.setdefault(key, (package, manifest.parent))
            require(previous[1] == manifest.parent, f"Two source roots for compiled crate {key}")
    require(completed and seen_binary and packages, "Cargo log does not represent a complete build of the packaged executable.")
    return packages


def path_under(root, path):
    return not path.is_symlink() and path.resolve(strict=True).is_relative_to(root)


def licenses_of(root, package, built_packages):
    paths = {}
    for path in root.rglob("*"):
        rel = path.relative_to(root)
        in_license_dir = any(segment.casefold() in DOC_DIRECTORY for segment in rel.parts[:-1])
        if path.is_file() and (NOTICE.fullmatch(path.name) or in_license_dir):
            require(path_under(root, path), f"Notice link escapes crate: {rel.as_posix()}")
            paths[rel.as_posix()] = path

    declared = package.get("license-file")
    if declared:
        path = root / declared
        require(path.is_file() and path_under(root, path), f"Declared license file missing: {package['name']}")
        paths[path.resolve().relative_to(root).as_posix()] = path

    # winapi-rs 0.4.0's GNU import-library-only crates were published without
    # their workspace-root LICENSE files. Their manifest points to winapi-rs,
    # whose v0.3.9 main crate in the same build carries both upstream texts.
    if not paths and package["name"] in WINAPI_IMPORT_NAMES and package["version"] == "0.4.0":
        _, winapi_root = built_packages.get(("winapi", "0.3.9"), (None, None))
        require(winapi_root is not None, "Missing matching winapi-rs root notices.")
        require(package.get("repository") == "https://github.com/retep998/winapi-rs",
                "Unrecognized winapi import library source.")
        for name in ("LICENSE-APACHE", "LICENSE-MIT"):
            path = winapi_root / name
            require(path.is_file() and path_under(winapi_root, path), f"Missing winapi-rs root {name}.")
            paths[f"winapi-rs/{name} (from winapi 0.3.9)"] = path
    require(paths, f"No full upstream notice files in compiled crate {package['name']} {package['version']}.")
    require(declared or any(
        name.rsplit("/", 1)[-1].casefold().startswith(("license", "licence", "copying", "unlicense"))
        or any(part.casefold() in DOC_DIRECTORY for part in name.split("/")[:-1])
        for name in paths
    ), f"Copyright notices but no license terms for {package['name']}.")
    return paths


def source_notices(root):
    """Preserve distinct leading copyright attributions not repeated in LICENSE."""
    found = defaultdict(set)
    for path in root.rglob("*"):
        if not (path.suffix.lower() in SOURCE_AND_ATTRIBUTION
                or path.name.casefold().startswith(("readme", "authors", "credits", "acknowledg"))
                or path.name in {"CMakeLists.txt", "Makefile"}):
            continue
        if not path.is_file() or not path_under(root, path):
            continue
        with path.open("rb") as file:
            lines = file.read(32768).decode("utf-8", errors="replace").splitlines()[:100]
        rel = path.relative_to(root).as_posix()
        for line in lines:
            if COPYRIGHT_LINE.match(line):
                found[line.strip()].add(rel)
    return found


def notice_text(path):
    raw = path.read_bytes()
    require(0 < len(raw) <= MAX_NOTICE_BYTES and b"\0" not in raw, "Input is not a usable upstream text notice.")
    try:
        return raw.decode("utf-8-sig")
    except UnicodeDecodeError:
        # Retain exact codepoints for legacy single-byte text licenses.
        return raw.decode("latin-1")


def emit(output, packages, *, include_nsis=True):
    with output.open("x", encoding="utf-8", newline="\n") as file:
        def put(*args):
            print(*args, file=file)
        put("FreeHand Rust binary: actual Cargo build inputs")
        put("Includes build dependencies and alternate upstream terms as a conservative superset.")
        put("Project and embedded asset attribution: LICENSE and THIRD_PARTY_NOTICES.md.")
        put("Rust standard library: RUST-STANDARD-LIBRARY-COPYRIGHT.html, copied from the exact toolchain.")
        if include_nsis:
            put("NSIS bootstrap, compression and included plugins: NSIS-COPYING.txt.")
        put("No operating system libraries, Bash or Git are bundled.")
        put()
        put(f"{len(packages)} crates from crates.io emitted compiler-artifact records for this build.")
        put()
        for (name, version), (package, root) in sorted(packages.items()):
            paths = licenses_of(root, package, packages)
            put("=" * 72)
            put(f"{name} {version} — {package.get('license') or 'see upstream license below'}")
            put()
            text = []
            for rel, path in sorted(paths.items()):
                body = notice_text(path)
                text.append(body)
                put(f"--- {rel} ---")
                put(body.rstrip())
                put()
            for header, files in sorted(source_notices(root).items()):
                if any(header.lstrip("#/*; -") in body for body in text):
                    continue
                names = sorted(files)
                origin = names[0] + (f" and {len(names) - 1} other source file(s)" if len(names) > 1 else "")
                put(f"[{origin}] {header}")
            put()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--without-nsis", action="store_true", help="omit NSIS attribution for standalone Unix archives")
    args = parser.parse_args()
    packages = parse_build(args.cargo_log, args.binary.resolve(strict=True), args.workspace.resolve(strict=True))
    emit(args.out, packages, include_nsis=not args.without_nsis)
    print(f"Collected full notices for {len(packages)} actual Cargo build inputs.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError) as err:
        sys.exit(f"Cannot package Rust dependency notices: {err}")
