"""Smoke-test a staged Rust CLI using only a temporary home and a local fake provider."""
from __future__ import annotations

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import struct
import sys
import subprocess
import tempfile
import threading
import tomllib

CANARY = "netcrawler-offline-smoke"
FIRST = "First response ✓"
SECOND = "Resumed response ✓"


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def verify_pe(path):
    with path.open("rb") as stream:
        dos = stream.read(64)
        check(len(dos) == 64 and dos[:2] == b"MZ", "Missing PE DOS signature")
        offset, = struct.unpack_from("<I", dos, 0x3c)
        check(64 <= offset <= path.stat().st_size - 26, "Invalid PE header offset")
        stream.seek(offset)
        pe = stream.read(26)
        check(pe[:4] == b"PE\x00\x00", "Missing PE signature")
        check(struct.unpack_from("<H", pe, 4)[0] == 0x8664, "Expected AMD64 machine type")
        check(struct.unpack_from("<H", pe, 24)[0] == 0x20b, "Expected PE32+ optional header")

# Only numeric stages reach the public Windows Actions log. The PowerShell parent
# has the matching names; no subprocess text is used as a diagnostic message there.
class Audit:
    def __init__(self):
        self.stage = 0
        self.kind = 0

    def mark(self, stage):
        self.stage, self.kind = stage, 0

    def code(self):
        return 64 + self.stage * 8 + self.kind


def process_issue(message):
    scope = message[:8192]
    if "FreeHand needs a private Windows path owned by this user" in scope:
        return 4
    if os.name == "nt" and ("(os error 5)" in scope or "[WinError 5]" in scope):
        return 3
    if any(value in scope for value in ("Cannot contain the tool in a Windows Job object",
                                        "Cannot locate suspended tool thread",
                                        "Cannot open suspended tool thread",
                                        "Cannot start the contained Windows tool")):
        return 6
    return 0


