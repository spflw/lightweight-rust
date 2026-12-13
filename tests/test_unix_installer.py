"""Offline POSIX installer regression tests; never contact GitHub or install real payloads."""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import struct
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "install.sh"
TEXT = SCRIPT.read_text()
REPO = re.search(r'^REPO = "(spflw/[a-z-]+)"$', TEXT, re.M)[1]
NAME = REPO.split("/")[-1]
EDITION, FLAVOR = NAME.rsplit("-", 1)
PYCODE = TEXT.split("<<'PY_INSTALL'\n", 1)[1].rsplit("\nPY_INSTALL", 1)[0]
FAKE_CURL = r'''#!/usr/bin/env python3
import hashlib, os, shutil, sys
from pathlib import Path
from urllib.parse import urlsplit
a = sys.argv[1:]
def get(k):
    return a[a.index(k) + 1]
url = get("--url")
assert a[0] == "-q" and "--location" not in a and get("--proto") == "=https"
assert "@" not in urlsplit(url).netloc and get("--max-filesize").isdigit()
with open(os.environ["CURL_LOG"], "a") as log:
    log.write(url + "\n")
root = Path(os.environ["CURL_FIXTURE"])
u = urlsplit(url)
mode = os.environ.get("CURL_SCENARIO", "")
if mode in ("connect-once","connect-fail","timeout-after-headers","tls-refusal","http-refusal"):
    once = root/("connection-once-"+hashlib.sha256(url.encode()).hexdigest())
    ledger=root/"bounds.log"
    with ledger.open("a") as out:
        out.write(url+" "+get("--connect-timeout")+" "+get("--max-time")+" "+get("--max-filesize")+"\n")
    if mode=="http-refusal":
        sys.stdout.write("503\n")
        raise SystemExit
    if mode=="tls-refusal":
        sys.stdout.write("000\n")
        raise SystemExit(60)
    if mode in ("connect-fail","timeout-after-headers") or not once.exists():
        once.touch()
        Path(get("--output")).write_bytes(b"partial bytes not to be retained")
        sys.stdout.write("200\n" if mode=="timeout-after-headers" else "000\n")
        raise SystemExit(28)
    assert not Path(get("--output")).exists(), "old attempt bytes were not removed"
repo = os.environ["CURL_REPO"]
base = "/"+repo+"/releases/download/"
api = "/repos/"+repo+"/releases/"
if u.hostname == "api.github.com" and u.path.startswith(api):
    if mode == "api-fail":
        raise SystemExit(6)
    if mode == "api-redirect":
        sys.stdout.write("302\nhttps://api.github.com/repos/other/project/releases/latest")
        raise SystemExit
    suffix = u.path.removeprefix(api)
    if suffix == "latest":
        tag = (root/"latest").read_text().strip()
    elif suffix.startswith("tags/"):
        tag = suffix.removeprefix("tags/")
    else:
        raise RuntimeError("unexpected API endpoint")
    p = root/tag/"descriptor.json"
    if not p.is_file():
        print("404\n")
    else:
        shutil.copyfile(p,get("--output"))
        print("200\n")
    raise SystemExit
if u.hostname == "raw.githubusercontent.com" and u.path.startswith("/"+repo+"/"):
    if mode == "legal-redirect":
        sys.stdout.write("302\nhttps://release-assets.githubusercontent.com/github-production-release-asset-2e65be/forbidden")
        raise SystemExit
    key = u.path.removeprefix("/"+repo+"/").split("/")
    assert len(key[0]) == 40
    if len(key)==2 and key[1]=="LICENSE":
        p=root/"immutable"/key[0]/"LICENSE"
    else:
        assert len(key)==4 and key[1]=="release-notices" and key[3].startswith("THIRD-PARTY-NOTICES-")
        p=root/"immutable"/key[0]/key[1]/key[2]/key[3]
    if not p.is_file():
        print("404\n")
    else:
        shutil.copyfile(p,get("--output"))
        print("200\n")
    raise SystemExit
if u.hostname == "github.com" and u.path.startswith(base):
    tag, name = u.path.removeprefix(base).split("/")
    if mode == "deny":
        sys.stdout.write("302\nhttps://not-github.invalid/escape")
        raise SystemExit
    if mode in ("allow","connect-once"):
        sys.stdout.write("302\nhttps://release-assets.githubusercontent.com/github-production-release-asset-2e65be/"+tag+"/"+name)
        raise SystemExit
elif u.hostname == "release-assets.githubusercontent.com" and mode in ("allow","connect-once"):
    _, tag, name = u.path.lstrip("/").split("/")
else:
    raise RuntimeError("unexpected URL")
p = root/tag/name
if not p.is_file():
    print("404\n")
else:
    shutil.copyfile(p, get("--output"))
    print("200\n")
'''


