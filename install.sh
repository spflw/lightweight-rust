#!/bin/sh
# Install the pinned, prebuilt release without modifying your shell configuration.
set -eu
umask 077
py=$(command -v python3 2>/dev/null || :)
case "$py" in
    /*) ;;
    *) printf '%s\n' 'Install requires an existing Python 3.9+ (installer only). See INSTALL-UNIX.md for manual installation.' >&2; exit 1 ;;
esac
# On macOS /usr/bin/python3 may be a stub that opens the CLT installation dialog.
if [ "$py" = /usr/bin/python3 ] && [ "$(uname -s)" = Darwin ] &&
    ! /usr/bin/xcode-select -p >/dev/null 2>&1; then
    printf '%s\n' 'No usable Python 3 found. Install your own Python 3.9+ or follow the manual release instructions; no tools were installed.' >&2
    exit 1
fi
export NETCRAWLER_INSTALLER_SCRIPT="$0"
exec "$py" -I -S -B - "$@" <<'PY_INSTALL'
import argparse
import contextlib
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import secrets
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unicodedata
from urllib.parse import urljoin, urlsplit

REPO = "spflw/lightweight-rust"
COMMAND = REPO.split("/")[1]
EDITION, FLAVOR = COMMAND.rsplit("-", 1)
RELEASE = f"https://github.com/{REPO}/releases"
RELEASE_API = f"https://api.github.com/repos/{REPO}/releases"
SOURCE_RAW = f"https://raw.githubusercontent.com/{REPO}"
NOTICE_MARKER = "<!-- netcrawler-release-notices-v1"
LEGAL_CAPS = {"LICENSE": 2 * 1024**2, **{
    f"THIRD-PARTY-NOTICES-{platform}.txt": 16 * 1024**2
    for platform in ("macos-arm64", "linux-x86_64", "windows-x64")
}}
LINUX_GLIBC = (2, 17) if FLAVOR == "py" else (2, 39)
MAX_DOWNLOAD = 128 * 1024**2
MAX_NOTICES = 16 * 1024**2
MAX_LICENSE = 2 * 1024**2
MAX_RECORD = 65536
MAX_METADATA = 256 * 1024
NUMBER = r"(?:0|[1-9][0-9]{0,5})"
TAG_PATTERN = rf"v{NUMBER}\.{NUMBER}\.{NUMBER}"
VERSION = re.compile(TAG_PATTERN)
SLOT = re.compile(TAG_PATTERN + r"-[0-9a-f]{64}(?:-repair-[0-9a-f]{16})?")
SHA256 = re.compile(r"[0-9a-f]{64}")
ASSET_DIGEST = re.compile(r"sha256:([0-9a-f]{64})")
FULL_COMMIT = re.compile(r"[0-9a-f]{40}")
UID = os.geteuid()
OWNER = {"schema": 1, "repo": REPO}
GH_ASSET_HOSTS = {"release-assets.githubusercontent.com", "objects.githubusercontent.com"}


class Problem(Exception):
    pass


def require(condition, message):
    if not condition:
        raise Problem(message)


def triplet(s):
    m = re.fullmatch(r"([0-9]{1,3})\.([0-9]{1,3})(?:\.([0-9]{1,3}))?", s)
    return tuple(int(v or "0") for v in m.groups()) if m else None


def target(os_name, arch, version="", libc=""):
    if os_name == "Darwin":
        require(arch in ("arm64", "aarch64"),
                "No macOS Intel asset. On Apple Silicon, use a native ARM terminal and Python.")
        require(triplet(version) and triplet(version) >= (11, 0, 0),
                "This Apple Silicon asset declares macOS 11.0 or newer.")
        return "macos-arm64"
    if os_name == "Linux":
        require(arch in ("x86_64", "amd64"), "No prebuilt asset for this Linux architecture (x86_64 only).")
        current = triplet(libc.removeprefix("glibc ")) if libc.startswith("glibc ") else None
        minimum = ".".join(str(n) for n in LINUX_GLIBC)
        require(current and current[:2] >= LINUX_GLIBC,
                f"This Linux asset requires glibc {minimum} or newer; Alpine/musl is not supported.")
        return "linux-x86_64"
    raise Problem("No supported Unix asset. Use the release instructions for your OS.")


def host_target():
    info = os.uname()
    mac, libc = "", ""
    if info.sysname == "Darwin":
        mac = subprocess.check_output(
            ["/usr/bin/sw_vers", "-productVersion"], text=True, timeout=5,
            env={**os.environ, "SYSTEM_VERSION_COMPAT": "0"},
        ).strip()
    if info.sysname == "Linux":
        with contextlib.suppress(ValueError, OSError):
            libc = os.confstr("CS_GNU_LIBC_VERSION") or ""
    return target(info.sysname, info.machine, mac, libc)


def version_tag(tag):
    require(isinstance(tag, str) and VERSION.fullmatch(tag), "Use a stable release tag, e.g. v1.0.0.")
    return tuple(map(int, tag[1:].split(".")))


def asset_name(tag, platform):
    return f"{EDITION}-{'python' if FLAVOR == 'py' else 'rust'}-{tag}-{platform}"


def release_url(tag, name):
    return f"{RELEASE}/download/{tag}/{name}"


def fetch_url(curl, initial, name, output, cap, seconds, *, metadata=False, executable=False):
    url = initial
    deadline = time.monotonic() + seconds

    def cap_file():
        soft, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
        limit = min(v for v in (cap, soft, hard) if v >= 0)
        resource.setrlimit(resource.RLIMIT_FSIZE, (limit, limit))

    for _ in range(5):
        for attempt in range(2):
            output.unlink(missing_ok=True)
            remaining = max(0, int(deadline - time.monotonic()))
            require(remaining, f"Download timed out: {name}.")
            flags = [curl, "-q", "--silent", "--show-error", "--globoff", "--proto", "=https",
                     "--proto-redir", "=https", "--tlsv1.2", "--connect-timeout", "12",
                     "--max-time", str(remaining), "--max-filesize", str(cap), "--output", str(output),
                     "--write-out", "%{http_code}\n%{redirect_url}"]
            if metadata:
                flags += ["--header", "Accept: application/vnd.github+json", "--header", "Cache-Control: no-cache"]
            flags += ["--url", url]
            reply = subprocess.run(flags, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   preexec_fn=cap_file, timeout=remaining + 2, check=False)
            # Curl 28 with no HTTP response can be a transient connect/TLS timeout.
            # Retry this exact approved hop once, inside the original total deadline.
            observed_status = reply.stdout.partition(b"\n")[0]
            if (attempt == 0 and reply.returncode == 28 and observed_status == b"000"
                    and deadline - time.monotonic() > 1.25):
                time.sleep(0.25)
                continue
            break
        require(reply.returncode == 0, f"Could not download {name} securely (curl {reply.returncode}).")
        status, _, redirect = reply.stdout.partition(b"\n")
        if status == b"200":
            require(output.is_file() and 0 < output.stat().st_size <= cap, f"Empty or oversized {name}.")
            return
        if status == b"404":
            raise Problem(f"The release does not provide {name}. See {RELEASE}.")
        if status not in (b"301", b"302", b"303", b"307", b"308"):
            code = status.decode() if re.fullmatch(rb"[0-9]{3}", status) else "unknown status"
            raise Problem(f"Download failed for {name} (HTTP {code}).")
        require(executable, "Refusing a redirect from the exact GitHub metadata or immutable repository file URL.")
        require(0 < len(redirect) < 8192 and all(32 < b < 127 for b in redirect),
                "GitHub returned an unsafe redirect.")
        url = urljoin(url, redirect.decode("ascii"))
        parts = urlsplit(url)
        asset_url = (parts.scheme == "https" and parts.netloc in GH_ASSET_HOSTS
                     and parts.path.startswith("/github-production-release-asset")
                     and not parts.fragment and "\\" not in url)
        require(url == initial or asset_url, "Refusing a redirect outside this GitHub Release's HTTPS asset hosts.")
    raise Problem(f"Too many redirects for {name}.")


def metadata_pairs(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, "The release metadata contains duplicate fields.")
        result[key] = value
    return result


def legal_marker(body, tag, platform):
    require(isinstance(body, str) and body.count(NOTICE_MARKER) == 1,
            "Release must contain exactly one repository notices marker.")
    line = next((line for line in body.splitlines() if NOTICE_MARKER in line), "")
    prefix, trailing = NOTICE_MARKER + " ", " -->"
    require(0 < len(line) <= 8192 and line.startswith(prefix) and line.endswith(trailing),
            "Malformed repository notices marker.")
    try:
        info = json.loads(line[len(prefix):-len(trailing)], object_pairs_hook=metadata_pairs)
    except ValueError:
        raise Problem("Malformed repository notices marker JSON.") from None
    require(isinstance(info, dict) and set(info) == {"tag", "commit", "files"} and info["tag"] == tag
            and isinstance(info["commit"], str) and FULL_COMMIT.fullmatch(info["commit"]),
            "Repository notices must name the exact release tag and an immutable full commit.")
    files = info["files"]
    notice = f"THIRD-PARTY-NOTICES-{platform}.txt"
    require(isinstance(files, dict) and files.keys() <= LEGAL_CAPS.keys()
            and {"LICENSE", notice} <= files.keys(), "Missing or unexpected file in repository notices metadata.")
    for name, f in files.items():
        require(isinstance(f, dict) and set(f) == {"size", "sha256"}
                and type(f["size"]) is int and 0 < f["size"] <= LEGAL_CAPS[name]
                and isinstance(f["sha256"], str) and SHA256.fullmatch(f["sha256"]),
                f"Invalid size or SHA-256 for repository file {name}.")
    commit = info["commit"]
    return [
        (f"{SOURCE_RAW}/{commit}/LICENSE", "LICENSE", files["LICENSE"]["sha256"], files["LICENSE"]["size"]),
        (f"{SOURCE_RAW}/{commit}/release-notices/{tag}/{notice}", "THIRD-PARTY-NOTICES.txt",
         files[notice]["sha256"], files[notice]["size"]),
    ]


def release_target(curl, requested, platform, output):
    suffix = f"tags/{requested}" if requested else "latest"
    fetch_url(curl, f"{RELEASE_API}/{suffix}", "public release metadata", output, MAX_METADATA, 40,
              metadata=True)
    metadata = json.loads(output.read_bytes(), object_pairs_hook=metadata_pairs)
    require(isinstance(metadata, dict), "GitHub did not return a release descriptor.")
    tag = metadata.get("tag_name")
    version_tag(tag)
    require(not requested or tag == requested, "GitHub did not return the exact requested release.")
    idx = metadata.get("id")
    require(type(idx) is int and idx > 0
            and metadata.get("url") == f"{RELEASE_API}/{idx}"
            and metadata.get("html_url") == f"{RELEASE}/tag/{tag}",
            "Release metadata is not for the exact official repository/tag.")
    require(metadata.get("draft") is False and metadata.get("prerelease") is False
            and isinstance(metadata.get("published_at"), str) and metadata["published_at"],
            "Only published stable releases are supported; no drafts or prereleases.")
    name = asset_name(tag, platform)
    assets = metadata.get("assets")
    require(isinstance(assets, list) and all(isinstance(asset, dict) and isinstance(asset.get("name"), str)
                                             for asset in assets), "Invalid release asset list.")
    candidates = [asset for asset in assets if asset["name"] == name]
    require(len(candidates) == 1, f"No unique verified executable for this target: {name}. See {RELEASE}/tag/{tag}.")
    asset = candidates[0]
    asset_id, size, digest = asset.get("id"), asset.get("size"), asset.get("digest")
    require(type(asset_id) is int and asset_id > 0 and asset.get("state") == "uploaded"
            and asset.get("url") == f"{RELEASE_API}/assets/{asset_id}"
            and asset.get("browser_download_url") == release_url(tag, name),
            "The raw executable is incomplete or points outside the exact repository/tag.")
    require(type(size) is int and 0 < size <= MAX_DOWNLOAD and isinstance(digest, str)
            and ASSET_DIGEST.fullmatch(digest),
            "The raw executable has no valid GitHub SHA-256 and size; nothing was installed.")
    legal = legal_marker(metadata.get("body"), tag, platform)
    return tag, name, size, ASSET_DIGEST.fullmatch(digest)[1], legal


def sha_file(file):
    digest = hashlib.sha256()
    for chunk in iter(lambda: file.read(1024**2), b""):
        digest.update(chunk)
    return digest.hexdigest()


def verify_release_file(path, expected, size, name):
    with path.open("rb") as f:
        require(os.fstat(f.fileno()).st_size == size, f"Size mismatch for {name}; nothing was installed.")
        require(sha_file(f) == expected, f"SHA-256 mismatch for {name}; nothing was installed.")


def executable_for(path, platform):
    # Check format and architecture only. Installation never executes a release file.
    with path.open("rb") as f:
        head = f.read(64)
    require(len(head) == 64, "The release executable is truncated.")
    if platform == "macos-arm64":
        magic, cpu, _, kind = struct.unpack_from("<IIII", head)
        require((magic, cpu, kind) == (0xFEEDFACF, 0x0100000C, 2),
                "The macOS asset is not a thin ARM64 Mach-O executable.")
    else:
        kind, cpu, version = struct.unpack_from("<HHI", head, 16)
        require(head[:7] == b"\x7fELF\x02\x01\x01" and kind in (2, 3) and (cpu, version) == (62, 1),
                "The Linux asset is not a little-endian x86_64 ELF executable.")


def bundle_key(tag, binary_sha, license_sha, notices_sha):
    records = f"{binary_sha}\n{license_sha}\n{notices_sha}\n".encode("ascii")
    return f"{tag}-{hashlib.sha256(records).hexdigest()}"


def node(path):
    try:
        return path.lstat()
    except FileNotFoundError:
        return None


def safe_dir(path, create=False, private=False):
    st = node(path)
    if st is None and create:
        try:
            path.mkdir(mode=0o700)
        except FileExistsError:
            pass
        st = node(path)
    if st is None:
        return False
    require(stat.S_ISDIR(st.st_mode) and st.st_uid == UID and not st.st_mode & (0o077 if private else 0o022),
            f"Not a safe user-owned directory: {path}. No files were replaced.")
    return True


def regular(st, mode=None):
    return (stat.S_ISREG(st.st_mode) and st.st_uid == UID and st.st_nlink == 1
            and not st.st_mode & 0o022 and (mode is None or stat.S_IMODE(st.st_mode) == mode))


def read_safe(path, mode):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        st = os.fstat(f.fileno())
        require(regular(st, mode) and st.st_size <= MAX_RECORD, f"Not an installer-owned record: {path}.")
        return f.read(MAX_RECORD + 1)


def as_json(value):
    return (json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True) + "\n").encode()


def save_record(path, data, mode=0o600):
    if node(path):
        read_safe(path, mode)
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".record-", delete=False) as f:
        tmp = Path(f.name)
        try:
            os.fchmod(f.fileno(), mode)
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
            os.replace(tmp, path)
        finally:
            tmp.unlink(missing_ok=True)


def payload_map(base):
    expected = {EDITION: (0o700, MAX_DOWNLOAD), "LICENSE": (0o600, MAX_LICENSE),
                "THIRD-PARTY-NOTICES.txt": (0o600, MAX_NOTICES)}
    require(safe_dir(base, private=True) and set(p.name for p in base.iterdir()) == set(expected),
            "Managed release files are missing or changed.")
    result = {}
    for name, (mode, cap) in expected.items():
        path = base / name
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
            st = os.fstat(f.fileno())
            require(regular(st, mode) and 0 < st.st_size <= cap, "Unexpected managed release file type or size.")
            result[name] = [mode, sha_file(f)]
    return result

class Install:
    def __init__(self):
        home = Path(os.environ.get("HOME") or str(Path.home()))
        require(home.is_absolute(), "HOME must be an absolute path.")
        self.home = home.resolve(strict=True)
        require(not any(unicodedata.category(c) in ("Cc", "Cf", "Cs") for c in str(self.home)),
                "HOME contains unsupported control characters.")
        require(safe_dir(self.home), "A user-owned home directory is required.")
        self.local = self.home / ".local"
        self.pathdir = self.local / "bin"
        self.share = self.local / "share"
        self.family = self.share / "netcrawler-installs"
        self.anchor = self.family / COMMAND
        self.store = self.active = None
        self.link = self.pathdir / COMMAND

    def layout(self, create=False):
        for p in (self.local, self.pathdir, self.share, self.family):
            safe_dir(p, create=create)
        prefix = f".{COMMAND}-store-"
        marker = node(self.anchor)
        if marker is None and create:
            # Prepare ownership in a private slot before exposing the stable store name.
            # Only the no-overwrite relative symlink makes it the selected store.
            prepared = Path(tempfile.mkdtemp(prefix=prefix, dir=self.family))
            save_record(prepared / "owner.json", as_json(OWNER))
            try:
                os.symlink(prepared.name, self.anchor)
            except FileExistsError:
                pass  # Revalidate the winner; never replace it.
            marker = node(self.anchor)
        if marker is None:
            return False
        failure = f"Existing store is not managed by this installer: {self.anchor}."
        require(stat.S_ISLNK(marker.st_mode) and marker.st_uid == UID, failure)
        chosen = os.readlink(self.anchor)
        require(re.fullmatch(re.escape(prefix) + r"[a-z0-9_]{6,32}", chosen), failure)
        store = self.family / chosen
        require(safe_dir(store, private=True), failure)
        owner = store / "owner.json"
        require(node(owner) and read_safe(owner, 0o600) == as_json(OWNER), failure)
        self.store = store
        self.active = store / "launch"
        return True

    @contextlib.contextmanager
    def lock(self):
        fd = os.open(self.store / "lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
        try:
            require(regular(os.fstat(fd), 0o600), "Unsafe installer lock.")
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise Problem("Another installer operation is in progress.") from None
            yield
        finally:
            os.close(fd)

    def entry_record(self):
        record = self.store / "entry.json"
        if not node(record):
            return None
        raw = read_safe(record, 0o600)
        data = json.loads(raw)
        require(isinstance(data, dict) and set(data) == {"dev", "ino"} and
                all(type(v) is int and v >= 0 for v in data.values()) and as_json(data) == raw,
                "Unexpected launcher ownership record; no files were replaced.")
        return data

    def verify_link(self, owned):
        st = node(self.link)
        if st is None:
            if owned:
                self.entry_record()  # Never overwrite or remove a malformed receipt.
            return False
        identity = {"dev": st.st_dev, "ino": st.st_ino}
        require(owned and stat.S_ISLNK(st.st_mode) and st.st_uid == UID
                and self.entry_record() == identity and os.readlink(self.link) == str(self.active),
                f"{self.link} already exists and is not owned by this installer; it was not changed.")
        return True

    def wrapper(self, current, previous):
        require(isinstance(current, str) and SLOT.fullmatch(current)
                and (previous is None or (isinstance(previous, str) and SLOT.fullmatch(previous) and previous != current)),
                "Invalid installer release selection.")
        marker = as_json({"active": current, "previous": previous})
        binary = self.store / current / "payload" / EDITION
        return b"#!/bin/sh\n# " + marker + f"exec {shlex.quote(str(binary))} \"$@\"\n".encode()

    def selection(self):
        if not node(self.active):
            return None, None
        data = read_safe(self.active, 0o700)
        lines = data.splitlines(keepends=True)
        require(len(lines) == 3 and lines[1].startswith(b"# "), "Unexpected managed launcher contents.")
        record = json.loads(lines[1][2:])
        require(isinstance(record, dict) and set(record) == {"active", "previous"}
                and data == self.wrapper(record["active"], record["previous"]),
                "Managed launcher was modified; it was not changed.")
        return record["active"], record["previous"]

    def publish(self, current, previous, existing):
        payload = self.wrapper(current, previous)
        if existing:
            save_record(self.active, payload, mode=0o700)
            return
        with tempfile.TemporaryDirectory(prefix=f".{COMMAND}-link-", dir=self.pathdir) as stage:
            pending = Path(stage) / "pending"
            probe = Path(stage) / "probe"
            os.symlink(self.active, pending)
            st = pending.lstat()

            # Publish the already recorded symlink inode as the last operation.
            # Probe that this filesystem links the symlink rather than dereferencing it.
            try:
                os.link(pending, probe, follow_symlinks=False)
            except (OSError, NotImplementedError):
                raise Problem("Atomic launcher publication is unavailable here; no public command was created.") from None
            linked = probe.lstat()
            require(stat.S_ISLNK(linked.st_mode) and (linked.st_dev, linked.st_ino) == (st.st_dev, st.st_ino),
                    "The bin directory cannot publish a verified symlink; no public command was created.")
            probe.unlink()
            save_record(self.store / "entry.json", as_json({"dev": st.st_dev, "ino": st.st_ino}))
            save_record(self.active, payload, mode=0o700)
            try:
                os.link(pending, self.link, follow_symlinks=False)
            except FileExistsError:
                raise Problem(f"{self.link} already exists and was not changed.") from None
            except OSError as err:
                if err.errno in (errno.EXDEV, errno.ENOTSUP, errno.EPERM, errno.ENOSYS):
                    raise Problem("Atomic launcher publication failed; no public command was replaced.") from None
                raise

    def slot(self, key):
        p = self.store / key
        require(SLOT.fullmatch(key) and safe_dir(p, private=True)
                and set(x.name for x in p.iterdir()) == {"receipt.json", "payload"}
                and safe_dir(p / "payload", private=True), f"Unrecognized managed release: {p}.")
        receipt = json.loads(read_safe(p / "receipt.json", 0o600))
        files = payload_map(p / "payload")
        tag = key.split("-", 1)[0]
        require(key.split("-repair-", 1)[0] == bundle_key(
                    tag, files[EDITION][1], files["LICENSE"][1], files["THIRD-PARTY-NOTICES.txt"][1])
                and receipt == {"repo": REPO, "slot": key, "files": files},
                f"Managed release content changed: {p}; it was not overwritten or removed.")
        return p

    def healthy(self, key):
        if not key:
            return False
        try:
            self.slot(key)
            return True
        except (Problem, OSError, ValueError):
            return False

    def keep_previous(self, current, previous, chosen):
        return next((key for key in (current, previous) if key != chosen and self.healthy(key)), None)

    def verify_direction(self, current, tag):
        if current:
            installed = current.split("-", 1)[0]
            require(version_tag(tag) >= version_tag(installed),
                    f"Release {tag} is older than installed {installed}; no downgrade was performed. Use --rollback deliberately.")

    def show_install(self, tag, status="Installed"):
        entry = shlex.quote(str(self.link))
        print(f"{status} {COMMAND} {tag}: {entry}")
        self.guide()

    def reuse(self, tag, key, repair, linked):
        current, previous = self.selection()
        self.verify_direction(current, tag)
        if current and current.startswith(tag + "-"):
            require(current.split("-repair-", 1)[0] == key,
                    "The published files for the installed tag changed; refusing to replace an immutable release.")
            if self.healthy(current):
                if not linked:
                    self.publish(current, self.keep_previous(None, previous, current), False)
                    self.show_install(tag, "Restored")
                else:
                    self.show_install(tag, "Already up to date:")
                return True
            require(repair, "Managed release files failed verification. Re-run with --repair to stage a clean copy without deleting the old files.")
        if node(self.store / key):
            if self.healthy(key):
                self.publish(key, self.keep_previous(current, previous, key), linked)
                self.show_install(tag)
                return True
            require(repair, "An existing bundle failed verification. Re-run with --repair to stage a clean copy without deleting the old files.")
        return False

    def install(self, requested, repair):
        platform = host_target()
        owned = self.layout()
        self.verify_link(owned)
        curl = shutil.which("curl")
        require(curl, "Install requires curl. Nothing was installed.")
        with tempfile.TemporaryDirectory(prefix=f"{COMMAND}-download-") as work:
            scratch = Path(work)
            tag, name, bytes_expected, binary_sha, legal = release_target(
                curl, requested, platform, scratch / "release.json")
            if owned:
                prior, _ = self.selection()
                self.verify_direction(prior, tag)
            key = bundle_key(tag, binary_sha, legal[0][2], legal[1][2])
            if owned:
                with self.lock():
                    if self.reuse(tag, key, repair, self.verify_link(True)):
                        return
            payload = scratch / "payload"
            payload.mkdir(mode=0o700)
            binary = payload / EDITION
            fetch_url(curl, release_url(tag, name), name, binary, bytes_expected, 240, executable=True)
            verify_release_file(binary, binary_sha, bytes_expected, name)
            executable_for(binary, platform)
            for url, local, digest, size in legal:
                target_file = payload / local
                fetch_url(curl, url, local, target_file, size, 90)
                verify_release_file(target_file, digest, size, local)
                content = target_file.read_bytes()
                require(b"\x00" not in content and content.decode("utf-8").strip(),
                        f"The published {local} is not valid plain text.")
                target_file.chmod(0o600)
            binary.chmod(0o700)
            self.layout(create=True)
            with self.lock():
                existed = self.verify_link(True)
                if self.reuse(tag, key, repair, existed):
                    return
                current, previous = self.selection()
                chosen = key
                if node(self.store / chosen):
                    require(repair, "An existing bundle was not replaced.")
                    chosen = f"{key}-repair-{secrets.token_hex(8)}"
                    require(not node(self.store / chosen), "The repair generation already exists; retry without removing any files.")
                keep = self.keep_previous(current, previous, chosen)
                with tempfile.TemporaryDirectory(prefix=".release-", dir=self.store) as stage:
                    new = Path(stage) / "bundle"
                    new.mkdir(mode=0o700)
                    shutil.copytree(payload, new / "payload")
                    save_record(new / "receipt.json", as_json(
                        {"repo": REPO, "slot": chosen, "files": payload_map(new / "payload")}))
                    new.rename(self.store / chosen)
                self.publish(chosen, keep, existed)
        self.show_install(tag)

    def guide(self):
        entry = shlex.quote(str(self.link))
        saved = "./install.sh"
        origin = os.environ.get("NETCRAWLER_INSTALLER_SCRIPT")
        if origin and not any(unicodedata.category(c) in ("Cc", "Cf", "Cs") for c in origin):
            with contextlib.suppress(OSError, ValueError):
                path = Path(origin).absolute()
                if path.is_file():
                    saved = shlex.quote(str(path))
        default_home = shlex.quote(str(self.home / f".{EDITION}"))
        print(f"Verify: {entry} --version")
        print(f"Start: {entry}")
        print("For a non-default provider, enter /connect, then choose its model with /models.")
        print(f"Uninstall (using the same saved installer): sh {saved} --uninstall")
        print(f"Settings and sessions are preserved (default: {default_home}, or your configured home).")
        if os.uname().sysname == "Darwin":
            print("This release is ad-hoc signed, not notarized. macOS may block it; the installer does not change security settings.")

    def repair_action(self, rollback):
        if not self.layout():
            self.verify_link(False)
            if rollback:
                raise Problem(f"No previous managed release for {COMMAND}.")
            print(f"No managed installation for {COMMAND}.")
            return
        with self.lock():
            linked = self.verify_link(True)
            current, previous = self.selection()
            require(not linked or current, "Managed launcher state is incomplete; no files were changed.")
            if rollback:
                require(previous, "No earlier managed release is available to roll back to.")
                self.slot(previous)
                self.publish(previous, current, linked)
                print(f"Rolled back {COMMAND} to {previous.split('-')[0]}.")
                return

            if linked:
                self.link.unlink()
            files = ("launch", 0o700), ("entry.json", 0o600)
            for filename, mode in files:
                p = self.store / filename
                if node(p):
                    read_safe(p, mode)
                    p.unlink()
            retained = []
            for p in sorted(self.store.iterdir()):
                if not SLOT.fullmatch(p.name):
                    continue
                try:
                    shutil.rmtree(self.slot(p.name))
                except (OSError, ValueError, Problem):
                    retained.append(str(p))
            print(f"Removed the managed {COMMAND} launcher and unmodified releases; app data and shell settings were not changed.")
            if retained:
                print("Left modified or unrecognized release files untouched: " + ", ".join(retained))


def main():
    require(sys.version_info >= (3, 9), "The installer needs Python 3.9 or newer; the installed app does not.")
    parser = argparse.ArgumentParser(description=f"Install or update the verified {COMMAND} executable (no sudo or shell edits).",
                                     epilog=f"The default is the latest stable Release: {RELEASE}.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--uninstall", action="store_true", help="remove owned launcher and unmodified bundles; keep app data")
    mode.add_argument("--rollback", action="store_true", help="restore the previous managed bundle, if any")
    mode.add_argument("--print-target", action="store_true", help="print the chosen download URL; offline with --version")
    parser.add_argument("--version", "--tag", dest="version", help="exact stable tag, e.g. v1.0.0 (default: latest stable)")
    parser.add_argument("--repair", action="store_true", help="stage a clean verified copy if installed files failed verification")
    args = parser.parse_args()
    require(not (args.rollback or args.uninstall) or (args.version is None and not args.repair),
            "Do not combine rollback or uninstall with --version or --repair.")
    require(not (args.print_target and args.repair), "--print-target cannot be combined with --repair.")
    if args.version is not None:
        version_tag(args.version)
    if args.print_target:
        platform = host_target()
        if args.version:
            tag, name = args.version, asset_name(args.version, platform)
        else:
            curl = shutil.which("curl")
            require(curl, "Querying a Release requires curl.")
            with tempfile.TemporaryDirectory(prefix=f"{COMMAND}-release-query-") as work:
                tag, name, _, _, _ = release_target(curl, None, platform, Path(work) / "release.json")
        print(release_url(tag, name))
        return
    require(UID != 0, "Use your own account, not root or sudo.")
    if args.uninstall or args.rollback:
        Install().repair_action(args.rollback)
    else:
        Install().install(args.version, args.repair)

if __name__ == "__main__":
    try:
        main()
    except (Problem, OSError, UnicodeError, ValueError, EOFError, subprocess.SubprocessError) as err:
        print(f"{COMMAND} installer: {err}", file=sys.stderr)
        sys.exit(1)
PY_INSTALL