class FakeChat(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.requests = []
        self.failure = None


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.failure = "Unexpected discovery request despite pinned model"
        self.send_error(404)

    def do_POST(self):
        try:
            server = self.server
            check(self.path == "/v1/chat/completions", "Unexpected model route")
            check(self.headers.get("Authorization") is None, "A mock request unexpectedly carried a credential")
            size = int(self.headers["Content-Length"])
            check(0 < size < 2_000_000, "Invalid loopback request size")
            body = json.loads(self.rfile.read(size))
            check(body.get("model") == CANARY, "Wrong model")
            server.requests.append(body)
            count = len(server.requests)
            check(count <= 3, "Unexpected extra model request")
            if count == 1:
                message = {"role": "assistant", "content": None, "tool_calls": [
                    {"id": "offline_bash", "type": "function", "function": {"name": "bash",
                     "arguments": json.dumps({"command": f"printf '%s\\n' {CANARY}",
                                              "description": "Check the local test shell"})}}]}
            else:
                message = {"role": "assistant", "content": FIRST if count == 2 else SECOND}
            response = {"id": f"fixture-{count}", "choices": [{
                "message": message, "finish_reason": "tool_calls" if count == 1 else "stop",
            }], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}
            raw = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except (KeyError, ValueError, RuntimeError) as exc:
            self.server.failure = str(exc)
            self.send_error(400)


def env_for(root, home, edition, bash):
    needed = ("SystemRoot", "SystemDrive", "ComSpec", "PATHEXT", "WINDIR", "PROCESSOR_ARCHITECTURE",
              "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "NUMBER_OF_PROCESSORS")
    env = {name: os.environ[name] for name in needed if name in os.environ}
    system_bin = str(Path(env.get("SystemRoot", r"C:\Windows")) / "System32")
    path = (str(bash.parent), system_bin) if os.name == "nt" else (str(bash.parent), "/usr/bin", "/bin")
    temp = root / "temp"
    temp.mkdir()
    return {**env, "PATH": os.pathsep.join(path), "HOME": str(root), "USERPROFILE": str(root),
            "APPDATA": str(root), "LOCALAPPDATA": str(root), "TMP": str(temp), "TEMP": str(temp),
            "TMPDIR": str(temp), "FREEHAND_BASH": str(bash), "NO_PROXY": "127.0.0.1,localhost",
            f"{edition.upper()}_HOME": str(home), "TERM": "dumb"}


def smoke(exe, edition, version, bash, fixture_root=None, audit=None):
    audit = audit or Audit()
    audit.mark(3)
    with ExitStack() as stack:
        if fixture_root is not None:
            root = fixture_root.resolve(strict=True)
            check(root.is_dir() and not any(root.iterdir()), "Expected an empty, private smoke fixture directory")
        else:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="netcrawler-cli-smoke-")))
        work, home = root / "fresh project", root / "isolated-home"
        work.mkdir()
        audit.mark(4)
        env = env_for(root, home, edition, bash)

        def run(*args, server=None):
            try:
                result = subprocess.run([str(exe), *args], cwd=work, env=env, text=True, encoding="utf-8",
                                        capture_output=True, timeout=30, check=False)
            except subprocess.TimeoutExpired:
                audit.kind = 2
                raise
            except PermissionError:
                audit.kind = 3
                raise
            except OSError:
                audit.kind = 1
                raise
            if result.returncode:
                audit.kind = process_issue(result.stderr) or (7 if server is not None and not server.requests else 5)
                raise RuntimeError(f"{edition} exited {result.returncode}: {result.stderr[:4000]}")
            return result.stdout

        audit.mark(5)
        check(run("--version").strip() == f"{edition} {version}", "Unexpected edition or version")
        audit.mark(6)
        check(edition in run("--help"), "The intended CLI help did not load")
        audit.mark(7)
        run("connections", "list")
        audit.mark(8)
        check(home.is_dir(), "Application did not create its isolated home")
        audit.mark(9)
        with FakeChat() as server:
            (home / "providers.toml").write_text(
                "[[provider]]\nid = 'offline'\nprovider = 'openai-chat'\n"
                f"base_url = 'http://127.0.0.1:{server.server_port}/v1'\n"
                f"auth = 'none'\nmodel = '{CANARY}'\n", encoding="utf-8")
            audit.mark(10)
            check("toml-offline" in run("connections", "list"), "The isolated connection did not load")
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
            thread.start()
            try:
                audit.mark(11)
                rows = [json.loads(line) for line in run(
                    "--connection", "toml-offline", "-p", "Run the local shell fixture.",
                    "--json", server=server).splitlines()]
                if not server.requests:
                    audit.kind = 7
                check(rows[0].get("type") == "session" and rows[-1].get("summary") == FIRST,
                      "First model reply did not complete")
                audit.mark(12)
                token = rows[0]["id"]
                session = home / "sessions" / token
                check(json.loads((session / "config.json").read_text(encoding="utf-8"))["harness_mode"] == edition,
                      "Session mode did not match the edition")
                audit.mark(13)
                check(run("--resume", token, "-p", "Continue this same local fixture.").strip() == SECOND,
                      "Resumed reply did not complete")
                audit.mark(14)
                check(server.failure is None and len(server.requests) == 3,
                      server.failure or "Unexpected request count")
                audit.mark(15)
                expected = {"bash"} if edition == "darkmode" else {
                    "bash", "read", "edit", "write", "find", "grep", "view_image"}
                check({tool["function"]["name"] for tool in server.requests[0]["tools"]} == expected,
                      "Unexpected edition tool surface")
                audit.mark(16)
                tool_output = [message.get("content", "") for message in server.requests[1]["messages"]
                               if message.get("role") == "tool"]
                if not any(CANARY in text for text in tool_output):
                    audit.kind = next((kind for text in tool_output if (kind := process_issue(text))), 0)
                    raise RuntimeError("The Git Bash canary did not execute")
                audit.mark(17)
                check(len(list((home / "sessions").iterdir())) == 1, "Resume created a second session")
            finally:
                server.shutdown()
                thread.join(5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--edition", choices=["darkmode", "lightweight"], required=True)
    parser.add_argument("--bash", type=Path, required=True)
    parser.add_argument("--expect-pe", action="store_true")
    parser.add_argument("--fixture-root", type=Path, help="empty fixture-owned root with inherited private ACL")
    parser.add_argument("--ci-status", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    audit = Audit()
    try:
        exe, bash = args.exe.resolve(strict=True), args.bash.resolve(strict=True)
        if args.expect_pe:
            audit.mark(1)
            verify_pe(exe)
        audit.mark(2)
        manifest = Path(__file__).resolve().parents[1] / "rust" / "Cargo.toml"
        version = tomllib.loads(manifest.read_text(encoding="utf-8"))["workspace"]["package"]["version"]
        smoke(exe, args.edition, version, bash, args.fixture_root, audit)
    except Exception:
        if args.ci_status:
            return audit.code()
        raise
    print(f"{args.edition} {version}: local shell and resume smoke passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