def implementation():
    env = {"__name__": "_offline_install_test"}
    exec(compile(PYCODE, "<install.sh>", "exec"), env)
    return env


@unittest.skipUnless(os.name == "posix" and os.geteuid() != 0 and shutil.which("python3"),
                     "requires a non-root POSIX host with Python")
class InstallerOffline(unittest.TestCase):
    def setUp(self):
        stack = tempfile.TemporaryDirectory(prefix="unix-installer-offline-")
        self.addCleanup(stack.cleanup)
        self.root = Path(stack.name).resolve()
        self.home = self.root / "test home"
        self.home.mkdir(mode=0o700)
        tools = self.root / "tools"
        tools.mkdir()
        (tools/"python3").symlink_to(sys.executable)
        curl = tools / "curl"
        curl.write_text(FAKE_CURL)
        curl.chmod(0o700)
        self.env = {"HOME": str(self.home), "PATH": f"{tools}:/usr/bin:/bin",
                    "CURL_FIXTURE": str(self.root/"release"), "CURL_LOG": str(self.root/"curl.log"),
                    "CURL_REPO": REPO, "LANG": "C", "TMPDIR": str(self.root)}
        self.link = self.home/".local"/"bin"/NAME
        self.store = self.home/".local"/"share"/"netcrawler-installs"/NAME
        wanted = self.cli("--print-target", "--version", "v1.0.0", good=None)
        if wanted.returncode:
            self.skipTest("this host is not an allowed v1 target")
        self.asset = wanted.stdout.strip().rsplit("/", 1)[1]
        self.platform = "macos-arm64" if self.asset.endswith("-macos-arm64") else "linux-x86_64"
        self.notice_name = f"THIRD-PARTY-NOTICES-{self.platform}.txt"

    def cli(self, *args, good=True, script=None, scenario="", contains=None):
        p = subprocess.run(["/bin/sh", str(script or SCRIPT), *args], cwd=self.root,
                           env={**self.env, "CURL_SCENARIO": scenario},
                           capture_output=True, text=True, timeout=30)
        if good is not None:
            self.assertEqual(p.returncode == 0, good, p.stderr + p.stdout)
        if contains:
            self.assertIn(contains, p.stderr + p.stdout)
        return p

    def fixture(self, tag="v1.0.0", wrong_sha=None, absent_file=None, malformed=None,
                descriptor_error=None, binary_marker="", latest=True, short_file=None):
        target = self.root/"release"/tag
        target.mkdir(parents=True, exist_ok=True)
        immutable=hashlib.sha256(tag.encode()).hexdigest()[:40]
        legal=self.root/"release"/"immutable"/immutable
        notice_dir=legal/"release-notices"/tag
        notice_dir.mkdir(parents=True,exist_ok=True)
        name = self.asset.replace("v1.0.0", tag)
        elf = bytearray(b"\x7fELF\x02\x01\x01" + b"\x00"*57)
        struct.pack_into("<HHI", elf, 16, 2, 183 if malformed == "cpu" else 62, 1)
        macho = bytearray(64)
        struct.pack_into("<IIII", macho, 0, 0xFEEDFACF, 0x01000007 if malformed == "cpu" else 0x0100000C, 0, 2)
        header = macho if self.platform == "macos-arm64" else elf
        binary = (b"not an executable header " * 4 if malformed == "binary" else bytes(header)) + (tag+binary_marker).encode()
        values = {
            "binary": (target/name, binary),
            "license": (legal/"LICENSE", b"fixture project license\n" if malformed != "license" else b"\xff\n"),
            "notices": (notice_dir/self.notice_name, "fixture notices ©\n".encode() if malformed != "notices" else b"\x00\n"),
        }
        # The real downloader's hard file-size limit also bounds this mock's request log.
        # Keep synthetic files larger than that log without relaxing the executable's limit.
        values = {key: (path, payload + b"\nfixture padding\n" * 4096)
                  for key, (path, payload) in values.items()}
        records = {}
        for field,(path,payload) in values.items():
            if field == absent_file:
                path.unlink(missing_ok=True)
            else:
                path.write_bytes(payload[:-1] if field == short_file else payload)
            digest = "0"*64 if field == wrong_sha else hashlib.sha256(payload).hexdigest()
            records[field] = dict(size=len(payload),sha256=digest)
        base = f"https://github.com/{REPO}/releases"
        api = f"https://api.github.com/repos/{REPO}/releases"
        selected = dict(name=name,id=48,state="uploaded",url=f"{api}/assets/48",
                        browser_download_url=f"{base}/download/{tag}/{name}",
                        size=records["binary"]["size"],digest="sha256:"+records["binary"]["sha256"])
        assets=[selected]
        notes=dict(tag=tag,commit=immutable,files={"LICENSE":records["license"],self.notice_name:records["notices"]})
        if descriptor_error == "other-asset":
            selected["browser_download_url"]=f"https://github.com/other/project/releases/download/{tag}/{name}"
        elif descriptor_error == "other-asset-id":
            selected["url"]="https://api.github.com/repos/other/project/releases/assets/48"
        elif descriptor_error == "duplicate":
            assets.append(selected)
        elif descriptor_error == "no-binary":
            assets[0]=dict(selected,name=name+".tar.gz")
        elif descriptor_error == "no-digest":
            del selected["digest"]
        elif descriptor_error == "bad-digest":
            selected["digest"]="sha1:"+("a"*40)
        elif descriptor_error == "bool-size":
            selected["size"]=True
        elif descriptor_error == "bad-size":
            selected["size"]=128 * 1024**2 + 1
        elif descriptor_error == "no-license":
            del notes["files"]["LICENSE"]
        elif descriptor_error == "extra-notice":
            notes["files"]["../../LICENSE"]=records["license"]
        elif descriptor_error == "extra-key":
            notes["action"]="unrecognized extra field"
        elif descriptor_error == "bad-commit":
            notes["commit"]="refs/heads/main"
        elif descriptor_error == "bad-legal-size":
            notes["files"][self.notice_name]["size"]=False
        elif descriptor_error == "bad-legal-digest":
            notes["files"]["LICENSE"]["sha256"]="NOT A DIGEST"
        elif descriptor_error == "wrong-legal-tag":
            notes["tag"]="v9.0.0"
        marker=f"<!-- netcrawler-release-notices-v1 {json.dumps(notes,separators=(',',':'))} -->"
        if descriptor_error == "duplicate-key":
            marker=marker.replace('"tag":', f'"tag":"{tag}","tag":',1)
        if descriptor_error == "bad-marker":
            marker=marker.replace(" -->", "", 1)
        elif descriptor_error == "multiple-markers":
            marker+="\n<!-- netcrawler-release-notices-v1 bad -->"
        elif descriptor_error == "missing-marker":
            marker=""
        body="Changes: see [other notes](https://ignore.example.invalid/document) for unrelated prose.\n\n"+marker
        descriptor = dict(id=2026,tag_name=tag,draft=False,prerelease=False, body=body,
                          url=f"{api}/2026", html_url=f"{base}/tag/{tag}",
                          published_at="2026-12-13T04:00:00Z",assets=assets)
        if descriptor_error in ("draft","prerelease"):
            descriptor[descriptor_error] = True
        elif descriptor_error == "other-repo":
            descriptor["url"] = "https://api.github.com/repos/other/project/releases/2026"
        elif descriptor_error == "tags-differ":
            descriptor["tag_name"] = "v7.0.0"
        desc=target/"descriptor.json"
        desc.write_text(json.dumps(descriptor))
        if latest:
            (target.parent/"latest").write_text(tag+"\n")
        return desc

    def assert_bundle(self, tag):
        launcher = self.link.resolve(strict=True)
        selected = json.loads(launcher.read_bytes().splitlines()[1][2:])["active"]
        self.assertTrue(selected.startswith(tag+"-"))
        payload = launcher.parent/selected/"payload"
        source = self.root/"release"/tag/self.asset.replace("v1.0.0",tag)
        legal=self.root/"release"/"immutable"/hashlib.sha256(tag.encode()).hexdigest()[:40]
        for installed, filename in ((EDITION,source), ("LICENSE",legal/"LICENSE"),
                                    ("THIRD-PARTY-NOTICES.txt",legal/"release-notices"/tag/self.notice_name)):
            self.assertEqual((payload/installed).read_bytes(), filename.read_bytes())
        return payload

    def test_help_target_and_pin_do_not_touch_home_or_network(self):
        self.cli("--help", contains="no sudo")
        self.cli("--print-target", "--version", "v2.0.0", contains="/v2.0.0/")
        self.cli("--version", "v02.0.0", good=False, contains="stable release tag")
        self.cli("--version", "../../v1.0.0", good=False, contains="stable release tag")
        self.assertEqual(list(self.home.iterdir()), [])
        self.assertFalse((self.root/"curl.log").exists())

    def test_valid_install_redirection_idempotence_and_uninstall(self):
        config = self.home / ".config-canary"
        config.write_text("unchanged\n")
        self.fixture()
        saved = self.root / "saved installer.sh"
        saved.write_text(TEXT)
        p = self.cli("--tag", "v1.0.0", script=saved, scenario="allow", contains="Installed")
        self.assertTrue(self.link.is_symlink())
        quoted = shlex.quote(str(self.link))
        self.assertIn(f"Installed {NAME} v1.0.0: {quoted}", p.stdout)
        self.assertIn(f"Verify: {quoted} --version", p.stdout)
        self.assertIn(f"Start: {quoted}", p.stdout)
        self.assertIn("enter /connect, then choose its model with /models", p.stdout)
        self.assertIn(f"Settings and sessions are preserved (default: {shlex.quote(str(self.home/f'.{EDITION}'))},", p.stdout)
        uninstall = next(line for line in p.stdout.splitlines()
                         if line.startswith("Uninstall (using the same saved installer): "))
        command = shlex.split(uninstall.split(": ",1)[1])
        self.assertEqual(command, ["sh", str(saved), "--uninstall"])
        before = self.link.lstat().st_ino
        self.assert_bundle("v1.0.0")
        self.cli()
        self.assertEqual(self.link.lstat().st_ino, before)
        self.cli("--rollback", good=False, contains="No earlier")
        removal = subprocess.run(command, cwd=self.root, env=self.env, capture_output=True, text=True, timeout=30)
        self.assertEqual(removal.returncode, 0, removal.stderr)
        self.assertIn("app data and shell settings were not changed", removal.stdout)
        self.assertFalse(os.path.lexists(self.link))
        self.assertEqual(config.read_text(), "unchanged\n")
        self.assertFalse(any(re.fullmatch(r"v.+-[a-f0-9]{64}", p.name) for p in self.store.iterdir()))

    def test_unowned_destination_stops_before_fetch(self):
        self.link.parent.mkdir(parents=True)
        self.link.write_text("other installer\n")
        self.cli(good=False, contains="not owned")
        self.assertEqual(self.link.read_text(), "other installer\n")
        self.assertFalse((self.root/"curl.log").exists())
        self.cli("--uninstall", good=False, contains="not owned")
        self.assertEqual(self.link.read_text(), "other installer\n")

    def test_binary_and_legal_sha_and_size_writes_nothing(self):
        for kind in ("binary","license","notices"):
            with self.subTest(mismatched=kind):
                self.fixture(wrong_sha=kind)
                self.cli(good=False, contains="SHA-256 mismatch")
                self.assertFalse((self.home/".local").exists())
            with self.subTest(truncated=kind):
                self.fixture(short_file=kind)
                self.cli(good=False, contains="Size mismatch")
                self.assertFalse((self.home/".local").exists())
        self.assertFalse(os.path.lexists(self.link))

    def test_missing_raw_executable_never_falls_back_to_an_archive(self):
        desc=self.fixture(descriptor_error="no-binary")
        alternate = desc.parent/(self.asset+".tar.gz")
        alternate.write_bytes(b"synthetic alternate not permitted")
        self.cli(good=False, contains="No unique verified executable")
        urls=(self.root/"curl.log").read_text().splitlines()
        self.assertEqual([u.rsplit("/",1)[1] for u in urls], ["latest"])
        self.assertFalse((self.home/".local").exists())

    def test_unrecognized_binary_host_or_any_legal_redirect_refused(self):
        self.fixture()
        self.cli(good=False, scenario="deny", contains="Refusing a redirect")
        self.assertEqual((self.root/"curl.log").read_text().splitlines(),
                         [f"https://api.github.com/repos/{REPO}/releases/latest",
                          f"https://github.com/{REPO}/releases/download/v1.0.0/{self.asset}"])
        self.cli(good=False, scenario="legal-redirect", contains="Refusing a redirect")
        self.assertNotIn("release-assets.githubusercontent.com",(self.root/"curl.log").read_text())
        self.assertFalse(os.path.lexists(self.link))

    def test_one_pre_http_timeout_retry_per_exact_hop_with_original_bounds(self):
        self.fixture()
        self.cli(scenario="connect-once",contains="Installed")
        self.assert_bundle("v1.0.0")
        urls=(self.root/"curl.log").read_text().splitlines()
        self.assertEqual(len(urls),10)  # API, GitHub raw request, CDN, LICENSE, and platform notice.
        self.assertEqual(urls[0::2],urls[1::2])
        bounds=[row.rsplit(" ",3) for row in (self.root/"release"/"bounds.log").read_text().splitlines()]
        self.assertEqual(len(bounds),len(urls))
        for first, retry in zip(bounds[0::2],bounds[1::2]):
            self.assertEqual((first[0],first[1],first[3]),(retry[0],retry[1],retry[3]))
            self.assertEqual(first[1],"12")
            self.assertLessEqual(int(retry[2]),int(first[2]))

    def test_retry_not_used_for_http_transfer_tls_policy_or_http_status(self):
        self.fixture()
        log=self.root/"curl.log"
        for mode,expected_count,problem in (("connect-fail",2,"curl 28"),
                ("timeout-after-headers",1,"curl 28"),("tls-refusal",1,"curl 60"),
                ("http-refusal",1,"HTTP 503")):
            with self.subTest(mode=mode):
                before=len(log.read_text().splitlines()) if log.exists() else 0
                self.cli(good=False,scenario=mode,contains=problem)
                self.assertEqual(len(log.read_text().splitlines())-before,expected_count)
                self.assertFalse((self.home/".local").exists())

    def test_strict_marker_and_rest_asset_metadata_fail_closed(self):
        variants = [("no-digest","SHA-256 and size"),("bad-digest","SHA-256 and size"),
                    ("bad-size","SHA-256 and size"),("bool-size","SHA-256 and size"),
                    ("missing-marker","exactly one"),("multiple-markers","exactly one"),
                    ("bad-marker","Malformed"),("duplicate-key","duplicate fields"),
                    ("extra-key","immutable full commit"),("bad-commit","immutable full commit"),
                    ("wrong-legal-tag","immutable full commit"),("extra-notice","unexpected file"),
                    ("bad-legal-size","Invalid size or SHA-256"),("bad-legal-digest","Invalid size or SHA-256")]
        for variant,problem in variants:
            with self.subTest(variant=variant):
                self.fixture(descriptor_error=variant)
                self.cli(good=False, contains=problem)
                self.assertFalse((self.home/".local").exists())
        self.assertEqual([u.rsplit("/",1)[1] for u in (self.root/"curl.log").read_text().splitlines()],
                         ["latest"]*len(variants))

    def test_wrong_executable_headers_and_nontext_license_assets_are_rejected(self):
        for malformed in ("binary","cpu","license","notices"):
            with self.subTest(malformed=malformed):
                self.fixture(malformed=malformed)
                self.cli(good=False)
                self.assertFalse(os.path.lexists(self.link))
                self.assertFalse((self.home/".local").exists())

    def test_uninstall_preserves_modified_managed_payload(self):
        self.fixture()
        self.cli()
        release = next(p for p in self.store.iterdir() if p.name.startswith("v1.0.0-"))
        note = release/"payload"/"unowned"
        note.write_text("my local data")
        self.cli("--uninstall", contains="Left modified")
        self.assertEqual(note.read_text(), "my local data")
        self.assertFalse(os.path.lexists(self.link))

    def fault_start(self, mode):
        program = r'''
import os, signal, sys
from pathlib import Path
src = Path(sys.argv[1]).read_text()
body = src.split("<<'PY_INSTALL'\n", 1)[1].rsplit("\nPY_INSTALL", 1)[0]
mode, entry, selector = sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4])
ns = {"__name__": "_kill_installer_fixture"}
exec(compile(body, "<installer test>", "exec"), ns)
save, symlink, link = ns["save_record"], os.symlink, os.link

def stop():
    os.kill(os.getpid(), signal.SIGKILL)

def save_hook(path, *args, **kwargs):
    if path.name == "owner.json" and mode == "before-owner":
        stop()
    saved = save(path, *args, **kwargs)
    if path.name == "entry.json" and mode == "after-entry-receipt":
        stop()
    return saved

def symlink_hook(src, dst, *args, **kwargs):
    result = symlink(src, dst, *args, **kwargs)
    if Path(dst) == selector and mode == "after-store-selector":
        stop()
    return result

def link_hook(src, dst, *args, **kwargs):
    public = Path(dst) == entry
    if public and mode == "before-public-link":
        stop()
    if public and mode == "racing-unowned-entry":
        entry.write_text("external process owns this command\n")
    result = link(src, dst, *args, **kwargs)
    if public and mode == "after-public-link":
        stop()
    return result

ns["save_record"], os.symlink, os.link = save_hook, symlink_hook, link_hook
sys.argv = ["install.sh"]
ns["main"]()
'''
        return subprocess.run([sys.executable, "-I", "-S", "-B", "-c", program, str(SCRIPT),
                               mode, str(self.link), str(self.store)], cwd=self.root, env=self.env,
                              capture_output=True, text=True, timeout=30)

    def test_sigkill_publication_recovers_without_a_dangling_entry(self):
        self.fixture()
        for mode in ("before-owner", "after-store-selector", "after-entry-receipt",
                     "before-public-link", "after-public-link"):
            with self.subTest(mode=mode):
                home = self.root / ("interrupted " + mode)
                home.mkdir(mode=0o700)
                self.env["HOME"] = str(home)
                self.home = home
                self.link = home/".local"/"bin"/NAME
                self.store = home/".local"/"share"/"netcrawler-installs"/NAME
                child = self.fault_start(mode)
                self.assertEqual(child.returncode, -9, child.stderr + child.stdout)
                if mode == "after-public-link":
                    self.assertTrue(self.link.is_symlink())
                    self.assert_bundle("v1.0.0")
                    self.cli("--uninstall", contains="Removed the managed")
                else:
                    self.assertFalse(os.path.lexists(self.link))
                    self.cli(contains="Restored" if mode == "before-public-link" else "Installed")
                    self.assert_bundle("v1.0.0")
                    self.cli("--uninstall", contains="Removed the managed")
                self.assertFalse(os.path.lexists(self.link))

    def test_a_launcher_created_during_publication_is_not_replaced(self):
        self.fixture()
        child = self.fault_start("racing-unowned-entry")
        self.assertNotEqual(child.returncode, 0)
        self.assertIn("already exists and was not changed", child.stderr)
        self.assertFalse(self.link.is_symlink())
        self.assertEqual(self.link.read_text(), "external process owns this command\n")
        self.cli("--uninstall", good=False, contains="not owned")
        self.assertEqual(self.link.read_text(), "external process owns this command\n")

    def test_latest_updating_same_old_and_explicit_rollback(self):
        self.fixture(tag="v1.0.0")
        self.cli(contains="Installed")
        old = self.assert_bundle("v1.0.0")
        old_ino = self.link.lstat().st_ino
        data = self.home/f".{EDITION}"/"local-state"
        data.parent.mkdir()
        data.write_bytes(b"synthetic config / key / chat sentinel")
        attr = "com.apple.quarantine" if sys.platform=="darwin" else "user.netcrawler-fixture"
        attr_value = b"0081;00000000;Synthetic;fixture"
        def get_attr():
            if sys.platform=="darwin":
                return subprocess.check_output(["/usr/bin/xattr","-p",attr,str(old/EDITION)]).rstrip(b"\n")
            return os.getxattr(old/EDITION, attr)
        try:
            if sys.platform=="darwin":
                subprocess.run(["/usr/bin/xattr","-w",attr,attr_value.decode(),str(old/EDITION)],
                               check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            else:
                os.setxattr(old/EDITION, attr, attr_value)
        except (OSError, AttributeError, subprocess.SubprocessError):
            attr = None
        self.fixture(tag="v1.1.0")
        self.cli(contains="v1.1.0")
        self.assert_bundle("v1.1.0")
        self.assertEqual(self.link.lstat().st_ino, old_ino)
        self.assertTrue(old.is_dir(), "the previous healthy generation was lost")
        if attr:
            self.assertEqual(get_attr(), attr_value)
        log = self.root/"curl.log"
        prior = log.read_text().splitlines()
        self.cli(contains="Already up to date")
        self.assertEqual([u.rsplit("/",1)[1] for u in log.read_text().splitlines()[len(prior):]],
                         ["latest"])
        (self.root/"release"/"latest").write_text("v1.0.0\n")
        self.cli(good=False, contains="older than installed")
        self.cli("--version", "v1.0.0", good=False, contains="older than installed")
        self.assert_bundle("v1.1.0")
        self.cli("--rollback", contains="Rolled back")
        self.assert_bundle("v1.0.0")
        self.assertEqual(data.read_bytes(),b"synthetic config / key / chat sentinel")

    def test_corrupt_bundle_requires_explicit_repair_without_overwriting(self):
        self.fixture()
        self.cli()
        old=self.assert_bundle("v1.0.0")
        damaged=old/"THIRD-PARTY-NOTICES.txt"
        damaged.write_text("locally edited sentinel\n")
        self.cli(good=False,contains="Re-run with --repair")
        self.assertEqual(damaged.read_text(),"locally edited sentinel\n")
        self.cli("--repair", contains="Installed")
        replacement=self.assert_bundle("v1.0.0")
        self.assertNotEqual(old,replacement)
        self.assertEqual(damaged.read_text(),"locally edited sentinel\n")
        self.cli(contains="Already up to date")
        self.cli("--uninstall", contains="Left modified")
        self.assertTrue(damaged.is_file())

    def test_network_and_metadata_failure_preserve_active_bundle(self):
        self.fixture()
        self.cli()
        old=self.assert_bundle("v1.0.0")
        alias=self.link.lstat().st_ino
        self.cli(scenario="api-fail",good=False,contains="download public release metadata")
        self.cli(scenario="api-redirect",good=False,contains="Refusing a redirect")
        conditions=(("draft","stable releases"),("prerelease","stable releases"),
                    ("other-repo","exact official repository"),("other-asset","outside the exact repository"),
                    ("other-asset-id","outside the exact repository"),
                    ("duplicate","No unique verified executable"),("no-license","Missing or unexpected file"))
        for bad,reason in conditions:
            with self.subTest(metadata=bad):
                self.fixture(tag="v1.2.0",descriptor_error=bad)
                self.cli(good=False,contains=reason)
                self.assertEqual(self.assert_bundle("v1.0.0"),old)
        self.fixture(tag="v1.2.0",absent_file="notices")
        self.cli(good=False,contains="does not provide THIRD-PARTY-NOTICES.txt")
        self.assertEqual(self.assert_bundle("v1.0.0"),old)
        self.assertEqual(self.link.lstat().st_ino,alias)

    def test_same_tag_release_mutation_is_not_a_silent_reinstall(self):
        self.fixture()
        self.cli()
        old=self.assert_bundle("v1.0.0")
        original=(old/EDITION).read_bytes()
        self.fixture(binary_marker="changed release bytes")
        self.cli(good=False,contains="installed tag changed")
        self.cli("--repair",good=False,contains="installed tag changed")
        self.assertEqual((old/EDITION).read_bytes(),original)


class PlatformContract(unittest.TestCase):
    def test_expired_deadline_does_not_schedule_a_second_curl(self):
        from types import SimpleNamespace
        ns=implementation()
        mock_times=iter([0.0,0.0,30.0])
        calls=[]
        def never_sleep(*args):
            raise AssertionError("retry slept after total deadline expired")
        def fake_curl(args, **kw):
            calls.append(args)
            return SimpleNamespace(returncode=28, stdout=b"000\n")
        ns["time"]=SimpleNamespace(monotonic=lambda:next(mock_times),sleep=never_sleep)
        ns["subprocess"]=SimpleNamespace(run=fake_curl,PIPE=-1,DEVNULL=-3)
        with tempfile.TemporaryDirectory() as d:
            url=f"https://api.github.com/repos/{REPO}/releases/latest"
            with self.assertRaises(ns["Problem"]):
                ns["fetch_url"]("mock-curl",url,"metadata",Path(d)/"out",4096,30,metadata=True)
        self.assertEqual(len(calls),1)
        self.assertEqual(calls[0][calls[0].index("--max-time")+1],"30")

    def test_platform_names_and_abi_lower_bounds(self):
        ns = implementation()
        target, problem = ns["target"], ns["Problem"]
        minimum = ".".join(str(v) for v in ns["LINUX_GLIBC"])
        self.assertTrue(target("Darwin", "arm64", "11.0"))
        self.assertTrue(target("Linux", "x86_64", libc="glibc "+minimum))
        for args in [("Darwin","x86_64","11.0",""), ("Darwin","arm64","10.15",""),
                     ("Linux","arm64","","glibc 99.0"), ("Linux","x86_64","","glibc 2.16"),
                     ("Linux","x86_64","","musl"), ("Windows","x86_64","","")]:
            with self.subTest(args=args), self.assertRaises(problem):
                target(*args)


if __name__ == "__main__":
    unittest.main()
